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

    /// Integration-test access to the production durable-START transition.
    #[doc(hidden)]
    #[cfg(feature = "test-utils")]
    pub fn begin_with_durable_ack_for_test(
        self,
        start: ProcessStart,
    ) -> Result<(ActiveProcessLifecycle, ProcessLedgerDurabilityAck), ProcessLedgerError> {
        self.begin_with_durable_ack(start)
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

/// Test seam: a manual drain pumped continuously into an accepting in-memory
/// buffer, the way the production background writer drains its channel.
///
/// Lifecycle owners (swarm teardown, the CLI spawner) wait for the store-level
/// durable ACK of START/STOP rows. A manual drain that nobody drains can never
/// produce that ACK, so every awaited row times out. The pump only delivers rows
/// through the real `drain_available_to` -> `flush_batch` path: ACKs still come
/// from a real store write and START authorization still precedes STOP
/// acceptance. `drain_available_to` hands each row to the caller's store exactly
/// once, preserving the manual-drain observation contract of the tests.
#[cfg(any(test, feature = "test-utils"))]
pub struct PumpedProcessLedgerDrain {
    shared: Arc<PumpedDrainShared>,
    pump: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(test, feature = "test-utils"))]
struct PumpedDrainShared {
    drain: ProcessLedgerDrain,
    buffer: Arc<PumpedDrainBuffer>,
    stop: AtomicBool,
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Default)]
struct PumpedDrainBuffer {
    events: std::sync::Mutex<Vec<LedgerEvent>>,
}

