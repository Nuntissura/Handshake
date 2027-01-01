use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use surrealdb::types::{RecordId, SurrealValue};
use thiserror::Error;
use tokio::{
    sync::{
        mpsc::{self, error::TrySendError, OwnedPermit, Receiver, Sender},
        oneshot, Mutex, Notify,
    },
    task::JoinHandle,
    time::{self, MissedTickBehavior},
};
use uuid::Uuid;

use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::storage::surreal::{SurrealStorage, SurrealStorageError};

use super::table::{
    LedgerEvent, LedgerEventKind, ProcessStart, ProcessStop, PROCESS_LEDGER_DEFAULT_BATCH_SIZE,
    PROCESS_LEDGER_DEFAULT_CHANNEL_CAPACITY, PROCESS_LEDGER_DEFAULT_FLUSH_INTERVAL_MS,
    PROCESS_LEDGER_TABLE_NAME,
};

pub const FR_EVT_LEDGER_OVERFLOW: &str = "FR_EVT_LEDGER_OVERFLOW";
const PROCESS_LEDGER_SOURCE_COMPONENT: &str = "process_ledger_writer";
/// Rows that one line about a retained batch names.
const FLUSH_FAILURE_SAMPLED_ROWS: usize = 8;


/// Upper bound on the writer's in-flight START identity index.
///
/// One entry exists per process whose START row was accepted by the writer and
/// whose STOP row has not been accepted yet, so the steady-state size is the
/// number of live Handshake-owned processes. The cap only protects against an
/// unbounded leak of never-stopped lifecycles; reaching it is logged, never
/// silent.
const PROCESS_LEDGER_START_INDEX_CAPACITY: usize = 65_536;


static GLOBAL_DEGRADED_WRITERS: AtomicUsize = AtomicUsize::new(0);

/// Process-wide count of ledger rows whose flush/store write failed.
///
/// A flush failure means one or more `ProcessStart` / `ProcessStop` rows could
/// not be persisted to the ledger store. Previously the in-loop flush result
/// was discarded with `let _ = ...`, so a dropped row was completely invisible.
/// This counter makes the loss observable and surfaceable to operators and
/// monitoring without inventing a new spec event (spec 5.7.3 mandates only
/// `FR-EVT-LEDGER-OVERFLOW`, which is emitted separately by `emit_overflow`).
static GLOBAL_LEDGER_FLUSH_FAILED_ROWS: AtomicU64 = AtomicU64::new(0);

pub fn is_degraded() -> bool {
    GLOBAL_DEGRADED_WRITERS.load(Ordering::SeqCst) > 0
}

/// Total number of ledger rows that failed to flush to the store process-wide.
///
/// Non-zero means at least one `ProcessStart`/`ProcessStop` row was not durably
/// recorded at its first attempt; the `tracing::error!` at the failure site names every
/// refused row and a sample of the rows that are retried.
pub fn flush_failed_row_count() -> u64 {
    GLOBAL_LEDGER_FLUSH_FAILED_ROWS.load(Ordering::SeqCst)
}

#[derive(Debug, Error)]
pub enum ProcessLedgerError {
    #[error("PROCESS_LEDGER_INVALID_CONFIG: {0}")]
    InvalidConfig(String),
    #[error("PROCESS_LEDGER_ENQUEUE_DROPPED: {0}")]
    EnqueueDropped(String),
    /// The store can never write this row, so the writer did not accept it.
    #[error("PROCESS_LEDGER_ROW_REFUSED: {event_kind} row for process_uuid {process_uuid} was refused before the queue: {reason}")]
    RowRefused {
        event_kind: String,
        process_uuid: Uuid,
        reason: String,
    },
    #[error("PROCESS_LEDGER_DURABILITY_ACK_LOST: {event_kind} row for process_uuid {process_uuid} lost its store acknowledgement because the ledger writer terminated")]
    DurabilityAckLost {
        event_kind: String,
        process_uuid: Uuid,
    },
    #[error("PROCESS_LEDGER_DURABILITY_ACK_TIMEOUT: {event_kind} row for process_uuid {process_uuid} was not durably acknowledged within {timeout_ms} ms")]
    DurabilityAckTimeout {
        event_kind: String,
        process_uuid: Uuid,
        timeout_ms: u128,
    },
    #[error("PROCESS_LEDGER_DURABILITY_REJECTED: {event_kind} row for process_uuid {process_uuid} was rejected by the authoritative store: {reason}")]
    DurabilityRejected {
        event_kind: String,
        process_uuid: Uuid,
        reason: String,
    },
    #[error("PROCESS_LEDGER_OVERFLOW_EMIT: {0}")]
    OverflowEmit(String),
    #[error("PROCESS_LEDGER_STORE: {0}")]
    Store(String),
    #[error("PROCESS_LEDGER_SURREAL: {source}")]
    Surreal {
        #[source]
        source: SurrealStorageError,
    },
    #[error(
        "PROCESS_LEDGER_RECLAIM_CONFLICT: exact reclaim STOP did not own the current durable sentinel"
    )]
    ReclaimConflict {
        #[source]
        source: SurrealStorageError,
    },
    #[error("PROCESS_LEDGER_EVENT: {0}")]
    Event(String),
    #[error("PROCESS_LEDGER_START_IDENTITY_CONFLICT: process_uuid {process_uuid} already belongs to a different lifecycle")]
    StartIdentityConflict {
        process_uuid: Uuid,
        conflicting_start: Box<ProcessStart>,
    },
    #[error("PROCESS_LEDGER_STOP_IDENTITY_CONFLICT: process_uuid {process_uuid} STOP does not match the authoritative lifecycle or current reclaim claim")]
    StopIdentityConflict {
        process_uuid: Uuid,
        conflicting_stop: Box<ProcessStop>,
    },
}

impl From<handshake_runtime_instance::RuntimeInstanceError> for ProcessLedgerError {
    fn from(error: handshake_runtime_instance::RuntimeInstanceError) -> Self {
        match error {
            handshake_runtime_instance::RuntimeInstanceError::InvalidConfig(message) => {
                Self::InvalidConfig(message)
            }
            handshake_runtime_instance::RuntimeInstanceError::Store(message) => Self::Store(message),
        }
    }
}

impl From<SurrealStorageError> for ProcessLedgerError {
    fn from(source: SurrealStorageError) -> Self {
        Self::Surreal { source }
    }
}

const RECLAIM_CONFLICT_SENTINEL: &str = "HSK-PROCESS-LEDGER-RECLAIM-CONFLICT";

fn classify_process_batch_error(source: SurrealStorageError) -> ProcessLedgerError {
    let is_reclaim_conflict = matches!(
        &source,
        SurrealStorageError::Database(error)
            if error.details().is_thrown()
                && error.message().contains(RECLAIM_CONFLICT_SENTINEL)
    );
    if is_reclaim_conflict {
        ProcessLedgerError::ReclaimConflict { source }
    } else {
        ProcessLedgerError::from(source)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriterConfig {
    pub capacity: usize,
    pub batch_size: usize,
    pub flush_interval: Duration,
}

impl WriterConfig {
    pub fn for_work_profile(capacity: Option<usize>) -> Self {
        Self {
            capacity: capacity.unwrap_or(PROCESS_LEDGER_DEFAULT_CHANNEL_CAPACITY),
            ..Self::default()
        }
    }

    fn validate(self) -> Result<Self, ProcessLedgerError> {
        if self.capacity == 0 {
            return Err(ProcessLedgerError::InvalidConfig(
                "capacity must be greater than zero".to_string(),
            ));
        }
        if self.batch_size == 0 {
            return Err(ProcessLedgerError::InvalidConfig(
                "batch_size must be greater than zero".to_string(),
            ));
        }
        if self.batch_size > self.capacity {
            return Err(ProcessLedgerError::InvalidConfig(format!(
                "batch_size {} must not exceed capacity {}",
                self.batch_size, self.capacity
            )));
        }
        if self.flush_interval.is_zero() {
            return Err(ProcessLedgerError::InvalidConfig(
                "flush_interval must be greater than zero".to_string(),
            ));
        }
        Ok(self)
    }
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            capacity: PROCESS_LEDGER_DEFAULT_CHANNEL_CAPACITY,
            batch_size: PROCESS_LEDGER_DEFAULT_BATCH_SIZE,
            flush_interval: Duration::from_millis(PROCESS_LEDGER_DEFAULT_FLUSH_INTERVAL_MS),
        }
    }
}

/// The part of a store's row rules that needs no database. It must not hold the store:
/// every ledger clone keeps the check, and would keep the storage open with it.
pub type RowAdmissionCheck =
    Arc<dyn Fn(&LedgerEvent) -> Result<(), ProcessLedgerError> + Send + Sync>;

fn admit_every_row() -> RowAdmissionCheck {
    Arc::new(|_: &LedgerEvent| Ok(()))
}

/// Refuses a row the store can never write before it is queued. Such a row fails its
/// whole batch on every retry and would hold back the rows of all other sessions.
#[derive(Clone)]
struct RowAdmission {
    check: RowAdmissionCheck,
    refused_rows: Arc<AtomicU64>,
}

impl RowAdmission {
    fn new(check: RowAdmissionCheck) -> Self {
        Self {
            check,
            refused_rows: Arc::new(AtomicU64::new(0)),
        }
    }

    fn check(&self, event: &LedgerEvent) -> Result<(), ProcessLedgerError> {
        (self.check)(event).map_err(|error| ProcessLedgerError::RowRefused {
            event_kind: event.kind().as_str().to_string(),
            process_uuid: event.process_uuid(),
            reason: error.to_string(),
        })
    }

