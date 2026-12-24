//! The Flight Recorder in the SurrealDB that Handshake manages (MT-225).
//!
//! Recording checks the event and its id and queues it; one writer task commits the queue in
//! batches. A read first writes what is queued, so a caller sees what it recorded. Rows that the
//! store cannot write stay queued and are tried again. Nothing is lost silently: a full queue
//! refuses the event, a row that the store does not take is counted and logged, and the store is
//! closed only after the queue is written or the rest is counted.

use std::{
    collections::{BTreeMap, HashMap},
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use surrealdb::types::{Object, RecordId, SurrealValue, Value as StoreValue};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::ace::ArtifactHandle;
use crate::diagnostics::{
    aggregate_grouped, apply_metadata, diagnostic_metadata, DiagFilter, Diagnostic,
    DiagnosticActor, DiagnosticSeverity, DiagnosticSource, DiagnosticSurface, DiagnosticsStore,
    LinkConfidence, ProblemGroup,
};
use crate::storage::surreal::flight_recorder::{RecorderDrain, RecorderSession};
use crate::storage::surreal::{SurrealStorage, SurrealStorageError};
use crate::storage::StorageError;
use crate::swarm_orchestration::resource_scope::{
    ExactResourceScopeAttribution, ResourceScopeQuery,
};

use super::{
    canonical_json_sha256_hex, EventFilter, FlightRecorder, FlightRecorderActor,
    FlightRecorderEvent, FlightRecorderEventType, FrEvt003Diagnostic, RecorderError,
};

const EVENTS: &str = "flight_recorder_events";
const DIAGNOSTICS: &str = "flight_recorder_diagnostics";
const FR_EVENTS: &str = "flight_recorder_fr_events";
const TERMINAL_OUTPUT: &str = "flight_recorder_terminal_output";
const TOOL_PAYLOADS: &str = "flight_recorder_tool_payloads";

/// The rows that may wait for the writer. A full queue refuses a new row.
const QUEUE_CAPACITY: usize = 10_000;
/// The rows of one transaction.
const BATCH_ROWS: usize = 256;
/// How long the writer waits for more rows before it commits a part batch.
const BATCH_LINGER: Duration = Duration::from_millis(10);
/// The most time that a read, a delete or a confirmation waits for queued rows.
const FLUSH_LIMIT: Duration = Duration::from_secs(5);
/// The pause before rows that the store did not write are tried again. It doubles up to the second.
const RETRY_PAUSE: Duration = Duration::from_millis(250);
const RETRY_PAUSE_MAX: Duration = Duration::from_secs(2);
/// A row is dropped when the store refused it this often while it wrote other rows.
const REFUSALS_BEFORE_DROP: u32 = 3;
/// So many refused rows without a written one end a pass: the store is then not writing.
const REFUSED_BEFORE_PAUSE: usize = 3;
/// The result window of a bounded event read.
const EVENT_WINDOW: &str = " LIMIT 200";
/// The rows that one delete statement removes.
const DELETE_BATCH: usize = 500;
/// At most one stored notice of lost rows in this time.
const LOSS_NOTICE_PAUSE: Duration = Duration::from_secs(60);

const EVENT_COLUMNS: &str = "event_id, trace_id, timestamp, ingest_sequence, actor, actor_id, \
    event_type, job_id, workflow_id, model_id, model_session_id, wsids, activity_span_id, \
    session_span_id, capability_id, policy_decision_id, payload";
const NEWEST_EVENTS_FIRST: &str = " ORDER BY timestamp DESC, ingest_sequence DESC, event_id DESC";
const OLDEST_EVENTS_FIRST: &str = " ORDER BY timestamp ASC, ingest_sequence ASC, event_id ASC";

/// The scope that ingestion stamps into the payload of an event.
const EVENT_SCOPE_FIELDS: [&str; 5] = [
    "owner_account_id",
    "actor_principal_id",
    "authenticated_session_id",
    "access_space_id",
    "workspace_id",
];

/// One transaction for the whole batch. A row that exists is left as it is.
const WRITE_SQL: &str = "\
BEGIN TRANSACTION;
FOR $row IN $events { LET $target = type::record('flight_recorder_events', $row.event_id);
    IF !record::exists($target) { CREATE $target CONTENT $row RETURN NONE; }; };
FOR $row IN $diagnostics { LET $target = type::record('flight_recorder_diagnostics', $row.diagnostic_id);
    IF !record::exists($target) { CREATE $target CONTENT $row RETURN NONE; }; };
FOR $row IN $fr_events { LET $target = type::record('flight_recorder_fr_events', $row.event_id);
    IF !record::exists($target) { CREATE $target CONTENT $row RETURN NONE; }; };
FOR $row IN $terminal_outputs { LET $target = type::record('flight_recorder_terminal_output', $row.event_id);
    IF !record::exists($target) { CREATE $target CONTENT $row RETURN NONE; }; };
FOR $row IN $tool_payloads { LET $target = type::record('flight_recorder_tool_payloads', [$row.tool_call_id, $row.payload_kind]);
    IF !record::exists($target) { CREATE $target CONTENT $row RETURN NONE; }; };
COMMIT TRANSACTION;";

#[derive(Clone, SurrealValue)]
struct EventRow {
    event_id: Uuid,
    trace_id: Uuid,
    timestamp: DateTime<Utc>,
    ingest_sequence: i64,
    actor: String,
    actor_id: String,
    event_type: String,
    job_id: Option<String>,
    workflow_id: Option<String>,
    model_id: Option<String>,
    model_session_id: Option<String>,
    activity_span_id: Option<String>,
    session_span_id: Option<String>,
    capability_id: Option<String>,
    policy_decision_id: Option<String>,
    wsids: Vec<String>,
    payload: String,
    content_sha256: String,
    owner_account_id: Option<String>,
    actor_principal_id: Option<String>,
    access_space_id: Option<String>,
    scope_workspace_id: Option<String>,
    instance_id: Option<String>,
    editor_surface: Option<String>,
    event_family: Option<String>,
    diagnostic_id: Option<String>,
    owner_session_id: Option<String>,
    owner_workspace_id: Option<String>,
    memory_receipt_key: Option<String>,
}

#[derive(SurrealValue)]
struct StoredEventRow {
    event_id: Uuid,
    trace_id: Uuid,
    timestamp: DateTime<Utc>,
    ingest_sequence: i64,
    actor: String,
    actor_id: String,
    event_type: String,
    job_id: Option<String>,
    workflow_id: Option<String>,
    model_id: Option<String>,
    model_session_id: Option<String>,
    wsids: Vec<String>,
    activity_span_id: Option<String>,
    session_span_id: Option<String>,
    capability_id: Option<String>,
    policy_decision_id: Option<String>,
    payload: String,
}

#[derive(Clone, SurrealValue)]
struct DiagnosticRow {
    diagnostic_id: Uuid,
    fingerprint: String,
    title: String,
    message: Option<String>,
    severity: Option<String>,
    source: String,
    surface: String,
    tool: Option<String>,
    code: Option<String>,
    wsid: Option<String>,
    job_id: Option<String>,
    link_confidence: Option<String>,
    timestamp: DateTime<Utc>,
    metadata: String,
    owner_session_id: Option<String>,
    owner_workspace_id: Option<String>,
}

#[derive(SurrealValue)]
struct StoredDiagnosticRow {
    diagnostic_id: Uuid,
    fingerprint: String,
    title: String,
    message: Option<String>,
    severity: Option<String>,
    source: String,
    surface: String,
    tool: Option<String>,
    code: Option<String>,
    wsid: Option<String>,
    job_id: Option<String>,
    link_confidence: Option<String>,
    timestamp: DateTime<Utc>,
    metadata: String,
}

/// One breadcrumb of the tool gateway (FR-EVT-007).
#[derive(Clone, Debug, Default, PartialEq, Eq, SurrealValue)]
pub struct FrBreadcrumb {
    /// Set by the store; rises with the order of recording.
    pub event_id: i64,
    pub ts_utc: DateTime<Utc>,
    pub session_id: Option<String>,
    pub task_id: Option<String>,
    pub job_id: Option<String>,
    pub workflow_run_id: Option<String>,
    pub event_kind: String,
    pub source: String,
    pub level: Option<String>,
    pub message: Option<String>,
    /// JSON text.
    pub payload: Option<String>,
}

#[derive(Clone, Debug, SurrealValue)]
pub struct TerminalOutputRow {
    pub event_id: Uuid,
    pub ts_utc: DateTime<Utc>,
    pub stdout_redacted: Option<String>,
    pub stderr_redacted: Option<String>,
}

#[derive(Clone, Debug, SurrealValue)]
pub struct ToolPayloadRow {
    pub tool_call_id: Uuid,
    pub payload_kind: String,
    pub ts_utc: DateTime<Utc>,
    pub artifact_path: String,
    /// JSON text.
    pub payload: String,
    pub payload_sha256: String,
}

enum Row {
    Event(Box<EventRow>),
    Diagnostic(Box<DiagnosticRow>),
    Breadcrumb(Box<FrBreadcrumb>),
    TerminalOutput(Box<TerminalOutputRow>),
    ToolPayload(Box<ToolPayloadRow>),
}

enum Command {
    Write(Row),
    /// Answered when every row queued before it has been written or dropped.
    Flush(oneshot::Sender<()>),
}

/// What became of the rows handed to the recorder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecorderHealth {
    pub queued: u64,
    pub written: u64,
    /// Refused because the queue was full.
    pub dropped: u64,
    /// Queued, but refused by the store.
    pub failed: u64,
    /// Queued, but the id had been written meanwhile with other content.
    pub conflicts: u64,
    /// Still queued when the time to close ran out.
    pub unwritten_at_close: u64,
}