#[cfg(any(test, feature = "test-utils"))]
#[async_trait]
impl ProcessLedgerStore for PumpedDrainBuffer {
    async fn write_batch(&self, events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
        self.events
            .lock()
            .map_err(|_| ProcessLedgerError::InvalidConfig("pumped drain buffer poisoned".into()))?
            .extend(events);
        Ok(())
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl PumpedProcessLedgerDrain {
    /// Pump `drain` on a dedicated thread with its own runtime, so it also
    /// serves synchronous callers and callers without a Tokio handle.
    pub fn start(drain: ProcessLedgerDrain) -> Self {
        let shared = Arc::new(PumpedDrainShared {
            drain,
            buffer: Arc::new(PumpedDrainBuffer::default()),
            stop: AtomicBool::new(false),
        });
        let pump_shared = Arc::clone(&shared);
        let pump = std::thread::Builder::new()
            .name("process-ledger-test-pump".to_string())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("process ledger test pump runtime");
                while !pump_shared.stop.load(Ordering::SeqCst) {
                    // The buffer store never fails, so this drain cannot either.
                    let _ = runtime.block_on(
                        pump_shared
                            .drain
                            .drain_available_to(Arc::clone(&pump_shared.buffer)),
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
            .expect("spawn process ledger test pump");
        Self {
            shared,
            pump: Some(pump),
        }
    }

    /// Deliver every row accepted so far (pumped or still queued) to `store`,
    /// each row exactly once across calls.
    pub async fn drain_available_to<S>(&self, store: Arc<S>) -> Result<(), ProcessLedgerError>
    where
        S: ProcessLedgerStore,
    {
        self.shared
            .drain
            .drain_available_to(Arc::clone(&self.shared.buffer))
            .await?;
        let events = {
            let mut pumped = self.shared.buffer.events.lock().map_err(|_| {
                ProcessLedgerError::InvalidConfig("pumped drain buffer poisoned".into())
            })?;
            std::mem::take(&mut *pumped)
        };
        if events.is_empty() {
            return Ok(());
        }
        store.write_batch(events).await
    }

    pub fn flush_failed_rows(&self) -> u64 {
        self.shared.drain.flush_failed_rows()
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl Drop for PumpedProcessLedgerDrain {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(pump) = self.pump.take() {
            let _ = pump.join();
        }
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
#[cfg(test)]
mod surreal_restart_tests {
    use super::*;
    use crate::process_ledger::{ProcessEngineKind, ReclaimProcessStore};
    #[cfg(feature = "surreal-test-support")]
    use crate::storage::surreal::bootstrap_mt137_process_ledger_test_schema;
    use crate::storage::surreal::{bootstrap_schema, SurrealStorageConfig};
    #[cfg(feature = "surreal-test-support")]
    use surrealdb::types::Value as SurrealDataValue;

    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl CapturedLog {
        fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync {
            let writer = self.clone();
            tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_writer(move || writer.clone())
                .finish()
        }

        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// Red when every retry of a retained batch logs a line, when the counter is not set
    /// back after a successful write, or when a refused row falls under the limit.
    #[tokio::test]
    async fn an_outage_logs_its_first_and_power_of_two_attempts_and_every_refused_row() {
        use tracing::instrument::WithSubscriber;
        struct OutageStore(std::sync::Mutex<Option<ProcessLedgerError>>);
        #[async_trait]
        impl ProcessLedgerStore for OutageStore {
            async fn write_batch(&self, _: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
                match &*self.0.lock().unwrap() {
                    None => Ok(()),
                    Some(ProcessLedgerError::StartIdentityConflict {
                        process_uuid,
                        conflicting_start,
                    }) => Err(ProcessLedgerError::StartIdentityConflict {
                        process_uuid: *process_uuid,
                        conflicting_start: conflicting_start.clone(),
                    }),
                    Some(error) => Err(ProcessLedgerError::Store(error.to_string())),
                }
            }
        }
        let outage = || Some(ProcessLedgerError::Store("disk is full".to_owned()));
        let start = || ProcessStart::new(ProcessEngineKind::Candle, "outage-fixture", None);
        let row =
            |start: ProcessStart| LedgerWriteRequest::unacknowledged(LedgerEvent::Start(start));

        let store = Arc::new(OutageStore(std::sync::Mutex::new(outage())));
        let mut batch: Vec<_> = (0..10).map(|_| row(start())).collect();
        let first_uuid = batch[0].event.process_uuid().to_string();
        let ninth_uuid = batch[8].event.process_uuid().to_string();
        let degraded = Arc::new(AtomicBool::new(false));
        let failures = FlushFailures::default();
        let log = CapturedLog::default();
        async {
            for _ in 0..9 {
                assert!(flush_batch(&store, &mut batch, &degraded, &failures)
                    .await
                    .is_err());
            }
            let text = log.text();
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines.len(), 4, "attempts 1, 2, 4 and 8: {text}");
            for (line, attempt) in lines.iter().zip([1, 2, 4, 8]) {
                assert!(
                    line.contains(&format!("failure_attempt={attempt} ")),
                    "{line}"
                );
                assert!(line.contains(" row_count=10 "), "{line}");
                assert!(line.contains("suppressed_row_count=2 "), "{line}");
                assert!(line.contains("disk is full"), "{line}");
                assert!(line.contains(&first_uuid), "{line}");
                assert!(!line.contains(&ninth_uuid), "{line}");
            }
            assert_eq!(
                failures.rows.load(Ordering::SeqCst),
                90,
                "every failed row is counted"
            );

            // The attempts of the outage are at 9 here, so no retained batch would log.
            let refused = [start(), start()];
            for start in &refused {
                *store.0.lock().unwrap() = Some(ProcessLedgerError::StartIdentityConflict {
                    process_uuid: start.process_uuid,
                    conflicting_start: Box::new(start.clone()),
                });
                batch.push(row(start.clone()));
                assert!(flush_batch(&store, &mut batch, &degraded, &failures)
                    .await
                    .is_err());
                assert_eq!(batch.len(), 10, "only the refused row leaves the batch");
                assert!(log.text().contains(&start.process_uuid.to_string()));
            }
            assert_eq!(log.text().lines().count(), 6);

            *store.0.lock().unwrap() = None;
            flush_batch(&store, &mut batch, &degraded, &failures)
                .await
                .expect("the store is back");
            *store.0.lock().unwrap() = outage();
            batch.push(row(start()));
            assert!(flush_batch(&store, &mut batch, &degraded, &failures)
                .await
                .is_err());
            let text = log.text();
            assert_eq!(text.lines().count(), 7, "{text}");
            assert!(
                text.lines().last().unwrap().contains("failure_attempt=1 "),
                "{text}"
            );
        }
        .with_subscriber(log.subscriber())
        .await;
        clear_degraded(&degraded);
    }

    #[tokio::test]
    async fn permanent_identity_conflicts_reject_ack_while_transient_store_retains_it() {
        use tracing::instrument::WithSubscriber;
        struct RejectStore(u8);
        #[async_trait]
        impl ProcessLedgerStore for RejectStore {
            async fn write_batch(
                &self,
                events: Vec<LedgerEvent>,
            ) -> Result<(), ProcessLedgerError> {
                match (&events[0], self.0) {
                    (LedgerEvent::Start(start), 0) => {
                        Err(ProcessLedgerError::StartIdentityConflict {
                            process_uuid: start.process_uuid,
                            conflicting_start: Box::new(start.clone()),
                        })
                    }
                    (LedgerEvent::Stop(stop), 1) => Err(ProcessLedgerError::StopIdentityConflict {
                        process_uuid: stop.process_uuid,
                        conflicting_stop: Box::new(stop.clone()),
                    }),
                    _ => Err(ProcessLedgerError::Store(
                        "transient fixture failure".to_owned(),
                    )),
                }
            }
        }
        let start = ProcessStart::new(ProcessEngineKind::Candle, "fixture", None);
        for kind in 0..3 {
            let event = if kind == 1 {
                LedgerEvent::Stop(ProcessStop::from_start(&start, Some(-1)))
            } else {
                LedgerEvent::Start(start.clone())
            };
            let (sender, mut receiver) = oneshot::channel();
            let mut batch = vec![LedgerWriteRequest::acknowledged(
                event,
                sender,
                Arc::new(AtomicBool::new(true)),
            )];
            let ordinary =
                ProcessStart::new(ProcessEngineKind::Candle, "ordinary-unacknowledged", None);
            batch.push(LedgerWriteRequest::unacknowledged(LedgerEvent::Start(
                ordinary.clone(),
            )));
            let store = Arc::new(RejectStore(kind));
            let degraded = Arc::new(AtomicBool::new(false));
            let counter = FlushFailures::default();
            let global_before = flush_failed_row_count();
            let log = CapturedLog::default();
            assert!(flush_batch(&store, &mut batch, &degraded, &counter)
                .with_subscriber(log.subscriber())
                .await
                .is_err());
            // An identity conflict refuses only the named row. The unrelated START was
            // expected to fail with it, which lost the rows of other sessions.
            let failed_rows: u64 = if kind < 2 { 1 } else { 2 };
            assert_eq!(counter.rows.load(Ordering::SeqCst), failed_rows);
            assert!(flush_failed_row_count() >= global_before + failed_rows);
            let text = log.text();
            assert!(text.contains("ledger_flush_store_failed"));
            assert!(text.contains(&start.process_uuid.to_string()));
            assert_eq!(text.contains(&ordinary.process_uuid.to_string()), kind == 2);
            // One line: for the refused row, or for the retained batch with its row count.
            assert_eq!(text.matches("ledger_flush_store_failed").count(), 1);
            assert_eq!(text.contains(" row_count=2 "), kind == 2);
            if kind == 1 {
                assert!(text.contains("STOP"));
            } else {
                assert!(text.contains("START"));
            }
            if kind < 2 {
                assert!(time::timeout(Duration::from_secs(1), receiver)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err());
                assert_eq!(batch.len(), 1);
                assert_eq!(batch[0].event, LedgerEvent::Start(ordinary));
            } else {
                assert!(time::timeout(Duration::from_millis(20), &mut receiver)
                    .await
                    .is_err());
                assert_eq!(batch.len(), 2);
                assert!(batch[0].durable_ack.is_some());
            }
            clear_degraded(&degraded);
        }
    }

    #[tokio::test]
    async fn an_identity_conflict_that_names_no_waiting_row_ends_instead_of_repeating() {
        struct ForeignConflictStore(AtomicU64);
        #[async_trait]
        impl ProcessLedgerStore for ForeignConflictStore {
            async fn write_batch(&self, _: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                let foreign = ProcessStart::new(ProcessEngineKind::Candle, "foreign", None);
                Err(ProcessLedgerError::StartIdentityConflict {
                    process_uuid: foreign.process_uuid,
                    conflicting_start: Box::new(foreign),
                })
            }
        }
        let store = Arc::new(ForeignConflictStore(AtomicU64::new(0)));
        let (sender, receiver) = oneshot::channel();
        let authority = Arc::new(AtomicBool::new(true));
        let start = ProcessStart::new(ProcessEngineKind::Candle, "fixture", None);
        let mut batch = vec![LedgerWriteRequest::acknowledged(
            LedgerEvent::Start(start),
            sender,
            Arc::clone(&authority),
        )];
        let degraded = Arc::new(AtomicBool::new(false));
        let counter = FlushFailures::default();
        let mut first_conflict = None;
        time::timeout(
            Duration::from_secs(10),
            flush_past_conflicts(&store, &mut batch, &degraded, &counter, &mut first_conflict),
        )
        .await
        .expect("the flush ends")
        .expect("the conflict is reported apart");
        assert!(matches!(
            first_conflict,
            Some(ProcessLedgerError::StartIdentityConflict { .. })
        ));
        assert_eq!(store.0.load(Ordering::SeqCst), 1);
        assert!(batch.is_empty());
        assert_eq!(counter.rows.load(Ordering::SeqCst), 1);
        assert!(!authority.load(Ordering::SeqCst));
        assert!(receiver.await.expect("the waiting owner is told").is_err());
        clear_degraded(&degraded);
    }

    #[tokio::test]
    async fn reserved_stop_stays_queued_behind_full_transient_batch_until_durable_write() {
        struct RetryStore {
            allow: AtomicBool,
            failed: tokio::sync::Notify,
            events: Mutex<Vec<LedgerEvent>>,
        }
        #[async_trait]
        impl ProcessLedgerStore for RetryStore {
            async fn write_batch(
                &self,
                events: Vec<LedgerEvent>,
            ) -> Result<(), ProcessLedgerError> {
                if !self.allow.load(Ordering::SeqCst) {
                    self.failed.notify_one();
                    return Err(ProcessLedgerError::Store(
                        "transient fixture failure".into(),
                    ));
                }
                self.events.lock().await.extend(events);
                Ok(())
            }
        }
        let store = Arc::new(RetryStore {
            allow: AtomicBool::new(false),
            failed: tokio::sync::Notify::new(),
            events: Mutex::new(Vec::new()),
        });
        let (writer, join) = ProcessLedgerWriter::spawn(
            store.clone(),
            Arc::new(crate::process_ledger::NoopOverflowSink),
            WriterConfig {
                capacity: 2,
                batch_size: 2,
                flush_interval: Duration::from_millis(5),
            },
        );
        let first = ProcessStart::new(ProcessEngineKind::Candle, "fixture", None);
        let second = ProcessStart::new(ProcessEngineKind::Candle, "fixture", None);
        writer.append_start(first.clone()).unwrap();
        writer.append_start(second).unwrap();
        time::timeout(Duration::from_secs(1), store.failed.notified())
            .await
            .unwrap();
        // The worker retains a full failed batch. Reserve before the simulated cleanup boundary.
        let abandoned = writer.try_reserve_reclaim_stop().unwrap();
        drop(abandoned);
        let reservation = writer.try_reserve_reclaim_stop().unwrap();
        let extra = writer.try_reserve_reclaim_stop().unwrap();
        assert!(writer.try_reserve_reclaim_stop().is_err());
        drop(extra);
        let stop = ProcessStop::from_start(&first, Some(0));
        assert!(writer.recorded_start(first.process_uuid).is_some());
        let mut ack = reservation.commit_with_durable_ack(stop.clone()).unwrap();
        assert!(writer.recorded_start(first.process_uuid).is_none());
        assert!(time::timeout(Duration::from_millis(30), &mut ack.receiver)
            .await
            .is_err());
        assert!(store.events.lock().await.is_empty());
        store.allow.store(true, Ordering::SeqCst);
        ack.wait(Duration::from_secs(1)).await.unwrap();
        assert!(store
            .events
            .lock()
            .await
            .iter()
            .any(|event| event == &LedgerEvent::Stop(stop.clone())));
        drop(writer);
        time::timeout(Duration::from_secs(1), join)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    async fn open(path: &std::path::Path) -> SurrealStorage {
        let storage = SurrealStorage::open(
            SurrealStorageConfig::with_path(path).expect("valid process-ledger test path"),
        )
        .await
        .expect("open embedded process-ledger store");
        bootstrap_schema(&storage)
            .await
            .expect("bootstrap process-ledger schema");
        storage
    }

    #[cfg(feature = "surreal-test-support")]
    async fn open_mt137_process_ledger_slice(path: &std::path::Path) -> SurrealStorage {
        let storage = SurrealStorage::open(
            SurrealStorageConfig::with_path(path).expect("valid focused process-ledger test path"),
        )
        .await
        .expect("open focused embedded process-ledger store");
        bootstrap_mt137_process_ledger_test_schema(&storage)
            .await
            .expect("bootstrap focused process-ledger schema");
        storage
    }

    async fn read_process_row(storage: &SurrealStorage, process_uuid: Uuid) -> ProcessLifecycleRow {
        let record_id = process_uuid.to_string();
        storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .select_one(PROCESS_LEDGER_TABLE_NAME, &record_id)
                        .await
                })
            })
            .await
            .expect("query process lifecycle")
            .expect("process lifecycle exists")
    }

    async fn process_row_exists(storage: &SurrealStorage, process_uuid: Uuid) -> bool {
        let record_id = process_uuid.to_string();
        storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .select_one::<ProcessLifecycleRow>(PROCESS_LEDGER_TABLE_NAME, &record_id)
                        .await
                })
            })
            .await
            .expect("query process lifecycle visibility")
            .is_some()
    }