    fn admit(&self, event: &LedgerEvent) -> Result<(), ProcessLedgerError> {
        self.check(event).inspect_err(|error| {
            let refused_rows = self.refused_rows.fetch_add(1, Ordering::SeqCst) + 1;
            tracing::error!(
                target: PROCESS_LEDGER_SOURCE_COMPONENT,
                event = "ledger_row_refused",
                event_kind = event.kind().as_str(),
                process_uuid = %event.process_uuid(),
                refused_rows,
                error = %error,
                "process-ledger row refused before the queue; its caller received the error"
            );
        })
    }
}

#[async_trait]
pub trait ProcessLedgerStore: Send + Sync + 'static {
    /// Resolve any durable store authority needed by the first lifecycle write.
    ///
    /// Production composition calls this before spawning the background writer
    /// so catalog validation is not charged to a START/STOP durability deadline.
    async fn preflight(&self) -> Result<(), ProcessLedgerError> {
        Ok(())
    }

    /// The check a writer applies to every row before it queues it. A store that refuses
    /// rows in [`Self::write_batch`] without asking its database returns that same rule.
    fn row_admission(&self) -> RowAdmissionCheck {
        admit_every_row()
    }

    async fn write_batch(&self, events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError>;
}

pub trait ProcessLedgerOverflowSink: Send + Sync + 'static {
    fn emit_overflow(&self, event: LedgerOverflowEvent) -> Result<(), ProcessLedgerError>;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerOverflowEvent {
    pub event_type: String,
    pub overflow_uuid: Uuid,
    pub overflow_count: u64,
    pub capacity: usize,
    pub dropped_event_kind: LedgerEventKind,
    pub sampled_event_payload: Value,
    pub emitted_at_utc: DateTime<Utc>,
}

impl LedgerOverflowEvent {
    pub fn new(overflow_count: u64, capacity: usize, dropped_event: LedgerEvent) -> Self {
        Self {
            event_type: FR_EVT_LEDGER_OVERFLOW.to_string(),
            overflow_uuid: Uuid::now_v7(),
            overflow_count,
            capacity,
            dropped_event_kind: dropped_event.kind(),
            sampled_event_payload: dropped_event.sampled_payload(),
            emitted_at_utc: Utc::now(),
        }
    }

    pub fn to_kernel_event(&self) -> Result<NewKernelEvent, ProcessLedgerError> {
        let process_uuid = self
            .sampled_event_payload
            .get("process_uuid")
            .and_then(Value::as_str)
            .unwrap_or("unknown-process");
        let session_run_id = self
            .sampled_event_payload
            .get("parent_session_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("SR-PROCESS-LEDGER-{}", self.overflow_uuid));
        let payload = json!({
            "event_type": FR_EVT_LEDGER_OVERFLOW,
            "overflow_uuid": self.overflow_uuid.to_string(),
            "overflow_count": self.overflow_count,
            "capacity": self.capacity,
            "dropped_event_kind": self.dropped_event_kind.as_str(),
            "sampled_event_payload": self.sampled_event_payload,
            "emitted_at_utc": self.emitted_at_utc,
        });

        NewKernelEvent::builder(
            format!("KTR-PROCESS-LEDGER-{}", self.overflow_uuid),
            session_run_id,
            KernelEventType::FrEvtLedgerOverflow,
            KernelActor::System(PROCESS_LEDGER_SOURCE_COMPONENT.to_string()),
        )
        .aggregate("process_lifecycle", process_uuid.to_string())
        .idempotency_key(format!(
            "{FR_EVT_LEDGER_OVERFLOW}:{}:{}",
            process_uuid, self.overflow_uuid
        ))
        .correlation_id(self.overflow_uuid.to_string())
        .source_component(PROCESS_LEDGER_SOURCE_COMPONENT)
        .payload(payload)
        .build()
        .map_err(|error| ProcessLedgerError::Event(error.to_string()))
    }
}

/// The identity bookkeeping a queued row triggers once the writer has actually
/// accepted it: a START publishes its identity for the eventual terminal owner,
/// a STOP releases it.
enum AcceptedEventIdentity {
    Start(Box<ProcessStart>),
    Stop(Uuid),
}

impl AcceptedEventIdentity {
    fn of(event: &LedgerEvent) -> Self {
        match event {
            LedgerEvent::Start(start) => Self::Start(Box::new(start.clone())),
            LedgerEvent::Stop(stop) => Self::Stop(stop.process_uuid),
        }
    }
}

/// One accepted writer row plus an optional acknowledgement that resolves only
/// after the row's complete store batch has committed successfully.
struct LedgerWriteRequest {
    event: LedgerEvent,
    durable_ack: Option<oneshot::Sender<Result<(), String>>>,
    stop_authorized: Option<Arc<AtomicBool>>,
}

impl LedgerWriteRequest {
    fn unacknowledged(event: LedgerEvent) -> Self {
        Self {
            event,
            durable_ack: None,
            stop_authorized: None,
        }
    }

    fn acknowledged(
        event: LedgerEvent,
        durable_ack: oneshot::Sender<Result<(), String>>,
        stop_authorized: Arc<AtomicBool>,
    ) -> Self {
        Self {
            event,
            durable_ack: Some(durable_ack),
            stop_authorized: Some(stop_authorized),
        }
    }

    fn lifecycle_start(event: LedgerEvent, stop_authorized: Arc<AtomicBool>) -> Self {
        Self {
            event,
            durable_ack: None,
            stop_authorized: Some(stop_authorized),
        }
    }

    fn lifecycle_stop(event: LedgerEvent, stop_authorized: Arc<AtomicBool>) -> Self {
        Self {
            event,
            durable_ack: None,
            stop_authorized: Some(stop_authorized),
        }
    }
}

/// Awaitable proof that one accepted ledger row reached the authoritative
/// [`ProcessLedgerStore`]. Queue acceptance alone is not durability.
pub struct ProcessLedgerDurabilityAck {
    receiver: oneshot::Receiver<Result<(), String>>,
    process_uuid: Uuid,
    event_kind: LedgerEventKind,
}

impl ProcessLedgerDurabilityAck {
    pub async fn wait_unbounded(self) -> Result<(), ProcessLedgerError> {
        match self.receiver.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => Err(ProcessLedgerError::DurabilityRejected {
                event_kind: self.event_kind.as_str().to_string(),
                process_uuid: self.process_uuid,
                reason,
            }),
            Err(_closed) => Err(ProcessLedgerError::DurabilityAckLost {
                event_kind: self.event_kind.as_str().to_string(),
                process_uuid: self.process_uuid,
            }),
        }
    }

    pub async fn wait(self, timeout: Duration) -> Result<(), ProcessLedgerError> {
        match time::timeout(timeout, self.receiver).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(reason))) => Err(ProcessLedgerError::DurabilityRejected {
                event_kind: self.event_kind.as_str().to_string(),
                process_uuid: self.process_uuid,
                reason,
            }),
            Ok(Err(_closed)) => Err(ProcessLedgerError::DurabilityAckLost {
                event_kind: self.event_kind.as_str().to_string(),
                process_uuid: self.process_uuid,
            }),
            Err(_elapsed) => Err(ProcessLedgerError::DurabilityAckTimeout {
                event_kind: self.event_kind.as_str().to_string(),
                process_uuid: self.process_uuid,
                timeout_ms: timeout.as_millis(),
            }),
        }
    }
}

/// Capacity reserved for one complete resource lifecycle before that resource
/// is opened. Neither permit has emitted a row yet.
///
/// The START and STOP permits are owned (not borrowed from a `LedgerBatcher`),
/// so the STOP guarantee can travel with a long-lived runtime or subprocess.
/// Dropping an unused reservation returns both slots without fabricating rows.
pub struct ReservedProcessLifecycle {
    start_permit: Option<OwnedPermit<LedgerWriteRequest>>,
    stop_permit: Option<OwnedPermit<LedgerWriteRequest>>,
    runtime_owner: Option<super::ProcessRuntimeOwner>,
    admission: RowAdmission,
}

/// Queue authority reserved before a reclaimer is allowed to terminate an
/// owned process. Committing the reservation returns store-level durability
/// acknowledgement; merely consuming the permit is not reported as STOP.
pub struct ReservedProcessStop {
    permit: Option<OwnedPermit<LedgerWriteRequest>>,
    admission: RowAdmission,
    recorded_starts: Arc<std::sync::Mutex<HashMap<Uuid, ProcessStart>>>,
}

impl ReservedProcessStop {
    pub fn commit_with_durable_ack(
        mut self,
        stop: ProcessStop,
    ) -> Result<ProcessLedgerDurabilityAck, ProcessLedgerError> {
        let event = LedgerEvent::Stop(stop);
        self.admission.admit(&event)?;
        let permit = self.permit.take().ok_or_else(|| {
            ProcessLedgerError::InvalidConfig(
                "reserved process STOP is missing its queue permit".to_string(),
            )
        })?;
        let process_uuid = event.process_uuid();
        let (durable_ack, receiver) = oneshot::channel();
        permit.send(LedgerWriteRequest::acknowledged(
            event,
            durable_ack,
            Arc::new(AtomicBool::new(true)),
        ));
        // Every accepted STOP releases the START identity, whichever way it was queued.
        self.recorded_starts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&process_uuid);
        Ok(ProcessLedgerDurabilityAck {
            receiver,
            process_uuid,
            event_kind: LedgerEventKind::Stop,
        })
    }
}

