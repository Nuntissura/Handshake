//! MT-191 Checkpoint write path: periodic + event-triggered + pre-shutdown.

use chrono::{DateTime, Utc};
use serde_json::Value;
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc, Mutex as StdMutex,
};
use std::time::Duration;
use surrealdb::types::{RecordId, SurrealValue};
use thiserror::Error;
use tokio::sync::{mpsc, Mutex, Notify};
use uuid::Uuid;

use super::checkpoint::{CheckpointStateKind, SessionCheckpoint};
use crate::flight_recorder::{
    fr_event_registry::FrEventId, FlightRecorder, FlightRecorderActor, FlightRecorderEvent,
    FlightRecorderEventType, RecorderError,
};
use crate::storage::surreal::SurrealStorage;

pub const CHANNEL_CAPACITY: usize = 256;
const SINK_WRITE_MAX_ATTEMPTS: usize = 4;
const SINK_WRITE_RETRY_BASE_DELAY: Duration = Duration::from_millis(10);
const SINK_WRITE_RETRY_CAP: Duration = Duration::from_millis(100);
const SHUTDOWN_ABORT_JOIN_GRACE: Duration = Duration::from_millis(250);
const WRITER_OPEN: u8 = 0;
const WRITER_CLOSING: u8 = 1;
const WRITER_CLOSED: u8 = 2;

#[derive(Debug, Clone)]
pub struct CheckpointWriterConfig {
    pub period: Duration,
    pub channel_capacity: usize,
    pub batch_size: usize,
    pub shutdown_grace: Duration,
}

impl Default for CheckpointWriterConfig {
    fn default() -> Self {
        Self {
            period: Duration::from_secs(15),
            channel_capacity: CHANNEL_CAPACITY,
            batch_size: 32,
            shutdown_grace: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Error)]
pub enum CheckpointWriterError {
    #[error("channel is full (saturation)")]
    ChannelFull,
    #[error("send error")]
    Send,
    #[error("shutdown grace expired; checkpoint writer task was aborted")]
    ShutdownForced,
    #[error("shutdown grace expired and abort/drain failed: {0}")]
    ShutdownForcedWithError(String),
    #[error("flight recorder error: {0}")]
    Recorder(#[from] RecorderError),
    #[error("checkpoint sink error: {0}")]
    Sink(String),
    #[error("checkpoint writer task failed: {0}")]
    Task(String),
}

impl Clone for CheckpointWriterError {
    fn clone(&self) -> Self {
        match self {
            Self::ChannelFull => Self::ChannelFull,
            Self::Send => Self::Send,
            Self::ShutdownForced => Self::ShutdownForced,
            Self::ShutdownForcedWithError(error) => Self::ShutdownForcedWithError(error.clone()),
            Self::Recorder(error) => Self::Recorder(match error {
                RecorderError::InvalidEvent(reason) => RecorderError::InvalidEvent(reason.clone()),
                RecorderError::SinkError(reason) => RecorderError::SinkError(reason.clone()),
                RecorderError::LockError => RecorderError::LockError,
            }),
            Self::Sink(error) => Self::Sink(error.clone()),
            Self::Task(error) => Self::Task(error.clone()),
        }
    }
}

struct CheckpointLifecycle {
    state: AtomicU8,
    submission_gate: StdMutex<()>,
    terminal: StdMutex<Option<Result<(), CheckpointWriterError>>>,
    changed: Notify,
}

impl CheckpointLifecycle {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(WRITER_OPEN),
            submission_gate: StdMutex::new(()),
            terminal: StdMutex::new(None),
            changed: Notify::new(),
        }
    }

    fn begin_shutdown(&self) -> bool {
        let _gate = self
            .submission_gate
            .lock()
            .expect("checkpoint submission gate");
        if self.state.load(Ordering::Acquire) != WRITER_OPEN {
            return false;
        }
        self.state.store(WRITER_CLOSING, Ordering::Release);
        self.changed.notify_waiters();
        true
    }