    #[tokio::test]
    async fn mt137_batch_failure_rolls_back_then_retry_survives_reopen() {
        let directory = tempfile::tempdir().expect("temporary process-ledger root");
        let path = directory.path().join("store");
        let storage = open(&path).await;
        let store = SurrealProcessLedgerStore::new(storage.clone());
        let first = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-batch-first",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_mt_id("MT-137");
        let second = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-batch-second",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_mt_id("MT-137");

        store
            .write_batch_inner(
                vec![
                    LedgerEvent::Start(first.clone()),
                    LedgerEvent::Start(second.clone()),
                ],
                Some(1),
            )
            .await
            .expect_err("injected second-row failure must abort the batch");
        assert!(!process_row_exists(&storage, first.process_uuid).await);
        assert!(!process_row_exists(&storage, second.process_uuid).await);

        store
            .write_batch(vec![
                LedgerEvent::Start(first.clone()),
                LedgerEvent::Start(second.clone()),
            ])
            .await
            .expect("retry complete batch");
        assert!(process_row_exists(&storage, first.process_uuid).await);
        assert!(process_row_exists(&storage, second.process_uuid).await);

        drop(store);
        storage
            .shutdown()
            .await
            .expect("close process-ledger store");
        let reopened = open(&path).await;
        assert!(process_row_exists(&reopened, first.process_uuid).await);
        assert!(process_row_exists(&reopened, second.process_uuid).await);
        reopened.shutdown().await.expect("close reopened store");
    }