impl ReservedProcessLifecycle {
    /// Emit the real START after the resource has a real identity. Both permits
    /// were accepted before resource access, so this transition cannot observe
    /// a later full/closed queue.
    pub fn begin(
        mut self,
        mut start: ProcessStart,
    ) -> Result<ActiveProcessLifecycle, ProcessLedgerError> {
        if start.runtime_owner.is_none() {
            start.runtime_owner = self.runtime_owner.clone();
        }
        // A refused START creates no lifecycle, so nothing can publish a STOP for it.
        self.admission.admit(&LedgerEvent::Start(start.clone()))?;
        let start_permit = self.start_permit.take().ok_or_else(|| {
            ProcessLedgerError::InvalidConfig(
                "reserved lifecycle is missing its START permit".to_string(),
            )
        })?;
        let stop_permit = self.stop_permit.take().ok_or_else(|| {
            ProcessLedgerError::InvalidConfig(
                "reserved lifecycle is missing its STOP permit".to_string(),
            )
        })?;
        let stop_authorized = Arc::new(AtomicBool::new(true));
        start_permit.send(LedgerWriteRequest::lifecycle_start(
            LedgerEvent::Start(start.clone()),
            Arc::clone(&stop_authorized),
        ));
        Ok(ActiveProcessLifecycle {
            start,
            stop_permit: std::sync::Mutex::new(Some(stop_permit)),
            queued_stop: std::sync::Mutex::new(None),
            left_open_for_reconciliation: AtomicBool::new(false),
            stop_durability_unconfirmed: AtomicBool::new(false),
            auto_stop_on_drop: true,
            stop_authorized,
        })
    }

    /// Begin the lifecycle while returning a store-level START acknowledgement.
    /// STOP authority remains disabled until the store confirms the START. A
    /// timeout, lost acknowledgement, or identity rejection therefore leaves
    /// the START open for reconciliation instead of risking a false STOP.
    pub fn begin_with_durable_ack(
        mut self,
        mut start: ProcessStart,
    ) -> Result<(ActiveProcessLifecycle, ProcessLedgerDurabilityAck), ProcessLedgerError> {
        if start.runtime_owner.is_none() {
            start.runtime_owner = self.runtime_owner.clone();
        }
        // A refused START creates no lifecycle, so nothing can publish a STOP for it.
        self.admission.admit(&LedgerEvent::Start(start.clone()))?;
        let start_permit = self.start_permit.take().ok_or_else(|| {
            ProcessLedgerError::InvalidConfig(
                "reserved lifecycle is missing its START permit".to_string(),
            )
        })?;
        let stop_permit = self.stop_permit.take().ok_or_else(|| {
            ProcessLedgerError::InvalidConfig(
                "reserved lifecycle is missing its STOP permit".to_string(),
            )
        })?;
        let (durable_ack, receiver) = oneshot::channel();
        let process_uuid = start.process_uuid;
        let stop_authorized = Arc::new(AtomicBool::new(false));
        start_permit.send(LedgerWriteRequest::acknowledged(
            LedgerEvent::Start(start.clone()),
            durable_ack,
            Arc::clone(&stop_authorized),
        ));
        Ok((
            ActiveProcessLifecycle {
                start,
                stop_permit: std::sync::Mutex::new(Some(stop_permit)),
                queued_stop: std::sync::Mutex::new(None),
                left_open_for_reconciliation: AtomicBool::new(false),
                stop_durability_unconfirmed: AtomicBool::new(false),
                // Queue acceptance is not authority. Until the caller observes
                // the durable ACK, Drop must conservatively leave the lifecycle
                // open instead of fabricating a STOP for a START that may have
                // been rejected as an identity conflict.
                auto_stop_on_drop: false,
                stop_authorized,
            },
            ProcessLedgerDurabilityAck {
                receiver,
                process_uuid,
                event_kind: LedgerEventKind::Start,
            },
        ))
    }

    pub(crate) fn with_runtime_owner(mut self, owner: Option<super::ProcessRuntimeOwner>) -> Self {
        self.runtime_owner = owner;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopRecordOutcome {
    Recorded,
    AlreadyStopped,
    LeftOpenForReconciliation,
    /// The STOP was queued, but the caller lost or timed out waiting for the
    /// store verdict. It may still commit later; this is never a graceful-
    /// shutdown proof and is distinct from a STOP deliberately not published.
    DurabilityUnconfirmed,
}

/// A STARTed lifecycle with capacity for exactly one matching STOP held for its
/// complete lifetime.
///
/// The mutex serializes concurrent shutdown callers. The first caller consumes
/// the reserved STOP permit synchronously; later callers distinguish
/// `AlreadyStopped` from `LeftOpenForReconciliation`, never reporting a
/// graceful success after another path deliberately abandoned STOP authority.
pub struct ActiveProcessLifecycle {
    start: ProcessStart,
    stop_permit: std::sync::Mutex<Option<OwnedPermit<LedgerWriteRequest>>>,
    queued_stop: std::sync::Mutex<Option<ProcessStop>>,
    left_open_for_reconciliation: AtomicBool,
    stop_durability_unconfirmed: AtomicBool,
    auto_stop_on_drop: bool,
    stop_authorized: Arc<AtomicBool>,
}

impl ActiveProcessLifecycle {
    pub fn process_uuid(&self) -> Uuid {
        self.start.process_uuid
    }

    pub fn start(&self) -> &ProcessStart {
        &self.start
    }

    pub(crate) fn queued_stop(&self) -> Option<ProcessStop> {
        let _permit = self.stop_permit.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.queued_stop.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    pub fn stop(
        &self,
        exit_code: Option<i32>,
        reason: &str,
    ) -> Result<StopRecordOutcome, ProcessLedgerError> {
        let mut permit = match self.stop_permit.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(permit) = permit.take() else {
            return Ok(
                if self.left_open_for_reconciliation.load(Ordering::SeqCst) {
                    StopRecordOutcome::LeftOpenForReconciliation
                } else {
                    StopRecordOutcome::AlreadyStopped
                },
            );
        };
        if !self.stop_authorized.load(Ordering::SeqCst) {
            self.left_open_for_reconciliation
                .store(true, Ordering::SeqCst);
            drop(permit);
            return Ok(StopRecordOutcome::LeftOpenForReconciliation);
        }
        let stop = ProcessStop::from_start(&self.start, exit_code).with_stop_reason(reason);
        *self.queued_stop.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stop.clone());
        permit.send(LedgerWriteRequest::lifecycle_stop(
            LedgerEvent::Stop(stop),
            Arc::clone(&self.stop_authorized),
        ));
        Ok(StopRecordOutcome::Recorded)
    }

    /// Publish the matching STOP and wait until the authoritative store has
    /// durably accepted it.
    ///
    /// Queue acceptance is not a graceful-shutdown proof. Runtime and process
    /// owners that are about to release their last liveness handle must use
    /// this transition and retain ownership until it returns `Recorded`.
    /// Store rejection marks the lifecycle open for reconciliation. Timeout or
    /// writer-ack loss is recorded separately as durability-unconfirmed because
    /// the already-queued STOP may still commit later. Neither state is a
    /// graceful-shutdown proof.
    pub async fn stop_with_durable_ack(
        &self,
        exit_code: Option<i32>,
        reason: &str,
        timeout: Duration,
    ) -> Result<StopRecordOutcome, ProcessLedgerError> {
        self.stop_with_metadata_and_durable_ack(exit_code, reason, &serde_json::Map::new(), timeout)
            .await
    }

    /// [`Self::stop_with_durable_ack`] with entries added to the metadata of the STOP.
    pub(crate) async fn stop_with_metadata_and_durable_ack(
        &self,
        exit_code: Option<i32>,
        reason: &str,
        added_metadata: &serde_json::Map<String, serde_json::Value>,
        timeout: Duration,
    ) -> Result<StopRecordOutcome, ProcessLedgerError> {
        let durable_ack = {
            let mut permit = match self.stop_permit.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let Some(permit) = permit.take() else {
                return Ok(if self.stop_durability_unconfirmed.load(Ordering::SeqCst) {
                    StopRecordOutcome::DurabilityUnconfirmed
                } else if self.left_open_for_reconciliation.load(Ordering::SeqCst) {
                    StopRecordOutcome::LeftOpenForReconciliation
                } else {
                    StopRecordOutcome::AlreadyStopped
                });
            };
            if !self.stop_authorized.load(Ordering::SeqCst) {
                self.left_open_for_reconciliation
                    .store(true, Ordering::SeqCst);
                drop(permit);
                return Ok(StopRecordOutcome::LeftOpenForReconciliation);
            }

            let stop = ProcessStop::from_start(&self.start, exit_code)
                .with_stop_reason(reason)
                .with_added_metadata(added_metadata);
            let process_uuid = stop.process_uuid;
            let (durable_ack, receiver) = oneshot::channel();
            *self.queued_stop.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stop.clone());
            permit.send(LedgerWriteRequest::acknowledged(
                LedgerEvent::Stop(stop),
                durable_ack,
                Arc::clone(&self.stop_authorized),
            ));
            ProcessLedgerDurabilityAck {
                receiver,
                process_uuid,
                event_kind: LedgerEventKind::Stop,
            }
        };

        match durable_ack.wait(timeout).await {
            Ok(()) => Ok(StopRecordOutcome::Recorded),
            Err(error) => {
                if matches!(error, ProcessLedgerError::DurabilityRejected { .. }) {
                    self.left_open_for_reconciliation
                        .store(true, Ordering::SeqCst);
                } else {
                    self.stop_durability_unconfirmed
                        .store(true, Ordering::SeqCst);
                }
                Err(error)
            }
        }
    }

    /// Relinquish the reserved STOP permit without recording a STOP row.
    ///
    /// This is intentionally narrow: callers use it when they cannot prove the
    /// owned resource has stopped. Leaving the START row open lets the
    /// authoritative reconciliation path classify it after the real liveness
    /// signal disappears instead of publishing a false clean shutdown. The
    /// mutex serializes this transition with [`Self::stop`]; exactly one path
    /// consumes the permit.
    pub fn leave_open_for_reconciliation(&self) -> bool {
        let mut permit = match self.stop_permit.lock() {
            Ok(permit) => permit,
            Err(poisoned) => poisoned.into_inner(),
        };
        let left_open = permit.take().is_some();
        if left_open {
            self.left_open_for_reconciliation
                .store(true, Ordering::SeqCst);
        }
        left_open
    }
}

impl Drop for ActiveProcessLifecycle {
    fn drop(&mut self) {
        let permit = match self.stop_permit.get_mut() {
            Ok(permit) => permit,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(permit) = permit.take() {
            if !self.auto_stop_on_drop || !self.stop_authorized.load(Ordering::SeqCst) {
                return;
            }
            let stop = ProcessStop::from_start(&self.start, None)
                .with_stop_reason("reserved-lifecycle-holder-dropped");
            permit.send(LedgerWriteRequest::lifecycle_stop(
                LedgerEvent::Stop(stop),
                Arc::clone(&self.stop_authorized),
            ));
        }
    }
}

pub struct ProcessLedgerWriter {
    sender: Sender<LedgerWriteRequest>,
    overflow_sink: Arc<dyn ProcessLedgerOverflowSink>,
    degraded: Arc<AtomicBool>,
    overflow_count: Arc<AtomicU64>,
    flush_failures: Arc<FlushFailures>,
    capacity: usize,
    close_notify: Arc<Notify>,
    flush_requests: mpsc::UnboundedSender<oneshot::Sender<bool>>,
    recorded_starts: Arc<std::sync::Mutex<HashMap<Uuid, ProcessStart>>>,
    admission: RowAdmission,
}

impl ProcessLedgerWriter {
    pub fn spawn(
        store: Arc<dyn ProcessLedgerStore>,
        overflow_sink: Arc<dyn ProcessLedgerOverflowSink>,
        config: WriterConfig,
    ) -> (Self, JoinHandle<Result<(), ProcessLedgerError>>) {
        let config = config
            .validate()
            .expect("ProcessLedgerWriter::spawn received invalid WriterConfig");
        let (sender, receiver) = mpsc::channel(config.capacity);
        let degraded = Arc::new(AtomicBool::new(false));
        let overflow_count = Arc::new(AtomicU64::new(0));
        let close_notify = Arc::new(Notify::new());
        let flush_failures = Arc::new(FlushFailures::default());
        let (flush_requests, flush_requested) = mpsc::unbounded_channel();
        let writer = Self {
            sender,
            flush_requests,
            overflow_sink: Arc::clone(&overflow_sink),
            degraded: Arc::clone(&degraded),
            overflow_count: Arc::clone(&overflow_count),
            flush_failures: Arc::clone(&flush_failures),
            capacity: config.capacity,
            close_notify: Arc::clone(&close_notify),
            recorded_starts: Arc::new(std::sync::Mutex::new(HashMap::new())),
            admission: RowAdmission::new(store.row_admission()),
        };
        let join = tokio::spawn(run_writer(
            receiver,
            store,
            overflow_sink,
            config,
            degraded,
            overflow_count,
            flush_failures,
            close_notify,
            flush_requested,
        ));
        (writer, join)
    }