    fn complete(&self, result: Result<(), CheckpointWriterError>) {
        *self.terminal.lock().expect("checkpoint terminal result") = Some(result);
        self.state.store(WRITER_CLOSED, Ordering::Release);
        self.changed.notify_waiters();
    }

    async fn terminal_result(&self) -> Result<(), CheckpointWriterError> {
        loop {
            let notified = self.changed.notified();
            if let Some(result) = self
                .terminal
                .lock()
                .expect("checkpoint terminal result")
                .clone()
            {
                return result;
            }
            notified.await;
        }
    }

}

#[async_trait::async_trait]
pub trait StateSnapshotter: Send + Sync {
    async fn snapshot(&self) -> Option<SessionCheckpoint>;
}

#[async_trait::async_trait]
pub trait CheckpointSink: Send + Sync {
    async fn write_batch(
        &self,
        batch: Vec<SessionCheckpoint>,
    ) -> Result<u64, CheckpointWriterError>;
}

/// In-memory `CheckpointSink` for tests. Production wires
/// [`SurrealCheckpointSink`] (below), which writes checkpoint rows into the
/// embedded SurrealDB `kernel_session_checkpoint` table.
pub struct InMemoryCheckpointSink {
    pub written: Mutex<Vec<SessionCheckpoint>>,
}

impl InMemoryCheckpointSink {
    pub fn new() -> Self {
        Self {
            written: Mutex::new(Vec::new()),
        }
    }
}

impl Default for InMemoryCheckpointSink {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl CheckpointSink for InMemoryCheckpointSink {
    async fn write_batch(
        &self,
        batch: Vec<SessionCheckpoint>,
    ) -> Result<u64, CheckpointWriterError> {
        let mut buf = self.written.lock().await;
        let n = batch.len() as u64;
        buf.extend(batch);
        Ok(n)
    }
}

const SESSION_CHECKPOINT_TABLE: &str = "kernel_session_checkpoint";

/// One `kernel_session_checkpoint` record.
///
/// Mirrors the `SCHEMAFULL` table definition in
/// `storage/surreal/schema.surql`. `checkpoint_id` is also the record id, which
/// is what makes a duplicate write detectable without a secondary lookup path.
#[derive(Debug, Clone, SurrealValue)]
struct SessionCheckpointRow {
    checkpoint_id: Uuid,
    session_id: Uuid,
    model_session_id: Uuid,
    last_event_ledger_seq: i64,
    compact_state: Value,
    state_kind: String,
    pending_artifacts: Vec<String>,
    created_at_utc: DateTime<Utc>,
    created_by_process: i64,
    schema_version: i64,
}

#[derive(Debug, Clone, SurrealValue)]
struct CheckpointWriteBindings {
    record_id: RecordId,
    row: SessionCheckpointRow,
}

const WRITE_CHECKPOINT_ATOMIC: &str = r#"
RETURN {
    LET $existing = SELECT VALUE id FROM ONLY $record_id;
    IF $existing = NONE {
        CREATE $record_id CONTENT $row RETURN NONE;
        RETURN 'inserted';
    };
    RETURN 'duplicate';
};
"#;

impl From<&SessionCheckpoint> for SessionCheckpointRow {
    fn from(cp: &SessionCheckpoint) -> Self {
        Self {
            checkpoint_id: cp.checkpoint_id.as_uuid(),
            session_id: cp.session_id,
            model_session_id: cp.model_session_id,
            last_event_ledger_seq: cp.last_event_ledger_seq,
            compact_state: cp.compact_state.clone(),
            state_kind: cp.state_kind.as_str().to_string(),
            pending_artifacts: cp.pending_artifacts.clone(),
            created_at_utc: cp.created_at_utc,
            created_by_process: i64::from(cp.created_by_process),
            schema_version: i64::from(cp.schema_version),
        }
    }
}

/// Production `CheckpointSink` backed by the Handshake-managed embedded
/// SurrealDB store.
///
/// Each `write_batch` writes the drained rows into `kernel_session_checkpoint`,
/// keyed by the UUID-v7 `checkpoint_id` record id. The field names, the
/// `state_kind` text encoding and the append-only convention match the ones
/// MT-193's restart-resume path uses, so cadence-driven checkpoints and
/// recovery-time checkpoints land in the same table with the same shape.
///
/// Rows are append-only and never updated in place, which preserves the
/// `ORDER BY created_at_utc DESC` latest-wins read pattern. A checkpoint id that
/// is already present is skipped rather than rewritten and is not counted in the
/// returned row count, which is the behaviour the previous
/// `ON CONFLICT (checkpoint_id) DO NOTHING` clause provided: an idempotent retry
/// of an already-persisted batch neither errors nor double-counts.
#[derive(Clone)]
pub struct SurrealCheckpointSink {
    storage: SurrealStorage,
}

impl SurrealCheckpointSink {
    pub fn new(storage: SurrealStorage) -> Self {
        Self { storage }
    }