    #[tokio::test]
    async fn mt137_process_start_and_stop_survive_store_reopen() {
        let directory = tempfile::tempdir().expect("temporary process-ledger root");
        let path = directory.path().join("store");
        let storage = open(&path).await;
        let store = SurrealProcessLedgerStore::new(storage.clone());
        let start = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id("mt137-session")
        .with_os_pid(137)
        .with_mt_id("MT-137");
        let process_uuid = start.process_uuid;
        let stop = ProcessStop::from_start(&start, Some(0)).with_stop_reason("proof-complete");

        store
            .write_batch(vec![LedgerEvent::Start(start), LedgerEvent::Stop(stop)])
            .await
            .expect("persist process lifecycle");
        storage
            .shutdown()
            .await
            .expect("close process-ledger store");
        drop(store);
        drop(storage);

        let reopened = open(&path).await;
        let record_id = process_uuid.to_string();
        let row: ProcessLifecycleRow = reopened
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .select_one(PROCESS_LEDGER_TABLE_NAME, &record_id)
                        .await
                })
            })
            .await
            .expect("query reopened process lifecycle")
            .expect("read reopened process lifecycle");
        assert_eq!(row.process_uuid, process_uuid);
        assert_eq!(row.parent_session_id.as_deref(), Some("mt137-session"));
        assert_eq!(row.exit_code, Some(0));
        assert_eq!(row.stop_reason.as_deref(), Some("proof-complete"));
        assert!(row.stopped_at.is_some());
        reopened.shutdown().await.expect("close reopened store");
    }

    #[cfg(feature = "surreal-test-support")]
    #[tokio::test]
    async fn mt137_replayed_start_cannot_erase_concurrent_reclaim() {
        use crate::process_ledger::ReclaimProcessStore;

        let directory = tempfile::tempdir().expect("temporary process-reclaim root");
        let path = directory.path().join("store");
        let storage = open_mt137_process_ledger_slice(&path).await;
        let store = Arc::new(SurrealProcessLedgerStore::new(storage.clone()));
        let start = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id("mt137-reclaim-session")
        .with_os_pid(138)
        .with_mt_id("MT-137");
        let process_uuid = start.process_uuid;
        store
            .write_batch(vec![LedgerEvent::Start(start.clone())])
            .await
            .expect("persist initial process start");

        let replay_store = Arc::clone(&store);
        let reclaim_store = Arc::clone(&store);
        let (replay, reclaim) = tokio::join!(
            replay_store.write_batch(vec![LedgerEvent::Start(start.clone())]),
            reclaim_store.active_processes_for_session("mt137-reclaim-session"),
        );
        replay.expect("replay process start");
        let mut reclaimed = reclaim.expect("claim active process");
        assert_eq!(reclaimed.len(), 1);
        let claimed_process = reclaimed.pop().expect("one claimed process");
        let contention = store
            .active_processes_for_session("mt137-reclaim-session")
            .await
            .expect_err("an outstanding same-boot claim must not look like zero work");
        assert!(contention
            .to_string()
            .contains("same-boot reclaim claims have not converged"));

        let ordinary_stop = ProcessStop::from_start(&start, Some(0)).with_stop_reason("ordinary");
        store
            .write_batch(vec![LedgerEvent::Stop(ordinary_stop)])
            .await
            .expect("ordinary STOP conflict is handled");
        let still_claimed = read_process_row(&storage, process_uuid).await;
        assert_eq!(still_claimed.exit_code, None);
        assert!(
            still_claimed
                .stop_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with("reclaim_claimed:")),
            "a STOP without the exact claim timestamp must not consume the sentinel"
        );

        store
            .write_batch(vec![LedgerEvent::Stop(claimed_process.reclaim_stop(-1))])
            .await
            .expect("exact reclaim STOP finalizes sentinel");

        drop(replay_store);
        drop(reclaim_store);
        drop(store);
        storage.shutdown().await.expect("close process store");
        drop(storage);

        let reopened = open_mt137_process_ledger_slice(&path).await;
        let record_id = process_uuid.to_string();
        let row: ProcessLifecycleRow = reopened
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .select_one(PROCESS_LEDGER_TABLE_NAME, &record_id)
                        .await
                })
            })
            .await
            .expect("query reclaimed process")
            .expect("reclaimed process exists");
        assert!(row.stopped_at.is_some());
        assert_eq!(row.exit_code, Some(-1));
        assert_eq!(row.stop_reason.as_deref(), Some("reclaim"));
        reopened.shutdown().await.expect("close reopened store");
    }

    #[cfg(feature = "surreal-test-support")]
    #[tokio::test]
    async fn mt137_abandoned_reclaim_claim_is_reacquired_after_reopen() {
        let directory = tempfile::tempdir().expect("temporary stale-reclaim root");
        let path = directory.path().join("store");
        let storage = open_mt137_process_ledger_slice(&path).await;
        let store = SurrealProcessLedgerStore::new(storage.clone());
        let session_id = "mt137-stale-reclaim-session";
        let first = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id(session_id)
        .with_os_pid(139)
        .with_mt_id("MT-137");
        let second = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id(session_id)
        .with_os_pid(140)
        .with_mt_id("MT-137");
        store
            .write_batch(vec![LedgerEvent::Start(first), LedgerEvent::Start(second)])
            .await
            .expect("persist stale-reclaim fixtures");

        let initial_claim_at = Utc::now();
        let first_boot_owner = Uuid::nil();
        let mut claimed = store
            .active_processes_for_session_at_with_owner(
                session_id,
                initial_claim_at,
                first_boot_owner,
            )
            .await
            .expect("claim two active processes");
        claimed.sort_by_key(|process| process.process_uuid);
        assert_eq!(claimed.len(), 2);
        let completed = claimed.remove(0);
        let abandoned = claimed.remove(0);
        store
            .write_batch(vec![LedgerEvent::Stop(completed.reclaim_stop(-1))])
            .await
            .expect("finalize one process before simulated crash");

        drop(store);
        storage
            .shutdown()
            .await
            .expect("close after partial reclaim");
        drop(storage);

        let reopened = open_mt137_process_ledger_slice(&path).await;
        let reopened_store = SurrealProcessLedgerStore::new(reopened.clone());
        let same_live_owner_error = reopened_store
            .active_processes_for_session_at_with_owner(
                session_id,
                initial_claim_at + chrono::Duration::hours(1),
                first_boot_owner,
            )
            .await
            .expect_err("same live boot owner must surface its outstanding claim");
        assert!(
            same_live_owner_error
                .to_string()
                .contains("same-boot reclaim claims have not converged"),
            "same-owner claim ownership must not expire or look like zero work"
        );

        let restarted_boot_owner = Uuid::now_v7();
        let mut recovered = reopened_store
            .active_processes_for_session_at_with_owner(
                session_id,
                initial_claim_at + chrono::Duration::hours(1),
                restarted_boot_owner,
            )
            .await
            .expect("a different process boot re-acquires the abandoned sentinel");
        assert_eq!(recovered.len(), 1);
        let recovered = recovered.pop().expect("one abandoned process");
        assert_eq!(recovered.process_uuid, abandoned.process_uuid);
        reopened_store
            .write_batch(vec![LedgerEvent::Stop(recovered.reclaim_stop(-1))])
            .await
            .expect("finalize re-acquired process");

        let completed_row = read_process_row(&reopened, completed.process_uuid).await;
        let recovered_row = read_process_row(&reopened, abandoned.process_uuid).await;
        for row in [completed_row, recovered_row] {
            assert_eq!(row.exit_code, Some(-1));
            assert_eq!(row.stop_reason.as_deref(), Some("reclaim"));
        }
        drop(reopened_store);
        reopened.shutdown().await.expect("close recovered store");
    }

    #[cfg(feature = "surreal-test-support")]
    #[derive(SurrealValue)]
    struct OwnerRoleOverrideBindings {
        record: RecordId,
        owner_role: SurrealDataValue,
    }

    #[cfg(feature = "surreal-test-support")]
    async fn override_owner_role(
        storage: &SurrealStorage,
        process_uuid: Uuid,
        owner_role: SurrealDataValue,
    ) {
        let bindings = OwnerRoleOverrideBindings {
            record: RecordId::new(PROCESS_LEDGER_TABLE_NAME, process_uuid.to_string()),
            owner_role,
        };
        let updated: Vec<SurrealDataValue> = storage
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values_at(
                            "DEFINE FIELD OVERWRITE owner_role ON TABLE kernel_process_lifecycle TYPE any; \
                             UPDATE $record SET owner_role = $owner_role RETURN AFTER;",
                            bindings,
                            1,
                        )
                        .await
                })
            })
            .await
            .expect("override process owner_role fixture");
        assert_eq!(updated.len(), 1, "owner_role fixture must target one row");
    }

    #[cfg(feature = "surreal-test-support")]
    #[tokio::test]
    async fn mt137_reclaim_structural_decode_failure_releases_every_raw_claim_receipt() {
        let directory = tempfile::tempdir().expect("temporary reclaim compensation root");
        let storage = open_mt137_process_ledger_slice(&directory.path().join("store")).await;
        let store = SurrealProcessLedgerStore::new(storage.clone());
        let session_id = "mt137-reclaim-decode-compensation";
        let valid = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id(session_id)
        .with_os_pid(137)
        .with_mt_id("MT-137");
        let malformed = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id(session_id)
        .with_os_pid(138)
        .with_mt_id("MT-137");
        let valid_uuid = valid.process_uuid;
        let malformed_uuid = malformed.process_uuid;
        store
            .write_batch(vec![
                LedgerEvent::Start(valid),
                LedgerEvent::Start(malformed),
            ])
            .await
            .expect("persist reclaim decode fixtures");
        override_owner_role(&storage, malformed_uuid, 137_i64.into_value()).await;

        let owner_id = Uuid::now_v7();
        let first_claimed_at = Utc::now();
        let error = store
            .active_processes_for_session_at_with_owner(session_id, first_claimed_at, owner_id)
            .await
            .expect_err("wrong durable owner_role type must fail structural decode");
        assert!(error.to_string().contains("failed typed decode"));

        override_owner_role(
            &storage,
            malformed_uuid,
            "mt137-proof".to_string().into_value(),
        )
        .await;

        for process_uuid in [valid_uuid, malformed_uuid] {
            let row = read_process_row(&storage, process_uuid).await;
            assert_eq!(
                row.stopped_at, None,
                "every row claimed by the failed statement must be released"
            );
            assert_eq!(row.stop_reason, None);
        }

        let recovered = store
            .active_processes_for_session_at_with_owner(
                session_id,
                first_claimed_at + chrono::Duration::seconds(1),
                owner_id,
            )
            .await
            .expect("same boot can immediately reclaim all compensated rows");
        assert_eq!(recovered.len(), 2);
        for process in recovered {
            store
                .write_batch(vec![LedgerEvent::Stop(process.reclaim_stop(-1))])
                .await
                .expect("finalize successful proof claim");
        }
        storage.shutdown().await.expect("close compensation store");
    }

    #[cfg(feature = "surreal-test-support")]
    #[tokio::test]
    async fn mt137_same_boot_cleanup_marker_is_preserved_for_retry_finalization() {
        let directory = tempfile::tempdir().expect("temporary same-boot marker root");
        let storage = open_mt137_process_ledger_slice(&directory.path().join("store")).await;
        let store = SurrealProcessLedgerStore::new(storage.clone());
        let session_id = "mt137-same-boot-killed-retry";
        let start = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id(session_id)
        .with_os_pid(13_710)
        .with_mt_id("MT-137");
        let process_uuid = start.process_uuid;
        store
            .write_batch(vec![LedgerEvent::Start(start)])
            .await
            .expect("persist same-boot marker fixture");

        let first = store
            .active_processes_for_session(session_id)
            .await
            .expect("claim same-boot marker fixture")
            .pop()
            .expect("one same-boot marker fixture");
        let marker_timestamp = first.reclaim_claimed_at;
        store
            .mark_reclaim_cleanup_completed(&first)
            .await
            .expect("persist cleanup-completed marker");
        let marked = read_process_row(&storage, process_uuid).await;
        let marker_reason = marked
            .stop_reason
            .clone()
            .expect("cleanup marker has a reason");
        assert_eq!(marked.stopped_at, Some(marker_timestamp));
        assert!(marker_reason.starts_with("reclaim_killed:"));

        let retry = store
            .active_processes_for_session(session_id)
            .await
            .expect("same boot re-acquires cleanup-completed work")
            .pop()
            .expect("one cleanup-completed retry");
        assert!(retry.reclaim_cleanup_completed);
        assert_eq!(retry.reclaim_claimed_at, marker_timestamp);
        let preserved = read_process_row(&storage, process_uuid).await;
        assert_eq!(preserved.stopped_at, Some(marker_timestamp));
        assert_eq!(
            preserved.stop_reason.as_deref(),
            Some(marker_reason.as_str())
        );

        store
            .write_batch(vec![LedgerEvent::Stop(retry.reclaim_stop(-1))])
            .await
            .expect("retry finalizes the preserved cleanup marker");
        let terminal_before_stale_finalizer = read_process_row(&storage, process_uuid).await;
        store
            .write_batch(vec![LedgerEvent::Stop(first.reclaim_stop(-1))])
            .await
            .expect("concurrent original finalizer is an idempotent no-op");
        assert!(store
            .active_processes_for_session(session_id)
            .await
            .expect("terminal row has no remaining reclaim work")
            .is_empty());
        let terminal = read_process_row(&storage, process_uuid).await;
        assert_eq!(terminal.exit_code, Some(-1));
        assert_eq!(terminal.stop_reason.as_deref(), Some("reclaim"));
        assert_eq!(
            terminal.stopped_at, terminal_before_stale_finalizer.stopped_at,
            "a stale exact finalizer must not rewrite terminal chronology"
        );
        assert_eq!(
            terminal.metadata, terminal_before_stale_finalizer.metadata,
            "a stale exact finalizer must not rewrite terminal metadata"
        );

        drop(store);
        storage
            .shutdown()
            .await
            .expect("close same-boot marker store");
    }

    #[cfg(feature = "surreal-test-support")]
    #[tokio::test]
    async fn mt137_stale_exact_reclaim_stop_surfaces_claim_conflict() {
        let directory = tempfile::tempdir().expect("temporary stale exact STOP root");
        let storage = open_mt137_process_ledger_slice(&directory.path().join("store")).await;
        let store = SurrealProcessLedgerStore::new(storage.clone());
        let session_id = "mt137-stale-exact-stop";
        let start = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id(session_id)
        .with_os_pid(13_711)
        .with_mt_id("MT-137");
        let process_uuid = start.process_uuid;
        store
            .write_batch(vec![LedgerEvent::Start(start)])
            .await
            .expect("persist stale exact STOP fixture");

        let owner_a = Uuid::now_v7();
        let owner_b = Uuid::now_v7();
        let claimed_at_a = Utc::now();
        let claimed_at_b = claimed_at_a;
        let claim_a = store
            .active_processes_for_session_at_with_owner(session_id, claimed_at_a, owner_a)
            .await
            .expect("first owner claims fixture")
            .pop()
            .expect("first owner receives fixture");
        let claim_b = store
            .active_processes_for_session_at_with_owner(session_id, claimed_at_b, owner_b)
            .await
            .expect("replacement boot owner reclaims fixture")
            .pop()
            .expect("replacement owner receives fixture");
        assert_eq!(claim_a.reclaim_claimed_at, claim_b.reclaim_claimed_at);
        assert_ne!(
            claim_a.reclaim_expected_reason, claim_b.reclaim_expected_reason,
            "owner-qualified sentinel reason, not timestamp, separates equal-time claims"
        );

        let stale_error = store
            .write_batch(vec![LedgerEvent::Stop(claim_a.reclaim_stop(-1))])
            .await
            .expect_err("stale exact STOP must not report durable success");
        assert!(stale_error
            .to_string()
            .contains("exact reclaim STOP did not own the current durable sentinel"));
        let still_owned_by_b = read_process_row(&storage, process_uuid).await;
        assert_eq!(still_owned_by_b.stopped_at, Some(claimed_at_b));
        let owner_b_reason = format!("reclaim_claimed:{owner_b}");
        assert_eq!(
            still_owned_by_b.stop_reason.as_deref(),
            Some(owner_b_reason.as_str())
        );

        store
            .write_batch(vec![LedgerEvent::Stop(claim_b.reclaim_stop(-1))])
            .await
            .expect("current exact owner finalizes fixture");
        drop(store);
        storage
            .shutdown()
            .await
            .expect("close stale exact STOP store");
    }

    #[cfg(feature = "surreal-test-support")]
    #[tokio::test]
    async fn mt137_raw_receipt_failure_restores_prior_cleanup_state_without_second_cleanup() {
        use crate::process_ledger::restart_resume::{
            RestartOrphanReclaimer, StartupProcessCleanup, SurrealRestartOrphanReclaimer,
        };
        use crate::process_ledger::ReclaimableProcess;

        struct RecordingCleanup {
            cleaned: Mutex<Vec<Uuid>>,
        }

        #[async_trait]
        impl StartupProcessCleanup for RecordingCleanup {
            async fn cleanup(&self, process: &ReclaimableProcess) -> Result<(), String> {
                self.cleaned.lock().await.push(process.process_uuid);
                Ok(())
            }
        }

        let directory = tempfile::tempdir().expect("temporary raw receipt failure root");
        let storage = open_mt137_process_ledger_slice(&directory.path().join("store")).await;
        let store = Arc::new(SurrealProcessLedgerStore::new(storage.clone()));
        let session_id = "mt137-raw-receipt-exact-compensation";
        let active = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id(session_id)
        .with_os_pid(13_708)
        .with_mt_id("MT-137");
        let marked = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-proof",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id(session_id)
        .with_os_pid(13_709)
        .with_mt_id("MT-137");
        let active_uuid = active.process_uuid;
        let marked_uuid = marked.process_uuid;
        store
            .write_batch(vec![
                LedgerEvent::Start(active),
                LedgerEvent::Start(marked.clone()),
            ])
            .await
            .expect("persist mixed raw-receipt fixtures");

        let prior_owner = Uuid::now_v7();
        let prior_marker = format!("reclaim_killed:{prior_owner}");
        let prior_stopped_at = Utc::now() - chrono::Duration::seconds(7);
        let mut prior_cleanup =
            ProcessStop::from_start(&marked, None).with_stop_reason(prior_marker.clone());
        prior_cleanup.stopped_at = prior_stopped_at;
        store
            .write_batch(vec![LedgerEvent::Stop(prior_cleanup)])
            .await
            .expect("persist prior cleanup marker");

        let error = store
            .active_processes_for_session_with_raw_receipt_failure(
                session_id,
                Utc::now(),
                Uuid::now_v7(),
                active_uuid,
            )
            .await
            .expect_err("injected non-object claim result must fail closed after compensation");
        assert!(error.to_string().contains("non-object row"));

        let active_after = read_process_row(&storage, active_uuid).await;
        assert_eq!(active_after.stopped_at, None);
        assert_eq!(active_after.stop_reason, None);
        let marked_after = read_process_row(&storage, marked_uuid).await;
        assert_eq!(marked_after.stopped_at, Some(prior_stopped_at));
        assert_eq!(
            marked_after.stop_reason.as_deref(),
            Some(prior_marker.as_str())
        );
        assert!(
            !marked_after
                .metadata
                .as_object()
                .is_some_and(|metadata| metadata
                    .contains_key("__handshake_internal_reclaim_durable_receipt_v1")),
            "successful exact compensation must not leak its durable receipt"
        );

        let cleanup = Arc::new(RecordingCleanup {
            cleaned: Mutex::new(Vec::new()),
        });
        let reclaimer = SurrealRestartOrphanReclaimer::new(
            Arc::clone(&store),
            Arc::clone(&cleanup) as Arc<dyn StartupProcessCleanup>,
        );
        assert_eq!(
            reclaimer
                .reclaim_session(session_id)
                .await
                .expect("reclaim compensated mixed rows"),
            2
        );
        assert_eq!(
            cleanup.cleaned.lock().await.as_slice(),
            &[active_uuid],
            "the restored reclaim_killed row must bypass external cleanup"
        );

        drop(reclaimer);
        drop(cleanup);
        drop(store);
        storage
            .shutdown()
            .await
            .expect("close raw receipt compensation store");
    }

    #[tokio::test]
    async fn mt137_events_reproduce_process_ledger_conflict_merge_lists() {
        let directory = tempfile::tempdir().expect("temporary process guard root");
        let storage = open(&directory.path().join("store")).await;
        let store = SurrealProcessLedgerStore::new(storage.clone());
        let original = ProcessStart::new(
            ProcessEngineKind::HelperSubprocess,
            "mt137-owner",
            Some("WP-KERNEL-012".to_owned()),
        )
        .with_parent_session_id("mt137-guard-session")
        .with_os_pid(9137)
        .with_sandbox_adapter_id("windows_native_jail")
        .with_mt_id("MT-137")
        .with_metadata_jsonb(serde_json::json!({"owner":"original"}));
        let process_uuid = original.process_uuid;
        store
            .write_batch(vec![LedgerEvent::Start(original.clone())])
            .await
            .expect("persist guarded process start");

        let mut enriched = original.clone();
        enriched.os_pid = None;
        enriched.parent_session_id = None;
        enriched.sandbox_adapter_id = None;
        enriched.parent_process_id = Some(Uuid::now_v7());
        enriched.sandbox_internal_id = Some("hsk-mt137-enriched".to_owned());
        enriched.started_at = original.started_at - chrono::Duration::seconds(5);
        enriched.owner_role = "mt137-enriched-owner".to_owned();
        enriched.metadata_jsonb = serde_json::json!({"owner":"enriched"});
        store
            .write_batch(vec![LedgerEvent::Start(enriched.clone())])
            .await
            .expect("START enrichment merges onto existing process");
        let after_start = read_process_row(&storage, process_uuid).await;
        assert_eq!(after_start.os_pid, Some(9137));
        assert_eq!(
            after_start.parent_session_id.as_deref(),
            Some("mt137-guard-session")
        );
        assert_eq!(
            after_start.sandbox_adapter_id.as_deref(),
            Some("windows_native_jail")
        );
        assert_eq!(after_start.parent_process_id, enriched.parent_process_id);
        assert_eq!(
            after_start.sandbox_internal_id.as_deref(),
            Some("hsk-mt137-enriched")
        );
        assert_eq!(after_start.started_at, enriched.started_at);
        assert_eq!(after_start.owner_role, "mt137-enriched-owner");
        assert_eq!(
            after_start.metadata,
            serde_json::json!({"owner":"enriched"})
        );
        assert!(after_start.stopped_at.is_none());

        let mut stop = ProcessStop::from_start(&enriched, Some(77)).with_stop_reason("merged-stop");
        stop.owner_role = "mt137-stop-owner".to_owned();
        stop.metadata_jsonb = serde_json::json!({"owner":"stop"});
        store
            .write_batch(vec![LedgerEvent::Stop(stop)])
            .await
            .expect("STOP applies its conflict update list");
        let stopped = read_process_row(&storage, process_uuid).await;
        assert_eq!(stopped.os_pid, Some(9137));
        assert_eq!(
            stopped.parent_session_id.as_deref(),
            Some("mt137-guard-session")
        );
        assert_eq!(
            stopped.sandbox_adapter_id.as_deref(),
            Some("windows_native_jail")
        );
        assert_eq!(stopped.started_at, enriched.started_at);
        assert_eq!(stopped.owner_role, "mt137-stop-owner");
        assert_eq!(stopped.metadata, serde_json::json!({"owner":"stop"}));
        assert_eq!(stopped.exit_code, Some(77));
        assert_eq!(stopped.stop_reason.as_deref(), Some("merged-stop"));
        assert!(stopped.stopped_at.is_some());

        enriched.owner_role = "mt137-post-stop-start".to_owned();
        store
            .write_batch(vec![LedgerEvent::Start(enriched)])
            .await
            .expect("post-STOP START merges without erasing terminal fields");
        let final_row = read_process_row(&storage, process_uuid).await;
        assert_eq!(final_row.os_pid, Some(9137));
        assert_eq!(final_row.owner_role, "mt137-post-stop-start");
        assert_eq!(final_row.exit_code, Some(77));
        assert_eq!(final_row.stop_reason.as_deref(), Some("merged-stop"));
        assert!(final_row.stopped_at.is_some());

        storage.shutdown().await.expect("close process guard store");
    }
}