    pub fn new_manual(
        capacity: usize,
        overflow_sink: Arc<dyn ProcessLedgerOverflowSink>,
    ) -> Result<(Self, ProcessLedgerDrain), ProcessLedgerError> {
        let config = WriterConfig {
            capacity,
            // The caller gives no batch size, so a small queue lowers the default.
            batch_size: PROCESS_LEDGER_DEFAULT_BATCH_SIZE.min(capacity),
            ..WriterConfig::default()
        }
        .validate()?;
        Self::new_manual_with_config(config, overflow_sink)
    }

    pub fn new_manual_with_config(
        config: WriterConfig,
        overflow_sink: Arc<dyn ProcessLedgerOverflowSink>,
    ) -> Result<(Self, ProcessLedgerDrain), ProcessLedgerError> {
        let config = config.validate()?;
        let (sender, receiver) = mpsc::channel(config.capacity);
        let degraded = Arc::new(AtomicBool::new(false));
        let flush_failures = Arc::new(FlushFailures::default());
        let writer = Self {
            sender,
            // No loop reads it: a manual drain has its own flush.
            flush_requests: mpsc::unbounded_channel().0,
            overflow_sink,
            degraded: Arc::clone(&degraded),
            overflow_count: Arc::new(AtomicU64::new(0)),
            flush_failures: Arc::clone(&flush_failures),
            capacity: config.capacity,
            close_notify: Arc::new(Notify::new()),
            recorded_starts: Arc::new(std::sync::Mutex::new(HashMap::new())),
            // No store is known before the first manual drain.
            admission: RowAdmission::new(admit_every_row()),
        };
        let drain = ProcessLedgerDrain {
            receiver: Mutex::new(receiver),
            retained_batch: Mutex::new(Vec::new()),
            degraded,
            flush_failures,
            batch_size: config.batch_size,
        };
        Ok((writer, drain))
    }

    /// Reserve one lossless STOP slot before a reclaim kill begins.
    ///
    /// Full and closed queues fail synchronously, so the caller can release its
    /// fenced claim without touching the process. The permit remains owned
    /// across a slow kill and cannot be displaced by unrelated writer traffic.
    pub fn try_reserve_reclaim_stop(&self) -> Result<ReservedProcessStop, ProcessLedgerError> {
        match self.sender.clone().try_reserve_owned() {
            Ok(permit) => Ok(ReservedProcessStop {
                permit: Some(permit),
                admission: self.admission.clone(),
                recorded_starts: Arc::clone(&self.recorded_starts),
            }),
            Err(TrySendError::Full(_sender)) => {
                mark_degraded(&self.degraded);
                Err(ProcessLedgerError::EnqueueDropped(format!(
                    "could not reserve reclaim STOP in ledger writer capacity {}; writer is full",
                    self.capacity
                )))
            }
            Err(TrySendError::Closed(_sender)) => {
                mark_degraded(&self.degraded);
                Err(ProcessLedgerError::EnqueueDropped(format!(
                    "could not reserve reclaim STOP in ledger writer capacity {}; writer channel is closed",
                    self.capacity
                )))
            }
        }
    }

    pub fn append_start(&self, event: ProcessStart) -> Result<(), ProcessLedgerError> {
        self.enqueue(LedgerEvent::Start(event))
    }

    pub fn append_stop(&self, event: ProcessStop) -> Result<(), ProcessLedgerError> {
        self.enqueue(LedgerEvent::Stop(event))
    }

    pub fn append_start_lossless(&self, event: ProcessStart) -> Result<(), ProcessLedgerError> {
        self.enqueue_lossless(LedgerEvent::Start(event))
    }

    pub fn append_stop_lossless(&self, event: ProcessStop) -> Result<(), ProcessLedgerError> {
        self.enqueue_lossless(LedgerEvent::Stop(event))
    }

    /// Atomically acquire START+STOP queue authority for `count` resources.
    ///
    /// Tokio exposes owned permits one at a time. This method makes the set
    /// all-or-none by retaining every acquired permit locally and dropping the
    /// complete partial set on the first failure. No event has been emitted at
    /// that point, so a failed preflight has zero lifecycle side effects.
    pub fn try_reserve_lifecycles(
        &self,
        count: usize,
    ) -> Result<Vec<ReservedProcessLifecycle>, ProcessLedgerError> {
        if count == 0 {
            return Err(ProcessLedgerError::InvalidConfig(
                "lifecycle reservation count must be greater than zero".to_string(),
            ));
        }
        let permit_count = count.checked_mul(2).ok_or_else(|| {
            ProcessLedgerError::InvalidConfig(
                "lifecycle reservation count overflowed usize".to_string(),
            )
        })?;
        if permit_count > self.capacity {
            mark_degraded(&self.degraded);
            return Err(ProcessLedgerError::EnqueueDropped(format!(
                "could not atomically reserve {permit_count} lifecycle rows for {count} resources in ledger writer capacity {}; writer is undersized",
                self.capacity
            )));
        }
        let mut permits = Vec::with_capacity(permit_count);
        for _ in 0..permit_count {
            match self.sender.clone().try_reserve_owned() {
                Ok(permit) => permits.push(permit),
                Err(TrySendError::Full(_sender)) => {
                    mark_degraded(&self.degraded);
                    return Err(ProcessLedgerError::EnqueueDropped(format!(
                        "could not atomically reserve {permit_count} lifecycle rows for {count} resources in ledger writer capacity {}; writer is full or undersized",
                        self.capacity
                    )));
                }
                Err(TrySendError::Closed(_sender)) => {
                    mark_degraded(&self.degraded);
                    return Err(ProcessLedgerError::EnqueueDropped(format!(
                        "could not atomically reserve {permit_count} lifecycle rows for {count} resources in ledger writer capacity {}; writer channel is closed",
                        self.capacity
                    )));
                }
            }
        }

        let mut permits = permits.into_iter();
        let mut lifecycles = Vec::with_capacity(count);
        for _ in 0..count {
            let start_permit = permits.next().ok_or_else(|| {
                ProcessLedgerError::InvalidConfig(
                    "complete lifecycle reservation lost a START permit".to_string(),
                )
            })?;
            let stop_permit = permits.next().ok_or_else(|| {
                ProcessLedgerError::InvalidConfig(
                    "complete lifecycle reservation lost a STOP permit".to_string(),
                )
            })?;
            lifecycles.push(ReservedProcessLifecycle {
                start_permit: Some(start_permit),
                stop_permit: Some(stop_permit),
                runtime_owner: None,
                admission: self.admission.clone(),
            });
        }
        Ok(lifecycles)
    }