#[derive(Default)]
struct QueueState {
    /// Content of the queued events and diagnostics, by id.
    pending_events: Mutex<HashMap<Uuid, String>>,
    pending_diagnostics: Mutex<HashMap<Uuid, ()>>,
    queued: AtomicUsize,
    written: AtomicU64,
    dropped: AtomicU64,
    failed: AtomicU64,
    conflicts: AtomicU64,
    unwritten_at_close: AtomicU64,
    /// Rows wait for another try, so a read does not wait for them.
    stalled: AtomicBool,
    /// Makes every write fail.
    #[cfg(test)]
    fail_writes: AtomicBool,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct RecorderInner {
    storage: SurrealStorage,
    retention_days: u32,
    queue: mpsc::Sender<Command>,
    state: Arc<QueueState>,
    /// One id is admitted at a time, so two records of one id cannot both pass the check.
    admission: [tokio::sync::Mutex<()>; 32],
    last_sequence: AtomicI64,
    #[cfg(feature = "test-utils")]
    proof_control: Arc<super::shutdown_proof::RecorderProofControl>,
    /// Makes the read of the own-request events fail.
    #[cfg(test)]
    fail_owner_reads: std::sync::atomic::AtomicBool,
    /// Makes the check for a recorded diagnostic fail.
    #[cfg(test)]
    fail_diagnostic_reads: AtomicBool,
    /// The store of [`SurrealFlightRecorder::new_for_test`]. Dropped last.
    _test_store: Option<crate::storage::tests::EmbeddedTestBackend>,
}

#[derive(Clone)]
pub struct SurrealFlightRecorder {
    inner: Arc<RecorderInner>,
}

fn sink(error: impl std::fmt::Display) -> RecorderError {
    RecorderError::SinkError(error.to_string())
}

fn not_queued() -> RecorderError {
    RecorderError::SinkError("flight recorder queue is full; nothing was recorded".to_string())
}

fn divergent(event_id: Uuid) -> RecorderError {
    RecorderError::InvalidEvent(format!(
        "event_id {event_id} is already recorded with divergent content"
    ))
}

fn to_microseconds(timestamp: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(timestamp.timestamp_micros()).unwrap_or(timestamp)
}

fn bind(bindings: &mut Object, name: &str, value: impl SurrealValue) {
    bindings.insert(name, value);
}

/// The login session and workspace of the signed-in request that records `event` right now, for an
/// event that names no author itself. The session never comes from the event.
///
/// The one workspace of the event must be the one the request is authorized for. A Loom block route
/// is authorized for the block instead; there the event must be about exactly that block. Memory
/// events are left out: their stored receipt names the author, see
/// [`SurrealFlightRecorder::memory_event_receipts`].
fn request_owner(event: &FlightRecorderEvent) -> Option<(String, String)> {
    use super::FlightRecorderEventType as Kind;
    if matches!(
        event.event_type,
        Kind::MemoryWriteProposed
            | Kind::MemoryWriteReviewed
            | Kind::MemoryWriteCommitted
            | Kind::MemoryPackBuilt
            | Kind::MemoryItemStatusChanged
    ) || names_author(&event.payload)
    {
        return None;
    }
    let [workspace_id] = event.wsids.as_slice() else {
        return None;
    };
    if event
        .payload
        .get("workspace_id")
        .is_some_and(|named| named.as_str() != Some(workspace_id.as_str()))
    {
        return None;
    }
    let scope = crate::storage::surreal::current_record_user_scope()?;
    let authorized = scope.workspace_id?;
    let own_block = matches!(
        event.event_type,
        Kind::LoomBlockUpdated | Kind::LoomBlockDeleted
    ) && event.payload.get("block_id").and_then(Value::as_str)
        == Some(authorized.as_str());
    (authorized == *workspace_id || own_block).then(|| (scope.session_id, workspace_id.clone()))
}

/// The login session and workspace of the signed-in request that records `diagnostic` right now. A
/// diagnostic that names another workspace than the one the request is authorized for has no owner.
/// A request without any workspace, such as the creation of one, owns a diagnostic without one.
fn diagnostic_owner(diagnostic: &Diagnostic) -> Option<(String, Option<String>)> {
    let scope = crate::storage::surreal::current_record_user_scope()?;
    if diagnostic.wsid.is_some() && diagnostic.wsid != scope.workspace_id {
        return None;
    }
    Some((scope.session_id, scope.workspace_id))
}

/// Whose diagnostics are read: those recorded inside a request of one of `sessions` that was
/// authorized for `workspace_id` or that had no workspace at all. Both must come from the authorized login of the reader.
pub(crate) struct DiagnosticOwner {
    pub(crate) sessions: Vec<String>,
    pub(crate) workspace_id: String,
}

fn problem_groups(diagnostics: Vec<Diagnostic>, limit: Option<u32>) -> Vec<ProblemGroup> {
    let mut grouped = aggregate_grouped(diagnostics);
    if let Some(limit) = limit {
        grouped.truncate(limit as usize);
    }
    grouped
        .into_iter()
        .map(|diag| ProblemGroup {
            fingerprint: diag.fingerprint.clone(),
            count: diag.count.unwrap_or(1),
            first_seen: diag.first_seen.unwrap_or(diag.timestamp),
            last_seen: diag.last_seen.unwrap_or(diag.timestamp),
            sample: diag,
        })
        .collect()
}

/// Whether the payload itself carries a part of the author's scope.
fn names_author(payload: &Value) -> bool {
    EVENT_SCOPE_FIELDS
        .iter()
        .any(|field| *field != "workspace_id" && payload.get(field).is_some())
}

fn actor_for_diagnostic(actor: Option<DiagnosticActor>) -> FlightRecorderActor {
    match actor {
        Some(DiagnosticActor::Human) => FlightRecorderActor::Human,
        Some(DiagnosticActor::Agent) => FlightRecorderActor::Agent,
        Some(DiagnosticActor::System) | None => FlightRecorderActor::System,
    }
}

/// Every event type, to read a stored name back into its variant.
const EVENT_TYPES: [FlightRecorderEventType; 136] = [
    FlightRecorderEventType::System,
    FlightRecorderEventType::LlmInference,
    FlightRecorderEventType::LlmInferenceSpecAccept,
    FlightRecorderEventType::LlmInferenceSpecReject,
    FlightRecorderEventType::TerminalCommand,
    FlightRecorderEventType::EditorEdit,
    FlightRecorderEventType::Diagnostic,
    FlightRecorderEventType::CapabilityAction,
    FlightRecorderEventType::ToolCall,
    FlightRecorderEventType::SecurityViolation,
    FlightRecorderEventType::WorkflowRecovery,
    FlightRecorderEventType::MicroTaskLoopStarted,
    FlightRecorderEventType::MicroTaskIterationStarted,
    FlightRecorderEventType::MicroTaskIterationComplete,
    FlightRecorderEventType::MicroTaskComplete,
    FlightRecorderEventType::MicroTaskEscalated,
    FlightRecorderEventType::MicroTaskHardGate,
    FlightRecorderEventType::MicroTaskPauseRequested,
    FlightRecorderEventType::MicroTaskResumed,
    FlightRecorderEventType::MicroTaskLoopCompleted,
    FlightRecorderEventType::MicroTaskLoopFailed,
    FlightRecorderEventType::MicroTaskLoopCancelled,
    FlightRecorderEventType::MicroTaskValidation,
    FlightRecorderEventType::MicroTaskLoraSelection,
    FlightRecorderEventType::MicroTaskDropBack,
    FlightRecorderEventType::MicroTaskDistillationCandidate,
    FlightRecorderEventType::MicroTaskSkipped,
    FlightRecorderEventType::MicroTaskBlocked,
    FlightRecorderEventType::LocusWorkPacketCreated,
    FlightRecorderEventType::LocusWorkPacketUpdated,
    FlightRecorderEventType::LocusWorkPacketGated,
    FlightRecorderEventType::LocusWorkPacketCompleted,
    FlightRecorderEventType::LocusWorkPacketDeleted,
    FlightRecorderEventType::LocusMicroTasksRegistered,
    FlightRecorderEventType::LocusMtIterationCompleted,
    FlightRecorderEventType::LocusMtStarted,
    FlightRecorderEventType::LocusMtCompleted,
    FlightRecorderEventType::LocusMtEscalated,
    FlightRecorderEventType::LocusMtFailed,
    FlightRecorderEventType::LocusDependencyAdded,
    FlightRecorderEventType::LocusDependencyRemoved,
    FlightRecorderEventType::LocusTaskBoardEntryAdded,
    FlightRecorderEventType::LocusTaskBoardSynced,
    FlightRecorderEventType::LocusTaskBoardStatusChanged,
    FlightRecorderEventType::LocusSyncStarted,
    FlightRecorderEventType::LocusSyncCompleted,
    FlightRecorderEventType::LocusSyncFailed,
    FlightRecorderEventType::LocusWorkQueryExecuted,
    FlightRecorderEventType::GovMailboxMessageCreated,
    FlightRecorderEventType::GovMailboxExported,
    FlightRecorderEventType::GovMailboxTranscribed,
    FlightRecorderEventType::GovGateTransition,
    FlightRecorderEventType::GovWorkPacketActivated,
    FlightRecorderEventType::GovDecisionCreated,
    FlightRecorderEventType::GovDecisionApplied,
    FlightRecorderEventType::GovAutoSignatureCreated,
    FlightRecorderEventType::GovHumanInterventionRequested,
    FlightRecorderEventType::GovHumanInterventionReceived,
    FlightRecorderEventType::GovernanceCheckStarted,
    FlightRecorderEventType::GovernanceCheckCompleted,
    FlightRecorderEventType::GovernanceCheckBlocked,
    FlightRecorderEventType::CloudEscalationRequested,
    FlightRecorderEventType::CloudEscalationApproved,
    FlightRecorderEventType::CloudEscalationDenied,
    FlightRecorderEventType::CloudEscalationExecuted,
    FlightRecorderEventType::DebugBundleExport,
    FlightRecorderEventType::GovernancePackExport,
    FlightRecorderEventType::MemoryWriteProposed,
    FlightRecorderEventType::MemoryWriteReviewed,
    FlightRecorderEventType::MemoryWriteCommitted,
    FlightRecorderEventType::MemoryPackBuilt,
    FlightRecorderEventType::MemoryItemStatusChanged,
    FlightRecorderEventType::RuntimeChatMessageAppended,
    FlightRecorderEventType::RuntimeChatAns001Validation,
    FlightRecorderEventType::RuntimeChatSessionClosed,
    FlightRecorderEventType::ModelSwapRequested,
    FlightRecorderEventType::ModelSwapCompleted,
    FlightRecorderEventType::ModelSwapFailed,
    FlightRecorderEventType::ModelSwapTimeout,
    FlightRecorderEventType::ModelSwapRollback,
    FlightRecorderEventType::DataBronzeCreated,
    FlightRecorderEventType::DataSilverCreated,
    FlightRecorderEventType::DataSilverUpdated,
    FlightRecorderEventType::DataEmbeddingComputed,
    FlightRecorderEventType::DataEmbeddingModelChanged,
    FlightRecorderEventType::DataIndexUpdated,
    FlightRecorderEventType::DataIndexRebuilt,
    FlightRecorderEventType::DataValidationFailed,
    FlightRecorderEventType::DataRetrievalExecuted,
    FlightRecorderEventType::DataContextAssembled,
    FlightRecorderEventType::DataPollutionAlert,
    FlightRecorderEventType::DataQualityDegradation,
    FlightRecorderEventType::DataReembeddingTriggered,
    FlightRecorderEventType::DataRelationshipExtracted,
    FlightRecorderEventType::DataGoldenQueryFailed,
    FlightRecorderEventType::LoomBlockCreated,
    FlightRecorderEventType::LoomBlockUpdated,
    FlightRecorderEventType::LoomBlockDeleted,
    FlightRecorderEventType::LoomEdgeCreated,
    FlightRecorderEventType::LoomEdgeDeleted,
    FlightRecorderEventType::LoomDedupHit,
    FlightRecorderEventType::LoomPreviewGenerated,
    FlightRecorderEventType::LoomAiTagSuggested,
    FlightRecorderEventType::LoomAiTagAccepted,
    FlightRecorderEventType::LoomAiTagRejected,
    FlightRecorderEventType::LoomViewQueried,
    FlightRecorderEventType::LoomSearchExecuted,
    FlightRecorderEventType::LoomProjectionRebuilt,
    FlightRecorderEventType::LoomFolderMutated,
    FlightRecorderEventType::SessionSchedulerEnqueue,
    FlightRecorderEventType::SessionSchedulerDispatch,
    FlightRecorderEventType::SessionSchedulerRateLimited,
    FlightRecorderEventType::SessionSchedulerCancelled,
    FlightRecorderEventType::SessionCreated,
    FlightRecorderEventType::SessionStateChange,
    FlightRecorderEventType::SessionMessage,
    FlightRecorderEventType::SessionCompleted,
    FlightRecorderEventType::SessionBudgetWarning,
    FlightRecorderEventType::SessionSpawnRequested,
    FlightRecorderEventType::SessionSpawnAccepted,
    FlightRecorderEventType::SessionSpawnRejected,
    FlightRecorderEventType::SessionSpawnAnnounceBack,
    FlightRecorderEventType::SessionCascadeCancel,
    FlightRecorderEventType::SessionCheckpointCreated,
    FlightRecorderEventType::SessionRecoveryAttempted,
    FlightRecorderEventType::WorkspaceIsolationDenied,
    FlightRecorderEventType::WorkspaceCrossSessionDenied,
    FlightRecorderEventType::WorkspaceCrossSessionApproved,
    FlightRecorderEventType::DistillDatasetAssembled,
    FlightRecorderEventType::DistillTeacherRun,
    FlightRecorderEventType::DistillStudentRun,
    FlightRecorderEventType::DistillScoreComputed,
    FlightRecorderEventType::DistillCheckpointCreated,
    FlightRecorderEventType::DistillEvalCompleted,
    FlightRecorderEventType::DistillPromotionDecided,
    FlightRecorderEventType::DistillPiiDetected,
];

/// The variant of a stored `event_type` string.
fn stored_event_type(name: &str, payload: &Value) -> FlightRecorderEventType {
    static BY_NAME: OnceLock<HashMap<String, FlightRecorderEventType>> = OnceLock::new();
    match name {
        "capability_action"
            if payload.get("type").and_then(Value::as_str) == Some("terminal_command") =>
        {
            FlightRecorderEventType::TerminalCommand
        }
        "session_scheduler_enqueue" => FlightRecorderEventType::SessionSchedulerEnqueue,
        "session_scheduler_dispatch" => FlightRecorderEventType::SessionSchedulerDispatch,
        "session_scheduler_rate_limited" => FlightRecorderEventType::SessionSchedulerRateLimited,
        "session_scheduler_cancelled" => FlightRecorderEventType::SessionSchedulerCancelled,
        _ => BY_NAME
            .get_or_init(|| {
                EVENT_TYPES
                    .iter()
                    .map(|kind| (kind.to_string(), kind.clone()))
                    .collect()
            })
            .get(name)
            .cloned()
            .unwrap_or(FlightRecorderEventType::System),
    }
}

/// The receipt that proves who caused a memory event, for an event that carries no scope.
fn memory_receipt_key(event: &FlightRecorderEvent) -> Option<String> {
    use FlightRecorderEventType as Kind;
    if event.wsids.len() != 1
        || EVENT_SCOPE_FIELDS
            .iter()
            .any(|field| event.payload.get(field).is_some_and(|value| !value.is_null()))
    {
        return None;
    }
    let proposal = |prefix: &str| {
        event
            .payload
            .get("proposal_id")
            .and_then(Value::as_str)
            .map(|proposal_id| format!("{prefix}{proposal_id}"))
    };
    match event.event_type {
        Kind::MemoryWriteProposed => proposal("fems-memory-proposal:"),
        Kind::MemoryWriteReviewed => proposal("fems-memory-proposal-review:"),
        Kind::MemoryWriteCommitted => proposal("fems-memory-commit:"),
        // The pack event names its proposal only in its activity span; the commit built the pack.
        Kind::MemoryPackBuilt => event
            .activity_span_id
            .as_deref()
            .filter(|span| span.starts_with("fems-memory-proposal:"))
            .map(|span| span.replace("fems-memory-proposal:", "fems-memory-commit:")),
        _ => None,
    }
}

/// Everything of an event that a second record with the same id has to repeat.
fn content_sha256(event: &FlightRecorderEvent) -> String {
    canonical_json_sha256_hex(&json!({
        "trace_id": event.trace_id.to_string(),
        "timestamp_us": event.timestamp.timestamp_micros(),
        "actor": event.actor.to_string(),
        "actor_id": event.actor_id,
        "event_type": event.event_type.to_string(),
        "job_id": event.job_id,
        "workflow_id": event.workflow_id,
        "model_id": event.model_id,
        "model_session_id": event.model_session_id,
        "activity_span_id": event.activity_span_id,
        "session_span_id": event.session_span_id,
        "capability_id": event.capability_id,
        "policy_decision_id": event.policy_decision_id,
        "wsids": event.wsids,
        "payload": event.payload,
    }))
}

fn event_row(event: &FlightRecorderEvent) -> Result<EventRow, RecorderError> {
    let text = |name: &str| {
        event
            .payload
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let owner = request_owner(event);
    Ok(EventRow {
        event_id: event.event_id,
        trace_id: event.trace_id,
        timestamp: to_microseconds(event.timestamp),
        ingest_sequence: 0,
        actor: event.actor.to_string(),
        actor_id: event.actor_id.clone(),
        event_type: event.event_type.to_string(),
        job_id: event.job_id.clone(),
        workflow_id: event.workflow_id.clone(),
        model_id: event.model_id.clone(),
        model_session_id: event.model_session_id.clone(),
        activity_span_id: event.activity_span_id.clone(),
        session_span_id: event.session_span_id.clone(),
        capability_id: event.capability_id.clone(),
        policy_decision_id: event.policy_decision_id.clone(),
        wsids: event.wsids.clone(),
        payload: serde_json::to_string(&event.payload)
            .map_err(|error| RecorderError::InvalidEvent(error.to_string()))?,
        content_sha256: content_sha256(event),
        owner_account_id: text("owner_account_id"),
        actor_principal_id: text("actor_principal_id"),
        access_space_id: text("access_space_id"),
        scope_workspace_id: text("workspace_id"),
        instance_id: text("instance_id"),
        editor_surface: text("editor_surface"),
        event_family: text("event_family"),
        diagnostic_id: text("diagnostic_id")
            .and_then(|id| Uuid::parse_str(&id).ok())
            .map(|id| id.to_string()),
        owner_session_id: owner.as_ref().map(|(session_id, _)| session_id.clone()),
        owner_workspace_id: owner.map(|(_, workspace_id)| workspace_id),
        memory_receipt_key: memory_receipt_key(event),
    })
}

fn decode_event(row: StoredEventRow) -> FlightRecorderEvent {
    let payload: Value = serde_json::from_str(&row.payload).unwrap_or(Value::Null);
    FlightRecorderEvent {
        event_id: row.event_id,
        trace_id: row.trace_id,
        timestamp: row.timestamp,
        actor: match row.actor.as_str() {
            "human" => FlightRecorderActor::Human,
            "agent" => FlightRecorderActor::Agent,
            _ => FlightRecorderActor::System,
        },
        actor_id: row.actor_id,
        event_type: stored_event_type(&row.event_type, &payload),
        job_id: row.job_id,
        workflow_id: row.workflow_id,
        model_id: row.model_id,
        model_session_id: row.model_session_id,
        wsids: row.wsids,
        activity_span_id: row.activity_span_id,
        session_span_id: row.session_span_id,
        capability_id: row.capability_id,
        policy_decision_id: row.policy_decision_id,
        payload,
    }
}

fn decode_diagnostic(row: StoredDiagnosticRow) -> Result<Diagnostic, StorageError> {
    let invalid = |error: crate::diagnostics::DiagnosticError| {
        StorageError::Serialization(error.to_string())
    };
    let severity = DiagnosticSeverity::from_str(row.severity.as_deref().unwrap_or_default())
        .map_err(invalid)?;
    let source = DiagnosticSource::from_str(&row.source).map_err(invalid)?;
    let surface = DiagnosticSurface::from_str(&row.surface).map_err(invalid)?;
    let link_confidence = row
        .link_confidence
        .as_deref()
        .map(LinkConfidence::from_str)
        .transpose()
        .map_err(invalid)?
        .unwrap_or_default();
    let mut diagnostic = Diagnostic {
        id: row.diagnostic_id,
        fingerprint: row.fingerprint,
        title: row.title,
        message: row.message.unwrap_or_default(),
        severity,
        source,
        surface,
        tool: row.tool,
        code: row.code,
        tags: None,
        wsid: row.wsid,
        job_id: row.job_id,
        model_id: None,
        actor: None,
        capability_id: None,
        policy_decision_id: None,
        locations: None,
        evidence_refs: None,
        link_confidence,
        status: None,
        count: None,
        first_seen: None,
        last_seen: None,
        timestamp: row.timestamp,
        updated_at: None,
    };
    if let Ok(metadata) = serde_json::from_str::<Value>(&row.metadata) {
        apply_metadata(&mut diagnostic, &metadata);
    }
    Ok(diagnostic)
}

/// The conditions of `filter` on the events, without its event id and its scope. A surface filter
/// needs the statement of [`surface_diagnostics`] before the read.
fn filter_conditions(filter: &EventFilter, bindings: &mut Object) -> Vec<String> {
    let mut conditions = Vec::new();
    let mut text = |name: &'static str, column: &str, value: &Option<String>| {
        if let Some(value) = value {
            conditions.push(format!("{column} = ${name}"));
            bind(bindings, name, value.clone());
        }
    };
    text("job_id", "job_id", &filter.job_id);
    text("model_session_id", "model_session_id", &filter.model_session_id);
    text("actor", "actor", &filter.actor);
    text("actor_id", "actor_id", &filter.actor_id);
    text("event_type", "event_type", &filter.event_type);
    if let Some(trace_id) = filter.trace_id {
        conditions.push("trace_id = $trace_id".to_string());
        bind(bindings, "trace_id", trace_id);
    }
    if let Some(from) = filter.from {
        conditions.push("timestamp >= $from".to_string());
        bind(bindings, "from", from);
    }
    if let Some(to) = filter.to {
        conditions.push("timestamp <= $to".to_string());
        bind(bindings, "to", to);
    }
    if let Some(wsid) = &filter.wsid {
        conditions.push("wsids CONTAINS $wsid".to_string());
        bind(bindings, "wsid", wsid.clone());
    }
    // The surface of an event depends on its kind, and is applied before the result window.
    if let Some(surface) = &filter.surface {
        conditions.push(
            "((event_type = 'diagnostic' AND diagnostic_id IN $surface_diagnostics) \
             OR (event_type = 'terminal_command' AND $surface IN ['system', 'terminal']) \
             OR (event_type = 'editor_edit' AND ($surface = 'system' OR editor_surface = $surface)) \
             OR (event_type = 'system' AND ($surface = 'system' \
                 OR (event_family = 'native_editor' AND editor_surface = $surface))) \
             OR (event_type NOT IN ['diagnostic', 'terminal_command', 'editor_edit', 'system'] \
                 AND $surface = 'system'))"
                .to_string(),
        );
        bind(bindings, "surface", surface.clone());
    }
    conditions
}

fn surface_diagnostics() -> String {
    format!(
        "LET $surface_diagnostics = (SELECT VALUE <string>diagnostic_id FROM {DIAGNOSTICS} \
         WHERE surface = $surface); "
    )
}

fn scope_conditions(scope: &ResourceScopeQuery, bindings: &mut Object) -> Vec<String> {
    let mut conditions = vec!["owner_account_id = $owner_account".to_string()];
    bind(
        bindings,
        "owner_account",
        scope.owner_account_id().as_uuid().to_string(),
    );
    if let Some(workspace) = scope.workspace() {
        conditions.push("scope_workspace_id = $scope_workspace".to_string());
        bind(bindings, "scope_workspace", workspace.as_str().to_owned());
    }
    conditions
}

fn where_clause(conditions: &[String]) -> String {
    if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    }
}