    pub fn storage(&self) -> &SurrealStorage {
        &self.storage
    }

    /// Writes one checkpoint with a single compare-or-create statement.
    /// Returns `true` for a new row and `false` for every duplicate record id.
    /// This deliberately preserves `ON CONFLICT (checkpoint_id) DO NOTHING`:
    /// the first append is immutable, and a conflicting duplicate cannot block
    /// later independent rows in the retained batch.
    async fn write_one(&self, row: SessionCheckpointRow) -> Result<bool, CheckpointWriterError> {
        let record_id = RecordId::new(SESSION_CHECKPOINT_TABLE, row.checkpoint_id.to_string());
        let outcome: Option<String> = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_first::<String, _>(
                            WRITE_CHECKPOINT_ATOMIC,
                            CheckpointWriteBindings { record_id, row },
                        )
                        .await
                })
            })
            .await
            .map_err(|error| CheckpointWriterError::Sink(error.to_string()))?;
        match outcome.as_deref() {
            Some("inserted") => Ok(true),
            Some("duplicate") => Ok(false),
            other => Err(CheckpointWriterError::Sink(format!(
                "HSK-SESSION-CHECKPOINT-WRITE-OUTCOME-INVALID: {other:?}"
            ))),
        }
    }
}

#[async_trait::async_trait]
impl CheckpointSink for SurrealCheckpointSink {
    async fn write_batch(
        &self,
        batch: Vec<SessionCheckpoint>,
    ) -> Result<u64, CheckpointWriterError> {
        if batch.is_empty() {
            return Ok(0);
        }

        let mut written = 0u64;
        for checkpoint in batch.iter() {
            let inserted = self
                .write_one(SessionCheckpointRow::from(checkpoint))
                .await?;
            if inserted {
                written += 1;
            }
        }
        Ok(written)
    }
}

pub struct CheckpointWriter {
    cfg: CheckpointWriterConfig,
    sink: Arc<dyn CheckpointSink>,
}