    /// Bounded backpressure-aware STOP enqueue for graceful shutdown.
    ///
    /// Ordinary spawn-path appends remain non-blocking. Shutdown is different:
    /// the background writer is still alive and may free capacity, so wait for
    /// one permit up to `timeout` before declaring a typed, observable loss.
    /// The caller must invoke this before [`Self::begin_close`].
    pub async fn append_stop_lossless_bounded(
        &self,
        event: ProcessStop,
        timeout: Duration,
    ) -> Result<(), ProcessLedgerError> {
        self.enqueue_lossless_bounded(LedgerEvent::Stop(event), timeout)
            .await
    }

    /// WP-1 MT-013 (F1 graceful shutdown): signal the spawned writer loop to
    /// close. The loop closes its receiving half (no more rows accepted), drains
    /// everything already buffered to the store, then returns so its `JoinHandle`
    /// resolves. Idempotent and safe to call from any `LedgerBatcher` clone; a
    /// no-op for the manual-drain writer (which runs no loop).
    pub fn begin_close(&self) {
        self.close_notify.notify_one();
    }

    /// Asks the writer loop to store the rows that wait now, and leaves it open. `Some(true)`: none of
    /// them waits any more. `Some(false)`: the store failed and the loop keeps the rows. `None`: no loop.
    pub(crate) async fn flush_queued(&self) -> Option<bool> {
        let (done, answer) = oneshot::channel();
        self.flush_requests.send(done).ok()?;
        answer.await.ok()
    }

    pub fn is_degraded(&self) -> bool {
        self.degraded.load(Ordering::SeqCst)
    }

    /// Number of ledger rows this writer failed to flush to the store.
    ///
    /// Non-zero means a `write_batch` call returned an error and the affected
    /// rows were not durably persisted; the loud `tracing::error!` at the
    /// failure site carries the per-row identities.
    pub fn flush_failed_rows(&self) -> u64 {
        self.flush_failures.rows.load(Ordering::SeqCst)
    }

    /// Number of rows this writer refused before the queue. Every one of them reached
    /// its caller as [`ProcessLedgerError::RowRefused`].
    pub fn refused_rows(&self) -> u64 {
        self.admission.refused_rows.load(Ordering::SeqCst)
    }

    /// Whether the store would accept this row, for a caller that must know before it
    /// creates the process. Nothing is queued or counted.
    pub(crate) fn check_row(&self, event: &LedgerEvent) -> Result<(), ProcessLedgerError> {
        self.admission.check(event)
    }

    /// The START identity the writer accepted for `process_uuid`, if its STOP
    /// row has not been accepted yet.
    ///
    /// Terminal owners that did not author the START use this to derive a STOP
    /// whose immutable identity columns match the persisted lifecycle row,
    /// instead of synthesizing one the authoritative upsert must reject.
    pub fn recorded_start(&self, process_uuid: Uuid) -> Option<ProcessStart> {
        self.recorded_starts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&process_uuid)
            .cloned()
    }

    /// Track the accepted START identity, or release it once its STOP row has
    /// been accepted. Called only after the row is actually in the queue, so a
    /// dropped row never leaves a phantom identity behind.
    fn index_accepted_event(&self, indexed: AcceptedEventIdentity) {
        let mut recorded = self
            .recorded_starts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match indexed {
            AcceptedEventIdentity::Start(start) => {
                let process_uuid = start.process_uuid;
                if recorded.len() >= PROCESS_LEDGER_START_INDEX_CAPACITY
                    && !recorded.contains_key(&process_uuid)
                {
                    tracing::warn!(
                        target: PROCESS_LEDGER_SOURCE_COMPONENT,
                        event = "ledger_start_index_saturated",
                        process_uuid = %process_uuid,
                        capacity = PROCESS_LEDGER_START_INDEX_CAPACITY,
                        "in-flight START identity index is saturated; this lifecycle's terminal owner must supply its own START identity"
                    );
                    return;
                }
                recorded.insert(process_uuid, *start);
            }
            AcceptedEventIdentity::Stop(process_uuid) => {
                recorded.remove(&process_uuid);
            }
        }
    }

    fn enqueue(&self, event: LedgerEvent) -> Result<(), ProcessLedgerError> {
        self.admission.admit(&event)?;
        let indexed = AcceptedEventIdentity::of(&event);
        match self
            .sender
            .try_send(LedgerWriteRequest::unacknowledged(event))
        {
            Ok(()) => {
                self.index_accepted_event(indexed);
                Ok(())
            }
            Err(TrySendError::Full(request)) | Err(TrySendError::Closed(request)) => {
                mark_degraded(&self.degraded);
                emit_overflow(
                    self.overflow_sink.as_ref(),
                    &self.overflow_count,
                    self.capacity,
                    request.event,
                )?;
                Ok(())
            }
        }
    }

    fn enqueue_lossless(&self, event: LedgerEvent) -> Result<(), ProcessLedgerError> {
        self.admission.admit(&event)?;
        let event_kind = event.kind();
        let process_uuid = event.process_uuid();
        let indexed = AcceptedEventIdentity::of(&event);
        match self
            .sender
            .try_send(LedgerWriteRequest::unacknowledged(event))
        {
            Ok(()) => {
                self.index_accepted_event(indexed);
                Ok(())
            }
            Err(error) => {
                // A full queue and a closed queue are different operational
                // faults: the first is backpressure against a live writer, the
                // second means no ledger consumer exists at all. Reporting both
                // as "capacity N" sends operators after phantom backpressure.
                let (request, cause) = match error {
                    TrySendError::Full(request) => (request, "ledger writer queue is full"),
                    TrySendError::Closed(request) => (
                        request,
                        "ledger writer channel is closed; no ledger consumer is running",
                    ),
                };
                mark_degraded(&self.degraded);
                emit_overflow(
                    self.overflow_sink.as_ref(),
                    &self.overflow_count,
                    self.capacity,
                    request.event,
                )?;
                Err(ProcessLedgerError::EnqueueDropped(format!(
                    "{} row for process_uuid {process_uuid} was not accepted by ledger writer capacity {}: {cause}",
                    event_kind.as_str(),
                    self.capacity
                )))
            }
        }
    }

    async fn enqueue_lossless_bounded(
        &self,
        event: LedgerEvent,
        timeout: Duration,
    ) -> Result<(), ProcessLedgerError> {
        self.admission.admit(&event)?;
        let event_kind = event.kind();
        let process_uuid = event.process_uuid();
        let indexed = AcceptedEventIdentity::of(&event);
        match time::timeout(timeout, self.sender.reserve()).await {
            Ok(Ok(permit)) => {
                permit.send(LedgerWriteRequest::unacknowledged(event));
                self.index_accepted_event(indexed);
                Ok(())
            }
            outcome => {
                mark_degraded(&self.degraded);
                emit_overflow(
                    self.overflow_sink.as_ref(),
                    &self.overflow_count,
                    self.capacity,
                    event,
                )?;
                let cause = match outcome {
                    Ok(Err(_)) => "ledger writer channel closed",
                    Err(_) => "timed out waiting for ledger writer capacity",
                    Ok(Ok(_)) => unreachable!("successful permit handled above"),
                };
                Err(ProcessLedgerError::EnqueueDropped(format!(
                    "{} row for process_uuid {process_uuid} was not accepted by ledger writer capacity {} after {} ms: {cause}",
                    event_kind.as_str(),
                    self.capacity,
                    timeout.as_millis()
                )))
            }
        }
    }
}

impl Drop for ProcessLedgerWriter {
    fn drop(&mut self) {
        clear_degraded(&self.degraded);
    }
}

pub struct ProcessLedgerDrain {
    receiver: Mutex<Receiver<LedgerWriteRequest>>,
    retained_batch: Mutex<Vec<LedgerWriteRequest>>,
    degraded: Arc<AtomicBool>,
    flush_failures: Arc<FlushFailures>,
    batch_size: usize,
}

impl ProcessLedgerDrain {
    /// Rows of other processes are stored even when an identity conflict refuses one row.
    /// The first conflict is returned after them; any other store error ends the drain.
    pub async fn drain_available_to<S>(&self, store: Arc<S>) -> Result<(), ProcessLedgerError>
    where
        S: ProcessLedgerStore,
    {
        let mut first_conflict = None;
        let drained = self.drain_past_conflicts(&store, &mut first_conflict).await;
        match first_conflict {
            Some(conflict) => Err(conflict),
            None => drained,
        }
    }

    async fn drain_past_conflicts<S>(
        &self,
        store: &Arc<S>,
        first_conflict: &mut Option<ProcessLedgerError>,
    ) -> Result<(), ProcessLedgerError>
    where
        S: ProcessLedgerStore,
    {
        let mut receiver = self.receiver.lock().await;
        let mut batch = self.retained_batch.lock().await;
        self.flush_batch_observed(store, &mut batch, first_conflict).await?;
        while let Ok(mut event) = receiver.try_recv() {
                if rejected_lifecycle_stop(&event) {
                    if let Some(ack) = event.durable_ack.take() {
                        let _ = ack.send(Err("lifecycle START has no durable STOP authority".to_string()));
                    }
                    continue;
                }
            batch.push(event);
            if batch.len() >= self.batch_size {
                self.flush_batch_observed(store, &mut batch, first_conflict).await?;
            }
        }
        self.flush_batch_observed(store, &mut batch, first_conflict).await
    }