/// The second privacy layer: exact authorization of a decoded event. A malformed or partly
/// attributed payload fails closed.
fn authorized(event: &FlightRecorderEvent, scope: &ResourceScopeQuery) -> bool {
    serde_json::from_value::<ExactResourceScopeAttribution>(event.payload.clone())
        .is_ok_and(|attribution| attribution.authorize(scope).is_ok())
}

impl SurrealFlightRecorder {
    /// A recorder on `storage`, which keeps its rows for `retention_days`. Needs a Tokio runtime
    /// for its writer.
    pub fn new(storage: SurrealStorage, retention_days: u32) -> Result<Self, RecorderError> {
        Self::open(storage, retention_days, None)
    }

    /// A recorder on a new embedded store of its own, for tests. The store is removed with the
    /// recorder. A test that reads as a signed-in person must use [`Self::new`] on the store that
    /// holds its accounts instead.
    pub async fn new_for_test(retention_days: u32) -> Result<Self, RecorderError> {
        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .map_err(sink)?;
        Self::open(backend.storage.clone(), retention_days, Some(backend))
    }

    /// The store this recorder writes to.
    pub fn storage(&self) -> &SurrealStorage {
        &self.inner.storage
    }

    fn open(
        storage: SurrealStorage,
        retention_days: u32,
        test_store: Option<crate::storage::tests::EmbeddedTestBackend>,
    ) -> Result<Self, RecorderError> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| sink("the flight recorder needs a Tokio runtime"))?;
        let (queue, commands) = mpsc::channel(QUEUE_CAPACITY);
        let state = Arc::new(QueueState::default());
        runtime.spawn(write_queue(storage.clone(), Arc::clone(&state), commands));
        let inner = Arc::new(RecorderInner {
            storage: storage.clone(),
            retention_days,
            queue,
            state,
            admission: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            last_sequence: AtomicI64::new(0),
            #[cfg(feature = "test-utils")]
            proof_control: Arc::new(super::shutdown_proof::RecorderProofControl::default()),
            #[cfg(test)]
            fail_owner_reads: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_diagnostic_reads: AtomicBool::new(false),
            _test_store: test_store,
        });
        let drain: Arc<dyn RecorderDrain> = inner.clone();
        storage.drain_recorder_on_shutdown(Arc::downgrade(&drain) as Weak<dyn RecorderDrain>);
        Ok(Self { inner })
    }

    pub fn health(&self) -> RecorderHealth {
        let state = &self.inner.state;
        RecorderHealth {
            queued: state.queued.load(Ordering::Acquire) as u64,
            written: state.written.load(Ordering::Acquire),
            dropped: state.dropped.load(Ordering::Acquire),
            failed: state.failed.load(Ordering::Acquire),
            conflicts: state.conflicts.load(Ordering::Acquire),
            unwritten_at_close: state.unwritten_at_close.load(Ordering::Acquire),
        }
    }

    /// Waits until the rows queued before this call are written or counted as failed.
    pub async fn flush(&self) -> Result<(), RecorderError> {
        self.inner.flush().await
    }

    /// Fails unless `event`, recorded before, is in the store now. For a caller that is about to
    /// state durably that the event was recorded.
    pub async fn confirm(&self, event_id: Uuid) -> Result<(), RecorderError> {
        // An event that is stored counts, also while another row holds the queue up.
        let waited = self.flush().await;
        match self.stored_content(event_id).await? {
            Some(_) => Ok(()),
            None => Err(waited
                .err()
                .unwrap_or_else(|| sink(format!("event {event_id} was not written")))),
        }
    }

    /// A read sees what was recorded before it, unless the store is not writing just now: then it
    /// sees what is stored.
    async fn settle(&self) {
        let state = &self.inner.state;
        if state.queued.load(Ordering::Acquire) == 0 || state.stalled.load(Ordering::Acquire) {
            return;
        }
        if let Err(error) = self.flush().await {
            tracing::warn!(
                target: "handshake_core::flight_recorder",
                %error,
                "a Flight Recorder read does not see the rows that still wait"
            );
        }
    }

    /// Order of admission; rises also across starts.
    fn next_sequence(&self) -> i64 {
        let now = Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let previous = self
            .inner
            .last_sequence
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |last| {
                Some(now.max(last.saturating_add(1)))
            })
            .unwrap_or_default();
        now.max(previous.saturating_add(1))
    }

    fn enqueue(&self, row: Row) -> Result<(), RecorderError> {
        let state = &self.inner.state;
        state.queued.fetch_add(1, Ordering::AcqRel);
        if self.inner.queue.try_send(Command::Write(row)).is_ok() {
            return Ok(());
        }
        state.queued.fetch_sub(1, Ordering::AcqRel);
        let dropped = state.dropped.fetch_add(1, Ordering::AcqRel) + 1;
        tracing::error!(
            target: "handshake_core::flight_recorder",
            dropped,
            "a Flight Recorder row was not queued"
        );
        Err(not_queued())
    }

    async fn run(
        &self,
        session: RecorderSession,
        statement: String,
        bindings: Object,
    ) -> Result<surrealdb::IndexedResults, RecorderError> {
        self.inner
            .storage
            .flight_recorder_query(session, statement, bindings)
            .await
            .map_err(sink)
    }

    async fn rows<T>(
        &self,
        session: RecorderSession,
        statement: String,
        bindings: Object,
        index: usize,
    ) -> Result<Vec<T>, RecorderError>
    where
        T: SurrealValue,
    {
        self.run(session, statement, bindings)
            .await?
            .take(index)
            .map_err(sink)
    }

    async fn stored_content(&self, event_id: Uuid) -> Result<Option<String>, RecorderError> {
        let mut bindings = Object::new();
        bind(&mut bindings, "event_row", event_record(EVENTS, event_id));
        Ok(self
            .rows::<String>(
                RecorderSession::Writer,
                "SELECT VALUE content_sha256 FROM $event_row;".to_string(),
                bindings,
                0,
            )
            .await?
            .into_iter()
            .next())
    }

    async fn record_normalized(&self, event: &FlightRecorderEvent) -> Result<(), RecorderError> {
        let mut row = event_row(event)?;
        let event_id = row.event_id;
        let shard = usize::from(event_id.as_bytes()[15]) % self.inner.admission.len();
        let _admitted = self.inner.admission[shard].lock().await;

        // Pending first: the writer removes an entry only after its commit, so the id is in the
        // queue, in the store, or new.
        let queued = locked(&self.inner.state.pending_events)
            .get(&event_id)
            .cloned();
        let known = match queued {
            Some(content) => Some(content),
            None => self.stored_content(event_id).await?,
        };
        if let Some(content) = known {
            return if content == row.content_sha256 {
                Ok(())
            } else {
                Err(divergent(event_id))
            };
        }

        row.ingest_sequence = self.next_sequence();
        locked(&self.inner.state.pending_events).insert(event_id, row.content_sha256.clone());
        let queued = self.enqueue(Row::Event(Box::new(row)));
        if queued.is_err() {
            locked(&self.inner.state.pending_events).remove(&event_id);
        }
        queued
    }

    async fn events_from(
        &self,
        session: RecorderSession,
        statement: String,
        bindings: Object,
        index: usize,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Ok(self
            .rows::<StoredEventRow>(session, statement, bindings, index)
            .await?
            .into_iter()
            .map(decode_event)
            .collect())
    }

    /// The newest events that match `filter`; with a `reader` also bound to its principal and access
    /// space. `proven` are events without scope that the caller has proven to be the reader's.
    async fn query_events(
        &self,
        filter: EventFilter,
        reader: Option<&ExactResourceScopeAttribution>,
        proven: &[Uuid],
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        // A queued event of another id cannot match a read of one id.
        match filter.event_id {
            Some(event_id) => {
                if locked(&self.inner.state.pending_events).contains_key(&event_id) {
                    self.settle().await;
                }
            }
            None => self.settle().await,
        }
        let mut bindings = Object::new();
        let mut statement = String::new();
        let mut index = 0;
        if filter.surface.is_some() {
            statement.push_str(&surface_diagnostics());
            index = 1;
        }
        let mut conditions = filter_conditions(&filter, &mut bindings);
        let resource_scope = filter.resource_scope.clone();

        // First privacy layer: denied rows never leave the store.
        let mut scoped = match &resource_scope {
            Some(scope) => scope_conditions(scope, &mut bindings),
            None => Vec::new(),
        };
        if let Some(reader) = reader {
            scoped.push("actor_principal_id = $principal".to_string());
            bind(&mut bindings, "principal", reader.actor_principal_id.to_string());
            scoped.push("access_space_id = $space".to_string());
            bind(&mut bindings, "space", reader.access_space_id.to_string());
        }
        if !scoped.is_empty() {
            let mut condition = format!("({})", scoped.join(" AND "));
            if !proven.is_empty() {
                condition = format!("({condition} OR event_id IN $proven)");
                bind(&mut bindings, "proven", proven.to_vec());
            }
            conditions.push(condition);
        }

        let source = match filter.event_id {
            Some(event_id) => {
                bind(&mut bindings, "event_row", event_record(EVENTS, event_id));
                "$event_row"
            }
            None => EVENTS,
        };
        statement.push_str(&format!(
            "SELECT {EVENT_COLUMNS} FROM {source}{}{NEWEST_EVENTS_FIRST}{EVENT_WINDOW};",
            where_clause(&conditions)
        ));
        let session = if resource_scope.is_some() {
            RecorderSession::Request
        } else {
            RecorderSession::Writer
        };
        let mut events = self.events_from(session, statement, bindings, index).await?;
        if let Some(scope) = &resource_scope {
            events.retain(|event| {
                (proven.contains(&event.event_id) && !names_author(&event.payload))
                    || authorized(event, scope)
            });
        }
        Ok(events)
    }

    /// Lists the events that `reader` recorded. Account and workspace replace any scope in `filter`;
    /// principal and access space are compared in the store too, so the events of other principals
    /// cannot fill the bounded result window. The session is not compared: a person keeps the own
    /// history after a new login. `proven` names events without scope of which the caller has proven,
    /// with [`Self::memory_event_receipts`] or [`Self::events_of_sessions`], that `reader` caused them.
    pub(crate) async fn list_events_of_reader(
        &self,
        mut filter: EventFilter,
        reader: &ExactResourceScopeAttribution,
        proven: &[Uuid],
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        filter.resource_scope = Some(
            ResourceScopeQuery::for_owner(reader.owner_account_id)
                .within_workspace(reader.workspace_id.clone()),
        );
        self.query_events(filter, Some(reader), proven).await
    }

    /// The memory events 001 to 004 that match `filter` and carry no scope, newest first, each with
    /// the idempotency key of the receipt that the login of its author stored. Their payload is a
    /// closed contract without scope fields, so the receipt is the only proof of the author. The
    /// scope in `filter` is not used: this names rows of every author and is not for a caller.
    pub(crate) async fn memory_event_receipts(
        &self,
        filter: EventFilter,
    ) -> Result<Vec<(Uuid, String)>, RecorderError> {
        #[derive(SurrealValue)]
        struct Receipt {
            event_id: Uuid,
            memory_receipt_key: String,
        }
        self.settle().await;
        let mut bindings = Object::new();
        let mut statement = String::new();
        let mut index = 0;
        if filter.surface.is_some() {
            statement.push_str(&surface_diagnostics());
            index = 1;
        }
        let mut conditions = filter_conditions(&filter, &mut bindings);
        if let Some(event_id) = filter.event_id {
            conditions.push("event_id = $event_id".to_string());
            bind(&mut bindings, "event_id", event_id);
        }
        conditions.push("memory_receipt_key != NONE".to_string());
        statement.push_str(&format!(
            "SELECT event_id, memory_receipt_key FROM (SELECT event_id, memory_receipt_key, timestamp, \
             ingest_sequence FROM {EVENTS}{}{NEWEST_EVENTS_FIRST});",
            where_clause(&conditions)
        ));
        Ok(self
            .rows::<Receipt>(RecorderSession::Writer, statement, bindings, index)
            .await?
            .into_iter()
            .map(|receipt| (receipt.event_id, receipt.memory_receipt_key))
            .collect())
    }

    /// The newest events that match `filter` and were recorded inside a request of one of
    /// `sessions` for the workspace of `filter`, at most one result window. The scope in `filter`
    /// is not used: the caller must take the sessions from the authorized login.
    pub(crate) async fn events_of_sessions(
        &self,
        filter: EventFilter,
        sessions: &[String],
    ) -> Result<Vec<Uuid>, RecorderError> {
        let Some(workspace_id) = filter.wsid.clone().filter(|_| !sessions.is_empty()) else {
            return Ok(Vec::new());
        };
        #[cfg(test)]
        if self.inner.fail_owner_reads.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(sink("INJECTED_OWNER_READ_FAULT"));
        }
        self.settle().await;
        let mut bindings = Object::new();
        let mut statement = String::new();
        let mut index = 0;
        if filter.surface.is_some() {
            statement.push_str(&surface_diagnostics());
            index = 1;
        }
        let mut conditions = filter_conditions(&filter, &mut bindings);
        if let Some(event_id) = filter.event_id {
            conditions.push("event_id = $event_id".to_string());
            bind(&mut bindings, "event_id", event_id);
        }
        conditions.push("owner_workspace_id = $owner_workspace".to_string());
        conditions.push("owner_session_id IN $owner_sessions".to_string());
        bind(&mut bindings, "owner_workspace", workspace_id);
        bind(&mut bindings, "owner_sessions", sessions.to_vec());
        statement.push_str(&format!(
            "SELECT VALUE event_id FROM (SELECT event_id, timestamp, ingest_sequence FROM {EVENTS}{}\
             {NEWEST_EVENTS_FIRST}{EVENT_WINDOW});",
            where_clause(&conditions)
        ));
        self.rows(RecorderSession::Request, statement, bindings, index)
            .await
    }

    #[cfg(test)]
    pub(crate) fn fail_writes(&self, fail: bool) {
        self.inner.state.fail_writes.store(fail, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fail_diagnostic_reads(&self, fail: bool) {
        self.inner.fail_diagnostic_reads.store(fail, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn fail_owner_reads(&self) {
        self.inner
            .fail_owner_reads
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The events, of one workspace or of all, that name the login whose request recorded them.
    #[cfg(test)]
    pub(crate) async fn owned_event_ids(
        &self,
        workspace_id: Option<&str>,
    ) -> Result<Vec<Uuid>, RecorderError> {
        self.settle().await;
        let mut bindings = Object::new();
        let mut conditions = vec!["owner_session_id != NONE".to_string()];
        if let Some(workspace_id) = workspace_id {
            conditions.push("owner_workspace_id = $owner_workspace".to_string());
            bind(&mut bindings, "owner_workspace", workspace_id.to_owned());
        }
        let statement = format!(
            "SELECT VALUE event_id FROM {EVENTS}{};",
            where_clause(&conditions)
        );
        self.rows(RecorderSession::Writer, statement, bindings, 0)
            .await
    }

    /// Job, kind and recording login of every stored event.
    #[cfg(test)]
    pub(crate) async fn event_logins(
        &self,
    ) -> Result<Vec<(String, String, Option<String>)>, RecorderError> {
        #[derive(SurrealValue)]
        struct Login {
            job_id: Option<String>,
            event_type: String,
            owner_session_id: Option<String>,
        }
        self.settle().await;
        let statement = format!(
            "SELECT job_id, event_type, owner_session_id FROM {EVENTS} ORDER BY job_id, event_type;"
        );
        Ok(self
            .rows::<Login>(RecorderSession::Writer, statement, Object::new(), 0)
            .await?
            .into_iter()
            .map(|login| {
                (
                    login.job_id.unwrap_or_default(),
                    login.event_type,
                    login.owner_session_id,
                )
            })
            .collect())
    }

    /// Records without the payload check, so a fixture can hold every event type.
    #[cfg(test)]
    pub(crate) async fn record_unchecked(
        &self,
        mut event: FlightRecorderEvent,
    ) -> Result<(), RecorderError> {
        event.normalize_payload();
        self.record_normalized(&event).await
    }

    /// Removes every event, as a lost recorder would have.
    #[cfg(test)]
    pub(crate) async fn lose_all_events(&self) -> Result<(), RecorderError> {
        self.flush().await?;
        let statement = format!("DELETE {EVENTS};");
        self.run(RecorderSession::Purge, statement, Object::new())
            .await
            .map(drop)
    }

    /// The model instances that recorded events, one entry each, for the local session list.
    pub async fn recorded_instances(&self) -> Result<Vec<RecordedInstance>, RecorderError> {
        #[derive(SurrealValue)]
        struct Seen {
            instance_id: String,
            timestamp: DateTime<Utc>,
            model_id: Option<String>,
            payload: Option<String>,
        }
        self.settle().await;
        let statement = format!(
            "SELECT instance_id, timestamp, model_id, \
             IF string::contains(payload, '\"worktree_id\"') THEN payload END AS payload \
             FROM {EVENTS} WHERE instance_id != NONE;"
        );
        let seen = self
            .rows::<Seen>(RecorderSession::Writer, statement, Object::new(), 0)
            .await?;

        let mut instances: BTreeMap<String, RecordedInstance> = BTreeMap::new();
        for event in seen {
            let instance = instances
                .entry(event.instance_id.clone())
                .or_insert_with(|| RecordedInstance {
                    instance_id: event.instance_id,
                    first_seen: event.timestamp,
                    last_seen: event.timestamp,
                    events: 0,
                    model_id: None,
                    worktree_id: None,
                });
            instance.first_seen = instance.first_seen.min(event.timestamp);
            instance.last_seen = instance.last_seen.max(event.timestamp);
            instance.events += 1;
            instance.model_id = instance.model_id.take().or(event.model_id);
            instance.worktree_id = instance.worktree_id.take().or_else(|| {
                let payload: Value = serde_json::from_str(event.payload.as_deref()?).ok()?;
                payload.get("worktree_id")?.as_str().map(str::to_owned)
            });
        }
        Ok(instances.into_values().collect())
    }

    /// Every event of a job or of a workflow run, newest first and without a result window.
    pub(crate) async fn event_ids_by_correlation(
        &self,
        column: CorrelationColumn,
        id: &str,
    ) -> Result<Vec<Uuid>, RecorderError> {
        self.settle().await;
        let column = match column {
            CorrelationColumn::Job => "job_id",
            CorrelationColumn::Workflow => "workflow_id",
        };
        let mut bindings = Object::new();
        bind(&mut bindings, "correlation", id.to_owned());
        let statement = format!(
            "SELECT VALUE event_id FROM (SELECT event_id, timestamp FROM {EVENTS} \
             WHERE {column} = $correlation ORDER BY timestamp DESC, event_id DESC);"
        );
        self.rows(RecorderSession::Writer, statement, bindings, 0)
            .await
    }

    /// Keeps the redacted output of a terminal command.
    pub fn store_terminal_output_redacted(
        &self,
        event_id: Uuid,
        stdout_redacted: &str,
        stderr_redacted: &str,
    ) -> Result<(), RecorderError> {
        self.enqueue(Row::TerminalOutput(Box::new(TerminalOutputRow {
            event_id,
            ts_utc: to_microseconds(Utc::now()),
            stdout_redacted: Some(stdout_redacted.to_owned()),
            stderr_redacted: Some(stderr_redacted.to_owned()),
        })))
    }

    /// Keeps a redacted tool payload and names it by its artifact handle and hash.
    pub fn store_tool_payload_redacted(
        &self,
        tool_call_id: Uuid,
        payload_kind: &str,
        payload_redacted: &Value,
    ) -> Result<(ArtifactHandle, String), RecorderError> {
        let payload_sha256 = canonical_json_sha256_hex(payload_redacted);
        let artifact_path =
            format!("data/flight_recorder/tool_payloads/{tool_call_id}/{payload_kind}.json");
        self.enqueue(Row::ToolPayload(Box::new(ToolPayloadRow {
            tool_call_id,
            payload_kind: payload_kind.to_owned(),
            ts_utc: to_microseconds(Utc::now()),
            artifact_path: artifact_path.clone(),
            payload: serde_json::to_string(payload_redacted)
                .map_err(|error| RecorderError::InvalidEvent(error.to_string()))?,
            payload_sha256: payload_sha256.clone(),
        })))?;
        Ok((
            ArtifactHandle::new(tool_call_id, artifact_path),
            payload_sha256,
        ))
    }

    /// Keeps a tool breadcrumb. Its `event_id` and, if unset, its time are set here.
    pub fn record_breadcrumb(
        &self,
        mut breadcrumb: FrBreadcrumb,
    ) -> Result<(), RecorderError> {
        breadcrumb.event_id = self.next_sequence();
        if breadcrumb.ts_utc == DateTime::<Utc>::default() {
            breadcrumb.ts_utc = Utc::now();
        }
        breadcrumb.ts_utc = to_microseconds(breadcrumb.ts_utc);
        self.enqueue(Row::Breadcrumb(Box::new(breadcrumb)))
    }

    /// The tool breadcrumbs in the order of recording.
    pub async fn list_breadcrumbs(&self) -> Result<Vec<FrBreadcrumb>, RecorderError> {
        self.settle().await;
        let statement = format!(
            "SELECT event_id, ts_utc, session_id, task_id, job_id, workflow_run_id, event_kind, \
             source, level, message, payload FROM {FR_EVENTS} ORDER BY event_id ASC;"
        );
        self.rows(RecorderSession::Writer, statement, Object::new(), 0)
            .await
    }

    pub async fn tool_payload(
        &self,
        tool_call_id: Uuid,
        payload_kind: &str,
    ) -> Result<Option<ToolPayloadRow>, RecorderError> {
        self.settle().await;
        let mut bindings = Object::new();
        bind(&mut bindings, "tool_call_id", tool_call_id);
        bind(&mut bindings, "payload_kind", payload_kind.to_owned());
        let statement = format!(
            "SELECT tool_call_id, payload_kind, ts_utc, artifact_path, payload, payload_sha256 \
             FROM {TOOL_PAYLOADS} WHERE tool_call_id = $tool_call_id AND payload_kind = $payload_kind;"
        );
        Ok(self
            .rows(RecorderSession::Writer, statement, bindings, 0)
            .await?
            .into_iter()
            .next())
    }

    pub async fn terminal_output(
        &self,
        event_id: Uuid,
    ) -> Result<Option<TerminalOutputRow>, RecorderError> {
        self.settle().await;
        let mut bindings = Object::new();
        bind(&mut bindings, "row", event_record(TERMINAL_OUTPUT, event_id));
        Ok(self
            .rows(
                RecorderSession::Writer,
                "SELECT event_id, ts_utc, stdout_redacted, stderr_redacted FROM $row;".to_string(),
                bindings,
                0,
            )
            .await?
            .into_iter()
            .next())
    }

    /// Deletes, in bounded steps, the rows of `table` that match `condition` and returns how many.
    async fn delete_rows(
        &self,
        table: &str,
        condition: &str,
        bindings: Object,
    ) -> Result<u64, RecorderError> {
        self.delete_rows_after("", 0, table, condition, bindings).await
    }

    /// [`Self::delete_rows`] with `prelude` run before each batch; `prelude_statements` is the
    /// number of statements in it.
    async fn delete_rows_after(
        &self,
        prelude: &str,
        prelude_statements: usize,
        table: &str,
        condition: &str,
        bindings: Object,
    ) -> Result<u64, RecorderError> {
        let statement = format!(
            "{prelude}LET $ids = (SELECT VALUE id FROM {table} WHERE {condition} LIMIT {DELETE_BATCH}); \
             DELETE $ids RETURN NONE; \
             RETURN [array::len($ids), array::len((SELECT VALUE id FROM $ids))];"
        );
        let mut deleted = 0;
        loop {
            let counts = self
                .rows::<i64>(
                    RecorderSession::Purge,
                    statement.clone(),
                    bindings.clone(),
                    prelude_statements + 2,
                )
                .await?;
            let (Some(&selected), Some(&left)) = (counts.first(), counts.get(1)) else {
                return Err(sink(format!("no count of the rows deleted from {table}")));
            };
            // A delete that the store refuses without an error would select the same rows again.
            if left != 0 {
                return Err(sink(format!("the store did not delete {left} rows of {table}")));
            }
            deleted += selected.unsigned_abs();
            if selected.unsigned_abs() < DELETE_BATCH as u64 {
                return Ok(deleted);
            }
        }
    }

    /// Deletes what is older than the retention window at `now`. A diagnostic stays while an event
    /// names it, so it is kept at least as long as its events.
    pub async fn purge_older_than_window(&self, now: DateTime<Utc>) -> Result<u64, RecorderError> {
        // Old rows are removed also while new ones cannot be written: it may be what frees space.
        self.settle().await;
        let cutoff = now - chrono::Duration::days(i64::from(self.inner.retention_days));
        let mut bindings = Object::new();
        bind(&mut bindings, "cutoff", cutoff);
        let mut deleted = 0;
        for (table, condition) in [
            (EVENTS, "timestamp < $cutoff"),
            (FR_EVENTS, "ts_utc < $cutoff"),
            (TERMINAL_OUTPUT, "ts_utc < $cutoff"),
            (TOOL_PAYLOADS, "ts_utc < $cutoff"),
        ] {
            deleted += self.delete_rows(table, condition, bindings.clone()).await?;
        }
        deleted += self
            .delete_rows_after(
                &format!(
                    "LET $named = (SELECT VALUE diagnostic_id FROM {EVENTS} \
                     WHERE diagnostic_id != NONE); "
                ),
                1,
                DIAGNOSTICS,
                "timestamp < $cutoff AND <string>diagnostic_id NOT IN $named",
                bindings,
            )
            .await?;
        Ok(deleted)
    }

    /// The diagnostics that match `filter` and, with an `owner`, belong to it.
    async fn select_diagnostics(
        &self,
        mut filter: DiagFilter,
        owner: Option<&DiagnosticOwner>,
        id: Option<Uuid>,
    ) -> Result<Vec<Diagnostic>, StorageError> {
        let failed = |error: RecorderError| StorageError::Database(error.to_string());
        if owner.is_some_and(|owner| owner.sessions.is_empty()) {
            return Ok(Vec::new());
        }
        self.settle().await;
        let mut conditions = Vec::new();
        let mut bindings = Object::new();
        if let Some(owner) = owner {
            // The owner binds the workspace. A diagnostic without one belongs to its person in every
            // workspace, so the filter must not drop it when it names the workspace of `owner`.
            filter.wsid.take_if(|named| *named == owner.workspace_id);
            conditions.push("(owner_workspace_id = $owner_workspace OR owner_workspace_id = NONE)".to_string());
            conditions.push("owner_session_id IN $owner_sessions".to_string());
            bind(&mut bindings, "owner_workspace", owner.workspace_id.clone());
            bind(&mut bindings, "owner_sessions", owner.sessions.clone());
        }
        let mut text = |name: &'static str, value: Option<String>| {
            if let Some(value) = value {
                conditions.push(format!("{name} = ${name}"));
                bind(&mut bindings, name, value);
            }
        };
        text("severity", filter.severity.map(|severity| severity.as_str().to_string()));
        text("source", filter.source);
        text("surface", filter.surface.map(|surface| surface.as_str().to_string()));
        text("wsid", filter.wsid);
        text("job_id", filter.job_id.map(|job_id| job_id.to_string()));
        text("fingerprint", filter.fingerprint);
        if let Some(from) = filter.from {
            conditions.push("timestamp >= $from".to_string());
            bind(&mut bindings, "from", from);
        }
        if let Some(to) = filter.to {
            conditions.push("timestamp <= $to".to_string());
            bind(&mut bindings, "to", to);
        }
        let source = match id {
            Some(id) => {
                bind(&mut bindings, "diagnostic", event_record(DIAGNOSTICS, id));
                "$diagnostic"
            }
            None => DIAGNOSTICS,
        };
        let mut statement = format!(
            "SELECT diagnostic_id, fingerprint, title, message, severity, source, surface, tool, \
             code, wsid, job_id, link_confidence, timestamp, metadata FROM {source}{} \
             ORDER BY timestamp DESC",
            where_clause(&conditions)
        );
        if let Some(limit) = filter.limit {
            statement.push_str(" LIMIT $limit");
            bind(&mut bindings, "limit", i64::from(limit));
        }
        statement.push(';');
        let session = if owner.is_some() {
            RecorderSession::Request
        } else {
            RecorderSession::Writer
        };
        self.rows::<StoredDiagnosticRow>(session, statement, bindings, 0)
            .await
            .map_err(failed)?
            .into_iter()
            .map(decode_diagnostic)
            .collect()
    }

    /// The diagnostics of `owner` that match `filter`.
    pub(crate) async fn own_diagnostics(
        &self,
        filter: DiagFilter,
        owner: &DiagnosticOwner,
    ) -> Result<Vec<Diagnostic>, StorageError> {
        self.select_diagnostics(filter, Some(owner), None).await
    }

    /// The diagnostics of `owner` that match `filter`, grouped and counted without those of others.
    pub(crate) async fn own_problems(
        &self,
        mut filter: DiagFilter,
        owner: &DiagnosticOwner,
    ) -> Result<Vec<ProblemGroup>, StorageError> {
        let limit = filter.limit.take();
        let diagnostics = self.select_diagnostics(filter, Some(owner), None).await?;
        Ok(problem_groups(diagnostics, limit))
    }

    /// The diagnostic `id`, if it exists and belongs to `owner`.
    pub(crate) async fn own_diagnostic(
        &self,
        id: Uuid,
        owner: &DiagnosticOwner,
    ) -> Result<Option<Diagnostic>, StorageError> {
        let found = self
            .select_diagnostics(DiagFilter::default(), Some(owner), Some(id))
            .await?;
        Ok(found.into_iter().next())
    }

    async fn record_diagnostic_row(&self, diagnostic: &Diagnostic) -> Result<(), StorageError> {
        let failed = |error: RecorderError| StorageError::Database(error.to_string());
        if let Some(job_id) = diagnostic.job_id.as_deref() {
            Uuid::parse_str(job_id).map_err(|_| StorageError::Validation("invalid job_id uuid"))?;
        }
        let owner = diagnostic_owner(diagnostic);
        let row = DiagnosticRow {
            diagnostic_id: diagnostic.id,
            fingerprint: diagnostic.fingerprint.clone(),
            title: diagnostic.title.clone(),
            message: Some(diagnostic.message.clone()),
            severity: Some(diagnostic.severity.as_str().to_string()),
            source: diagnostic.source.as_str(),
            surface: diagnostic.surface.as_str().to_string(),
            tool: diagnostic.tool.clone(),
            code: diagnostic.code.clone(),
            wsid: diagnostic.wsid.clone(),
            job_id: diagnostic.job_id.clone(),
            link_confidence: Some(diagnostic.link_confidence.as_str().to_string()),
            timestamp: to_microseconds(diagnostic.timestamp),
            metadata: serde_json::to_string(&diagnostic_metadata(diagnostic))?,
            owner_session_id: owner.as_ref().map(|(session_id, _)| session_id.clone()),
            owner_workspace_id: owner.and_then(|(_, workspace_id)| workspace_id),
        };
        let id = row.diagnostic_id;
        // A diagnostic id is stored once, and one id is admitted at a time.
        let shard = usize::from(id.as_bytes()[15]) % self.inner.admission.len();
        let _admitted = self.inner.admission[shard].lock().await;
        #[cfg(test)]
        if self.inner.fail_diagnostic_reads.load(Ordering::SeqCst) {
            return Err(failed(sink("injected diagnostic read failure")));
        }
        // Pending first: the writer removes an entry only after its commit.
        let pending = locked(&self.inner.state.pending_diagnostics).contains_key(&id);
        let stored = pending || {
            let mut bindings = Object::new();
            bind(&mut bindings, "diagnostic", event_record(DIAGNOSTICS, id));
            !self
                .rows::<Uuid>(
                    RecorderSession::Writer,
                    "SELECT VALUE diagnostic_id FROM $diagnostic;".to_string(),
                    bindings,
                    0,
                )
                .await
                .map_err(failed)?
                .is_empty()
        };
        if stored {
            return Err(StorageError::Database(format!(
                "diagnostic {id} is already recorded"
            )));
        }
        locked(&self.inner.state.pending_diagnostics).insert(id, ());
        let queued = self.enqueue(Row::Diagnostic(Box::new(row)));
        if queued.is_err() {
            locked(&self.inner.state.pending_diagnostics).remove(&id);
        }
        queued.map_err(failed)
    }
}

/// What the recorder knows of one model instance.
#[derive(Clone, Debug)]
pub struct RecordedInstance {
    pub instance_id: String,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub events: u64,
    pub model_id: Option<String>,
    pub worktree_id: Option<String>,
}

/// The correlation that names a set of events.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CorrelationColumn {
    Job,
    Workflow,
}

impl RecorderInner {
    /// Waits until the rows queued before are written or dropped, at most [`FLUSH_LIMIT`].
    async fn flush(&self) -> Result<(), RecorderError> {
        let written = async {
            let (answer, written) = oneshot::channel();
            self.queue
                .send(Command::Flush(answer))
                .await
                .map_err(|_| sink("the flight recorder writer has ended"))?;
            written
                .await
                .map_err(|_| sink("the flight recorder writer has ended"))
        };
        tokio::time::timeout(FLUSH_LIMIT, written)
            .await
            .map_err(|_| sink("flight recorder rows still wait to be written"))?
    }
}

#[async_trait]
impl RecorderDrain for RecorderInner {
    async fn drain_before_close(&self, limit: Duration) {
        if self.state.queued.load(Ordering::Acquire) == 0 {
            return;
        }
        let drained = tokio::time::timeout(limit, self.flush()).await;
        if matches!(drained, Ok(Ok(()))) {
            return;
        }
        let left = self.state.queued.load(Ordering::Acquire) as u64;
        self.state
            .unwritten_at_close
            .fetch_add(left, Ordering::AcqRel);
        tracing::error!(
            target: "handshake_core::flight_recorder",
            unwritten = left,
            "Flight Recorder rows were not written before the store closed"
        );
    }
}

#[derive(Default)]
struct Batch {
    events: Vec<EventRow>,
    diagnostics: Vec<DiagnosticRow>,
    fr_events: Vec<FrBreadcrumb>,
    terminal_outputs: Vec<TerminalOutputRow>,
    tool_payloads: Vec<ToolPayloadRow>,
}

impl Batch {
    fn of(rows: &[&Row]) -> Self {
        let mut batch = Self::default();
        for row in rows {
            match row {
                Row::Event(row) => batch.events.push((**row).clone()),
                Row::Diagnostic(row) => batch.diagnostics.push((**row).clone()),
                Row::Breadcrumb(row) => batch.fr_events.push((**row).clone()),
                Row::TerminalOutput(row) => batch.terminal_outputs.push((**row).clone()),
                Row::ToolPayload(row) => batch.tool_payloads.push((**row).clone()),
            }
        }
        batch
    }

    fn bindings(self) -> Object {
        let mut bindings = Object::new();
        bind(&mut bindings, "events", self.events);
        bind(&mut bindings, "diagnostics", self.diagnostics);
        bind(&mut bindings, "fr_events", self.fr_events);
        bind(&mut bindings, "terminal_outputs", self.terminal_outputs);
        bind(&mut bindings, "tool_payloads", self.tool_payloads);
        bindings
    }
}

/// The record of a row that is keyed by a uuid.
fn event_record(table: &str, id: Uuid) -> RecordId {
    RecordId::new(table, surrealdb::types::Uuid::from(id))
}

fn row_record(row: &Row) -> RecordId {
    match row {
        Row::Event(row) => event_record(EVENTS, row.event_id),
        Row::Diagnostic(row) => event_record(DIAGNOSTICS, row.diagnostic_id),
        Row::Breadcrumb(row) => RecordId::new(FR_EVENTS, row.event_id),
        Row::TerminalOutput(row) => event_record(TERMINAL_OUTPUT, row.event_id),
        Row::ToolPayload(row) => RecordId::new(
            TOOL_PAYLOADS,
            surrealdb::types::Array::from(vec![
                SurrealValue::into_value(row.tool_call_id),
                StoreValue::String(row.payload_kind.clone()),
            ]),
        ),
    }
}

/// Commits `rows` and reports for each whether the store has it now, and for an event whether with
/// the queued content. A write that the store refuses without an error is found here too.
async fn commit(
    storage: &SurrealStorage,
    rows: &[&Row],
) -> Result<Vec<Stored>, SurrealStorageError> {
    storage
        .flight_recorder_query(
            RecorderSession::Writer,
            WRITE_SQL.to_string(),
            Batch::of(rows).bindings(),
        )
        .await?;
    #[derive(SurrealValue)]
    struct Present {
        id: RecordId,
        content_sha256: Option<String>,
    }
    let mut bindings = Object::new();
    bind(
        &mut bindings,
        "rows",
        rows.iter().map(|row| row_record(row)).collect::<Vec<_>>(),
    );
    let present: Vec<Present> = storage
        .flight_recorder_query(
            RecorderSession::Writer,
            "SELECT id, content_sha256 FROM $rows;".to_string(),
            bindings,
        )
        .await?
        .take(0)?;
    Ok(rows
        .iter()
        .map(|row| {
            let wanted = row_record(row);
            match present.iter().find(|present| present.id == wanted) {
                None => Stored::Missing,
                Some(present) => match *row {
                    Row::Event(row)
                        if present.content_sha256.as_deref() != Some(&row.content_sha256) =>
                    {
                        Stored::Different
                    }
                    _ => Stored::Written,
                },
            }
        })
        .collect())
}

#[derive(Clone, Copy)]
enum Stored {
    Written,
    Different,
    Missing,
}

/// [`commit`], which a test can make fail.
async fn store(
    storage: &SurrealStorage,
    state: &QueueState,
    rows: &[&Row],
) -> Result<Vec<Stored>, SurrealStorageError> {
    #[cfg(test)]
    if state.fail_writes.load(Ordering::SeqCst) {
        return Err(SurrealStorageError::InvalidModelLaneRecord {
            reason: "injected flight recorder write failure",
        });
    }
    #[cfg(not(test))]
    let _ = state;
    commit(storage, rows).await
}

/// A row that the writer holds.
struct Held {
    /// Place in the order of arrival.
    place: u64,
    /// How often the store refused the row while it wrote other rows.
    refusals: u32,
    row: Row,
}

/// Writes the held rows. Afterwards `held` keeps only those to try again: all of them while the
/// store does not write. A row is dropped only when the store answers and does not take it: it
/// reports no error and has no row, or it refused the row [`REFUSALS_BEFORE_DROP`] times while it
/// wrote other rows. The store gives no reliable kind of error for a refused content.
async fn write_rows(storage: &SurrealStorage, state: &QueueState, held: &mut Vec<Held>) {
    let rows: Vec<&Row> = held.iter().map(|held| &held.row).collect();
    let mut outcomes: Vec<Option<Stored>> = vec![None; rows.len()];
    let mut refused = Vec::new();
    let mut unproven = 0;
    match store(storage, state, &rows).await {
        Ok(all) => {
            for (slot, outcome) in outcomes.iter_mut().zip(all) {
                *slot = Some(outcome);
            }
        }
        Err(error) => {
            // The first failure is loud; the tries that follow are not.
            if !state.stalled.load(Ordering::Acquire) {
                tracing::warn!(
                    target: "handshake_core::flight_recorder",
                    %error,
                    rows = rows.len(),
                    "a Flight Recorder batch was not written"
                );
            }
            // After a timeout every further statement would wait as long again.
            if !matches!(error, SurrealStorageError::StatementTimeout { .. }) {
                let mut wrote = false;
                for (index, row) in rows.iter().enumerate() {
                    match store(storage, state, std::slice::from_ref(row)).await {
                        Ok(one) => {
                            outcomes[index] = one.first().copied();
                            wrote = true;
                        }
                        Err(SurrealStorageError::StatementTimeout { .. }) => break,
                        Err(_) => {
                            refused.push(index);
                            if !wrote && refused.len() >= REFUSED_BEFORE_PAUSE {
                                break;
                            }
                        }
                    }
                }
                // Without one written row the store may be down, and nothing is said about a
                // row. Those tried go last, so that other rows are tried first.
                if !wrote {
                    unproven = refused.len();
                    refused.clear();
                }
            }
        }
    }
    drop(rows);
    for index in refused {
        held[index].refusals += 1;
        if held[index].refusals >= REFUSALS_BEFORE_DROP {
            tracing::error!(
                target: "handshake_core::flight_recorder",
                "the store refuses a Flight Recorder row; it is dropped"
            );
            outcomes[index] = Some(Stored::Missing);
        }
    }

    let mut kept = Vec::new();
    for (held, outcome) in held.drain(..).zip(outcomes) {
        let Some(outcome) = outcome else {
            kept.push(held);
            continue;
        };
        match outcome {
            Stored::Written => state.written.fetch_add(1, Ordering::AcqRel),
            Stored::Different => state.conflicts.fetch_add(1, Ordering::AcqRel),
            Stored::Missing => state.failed.fetch_add(1, Ordering::AcqRel),
        };
        forget(state, &held.row);
    }
    let unproven = unproven.min(kept.len());
    kept.rotate_left(unproven);
    *held = kept;
}

/// A row has left the queue.
fn forget(state: &QueueState, row: &Row) {
    match row {
        Row::Event(row) => {
            locked(&state.pending_events).remove(&row.event_id);
        }
        Row::Diagnostic(row) => {
            locked(&state.pending_diagnostics).remove(&row.diagnostic_id);
        }
        _ => {}
    }
    state.queued.fetch_sub(1, Ordering::AcqRel);
}

/// A stored notice that rows were lost, so the loss is visible in the recorder itself.
fn loss_notice(dropped: u64, failed: u64, conflicts: u64) -> Option<Row> {
    let mut event = system_event("Flight Recorder rows were not written", "flight_recorder");
    event.payload["level"] = json!("error");
    event.payload["dropped"] = json!(dropped);
    event.payload["failed"] = json!(failed);
    event.payload["conflicts"] = json!(conflicts);
    let mut row = event_row(&event).ok()?;
    row.ingest_sequence = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    Some(Row::Event(Box::new(row)))
}

/// What the writer has received and not yet settled.
#[derive(Default)]
struct Inbox {
    held: Vec<Held>,
    /// Waiting callers, each with the number of rows that arrived before it.
    flushes: Vec<(u64, oneshot::Sender<()>)>,
    arrived: u64,
}

impl Inbox {
    fn take(&mut self, command: Command) {
        match command {
            Command::Write(row) => {
                self.held.push(Held {
                    place: self.arrived,
                    refusals: 0,
                    row,
                });
                self.arrived += 1;
            }
            Command::Flush(answer) => self.flushes.push((self.arrived, answer)),
        }
    }

    /// Answers the callers whose rows have all left the queue.
    fn answer(&mut self) {
        let oldest = self.held.iter().map(|held| held.place).min();
        let (done, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.flushes)
            .into_iter()
            .partition(|(before, _)| oldest.is_none_or(|oldest| oldest >= *before));
        self.flushes = waiting;
        for (_, answer) in done {
            let _ = answer.send(());
        }
    }
}

/// The writer of one recorder. It ends when the recorder is gone and its queue is written, or with
/// one last try when the store does not write then.
async fn write_queue(
    storage: SurrealStorage,
    state: Arc<QueueState>,
    mut commands: mpsc::Receiver<Command>,
) {
    let mut inbox = Inbox::default();
    let mut pause = RETRY_PAUSE;
    let mut ended = false;
    let mut reported = 0;
    let mut last_report: Option<Instant> = None;
    loop {
        if inbox.held.is_empty() {
            match commands.recv().await {
                Some(command) => inbox.take(command),
                None => break,
            }
        } else {
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(RETRY_PAUSE_MAX);
        }
        let deadline = tokio::time::Instant::now() + BATCH_LINGER;
        while inbox.held.len() < BATCH_ROWS {
            match commands.try_recv() {
                Ok(command) => inbox.take(command),
                // Nothing to hurry for: wait a moment for more rows of this transaction.
                Err(mpsc::error::TryRecvError::Empty) if inbox.flushes.is_empty() => {
                    match tokio::time::timeout_at(deadline, commands.recv()).await {
                        Ok(Some(command)) => inbox.take(command),
                        _ => break,
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    ended = true;
                    break;
                }
            }
        }
        if !inbox.held.is_empty() {
            write_rows(&storage, &state, &mut inbox.held).await;
        }
        if inbox.held.is_empty() {
            pause = RETRY_PAUSE;
        } else if ended || commands.is_closed() {
            for held in inbox.held.drain(..) {
                state.failed.fetch_add(1, Ordering::AcqRel);
                forget(&state, &held.row);
            }
        }
        state
            .stalled
            .store(!inbox.held.is_empty(), Ordering::Release);
        inbox.answer();

        let dropped = state.dropped.load(Ordering::Acquire);
        let failed = state.failed.load(Ordering::Acquire);
        let conflicts = state.conflicts.load(Ordering::Acquire);
        let lost = dropped + failed + conflicts;
        if lost > reported && last_report.is_none_or(|at| at.elapsed() >= LOSS_NOTICE_PAUSE) {
            last_report = Some(Instant::now());
            if let Some(notice) = loss_notice(dropped, failed, conflicts) {
                // Not counted in `queued`: written here and now.
                match commit(&storage, &[&notice]).await {
                    // Until the notice is stored, the loss is reported again.
                    Ok(_) => reported = lost,
                    Err(error) => tracing::error!(
                        target: "handshake_core::flight_recorder",
                        %error, dropped, failed, conflicts,
                        "Flight Recorder rows were lost and the notice was not stored"
                    ),
                }
            }
        }
    }
}

#[async_trait]
impl FlightRecorder for SurrealFlightRecorder {
    async fn record_event(&self, mut event: FlightRecorderEvent) -> Result<(), RecorderError> {
        // Validation gates ingestion only; stored events are not re-validated on read.
        event.validate()?;
        // HARDENED_INVARIANT: Apply NFC normalization to all string content
        // before persistence to prevent Unicode bypass attacks [§11.5].
        event.normalize_payload();
        #[cfg(feature = "test-utils")]
        {
            let control = &self.inner.proof_control;
            let _ = control.before_insert(&event).await;
            if control.selected_fault(event.event_id) {
                let error = "injected flight recorder write failure".to_string();
                control.insert_failed(
                    event.event_id,
                    error.clone(),
                    None,
                    super::shutdown_proof::ProofFailureClass::InjectedWriteFailure,
                );
                return Err(RecorderError::SinkError(error));
            }
        }
        let result = self.record_normalized(&event).await;
        #[cfg(feature = "test-utils")]
        if result.is_ok() {
            self.inner.proof_control.insert_succeeded(&event);
        }
        result
    }

    #[cfg(feature = "test-utils")]
    fn recorder_proof_control(&self) -> Option<Arc<super::shutdown_proof::RecorderProofControl>> {
        Some(self.inner.proof_control.clone())
    }

    fn recorder_store(&self) -> Option<SurrealFlightRecorder> {
        Some(self.clone())
    }

    async fn delete_workspace_events(&self, workspace_id: &str) -> Result<u64, RecorderError> {
        self.flush().await?;
        let mut bindings = Object::new();
        bind(&mut bindings, "workspace", workspace_id.to_owned());
        self.delete_rows(
            EVENTS,
            "wsids CONTAINS $workspace AND array::len(wsids) = 1",
            bindings,
        )
        .await
    }

    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        self.purge_older_than_window(Utc::now()).await
    }

    async fn list_events(
        &self,
        filter: EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.query_events(filter, None, &[]).await
    }

    /// `session_span_id = id` or the payload names the instance; ascending and without a result
    /// window. See [`FlightRecorder::list_session_scoped_events`].
    async fn list_session_scoped_events(
        &self,
        session_id: &str,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.settle().await;
        let mut bindings = Object::new();
        bind(&mut bindings, "session_key", session_id.to_owned());
        let mut conditions =
            vec!["(session_span_id = $session_key OR instance_id = $session_key)".to_string()];
        time_conditions(from, to, &mut conditions, &mut bindings);
        let statement = format!(
            "SELECT {EVENT_COLUMNS} FROM {EVENTS}{}{OLDEST_EVENTS_FIRST};",
            where_clause(&conditions)
        );
        self.events_from(RecorderSession::Writer, statement, bindings, 0)
            .await
    }

    async fn list_session_events_for_scope(
        &self,
        session_id: &str,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
        scope: ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.settle().await;
        let mut bindings = Object::new();
        bind(&mut bindings, "session_key", session_id.to_owned());
        let mut conditions = vec![
            "(session_span_id = $session_key OR model_session_id = $session_key OR instance_id = $session_key)"
                .to_string(),
        ];
        conditions.extend(scope_conditions(&scope, &mut bindings));
        time_conditions(from, to, &mut conditions, &mut bindings);
        let statement = format!(
            "SELECT {EVENT_COLUMNS} FROM {EVENTS}{}{OLDEST_EVENTS_FIRST};",
            where_clause(&conditions)
        );
        let mut events = self
            .events_from(RecorderSession::Request, statement, bindings, 0)
            .await?;
        events.retain(|event| authorized(event, &scope));
        Ok(events)
    }

    async fn list_resource_scoped_events(
        &self,
        scope: ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.settle().await;
        let mut bindings = Object::new();
        let conditions = scope_conditions(&scope, &mut bindings);
        let statement = format!(
            "SELECT {EVENT_COLUMNS} FROM {EVENTS}{}{OLDEST_EVENTS_FIRST};",
            where_clause(&conditions)
        );
        let mut events = self
            .events_from(RecorderSession::Request, statement, bindings, 0)
            .await?;
        events.retain(|event| authorized(event, &scope));
        Ok(events)
    }
}

fn time_conditions(
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    conditions: &mut Vec<String>,
    bindings: &mut Object,
) {
    if let Some(from) = from {
        conditions.push("timestamp >= $from".to_string());
        bind(bindings, "from", from);
    }
    if let Some(to) = to {
        conditions.push("timestamp <= $to".to_string());
        bind(bindings, "to", to);
    }
}

#[async_trait]
impl DiagnosticsStore for SurrealFlightRecorder {
    async fn record_diagnostic(&self, diagnostic: Diagnostic) -> Result<(), StorageError> {
        self.record_diagnostic_row(&diagnostic).await?;

        let payload = FrEvt003Diagnostic {
            diagnostic_id: diagnostic.id.to_string(),
            wsid: diagnostic.wsid.clone(),
            severity: Some(diagnostic.severity.as_str().to_string()),
            source: Some(diagnostic.source.as_str()),
        };
        let mut event = FlightRecorderEvent::new(
            FlightRecorderEventType::Diagnostic,
            actor_for_diagnostic(diagnostic.actor.clone()),
            diagnostic.id,
            serde_json::to_value(&payload)?,
        )
        .with_actor_id("diagnostics_store");
        if let Some(job_id) = diagnostic.job_id.clone() {
            event = event.with_job_id(job_id);
        }
        if let Some(wsid) = diagnostic.wsid.clone() {
            event = event.with_wsids(vec![wsid]);
        }
        FlightRecorder::record_event(self, event)
            .await
            .map_err(|error| StorageError::Database(error.to_string()))
    }

    async fn list_problems(&self, filter: DiagFilter) -> Result<Vec<ProblemGroup>, StorageError> {
        let mut all = filter.clone();
        all.limit = None;
        let diagnostics = self.select_diagnostics(all, None, None).await?;
        Ok(problem_groups(diagnostics, filter.limit))
    }

    async fn get_diagnostic(&self, id: Uuid) -> Result<Diagnostic, StorageError> {
        self.select_diagnostics(DiagFilter::default(), None, Some(id))
            .await?
            .into_iter()
            .next()
            .ok_or(StorageError::NotFound("diagnostic"))
    }

    async fn list_diagnostics(&self, filter: DiagFilter) -> Result<Vec<Diagnostic>, StorageError> {
        self.select_diagnostics(filter, None, None).await
    }
}

/// Helper to generate a trace id with fallback when the provided value is not a UUID.
pub fn parse_or_new_trace_id(input: Option<&str>) -> Uuid {
    input
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .unwrap_or_else(Uuid::now_v7)
}

/// Convenience for system-level events.
pub fn system_event(message: &str, component: &str) -> FlightRecorderEvent {
    FlightRecorderEvent::new(
        FlightRecorderEventType::System,
        FlightRecorderActor::System,
        Uuid::now_v7(),
        json!({
            "component": component,
            "message": message,
            "level": "info"
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{DiagnosticInput, DiagnosticsStore};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    async fn recorder() -> Result<SurrealFlightRecorder, RecorderError> {
        SurrealFlightRecorder::new_for_test(7).await
    }

    fn test_event(job_id: Option<&str>) -> FlightRecorderEvent {
        let mut event = system_event("test event", "test");
        if let Some(job_id) = job_id {
            event = event.with_job_id(job_id);
        }
        event
    }

    fn fully_populated_event() -> FlightRecorderEvent {
        let mut event = test_event(Some("job-repeat"))
            .with_actor_id("Cafe\u{301}-producer")
            .with_workflow_id("workflow-repeat")
            .with_model_id("model-repeat")
            .with_model_session_id("model-session-repeat")
            .with_activity_span("activity-span-repeat")
            .with_session_span("session-span-repeat")
            .with_capability("capability-repeat")
            .with_policy_decision("policy-repeat")
            .with_wsids(vec!["wsid-a".to_string(), "wsid-b".to_string()]);
        event.timestamp = DateTime::<Utc>::from_timestamp(1_784_200_521, 123_456_789)
            .expect("valid timestamp fixture");
        event.payload["message"] = json!("Cafe\u{301} \"quoted\"");
        event.payload["ratios"] = json!([0.1 + 0.2, 1.0 / 3.0, 1.2345678901234567e-7]);
        event
    }

    fn by_id(event_id: Uuid) -> EventFilter {
        EventFilter {
            event_id: Some(event_id),
            ..EventFilter::default()
        }
    }

    fn ids(events: &[FlightRecorderEvent]) -> Vec<Uuid> {
        events.iter().map(|event| event.event_id).collect()
    }

    #[tokio::test]
    async fn identical_event_id_and_content_is_an_idempotent_success() -> TestResult {
        let recorder = recorder().await?;
        for event in [fully_populated_event(), test_event(None)] {
            // Once while the first copy is queued, once after it is written.
            recorder.record_event(event.clone()).await?;
            recorder.record_event(event.clone()).await?;
            recorder.flush().await?;
            let from_json: FlightRecorderEvent =
                serde_json::from_str(&serde_json::to_string(&event)?)?;
            recorder.record_event(from_json).await?;

            let stored = recorder.list_events(by_id(event.event_id)).await?;
            assert_eq!(stored.len(), 1, "an identical repeat must not add a row");
            assert_eq!(stored[0].job_id, event.job_id);
            assert_eq!(stored[0].wsids, event.wsids);

            // An event that was read back carries the stored microsecond and is the same event.
            recorder.record_event(stored[0].clone()).await?;
            assert_eq!(recorder.list_events(by_id(event.event_id)).await?.len(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn same_event_id_with_divergent_content_is_rejected_without_overwrite() -> TestResult {
        let recorder = recorder().await?;
        let original = fully_populated_event();
        recorder.record_event(original.clone()).await?;
        let before = recorder.list_events(by_id(original.event_id)).await?;
        assert_eq!(before.len(), 1);

        let changes: [(&str, fn(&mut FlightRecorderEvent)); 18] = [
            ("trace_id", |event| event.trace_id = Uuid::now_v7()),
            ("timestamp", |event| {
                event.timestamp = event.timestamp + chrono::Duration::microseconds(1)
            }),
            ("actor", |event| event.actor = FlightRecorderActor::Agent),
            ("actor_id", |event| event.actor_id = "other".to_string()),
            ("event_type", |event| {
                event.event_type = FlightRecorderEventType::SessionCreated
            }),
            ("job_id", |event| event.job_id = Some("other".to_string())),
            ("job_id absent", |event| event.job_id = None),
            ("workflow_id", |event| event.workflow_id = None),
            ("model_id", |event| event.model_id = None),
            ("model_session_id", |event| event.model_session_id = None),
            ("activity_span_id", |event| event.activity_span_id = None),
            ("session_span_id", |event| event.session_span_id = None),
            ("capability_id", |event| event.capability_id = None),
            ("policy_decision_id", |event| event.policy_decision_id = None),
            ("wsids", |event| event.wsids.reverse()),
            ("wsids absent", |event| event.wsids.clear()),
            ("payload value", |event| {
                event.payload["message"] = json!("divergent event content")
            }),
            ("payload key", |event| event.payload["added"] = Value::Null),
        ];
        for (field, change) in changes {
            let mut divergent = original.clone();
            change(&mut divergent);
            let error = recorder
                .record_event(divergent)
                .await
                .expect_err("same event_id with divergent content must be rejected");
            assert!(
                matches!(error, RecorderError::InvalidEvent(ref message) if message.contains("divergent content")),
                "unexpected refusal for {field}: {error}"
            );
            assert_eq!(
                serde_json::to_value(recorder.list_events(by_id(original.event_id)).await?)?,
                serde_json::to_value(&before)?,
                "a refused {field} must leave the stored row unchanged"
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_identical_records_store_one_row() -> TestResult {
        let recorder = recorder().await?;
        for _ in 0..20 {
            let event = fully_populated_event();
            let tasks: Vec<_> = (0..4)
                .map(|_| {
                    let (recorder, event) = (recorder.clone(), event.clone());
                    tokio::spawn(async move { recorder.record_event(event).await })
                })
                .collect();
            for task in tasks {
                task.await??;
            }
            assert_eq!(recorder.list_events(by_id(event.event_id)).await?.len(), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn equal_microsecond_events_return_in_reverse_ingest_order() -> TestResult {
        let recorder = recorder().await?;
        let timestamp = DateTime::<Utc>::from_timestamp(1_784_200_521, 123_456_000)
            .ok_or("valid equal-microsecond timestamp")?;
        let mut recorded = Vec::new();
        for job_id in ["equal-microsecond-first", "equal-microsecond-second"] {
            let mut event = test_event(Some(job_id));
            event.session_span_id = Some("equal-microsecond-session".to_owned());
            event.timestamp = timestamp;
            recorded.push(event.event_id);
            recorder.record_event(event).await?;
        }

        let newest_first = recorder.list_events(EventFilter::default()).await?;
        assert_eq!(ids(&newest_first), [recorded[1], recorded[0]]);
        assert!(newest_first.iter().all(|event| event.timestamp == timestamp));
        let session = recorder
            .list_session_scoped_events("equal-microsecond-session", None, None)
            .await?;
        assert_eq!(ids(&session), recorded);
        Ok(())
    }

    #[tokio::test]
    async fn filters_apply_before_the_result_window() -> TestResult {
        let recorder = recorder().await?;
        let actor = "native_editor_human";
        let workspace = "workspace-filter-boundary";
        let native = |surface: &str| {
            FlightRecorderEvent::new(
                FlightRecorderEventType::System,
                FlightRecorderActor::Human,
                Uuid::now_v7(),
                json!({
                    "event_family": "native_editor",
                    "action": "document_saved",
                    "editor_surface": surface
                }),
            )
            .with_actor_id(actor)
            .with_wsids(vec![workspace.to_owned()])
        };
        let mut target = native("rich_text");
        target.timestamp = Utc::now() - chrono::Duration::hours(1);
        let target_id = target.event_id;
        recorder.record_event(target).await?;
        for _ in 0..201 {
            recorder.record_event(native("code")).await?;
        }

        let events = recorder
            .list_events(EventFilter {
                actor_id: Some(actor.to_owned()),
                surface: Some("rich_text".to_owned()),
                event_type: Some("system".to_owned()),
                wsid: Some(workspace.to_owned()),
                ..Default::default()
            })
            .await?;
        assert_eq!(ids(&events), [target_id]);
        Ok(())
    }

    #[tokio::test]
    async fn retention_purges_rows_older_than_the_window_and_counts_them() -> TestResult {
        let recorder = recorder().await?;
        let now = Utc::now();
        let mut old = test_event(None);
        old.timestamp = now - chrono::Duration::days(6);
        let fresh = test_event(None);
        let fresh_id = fresh.event_id;
        recorder.record_event(old).await?;
        recorder.record_event(fresh).await?;

        assert_eq!(recorder.purge_older_than_window(now).await?, 0);
        // Two days later the older event has left the window of seven days.
        let later = now + chrono::Duration::days(2);
        assert_eq!(recorder.purge_older_than_window(later).await?, 1);
        assert_eq!(
            ids(&recorder.list_events(EventFilter::default()).await?),
            [fresh_id]
        );

        // A diagnostic older than the window stays as long as its event does.
        let diagnostic = serde_json::from_value::<DiagnosticInput>(json!({
            "title": "old", "message": "old", "severity": "error", "source": "validator",
            "surface": "system", "link_confidence": "direct",
            "timestamp": now - chrono::Duration::days(6),
        }))?
        .into_diagnostic()?;
        recorder.record_diagnostic(diagnostic.clone()).await?;
        // `fresh` leaves the window later than this; the event of the diagnostic does so last.
        assert_eq!(recorder.purge_older_than_window(later).await?, 0);
        recorder.get_diagnostic(diagnostic.id).await?;
        let much_later = now + chrono::Duration::days(9);
        assert_eq!(recorder.purge_older_than_window(much_later).await?, 3);
        assert!(recorder.get_diagnostic(diagnostic.id).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn payload_text_is_stored_in_composed_form_and_nil_ids_are_refused() -> TestResult {
        let recorder = recorder().await?;
        let mut event = test_event(None);
        event.payload["message"] = json!("cafe\u{0301}");
        let event_id = event.event_id;
        recorder.record_event(event).await?;
        let stored = recorder.list_events(by_id(event_id)).await?;
        assert_eq!(stored[0].payload["message"], "caf\u{00E9}");

        let nils: [fn(&mut FlightRecorderEvent); 2] = [
            |event| event.event_id = Uuid::nil(),
            |event| event.trace_id = Uuid::nil(),
        ];
        for nil in nils {
            let mut event = test_event(None);
            nil(&mut event);
            assert!(matches!(
                recorder.record_event(event).await,
                Err(RecorderError::InvalidEvent(_))
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn every_event_type_reads_back_as_itself() -> TestResult {
        use FlightRecorderEventType as Kind;
        // Does not compile when a variant is added: add it here and to `EVENT_TYPES`.
        let _all_listed = |kind: Kind| match kind {
            Kind::System
            | Kind::LlmInference
            | Kind::LlmInferenceSpecAccept
            | Kind::LlmInferenceSpecReject
            | Kind::TerminalCommand
            | Kind::EditorEdit
            | Kind::Diagnostic
            | Kind::CapabilityAction
            | Kind::ToolCall
            | Kind::SecurityViolation
            | Kind::WorkflowRecovery
            | Kind::MicroTaskLoopStarted
            | Kind::MicroTaskIterationStarted
            | Kind::MicroTaskIterationComplete
            | Kind::MicroTaskComplete
            | Kind::MicroTaskEscalated
            | Kind::MicroTaskHardGate
            | Kind::MicroTaskPauseRequested
            | Kind::MicroTaskResumed
            | Kind::MicroTaskLoopCompleted
            | Kind::MicroTaskLoopFailed
            | Kind::MicroTaskLoopCancelled
            | Kind::MicroTaskValidation
            | Kind::MicroTaskLoraSelection
            | Kind::MicroTaskDropBack
            | Kind::MicroTaskDistillationCandidate
            | Kind::MicroTaskSkipped
            | Kind::MicroTaskBlocked
            | Kind::LocusWorkPacketCreated
            | Kind::LocusWorkPacketUpdated
            | Kind::LocusWorkPacketGated
            | Kind::LocusWorkPacketCompleted
            | Kind::LocusWorkPacketDeleted
            | Kind::LocusMicroTasksRegistered
            | Kind::LocusMtIterationCompleted
            | Kind::LocusMtStarted
            | Kind::LocusMtCompleted
            | Kind::LocusMtEscalated
            | Kind::LocusMtFailed
            | Kind::LocusDependencyAdded
            | Kind::LocusDependencyRemoved
            | Kind::LocusTaskBoardEntryAdded
            | Kind::LocusTaskBoardSynced
            | Kind::LocusTaskBoardStatusChanged
            | Kind::LocusSyncStarted
            | Kind::LocusSyncCompleted
            | Kind::LocusSyncFailed
            | Kind::LocusWorkQueryExecuted
            | Kind::GovMailboxMessageCreated
            | Kind::GovMailboxExported
            | Kind::GovMailboxTranscribed
            | Kind::GovGateTransition
            | Kind::GovWorkPacketActivated
            | Kind::GovDecisionCreated
            | Kind::GovDecisionApplied
            | Kind::GovAutoSignatureCreated
            | Kind::GovHumanInterventionRequested
            | Kind::GovHumanInterventionReceived
            | Kind::GovernanceCheckStarted
            | Kind::GovernanceCheckCompleted
            | Kind::GovernanceCheckBlocked
            | Kind::CloudEscalationRequested
            | Kind::CloudEscalationApproved
            | Kind::CloudEscalationDenied
            | Kind::CloudEscalationExecuted
            | Kind::DebugBundleExport
            | Kind::GovernancePackExport
            | Kind::MemoryWriteProposed
            | Kind::MemoryWriteReviewed
            | Kind::MemoryWriteCommitted
            | Kind::MemoryPackBuilt
            | Kind::MemoryItemStatusChanged
            | Kind::RuntimeChatMessageAppended
            | Kind::RuntimeChatAns001Validation
            | Kind::RuntimeChatSessionClosed
            | Kind::ModelSwapRequested
            | Kind::ModelSwapCompleted
            | Kind::ModelSwapFailed
            | Kind::ModelSwapTimeout
            | Kind::ModelSwapRollback
            | Kind::DataBronzeCreated
            | Kind::DataSilverCreated
            | Kind::DataSilverUpdated
            | Kind::DataEmbeddingComputed
            | Kind::DataEmbeddingModelChanged
            | Kind::DataIndexUpdated
            | Kind::DataIndexRebuilt
            | Kind::DataValidationFailed
            | Kind::DataRetrievalExecuted
            | Kind::DataContextAssembled
            | Kind::DataPollutionAlert
            | Kind::DataQualityDegradation
            | Kind::DataReembeddingTriggered
            | Kind::DataRelationshipExtracted
            | Kind::DataGoldenQueryFailed
            | Kind::LoomBlockCreated
            | Kind::LoomBlockUpdated
            | Kind::LoomBlockDeleted
            | Kind::LoomEdgeCreated
            | Kind::LoomEdgeDeleted
            | Kind::LoomDedupHit
            | Kind::LoomPreviewGenerated
            | Kind::LoomAiTagSuggested
            | Kind::LoomAiTagAccepted
            | Kind::LoomAiTagRejected
            | Kind::LoomViewQueried
            | Kind::LoomSearchExecuted
            | Kind::LoomProjectionRebuilt
            | Kind::LoomFolderMutated
            | Kind::SessionSchedulerEnqueue
            | Kind::SessionSchedulerDispatch
            | Kind::SessionSchedulerRateLimited
            | Kind::SessionSchedulerCancelled
            | Kind::SessionCreated
            | Kind::SessionStateChange
            | Kind::SessionMessage
            | Kind::SessionCompleted
            | Kind::SessionBudgetWarning
            | Kind::SessionSpawnRequested
            | Kind::SessionSpawnAccepted
            | Kind::SessionSpawnRejected
            | Kind::SessionSpawnAnnounceBack
            | Kind::SessionCascadeCancel
            | Kind::SessionCheckpointCreated
            | Kind::SessionRecoveryAttempted
            | Kind::WorkspaceIsolationDenied
            | Kind::WorkspaceCrossSessionDenied
            | Kind::WorkspaceCrossSessionApproved
            | Kind::DistillDatasetAssembled
            | Kind::DistillTeacherRun
            | Kind::DistillStudentRun
            | Kind::DistillScoreComputed
            | Kind::DistillCheckpointCreated
            | Kind::DistillEvalCompleted
            | Kind::DistillPromotionDecided
            | Kind::DistillPiiDetected => {}
        };
        let recorder = recorder().await?;
        let mut recorded = Vec::new();
        for kind in &EVENT_TYPES {
            let event = FlightRecorderEvent::new(
                kind.clone(),
                FlightRecorderActor::System,
                Uuid::now_v7(),
                json!({}),
            );
            recorded.push((event.event_id, kind.clone()));
            // Past the payload validators, which this store does not change.
            recorder.record_normalized(&event).await?;
        }
        let stored = recorder.list_events(EventFilter::default()).await?;
        assert_eq!(stored.len(), recorded.len());
        for (event_id, kind) in recorded {
            let event = stored.iter().find(|event| event.event_id == event_id);
            assert_eq!(event.map(|event| &event.event_type), Some(&kind));
        }
        Ok(())
    }

    #[tokio::test]
    async fn rows_the_store_cannot_write_are_kept_and_written_later() -> TestResult {
        let recorder = recorder().await?;
        recorder.fail_writes(true);
        let event = test_event(None);
        let event_id = event.event_id;
        recorder.record_event(event).await?;
        assert!(recorder.confirm(event_id).await.is_err());
        let health = recorder.health();
        assert_eq!((health.queued, health.failed, health.dropped), (1, 0, 0));
        recorder.fail_writes(false);
        recorder.confirm(event_id).await?;
        assert_eq!(recorder.health().failed, 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_diagnostic_whose_check_failed_can_be_recorded_later() -> TestResult {
        let recorder = recorder().await?;
        let diagnostic = serde_json::from_value::<DiagnosticInput>(json!({
            "title": "Compiler error",
            "message": "Missing semicolon",
            "severity": "error",
            "source": "validator",
            "surface": "monaco",
            "actor": "system",
            "link_confidence": "unlinked"
        }))?
        .into_diagnostic()?;
        recorder.fail_diagnostic_reads(true);
        assert!(recorder.record_diagnostic(diagnostic.clone()).await.is_err());
        recorder.fail_diagnostic_reads(false);
        recorder.record_diagnostic(diagnostic.clone()).await?;
        assert_eq!(
            recorder.get_diagnostic(diagnostic.id).await?.fingerprint,
            diagnostic.fingerprint
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_diagnostic_is_stored_grouped_and_recorded_as_an_event() -> TestResult {
        let recorder = recorder().await?;
        let job_id = Uuid::now_v7();
        let diagnostic = serde_json::from_value::<DiagnosticInput>(json!({
            "title": "Compiler error",
            "message": "Missing semicolon",
            "severity": "error",
            "source": "validator",
            "surface": "monaco",
            "wsid": "ws-1",
            "job_id": job_id.to_string(),
            "actor": "system",
            "link_confidence": "direct"
        }))?
        .into_diagnostic()?;
        recorder.record_diagnostic(diagnostic.clone()).await?;

        let fetched = recorder.get_diagnostic(diagnostic.id).await?;
        assert_eq!(fetched.fingerprint, diagnostic.fingerprint);
        assert_eq!(fetched.job_id, diagnostic.job_id);
        let problems = recorder.list_problems(DiagFilter::default()).await?;
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].count, 1);
        let events = recorder
            .list_events(EventFilter {
                job_id: diagnostic.job_id.clone(),
                ..Default::default()
            })
            .await?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, FlightRecorderEventType::Diagnostic);
        Ok(())
    }
}