async fn flush_batch_with_retry(
    sink: &Arc<dyn CheckpointSink>,
    batch: &mut Vec<SessionCheckpoint>,
) -> Result<(), CheckpointWriterError> {
    if batch.is_empty() {
        return Ok(());
    }

    let mut attempt = 1usize;
    loop {
        match sink.write_batch(batch.clone()).await {
            Ok(_) => {
                batch.clear();
                return Ok(());
            }
            Err(_error) if attempt < SINK_WRITE_MAX_ATTEMPTS => {
                let multiplier = 1u32 << (attempt - 1).min(6);
                let delay = SINK_WRITE_RETRY_BASE_DELAY
                    .saturating_mul(multiplier)
                    .min(SINK_WRITE_RETRY_CAP);
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

impl CheckpointWriter {
    pub fn new(cfg: CheckpointWriterConfig, sink: Arc<dyn CheckpointSink>) -> Self {
        Self { cfg, sink }
    }

    /// Spawn the background drain task and return a handle for submission +
    /// shutdown.
    pub fn start(self) -> CheckpointHandle {
        let (tx, mut rx) = mpsc::channel::<SessionCheckpoint>(self.cfg.channel_capacity);
        let sink = Arc::clone(&self.sink);
        let batch_size = self.cfg.batch_size;
        let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
        let join = tokio::spawn(async move {
            let mut buffer: Vec<SessionCheckpoint> = Vec::with_capacity(batch_size);
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.recv() => {
                        // Reject every sender before draining. Lifecycle state
                        // already blocks well-behaved clones, while close also
                        // seals the channel against a sender that raced before
                        // observing Closing. `recv` then drains to exhaustion.
                        rx.close();
                        while let Some(cp) = rx.recv().await {
                            buffer.push(cp);
                            if buffer.len() >= batch_size {
                                flush_batch_with_retry(&sink, &mut buffer).await?;
                            }
                        }
                        flush_batch_with_retry(&sink, &mut buffer).await?;
                        return Ok(());
                    }
                    Some(cp) = rx.recv() => {
                        buffer.push(cp);
                        if buffer.len() >= batch_size {
                            flush_batch_with_retry(&sink, &mut buffer).await?;
                        }
                    }
                    else => {
                        flush_batch_with_retry(&sink, &mut buffer).await?;
                        return Ok(());
                    }
                }
            }
        });
        CheckpointHandle {
            tx,
            shutdown_tx,
            join: Arc::new(Mutex::new(Some(join))),
            shutdown_grace: self.cfg.shutdown_grace,
            last_checkpoint: Arc::new(StdMutex::new(None)),
            lifecycle: Arc::new(CheckpointLifecycle::new()),
        }
    }
}

#[derive(Clone)]
pub struct CheckpointHandle {
    tx: mpsc::Sender<SessionCheckpoint>,
    shutdown_tx: mpsc::Sender<()>,
    join: Arc<Mutex<Option<tokio::task::JoinHandle<Result<(), CheckpointWriterError>>>>>,
    shutdown_grace: Duration,
    last_checkpoint: Arc<StdMutex<Option<(Uuid, Uuid)>>>,
    lifecycle: Arc<CheckpointLifecycle>,
}

impl CheckpointHandle {
    /// Non-blocking submit. Returns ChannelFull on saturation; caller should
    /// emit FR-EVT-CHECKPOINT-OVERFLOW.
    pub fn submit(&self, cp: SessionCheckpoint) -> Result<(), CheckpointWriterError> {
        let session_id = cp.session_id;
        let checkpoint_id = cp.checkpoint_id.as_uuid();
        let _gate = self
            .lifecycle
            .submission_gate
            .lock()
            .expect("checkpoint submission gate");
        if self.lifecycle.state.load(Ordering::Acquire) != WRITER_OPEN {
            return Err(CheckpointWriterError::Send);
        }
        match self.tx.try_send(cp) {
            Ok(()) => {
                self.remember_checkpoint(session_id, checkpoint_id);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => Err(CheckpointWriterError::ChannelFull),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(CheckpointWriterError::Send),
        }
    }

    pub async fn submit_with_flight_recorder(
        &self,
        cp: SessionCheckpoint,
        recorder: &dyn FlightRecorder,
    ) -> Result<(), CheckpointWriterError> {
        let session_id = cp.session_id;
        let checkpoint_id = cp.checkpoint_id.as_uuid();
        match self.submit(cp) {
            Ok(()) => Ok(()),
            Err(CheckpointWriterError::ChannelFull) => {
                let _ = record_checkpoint_event(
                    recorder,
                    FrEventId::CheckpointOverflow,
                    session_id,
                    checkpoint_id,
                    "session_checkpoint_writer",
                )
                .await;
                Err(CheckpointWriterError::ChannelFull)
            }
            Err(error) => Err(error),
        }
    }

    pub async fn submit_event_triggered(
        &self,
        mut cp: SessionCheckpoint,
    ) -> Result<(), CheckpointWriterError> {
        cp.state_kind = CheckpointStateKind::EventTriggered;
        self.submit(cp)
    }

    pub async fn shutdown(self) -> Result<(), CheckpointWriterError> {
        self.shutdown_inner(None).await
    }

    pub async fn shutdown_with_flight_recorder(
        self,
        recorder: &dyn FlightRecorder,
    ) -> Result<(), CheckpointWriterError> {
        self.shutdown_inner(Some(recorder)).await
    }

    async fn shutdown_inner(
        self,
        recorder: Option<&dyn FlightRecorder>,
    ) -> Result<(), CheckpointWriterError> {
        if self.lifecycle.begin_shutdown() {
            // Shutdown ownership lives in a detached coordinator, not in the
            // first caller's future. Cancelling that caller therefore cannot
            // strand every clone in Closing or detach the writer task.
            let coordinator = self.clone();
            let lifecycle = Arc::clone(&self.lifecycle);
            tokio::spawn(async move {
                let result = coordinator.finish_shutdown().await;
                lifecycle.complete(result);
            });
        }

        let result = self.lifecycle.terminal_result().await;
        if matches!(
            &result,
            Err(CheckpointWriterError::ShutdownForced)
                | Err(CheckpointWriterError::ShutdownForcedWithError(_))
        ) {
            if let Some(recorder) = recorder {
                let (session_id, checkpoint_id) = self.latest_checkpoint();
                let _ = record_checkpoint_event(
                    recorder,
                    FrEventId::CheckpointShutdownForced,
                    session_id,
                    checkpoint_id,
                    "session_checkpoint_writer",
                )
                .await;
            }
        }
        result
    }

    async fn finish_shutdown(&self) -> Result<(), CheckpointWriterError> {
        let _ = self.shutdown_tx.send(()).await;
        let join_opt = self.join.lock().await.take();
        if let Some(join) = join_opt {
            let mut join = join;
            match tokio::time::timeout(self.shutdown_grace, &mut join).await {
                Ok(Ok(result)) => result?,
                Ok(Err(error)) => return Err(CheckpointWriterError::Task(error.to_string())),
                Err(_) => {
                    join.abort();
                    let abort_error =
                        match tokio::time::timeout(SHUTDOWN_ABORT_JOIN_GRACE, &mut join).await {
                            Ok(Err(error)) if error.is_cancelled() => None,
                            Ok(Ok(Ok(()))) => None,
                            Ok(Ok(Err(error))) => Some(format!(
                                "writer returned after timeout with terminal error: {error}"
                            )),
                            Ok(Err(error)) => Some(format!(
                                "aborted writer join returned a non-cancellation error: {error}"
                            )),
                            Err(_) => Some(format!(
                                "aborted writer did not terminate within {} ms",
                                SHUTDOWN_ABORT_JOIN_GRACE.as_millis()
                            )),
                        };
                    return match abort_error {
                        Some(error) => Err(CheckpointWriterError::ShutdownForcedWithError(error)),
                        None => Err(CheckpointWriterError::ShutdownForced),
                    };
                }
            }
        }
        Ok(())
    }

    fn remember_checkpoint(&self, session_id: Uuid, checkpoint_id: Uuid) {
        *self.last_checkpoint.lock().expect("last checkpoint lock") =
            Some((session_id, checkpoint_id));
    }

    fn latest_checkpoint(&self) -> (Uuid, Uuid) {
        self.last_checkpoint
            .lock()
            .expect("last checkpoint lock")
            .unwrap_or_else(|| (Uuid::now_v7(), Uuid::now_v7()))
    }
}

async fn record_checkpoint_event(
    recorder: &dyn FlightRecorder,
    event_id: FrEventId,
    session_id: Uuid,
    checkpoint_id: Uuid,
    actor_id: &str,
) -> Result<(), RecorderError> {
    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::System,
        FlightRecorderActor::System,
        session_id,
        serde_json::json!({
            "schema_version": "hsk.fr.session_checkpoint@1",
            "event_id": event_id.as_str(),
            "session_id": session_id.to_string(),
            "checkpoint_id": checkpoint_id.to_string(),
        }),
    )
    .with_actor_id(actor_id);
    recorder.record_event(event).await
}