    /// Number of ledger rows this drain failed to flush to the store.
    pub fn flush_failed_rows(&self) -> u64 {
        self.flush_failures.rows.load(Ordering::SeqCst)
    }

    /// Flush helper that propagates store errors (preserving the manual-drain
    /// contract) but records the loss observably before returning the error, so
    /// even the propagating path is never silent. An identity conflict is kept in
    /// `first_conflict` instead, so the rest of the queue is still drained.
    async fn flush_batch_observed<S>(
        &self,
        store: &Arc<S>,
        batch: &mut Vec<LedgerWriteRequest>,
        first_conflict: &mut Option<ProcessLedgerError>,
    ) -> Result<(), ProcessLedgerError>
    where
        S: ProcessLedgerStore,
    {
        flush_past_conflicts(
            store,
            batch,
            &self.degraded,
            &self.flush_failures,
            first_conflict,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_writer(
    mut receiver: Receiver<LedgerWriteRequest>,
    store: Arc<dyn ProcessLedgerStore>,
    _overflow_sink: Arc<dyn ProcessLedgerOverflowSink>,
    config: WriterConfig,
    degraded: Arc<AtomicBool>,
    _overflow_count: Arc<AtomicU64>,
    flush_failures: Arc<FlushFailures>,
    close_notify: Arc<Notify>,
    mut flush_requested: mpsc::UnboundedReceiver<oneshot::Sender<bool>>,
) -> Result<(), ProcessLedgerError> {
    let mut ticker = time::interval_at(
        time::Instant::now() + config.flush_interval,
        config.flush_interval,
    );
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // `batch` owns rows that this writer has already accepted. A transient
    // store failure must never turn those accepted rows into an internal
    // overflow. Bound the retained set at `capacity` and stop receiving while
    // it is full; the mpsc channel then provides backpressure while ticks (or a
    // close request) retry the exact retained rows.
    let mut batch = Vec::with_capacity(config.capacity);
    let mut receiver_drained = false;
    let mut terminal_rejection = None;

    loop {
        if receiver_drained && batch.is_empty() {
            break;
        }

        tokio::select! {
            maybe_event = receiver.recv(), if !receiver_drained && batch.len() < config.capacity => {
                let Some(mut event) = maybe_event else {
                    receiver_drained = true;
                    let _ = flush_past_conflicts(&store, &mut batch, &degraded, &flush_failures, &mut terminal_rejection).await;
                    continue;
                };
                if rejected_lifecycle_stop(&event) {
                    if let Some(ack) = event.durable_ack.take() {
                        let _ = ack.send(Err("lifecycle START has no durable STOP authority".to_string()));
                    }
                    continue;
                }
                let requires_durable_ack = event.durable_ack.is_some();
                batch.push(event);
                if requires_durable_ack || batch.len() >= config.batch_size {
                    // The background writer must keep running across transient
                    // store failures. The failed batch stays retained and the
                    // receive branch is disabled once it reaches `capacity`.
                    let _ = flush_past_conflicts(&store, &mut batch, &degraded, &flush_failures, &mut terminal_rejection).await;
                }
            }
            _ = ticker.tick() => {
                let _ = flush_past_conflicts(&store, &mut batch, &degraded, &flush_failures, &mut terminal_rejection).await;
            }
            Some(done) = flush_requested.recv() => {
                // Only the rows that wait now, so a producer that goes on cannot prolong it.
                let mut waiting = receiver.len();
                let stored = loop {
                    while waiting > 0 && batch.len() < config.capacity {
                        let Ok(mut event) = receiver.try_recv() else { waiting = 0; break };
                        waiting -= 1;
                        if rejected_lifecycle_stop(&event) {
                            if let Some(ack) = event.durable_ack.take() {
                                let _ = ack.send(Err("lifecycle START has no durable STOP authority".to_string()));
                            }
                            continue;
                        }
                        batch.push(event);
                    }
                    let flushed = flush_past_conflicts(&store, &mut batch, &degraded, &flush_failures, &mut terminal_rejection).await;
                    if flushed.is_err() || waiting == 0 {
                        break flushed.is_ok();
                    }
                };
                let _ = done.send(stored);
            }
            _ = close_notify.notified() => {
                // WP-1 MT-013 (F1 graceful shutdown): close the receiving half so
                // no new send/reserve calls are accepted. Outstanding owned
                // permits remain valid, so a reserved STOP can still enter the
                // queue. Retry the retained failed batch immediately; after it
                // succeeds, the receive branch drains that queued STOP before
                // `recv()` can report the channel fully drained.
                receiver.close();
                let _ = flush_past_conflicts(&store, &mut batch, &degraded, &flush_failures, &mut terminal_rejection).await;
            }
        }
    }
    match terminal_rejection {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Flush failures of one writer or drain.
#[derive(Debug, Default)]
struct FlushFailures {
    /// Failed rows, counted again on every retry.
    rows: AtomicU64,
    /// Failed attempts since the last successful write.
    attempts: AtomicU64,
}

impl FlushFailures {
    fn count(&self, rows: &[LedgerWriteRequest]) {
        let row_count = rows.len() as u64;
        self.rows.fetch_add(row_count, Ordering::SeqCst);
        GLOBAL_LEDGER_FLUSH_FAILED_ROWS.fetch_add(row_count, Ordering::SeqCst);
    }

    /// The rows an identity conflict refused leave the batch for good. One line per row,
    /// because no later attempt names them again.
    fn record_refused(&self, refused: &[LedgerWriteRequest], error: &ProcessLedgerError) {
        self.count(refused);
        for request in refused {
            let event = &request.event;
            tracing::error!(
                target: PROCESS_LEDGER_SOURCE_COMPONENT,
                event = "ledger_flush_store_failed",
                process_uuid = %event.process_uuid(),
                event_kind = event.kind().as_str(),
                parent_session_id = event.parent_session_id().unwrap_or("unknown-session"),
                error = %error,
                "process ledger flush/store failed; row not durably persisted"
            );
        }
    }

    /// The batch stays retained and can be retried several times per second. One line for
    /// all its rows, at the first and at every power-of-two attempt of an outage; the row
    /// counters stay exact.
    fn record_retained(&self, batch: &[LedgerWriteRequest], error: &ProcessLedgerError) {
        self.count(batch);
        let failure_attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        if !failure_attempt.is_power_of_two() {
            return;
        }
        let sample: Vec<String> = batch
            .iter()
            .take(FLUSH_FAILURE_SAMPLED_ROWS)
            .map(|request| {
                let event = &request.event;
                format!(
                    "{}:{}:{}",
                    event.kind().as_str(),
                    event.process_uuid(),
                    event.parent_session_id().unwrap_or("unknown-session")
                )
            })
            .collect();
        tracing::error!(
            target: PROCESS_LEDGER_SOURCE_COMPONENT,
            event = "ledger_flush_store_failed",
            failure_attempt,
            row_count = batch.len(),
            sampled_rows = ?sample,
            suppressed_row_count = batch.len() - sample.len(),
            error = %error,
            "process ledger flush/store failed; retained batch will retry"
        );
    }

    /// The next outage logs its first attempt again.
    fn written(&self) {
        self.attempts.store(0, Ordering::SeqCst);
    }
}

fn is_identity_conflict(error: &ProcessLedgerError) -> bool {
    matches!(
        error,
        ProcessLedgerError::StartIdentityConflict { .. }
            | ProcessLedgerError::StopIdentityConflict { .. }
    )
}

/// Takes the rows an identity conflict refuses out of `batch`: the named START with the
/// STOPs that got their authority from it, or only the named STOP. The other rows keep
/// their order, their acknowledgement and their STOP authority.
///
/// A conflict that names no row of the batch takes the whole batch. Nothing would change
/// otherwise, and the same refusal would come back on every retry.
fn take_refused_rows(
    batch: &mut Vec<LedgerWriteRequest>,
    conflict: &ProcessLedgerError,
) -> Vec<LedgerWriteRequest> {
    let named = |event: &LedgerEvent| match (event, conflict) {
        (
            LedgerEvent::Start(start),
            ProcessLedgerError::StartIdentityConflict { conflicting_start, .. },
        ) => *start == **conflicting_start,
        (
            LedgerEvent::Stop(stop),
            ProcessLedgerError::StopIdentityConflict { conflicting_stop, .. },
        ) => *stop == **conflicting_stop,
        _ => false,
    };
    let refused_authorities: Vec<Arc<AtomicBool>> = batch
        .iter()
        .filter(|request| matches!(request.event, LedgerEvent::Start(_)) && named(&request.event))
        .filter_map(|request| request.stop_authorized.clone())
        .collect();
    let (refused, kept): (Vec<_>, Vec<_>) = batch.drain(..).partition(|request| {
        named(&request.event)
            || request.stop_authorized.as_ref().is_some_and(|authority| {
                refused_authorities.iter().any(|refused| Arc::ptr_eq(refused, authority))
            })
    });
    if refused.is_empty() {
        return kept;
    }
    batch.extend(kept);
    refused
}

/// Tells the owners of rows the store rejected: no STOP authority for a START, and the
/// error for everyone who waits for the row.
fn reject_rows(rows: &mut [LedgerWriteRequest], error: &ProcessLedgerError) {
    for request in rows {
        if matches!(request.event, LedgerEvent::Start(_)) {
            if let Some(authorized) = request.stop_authorized.as_ref() {
                authorized.store(false, Ordering::SeqCst);
            }
        }
        if let Some(ack) = request.durable_ack.take() {
            let _ = ack.send(Err(error.to_string()));
        }
    }
}

/// Flushes `batch` and repeats at once after an identity conflict, so the rows of other
/// processes do not wait for the next interval. Every conflict takes at least one row out
/// of the batch, so the repeats end. The first conflict stays in `first_conflict`; every
/// other error is returned with the rows retained.
async fn flush_past_conflicts<S>(
    store: &Arc<S>,
    batch: &mut Vec<LedgerWriteRequest>,
    degraded: &Arc<AtomicBool>,
    flush_failures: &FlushFailures,
    first_conflict: &mut Option<ProcessLedgerError>,
) -> Result<(), ProcessLedgerError>
where
    S: ProcessLedgerStore + ?Sized,
{
    while !batch.is_empty() {
        match flush_batch(store, batch, degraded, flush_failures).await {
            Err(error) if is_identity_conflict(&error) => {
                first_conflict.get_or_insert(error);
            }
            flushed => return flushed,
        }
    }
    Ok(())
}

/// One pass: the store writes all of `batch` or nothing.
async fn flush_batch<S>(
    store: &Arc<S>,
    batch: &mut Vec<LedgerWriteRequest>,
    degraded: &Arc<AtomicBool>,
    flush_failures: &FlushFailures,
) -> Result<(), ProcessLedgerError>
where
    S: ProcessLedgerStore + ?Sized,
{
    let events = batch.iter().map(|request| request.event.clone()).collect();
    match store.write_batch(events).await {
        Ok(()) => {
            for mut request in batch.drain(..) {
                if matches!(request.event, LedgerEvent::Start(_)) {
                    if let Some(authorized) = request.stop_authorized.take() {
                        authorized.store(true, Ordering::SeqCst);
                    }
                }
                if let Some(ack) = request.durable_ack.take() {
                    let _ = ack.send(Ok(()));
                }
            }
            flush_failures.written();
            clear_degraded(degraded);
            Ok(())
        }
        Err(error) => {
            if is_identity_conflict(&error) {
                // An immutable identity conflict never succeeds on a retry.
                let mut refused = take_refused_rows(batch, &error);
                reject_rows(&mut refused, &error);
                flush_failures.record_refused(&refused, &error);
            } else {
                if matches!(&error, ProcessLedgerError::ReclaimConflict { .. }) {
                    reject_rows(batch, &error);
                }
                flush_failures.record_retained(batch, &error);
            }
            mark_degraded(degraded);
            Err(error)
        }
    }
}

fn rejected_lifecycle_stop(request: &LedgerWriteRequest) -> bool {
    matches!(request.event, LedgerEvent::Stop(_))
        && request
            .stop_authorized
            .as_ref()
            .is_some_and(|authorized| !authorized.load(Ordering::SeqCst))
}


fn emit_overflow(
    sink: &dyn ProcessLedgerOverflowSink,
    overflow_count: &AtomicU64,
    capacity: usize,
    event: LedgerEvent,
) -> Result<(), ProcessLedgerError> {
    let overflow_count = overflow_count.fetch_add(1, Ordering::SeqCst) + 1;
    let overflow = LedgerOverflowEvent::new(overflow_count, capacity, event);
    sink.emit_overflow(overflow)
        .map_err(|error| ProcessLedgerError::OverflowEmit(error.to_string()))
}

fn mark_degraded(degraded: &AtomicBool) {
    if !degraded.swap(true, Ordering::SeqCst) {
        GLOBAL_DEGRADED_WRITERS.fetch_add(1, Ordering::SeqCst);
    }
}

fn clear_degraded(degraded: &AtomicBool) {
    if degraded.swap(false, Ordering::SeqCst) {
        GLOBAL_DEGRADED_WRITERS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One `kernel_process_lifecycle` record.
///
/// The field set mirrors the SurrealDB `SCHEMAFULL` table definition in
/// `storage/surreal/schema.surql`. The schema's derived mirrors (`process_id`,
/// `spawned_at_utc`, `adapter_id`, `stopped_at_utc`) carry `VALUE` clauses and
/// are computed by the store, so they are deliberately absent here; reads
/// tolerate them because `SurrealValue` ignores unmodelled record fields.
#[derive(Debug, Clone, SurrealValue)]
struct ProcessLifecycleRow {
    process_uuid: Uuid,
    os_pid: Option<i64>,
    parent_session_id: Option<String>,
    parent_process_id: Option<Uuid>,
    sandbox_adapter_id: Option<String>,
    sandbox_internal_id: Option<String>,
    engine_kind: String,
    started_at: DateTime<Utc>,
    stopped_at: Option<DateTime<Utc>>,
    exit_code: Option<i64>,
    stop_reason: Option<String>,
    model_artifact_sha256: Option<String>,
    work_profile_id: Option<String>,
    owner_role: String,
    owner_wp: Option<String>,
    role_id: Option<String>,
    wp_id: Option<String>,
    mt_id: Option<String>,
    sandbox_capabilities_snapshot: Value,
    metadata: Value,
}

impl ProcessLifecycleRow {
    fn from_start(start: &ProcessStart) -> Self {
        Self {
            process_uuid: start.process_uuid,
            os_pid: start.os_pid.map(i64::from),
            parent_session_id: start.parent_session_id.clone(),
            parent_process_id: start.parent_process_id,
            sandbox_adapter_id: start.sandbox_adapter_id.clone(),
            sandbox_internal_id: start.sandbox_internal_id.clone(),
            engine_kind: start.engine_kind.as_str().to_string(),
            started_at: start.started_at,
            stopped_at: None,
            exit_code: None,
            stop_reason: None,
            model_artifact_sha256: start.model_artifact_sha256.clone(),
            work_profile_id: start.work_profile_id.clone(),
            owner_role: start.owner_role.clone(),
            owner_wp: start.owner_wp.clone(),
            role_id: start.role_id.clone(),
            wp_id: start.wp_id.clone(),
            mt_id: start.mt_id.clone(),
            sandbox_capabilities_snapshot: start.sandbox_capabilities_snapshot.clone(),
            metadata: start.metadata_jsonb.clone(),
        }
    }

    fn from_stop(stop: &ProcessStop) -> Self {
        Self {
            process_uuid: stop.process_uuid,
            os_pid: stop.os_pid.map(i64::from),
            parent_session_id: stop.parent_session_id.clone(),
            parent_process_id: stop.parent_process_id,
            sandbox_adapter_id: stop.sandbox_adapter_id.clone(),
            sandbox_internal_id: stop.sandbox_internal_id.clone(),
            engine_kind: stop.engine_kind.as_str().to_string(),
            started_at: stop.started_at,
            stopped_at: Some(stop.stopped_at),
            exit_code: stop.exit_code.map(i64::from),
            stop_reason: stop.stop_reason.clone(),
            model_artifact_sha256: stop.model_artifact_sha256.clone(),
            work_profile_id: stop.work_profile_id.clone(),
            owner_role: stop.owner_role.clone(),
            owner_wp: stop.owner_wp.clone(),
            role_id: stop.role_id.clone(),
            wp_id: stop.wp_id.clone(),
            mt_id: stop.mt_id.clone(),
            sandbox_capabilities_snapshot: stop.sandbox_capabilities_snapshot.clone(),
            metadata: stop.metadata_jsonb.clone(),
        }
    }
}

#[derive(SurrealValue)]
struct ProcessBatchEvent {
    record: RecordId,
    incoming: ProcessLifecycleRow,
    is_start: bool,
    reclaim_claimed_at: Option<DateTime<Utc>>,
    reclaim_expected_reason: Option<String>,
    reclaim_expected_killed_reason: Option<String>,
    inject_failure: bool,
}

#[derive(SurrealValue)]
struct ProcessBatchBindings {
    events: Vec<ProcessBatchEvent>,
}

// One explicit transaction makes a writer batch visible together or not at all.
// START coalesces optional identity fields, keeps the earliest started_at, and
// never touches the terminal triple. STOP replaces the terminal triple while
// preserving START-owned fields. Reclaim STOPs additionally require ownership
// of the current durable sentinel.
const APPLY_PROCESS_BATCH_ATOMIC: &str = r#"
BEGIN TRANSACTION;
FOR $event IN $events {
  LET $outcome = {
    LET $record = $event.record;
    LET $incoming = $event.incoming;
    LET $reclaim_claimed_at = $event.reclaim_claimed_at;
    LET $reclaim_expected_reason = $event.reclaim_expected_reason;
    LET $reclaim_expected_killed_reason = $event.reclaim_expected_killed_reason;
    LET $exact_reclaim_stop = $reclaim_claimed_at != NONE;
    LET $existing = SELECT process_uuid, os_pid, parent_session_id,
        parent_process_id, sandbox_adapter_id, sandbox_internal_id,
        engine_kind, started_at, stopped_at, exit_code, stop_reason,
        model_artifact_sha256, work_profile_id, owner_role, owner_wp,
        role_id, wp_id, mt_id, sandbox_capabilities_snapshot, metadata,
        owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, owner_runtime_instance_id, owner_host_scope_id, owner_lease_schema_id, owner_lease_protocol, owner_lease_address, owner_lease_port, reclaim_claimant_uuid, reclaim_kill_operation_uuid, reclaim_generation, reclaim_claimed_at_unix_ms, reclaim_lease_expires_at_unix_ms, reclaim_state, event_ledger_event_id
        FROM ONLY $record;
    IF $existing = NONE {
        IF $exact_reclaim_stop {
            RETURN 'ignored_conflict';
        };
        CREATE $record CONTENT $incoming RETURN NONE;
        RETURN 'inserted';
    };
    IF $existing.owner_account_id != NONE OR
        $existing.actor_principal_id != NONE OR
        $existing.authenticated_session_id != NONE OR
        $existing.access_space_id != NONE OR
        $existing.workspace_id != NONE OR
        $existing.owner_runtime_instance_id != NONE OR
        $existing.owner_host_scope_id != NONE OR
        $existing.owner_lease_schema_id != NONE OR
        $existing.owner_lease_protocol != NONE OR
        $existing.owner_lease_address != NONE OR
        $existing.owner_lease_port != NONE OR
        $existing.reclaim_claimant_uuid != NONE OR
        $existing.reclaim_kill_operation_uuid != NONE OR
        $existing.reclaim_generation != NONE OR
        $existing.reclaim_claimed_at_unix_ms != NONE OR
        $existing.reclaim_lease_expires_at_unix_ms != NONE OR
        $existing.reclaim_state != NONE OR
        $existing.event_ledger_event_id != NONE OR
        $existing.metadata.owner_account_id != NONE OR
        $existing.metadata.actor_principal_id != NONE OR
        $existing.metadata.authenticated_session_id != NONE OR
        $existing.metadata.access_space_id != NONE OR
        $existing.metadata.workspace_id != NONE OR
        $existing.metadata.runtime_instance_id != NONE OR
        $existing.metadata.runtime_host_scope_id != NONE OR
        $existing.metadata.runtime_instance_schema_id != NONE OR
        $existing.metadata.runtime_lease_protocol != NONE OR
        $existing.metadata.runtime_lease_address != NONE OR
        $existing.metadata.runtime_lease_port != NONE OR
        $existing.metadata.reclaim_claim != NONE OR
        $existing.metadata.reclaim_pending_stop != NONE OR
        $existing.metadata.reclaim_last_kill_operation != NONE {
        THROW 'HSK-PROCESS-LEDGER-RECLAIM-CONFLICT';
    };
    IF $event.is_start {
        UPDATE $record SET
            os_pid = $incoming.os_pid ?? $existing.os_pid,
            parent_session_id = $incoming.parent_session_id ?? $existing.parent_session_id,
            parent_process_id = $incoming.parent_process_id ?? $existing.parent_process_id,
            sandbox_adapter_id = $incoming.sandbox_adapter_id ?? $existing.sandbox_adapter_id,
            sandbox_internal_id = $incoming.sandbox_internal_id ?? $existing.sandbox_internal_id,
            engine_kind = $incoming.engine_kind,
            started_at = IF $incoming.started_at < $existing.started_at {
                $incoming.started_at
            } ELSE {
                $existing.started_at
            },
            model_artifact_sha256 = $incoming.model_artifact_sha256 ?? $existing.model_artifact_sha256,
            work_profile_id = $incoming.work_profile_id ?? $existing.work_profile_id,
            owner_role = $incoming.owner_role,
            owner_wp = $incoming.owner_wp ?? $existing.owner_wp,
            role_id = $incoming.role_id ?? $existing.role_id,
            wp_id = $incoming.wp_id ?? $existing.wp_id,
            mt_id = $incoming.mt_id ?? $existing.mt_id,
            sandbox_capabilities_snapshot = $incoming.sandbox_capabilities_snapshot,
            metadata = $incoming.metadata
            RETURN NONE;
        RETURN 'started';
    };
    LET $reclaim_sentinel =
        $existing.stopped_at != NONE
        AND $existing.exit_code = NONE
        AND $existing.stop_reason != NONE
        AND (
            string::starts_with($existing.stop_reason, 'reclaim_claimed:')
            OR string::starts_with($existing.stop_reason, 'reclaim_killed:')
        );
    IF $exact_reclaim_stop AND $reclaim_sentinel = false {
        IF $existing.stopped_at != NONE
            AND $existing.exit_code = $incoming.exit_code
            AND $existing.stop_reason = $incoming.stop_reason
        {
            RETURN 'stopped_idempotent';
        };
        RETURN 'ignored_conflict';
    };
    IF $reclaim_sentinel AND (
        $exact_reclaim_stop = false
        OR $existing.stopped_at != $reclaim_claimed_at
        OR $reclaim_expected_reason = NONE
        OR $reclaim_expected_killed_reason = NONE
        OR (
            $existing.stop_reason != $reclaim_expected_reason
            AND $existing.stop_reason != $reclaim_expected_killed_reason
        )
    ) {
        RETURN 'ignored_conflict';
    };
    UPDATE $record SET
        os_pid = $incoming.os_pid ?? $existing.os_pid,
        parent_process_id = $incoming.parent_process_id ?? $existing.parent_process_id,
        sandbox_internal_id = $incoming.sandbox_internal_id ?? $existing.sandbox_internal_id,
        stopped_at = $incoming.stopped_at,
        exit_code = $incoming.exit_code,
        stop_reason = $incoming.stop_reason,
        model_artifact_sha256 = $incoming.model_artifact_sha256 ?? $existing.model_artifact_sha256,
        work_profile_id = $incoming.work_profile_id ?? $existing.work_profile_id,
        owner_role = $incoming.owner_role,
        owner_wp = $incoming.owner_wp ?? $existing.owner_wp,
        role_id = $incoming.role_id ?? $existing.role_id,
        wp_id = $incoming.wp_id ?? $existing.wp_id,
        mt_id = $incoming.mt_id ?? $existing.mt_id,
        sandbox_capabilities_snapshot = $incoming.sandbox_capabilities_snapshot,
        metadata = $incoming.metadata
        RETURN NONE;
    RETURN 'stopped';
  };
  IF $outcome = 'ignored_conflict' AND $event.reclaim_claimed_at != NONE {
    THROW 'HSK-PROCESS-LEDGER-RECLAIM-CONFLICT';
  };
  IF $event.inject_failure {
    THROW 'HSK-PROCESS-LEDGER-INJECTED-PARTIAL-FAILURE';
  };
};
COMMIT TRANSACTION;
RETURN 'committed';
"#;

/// ProcessLedgerStore backed by the Handshake-managed embedded SurrealDB store.
///
/// Every row is keyed by process_uuid, so replaying an already committed batch
/// converges on the same records. A failed batch is rolled back in full and may
/// be retried without exposing a committed prefix.
pub struct SurrealProcessLedgerStore {
    storage: SurrealStorage,
}

impl SurrealProcessLedgerStore {
    pub fn new(storage: SurrealStorage) -> Self {
        Self { storage }
    }

    pub(crate) fn storage(&self) -> &SurrealStorage {
        &self.storage
    }

    async fn write_batch_inner(
        &self,
        events: Vec<LedgerEvent>,
        failure_after: Option<usize>,
    ) -> Result<(), ProcessLedgerError> {
        for event in &events {
            let (owner, metadata) = match event {
                LedgerEvent::Start(start) => (&start.runtime_owner, &start.metadata_jsonb),
                LedgerEvent::Stop(stop) => (&stop.runtime_owner, &stop.metadata_jsonb),
            };
            if owner.is_some()
                || [
                    "owner_account_id",
                    "actor_principal_id",
                    "authenticated_session_id",
                    "access_space_id",
                    "workspace_id",
                    "runtime_instance_id",
                    "runtime_host_scope_id",
                    "runtime_instance_schema_id",
                    "runtime_lease_protocol",
                    "runtime_lease_address",
                    "runtime_lease_port",
                    "reclaim_claim",
                    "reclaim_pending_stop",
                    "reclaim_last_kill_operation",
                ]
                .iter()
                .any(|key| metadata.get(*key).is_some())
            {
                return Err(ProcessLedgerError::InvalidConfig(
                    "legacy process writer rejects attributed scoped rows".into(),
                ));
            }
        }
        let events = events
            .into_iter()
            .enumerate()
            .map(|(index, event)| match event {
                LedgerEvent::Start(start) => ProcessBatchEvent {
                    record: RecordId::new(
                        PROCESS_LEDGER_TABLE_NAME,
                        start.process_uuid.to_string(),
                    ),
                    incoming: ProcessLifecycleRow::from_start(&start),
                    is_start: true,
                    reclaim_claimed_at: None,
                    reclaim_expected_reason: None,
                    reclaim_expected_killed_reason: None,
                    inject_failure: failure_after == Some(index),
                },
                LedgerEvent::Stop(stop) => ProcessBatchEvent {
                    record: RecordId::new(PROCESS_LEDGER_TABLE_NAME, stop.process_uuid.to_string()),
                    incoming: ProcessLifecycleRow::from_stop(&stop),
                    is_start: false,
                    reclaim_claimed_at: stop.reclaim_claimed_at,
                    reclaim_expected_reason: stop.reclaim_expected_reason,
                    reclaim_expected_killed_reason: stop.reclaim_expected_killed_reason,
                    inject_failure: failure_after == Some(index),
                },
            })
            .collect();
        let bindings = ProcessBatchBindings { events };
        let outcome: Option<String> = self
            .storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    Ok(database
                        .query_values_at::<String, _>(APPLY_PROCESS_BATCH_ATOMIC, bindings, 3)
                        .await?
                        .into_iter()
                        .next())
                })
            })
            .await
            .map_err(classify_process_batch_error)?;
        match outcome.as_deref() {
            Some("committed") => Ok(()),
            _ => Err(ProcessLedgerError::Event(format!(
                "process lifecycle batch returned an invalid outcome: {outcome:?}"
            ))),
        }
    }
}

#[async_trait]
impl ProcessLedgerStore for SurrealProcessLedgerStore {
    async fn write_batch(&self, events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
        if events.is_empty() {
            return Ok(());
        }
        self.write_batch_inner(events, None).await
    }
}
