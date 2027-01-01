use crate::storage::{
    normalize_calendar_sync_event, CalendarEventUpsert, CalendarMutationAction,
    CalendarSourceSyncState, CalendarSourceUpsert, CalendarSourceWritePolicy,
    CalendarSyncEventUpsert, CalendarSyncInput, CalendarSyncStateStage, WriteContext,
};
use crate::{
    ace::{
        validators::{
            freshness::{REGEN_SKIPPED_PREFIX, STALE_PACK_WARNING_PREFIX},
            promotion::PROMOTION_PROCEDURAL_REVIEW_WARNING,
            SecurityViolationType, ValidatorPipeline,
        },
        AceError, ArtifactHandle, CandidateRef, CandidateScores, ContextPackAnchorV1,
        ContextPackBuilder, ContextPackCoverageV1, ContextPackFreshnessPolicyV1,
        ContextPackPayloadV1, ContextPackRecord, DeterminismMode, FemsEntityRef, FemsSourceRef,
        FemsSourceRefKind, MemoryCommitAppliedOp, MemoryCommitOpStatus, MemoryCommitReport,
        MemoryItemProvenance, MemoryMutationOp, MemoryPack, MemoryPackBudgets,
        MemoryPackDeterminismMode, MemoryPackItem, MemoryPackRebuildHint,
        MemoryPackRebuildHintReason, MemoryPolicy, MemoryWriteOp, MemoryWritePolicy,
        MemoryWriteProposal, PartialMemoryItem, QueryKind, QueryPlan, RetrievalCandidate,
        RetrievalTrace, RouteTaken, SelectedEvidence, SourceRef, SpanExtraction, StoreKind,
    },
    bundles::{BundleScope, DebugBundleRequest, DefaultDebugBundleExporter, RedactionMode},
    capabilities::{RegistryError, GOVERNANCE_PACK_EXPORT_PROTOCOL_ID},
    capability_registry_workflow::{
        repo_root_from_manifest_dir, run_approved_capability_registry_workflow,
        ApprovedRegistryInput, CapabilityRegistryWorkflowParams,
    },
    flight_recorder::{
        canonical_json_sha256_hex, model_run_activity_span_id, model_session_span_id, EventFilter,
        FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
        FrEvt008SecurityViolation, FrEvtGovWorkPacketActivated, FrEvtSessionCheckpointCreated,
        FrEvtSessionRecoveryAttempted, FrEvtWorkflowRecovery,
    },
    governance_pack::{export_governance_pack, GovernancePackExportRequest},
    llm::{
        guard::{
            CloudEscalationBundleV0_4, CloudEscalationPolicy, CloudEscalationRequestV0_4,
            ConsentReceiptV0_4, ProjectionPlanV0_4, RuntimeGovernanceMode,
        },
        openai_compat_canonical_request_bytes, CompletionRequest, LlmError, ModelTier,
    },
    memory::{
        bitemporal::SurrealBitemporalMemoryIndex,
        hygiene::{HygieneConfig, HygieneJobRunner},
        SurrealKernelActionSubmitter,
    },
    mex::gates::evaluate_session_safety_gates,
    mex::runtime::{
        AdapterError as MexAdapterError, EngineAdapter, MexRuntimeError, ShellEngineAdapter,
    },
    mex::{
        BudgetGate, BudgetSpec, CapabilityGate, DetGate, DeterminismLevel, EngineError,
        EngineResult, EngineStatus, EvidencePolicy, GatePipeline, IntegrityGate, MexRegistry,
        MexRuntime, OutputSpec, PlannedOperation, ProvenanceGate, ProvenanceRecord, SchemaGate,
        POE_SCHEMA_VERSION,
    },
    models::{AiJob, JobKind, WorkflowRun},
    runtime_governance::RuntimeGovernancePaths,
    storage::{
        validate_job_contract, AiJobListFilter, JobState, JobStatusUpdate, ModelSession,
        ModelSessionState, NewModelSession, NewNodeExecution, NewSessionMessage, SessionCheckpoint,
        SessionMessageRole, StorageCapabilityStore, StorageError, StructuredCollabWorkPacketRow,
        StructuredCollaborationStore,
    },
    terminal::{
        config::TerminalConfig,
        guards::{DefaultTerminalGuard, TerminalGuard},
        redaction::PatternRedactor,
        JobContext, TerminalMode, TerminalRequest, TerminalService,
    },
    workspace_safety::{
        cleanup_session_worktree, collect_merge_back_artifact, enforce_cross_session_access,
        enforce_workspace_isolation, ensure_session_worktree_allocation, MergeBackArtifact,
        SessionWorktreeAllocation, SessionWorktreeRegistry,
    },
    AppState,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::types::SurrealValue;
use std::{
    collections::BTreeMap,
    collections::HashMap,
    collections::HashSet,
    fs,
    future::Future,
    path::Path,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
};
use thiserror::Error;
use tokio::sync::Notify;
use tokio::{
    sync::{Mutex as TokioMutex, RwLock},
    time::{sleep, Duration, Instant},
};
use uuid::Uuid;

#[path = "locus/mod.rs"]
pub mod locus;

#[path = "spec_router/mod.rs"]
mod spec_router;

mod recovery;
pub(crate) use recovery::{allow_unconfirmed_retry, ATTEMPT_NOT_UNCONFIRMED};

#[derive(Error, Debug)]
pub enum WorkflowError {
    #[error("Storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("Surreal storage error: {0}")]
    SurrealStorage(#[from] crate::storage::surreal::SurrealStorageError),
    #[error("LLM error: {0}")]
    Llm(#[from] LlmError),
    #[error(transparent)]
    OwnedModelRun(OperatorChatOwnedFailure),
    #[error("Terminal error: {0}")]
    Terminal(String),
    #[error("Capability error: {0}")]
    Capability(#[from] RegistryError),
    /// Security violation detected by ACE validators [HSK-ACE-VAL-101]
    /// This error triggers JobState::Poisoned transition
    #[error("Security violation: {0}")]
    SecurityViolation(#[from] AceError),
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("Resource authority error: {0}")]
    ResourceAuthority(#[from] crate::storage::surreal::resource_authority::ResourceAuthorityError),
    #[error(transparent)]
    ArtifactPublicationUnresolved(ArtifactPublicationUnresolved),
}

pub struct ArtifactPublicationUnresolved {
    source: Box<WorkflowError>,
    authority: Arc<crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationAuthorization>,
    _observation: crate::storage::surreal::AuthenticatedTransactionContextObservation,
}

impl std::fmt::Debug for ArtifactPublicationUnresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtifactPublicationUnresolved")
            .field("operation_id", &self.authority.operation_id())
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for ArtifactPublicationUnresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "artifact publication unresolved: {}", self.source)
    }
}

impl std::error::Error for ArtifactPublicationUnresolved {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

#[derive(Error, Debug)]
pub enum StartupRecoveryError {
    #[error("startup recovery failed: {reason}")]
    Failed { reason: String },
}

struct StartupRecoveryGate {
    enabled: AtomicBool,
    status: AtomicU8,
    failure_reason: Mutex<Option<String>>,
    notify: Notify,
}

const STARTUP_GATE_DISABLED: u8 = 0;
const STARTUP_GATE_IN_PROGRESS: u8 = 1;
const STARTUP_GATE_COMPLETE: u8 = 2;
const STARTUP_GATE_FAILED: u8 = 3;

static STARTUP_RECOVERY_GATE: Lazy<StartupRecoveryGate> = Lazy::new(|| StartupRecoveryGate {
    enabled: AtomicBool::new(false),
    status: AtomicU8::new(STARTUP_GATE_DISABLED),
    failure_reason: Mutex::new(None),
    notify: Notify::new(),
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionSchedulerLane {
    Primary,
    Subagent,
    Background,
    Validation,
}

impl SessionSchedulerLane {
    fn as_str(self) -> &'static str {
        match self {
            SessionSchedulerLane::Primary => "PRIMARY",
            SessionSchedulerLane::Subagent => "SUBAGENT",
            SessionSchedulerLane::Background => "BACKGROUND",
            SessionSchedulerLane::Validation => "VALIDATION",
        }
    }
}

impl TryFrom<&str> for SessionSchedulerLane {
    type Error = WorkflowError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "PRIMARY" | "primary" => Ok(SessionSchedulerLane::Primary),
            "SUBAGENT" | "subagent" => Ok(SessionSchedulerLane::Subagent),
            "BACKGROUND" | "background" => Ok(SessionSchedulerLane::Background),
            "VALIDATION" | "validation" => Ok(SessionSchedulerLane::Validation),
            _ => Err(WorkflowError::Terminal(
                "invalid model_run lane; expected PRIMARY|SUBAGENT|BACKGROUND|VALIDATION"
                    .to_string(),
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSchedulerConfig {
    pub max_concurrent_sessions_global: usize,
    pub max_concurrent_sessions_per_provider: usize,
    pub max_concurrent_sessions_per_model: usize,
    pub rate_limit_requests_per_minute: Option<u32>,
    pub rate_limit_tokens_per_minute: Option<u32>,
}

impl Default for SessionSchedulerConfig {
    fn default() -> Self {
        // SPEC 4.3.9.13.3 defaults
        Self {
            max_concurrent_sessions_global: 8,
            max_concurrent_sessions_per_provider: 4,
            max_concurrent_sessions_per_model: 2,
            rate_limit_requests_per_minute: None,
            rate_limit_tokens_per_minute: None,
        }
    }
}

impl SessionSchedulerConfig {
    pub fn from_env() -> Self {
        let default = Self::default();

        let global = std::env::var("SESSION_SCHED_MAX_CONCURRENT_GLOBAL")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(default.max_concurrent_sessions_global);

        let per_provider = std::env::var("SESSION_SCHED_MAX_CONCURRENT_PER_PROVIDER")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(default.max_concurrent_sessions_per_provider)
            .min(global);

        let per_model = std::env::var("SESSION_SCHED_MAX_CONCURRENT_PER_MODEL")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(default.max_concurrent_sessions_per_model)
            .min(global);

        let rpm = std::env::var("SESSION_SCHED_RATE_LIMIT_REQUESTS_PER_MINUTE")
            .ok()
            .and_then(|raw| raw.parse::<u32>().ok())
            .filter(|value| *value > 0);

        let tpm = std::env::var("SESSION_SCHED_RATE_LIMIT_TOKENS_PER_MINUTE")
            .ok()
            .and_then(|raw| raw.parse::<u32>().ok())
            .filter(|value| *value > 0);

        Self {
            max_concurrent_sessions_global: global,
            max_concurrent_sessions_per_provider: per_provider,
            max_concurrent_sessions_per_model: per_model,
            rate_limit_requests_per_minute: rpm,
            rate_limit_tokens_per_minute: tpm,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStrategy {
    RoundRobin,
    LeastBusy,
    Affinity,
    Broadcast,
    WorkProfileDriven,
}

const SESSION_SPAWN_SCHEMA_VERSION_V1: &str = "hsk.session_spawn@1.0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingPolicy {
    pub strategy: RoutingStrategy,
    pub affinity_key: Option<String>,
    pub broadcast_max_targets: Option<u32>,
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        Self {
            // SPEC 7.2.0.5: default routing strategy is work_profile_driven.
            strategy: RoutingStrategy::WorkProfileDriven,
            affinity_key: None,
            broadcast_max_targets: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct SessionSpawnRequest {
    pub schema_version: String,
    pub session_id: String,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    pub spawn_depth: i32,
    #[serde(default)]
    pub capability_grants: Vec<String>,
    #[serde(default)]
    pub capability_token_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct SessionSpawnResponse {
    pub allowed: bool,
    #[serde(default)]
    pub reasons: Vec<String>,
}

impl SessionSpawnResponse {
    fn deny(reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            reasons: vec![reason.into()],
        }
    }

    fn allow() -> Self {
        Self {
            allowed: true,
            reasons: Vec::new(),
        }
    }
}

fn normalize_session_spawn_capability_grants(
    mut grants: Vec<String>,
    token_ids: Option<Vec<String>>,
) -> Vec<String> {
    if let Some(tokens) = token_ids {
        grants.extend(tokens);
    }

    for cap in &mut grants {
        *cap = cap.trim().to_string();
    }
    grants.retain(|cap| !cap.is_empty());
    grants.sort();
    grants.dedup();
    grants
}

pub fn validate_spawn_request(
    request: &SessionSpawnRequest,
    parent_session: Option<&crate::storage::ModelSession>,
    parent_children: usize,
    limits: &SpawnLimits,
) -> SessionSpawnResponse {
    if request.schema_version != SESSION_SPAWN_SCHEMA_VERSION_V1 {
        return SessionSpawnResponse::deny(format!(
            "INV-SPAWN-001: invalid schema_version expected {} got {}",
            SESSION_SPAWN_SCHEMA_VERSION_V1, request.schema_version
        ));
    }

    if request.spawn_depth < 0 {
        return SessionSpawnResponse::deny("INV-SPAWN-001: spawn_depth must be non-negative");
    }
    if request.spawn_depth > limits.max_spawn_depth {
        return SessionSpawnResponse::deny("INV-SPAWN-001: spawn_depth exceeds max_spawn_depth");
    }

    let Some(parent_session) = parent_session else {
        return SessionSpawnResponse::allow();
    };

    if parent_children >= limits.max_active_children_per_session as usize {
        return SessionSpawnResponse::deny(
            "INV-SPAWN-002: parent session already at max_active_children_per_session",
        );
    }

    let child_grants = normalize_session_spawn_capability_grants(
        request.capability_grants.clone(),
        request.capability_token_ids.clone(),
    );
    let parent_set: std::collections::HashSet<String> = normalize_session_spawn_capability_grants(
        parent_session.capability_grants.clone(),
        parent_session.capability_token_ids.clone(),
    )
    .into_iter()
    .collect();

    if let Some(denied_capability) = child_grants
        .iter()
        .find(|cap| !parent_set.contains(cap.as_str()))
    {
        return SessionSpawnResponse::deny(format!(
            "TRUST-003: child request capability {} exceeds parent session grants",
            denied_capability
        ));
    }

    SessionSpawnResponse::allow()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnLimits {
    pub max_spawn_depth: i32,
    pub max_active_children_per_session: i32,
    pub max_total_active_sessions: i32,
}

impl SpawnLimits {
    fn from_scheduler_config(config: &SessionSchedulerConfig) -> Self {
        // SPEC 4.3.9.15.4 + 4.3.9.13.3
        Self {
            max_spawn_depth: 3,
            max_active_children_per_session: 4,
            max_total_active_sessions: config.max_concurrent_sessions_global as i32,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiModelSession {
    pub session_id: String,
    pub active_sessions: HashMap<String, ModelSession>,
    pub routing_policy: RoutingPolicy,
    pub spawn_limits: SpawnLimits,
    pub scheduler_config: SessionSchedulerConfig,
    pub last_swap_event: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RegistrySessionKey { PendingJob(Uuid), Session(String) }

enum RegistrySessionSlot {
    PendingAdmission { operation_id: Uuid, job_id: Uuid, parent_session_id: Option<String> },
    Observed(ModelSession),
    Unknown { retained: Box<RegistrySessionSlot>, incoming: ModelSession },
}

type RegistryEntry = handshake_workflow_lifecycle::Entry<Arc<RwLock<RegistrySessionSlot>>, ()>;
type RegistryEntryPin = handshake_workflow_lifecycle::EntryPin<Arc<RwLock<RegistrySessionSlot>>, ()>;

struct RegistryModelSession {
    entry: RegistryEntry,
    observation: std::sync::Weak<RwLock<RegistrySessionSlot>>,
    owner: Option<std::sync::Weak<()>>,
    invocation: Option<OperatorChatOwnedRunAccess>,
}

impl std::fmt::Debug for RegistryModelSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryModelSession").field("owned", &self.owner.is_some()).finish()
    }
}

impl RegistryModelSession {
    fn new(slot: RegistrySessionSlot) -> Self {
        let actual = Arc::new(RwLock::new(slot));
        Self { observation: Arc::downgrade(&actual), entry: RegistryEntry::new(actual), owner: None, invocation: None }
    }

    fn disposition(&self) -> handshake_workflow_lifecycle::DispatchDisposition {
        match self.entry.payload() {
            Ok(guard) => guard.dispatch_disposition(),
            Err(_) => handshake_workflow_lifecycle::DispatchDisposition::Unknown,
        }
    }

    fn claim(&mut self, owner: &Arc<()>) -> Result<RegistryEntryPin, handshake_workflow_lifecycle::EntryError> {
        if let Some(existing) = &self.owner {
            let existing = existing.upgrade().ok_or(handshake_workflow_lifecycle::EntryError::Unknown)?;
            if !Arc::ptr_eq(&existing, owner) { return Err(handshake_workflow_lifecycle::EntryError::OwnerMismatch); }
            return self.entry.pin(owner).map_err(|_| handshake_workflow_lifecycle::EntryError::Unknown);
        }
        let pin = self.entry.claim_existing(owner).map_err(|_| handshake_workflow_lifecycle::EntryError::AlreadyOwned)?;
        self.owner = Some(Arc::downgrade(owner));
        Ok(pin)
    }

    async fn observed(&self) -> Option<ModelSession> {
        let actual = self.observation.upgrade()?;
        let guard = actual.read().await;
        match &*guard { RegistrySessionSlot::Observed(session) => Some(session.clone()), _ => None }
    }
}

#[derive(Debug)]
struct RegistryMultiModelSession {
    session_id: String,
    active_sessions: HashMap<RegistrySessionKey, RegistryModelSession>,
    routing_policy: RoutingPolicy,
    spawn_limits: SpawnLimits,
    scheduler_config: SessionSchedulerConfig,
    last_swap_event: Option<String>,
}


#[derive(Debug, Clone)]
pub struct SessionRegistry {
    inner: Arc<RwLock<SessionRegistryInner>>,
    dispatch_lock: Arc<TokioMutex<()>>,
    pub(crate) registry_extractions: Arc<crate::capability_registry_workflow::extraction::InvocationRegistry>,
    pub(crate) mcp_host: crate::mcp::host::McpHostSlot,
}

struct OperatorChatAdmissionOwner {
    operation_id: Uuid,
    job_id: Uuid,
    cancellation: Arc<crate::storage::surreal::ContextOperationCancellation>,
    _retention: crate::storage::surreal::resource_authority::JobAdmissionTransactionRetention,
}

impl OperatorChatAdmissionOwner {
    fn capture(admission: &crate::jobs::JobAdmission) -> Self {
        Self {
            operation_id: admission.operation_id(),
            job_id: admission.job_id(),
            cancellation: admission.cancellation().clone(),
            _retention: admission.retention().clone(),
        }
    }

    fn matches(&self, admission: &crate::jobs::JobAdmission) -> bool {
        self.operation_id == admission.operation_id()
            && self.job_id == admission.job_id()
            && Arc::ptr_eq(&self.cancellation, admission.cancellation())
    }
}

type OperatorChatCompletionResult = Result<Result<crate::llm::CompletionResponse, LlmError>, tokio::task::JoinError>;

enum OperatorChatCapture {
    NotAttempted,
    Captured(MergeBackArtifact),
    Failed(std::io::Error),
}

#[derive(Debug)]
struct OperatorChatAllocationMismatch {
    expected: SessionWorktreeAllocation,
    current: Option<SessionWorktreeAllocation>,
}

struct OperatorChatFinalizerCache {
    job_id: Uuid,
    repo_root: Option<PathBuf>,
    worktree_path: Option<Option<PathBuf>>,
    expected_allocation: Option<SessionWorktreeAllocation>,
    capture: OperatorChatCapture,
    terminal_session: Option<ModelSession>,
    result: Option<Result<(), WorkflowError>>,
    started: bool,
    panic: Option<Box<dyn std::any::Any + Send>>,
    cleanup_started: bool,
    cleanup_result: Option<std::io::Result<()>>,
    allocation_clear_started: bool,
    allocation_clear_task: Option<tokio::task::JoinHandle<Result<SessionWorktreeAllocation, OperatorChatAllocationMismatch>>>,
    allocation_clear_error: Option<tokio::task::JoinError>,
    cleared_allocation: Option<Result<SessionWorktreeAllocation, OperatorChatAllocationMismatch>>,
}
impl OperatorChatFinalizerCache {
    fn new(job_id: Uuid) -> Self {
        Self { job_id, repo_root: None, worktree_path: None, expected_allocation: None, capture: OperatorChatCapture::NotAttempted,
            terminal_session: None, result: None, started: false, panic: None, cleanup_started: false,
            cleanup_result: None, allocation_clear_started: false, allocation_clear_task: None, allocation_clear_error: None, cleared_allocation: None }
    }
}

struct OperatorChatOwnedJob {
    job_id: Uuid,
    submission_reserved: bool,
    setup_task: Option<tokio::task::JoinHandle<Result<(), WorkflowError>>>,
    setup_result: Option<Result<Result<(), WorkflowError>, tokio::task::JoinError>>,
    workflow_task: Option<tokio::task::JoinHandle<Result<WorkflowRun, WorkflowError>>>,
    workflow_result: Option<Result<Result<WorkflowRun, WorkflowError>, tokio::task::JoinError>>,
    completion_task: Option<tokio::task::JoinHandle<Result<crate::llm::CompletionResponse, LlmError>>>,
    completion_result: Option<Arc<OperatorChatCompletionResult>>,
    completion_control: Option<crate::llm::LlmInvocationControl>,
    control_cancel_attempted: bool,
    cancel_panic: Option<Box<dyn std::any::Any + Send>>,
    drain_panic: Option<Box<dyn std::any::Any + Send>>,
    drain: Option<crate::llm::InvocationDrainOutcome>,
    drain_history: Vec<crate::llm::InvocationDrainOutcome>,
    cancellation_task: Option<tokio::task::JoinHandle<Result<(Uuid, ModelRunMetadata), WorkflowError>>>,
    cancellation_result: Option<Result<Result<(Uuid, ModelRunMetadata), WorkflowError>, tokio::task::JoinError>>,
    workflow_run: Option<WorkflowRun>,
    node: Option<crate::storage::WorkflowNodeExecution>,
    completed_run: Option<WorkflowRun>,
    finalizer: Arc<Mutex<OperatorChatFinalizerCache>>,
    stored_message: Option<crate::storage::SessionMessage>,
    session_update: Option<ModelSession>,
}

impl OperatorChatOwnedJob {
    fn new(job_id: Uuid) -> Self {
        Self { job_id, submission_reserved: false, setup_task: None, setup_result: None, workflow_task: None,
            workflow_result: None, completion_task: None, completion_result: None,
            completion_control: None, control_cancel_attempted: false,
            cancel_panic: None, drain_panic: None, drain: None, drain_history: Vec::new(), cancellation_task: None, cancellation_result: None, workflow_run: None,
            node: None, completed_run: None, finalizer: Arc::new(Mutex::new(OperatorChatFinalizerCache::new(job_id))), stored_message: None, session_update: None }
    }
}

struct OperatorChatEngineResources {
    original_deadline: Instant,
    jobs: Vec<OperatorChatOwnedJob>,
    cancel_requested: bool,
    cancel_reason: Option<String>,
    unknown: bool,
}

#[derive(Debug)]
struct OperatorChatEngineDriver;

impl handshake_workflow_lifecycle::ExecutionDriver<Arc<Mutex<OperatorChatEngineResources>>> for OperatorChatEngineDriver {
    type Output = ();
    type Error = WorkflowReserveError;

    fn poll_advance(
        self: Pin<&mut Self>,
        resources: Pin<&mut Arc<Mutex<OperatorChatEngineResources>>>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), WorkflowReserveError>> {
        poll_operator_chat_tasks(resources.get_mut(), cx)
    }

    fn request_cancel(self: Pin<&mut Self>, resources: Pin<&mut Arc<Mutex<OperatorChatEngineResources>>>) {
        cancel_operator_chat_invocations(resources.get_mut());
    }
}

fn poll_operator_chat_tasks(
    engine: &Arc<Mutex<OperatorChatEngineResources>>,
    cx: &mut std::task::Context<'_>,
) -> std::task::Poll<Result<(), WorkflowReserveError>> {
    let mut resources = match engine.lock() {
        Ok(resources) => resources,
        Err(_) => return std::task::Poll::Ready(Err(WorkflowReserveError::RegistryUnknown)),
    };
    let mut pending = false;
    let cancel_requested = resources.cancel_requested;
    for job in &mut resources.jobs {
        if !job.submission_reserved { continue; }
        if let Some(task) = job.setup_task.as_mut() {
            match Future::poll(Pin::new(task), cx) {
                std::task::Poll::Pending => pending = true,
                std::task::Poll::Ready(result) => { job.setup_result = Some(result); job.setup_task = None; }
            }
        }
        if let Some(task) = job.workflow_task.as_mut() {
            match Future::poll(Pin::new(task), cx) {
                std::task::Poll::Pending => pending = true,
                std::task::Poll::Ready(result) => { job.workflow_result = Some(result); job.workflow_task = None; }
            }
        }
        if job.setup_result.is_none() && !cancel_requested { pending = true; }
    }
    if pending { return std::task::Poll::Pending; }
    if resources.unknown || resources.jobs.iter().filter(|job| job.submission_reserved).any(|job|
        !(job.setup_task.is_none() && job.setup_result.is_none() && cancel_requested && matches!(job.cancellation_result.as_ref(), Some(Ok(Ok(_)))))
        && (!matches!(job.setup_result.as_ref(), Some(Ok(Ok(()))))
        || !matches!(job.workflow_result.as_ref(), Some(Ok(Ok(_))))))
    { return std::task::Poll::Ready(Err(WorkflowReserveError::RegistryUnknown)); }
    std::task::Poll::Ready(Ok(()))
}

fn cancel_operator_chat_invocations(engine: &Arc<Mutex<OperatorChatEngineResources>>) {
    let (controls, aborts) = {
        let mut resources = match engine.lock() { Ok(resources) => resources, Err(poisoned) => poisoned.into_inner() };
        resources.cancel_requested = true;
        resources.cancel_reason.get_or_insert_with(|| "operator_chat_cancelled".to_owned());
        let mut controls = Vec::new();
        let mut aborts = Vec::new();
        for (slot, job) in resources.jobs.iter_mut().enumerate() {
            if !job.control_cancel_attempted {
                if let Some(control) = &job.completion_control {
                    controls.push((slot, control.clone()));
                    job.control_cancel_attempted = true;
                }
            }
            if let Some(task) = &job.completion_task { aborts.push(task.abort_handle()); }
        }
        (controls, aborts)
    };
    for (slot, control) in controls {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| control.cancel())) {
            let mut resources = match engine.lock() { Ok(resources) => resources, Err(poisoned) => poisoned.into_inner() };
            resources.unknown = true;
            resources.jobs[slot].cancel_panic = Some(payload);
        }
    }
    for abort in aborts { abort.abort(); }
}

#[derive(Clone)]
struct OperatorChatOwnedRunAccess {
    engine: std::sync::Weak<Mutex<OperatorChatEngineResources>>,
    slot: usize,
    job_id: Uuid,
}

tokio::task_local! { static OPERATOR_CHAT_OWNED_RUN: OperatorChatOwnedRunAccess; }

impl OperatorChatOwnedRunAccess {
    async fn finalizer_invocation_settled(&self) -> bool {
        let Some(engine) = self.engine.upgrade() else { return false };
        let control = {
            let resources = match engine.lock() { Ok(resources) => resources, Err(_) => return false };
            let Some(job) = resources.jobs.get(self.slot).filter(|job| job.job_id == self.job_id) else { return false };
            if job.drain_panic.is_some() || job.completion_task.is_some() { return false; }
            if matches!(job.drain.as_ref(), Some(crate::llm::InvocationDrainOutcome::NeverSubmitted)
                | Some(crate::llm::InvocationDrainOutcome::LocalResourcesSettled { .. })) { return true; }
            job.completion_control.clone()
        };
        let Some(control) = control else {
            let resources = match engine.lock() { Ok(resources) => resources, Err(_) => return false };
            let job = &resources.jobs[self.slot];
            return job.completion_task.is_none() && job.completion_result.is_none();
        };
        let outcome = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(control.drain())).await;
        let mut resources = match engine.lock() { Ok(resources) => resources, Err(poisoned) => poisoned.into_inner() };
        let job = &mut resources.jobs[self.slot];
        match outcome {
            Ok(outcome) => {
                let settled = matches!(&outcome, crate::llm::InvocationDrainOutcome::NeverSubmitted
                    | crate::llm::InvocationDrainOutcome::LocalResourcesSettled { .. });
                job.drain_history.reserve(1);
                if let Some(previous) = job.drain.replace(outcome) { job.drain_history.push(previous); }
                settled
            }
            Err(payload) => { job.drain_panic = Some(payload); resources.unknown = true; false }
        }
    }

    fn finalizer(&self) -> Result<Arc<Mutex<OperatorChatFinalizerCache>>, WorkflowError> {
        let engine = self.engine.upgrade().ok_or_else(|| WorkflowError::Terminal("operator chat engine owner unavailable".to_owned()))?;
        let resources = engine.lock().map_err(|_| WorkflowError::Terminal("operator chat engine resources unknown".to_owned()))?;
        let job = resources.jobs.get(self.slot).filter(|job| job.job_id == self.job_id)
            .ok_or_else(|| WorkflowError::Terminal("operator chat invocation owner mismatch".to_owned()))?;
        Ok(job.finalizer.clone())
    }

    fn check_cancelled(&self) -> Result<(), WorkflowError> {
        let engine = self.engine.upgrade().ok_or_else(|| WorkflowError::Terminal("operator chat invocation custody unknown".to_owned()))?;
        let resources = engine.lock().map_err(|_| WorkflowError::Terminal("operator chat invocation custody unknown".to_owned()))?;
        if resources.cancel_requested { Err(WorkflowError::Terminal("operator chat invocation cancelled before dispatch".to_owned())) } else { Ok(()) }
    }

    fn cache(&self, update: impl FnOnce(&mut OperatorChatOwnedJob)) -> Result<(), WorkflowError> {
        let engine = self.engine.upgrade().ok_or_else(|| WorkflowError::Terminal("operator chat engine owner unavailable".to_owned()))?;
        let mut resources = engine.lock().map_err(|_| WorkflowError::Terminal("operator chat engine resources unknown".to_owned()))?;
        let job = resources.jobs.get_mut(self.slot).filter(|job| job.job_id == self.job_id)
            .ok_or_else(|| WorkflowError::Terminal("operator chat invocation owner mismatch".to_owned()))?;
        update(job);
        Ok(())
    }

    async fn completion(&self, client: Arc<dyn crate::llm::LlmClient>, request: CompletionRequest)
        -> Result<Arc<OperatorChatCompletionResult>, WorkflowError>
    {
        let engine = self.engine.upgrade().ok_or_else(|| WorkflowError::Terminal("operator chat engine owner unavailable".to_owned()))?;
        let deadline = {
            let resources = engine.lock().map_err(|_| WorkflowError::Terminal("operator chat engine resources unknown".to_owned()))?;
            let job = resources.jobs.get(self.slot).filter(|job| job.job_id == self.job_id)
                .ok_or_else(|| WorkflowError::Terminal("operator chat invocation owner mismatch".to_owned()))?;
            if let Some(result) = &job.completion_result { return Ok(result.clone()); }
            resources.original_deadline
        };
        let (future, control) = client.owned_completion(request, deadline).into_parts();
        let cancel = {
            let mut resources = engine.lock().map_err(|_| WorkflowError::Terminal("operator chat engine resources unknown".to_owned()))?;
            let cancel = resources.cancel_requested;
            let job = &mut resources.jobs[self.slot];
            if job.completion_control.is_some() || job.completion_task.is_some() || job.completion_result.is_some() {
                return Err(WorkflowError::Terminal("operator chat completion already started".to_owned()));
            }
            job.completion_control = Some(control.clone());
            job.completion_task = Some(tokio::spawn(future));
            cancel
        };
        if cancel { cancel_operator_chat_invocations(&engine); }
        std::future::poll_fn(|cx| {
            let mut resources = match engine.lock() {
                Ok(resources) => resources,
                Err(_) => return std::task::Poll::Ready(Err(WorkflowError::Terminal("operator chat engine resources unknown".to_owned()))),
            };
            let job = &mut resources.jobs[self.slot];
            if let Some(result) = &job.completion_result { return std::task::Poll::Ready(Ok(result.clone())); }
            let Some(task) = job.completion_task.as_mut() else {
                return std::task::Poll::Ready(Err(WorkflowError::Terminal("operator chat completion handle unavailable".to_owned())));
            };
            match Future::poll(Pin::new(task), cx) {
                std::task::Poll::Pending => std::task::Poll::Pending,
                std::task::Poll::Ready(result) => {
                    let result = Arc::new(result);
                    job.completion_result = Some(result.clone());
                    job.completion_task = None;
                    std::task::Poll::Ready(Ok(result))
                }
            }
        }).await
    }
}

enum OperatorChatOwnedFailureKind {
    Completion(Arc<OperatorChatCompletionResult>),
    Finalizer(Arc<Mutex<OperatorChatFinalizerCache>>),
}
pub struct OperatorChatOwnedFailure(OperatorChatOwnedFailureKind);
impl OperatorChatOwnedFailure {
    fn completion(result: Arc<OperatorChatCompletionResult>) -> Self { Self(OperatorChatOwnedFailureKind::Completion(result)) }
    fn finalizer(cache: Arc<Mutex<OperatorChatFinalizerCache>>) -> Self { Self(OperatorChatOwnedFailureKind::Finalizer(cache)) }
}
impl std::fmt::Debug for OperatorChatOwnedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let phase = match &self.0 { OperatorChatOwnedFailureKind::Completion(_) => "completion", OperatorChatOwnedFailureKind::Finalizer(_) => "finalizer" };
        f.debug_struct("OperatorChatOwnedFailure").field("phase", &phase).finish_non_exhaustive()
    }
}
impl std::fmt::Display for OperatorChatOwnedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            OperatorChatOwnedFailureKind::Completion(result) => match result.as_ref() {
                Ok(Err(error)) => write!(f, "LLM error: {error}"),
                Err(error) => write!(f, "Terminal error: completion task did not return: {error}"),
                Ok(Ok(_)) => f.write_str("Terminal error: completion error observation is inconsistent"),
            },
            OperatorChatOwnedFailureKind::Finalizer(cache) => {
                let cache = match cache.lock() { Ok(cache) => cache, Err(_) => return f.write_str("Terminal error: finalizer resources unknown") };
                if let Some(Err(error)) = &cache.result { return std::fmt::Display::fmt(error, f); }
                if let OperatorChatCapture::Failed(error) = &cache.capture { return write!(f, "Terminal error: merge-back capture failed: {error}"); }
                if let Some(Err(error)) = &cache.cleanup_result { return write!(f, "Terminal error: worktree cleanup failed: {error}"); }
                f.write_str("Terminal error: finalizer resources unknown")
            }
        }
    }
}
impl std::error::Error for OperatorChatOwnedFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.0 {
            OperatorChatOwnedFailureKind::Completion(result) => match result.as_ref() { Ok(Err(error)) => Some(error), Err(error) => Some(error), Ok(Ok(_)) => None },
            OperatorChatOwnedFailureKind::Finalizer(_) => None,
        }
    }
}

impl OwnedOperatorChatEngineOwner {
    fn start_owned_jobs(&mut self) -> Result<(), WorkflowReserveError> {
        if !matches!(self.reservation_phase, WorkflowReservationPhase::FirstReserved | WorkflowReservationPhase::SecondBound | WorkflowReservationPhase::Reserved) {
            return Err(WorkflowReserveError::RegistryUnknown);
        }
        if Instant::now() >= self.original_deadline { return Err(WorkflowReserveError::Deadline); }
        let submitted_slots = if matches!(self.reservation_phase, WorkflowReservationPhase::Reserved) { 2 } else { 1 };
        let engine = self.engine.upgrade().ok_or(WorkflowReserveError::RegistryUnknown)?;
        {
            let mut resources = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
            if resources.cancel_requested { return Err(WorkflowReserveError::RegistryUnknown); }
            let deadline = resources.original_deadline;
            for (slot, job) in resources.jobs.iter_mut().take(submitted_slots).enumerate() {
                if job.setup_task.is_some() || job.setup_result.is_some() { continue; }
                let state = self.state.as_ref().clone();
                let job_id = job.job_id;
                let access = OperatorChatOwnedRunAccess { engine: self.engine.clone(), slot, job_id };
                job.setup_task = Some(tokio::spawn(OPERATOR_CHAT_OWNED_RUN.scope(access, async move {
                    let _dispatch = tokio::time::timeout_at(deadline, state.session_registry.dispatch_lock.clone().lock_owned()).await
                        .map_err(|_| WorkflowError::Terminal("operator chat original deadline expired".to_owned()))?;
                    OPERATOR_CHAT_OWNED_RUN.with(|access| access.check_cancelled())?;
                    let job = state.storage.get_ai_job(job_id.to_string().as_str()).await?;
                    if job.job_id != job_id || !matches!(job.job_kind, JobKind::ModelRun) || !matches!(job.state, JobState::Queued) {
                        return Err(WorkflowError::Terminal("operator chat reserved job is not queued".to_owned()));
                    }
                    if Instant::now() >= deadline { return Err(WorkflowError::Terminal("operator chat original deadline expired".to_owned())); }
                    let actual = state.session_registry.get_model_session_by_job_id(&state, job_id).await?;
                    let metadata = parse_model_run_metadata(&job)?;
                    if actual.job_id != Some(job_id) || actual.session_id != metadata.session_id
                        || actual.parent_session_id != metadata.parent_session_id || actual.spawn_depth != metadata.spawn_depth {
                        return Err(WorkflowError::Terminal("operator chat canonical session lineage mismatch".to_owned()));
                    }
                    if Instant::now() >= deadline { return Err(WorkflowError::Terminal("operator chat original deadline expired".to_owned())); }
                    OPERATOR_CHAT_OWNED_RUN.with(|access| access.check_cancelled())?;
                    dispatch_model_run_job(&state, job).await
                })));
            }
        }
        Ok(())
    }

    pub(crate) async fn advance_until(&mut self) -> Result<(), WorkflowReserveError> {
        if !matches!(self.reservation_phase, WorkflowReservationPhase::Reserved) { return Err(WorkflowReserveError::RegistryUnknown); }
        self.start_owned_jobs()?;
        match self.execution.advance_until().await {
            Ok(handshake_workflow_lifecycle::ExecutionObservation::Returned(Ok(()))) => Ok(()),
            Ok(handshake_workflow_lifecycle::ExecutionObservation::Returned(Err(_))) => Err(WorkflowReserveError::RegistryUnknown),
            Ok(handshake_workflow_lifecycle::ExecutionObservation::PanickedUnknown)
            | Err(handshake_workflow_lifecycle::ExecutionAdvanceError::PanickedUnknown) => Err(WorkflowReserveError::PanickedUnknown),
            Err(handshake_workflow_lifecycle::ExecutionAdvanceError::Deadline) => Err(WorkflowReserveError::Deadline),
            Ok(handshake_workflow_lifecycle::ExecutionObservation::Pending) => Err(WorkflowReserveError::RegistryUnknown),
        }
    }

    pub(crate) fn request_cancel(&mut self) -> Result<(), WorkflowReserveError> {
        let result = self.execution.request_cancel();
        let engine = self.engine.upgrade().ok_or(WorkflowReserveError::RegistryUnknown)?;
        cancel_operator_chat_invocations(&engine);
        if result.is_err() { return Err(WorkflowReserveError::PanickedUnknown); }
        let resources = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
        if resources.unknown { Err(WorkflowReserveError::PanickedUnknown) } else { Ok(()) }
    }

    pub(crate) async fn drain(&mut self) -> Result<(), WorkflowReserveError> {
        let cancel_result = self.request_cancel();
        let engine = self.engine.upgrade().ok_or(WorkflowReserveError::RegistryUnknown)?;
        {
            let mut resources = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
            for job in &mut resources.jobs {
                if job.submission_reserved && job.cancellation_task.is_none() && job.cancellation_result.is_none() {
                    let state = self.state.as_ref().clone();
                    let job_id = job.job_id;
                    job.cancellation_task = Some(tokio::spawn(async move {
                        let current = state.storage.get_ai_job(job_id.to_string().as_str()).await?;
                        if matches!(current.state, JobState::Completed | JobState::Failed | JobState::Cancelled | JobState::Poisoned) {
                            return Ok((derive_trace_id(&current, None), parse_model_run_metadata(&current)?));
                        }
                        cancel_model_run_job_no_cascade(&state, job_id, "operator", "operator_chat_cancelled").await
                    }));
                }
            }
        }
        std::future::poll_fn(|cx| {
            let mut resources = match engine.lock() { Ok(resources) => resources, Err(poisoned) => poisoned.into_inner() };
            let mut pending = false;
            for job in &mut resources.jobs {
                if let Some(task) = job.cancellation_task.as_mut() {
                    match Future::poll(Pin::new(task), cx) {
                        std::task::Poll::Pending => pending = true,
                        std::task::Poll::Ready(result) => { job.cancellation_result = Some(result); job.cancellation_task = None; }
                    }
                }
            }
            if pending { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
        }).await;
        if let Some(task) = self.parent_read_task.as_mut() {
            let result = task.await;
            self.parent_read_result = Some(result);
            self.parent_read_task = None;
        }
        if let Some(task) = self.second_read_task.as_mut() {
            let result = task.await;
            self.second_read_result = Some(result);
            self.second_read_task = None;
        }
        // The original deadline is not reset. Joining retained outer tasks is cleanup,
        // while provider drain separately reports actual resource settlement times.
        let task_result = std::future::poll_fn(|cx| poll_operator_chat_tasks(&engine, cx)).await;
        let slot_count = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?.jobs.len();
        for slot in 0..slot_count {
            // A workflow panic can leave its completion handle retained. Only after
            // that workflow has joined may cleanup become the handle's sole poller.
            std::future::poll_fn(|cx| {
                let mut resources = match engine.lock() { Ok(resources) => resources, Err(poisoned) => poisoned.into_inner() };
                let job = &mut resources.jobs[slot];
                if let Some(task) = job.completion_task.as_mut() {
                    match Future::poll(Pin::new(task), cx) {
                        std::task::Poll::Pending => return std::task::Poll::Pending,
                        std::task::Poll::Ready(result) => { job.completion_result = Some(Arc::new(result)); job.completion_task = None; }
                    }
                }
                std::task::Poll::Ready(())
            }).await;
            let control = {
                let resources = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
                let job = &resources.jobs[slot];
                if job.drain_panic.is_some() { return Err(WorkflowReserveError::PanickedUnknown); }
                if matches!(job.drain.as_ref(), Some(crate::llm::InvocationDrainOutcome::NeverSubmitted)
                    | Some(crate::llm::InvocationDrainOutcome::LocalResourcesSettled { .. })) { None } else { job.completion_control.clone() }
            };
            if let Some(control) = control {
                let observed = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(control.drain())).await;
                let mut resources = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
                match observed {
                    Ok(outcome) => {
                        let job = &mut resources.jobs[slot];
                        job.drain_history.reserve(1);
                        if let Some(previous) = job.drain.replace(outcome) { job.drain_history.push(previous); }
                    }
                    Err(payload) => { resources.unknown = true; resources.jobs[slot].drain_panic = Some(payload); }
                }
            }
        }
        let finalizers = {
            let resources = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
            resources.jobs.iter().filter(|job| job.completion_control.is_none() || matches!(job.drain.as_ref(),
                Some(crate::llm::InvocationDrainOutcome::NeverSubmitted)
                | Some(crate::llm::InvocationDrainOutcome::LocalResourcesSettled { .. })))
                .map(|job| job.finalizer.clone()).collect::<Vec<_>>()
        };
        for cache in finalizers { finish_operator_chat_worktree_cleanup(self.state.as_ref(), &cache).await; }
        let resources = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
        for job in &resources.jobs {
            let cache = job.finalizer.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
            if cache.panic.is_some() || cache.allocation_clear_error.is_some()
                || (matches!(cache.worktree_path.as_ref(), Some(Some(_)))
                    && (!matches!(cache.cleanup_result.as_ref(), Some(Ok(()))) || !matches!(cache.cleared_allocation.as_ref(), Some(Ok(_))))) {
                return Err(WorkflowReserveError::RegistryUnknown);
            }
        }
        if resources.unknown || resources.jobs.iter().any(|job| (job.submission_reserved && !matches!(job.cancellation_result.as_ref(), Some(Ok(Ok(_))))) || job.drain_panic.is_some()
            || (job.completion_control.is_some() && !matches!(job.drain.as_ref(),
                Some(crate::llm::InvocationDrainOutcome::NeverSubmitted)
                | Some(crate::llm::InvocationDrainOutcome::LocalResourcesSettled { .. })))) {
            return Err(WorkflowReserveError::RegistryUnknown);
        }
        cancel_result?;
        task_result
    }
}

pub(crate) struct OperatorChatParentObservation {
    _entry: RegistryEntryPin,
    observed: ModelSession,
}
impl OperatorChatParentObservation {
    pub(crate) fn session_id(&self) -> &str { &self.observed.session_id }
    pub(crate) fn spawn_depth(&self) -> i32 { self.observed.spawn_depth }
    pub(crate) fn is_active(&self) -> bool { matches!(self.observed.state, ModelSessionState::Active) }
}

impl OwnedOperatorChatEngineOwner {
    pub(crate) fn from_first_owner(first: crate::swarm_orchestration::operator_chat::OperatorChatFirstOwnerRef<'_>) -> Self {
        let resources = Arc::new(Mutex::new(OperatorChatEngineResources {
            original_deadline: first.original_deadline(),
            jobs: vec![OperatorChatOwnedJob::new(first.first_admission().job_id())],
            cancel_requested: false, cancel_reason: None, unknown: false,
        }));
        let engine = Arc::downgrade(&resources);
        let execution = handshake_workflow_lifecycle::OwnedExecution::new(resources, OperatorChatEngineDriver, first.original_deadline());
        Self {
            state: first.state().clone(), registry: first.registry().clone(),
            first: OperatorChatAdmissionOwner::capture(first.first_admission()), second: None,
            original_deadline: first.original_deadline(), registry_owner: Arc::new(()), registry_pins: Vec::new(),
            reservation_phase: WorkflowReservationPhase::New, reserve_storage_error: None, reserve_panic: None, drop_panic: None,
            parent_read_task: None, parent_read_result: None, second_binding: None,
            second_read_task: None, second_read_result: None, engine, execution,
        }
    }

    pub(crate) fn matches_first_owner(&self, first: crate::swarm_orchestration::operator_chat::OperatorChatFirstOwnerRef<'_>) -> bool {
        self.matches_first_owner_ref(&first)
    }

    fn matches_first_owner_ref(&self, first: &crate::swarm_orchestration::operator_chat::OperatorChatFirstOwnerRef<'_>) -> bool {
        Arc::ptr_eq(&self.state, first.state()) && Arc::ptr_eq(&self.registry, first.registry())
            && Arc::ptr_eq(&first.state().session_registry, first.registry())
            && self.first.matches(first.first_admission()) && self.original_deadline == first.original_deadline()
    }

    pub(crate) async fn first_parent_observation(
        &mut self,
        first: crate::swarm_orchestration::operator_chat::OperatorChatFirstOwnerRef<'_>,
    ) -> Result<OperatorChatParentObservation, WorkflowReserveError> {
        if !self.matches_first_owner(first) { return Err(WorkflowReserveError::OwnerMismatch); }
        if !matches!(self.reservation_phase, WorkflowReservationPhase::FirstReserved) { return Err(WorkflowReserveError::RegistryUnknown); }
        self.start_owned_jobs()?;
        if self.parent_read_task.is_none() && self.parent_read_result.is_none() {
            let state = self.state.clone();
            let job_id = self.first.job_id;
            let deadline = self.original_deadline;
            self.parent_read_task = Some(tokio::spawn(async move {
                tokio::time::timeout_at(deadline, async {
                    loop {
                        let actual = state.storage.get_model_session_by_job_id(job_id).await?;
                        if actual.job_id != Some(job_id) { return Err(WorkflowError::Terminal("operator chat first session job mismatch".to_owned())); }
                        match actual.state {
                            ModelSessionState::Active => return Ok(actual),
                            ModelSessionState::Completed | ModelSessionState::Failed | ModelSessionState::Cancelled =>
                                return Err(WorkflowError::Terminal("operator chat parent is already terminal".to_owned())),
                            _ => sleep(Duration::from_millis(10)).await,
                        }
                    }
                }).await.map_err(|_| WorkflowError::Terminal("operator chat original deadline expired".to_owned()))?
            }));
        }
        if let Some(task) = self.parent_read_task.as_mut() {
            let result = task.await;
            self.parent_read_result = Some(result);
            self.parent_read_task = None;
        }
        if Instant::now() >= self.original_deadline { return Err(WorkflowReserveError::Deadline); }
        let observed = match self.parent_read_result.as_ref() {
            Some(Ok(Ok(actual))) => actual.clone(),
            Some(Err(_)) => return Err(WorkflowReserveError::PanickedUnknown),
            _ => return Err(WorkflowReserveError::RegistryUnknown),
        };
        let mut inner = self.registry.inner.write().await;
        let entry = inner.multi_model_session.active_sessions.get_mut(&RegistrySessionKey::Session(observed.session_id.clone()))
            .ok_or(WorkflowReserveError::RegistryUnknown)?;
        if entry.disposition() != handshake_workflow_lifecycle::DispatchDisposition::Owned { return Err(WorkflowReserveError::RegistryUnknown); }
        let current = entry.observed().await.ok_or(WorkflowReserveError::RegistryUnknown)?;
        if current.job_id != Some(self.first.job_id) || current.session_id != observed.session_id
            || !matches!(current.state, ModelSessionState::Active) { return Err(WorkflowReserveError::RegistryUnknown); }
        let pin = entry.claim(&self.registry_owner).map_err(|_| WorkflowReserveError::OwnerMismatch)?;
        Ok(OperatorChatParentObservation { _entry: pin, observed: current })
    }

    pub(crate) async fn extend_second_owner(
        &mut self,
        first: crate::swarm_orchestration::operator_chat::OperatorChatFirstOwnerRef<'_>,
        second: &crate::jobs::JobAdmission,
    ) -> Result<(), WorkflowReserveError> {
        if !self.matches_first_owner(first) { return Err(WorkflowReserveError::OwnerMismatch); }
        if let Some(existing) = &self.second {
            return if existing.matches(second) { Ok(()) } else { Err(WorkflowReserveError::OwnerMismatch) };
        }
        if !matches!(self.reservation_phase, WorkflowReservationPhase::FirstReserved) { return Err(WorkflowReserveError::RegistryUnknown); }
        if Instant::now() >= self.original_deadline { return Err(WorkflowReserveError::Deadline); }
        if second.job_id() == self.first.job_id || !second.can_submit()
            || !matches!(&second.command().input().job_kind, JobKind::ModelRun) { return Err(WorkflowReserveError::OwnerMismatch); }
        if let Some(pending) = &self.second_binding {
            if !pending.matches(second) { return Err(WorkflowReserveError::OwnerMismatch); }
        } else {
            self.second_binding = Some(OperatorChatAdmissionOwner::capture(second));
        }
        if self.second_read_task.is_none() && self.second_read_result.is_none() {
            let inputs = second.command().input().job_inputs.as_ref();
            let parent = inputs.and_then(|value| value.get("parent_session_id")).and_then(Value::as_str).map(str::trim).map(str::to_owned);
            let depth = inputs.and_then(|value| value.get("spawn_depth")).and_then(Value::as_i64).and_then(|value| i32::try_from(value).ok());
            let state = self.state.clone();
            let job_id = self.first.job_id;
            let deadline = self.original_deadline;
            self.second_read_task = Some(tokio::spawn(async move {
                tokio::time::timeout_at(deadline, async {
                    let actual = state.storage.get_model_session_by_job_id(job_id).await?;
                    if actual.job_id != Some(job_id) || !matches!(actual.state, ModelSessionState::Active)
                        || parent.as_deref() != Some(actual.session_id.as_str())
                        || !matches!((depth, actual.spawn_depth.checked_add(1)), (Some(actual), Some(expected)) if actual == expected) {
                        return Err(WorkflowError::Terminal("operator chat child canonical parent lineage mismatch".to_owned()));
                    }
                    Ok(actual)
                }).await.map_err(|_| WorkflowError::Terminal("operator chat original deadline expired".to_owned()))?
            }));
        }
        if let Some(task) = self.second_read_task.as_mut() {
            let result = task.await;
            self.second_read_result = Some(result);
            self.second_read_task = None;
        }
        match self.second_read_result.as_ref() {
            Some(Ok(Ok(_))) => {},
            Some(Err(_)) => return Err(WorkflowReserveError::PanickedUnknown),
            _ => return Err(WorkflowReserveError::RegistryUnknown),
        }
        if Instant::now() >= self.original_deadline { return Err(WorkflowReserveError::Deadline); }
        let engine = self.engine.upgrade().ok_or(WorkflowReserveError::RegistryUnknown)?;
        let mut resources = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
        if resources.cancel_requested || resources.jobs.len() != 1 { return Err(WorkflowReserveError::RegistryUnknown); }
        resources.jobs.push(OperatorChatOwnedJob::new(second.job_id()));
        self.second = self.second_binding.take();
        self.reservation_phase = WorkflowReservationPhase::SecondBound;
        Ok(())
    }
}

#[must_use = "retain the original engine owner while its operation is unsettled"]
pub(crate) struct OwnedOperatorChatEngineOwner {
    state: Arc<AppState>,
    registry: Arc<SessionRegistry>,
    first: OperatorChatAdmissionOwner,
    second: Option<OperatorChatAdmissionOwner>,
    original_deadline: Instant,
    registry_owner: Arc<()>,
    registry_pins: Vec<RegistryEntryPin>,
    reservation_phase: WorkflowReservationPhase,
    reserve_storage_error: Option<StorageError>,
    reserve_panic: Option<Box<dyn std::any::Any + Send>>,
    drop_panic: Option<Box<dyn std::any::Any + Send>>,
    parent_read_task: Option<tokio::task::JoinHandle<Result<ModelSession, WorkflowError>>>,
    parent_read_result: Option<Result<Result<ModelSession, WorkflowError>, tokio::task::JoinError>>,
    second_binding: Option<OperatorChatAdmissionOwner>,
    second_read_task: Option<tokio::task::JoinHandle<Result<ModelSession, WorkflowError>>>,
    second_read_result: Option<Result<Result<ModelSession, WorkflowError>, tokio::task::JoinError>>,
    engine: std::sync::Weak<Mutex<OperatorChatEngineResources>>,
    execution: handshake_workflow_lifecycle::OwnedExecution<Arc<Mutex<OperatorChatEngineResources>>, OperatorChatEngineDriver>,
}

impl OwnedOperatorChatEngineOwner {
    pub(crate) fn from_initial_owners(
        owners: crate::swarm_orchestration::operator_chat::OperatorChatInitialOwnersRef<'_>,
    ) -> Self {
        let resources = Arc::new(Mutex::new(OperatorChatEngineResources {
            original_deadline: owners.original_deadline(),
            jobs: vec![OperatorChatOwnedJob::new(owners.first_admission().job_id()), OperatorChatOwnedJob::new(owners.second_admission().job_id())],
            cancel_requested: false, cancel_reason: None, unknown: false,
        }));
        let engine = Arc::downgrade(&resources);
        let execution = handshake_workflow_lifecycle::OwnedExecution::new(resources, OperatorChatEngineDriver, owners.original_deadline());
        Self {
            state: owners.state().clone(),
            registry: owners.registry().clone(),
            first: OperatorChatAdmissionOwner::capture(owners.first_admission()),
            second: Some(OperatorChatAdmissionOwner::capture(owners.second_admission())),
            original_deadline: owners.original_deadline(),
            registry_owner: Arc::new(()),
            registry_pins: Vec::new(),
            reservation_phase: WorkflowReservationPhase::New,
            reserve_storage_error: None,
            reserve_panic: None,
            drop_panic: None,
            parent_read_task: None, parent_read_result: None, second_binding: None,
            second_read_task: None, second_read_result: None,
            engine,
            execution,
        }
    }

    pub(crate) fn matches_initial_owners(
        &self,
        state: &Arc<AppState>,
        registry: &Arc<SessionRegistry>,
        first: &crate::jobs::JobAdmission,
        second: &crate::jobs::JobAdmission,
        original_deadline: Instant,
    ) -> bool {
        Arc::ptr_eq(&self.state, state)
            && Arc::ptr_eq(&self.registry, registry)
            && Arc::ptr_eq(&state.session_registry, registry)
            && self.first.matches(first)
            && self.second.as_ref().map(|owner| owner.matches(second)).unwrap_or(false)
            && self.original_deadline == original_deadline
    }
}

#[derive(Debug)]
pub(crate) enum WorkflowReserveError {
    OwnerNotInstalled, OwnerMismatch, Deadline, AlreadyConsumed, RegistryUnknown, PanickedUnknown,
}

enum WorkflowReservationPhase { New, Acquiring, FirstReserved, SecondBound, Reserved, Unknown }

pub(crate) struct WorkflowSubmissionAccess<'capsule> {
    _dispatch: tokio::sync::OwnedMutexGuard<()>,
    _capsule: &'capsule mut OwnedOperatorChatEngineOwner,
}

impl Drop for OwnedOperatorChatEngineOwner {
    fn drop(&mut self) {
        // Drop can request cancellation, but cannot join or certify settlement.
        // Callers retain the original operation on Unknown and use borrowed drain.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = self.request_cancel();
            if let Some(engine) = self.engine.upgrade() {
                let mut resources = match engine.lock() { Ok(resources) => resources, Err(poisoned) => poisoned.into_inner() };
                resources.unknown = true;
                for job in &mut resources.jobs {
                    if let Some(task) = &job.completion_task { task.abort(); }
                    if let Some(task) = &job.setup_task { task.abort(); }
                    if let Some(task) = &job.workflow_task { task.abort(); }
                }
            }
            if let Some(task) = &self.parent_read_task { task.abort(); }
            if let Some(task) = &self.second_read_task { task.abort(); }
        }));
        if let Err(payload) = result { self.drop_panic = Some(payload); }
    }
}

fn operator_chat_pending_admission(admission: &crate::jobs::JobAdmission) -> Result<(Uuid, Uuid, Option<String>), WorkflowReserveError> {
    if !admission.can_submit() { return Err(WorkflowReserveError::AlreadyConsumed); }
    if !matches!(&admission.command().input().job_kind, JobKind::ModelRun) { return Err(WorkflowReserveError::OwnerMismatch); }
    let parent = admission.command().input().job_inputs.as_ref()
        .and_then(Value::as_object).and_then(|map| map.get("parent_session_id"))
        .and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned);
    Ok((admission.operation_id(), admission.job_id(), parent))
}

impl OwnedOperatorChatEngineOwner {
    pub(crate) async fn reserve_initial_submission<'capsule>(
        &'capsule mut self,
        initial: crate::swarm_orchestration::operator_chat::OperatorChatInitialOwnersRef<'_>,
    ) -> Result<WorkflowSubmissionAccess<'capsule>, WorkflowReserveError> {
        if !self.matches_initial_owners(initial.state(), initial.registry(), initial.first_admission(), initial.second_admission(), initial.original_deadline()) {
            return Err(WorkflowReserveError::OwnerMismatch);
        }
        if !matches!(self.reservation_phase, WorkflowReservationPhase::New) { return Err(WorkflowReserveError::AlreadyConsumed); }
        if initial.first_admission().job_id() == initial.second_admission().job_id() { return Err(WorkflowReserveError::OwnerMismatch); }
        let pending = vec![operator_chat_pending_admission(initial.first_admission())?, operator_chat_pending_admission(initial.second_admission())?];
        self.reserve_pending_admissions(pending, WorkflowReservationPhase::Reserved).await
    }

    pub(crate) async fn reserve_first_submission<'capsule>(
        &'capsule mut self,
        first: crate::swarm_orchestration::operator_chat::OperatorChatFirstOwnerRef<'_>,
    ) -> Result<WorkflowSubmissionAccess<'capsule>, WorkflowReserveError> {
        if !self.matches_first_owner_ref(&first) || self.second.is_some() { return Err(WorkflowReserveError::OwnerMismatch); }
        if !matches!(self.reservation_phase, WorkflowReservationPhase::New) { return Err(WorkflowReserveError::AlreadyConsumed); }
        let pending = vec![operator_chat_pending_admission(first.first_admission())?];
        self.reserve_pending_admissions(pending, WorkflowReservationPhase::FirstReserved).await
    }

    pub(crate) async fn reserve_second_submission<'capsule>(
        &'capsule mut self,
        initial: crate::swarm_orchestration::operator_chat::OperatorChatInitialOwnersRef<'_>,
    ) -> Result<WorkflowSubmissionAccess<'capsule>, WorkflowReserveError> {
        if !self.matches_initial_owners(initial.state(), initial.registry(), initial.first_admission(), initial.second_admission(), initial.original_deadline()) {
            return Err(WorkflowReserveError::OwnerMismatch);
        }
        if !matches!(self.reservation_phase, WorkflowReservationPhase::SecondBound) { return Err(WorkflowReserveError::AlreadyConsumed); }
        let pending = vec![operator_chat_pending_admission(initial.second_admission())?];
        self.reserve_pending_admissions(pending, WorkflowReservationPhase::Reserved).await
    }

    async fn reserve_pending_admissions<'capsule>(
        &'capsule mut self,
        pending: Vec<(Uuid, Uuid, Option<String>)>,
        success_phase: WorkflowReservationPhase,
    ) -> Result<WorkflowSubmissionAccess<'capsule>, WorkflowReserveError> {
        self.reservation_phase = WorkflowReservationPhase::Acquiring;
        let deadline = self.original_deadline;
        let registry = self.registry.clone();
        let state = self.state.clone();
        let guarded = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
            let dispatch = registry.dispatch_lock.clone().lock_owned().await;
            for (_, _, parent) in &pending {
                if let Some(parent) = parent {
                    match state.storage.get_model_session(parent).await {
                        Ok(actual) => {
                            if !matches!(actual.state, ModelSessionState::Active) { return Err(WorkflowReserveError::RegistryUnknown); }
                            registry.upsert_session(actual).await;
                        }
                        Err(error) => { self.reserve_storage_error = Some(error); return Err(WorkflowReserveError::RegistryUnknown); }
                    }
                }
            }
            let mut inner = registry.inner.write().await;
            self.registry_pins.reserve(pending.len() * 2);
            for (operation_id, job_id, parent) in pending {
                if inner.session_id_by_job_id.contains_key(&job_id)
                    || inner.multi_model_session.active_sessions.contains_key(&RegistrySessionKey::PendingJob(job_id))
                { return Err(WorkflowReserveError::AlreadyConsumed); }
                if let Some(parent) = &parent {
                    let parent_entry = inner.multi_model_session.active_sessions
                        .get_mut(&RegistrySessionKey::Session(parent.clone()))
                        .ok_or(WorkflowReserveError::RegistryUnknown)?;
                    let observed_parent = parent_entry.observed().await.ok_or(WorkflowReserveError::RegistryUnknown)?;
                    if observed_parent.session_id != *parent || !matches!(observed_parent.state, ModelSessionState::Active) {
                        return Err(WorkflowReserveError::RegistryUnknown);
                    }
                    let pin = parent_entry.claim(&self.registry_owner)
                        .map_err(|_| WorkflowReserveError::OwnerMismatch)?;
                    self.registry_pins.push(pin);
                }
                let mut entry = RegistryModelSession::new(RegistrySessionSlot::PendingAdmission {
                    operation_id, job_id, parent_session_id: parent,
                });
                entry.invocation = Some(OperatorChatOwnedRunAccess {
                    engine: self.engine.clone(),
                    slot: if job_id == self.first.job_id { 0 } else { 1 },
                    job_id,
                });
                let pin = entry.claim(&self.registry_owner).map_err(|_| WorkflowReserveError::RegistryUnknown)?;
                self.registry_pins.push(pin);
                inner.multi_model_session.active_sessions.insert(RegistrySessionKey::PendingJob(job_id), entry);
                let engine = self.engine.upgrade().ok_or(WorkflowReserveError::RegistryUnknown)?;
                let mut resources = engine.lock().map_err(|_| WorkflowReserveError::RegistryUnknown)?;
                let job = resources.jobs.iter_mut().find(|job| job.job_id == job_id).ok_or(WorkflowReserveError::OwnerMismatch)?;
                job.submission_reserved = true;
            }
            drop(inner);
            Ok(dispatch)
        }));
        match tokio::time::timeout_at(deadline, guarded).await {
            Ok(Ok(Ok(dispatch))) => {
                self.reservation_phase = success_phase;
                Ok(WorkflowSubmissionAccess { _dispatch: dispatch, _capsule: self })
            }
            Ok(Ok(Err(error))) => { self.reservation_phase = WorkflowReservationPhase::Unknown; Err(error) }
            Ok(Err(payload)) => {
                self.reserve_panic = Some(payload);
                self.reservation_phase = WorkflowReservationPhase::Unknown;
                Err(WorkflowReserveError::PanickedUnknown)
            }
            Err(_) => { self.reservation_phase = WorkflowReservationPhase::Unknown; Err(WorkflowReserveError::Deadline) }
        }
    }
}

#[derive(Debug)]
struct SessionRegistryInner {
    multi_model_session: RegistryMultiModelSession,
    children_by_parent: HashMap<String, HashSet<String>>,
    session_id_by_job_id: HashMap<Uuid, String>,
    worktree_registry: SessionWorktreeRegistry,
    rate_limiter: ProviderRateLimiter,
}

impl SessionRegistry {
    pub fn new(scheduler_config: SessionSchedulerConfig) -> Self {
        let spawn_limits = SpawnLimits::from_scheduler_config(&scheduler_config);
        let routing_policy = RoutingPolicy::default();
        let multi_model_session = RegistryMultiModelSession {
            session_id: "registry-global".to_string(),
            active_sessions: HashMap::new(),
            routing_policy,
            spawn_limits,
            scheduler_config: scheduler_config.clone(),
            last_swap_event: None,
        };
        Self {
            inner: Arc::new(RwLock::new(SessionRegistryInner {
                multi_model_session,
                children_by_parent: HashMap::new(),
                session_id_by_job_id: HashMap::new(),
                worktree_registry: SessionWorktreeRegistry::new(),
                rate_limiter: ProviderRateLimiter::new(
                    scheduler_config.rate_limit_requests_per_minute,
                    scheduler_config.rate_limit_tokens_per_minute,
                ),
            })),
            dispatch_lock: Arc::new(TokioMutex::new(())),
            registry_extractions: Arc::new(crate::capability_registry_workflow::extraction::InvocationRegistry::default()),
            mcp_host: Default::default(),
        }
    }

    pub fn new_from_env() -> Self {
        Self::new(SessionSchedulerConfig::from_env())
    }

    pub async fn scheduler_config(&self) -> SessionSchedulerConfig {
        let inner = self.inner.read().await;
        inner.multi_model_session.scheduler_config.clone()
    }

    pub async fn set_scheduler_config(&self, config: SessionSchedulerConfig) {
        let mut inner = self.inner.write().await;
        inner.multi_model_session.spawn_limits = SpawnLimits::from_scheduler_config(&config);
        inner.rate_limiter.update_limits(
            config.rate_limit_requests_per_minute,
            config.rate_limit_tokens_per_minute,
        );
        inner.multi_model_session.scheduler_config = config;
    }

    pub async fn spawn_limits(&self) -> SpawnLimits {
        let inner = self.inner.read().await;
        inner.multi_model_session.spawn_limits.clone()
    }

    pub async fn active_children_for_parent(&self, parent_session_id: &str) -> usize {
        let inner = self.inner.read().await;
        let mut count = inner.children_by_parent.get(parent_session_id).map(|children| {
            children.iter().filter(|child_id| inner.multi_model_session.active_sessions
                .contains_key(&RegistrySessionKey::Session(child_id.to_string()))).count()
        }).unwrap_or(0);
        for (key, row) in &inner.multi_model_session.active_sessions {
            if !matches!(key, RegistrySessionKey::PendingJob(_)) { continue; }
            let Some(actual) = row.observation.upgrade() else { continue; };
            let actual = actual.read().await;
            let mut slot = &*actual;
            loop {
                match slot {
                    RegistrySessionSlot::Unknown { retained, .. } => slot = retained.as_ref(),
                    RegistrySessionSlot::PendingAdmission { parent_session_id: Some(parent), .. } => {
                        if parent == parent_session_id { count += 1; }
                        break;
                    }
                    _ => break,
                }
            }
        }
        count
    }

    pub async fn children_for_parent(&self, parent_session_id: &str) -> Vec<String> {
        let inner = self.inner.read().await;
        inner
            .children_by_parent
            .get(parent_session_id)
            .map(|children| children.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub async fn snapshot(&self) -> MultiModelSession {
        let inner = self.inner.read().await;
        let source = &inner.multi_model_session;
        let mut active_sessions = HashMap::new();
        for row in source.active_sessions.values() {
            if let Some(session) = row.observed().await {
                if !matches!(session.state, ModelSessionState::Completed | ModelSessionState::Failed | ModelSessionState::Cancelled) {
                    active_sessions.insert(session.session_id.clone(), session);
                }
            }
        }
        MultiModelSession { session_id: source.session_id.clone(), active_sessions,
            routing_policy: source.routing_policy.clone(), spawn_limits: source.spawn_limits.clone(),
            scheduler_config: source.scheduler_config.clone(), last_swap_event: source.last_swap_event.clone() }
    }
    
    pub async fn upsert_session(&self, session: ModelSession) {
        let mut inner = self.inner.write().await;
        let observed_key = RegistrySessionKey::Session(session.session_id.clone());
        let pending_key = session.job_id.map(RegistrySessionKey::PendingJob);
        let existing_key = if inner.multi_model_session.active_sessions.contains_key(&observed_key) {
            Some(observed_key.clone())
        } else {
            pending_key.filter(|key| inner.multi_model_session.active_sessions.contains_key(key))
        };
        let terminal = matches!(session.state, ModelSessionState::Completed | ModelSessionState::Failed | ModelSessionState::Cancelled);
        if let Some(key) = existing_key {
            let row = &inner.multi_model_session.active_sessions[&key];
            let Some(actual) = row.observation.upgrade() else { return; };
            let mut actual = actual.write().await;
            let unmanaged = row.disposition() == handshake_workflow_lifecycle::DispatchDisposition::Unmanaged;
            let matches = unmanaged || match &*actual {
                RegistrySessionSlot::PendingAdmission { job_id, parent_session_id, .. } =>
                    session.job_id == Some(*job_id) && session.parent_session_id == *parent_session_id,
                RegistrySessionSlot::Observed(previous) => previous.session_id == session.session_id
                    && previous.job_id == session.job_id && previous.parent_session_id == session.parent_session_id,
                RegistrySessionSlot::Unknown { .. } => false,
            };
            if !matches {
                let retained = std::mem::replace(&mut *actual, RegistrySessionSlot::Observed(session.clone()));
                *actual = RegistrySessionSlot::Unknown { retained: Box::new(retained), incoming: session };
                return;
            }
            *actual = RegistrySessionSlot::Observed(session.clone());
            drop(actual);
            if terminal && unmanaged {
                inner.multi_model_session.active_sessions.remove(&key);
            } else if key != observed_key {
                // Existing capacity is reused; there is no intervening await after removal.
                let row = inner.multi_model_session.active_sessions.remove(&key).expect("same locked entry");
                inner.multi_model_session.active_sessions.insert(observed_key, row);
            }
        } else if !terminal {
            inner.multi_model_session.active_sessions.insert(observed_key, RegistryModelSession::new(RegistrySessionSlot::Observed(session.clone())));
        }
        if let Some(job_id) = session.job_id {
            inner.session_id_by_job_id.insert(job_id, session.session_id.clone());
        }
        if let Some(parent) = session.parent_session_id.as_ref() {
            inner.children_by_parent.entry(parent.clone()).or_default().insert(session.session_id.clone());
        }
    }
    
    pub async fn register_session_worktree_allocation(
        &self,
        allocation: SessionWorktreeAllocation,
    ) {
        let mut inner = self.inner.write().await;
        inner.worktree_registry.put(allocation);
    }

    pub async fn get_session_worktree_path(&self, session_id: &str) -> Option<PathBuf> {
        let inner = self.inner.read().await;
        inner.worktree_registry.get(session_id).cloned()
    }

    pub async fn snapshot_worktree_registry(&self) -> SessionWorktreeRegistry {
        let inner = self.inner.read().await;
        inner.worktree_registry.clone()
    }

    pub async fn clear_session_worktree_allocation(
        &self,
        session_id: &str,
    ) -> Option<SessionWorktreeAllocation> {
        let mut inner = self.inner.write().await;
        inner.worktree_registry.remove(session_id)
    }

    async fn clear_session_worktree_allocation_if_expected(
        &self,
        expected: SessionWorktreeAllocation,
    ) -> Result<SessionWorktreeAllocation, OperatorChatAllocationMismatch> {
        let mut inner = self.inner.write().await;
        let current = inner.worktree_registry.get(&expected.session_id)
            .map(|path| SessionWorktreeAllocation::new(expected.session_id.clone(), path.clone()));
        if current.as_ref() != Some(&expected) {
            return Err(OperatorChatAllocationMismatch { expected, current });
        }
        inner.worktree_registry.remove(&expected.session_id)
            .ok_or(OperatorChatAllocationMismatch { expected, current: None })
    }

    pub async fn get_model_session(&self, state: &AppState, session_id: &str) -> Result<ModelSession, StorageError> {
        {
            let inner = self.inner.read().await;
            if let Some(row) = inner.multi_model_session.active_sessions.get(&RegistrySessionKey::Session(session_id.to_owned())) {
                if let Some(session) = row.observed().await { return Ok(session); }
            }
        }
        let session = state.storage.get_model_session(session_id).await?;
        self.upsert_session(session.clone()).await;
        Ok(session)
    }
    
    pub async fn get_model_session_by_job_id(&self, state: &AppState, job_id: Uuid) -> Result<ModelSession, StorageError> {
        {
            let inner = self.inner.read().await;
            if let Some(session_id) = inner.session_id_by_job_id.get(&job_id) {
                if let Some(row) = inner.multi_model_session.active_sessions.get(&RegistrySessionKey::Session(session_id.clone())) {
                    if let Some(session) = row.observed().await { return Ok(session); }
                }
            }
        }
        let session = state.storage.get_model_session_by_job_id(job_id).await?;
        self.upsert_session(session.clone()).await;
        Ok(session)
    }
    
    pub async fn try_acquire_rate_limit(
        &self,
        provider: &str,
        token_budget: u64,
    ) -> RateLimitOutcome {
        let mut inner = self.inner.write().await;
        inner.rate_limiter.try_acquire(provider, token_budget)
    }

    pub async fn refund_rate_limit(&self, reservation: RateLimitReservation) {
        let mut inner = self.inner.write().await;
        inner.rate_limiter.refund(
            &reservation.provider,
            reservation.requests,
            reservation.tokens,
        );
    }
}

#[derive(Debug, Clone)]
pub struct RateLimitReservation {
    provider: String,
    requests: u32,
    tokens: u64,
}

#[derive(Debug, Clone)]
pub enum RateLimitOutcome {
    Unlimited,
    Allowed(RateLimitReservation),
    Denied { reason: String, backoff_ms: u64 },
}

#[derive(Debug)]
struct ProviderRateLimiter {
    rpm: Option<u32>,
    tpm: Option<u32>,
    providers: HashMap<String, ProviderBuckets>,
}

#[derive(Debug)]
struct ProviderBuckets {
    requests: Option<TokenBucket>,
    tokens: Option<TokenBucket>,
}

impl ProviderRateLimiter {
    fn new(rpm: Option<u32>, tpm: Option<u32>) -> Self {
        Self {
            rpm,
            tpm,
            providers: HashMap::new(),
        }
    }

    fn update_limits(&mut self, rpm: Option<u32>, tpm: Option<u32>) {
        if self.rpm != rpm || self.tpm != tpm {
            // Changing limits mid-run resets bucket state deterministically.
            self.rpm = rpm;
            self.tpm = tpm;
            self.providers.clear();
        }
    }

    fn buckets_for_mut(&mut self, provider: &str, now: Instant) -> &mut ProviderBuckets {
        self.providers
            .entry(provider.to_string())
            .or_insert_with(|| ProviderBuckets {
                requests: self.rpm.map(|rpm| TokenBucket::new(rpm as f64, now)),
                tokens: self.tpm.map(|tpm| TokenBucket::new(tpm as f64, now)),
            })
    }

    fn try_acquire(&mut self, provider: &str, token_budget: u64) -> RateLimitOutcome {
        if self.rpm.is_none() && self.tpm.is_none() {
            return RateLimitOutcome::Unlimited;
        }

        let now = Instant::now();
        let buckets = self.buckets_for_mut(provider, now);

        // Refill buckets before checking.
        if let Some(bucket) = buckets.requests.as_mut() {
            bucket.refill(now);
        }
        if let Some(bucket) = buckets.tokens.as_mut() {
            // Allow large token budgets to accumulate over multiple minutes by expanding capacity.
            bucket.ensure_capacity(token_budget as f64);
            bucket.refill(now);
        }

        let mut backoff_ms = 0_u64;
        let mut reason = None::<String>;

        if let Some(bucket) = buckets.requests.as_mut() {
            if bucket.available < 1.0 {
                backoff_ms = backoff_ms.max(bucket.time_until(1.0));
                reason = Some("rate_limit_requests_per_minute_queued".to_string());
            }
        }

        if let Some(bucket) = buckets.tokens.as_mut() {
            let required = token_budget.max(0) as f64;
            if required > 0.0 && bucket.available < required {
                backoff_ms = backoff_ms.max(bucket.time_until(required));
                reason = Some("rate_limit_tokens_per_minute_queued".to_string());
            }
        }

        if let Some(reason) = reason {
            return RateLimitOutcome::Denied { reason, backoff_ms };
        }

        // Consume after we've confirmed both dimensions allow the dispatch.
        if let Some(bucket) = buckets.requests.as_mut() {
            bucket.take(1.0);
        }
        if let Some(bucket) = buckets.tokens.as_mut() {
            let required = token_budget.max(0) as f64;
            if required > 0.0 {
                bucket.take(required);
            }
        }

        RateLimitOutcome::Allowed(RateLimitReservation {
            provider: provider.to_string(),
            requests: 1,
            tokens: token_budget,
        })
    }

    fn refund(&mut self, provider: &str, requests: u32, tokens: u64) {
        let now = Instant::now();
        let Some(buckets) = self.providers.get_mut(provider) else {
            return;
        };

        if let Some(bucket) = buckets.requests.as_mut() {
            bucket.refill(now);
            bucket.available = (bucket.available + requests as f64).min(bucket.capacity);
        }
        if let Some(bucket) = buckets.tokens.as_mut() {
            bucket.refill(now);
            bucket.ensure_capacity(tokens as f64);
            bucket.available = (bucket.available + tokens as f64).min(bucket.capacity);
        }
    }
}

#[derive(Debug)]
struct TokenBucket {
    capacity: f64,
    refill_per_ms: f64,
    available: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(per_minute: f64, now: Instant) -> Self {
        // Refill continuously; 60_000ms window.
        let capacity = per_minute.max(0.0);
        let refill_per_ms = capacity / 60_000.0;
        Self {
            capacity,
            refill_per_ms,
            available: capacity,
            last_refill: now,
        }
    }

    fn ensure_capacity(&mut self, minimum_capacity: f64) {
        if minimum_capacity > self.capacity {
            self.capacity = minimum_capacity;
            // Keep refill rate based on configured per-minute limits (not minimum_capacity).
            // If refill_per_ms is zero (should only happen when limit is zero/None), leave as-is.
        }
    }

    fn refill(&mut self, now: Instant) {
        if self.refill_per_ms <= 0.0 {
            self.last_refill = now;
            return;
        }

        let elapsed = now.saturating_duration_since(self.last_refill);
        let add = elapsed.as_millis() as f64 * self.refill_per_ms;
        self.available = (self.available + add).min(self.capacity);
        self.last_refill = now;
    }

    fn time_until(&self, required: f64) -> u64 {
        if self.refill_per_ms <= 0.0 {
            return u64::MAX / 2;
        }
        let missing = (required - self.available).max(0.0);
        if missing <= 0.0 {
            return 0;
        }
        ((missing / self.refill_per_ms).ceil() as u64).max(1)
    }

    fn take(&mut self, amount: f64) {
        self.available = (self.available - amount).max(0.0);
    }
}

#[derive(Debug, Clone)]
struct SessionMessageInput {
    message_id: Option<String>,
    role: SessionMessageRole,
    content_hash: String,
    content_artifact_id: String,
    source_session_id: Option<String>,
    source_role: Option<SessionMessageRole>,
    source_trusted: Option<bool>,
    token_count: Option<i64>,
    redacted: bool,
    tool_call_id: Option<String>,
    attachments: Vec<String>,
}

#[derive(Debug, Clone)]
struct ModelRunMetadata {
    session_id: String,
    parent_session_id: Option<String>,
    spawn_depth: i32,
    lane: SessionSchedulerLane,
    priority: i32,
    concurrency_group: Option<String>,
    cancellation_token: Option<String>,
    timeout_ms: i64,
    max_tokens_budget: Option<i64>,
    estimated_cost_usd: Option<f64>,
    max_retries: i32,
    retry_backoff: String,
    prompt: String,
    model_id: String,
    backend: String,
    parameter_class: String,
    role: String,
    wp_id: Option<String>,
    mt_id: Option<String>,
    work_profile_id: Option<String>,
    execution_mode: String,
    memory_policy: String,
    consent_receipt_id: Option<String>,
    capability_grants: Vec<String>,
    capability_token_ids: Option<Vec<String>>,
    session_messages: Vec<SessionMessageInput>,
    simulate_duration_ms: u64,
}

pub fn enable_startup_recovery_gate() {
    STARTUP_RECOVERY_GATE.enabled.store(true, Ordering::Release);
    STARTUP_RECOVERY_GATE
        .status
        .store(STARTUP_GATE_IN_PROGRESS, Ordering::Release);
    if let Ok(mut guard) = STARTUP_RECOVERY_GATE.failure_reason.lock() {
        *guard = None;
    }
}

pub fn mark_startup_recovery_complete() {
    if !STARTUP_RECOVERY_GATE.enabled.load(Ordering::Acquire) {
        return;
    }
    STARTUP_RECOVERY_GATE
        .status
        .store(STARTUP_GATE_COMPLETE, Ordering::Release);
    STARTUP_RECOVERY_GATE.notify.notify_waiters();
}

pub fn mark_startup_recovery_failed(reason: String) {
    if !STARTUP_RECOVERY_GATE.enabled.load(Ordering::Acquire) {
        return;
    }
    if let Ok(mut guard) = STARTUP_RECOVERY_GATE.failure_reason.lock() {
        *guard = Some(reason);
    }
    STARTUP_RECOVERY_GATE
        .status
        .store(STARTUP_GATE_FAILED, Ordering::Release);
    STARTUP_RECOVERY_GATE.notify.notify_waiters();
}

pub async fn wait_for_startup_recovery() -> Result<(), StartupRecoveryError> {
    if !STARTUP_RECOVERY_GATE.enabled.load(Ordering::Acquire) {
        return Ok(());
    }

    loop {
        let notified = STARTUP_RECOVERY_GATE.notify.notified();
        match STARTUP_RECOVERY_GATE.status.load(Ordering::Acquire) {
            STARTUP_GATE_COMPLETE => return Ok(()),
            STARTUP_GATE_FAILED => {
                let reason = STARTUP_RECOVERY_GATE
                    .failure_reason
                    .lock()
                    .ok()
                    .and_then(|guard| guard.as_ref().cloned())
                    .unwrap_or_else(|| "unknown".to_string());
                return Err(StartupRecoveryError::Failed { reason });
            }
            _ => {}
        }
        notified.await;
    }
}

fn parse_inputs(raw: Option<&serde_json::Value>) -> serde_json::Value {
    raw.map_or_else(|| json!({}), serde_json::Value::clone)
}

fn derive_trace_id(job: &AiJob, workflow_id: Option<&str>) -> Uuid {
    if let Some(wf) = workflow_id {
        if let Ok(id) = Uuid::parse_str(wf) {
            return id;
        }
    }

    job.job_id
}

fn model_run_inputs(job: &AiJob) -> Option<&serde_json::Map<String, Value>> {
    job.job_inputs.as_ref()?.as_object()
}

fn string_opt(map: Option<&serde_json::Map<String, Value>>, key: &str) -> Option<String> {
    map.and_then(|m| m.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn int_opt(map: Option<&serde_json::Map<String, Value>>, key: &str) -> Option<i64> {
    map.and_then(|m| m.get(key)).and_then(Value::as_i64)
}

fn u64_opt(map: Option<&serde_json::Map<String, Value>>, key: &str) -> Option<u64> {
    map.and_then(|m| m.get(key)).and_then(Value::as_u64)
}

fn f64_opt(map: Option<&serde_json::Map<String, Value>>, key: &str) -> Option<f64> {
    map.and_then(|m| m.get(key)).and_then(Value::as_f64)
}

fn string_vec_opt(map: Option<&serde_json::Map<String, Value>>, key: &str) -> Option<Vec<String>> {
    let raw = map?.get(key)?.as_array()?;
    let mut out = Vec::new();
    for item in raw {
        let Some(value) = item.as_str() else {
            return None;
        };
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return None;
        }
        out.push(trimmed.to_string());
    }
    Some(out)
}

fn native_workspace_model_launch_contract_touched(
    inputs: Option<&serde_json::Map<String, Value>>,
) -> bool {
    inputs.is_some_and(|inputs| {
        inputs.contains_key("launch_surface") || inputs.contains_key("launch_mode")
    })
}

fn required_native_workspace_model_launch_input(
    inputs: Option<&serde_json::Map<String, Value>>,
    key: &str,
) -> Result<String, WorkflowError> {
    string_opt(inputs, key).ok_or_else(|| {
        WorkflowError::Terminal(format!(
            "native workspace model_session model_run requires explicit {key}"
        ))
    })
}

fn validate_native_workspace_model_launch_contract(
    inputs: Option<&serde_json::Map<String, Value>>,
) -> Result<(), WorkflowError> {
    if !native_workspace_model_launch_contract_touched(inputs) {
        return Ok(());
    }

    let launch_surface = required_native_workspace_model_launch_input(inputs, "launch_surface")?;
    if launch_surface != "handshake_native" {
        return Err(WorkflowError::Terminal(
            "native workspace model_session model_run requires launch_surface=handshake_native"
                .to_string(),
        ));
    }
    let launch_mode = required_native_workspace_model_launch_input(inputs, "launch_mode")?;
    if launch_mode != "workspace_model_session" {
        return Err(WorkflowError::Terminal(
            "native workspace model_session model_run requires launch_mode=workspace_model_session"
                .to_string(),
        ));
    }

    required_native_workspace_model_launch_input(inputs, "session_id")?;
    let workspace_folder =
        required_native_workspace_model_launch_input(inputs, "workspace_folder")?;
    let working_dir = required_native_workspace_model_launch_input(inputs, "working_dir")?;
    if workspace_folder != working_dir {
        return Err(WorkflowError::Terminal(
            "native workspace model_session model_run requires working_dir to match workspace_folder"
                .to_string(),
        ));
    }
    required_native_workspace_model_launch_input(inputs, "wrapper")?;
    let model_provider = required_native_workspace_model_launch_input(inputs, "model_provider")?;
    required_native_workspace_model_launch_input(inputs, "model_id")?;
    let backend = required_native_workspace_model_launch_input(inputs, "backend")?;
    if !model_provider.eq_ignore_ascii_case(&backend) {
        return Err(WorkflowError::Terminal(
            "native workspace model_session model_run requires model_provider to match backend"
                .to_string(),
        ));
    }

    Ok(())
}

fn parse_session_message_inputs(job: &AiJob) -> Result<Vec<SessionMessageInput>, WorkflowError> {
    let Some(inputs) = model_run_inputs(job) else {
        return Ok(Vec::new());
    };
    let Some(raw_messages) = inputs.get("session_messages") else {
        return Ok(Vec::new());
    };
    let raw_messages = raw_messages.as_array().ok_or_else(|| {
        WorkflowError::Terminal("model_run session_messages must be an array".to_string())
    })?;

    let mut out = Vec::new();
    for entry in raw_messages {
        let map = entry.as_object().ok_or_else(|| {
            WorkflowError::Terminal(
                "model_run session_messages entries must be objects".to_string(),
            )
        })?;
        if map.contains_key("content") || map.contains_key("text") {
            return Err(WorkflowError::Terminal(
                "model_run session_messages must be artifact-first (no inline content/text)"
                    .to_string(),
            ));
        }

        let role_raw = map
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                WorkflowError::Terminal(
                    "model_run session_messages.role must be a non-empty string".to_string(),
                )
            })?;
        let role = SessionMessageRole::try_from(role_raw)
            .map_err(|_| WorkflowError::Terminal("invalid session message role".to_string()))?;

        let content_hash = map
            .get("content_hash")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                WorkflowError::Terminal(
                    "model_run session_messages.content_hash must be a non-empty string"
                        .to_string(),
                )
            })?
            .to_string();
        if content_hash.len() != 64 || !content_hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(WorkflowError::Terminal(
                "model_run session_messages.content_hash must be a 64-char hex string".to_string(),
            ));
        }
        let content_artifact_id = map
            .get("content_artifact_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                WorkflowError::Terminal(
                    "model_run session_messages.content_artifact_id must be a non-empty string"
                        .to_string(),
                )
            })?
            .to_string();
        let message_id = map
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string);

        let token_count = match map.get("token_count") {
            None | Some(Value::Null) => None,
            Some(Value::Number(num)) => num.as_i64(),
            _ => {
                return Err(WorkflowError::Terminal(
                    "model_run session_messages.token_count must be an integer or null".to_string(),
                ));
            }
        };

        let redacted = match map.get("redacted") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            _ => {
                return Err(WorkflowError::Terminal(
                    "model_run session_messages.redacted must be a boolean".to_string(),
                ));
            }
        };

        let tool_call_id = match map.get("tool_call_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(WorkflowError::Terminal(
                        "model_run session_messages.tool_call_id must be a non-empty string or null"
                            .to_string(),
                    ));
                }
                Some(trimmed.to_string())
            }
            _ => {
                return Err(WorkflowError::Terminal(
                    "model_run session_messages.tool_call_id must be a string or null".to_string(),
                ));
            }
        };

        let attachments = match map.get("attachments") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(values)) => {
                let mut out = Vec::new();
                for entry in values {
                    let Some(value) = entry.as_str() else {
                        return Err(WorkflowError::Terminal(
                            "model_run session_messages.attachments must be an array of strings"
                                .to_string(),
                        ));
                    };
                    let trimmed = value.trim();
                    if trimmed.is_empty() {
                        return Err(WorkflowError::Terminal(
                            "model_run session_messages.attachments entries must be non-empty strings"
                                .to_string(),
                        ));
                    }
                    out.push(trimmed.to_string());
                }
                out
            }
            _ => {
                return Err(WorkflowError::Terminal(
                    "model_run session_messages.attachments must be an array of strings"
                        .to_string(),
                ));
            }
        };

        let source_session_id = map
            .get("source_session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string);

        let source_role = map
            .get("source_role")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|raw| {
                SessionMessageRole::try_from(raw).map_err(|_| {
                    WorkflowError::Terminal("invalid session message source_role".to_string())
                })
            })
            .transpose()?;

        let source_trusted = match map
            .get("source_trusted")
            .or_else(|| map.get("trusted_source"))
        {
            None | Some(Value::Null) => None,
            Some(Value::Bool(value)) => Some(*value),
            _ => {
                return Err(WorkflowError::Terminal(
                    "model_run session_messages.source_trusted must be a boolean".to_string(),
                ));
            }
        };

        let has_provenance =
            source_session_id.is_some() || source_role.is_some() || source_trusted.is_some();
        if has_provenance
            && (source_session_id.is_none() || source_role.is_none() || source_trusted.is_none())
        {
            return Err(WorkflowError::Terminal(
                "cross-session routed session_messages must include source_session_id, source_role, and source_trusted"
                    .to_string(),
            ));
        }

        out.push(SessionMessageInput {
            message_id,
            role,
            content_hash,
            content_artifact_id,
            source_session_id,
            source_role,
            source_trusted,
            token_count,
            redacted,
            tool_call_id,
            attachments,
        });
    }

    Ok(out)
}

fn parse_model_run_metadata(job: &AiJob) -> Result<ModelRunMetadata, WorkflowError> {
    let inputs = model_run_inputs(job);
    validate_native_workspace_model_launch_contract(inputs)?;
    let lane_raw = string_opt(inputs, "lane").unwrap_or_else(|| "PRIMARY".to_string());
    let lane = SessionSchedulerLane::try_from(lane_raw.as_str())?;
    let retry_backoff = string_opt(inputs, "retry_backoff")
        .unwrap_or_else(|| "exponential".to_string())
        .to_ascii_lowercase();
    if retry_backoff != "fixed" && retry_backoff != "exponential" {
        return Err(WorkflowError::Terminal(
            "invalid model_run retry_backoff; expected fixed|exponential".to_string(),
        ));
    }

    let model_id_default =
        string_opt(inputs, "model_id").unwrap_or_else(|| "default-model".to_string());
    let backend_default =
        string_opt(inputs, "backend").unwrap_or_else(|| "default-backend".to_string());
    let session_id = match string_opt(inputs, "session_id") {
        Some(session_id) => session_id,
        None => Uuid::now_v7().to_string(),
    };

    Ok(ModelRunMetadata {
        session_id,
        parent_session_id: string_opt(inputs, "parent_session_id"),
        spawn_depth: int_opt(inputs, "spawn_depth").unwrap_or(0) as i32,
        lane,
        priority: int_opt(inputs, "priority").unwrap_or(50) as i32,
        concurrency_group: string_opt(inputs, "concurrency_group"),
        cancellation_token: string_opt(inputs, "cancellation_token"),
        timeout_ms: int_opt(inputs, "timeout_ms").unwrap_or(120_000),
        max_tokens_budget: int_opt(inputs, "max_tokens_budget"),
        estimated_cost_usd: f64_opt(inputs, "estimated_cost_usd"),
        max_retries: int_opt(inputs, "max_retries").unwrap_or(3) as i32,
        retry_backoff,
        prompt: string_opt(inputs, "prompt").unwrap_or_default(),
        model_id: model_id_default,
        backend: backend_default,
        parameter_class: string_opt(inputs, "parameter_class")
            .unwrap_or_else(|| "default".to_string()),
        role: string_opt(inputs, "role").unwrap_or_else(|| "assistant".to_string()),
        wp_id: string_opt(inputs, "wp_id"),
        mt_id: string_opt(inputs, "mt_id"),
        work_profile_id: string_opt(inputs, "work_profile_id"),
        execution_mode: string_opt(inputs, "execution_mode")
            .unwrap_or_else(|| "STANDARD".to_string()),
        memory_policy: string_opt(inputs, "memory_policy")
            .unwrap_or_else(|| "EPHEMERAL".to_string()),
        consent_receipt_id: string_opt(inputs, "consent_receipt_id"),
        capability_grants: string_vec_opt(inputs, "capability_grants").unwrap_or_default(),
        capability_token_ids: string_vec_opt(inputs, "capability_token_ids"),
        session_messages: parse_session_message_inputs(job)?,
        simulate_duration_ms: u64_opt(inputs, "simulate_duration_ms").unwrap_or(0),
    })
}

async fn execute_locus_sync_task_board(
    state: &AppState,
    db: &(impl StructuredCollaborationStore + StorageCapabilityStore + ?Sized),
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
    params: locus::LocusSyncTaskBoardParams,
) -> Result<Value, WorkflowError> {
    fn task_board_status_db(status: locus::TaskBoardStatus) -> &'static str {
        match status {
            locus::TaskBoardStatus::Unknown => "STUB",
            locus::TaskBoardStatus::Ready => "READY",
            locus::TaskBoardStatus::InProgress => "IN_PROGRESS",
            locus::TaskBoardStatus::Blocked => "BLOCKED",
            locus::TaskBoardStatus::Gated => "GATED",
            locus::TaskBoardStatus::Done => "DONE",
            locus::TaskBoardStatus::Cancelled => "CANCELLED",
        }
    }

    fn work_packet_status_db(status: locus::TaskBoardStatus) -> &'static str {
        match status {
            locus::TaskBoardStatus::Unknown => "stub",
            locus::TaskBoardStatus::Ready => "ready",
            locus::TaskBoardStatus::InProgress => "in_progress",
            locus::TaskBoardStatus::Blocked => "blocked",
            locus::TaskBoardStatus::Gated => "gated",
            locus::TaskBoardStatus::Done => "done",
            locus::TaskBoardStatus::Cancelled => "cancelled",
        }
    }

    fn parse_task_board_status_db(value: &str) -> locus::TaskBoardStatus {
        match value.trim() {
            "READY" => locus::TaskBoardStatus::Ready,
            "IN_PROGRESS" => locus::TaskBoardStatus::InProgress,
            "BLOCKED" => locus::TaskBoardStatus::Blocked,
            "GATED" => locus::TaskBoardStatus::Gated,
            "DONE" => locus::TaskBoardStatus::Done,
            "CANCELLED" => locus::TaskBoardStatus::Cancelled,
            _ => locus::TaskBoardStatus::Unknown,
        }
    }

    fn default_task_board_token(status: locus::TaskBoardStatus) -> &'static str {
        match status {
            locus::TaskBoardStatus::Unknown => "STUB",
            locus::TaskBoardStatus::Ready => "READY_FOR_DEV",
            locus::TaskBoardStatus::InProgress => "IN_PROGRESS",
            locus::TaskBoardStatus::Blocked => "BLOCKED",
            locus::TaskBoardStatus::Gated => "GATED",
            locus::TaskBoardStatus::Done => "VALIDATED",
            locus::TaskBoardStatus::Cancelled => "SUPERSEDED",
        }
    }

    ensure_structured_collaboration_artifact_support(db)?;

    let runtime_governance_paths = RuntimeGovernancePaths::resolve().map_err(|e| {
        WorkflowError::Terminal(format!("failed to resolve runtime governance paths: {e}"))
    })?;
    let workspace_root = runtime_governance_paths.workspace_root().to_path_buf();
    let task_board_path = runtime_governance_paths.task_board_path();
    let dry_run = params.dry_run.unwrap_or(false);
    let sync_target = runtime_governance_paths.task_board_display();
    // WAIVER [CX-573E]: Instant::now() for observability (sync duration metrics).
    let sync_started_at = std::time::Instant::now();

    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::LocusSyncStarted,
            FlightRecorderActor::Agent,
            trace_id,
            locus_event_payload(
                job,
                workflow_run_id,
                trace_id,
                &job.protocol_id,
                "FR-EVT-SYNC-001",
                "sync_started",
                json!({
                    "sync_target": sync_target.as_str(),
                    "dry_run": dry_run,
                }),
            ),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string()),
    )
    .await?;

    let result: Result<
        (
            Value,
            bool,
            Vec<locus::task_board::TaskBoardEntry>,
            u64,
            u64,
            u64,
            u32,
            Vec<(
                String,
                locus::TaskBoardStatus,
                locus::TaskBoardStatus,
                String,
            )>,
            Vec<String>,
        ),
        WorkflowError,
    > = async {
        let task_board = fs::read_to_string(&task_board_path).map_err(|e| {
            WorkflowError::Terminal(format!(
                "failed to read Task Board {}: {e}",
                task_board_path.display()
            ))
        })?;

        let parsed = locus::task_board::parse_task_board(&task_board);

        let statuses = [
            locus::TaskBoardStatus::Unknown,
            locus::TaskBoardStatus::Ready,
            locus::TaskBoardStatus::InProgress,
            locus::TaskBoardStatus::Blocked,
            locus::TaskBoardStatus::Gated,
            locus::TaskBoardStatus::Done,
            locus::TaskBoardStatus::Cancelled,
        ];

        let mut unknown_wp_ids: Vec<String> = Vec::new();
        let mut applied_updates = 0u32;
        let mut before_map: std::collections::BTreeMap<String, (locus::TaskBoardStatus, String)> =
            std::collections::BTreeMap::new();

        for status in statuses {
            for entry in parsed.entries_for_status(status) {
                before_map.insert(entry.wp_id.clone(), (entry.status, entry.token.clone()));

                let row = db
                    .locus_task_board_get_status_and_metadata(&entry.wp_id)
                    .await?;

                let Some((expected_version, db_task_board_status, metadata_raw)) = row else {
                    unknown_wp_ids.push(entry.wp_id.clone());
                    record_event_safely(
                        state,
                        FlightRecorderEvent::new(
                            FlightRecorderEventType::Diagnostic,
                            FlightRecorderActor::Agent,
                            trace_id,
                            json!({
                                "diagnostic_id": "HSK-LOCUS-TB-UNKNOWN-WP",
                                "wp_id": entry.wp_id.as_str(),
                                "token": entry.token.as_str(),
                                "task_board_status": task_board_status_db(entry.status),
                                "protocol_id": job.protocol_id.as_str(),
                            }),
                        )
                        .with_job_id(job.job_id.to_string())
                        .with_workflow_id(workflow_run_id.to_string()),
                    )
                    .await;
                    continue;
                };

                let prev_status = parse_task_board_status_db(&db_task_board_status);
                let status_changed = prev_status != entry.status;

                let mut metadata: Value =
                    serde_json::from_str(&metadata_raw).unwrap_or_else(|_| json!({}));
                if !metadata.is_object() {
                    metadata = json!({});
                }
                let prev_token = metadata
                    .get("task_board_token")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let token_changed = prev_token != entry.token.as_str();
                if token_changed {
                    metadata["task_board_token"] = Value::String(entry.token.clone());
                }

                if (status_changed || token_changed) && !dry_run {
                    let now = Utc::now().to_rfc3339();
                    let metadata = serde_json::to_string(&metadata)
                        .map_err(crate::storage::StorageError::from)?;
                    db.locus_task_board_update_work_packet(
                        expected_version,
                        work_packet_status_db(entry.status),
                        task_board_status_db(entry.status),
                        &now,
                        &metadata,
                        &entry.wp_id,
                    )
                    .await?;

                    applied_updates += 1;
                } else if status_changed && dry_run {
                    // In dry-run we still persist token into metadata for deterministic rewrite.
                    // (No DB writes happen in dry-run.)
                }
            }
        }

        let mut canonical = locus::task_board::TaskBoardSections::default();
        let mut after_map: std::collections::BTreeMap<String, (locus::TaskBoardStatus, String)> =
            std::collections::BTreeMap::new();

        let rows = db.locus_task_board_list_rows().await?;

        for (wp_id, task_board_status, metadata_raw) in rows {
            let status = parse_task_board_status_db(&task_board_status);
            let token = match serde_json::from_str::<Value>(&metadata_raw) {
                Ok(val) => val
                    .get("task_board_token")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| default_task_board_token(status).to_string()),
                Err(_) => default_task_board_token(status).to_string(),
            };
            after_map.insert(wp_id.clone(), (status, token.clone()));
            canonical
                .entries_for_status_mut(status)
                .push(locus::task_board::TaskBoardEntry {
                    wp_id,
                    token,
                    status,
                });
        }

        let mut entries_added: Vec<locus::task_board::TaskBoardEntry> = Vec::new();
        for (wp_id, (status, token)) in after_map.iter() {
            if !before_map.contains_key(wp_id) {
                entries_added.push(locus::task_board::TaskBoardEntry {
                    wp_id: wp_id.clone(),
                    token: token.clone(),
                    status: *status,
                });
            }
        }

        let entries_added_count = entries_added.len() as u64;
        let entries_removed_count = before_map
            .keys()
            .filter(|wp_id| !after_map.contains_key(*wp_id))
            .count() as u64;

        let mut status_change_entries: Vec<(
            String,
            locus::TaskBoardStatus,
            locus::TaskBoardStatus,
            String,
        )> = Vec::new();
        for (wp_id, (before_status, _before_token)) in before_map.iter() {
            let Some((after_status, after_token)) = after_map.get(wp_id) else {
                continue;
            };
            if before_status != after_status {
                status_change_entries.push((
                    wp_id.clone(),
                    *before_status,
                    *after_status,
                    after_token.clone(),
                ));
            }
        }
        let status_changes = status_change_entries.len() as u64;

        let rewritten = locus::task_board::rewrite_task_board(&task_board, &canonical);
        let would_write = rewritten != task_board;
        if would_write && !dry_run {
            write_bytes_atomic(&workspace_root, &task_board_path, rewritten.as_bytes())?;
        }

        unknown_wp_ids.sort();
        unknown_wp_ids.dedup();

        let task_board_written = would_write && !dry_run;
        let output = json!({
            "dry_run": dry_run,
            "applied_updates": applied_updates,
            "unknown_wp_ids": unknown_wp_ids,
            "task_board_written": task_board_written,
            "entries_added": entries_added_count,
            "entries_removed": entries_removed_count,
            "status_changes": status_changes,
        });

        Ok((
            output,
            task_board_written,
            entries_added,
            entries_added_count,
            entries_removed_count,
            status_changes,
            applied_updates,
            status_change_entries,
            unknown_wp_ids,
        ))
    }
    .await;

    match result {
        Ok((
            output,
            task_board_written,
            entries_added,
            entries_added_count,
            entries_removed_count,
            status_changes,
            applied_updates,
            status_change_entries,
            unknown_wp_ids,
        )) => {
            let mut output = output;
            for (wp_id, from_status, to_status, token) in &status_change_entries {
                record_event_required(
                    state,
                    FlightRecorderEvent::new(
                        FlightRecorderEventType::LocusTaskBoardStatusChanged,
                        FlightRecorderActor::Agent,
                        trace_id,
                        locus_event_payload(
                            job,
                            workflow_run_id,
                            trace_id,
                            &job.protocol_id,
                            "FR-EVT-TB-003",
                            "task_board_status_changed",
                            json!({
                                "wp_id": wp_id.as_str(),
                                "from_status": task_board_status_db(*from_status),
                                "to_status": task_board_status_db(*to_status),
                                "token": token.as_str(),
                            }),
                        ),
                    )
                    .with_job_id(job.job_id.to_string())
                    .with_workflow_id(workflow_run_id.to_string()),
                )
                .await?;
            }

            for entry in &entries_added {
                record_event_required(
                    state,
                    FlightRecorderEvent::new(
                        FlightRecorderEventType::LocusTaskBoardEntryAdded,
                        FlightRecorderActor::Agent,
                        trace_id,
                        locus_event_payload(
                            job,
                            workflow_run_id,
                            trace_id,
                            &job.protocol_id,
                            "FR-EVT-TB-001",
                            "task_board_entry_added",
                            json!({
                                "wp_id": entry.wp_id.as_str(),
                                "task_board_status": task_board_status_db(entry.status),
                                "token": entry.token.as_str(),
                            }),
                        ),
                    )
                    .with_job_id(job.job_id.to_string())
                    .with_workflow_id(workflow_run_id.to_string()),
                )
                .await?;
            }

            record_event_required(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::LocusTaskBoardSynced,
                    FlightRecorderActor::Agent,
                    trace_id,
                    locus_event_payload(
                        job,
                        workflow_run_id,
                        trace_id,
                        &job.protocol_id,
                        "FR-EVT-TB-002",
                        "task_board_synced",
                        json!({
                            "dry_run": dry_run,
                            "applied_updates": applied_updates,
                            "unknown_wp_ids": unknown_wp_ids,
                            "task_board_written": task_board_written,
                            "entries_added": entries_added_count,
                            "entries_removed": entries_removed_count,
                            "status_changes": status_changes,
                        }),
                    ),
                )
                .with_job_id(job.job_id.to_string())
                .with_workflow_id(workflow_run_id.to_string()),
            )
            .await?;

            let duration_ms = sync_started_at.elapsed().as_millis() as u64;
            record_event_required(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::LocusSyncCompleted,
                    FlightRecorderActor::Agent,
                    trace_id,
                    locus_event_payload(
                        job,
                        workflow_run_id,
                        trace_id,
                        &job.protocol_id,
                        "FR-EVT-SYNC-002",
                        "sync_completed",
                        json!({
                            "sync_target": sync_target.as_str(),
                            "duration_ms": duration_ms,
                        }),
                    ),
                )
                .with_job_id(job.job_id.to_string())
                .with_workflow_id(workflow_run_id.to_string()),
            )
            .await?;

            let mut work_packet_artifacts_written = 0u64;
            let mut structured_projection_written = false;
            let validation_result = if dry_run {
                locus::StructuredCollaborationValidationResult::success(
                    locus::StructuredCollaborationRecordFamily::TaskBoardIndex,
                )
            } else {
                ensure_structured_collab_artifacts_supported(db)?;
                for row in db.structured_collab_work_packet_rows().await? {
                    if let Some(work_packet) =
                        load_tracked_work_packet_for_artifacts(db, &row.wp_id).await?
                    {
                        emit_work_packet_artifacts(&runtime_governance_paths, &work_packet)?;
                        work_packet_artifacts_written =
                            work_packet_artifacts_written.saturating_add(1);
                    }
                }
                structured_projection_written = true;
                emit_task_board_projection_artifacts(db, &runtime_governance_paths).await?
            };
            if let Some(map) = output.as_object_mut() {
                map.insert(
                    "structured_projection_written".to_string(),
                    json!(structured_projection_written),
                );
                map.insert(
                    "work_packet_artifacts_written".to_string(),
                    json!(work_packet_artifacts_written),
                );
                map.insert("validation_result".to_string(), json!(validation_result));
            }

            Ok(output)
        }
        Err(err) => {
            record_event_safely(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::LocusSyncFailed,
                    FlightRecorderActor::Agent,
                    trace_id,
                    locus_event_payload(
                        job,
                        workflow_run_id,
                        trace_id,
                        &job.protocol_id,
                        "FR-EVT-SYNC-003",
                        "sync_failed",
                        json!({
                            "sync_target": sync_target.as_str(),
                            "error": err.to_string(),
                        }),
                    ),
                )
                .with_job_id(job.job_id.to_string())
                .with_workflow_id(workflow_run_id.to_string()),
            )
            .await;
            Err(err)
        }
    }
}

// ============================================================================
// Model Swap Protocol [§4.3.3.4.3-4.3.3.4.4]
// ============================================================================

const MODEL_SWAP_SCHEMA_VERSION_V0_4: &str = "hsk.model_swap@0.4";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelSwapRole {
    Frontend,
    Orchestrator,
    Worker,
    Validator,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelSwapPriority {
    Low,
    Normal,
    High,
    Critical,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelSwapStrategy {
    UnloadReload,
    KeepHotSwap,
    DiskOffload,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelSwapRequesterSubsystem {
    MtExecutor,
    Governance,
    Ui,
    Orchestrator,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelSwapRequesterV0_4 {
    pub subsystem: ModelSwapRequesterSubsystem,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub wp_id: Option<String>,
    #[serde(default)]
    pub mt_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelSwapRequestV0_4 {
    pub schema_version: String,
    pub request_id: String,

    pub current_model_id: String,
    pub target_model_id: String,

    pub role: ModelSwapRole,
    pub priority: ModelSwapPriority,
    pub reason: String,

    pub swap_strategy: ModelSwapStrategy,

    pub state_persist_refs: Vec<String>,
    pub state_hash: String,
    pub context_compile_ref: String,

    pub max_vram_mb: u64,
    pub max_ram_mb: u64,
    pub timeout_ms: u64,

    pub requester: ModelSwapRequesterV0_4,

    #[serde(default)]
    pub metadata: Option<BTreeMap<String, Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct PersistedModelSwapStateV0_4 {
    pub schema_version: String,
    pub request_id: String,
    pub current_model_id: String,
    pub target_model_id: String,
    pub role: ModelSwapRole,
    pub priority: ModelSwapPriority,
    pub reason: String,
    pub swap_strategy: ModelSwapStrategy,
    pub state_persist_refs: Vec<String>,
    pub context_compile_ref: String,
    pub max_vram_mb: u64,
    pub max_ram_mb: u64,
    pub timeout_ms: u64,
    pub requester: ModelSwapRequesterV0_4,
    #[serde(default)]
    pub metadata: Option<BTreeMap<String, Value>>,
}

#[derive(Debug, Clone)]
struct PendingModelSwapV0_4 {
    request: ModelSwapRequestV0_4,
    context_compile_rel: PathBuf,
}

/// Local model ids are new at every app start. A chain can name a model by its artifact_sha256
/// instead; that name becomes the id of this run here. Every other name stays as it is.
fn resolve_micro_task_model_names(
    catalog: Option<&crate::model_runtime::ModelCatalog>,
    chain: &mut [EscalationLevel],
) {
    let Some(catalog) = catalog else { return };
    for level in chain.iter_mut().filter(|level| !level.is_cloud) {
        if let Some(entry) = catalog.entry_for_stable_anchor(&level.model_id) {
            level.model_id = entry.model_id;
        }
    }
}

/// Why a micro task cannot use this model, or None. A loaded model needs no more memory than it
/// already has. The need of any other model is unknown, so it is refused and never guessed.
fn micro_task_model_refusal(
    catalog: Option<&crate::model_runtime::ModelCatalog>,
    model_id: &str,
    is_cloud: bool,
) -> Option<String> {
    if is_cloud {
        return Some(format!(
            "cloud_model_not_supported: a micro task cannot use the cloud model {model_id}"
        ));
    }
    match catalog.and_then(|catalog| catalog.entry(model_id)) {
        Some(entry) if entry.ready && entry.default_selectable => None,
        Some(entry) if entry.ready => Some(format!(
            "model_not_usable: {model_id} is loaded, but it does not write answers"
        )),
        _ => Some(format!(
            "model_not_loaded: {model_id} is not loaded in this run, so its memory need is unknown"
        )),
    }
}

fn model_swap_strategy_str(strategy: ModelSwapStrategy) -> &'static str {
    match strategy {
        ModelSwapStrategy::UnloadReload => "unload_reload",
        ModelSwapStrategy::KeepHotSwap => "keep_hot_swap",
        ModelSwapStrategy::DiskOffload => "disk_offload",
    }
}

async fn record_model_swap_event_v0_4(
    state: &AppState,
    event_type: FlightRecorderEventType,
    trace_id: Uuid,
    job_id: Uuid,
    workflow_run_id: Uuid,
    wp_id: &str,
    mt_id: &str,
    request: &ModelSwapRequestV0_4,
    payload_type: &'static str,
    outcome: Option<&'static str>,
    error_summary: Option<&str>,
) {
    let mut payload = serde_json::Map::new();
    payload.insert("type".to_string(), json!(payload_type));
    payload.insert("request_id".to_string(), json!(request.request_id.clone()));
    payload.insert(
        "current_model_id".to_string(),
        json!(request.current_model_id.clone()),
    );
    payload.insert(
        "target_model_id".to_string(),
        json!(request.target_model_id.clone()),
    );
    payload.insert("role".to_string(), json!("worker"));
    payload.insert("reason".to_string(), json!(request.reason.clone()));
    payload.insert(
        "swap_strategy".to_string(),
        json!(model_swap_strategy_str(request.swap_strategy)),
    );
    payload.insert("max_vram_mb".to_string(), json!(request.max_vram_mb));
    payload.insert("max_ram_mb".to_string(), json!(request.max_ram_mb));
    payload.insert("timeout_ms".to_string(), json!(request.timeout_ms));
    payload.insert(
        "state_persist_refs".to_string(),
        json!(request.state_persist_refs.clone()),
    );
    payload.insert("state_hash".to_string(), json!(request.state_hash.clone()));
    payload.insert(
        "context_compile_ref".to_string(),
        json!(request.context_compile_ref.clone()),
    );
    payload.insert("wp_id".to_string(), json!(wp_id));
    payload.insert("mt_id".to_string(), json!(mt_id));
    if let Some(outcome) = outcome {
        payload.insert("outcome".to_string(), json!(outcome));
    }
    if let Some(error_summary) = error_summary {
        payload.insert("error_summary".to_string(), json!(error_summary));
    }

    record_event_safely(
        state,
        FlightRecorderEvent::new(
            event_type,
            FlightRecorderActor::System,
            trace_id,
            Value::Object(payload),
        )
        .with_job_id(job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string()),
    )
    .await;
}

impl ModelSwapRequestV0_4 {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.schema_version != MODEL_SWAP_SCHEMA_VERSION_V0_4 {
            let msg = format!(
                "invalid model swap schema_version: expected={}, got={}",
                MODEL_SWAP_SCHEMA_VERSION_V0_4, self.schema_version
            );
            return Err(msg);
        }

        if !is_safe_id_string(self.request_id.as_str(), 256) {
            let msg = "invalid model swap field request_id: must be a safe id".to_string();
            return Err(msg);
        }

        for (field, value, max_len) in [
            ("current_model_id", self.current_model_id.as_str(), 256usize),
            ("target_model_id", self.target_model_id.as_str(), 256usize),
            (
                "context_compile_ref",
                self.context_compile_ref.as_str(),
                512usize,
            ),
        ] {
            if !is_bounded_token(value, max_len) {
                let msg = format!(
                    "invalid model swap field {field}: must be non-empty and <= {max_len} chars"
                );
                return Err(msg);
            }
        }

        if self.reason.trim().is_empty() {
            let msg = "invalid model swap field reason: must be non-empty".to_string();
            return Err(msg);
        }

        if self.state_persist_refs.is_empty() {
            let msg = "invalid model swap field state_persist_refs: must contain at least one ref"
                .to_string();
            return Err(msg);
        }
        for (idx, value) in self.state_persist_refs.iter().enumerate() {
            if !is_bounded_token(value, 512) {
                let msg = format!(
                    "invalid model swap field state_persist_refs[{idx}]: must be non-empty and <= 512 chars"
                );
                return Err(msg);
            }
        }

        if !is_sha256_hex_lowercase(self.state_hash.as_str()) {
            let msg = "invalid model swap field state_hash: expected 64-char lowercase sha256 hex"
                .to_string();
            return Err(msg);
        }

        Ok(())
    }
}

fn is_bounded_token(value: &str, max_len: usize) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > max_len {
        return false;
    }
    !trimmed.chars().any(|c| c.is_control())
}

fn is_safe_id_string(value: &str, max_len: usize) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > max_len {
        return false;
    }
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_sha256_hex_lowercase(value: &str) -> bool {
    let value = value.trim();
    value.len() == 64
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f'))
}

fn model_swap_state_ref_to_abs_path(
    repo_root: &Path,
    state_ref: &str,
) -> Result<PathBuf, WorkflowError> {
    let state_ref = state_ref.trim();
    if state_ref.is_empty() {
        return Err(WorkflowError::Terminal(
            "invalid model swap state ref: empty".to_string(),
        ));
    }

    let rel_path = if let Some(rest) = state_ref.strip_prefix("artifact:") {
        let mut parts = rest.splitn(2, ':');
        let _artifact_id = parts.next().unwrap_or_default();
        let Some(path) = parts.next() else {
            return Err(WorkflowError::Terminal(format!(
                "invalid model swap state ref: expected artifact:<uuid>:<path>, got={state_ref}"
            )));
        };
        path
    } else {
        state_ref
    };

    // Accept both "/data/..." and "data/..." forms.
    let rel_path = rel_path.strip_prefix('/').unwrap_or(rel_path);
    Ok(repo_root.join(rel_path))
}

fn compute_model_swap_state_hash_v0_4(
    repo_root: &Path,
    state_persist_refs: &[String],
) -> Result<String, WorkflowError> {
    if state_persist_refs.is_empty() {
        return Err(WorkflowError::Terminal(
            "invalid model swap state_persist_refs: must contain at least one ref".to_string(),
        ));
    }

    let mut ref_hashes: Vec<(String, String)> = Vec::with_capacity(state_persist_refs.len());
    for state_ref in state_persist_refs {
        let abs_path = model_swap_state_ref_to_abs_path(repo_root, state_ref)?;
        let bytes = fs::read(&abs_path).map_err(|e| {
            WorkflowError::Terminal(format!(
                "failed to read model swap state_persist_ref {} (resolved to {}): {e}",
                state_ref,
                abs_path.display()
            ))
        })?;
        ref_hashes.push((state_ref.clone(), sha256_hex(&bytes)));
    }

    ref_hashes.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut manifest = String::new();
    for (state_ref, file_hash) in ref_hashes {
        manifest.push_str(&state_ref);
        manifest.push('\n');
        manifest.push_str(&file_hash);
        manifest.push('\n');
    }

    Ok(sha256_hex(manifest.as_bytes()))
}

fn persist_model_swap_state_v0_4(
    repo_root: &Path,
    job_id: Uuid,
    request: &ModelSwapRequestV0_4,
) -> Result<(PathBuf, String), WorkflowError> {
    request
        .validate()
        .map_err(|e| WorkflowError::Terminal(format!("invalid model swap request: {e}")))?;

    let state = PersistedModelSwapStateV0_4 {
        schema_version: request.schema_version.clone(),
        request_id: request.request_id.clone(),
        current_model_id: request.current_model_id.clone(),
        target_model_id: request.target_model_id.clone(),
        role: request.role,
        priority: request.priority,
        reason: request.reason.clone(),
        swap_strategy: request.swap_strategy,
        state_persist_refs: request.state_persist_refs.clone(),
        context_compile_ref: request.context_compile_ref.clone(),
        max_vram_mb: request.max_vram_mb,
        max_ram_mb: request.max_ram_mb,
        timeout_ms: request.timeout_ms,
        requester: request.requester.clone(),
        metadata: request.metadata.clone(),
    };

    let job_dir_rel = micro_task_job_dir_rel(job_id);
    let swap_dir_rel = job_dir_rel.join("model_swap");
    let state_rel = swap_dir_rel.join(format!("swap_state_{}.json", request.request_id));
    let state_abs = repo_root.join(&state_rel);

    write_json_atomic(repo_root, &state_abs, &state)?;
    let state_hash = compute_model_swap_state_hash_v0_4(repo_root, &state.state_persist_refs)?;
    if !is_sha256_hex_lowercase(&state_hash) {
        return Err(WorkflowError::Terminal(format!(
            "model swap state_hash was not lowercase sha256 hex: {state_hash}"
        )));
    }

    Ok((state_abs, state_hash))
}

fn persist_model_swap_request_v0_4(
    repo_root: &Path,
    job_id: Uuid,
    request: &ModelSwapRequestV0_4,
) -> Result<PathBuf, WorkflowError> {
    request
        .validate()
        .map_err(|e| WorkflowError::Terminal(format!("invalid model swap request: {e}")))?;

    let job_dir_rel = micro_task_job_dir_rel(job_id);
    let swap_dir_rel = job_dir_rel.join("model_swap");
    let request_rel = swap_dir_rel.join(format!("request_{}.json", request.request_id));
    let request_abs = repo_root.join(&request_rel);
    write_json_atomic(repo_root, &request_abs, request)?;
    Ok(request_abs)
}

fn verify_model_swap_state_hash_v0_4(
    repo_root: &Path,
    abs_state_path: &Path,
    expected_hash: &str,
) -> Result<(), WorkflowError> {
    if !is_sha256_hex_lowercase(expected_hash) {
        return Err(WorkflowError::Terminal(
            "invalid expected model swap state_hash: expected 64-char lowercase sha256 hex"
                .to_string(),
        ));
    }

    let bytes = fs::read(abs_state_path).map_err(|e| {
        WorkflowError::Terminal(format!(
            "failed to read model swap state {}: {e}",
            abs_state_path.display()
        ))
    })?;
    let state: PersistedModelSwapStateV0_4 = serde_json::from_slice(&bytes).map_err(|e| {
        WorkflowError::Terminal(format!(
            "invalid model swap state JSON {}: {e}",
            abs_state_path.display()
        ))
    })?;
    let actual = compute_model_swap_state_hash_v0_4(repo_root, &state.state_persist_refs)?;
    if actual != expected_hash {
        return Err(WorkflowError::Terminal(format!(
            "model swap state_hash mismatch: expected={expected_hash}, actual={actual}"
        )));
    }

    Ok(())
}

async fn record_event_safely(state: &AppState, event: FlightRecorderEvent) {
    if let Err(err) = state.flight_recorder.record_event(event).await {
        tracing::warn!(
            target: "handshake_core::flight_recorder",
            error = %err,
            "failed to record flight recorder event"
        );
    }
}

async fn record_event_required(
    state: &AppState,
    event: FlightRecorderEvent,
) -> Result<(), WorkflowError> {
    state
        .flight_recorder
        .record_event(event)
        .await
        .map_err(|e| WorkflowError::Terminal(format!("flight recorder rejected event: {e}")))
}

fn locus_event_payload(
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
    protocol_id: &str,
    event_id: &'static str,
    event_name: &'static str,
    inner_payload: Value,
) -> Value {
    json!({
        "event_id": event_id,
        "event_name": event_name,
        "timestamp": Utc::now().to_rfc3339(),
        "trace_id": trace_id.to_string(),
        "job_id": job.job_id.to_string(),
        "workflow_run_id": workflow_run_id.to_string(),
        "protocol_id": protocol_id,
        "payload": inner_payload,
    })
}

fn derive_stub_packet_ref(active_packet_ref: &str, wp_id: &str) -> String {
    let active = active_packet_ref.trim();
    if let Some(stripped) = active.strip_prefix(".GOV/task_packets/") {
        return format!(".GOV/task_packets/stubs/{stripped}");
    }
    if active.contains("/work_packets/") && active.ends_with("/packet.json") {
        return format!(".handshake/gov/work_packets/stubs/{wp_id}/packet.json");
    }
    format!(".handshake/gov/work_packets/stubs/{wp_id}/packet.json")
}

async fn emit_gov_work_packet_activated_event(
    state: &AppState,
    runtime_paths: &RuntimeGovernancePaths,
    tracked_wp: &locus::TrackedWorkPacket,
) -> Result<(), WorkflowError> {
    let active_packet_ref = tracked_wp
        .governance
        .task_packet_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| runtime_paths.work_packet_packet_display(&tracked_wp.wp_id));
    let stub_packet_ref = derive_stub_packet_ref(&active_packet_ref, &tracked_wp.wp_id);
    let idempotency_key = canonical_json_sha256_hex(&json!({
        "base_wp_id": tracked_wp.wp_id.as_str(),
        "work_packet_id": tracked_wp.wp_id.as_str(),
        "stub_packet_ref": stub_packet_ref.as_str(),
        "active_packet_ref": active_packet_ref.as_str(),
    }));
    let payload = json!({
        "type": "gov_work_packet_activated",
        "event_id": "FR-EVT-GOV-WP-001",
        "spec_id": Value::Null,
        "base_wp_id": tracked_wp.wp_id.as_str(),
        "work_packet_id": tracked_wp.wp_id.as_str(),
        "stub_packet_ref": stub_packet_ref,
        "active_packet_ref": active_packet_ref,
        "traceability_registry_ref": runtime_paths.wp_traceability_registry_display(),
        "task_board_ref": runtime_paths.task_board_display(),
        "idempotency_key": idempotency_key,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::GovWorkPacketActivated,
            FlightRecorderActor::System,
            Uuid::now_v7(),
            payload,
        ),
    )
    .await
}

async fn emit_locus_operation_event(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
    op: &locus::LocusOperation,
    result: &Value,
) -> Result<(), WorkflowError> {
    fn gate_str(gate: locus::LocusGateKind) -> &'static str {
        match gate {
            locus::LocusGateKind::PreWork => "pre_work",
            locus::LocusGateKind::PostWork => "post_work",
        }
    }

    fn gate_status_str(status: locus::GateStatusKind) -> &'static str {
        match status {
            locus::GateStatusKind::Pending => "pending",
            locus::GateStatusKind::Pass => "pass",
            locus::GateStatusKind::Fail => "fail",
            locus::GateStatusKind::Skip => "skip",
        }
    }

    fn mt_outcome_str(outcome: locus::MicroTaskIterationOutcome) -> &'static str {
        match outcome {
            locus::MicroTaskIterationOutcome::Success => "SUCCESS",
            locus::MicroTaskIterationOutcome::Retry => "RETRY",
            locus::MicroTaskIterationOutcome::Escalate => "ESCALATE",
            locus::MicroTaskIterationOutcome::Blocked => "BLOCKED",
            locus::MicroTaskIterationOutcome::Skipped => "SKIPPED",
        }
    }

    fn dep_type_str(kind: locus::DependencyType) -> &'static str {
        match kind {
            locus::DependencyType::Blocks => "blocks",
            locus::DependencyType::BlockedBy => "blocked_by",
            locus::DependencyType::Related => "related",
            locus::DependencyType::ParentChild => "parent-child",
            locus::DependencyType::DiscoveredFrom => "discovered-from",
            locus::DependencyType::DuplicateOf => "duplicate-of",
            locus::DependencyType::DependsOn => "depends-on",
            locus::DependencyType::Implements => "implements",
            locus::DependencyType::Tests => "tests",
            locus::DependencyType::Documents => "documents",
        }
    }

    let mut inner = serde_json::Map::new();
    let (event_type, event_id, event_name) = match op {
        locus::LocusOperation::CreateWp(params) => {
            inner.insert("wp_id".to_string(), Value::String(params.wp_id.clone()));
            inner.insert("version".to_string(), json!(1));
            if let Some(status) = result.get("status").and_then(|v| v.as_str()) {
                inner.insert("status".to_string(), Value::String(status.to_string()));
            }
            if let Some(task_board_status) =
                result.get("task_board_status").and_then(|v| v.as_str())
            {
                inner.insert(
                    "task_board_status".to_string(),
                    Value::String(task_board_status.to_string()),
                );
            }
            inner.insert("title".to_string(), Value::String(params.title.clone()));
            (
                FlightRecorderEventType::LocusWorkPacketCreated,
                "FR-EVT-WP-001",
                "work_packet_created",
            )
        }
        locus::LocusOperation::UpdateWp(params) => {
            inner.insert("wp_id".to_string(), Value::String(params.wp_id.clone()));
            let updated_fields: Vec<Value> = params
                .updates
                .keys()
                .map(|k| Value::String(k.to_string()))
                .collect();
            inner.insert("updated_fields".to_string(), Value::Array(updated_fields));
            if let Some(updated_at) = result.get("updated_at").and_then(|v| v.as_str()) {
                inner.insert(
                    "updated_at".to_string(),
                    Value::String(updated_at.to_string()),
                );
            }
            if let Some(source) = &params.source {
                inner.insert("source".to_string(), Value::String(source.clone()));
            }
            (
                FlightRecorderEventType::LocusWorkPacketUpdated,
                "FR-EVT-WP-002",
                "work_packet_updated",
            )
        }
        locus::LocusOperation::GateWp(params) => {
            inner.insert("wp_id".to_string(), Value::String(params.wp_id.clone()));
            inner.insert(
                "gate".to_string(),
                Value::String(gate_str(params.gate).to_string()),
            );
            inner.insert(
                "gate_status".to_string(),
                Value::String(gate_status_str(params.result.status).to_string()),
            );
            if let Some(notes) = params
                .result
                .notes
                .as_ref()
                .filter(|s| !s.trim().is_empty())
            {
                inner.insert("notes".to_string(), Value::String(notes.to_string()));
            }
            (
                FlightRecorderEventType::LocusWorkPacketGated,
                "FR-EVT-WP-003",
                "work_packet_gated",
            )
        }
        locus::LocusOperation::CloseWp(params) => {
            inner.insert("wp_id".to_string(), Value::String(params.wp_id.clone()));
            inner.insert("status".to_string(), Value::String("done".to_string()));
            (
                FlightRecorderEventType::LocusWorkPacketCompleted,
                "FR-EVT-WP-004",
                "work_packet_completed",
            )
        }
        locus::LocusOperation::DeleteWp(params) => {
            inner.insert("wp_id".to_string(), Value::String(params.wp_id.clone()));
            inner.insert("status".to_string(), Value::String("cancelled".to_string()));
            (
                FlightRecorderEventType::LocusWorkPacketDeleted,
                "FR-EVT-WP-005",
                "work_packet_deleted",
            )
        }
        locus::LocusOperation::RegisterMts(params) => {
            inner.insert("wp_id".to_string(), Value::String(params.wp_id.clone()));
            let mt_ids: Vec<Value> = params
                .micro_tasks
                .iter()
                .map(|mt| Value::String(mt.mt_id.clone()))
                .collect();
            inner.insert("mt_ids".to_string(), Value::Array(mt_ids));
            inner.insert("count".to_string(), json!(params.micro_tasks.len() as u64));
            (
                FlightRecorderEventType::LocusMicroTasksRegistered,
                "FR-EVT-MT-001",
                "micro_tasks_registered",
            )
        }
        locus::LocusOperation::StartMt(params) => {
            inner.insert("wp_id".to_string(), Value::String(params.wp_id.clone()));
            inner.insert("mt_id".to_string(), Value::String(params.mt_id.clone()));
            inner.insert(
                "model_id".to_string(),
                Value::String(params.model_id.clone()),
            );
            if let Some(lora_id) = &params.lora_id {
                inner.insert("lora_id".to_string(), Value::String(lora_id.clone()));
            }
            inner.insert(
                "escalation_level".to_string(),
                json!(params.escalation_level),
            );
            (
                FlightRecorderEventType::LocusMtStarted,
                "FR-EVT-MT-003",
                "mt_started",
            )
        }
        locus::LocusOperation::BindSession(_) | locus::LocusOperation::UnbindSession(_) => {
            return Ok(());
        }
        locus::LocusOperation::RecordIteration(params) => {
            inner.insert("wp_id".to_string(), Value::String(params.wp_id.clone()));
            inner.insert("mt_id".to_string(), Value::String(params.mt_id.clone()));
            inner.insert("iteration".to_string(), json!(params.iteration.iteration));
            inner.insert(
                "model_id".to_string(),
                Value::String(params.iteration.model_id.clone()),
            );
            if let Some(lora_id) = &params.iteration.lora_id {
                inner.insert("lora_id".to_string(), Value::String(lora_id.clone()));
            }
            inner.insert(
                "escalation_level".to_string(),
                json!(params.iteration.escalation_level),
            );
            inner.insert(
                "tokens_prompt".to_string(),
                json!(params.iteration.tokens_prompt),
            );
            inner.insert(
                "tokens_completion".to_string(),
                json!(params.iteration.tokens_completion),
            );
            inner.insert(
                "outcome".to_string(),
                Value::String(mt_outcome_str(params.iteration.outcome).to_string()),
            );
            if let Some(validation_passed) = params.iteration.validation_passed {
                inner.insert(
                    "validation_passed".to_string(),
                    Value::Bool(validation_passed),
                );
            }
            inner.insert(
                "duration_ms".to_string(),
                json!(params.iteration.duration_ms),
            );
            inner.insert(
                "output_artifact_ref".to_string(),
                params.iteration.output_artifact_ref.clone(),
            );
            if let Some(ref value) = params.iteration.validation_artifact_ref {
                inner.insert("validation_artifact_ref".to_string(), value.clone());
            }
            if let Some(error_summary) = params
                .iteration
                .error_summary
                .as_ref()
                .filter(|s| !s.trim().is_empty())
            {
                inner.insert(
                    "error_summary".to_string(),
                    Value::String(error_summary.clone()),
                );
            }
            if let Some(failure_category) = params
                .iteration
                .failure_category
                .as_ref()
                .filter(|s| !s.trim().is_empty())
            {
                inner.insert(
                    "failure_category".to_string(),
                    Value::String(failure_category.clone()),
                );
            }
            (
                FlightRecorderEventType::LocusMtIterationCompleted,
                "FR-EVT-MT-002",
                "mt_iteration_completed",
            )
        }
        locus::LocusOperation::CompleteMt(params) => {
            inner.insert("wp_id".to_string(), Value::String(params.wp_id.clone()));
            inner.insert("mt_id".to_string(), Value::String(params.mt_id.clone()));
            inner.insert("final_iteration".to_string(), json!(params.final_iteration));
            (
                FlightRecorderEventType::LocusMtCompleted,
                "FR-EVT-MT-004",
                "mt_completed",
            )
        }
        locus::LocusOperation::AddDependency(params) => {
            inner.insert(
                "dependency_id".to_string(),
                Value::String(params.dependency_id.clone()),
            );
            inner.insert(
                "from_wp_id".to_string(),
                Value::String(params.from_wp_id.clone()),
            );
            inner.insert(
                "to_wp_id".to_string(),
                Value::String(params.to_wp_id.clone()),
            );
            inner.insert(
                "type".to_string(),
                Value::String(dep_type_str(params.kind).to_string()),
            );
            (
                FlightRecorderEventType::LocusDependencyAdded,
                "FR-EVT-DEP-001",
                "dependency_added",
            )
        }
        locus::LocusOperation::RemoveDependency(params) => {
            inner.insert(
                "dependency_id".to_string(),
                Value::String(params.dependency_id.clone()),
            );
            (
                FlightRecorderEventType::LocusDependencyRemoved,
                "FR-EVT-DEP-002",
                "dependency_removed",
            )
        }
        locus::LocusOperation::QueryReady(params) => {
            let result_count = result
                .get("wp_ids")
                .and_then(|v| v.as_array())
                .map(|v| v.len() as u64)
                .unwrap_or(0);
            inner.insert(
                "query_op".to_string(),
                Value::String("query_ready".to_string()),
            );
            inner.insert("result_count".to_string(), json!(result_count));
            if let Some(limit) = params.limit {
                inner.insert("limit".to_string(), json!(limit));
            }
            (
                FlightRecorderEventType::LocusWorkQueryExecuted,
                "FR-EVT-QUERY-001",
                "work_query_executed",
            )
        }
        locus::LocusOperation::GetWpStatus(params) => {
            inner.insert(
                "query_op".to_string(),
                Value::String("get_wp_status".to_string()),
            );
            inner.insert("result_count".to_string(), json!(1u64));
            inner.insert("filters".to_string(), json!({ "wp_id": params.wp_id }));
            (
                FlightRecorderEventType::LocusWorkQueryExecuted,
                "FR-EVT-QUERY-001",
                "work_query_executed",
            )
        }
        locus::LocusOperation::GetMtProgress(params) => {
            inner.insert(
                "query_op".to_string(),
                Value::String("get_mt_progress".to_string()),
            );
            inner.insert("result_count".to_string(), json!(1u64));
            inner.insert("filters".to_string(), json!({ "mt_id": params.mt_id }));
            (
                FlightRecorderEventType::LocusWorkQueryExecuted,
                "FR-EVT-QUERY-001",
                "work_query_executed",
            )
        }
        locus::LocusOperation::SyncTaskBoard(_) => return Ok(()),
    };

    let payload = locus_event_payload(
        job,
        workflow_run_id,
        trace_id,
        &job.protocol_id,
        event_id,
        event_name,
        Value::Object(inner),
    );
    record_event_required(
        state,
        FlightRecorderEvent::new(event_type, FlightRecorderActor::Agent, trace_id, payload)
            .with_job_id(job.job_id.to_string())
            .with_workflow_id(workflow_run_id.to_string()),
    )
    .await?;

    if let locus::LocusOperation::RecordIteration(params) = op {
        match params.iteration.outcome {
            locus::MicroTaskIterationOutcome::Escalate => {
                let to_level = params.iteration.escalation_level;
                let from_level = to_level.saturating_sub(1);
                record_event_required(
                    state,
                    FlightRecorderEvent::new(
                        FlightRecorderEventType::LocusMtEscalated,
                        FlightRecorderActor::Agent,
                        trace_id,
                        locus_event_payload(
                            job,
                            workflow_run_id,
                            trace_id,
                            &job.protocol_id,
                            "FR-EVT-MT-005",
                            "mt_escalated",
                            json!({
                                "wp_id": params.wp_id.as_str(),
                                "mt_id": params.mt_id.as_str(),
                                "from_model": params.iteration.model_id.as_str(),
                                "to_model": params.iteration.model_id.as_str(),
                                "from_level": from_level,
                                "to_level": to_level,
                                "reason": "iteration outcome=ESCALATE",
                            }),
                        ),
                    )
                    .with_job_id(job.job_id.to_string())
                    .with_workflow_id(workflow_run_id.to_string()),
                )
                .await?;
            }
            locus::MicroTaskIterationOutcome::Blocked => {
                let failure_category = params
                    .iteration
                    .failure_category
                    .as_ref()
                    .filter(|s| !s.trim().is_empty())
                    .map(String::as_str)
                    .unwrap_or("blocked");
                let error_summary = params
                    .iteration
                    .error_summary
                    .as_ref()
                    .filter(|s| !s.trim().is_empty())
                    .map(String::as_str)
                    .unwrap_or("mt blocked");
                record_event_required(
                    state,
                    FlightRecorderEvent::new(
                        FlightRecorderEventType::LocusMtFailed,
                        FlightRecorderActor::Agent,
                        trace_id,
                        locus_event_payload(
                            job,
                            workflow_run_id,
                            trace_id,
                            &job.protocol_id,
                            "FR-EVT-MT-006",
                            "mt_failed",
                            json!({
                                "wp_id": params.wp_id.as_str(),
                                "mt_id": params.mt_id.as_str(),
                                "failure_category": failure_category,
                                "error_summary": error_summary,
                            }),
                        ),
                    )
                    .with_job_id(job.job_id.to_string())
                    .with_workflow_id(workflow_run_id.to_string()),
                )
                .await?;
            }
            _ => {}
        }
    }
    Ok(())
}

const STRUCTURED_COLLAB_SCHEMA_VERSION: &str = "structured_collaboration_v1";
const WORK_PACKET_ARTIFACT_SCHEMA_ID: &str = "hsk.tracked_work_packet@1";
const MICRO_TASK_ARTIFACT_SCHEMA_ID: &str = "hsk.tracked_micro_task@1";
const STRUCTURED_SUMMARY_SCHEMA_ID: &str = "hsk.structured_collaboration_summary@1";
const TASK_BOARD_INDEX_SCHEMA_ID: &str = "hsk.task_board_index@1";
const TASK_BOARD_VIEW_SCHEMA_ID: &str = "hsk.task_board_view@1";
const TASK_BOARD_ENTRY_SCHEMA_ID: &str = "hsk.task_board_entry@1";
const TASK_BOARD_INDEX_RECORD_ID: &str = "task_board_index";
const WORKFLOW_MIRROR_GATE_ARTIFACT_SCHEMA_ID: &str = "hsk.workflow_mirror_gate@1";
const WORKFLOW_MIRROR_ACTIVATION_ARTIFACT_SCHEMA_ID: &str = "hsk.workflow_mirror_activation@1";

fn canonical_task_board_id() -> String {
    "task_board".to_string()
}

fn ensure_structured_collaboration_artifact_support(
    store: &(impl StorageCapabilityStore + ?Sized),
) -> Result<(), WorkflowError> {
    if store
        .storage_capabilities()
        .supports_structured_collab_artifacts
    {
        return Ok(());
    }

    Err(WorkflowError::Terminal(
        "structured collaboration artifact emission requires sqlite storage".to_string(),
    ))
}

fn default_gate_status() -> locus::GateStatus {
    locus::GateStatus {
        status: locus::GateStatusKind::Pending,
        validated_at: None,
        validated_by: None,
        notes: None,
        validation_report_ref: None,
    }
}

fn default_gate_statuses() -> locus::GateStatuses {
    locus::GateStatuses {
        pre_work: default_gate_status(),
        post_work: default_gate_status(),
    }
}

fn parse_gate_statuses_from_metadata(metadata: &Value) -> locus::GateStatuses {
    let Some(gates) = metadata.get("gates") else {
        return default_gate_statuses();
    };

    let pre_work = gates
        .get("pre_work")
        .cloned()
        .and_then(|value| serde_json::from_value::<locus::GateStatus>(value).ok())
        .unwrap_or_else(default_gate_status);
    let post_work = gates
        .get("post_work")
        .cloned()
        .and_then(|value| serde_json::from_value::<locus::GateStatus>(value).ok())
        .unwrap_or_else(default_gate_status);

    locus::GateStatuses {
        pre_work,
        post_work,
    }
}

fn project_profile_kind_from_metadata(metadata: &Value) -> locus::ProjectProfileKind {
    metadata
        .get("project_profile_kind")
        .and_then(Value::as_str)
        .and_then(locus::ProjectProfileKind::parse)
        .unwrap_or_default()
}

fn profile_extension_from_metadata(metadata: &Value) -> Option<Value> {
    metadata
        .get("profile_extension")
        .cloned()
        .filter(|value| !value.is_null())
}

fn aggregate_project_profile_kind(
    kinds: impl IntoIterator<Item = locus::ProjectProfileKind>,
) -> locus::ProjectProfileKind {
    let mut iter = kinds.into_iter();
    let Some(first) = iter.next() else {
        return locus::ProjectProfileKind::Generic;
    };
    if iter.all(|kind| kind == first) {
        first
    } else {
        locus::ProjectProfileKind::Generic
    }
}

#[derive(Debug, Clone, PartialEq)]
struct WorkPacketProfileBoundary {
    project_profile_kind: locus::ProjectProfileKind,
    profile_extension: Option<Value>,
}

fn aggregate_profile_extension(values: impl IntoIterator<Item = Option<Value>>) -> Option<Value> {
    let mut iter = values.into_iter();
    let Some(first) = iter.next() else {
        return None;
    };
    if iter.all(|value| value == first) {
        first
    } else {
        None
    }
}

fn work_packet_profile_boundary_from_value(value: &Value) -> Option<WorkPacketProfileBoundary> {
    let project_profile_kind = value
        .get("project_profile_kind")
        .and_then(Value::as_str)
        .and_then(locus::ProjectProfileKind::parse)
        .unwrap_or_default();
    let profile_extension = profile_extension_from_metadata(value);
    if project_profile_kind == locus::ProjectProfileKind::Generic && profile_extension.is_none() {
        return None;
    }
    Some(WorkPacketProfileBoundary {
        project_profile_kind,
        profile_extension,
    })
}

fn read_work_packet_profile_boundary_from_runtime(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
) -> Option<WorkPacketProfileBoundary> {
    let packet_value = fs::read(runtime_paths.work_packet_packet_path(wp_id))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| work_packet_profile_boundary_from_value(&value));
    if packet_value.is_some() {
        return packet_value;
    }

    fs::read(runtime_paths.work_packet_summary_path(wp_id))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| work_packet_profile_boundary_from_value(&value))
}

fn resolve_work_packet_profile_boundary(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
    metadata: &Value,
) -> WorkPacketProfileBoundary {
    let project_profile_kind = project_profile_kind_from_metadata(metadata);
    let profile_extension = profile_extension_from_metadata(metadata);
    if project_profile_kind != locus::ProjectProfileKind::Generic || profile_extension.is_some() {
        return WorkPacketProfileBoundary {
            project_profile_kind,
            profile_extension,
        };
    }

    read_work_packet_profile_boundary_from_runtime(runtime_paths, wp_id).unwrap_or(
        WorkPacketProfileBoundary {
            project_profile_kind,
            profile_extension,
        },
    )
}

fn parse_timestamp_utc(value: &str, field: &str) -> Result<DateTime<Utc>, WorkflowError> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|err| {
            WorkflowError::Terminal(format!("invalid RFC3339 timestamp for {field}: {err}"))
        })
}

fn parse_work_packet_status_db(value: &str) -> locus::WorkPacketStatus {
    match value.trim() {
        "ready" => locus::WorkPacketStatus::Ready,
        "in_progress" => locus::WorkPacketStatus::InProgress,
        "blocked" => locus::WorkPacketStatus::Blocked,
        "gated" => locus::WorkPacketStatus::Gated,
        "done" => locus::WorkPacketStatus::Done,
        "cancelled" => locus::WorkPacketStatus::Cancelled,
        _ => locus::WorkPacketStatus::Unknown,
    }
}

fn parse_task_board_status_db_global(value: &str) -> locus::TaskBoardStatus {
    match value.trim() {
        "READY" => locus::TaskBoardStatus::Ready,
        "IN_PROGRESS" => locus::TaskBoardStatus::InProgress,
        "BLOCKED" => locus::TaskBoardStatus::Blocked,
        "GATED" => locus::TaskBoardStatus::Gated,
        "DONE" => locus::TaskBoardStatus::Done,
        "CANCELLED" => locus::TaskBoardStatus::Cancelled,
        _ => locus::TaskBoardStatus::Unknown,
    }
}

fn parse_work_packet_phase_db(value: &str) -> locus::WorkPacketPhase {
    match value.trim() {
        "0" => locus::WorkPacketPhase::Phase0,
        "0.5" => locus::WorkPacketPhase::Phase0_5,
        "2" => locus::WorkPacketPhase::Phase2,
        "3" => locus::WorkPacketPhase::Phase3,
        "4" => locus::WorkPacketPhase::Phase4,
        _ => locus::WorkPacketPhase::Phase1,
    }
}

fn parse_routing_policy_db(value: &str) -> locus::RoutingPolicy {
    match value.trim() {
        "GOV_STRICT" => locus::RoutingPolicy::GovStrict,
        "GOV_LIGHT" => locus::RoutingPolicy::GovLight,
        "GOV_NONE" => locus::RoutingPolicy::GovNone,
        _ => locus::RoutingPolicy::GovStandard,
    }
}

fn work_packet_status_string(status: locus::WorkPacketStatus) -> &'static str {
    match status {
        locus::WorkPacketStatus::Unknown => "stub",
        locus::WorkPacketStatus::Ready => "ready",
        locus::WorkPacketStatus::InProgress => "in_progress",
        locus::WorkPacketStatus::Blocked => "blocked",
        locus::WorkPacketStatus::Gated => "gated",
        locus::WorkPacketStatus::Done => "done",
        locus::WorkPacketStatus::Cancelled => "cancelled",
    }
}

fn micro_task_status_string(status: locus::MicroTaskStatus) -> &'static str {
    match status {
        locus::MicroTaskStatus::Pending => "pending",
        locus::MicroTaskStatus::InProgress => "in_progress",
        locus::MicroTaskStatus::Completed => "completed",
        locus::MicroTaskStatus::Failed => "failed",
        locus::MicroTaskStatus::Blocked => "blocked",
        locus::MicroTaskStatus::Skipped => "skipped",
    }
}

fn task_board_status_string(status: locus::TaskBoardStatus) -> &'static str {
    match status {
        locus::TaskBoardStatus::Unknown => "stub",
        locus::TaskBoardStatus::Ready => "ready",
        locus::TaskBoardStatus::InProgress => "in_progress",
        locus::TaskBoardStatus::Blocked => "blocked",
        locus::TaskBoardStatus::Gated => "gated",
        locus::TaskBoardStatus::Done => "done",
        locus::TaskBoardStatus::Cancelled => "cancelled",
    }
}

fn default_task_board_token_for_artifacts(status: locus::TaskBoardStatus) -> &'static str {
    match status {
        locus::TaskBoardStatus::Unknown => "STUB",
        locus::TaskBoardStatus::Ready => "READY_FOR_DEV",
        locus::TaskBoardStatus::InProgress => "IN_PROGRESS",
        locus::TaskBoardStatus::Blocked => "BLOCKED",
        locus::TaskBoardStatus::Gated => "GATED",
        locus::TaskBoardStatus::Done => "VALIDATED",
        locus::TaskBoardStatus::Cancelled => "SUPERSEDED",
    }
}

fn work_note_type_str(kind: locus::WorkNoteType) -> &'static str {
    match kind {
        locus::WorkNoteType::User => "user",
        locus::WorkNoteType::System => "system",
        locus::WorkNoteType::Gate => "gate",
        locus::WorkNoteType::MtExecutor => "mt_executor",
    }
}

fn bounded_summary_text(value: &str, max_len: usize) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in collapsed.chars() {
        if out.chars().count() >= max_len {
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn dedupe_sort_strings(mut items: Vec<String>) -> Vec<String> {
    items.retain(|item| !item.trim().is_empty());
    items.sort();
    items.dedup();
    items
}

fn append_ref_strings_from_value(refs: &mut Vec<String>, value: &Value) {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                refs.push(trimmed.to_string());
            }
        }
        Value::Array(items) => {
            for item in items {
                append_ref_strings_from_value(refs, item);
            }
        }
        Value::Object(map) => {
            for key in [
                "ref",
                "path",
                "artifact_ref",
                "descriptor_ref",
                "descriptor_hash",
                "evidence_artifact_id",
                "validation_report_ref",
                "target_ref",
            ] {
                if let Some(text) = map.get(key).and_then(Value::as_str) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        refs.push(trimmed.to_string());
                    }
                }
            }
            if let (Some(artifact_id), Some(path)) = (
                map.get("artifact_id").and_then(Value::as_str),
                map.get("path").and_then(Value::as_str),
            ) {
                if !artifact_id.trim().is_empty() && !path.trim().is_empty() {
                    refs.push(format!("artifact:{}:{}", artifact_id.trim(), path.trim()));
                }
            }
            for key in ["evidence_refs", "check_refs", "refs", "linked_artifacts"] {
                if let Some(child) = map.get(key) {
                    append_ref_strings_from_value(refs, child);
                }
            }
        }
        _ => {}
    }
}

async fn load_micro_task_summary_for_wp(
    store: &(impl StructuredCollaborationStore + ?Sized),
    wp_id: &str,
) -> Result<locus::MicroTaskSummary, WorkflowError> {
    let rows = store
        .structured_collab_micro_task_status_rows(wp_id)
        .await?;

    let mut summary = locus::MicroTaskSummary {
        total: rows.len() as u32,
        completed: 0,
        failed: 0,
        in_progress: 0,
        mt_ids: Vec::new(),
    };

    for (mt_id, status) in rows {
        summary.mt_ids.push(mt_id);
        match status.as_str() {
            "completed" => summary.completed = summary.completed.saturating_add(1),
            "in_progress" => summary.in_progress = summary.in_progress.saturating_add(1),
            "failed" | "blocked" | "skipped" => summary.failed = summary.failed.saturating_add(1),
            _ => {}
        }
    }

    Ok(summary)
}

async fn load_tracked_work_packet_for_artifacts(
    store: &(impl StructuredCollaborationStore + ?Sized),
    wp_id: &str,
) -> Result<Option<locus::TrackedWorkPacket>, WorkflowError> {
    let Some(StructuredCollabWorkPacketRow {
        wp_id,
        version,
        title,
        description,
        status,
        priority,
        phase,
        routing,
        task_packet_path,
        task_board_status,
        assignee,
        reporter,
        created_at,
        updated_at,
        vector_clock: vector_clock_raw,
        metadata: metadata_raw,
    }) = store.structured_collab_work_packet_row(wp_id).await?
    else {
        return Ok(None);
    };

    let metadata: Value = serde_json::from_str(&metadata_raw).unwrap_or_else(|_| json!({}));
    let labels = string_list(metadata.get("labels"));
    let notes = metadata
        .get("notes")
        .cloned()
        .and_then(|value| serde_json::from_value::<Vec<locus::WorkNote>>(value).ok())
        .unwrap_or_default();
    let vector_clock = serde_json::from_str(&vector_clock_raw).unwrap_or_else(|_| json!({}));
    let WorkPacketProfileBoundary {
        project_profile_kind,
        profile_extension,
    } = RuntimeGovernancePaths::resolve()
        .ok()
        .map(|runtime_paths| {
            resolve_work_packet_profile_boundary(&runtime_paths, &wp_id, &metadata)
        })
        .unwrap_or(WorkPacketProfileBoundary {
            project_profile_kind: project_profile_kind_from_metadata(&metadata),
            profile_extension: profile_extension_from_metadata(&metadata),
        });
    let micro_tasks = load_micro_task_summary_for_wp(store, &wp_id).await?;

    let work_packet = locus::TrackedWorkPacket {
        schema_id: String::new(),
        schema_version: String::new(),
        record_id: String::new(),
        record_kind: String::new(),
        project_profile_kind,
        mirror_state: locus::MirrorSyncState::CanonicalOnly,
        authority_refs: Vec::new(),
        evidence_refs: Vec::new(),
        summary_record_path: None,
        profile_extension,
        wp_id,
        version: version.max(0) as u64,
        title,
        description,
        status: parse_work_packet_status_db(&status),
        priority: priority.clamp(0, i64::from(u8::MAX)) as u8,
        governance: locus::WorkPacketGovernance {
            phase: parse_work_packet_phase_db(&phase),
            routing: parse_routing_policy_db(&routing),
            spec_session_id: metadata
                .get("spec_session_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            gates: parse_gate_statuses_from_metadata(&metadata),
            task_packet_path,
            task_board_status: parse_task_board_status_db_global(&task_board_status),
            gate_summary: None,
            activation_summary: None,
        },
        kind: locus::WorkPacketType::Feature,
        labels,
        assignee,
        reporter,
        micro_tasks,
        created_at: parse_timestamp_utc(&created_at, "work_packets.created_at")?,
        updated_at: parse_timestamp_utc(&updated_at, "work_packets.updated_at")?,
        started_at: metadata
            .get("started_at")
            .and_then(Value::as_str)
            .map(|value| parse_timestamp_utc(value, "work_packets.metadata.started_at"))
            .transpose()?,
        completed_at: metadata
            .get("completed_at")
            .and_then(Value::as_str)
            .map(|value| parse_timestamp_utc(value, "work_packets.metadata.completed_at"))
            .transpose()?,
        due_at: metadata
            .get("due_at")
            .and_then(Value::as_str)
            .map(|value| parse_timestamp_utc(value, "work_packets.metadata.due_at"))
            .transpose()?,
        notes,
        metadata: metadata.clone(),
        vector_clock,
        tombstone: metadata.get("tombstone").cloned(),
    };

    Ok(Some(work_packet))
}

async fn load_tracked_micro_task_for_artifacts(
    store: &(impl StructuredCollaborationStore + ?Sized),
    wp_id: &str,
    mt_id: &str,
) -> Result<Option<locus::TrackedMicroTask>, WorkflowError> {
    let metadata = store
        .structured_collab_micro_task_metadata(wp_id, mt_id)
        .await?;

    let Some(metadata) = metadata else {
        return Ok(None);
    };

    let mut tracked =
        serde_json::from_str::<locus::TrackedMicroTask>(&metadata).map_err(|err| {
            WorkflowError::Terminal(format!(
                "invalid tracked micro task metadata for {wp_id}/{mt_id}: {err}"
            ))
        })?;
    tracked.wp_id = wp_id.to_string();
    tracked.mt_id = mt_id.to_string();
    Ok(Some(tracked))
}

async fn list_tracked_micro_tasks_for_artifacts(
    store: &(impl StructuredCollaborationStore + ?Sized),
    wp_id: &str,
) -> Result<Vec<locus::TrackedMicroTask>, WorkflowError> {
    let rows = store.structured_collab_micro_task_rows(wp_id).await?;

    let mut items = Vec::with_capacity(rows.len());
    for (mt_id, metadata) in rows {
        let mut tracked =
            serde_json::from_str::<locus::TrackedMicroTask>(&metadata).map_err(|err| {
                WorkflowError::Terminal(format!(
                    "invalid tracked micro task metadata for {wp_id}/{mt_id}: {err}"
                ))
            })?;
        tracked.wp_id = wp_id.to_string();
        tracked.mt_id = mt_id;
        items.push(tracked);
    }
    Ok(items)
}

/// Reads pending mailbox wait state from linked-record metadata.
/// Returns true when the metadata contains `has_pending_mailbox_wait: true`,
/// indicating an open mailbox exchange awaiting response on the record.
fn metadata_has_pending_mailbox_wait(metadata: &Value) -> bool {
    metadata
        .get("has_pending_mailbox_wait")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Computes workflow state with mailbox-aware queue reason override.
/// When `has_pending_mailbox_wait` is true, queue_reason_code is overridden
/// to MailboxResponseWait per v02.171 while preserving the base state family.
pub fn work_packet_workflow_state_with_mailbox(
    status: locus::WorkPacketStatus,
    has_pending_mailbox_wait: bool,
) -> (locus::WorkflowStateFamily, locus::WorkflowQueueReasonCode) {
    let (family, base_reason) = match status {
        locus::WorkPacketStatus::Unknown => (
            locus::WorkflowStateFamily::Intake,
            locus::WorkflowQueueReasonCode::NewUntriaged,
        ),
        locus::WorkPacketStatus::Ready => (
            locus::WorkflowStateFamily::Ready,
            locus::WorkflowQueueReasonCode::ReadyForHuman,
        ),
        locus::WorkPacketStatus::InProgress => (
            locus::WorkflowStateFamily::Active,
            locus::WorkflowQueueReasonCode::ReadyForHuman,
        ),
        locus::WorkPacketStatus::Blocked => (
            locus::WorkflowStateFamily::Blocked,
            locus::WorkflowQueueReasonCode::BlockedMissingContext,
        ),
        locus::WorkPacketStatus::Gated => (
            locus::WorkflowStateFamily::Approval,
            locus::WorkflowQueueReasonCode::ApprovalWait,
        ),
        locus::WorkPacketStatus::Done => (
            locus::WorkflowStateFamily::Done,
            locus::WorkflowQueueReasonCode::ValidationWait,
        ),
        locus::WorkPacketStatus::Cancelled => (
            locus::WorkflowStateFamily::Canceled,
            locus::WorkflowQueueReasonCode::BlockedPolicy,
        ),
    };
    let reason =
        locus::resolve_queue_reason_with_mailbox_context(base_reason, has_pending_mailbox_wait);
    (family, reason)
}

fn micro_task_workflow_state_with_mailbox(
    status: locus::MicroTaskStatus,
    has_pending_mailbox_wait: bool,
) -> (locus::WorkflowStateFamily, locus::WorkflowQueueReasonCode) {
    let (family, base_reason) = match status {
        locus::MicroTaskStatus::Pending => (
            locus::WorkflowStateFamily::Ready,
            locus::WorkflowQueueReasonCode::ReadyForLocalSmallModel,
        ),
        locus::MicroTaskStatus::InProgress => (
            locus::WorkflowStateFamily::Active,
            locus::WorkflowQueueReasonCode::ReadyForLocalSmallModel,
        ),
        locus::MicroTaskStatus::Completed => (
            locus::WorkflowStateFamily::Done,
            locus::WorkflowQueueReasonCode::ValidationWait,
        ),
        locus::MicroTaskStatus::Failed => (
            locus::WorkflowStateFamily::Blocked,
            locus::WorkflowQueueReasonCode::BlockedError,
        ),
        locus::MicroTaskStatus::Blocked => (
            locus::WorkflowStateFamily::Blocked,
            locus::WorkflowQueueReasonCode::BlockedMissingContext,
        ),
        locus::MicroTaskStatus::Skipped => (
            locus::WorkflowStateFamily::Canceled,
            locus::WorkflowQueueReasonCode::BlockedPolicy,
        ),
    };
    let reason =
        locus::resolve_queue_reason_with_mailbox_context(base_reason, has_pending_mailbox_wait);
    (family, reason)
}

fn task_board_workflow_state(
    status: locus::TaskBoardStatus,
) -> (locus::WorkflowStateFamily, locus::WorkflowQueueReasonCode) {
    match status {
        locus::TaskBoardStatus::Unknown => (
            locus::WorkflowStateFamily::Intake,
            locus::WorkflowQueueReasonCode::NewUntriaged,
        ),
        locus::TaskBoardStatus::Ready => (
            locus::WorkflowStateFamily::Ready,
            locus::WorkflowQueueReasonCode::ReadyForHuman,
        ),
        locus::TaskBoardStatus::InProgress => (
            locus::WorkflowStateFamily::Active,
            locus::WorkflowQueueReasonCode::ReadyForHuman,
        ),
        locus::TaskBoardStatus::Blocked => (
            locus::WorkflowStateFamily::Blocked,
            locus::WorkflowQueueReasonCode::BlockedMissingContext,
        ),
        locus::TaskBoardStatus::Gated => (
            locus::WorkflowStateFamily::Approval,
            locus::WorkflowQueueReasonCode::ApprovalWait,
        ),
        locus::TaskBoardStatus::Done => (
            locus::WorkflowStateFamily::Done,
            locus::WorkflowQueueReasonCode::ValidationWait,
        ),
        locus::TaskBoardStatus::Cancelled => (
            locus::WorkflowStateFamily::Canceled,
            locus::WorkflowQueueReasonCode::BlockedPolicy,
        ),
    }
}

fn allowed_action_ids(family: locus::WorkflowStateFamily) -> Vec<String> {
    locus::governed_action_ids_for_family(family)
}

/// Returns whether the tracked record carries a `has_pending_mailbox_wait`
/// flag in its metadata. Mailbox-linked waits are advisory inputs into the
/// queue_reason_code resolver — they surface `MailboxResponseWait` without
/// promoting the mailbox thread to authority over workflow_state_family.
fn work_packet_blockers(work_packet: &locus::TrackedWorkPacket) -> Vec<String> {
    let mut blockers: Vec<String> = work_packet
        .notes
        .iter()
        .rev()
        .filter(|note| {
            matches!(
                note.note_type,
                locus::WorkNoteType::Gate | locus::WorkNoteType::System
            )
        })
        .map(|note| bounded_summary_text(&note.content, 160))
        .filter(|note| !note.is_empty())
        .take(3)
        .collect();

    if blockers.is_empty() && matches!(work_packet.status, locus::WorkPacketStatus::Blocked) {
        blockers.push("work packet is blocked pending a follow-up action".to_string());
    }

    dedupe_sort_strings(blockers)
}

fn micro_task_blockers(micro_task: &locus::TrackedMicroTask) -> Vec<String> {
    let mut blockers = Vec::new();

    if let Some(validation) = &micro_task.validation_result {
        blockers.extend(
            validation
                .blocking_failures
                .iter()
                .map(|item| bounded_summary_text(item, 160)),
        );
    }

    if let Some(error_summary) = micro_task
        .iterations
        .iter()
        .rev()
        .find_map(|iteration| iteration.error_summary.as_deref())
    {
        let text = bounded_summary_text(error_summary, 160);
        if !text.is_empty() {
            blockers.push(text);
        }
    }

    if blockers.is_empty() && matches!(micro_task.status, locus::MicroTaskStatus::Blocked) {
        blockers.push("micro-task is blocked pending context or a repair".to_string());
    }

    dedupe_sort_strings(blockers)
}

fn work_packet_authority_refs(work_packet: &locus::TrackedWorkPacket) -> Vec<String> {
    let mut refs = vec![format!("locus:work_packet:{}", work_packet.wp_id)];
    if let Some(task_packet_path) = work_packet.governance.task_packet_path.as_deref() {
        let trimmed = task_packet_path.trim();
        if !trimmed.is_empty() {
            refs.push(trimmed.to_string());
        }
    }
    dedupe_sort_strings(refs)
}

fn work_packet_evidence_refs(work_packet: &locus::TrackedWorkPacket) -> Vec<String> {
    let mut refs = work_packet.evidence_refs.clone();
    if let Some(task_packet_path) = work_packet.governance.task_packet_path.as_deref() {
        let trimmed = task_packet_path.trim();
        if !trimmed.is_empty() {
            refs.push(trimmed.to_string());
        }
    }
    if let Some(value) = work_packet
        .governance
        .gates
        .pre_work
        .validation_report_ref
        .as_ref()
    {
        append_ref_strings_from_value(&mut refs, value);
    }
    if let Some(value) = work_packet
        .governance
        .gates
        .post_work
        .validation_report_ref
        .as_ref()
    {
        append_ref_strings_from_value(&mut refs, value);
    }
    dedupe_sort_strings(refs)
}

fn gate_status_summary_verdict(
    gates: &locus::GateStatuses,
) -> Option<locus::WorkflowMirrorVerdict> {
    use locus::GateStatusKind::{Fail, Pass};

    if matches!(gates.pre_work.status, Fail) || matches!(gates.post_work.status, Fail) {
        return Some(locus::WorkflowMirrorVerdict::Fail);
    }
    if matches!(gates.pre_work.status, Pass) || matches!(gates.post_work.status, Pass) {
        return Some(locus::WorkflowMirrorVerdict::Pass);
    }
    None
}

fn gate_check_refs(gates: &locus::GateStatuses) -> Vec<String> {
    let mut refs = Vec::new();
    if let Some(value) = gates.pre_work.validation_report_ref.as_ref() {
        append_ref_strings_from_value(&mut refs, value);
    }
    if let Some(value) = gates.post_work.validation_report_ref.as_ref() {
        append_ref_strings_from_value(&mut refs, value);
    }
    dedupe_sort_strings(refs)
}

fn object_string_field(value: &Value, key: &str) -> Option<String> {
    value
        .as_object()
        .and_then(|map| map.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn nested_object_string_field(value: &Value, object_key: &str, field_key: &str) -> Option<String> {
    value
        .as_object()
        .and_then(|map| map.get(object_key))
        .and_then(|nested| object_string_field(nested, field_key))
}

fn first_gate_report_string(value: &Value, fields: &[(&str, Option<&str>)]) -> Option<String> {
    fields.iter().find_map(|(field, nested)| match nested {
        Some(nested_key) => nested_object_string_field(value, nested_key, field),
        None => object_string_field(value, field),
    })
}

fn gate_status_role_proof(
    gate_status: &locus::GateStatus,
    report: Option<&Value>,
) -> Option<String> {
    report
        .and_then(|value| {
            first_gate_report_string(
                value,
                &[
                    ("role", None),
                    ("actor_role", None),
                    ("validator_role", None),
                    ("role", Some("actor")),
                ],
            )
        })
        .or_else(|| {
            gate_status.validated_by.as_deref().and_then(|value| {
                value
                    .split_once(':')
                    .map(|(role, _)| role.trim().to_string())
            })
        })
        .filter(|value| !value.is_empty())
}

fn gate_status_session_proof(
    gate_status: &locus::GateStatus,
    report: Option<&Value>,
) -> Option<String> {
    report
        .and_then(|value| {
            first_gate_report_string(
                value,
                &[
                    ("session", None),
                    ("session_id", None),
                    ("actor_session", None),
                    ("session", Some("actor")),
                ],
            )
        })
        .or_else(|| {
            gate_status.validated_by.as_deref().and_then(|value| {
                value
                    .split_once(':')
                    .map(|(_, session)| session.trim().to_string())
            })
        })
        .filter(|value| !value.is_empty())
}

fn workflow_mirror_gate_check_evidence(
    gate_phase: &str,
    gate_status: &locus::GateStatus,
) -> Option<locus::WorkflowMirrorGateCheckEvidenceV1> {
    let report = gate_status.validation_report_ref.as_ref();
    let evidence_refs = report
        .map(|value| {
            let mut refs = Vec::new();
            append_ref_strings_from_value(&mut refs, value);
            dedupe_sort_strings(refs)
        })
        .unwrap_or_default();
    let check_result_status = report.and_then(|value| {
        first_gate_report_string(
            value,
            &[
                ("result_status", None),
                ("status", Some("check_result")),
                ("status", Some("result")),
                ("status", None),
            ],
        )
    });
    let descriptor_ref = report.and_then(|value| {
        first_gate_report_string(
            value,
            &[
                ("descriptor_ref", None),
                ("ref", Some("descriptor")),
                ("path", Some("descriptor")),
                ("descriptor_id", Some("descriptor")),
                ("name", Some("descriptor")),
            ],
        )
    });
    let descriptor_provenance = report.and_then(|value| {
        first_gate_report_string(
            value,
            &[
                ("descriptor_provenance", None),
                ("provenance", Some("descriptor")),
                ("source", Some("descriptor")),
            ],
        )
    });
    let has_report = report.is_some();
    let role_proof = gate_status_role_proof(gate_status, report);
    let session_proof = gate_status_session_proof(gate_status, report);
    if !has_report && role_proof.is_none() && session_proof.is_none() {
        return None;
    }
    Some(locus::WorkflowMirrorGateCheckEvidenceV1 {
        gate_phase: gate_phase.to_string(),
        check_result_status,
        descriptor_ref,
        descriptor_provenance,
        role_proof,
        session_proof,
        evidence_refs,
        validation_report_ref: report.cloned(),
    })
}

fn gate_check_evidence(
    gates: &locus::GateStatuses,
) -> Vec<locus::WorkflowMirrorGateCheckEvidenceV1> {
    let mut evidence = Vec::new();
    if let Some(entry) = workflow_mirror_gate_check_evidence("pre_work", &gates.pre_work) {
        evidence.push(entry);
    }
    if let Some(entry) = workflow_mirror_gate_check_evidence("post_work", &gates.post_work) {
        evidence.push(entry);
    }
    evidence
}

fn work_packet_base_wp_id(work_packet: &locus::TrackedWorkPacket) -> String {
    work_packet
        .metadata
        .get("base_wp_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| work_packet.wp_id.clone())
}

fn build_workflow_mirror_gate_summary(
    runtime_paths: &RuntimeGovernancePaths,
    work_packet: &locus::TrackedWorkPacket,
    task_board_id: &str,
) -> locus::WorkflowMirrorGateSummary {
    let gate_state_ref = runtime_paths.validator_gate_display(&work_packet.wp_id);
    let check_refs = gate_check_refs(&work_packet.governance.gates);
    let check_evidence = gate_check_evidence(&work_packet.governance.gates);
    let mut evidence_refs = vec![runtime_paths.task_board_display(), gate_state_ref.clone()];
    evidence_refs.extend(check_refs.iter().cloned());
    for entry in &check_evidence {
        evidence_refs.extend(entry.evidence_refs.iter().cloned());
    }

    locus::WorkflowMirrorGateSummary {
        gate_record_id: format!("validator_gate:{}", work_packet.wp_id),
        task_board_id: task_board_id.to_string(),
        gate_state_ref,
        pre_work: work_packet.governance.gates.pre_work.clone(),
        post_work: work_packet.governance.gates.post_work.clone(),
        verdict: gate_status_summary_verdict(&work_packet.governance.gates),
        evidence_refs: dedupe_sort_strings(evidence_refs),
        check_refs,
        check_evidence,
    }
}

fn build_workflow_mirror_gate_artifact(
    runtime_paths: &RuntimeGovernancePaths,
    work_packet: &locus::TrackedWorkPacket,
    task_board_id: &str,
) -> locus::WorkflowMirrorGateArtifactV1 {
    let gate_summary =
        build_workflow_mirror_gate_summary(runtime_paths, work_packet, task_board_id);
    locus::WorkflowMirrorGateArtifactV1 {
        schema_id: WORKFLOW_MIRROR_GATE_ARTIFACT_SCHEMA_ID.to_string(),
        schema_version: STRUCTURED_COLLAB_SCHEMA_VERSION.to_string(),
        wp_id: work_packet.wp_id.clone(),
        task_board_id: gate_summary.task_board_id.clone(),
        gate_state_ref: gate_summary.gate_state_ref.clone(),
        gate_summary,
    }
}

fn build_workflow_mirror_activation_artifact(
    runtime_paths: &RuntimeGovernancePaths,
    work_packet: &locus::TrackedWorkPacket,
    task_board_id: &str,
) -> Option<locus::WorkflowMirrorActivationArtifactV1> {
    let active_packet_ref = work_packet
        .governance
        .task_packet_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())?
        .to_string();

    Some(locus::WorkflowMirrorActivationArtifactV1 {
        schema_id: WORKFLOW_MIRROR_ACTIVATION_ARTIFACT_SCHEMA_ID.to_string(),
        schema_version: STRUCTURED_COLLAB_SCHEMA_VERSION.to_string(),
        base_wp_id: work_packet_base_wp_id(work_packet),
        work_packet_id: work_packet.wp_id.clone(),
        task_board_id: task_board_id.to_string(),
        active_packet_ref,
        traceability_ref: runtime_paths.activation_traceability_display(&work_packet.wp_id),
    })
}

fn emit_workflow_mirror_artifacts(
    runtime_paths: &RuntimeGovernancePaths,
    work_packet: &mut locus::TrackedWorkPacket,
) -> Result<Vec<String>, WorkflowError> {
    let task_board_id = canonical_task_board_id();
    ensure_dir(
        &runtime_paths.validator_gates_dir(),
        "validator gate artifact dir",
    )?;
    let gate_artifact =
        build_workflow_mirror_gate_artifact(runtime_paths, work_packet, &task_board_id);
    write_json_atomic(
        runtime_paths.workspace_root(),
        &runtime_paths.validator_gate_path(&work_packet.wp_id),
        &gate_artifact,
    )?;
    work_packet.governance.gate_summary = Some(gate_artifact.gate_summary.clone());

    let mut overlay_refs = vec![gate_artifact.gate_state_ref.clone()];
    if let Some(activation_artifact) =
        build_workflow_mirror_activation_artifact(runtime_paths, work_packet, &task_board_id)
    {
        ensure_dir(
            &runtime_paths.activation_traceability_dir(),
            "activation traceability artifact dir",
        )?;
        write_json_atomic(
            runtime_paths.workspace_root(),
            &runtime_paths.activation_traceability_path(&work_packet.wp_id),
            &activation_artifact,
        )?;
        overlay_refs.push(activation_artifact.traceability_ref.clone());
        work_packet.governance.activation_summary = Some(locus::WorkflowMirrorActivationSummary {
            base_wp_id: activation_artifact.base_wp_id,
            work_packet_id: activation_artifact.work_packet_id,
            task_board_id: activation_artifact.task_board_id,
            active_packet_ref: activation_artifact.active_packet_ref,
            traceability_ref: activation_artifact.traceability_ref,
        });
    } else {
        work_packet.governance.activation_summary = None;
    }

    Ok(dedupe_sort_strings(overlay_refs))
}

fn task_board_entry_evidence_refs(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
) -> Vec<String> {
    let mut refs = Vec::new();
    let gate_path = runtime_paths.validator_gate_path(wp_id);
    if gate_path.exists() {
        refs.push(runtime_paths.validator_gate_display(wp_id));
    }
    let activation_path = runtime_paths.activation_traceability_path(wp_id);
    if activation_path.exists() {
        refs.push(runtime_paths.activation_traceability_display(wp_id));
    }
    dedupe_sort_strings(refs)
}

fn micro_task_authority_refs(micro_task: &locus::TrackedMicroTask) -> Vec<String> {
    dedupe_sort_strings(vec![
        format!("locus:micro_task:{}:{}", micro_task.wp_id, micro_task.mt_id),
        micro_task_target_ref(&micro_task.wp_id, &micro_task.mt_id),
    ])
}

fn micro_task_evidence_refs(micro_task: &locus::TrackedMicroTask) -> Vec<String> {
    let mut refs = Vec::new();
    if let Some(validation_result) = &micro_task.validation_result {
        append_ref_strings_from_value(&mut refs, &validation_result.evidence_ref);
    }
    for iteration in &micro_task.iterations {
        append_ref_strings_from_value(&mut refs, &iteration.output_artifact_ref);
        if let Some(value) = &iteration.validation_artifact_ref {
            append_ref_strings_from_value(&mut refs, value);
        }
    }
    dedupe_sort_strings(refs)
}

fn micro_task_updated_at(micro_task: &locus::TrackedMicroTask) -> String {
    if let Some(completed_at) = micro_task.completed_at {
        return completed_at.to_rfc3339();
    }
    if let Some(started_at) = micro_task.started_at {
        return started_at.to_rfc3339();
    }
    if let Some(iteration) = micro_task.iterations.iter().max_by_key(|iteration| {
        (
            iteration.completed_at,
            iteration.started_at,
            iteration.iteration,
        )
    }) {
        return iteration.completed_at.to_rfc3339();
    }
    "1970-01-01T00:00:00Z".to_string()
}

fn ensure_dir(path: &Path, label: &str) -> Result<(), WorkflowError> {
    fs::create_dir_all(path)
        .map_err(|err| WorkflowError::Terminal(format!("failed to create {label}: {err}")))
}

fn json_sha256<T: Serialize>(value: &T) -> Result<String, WorkflowError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|err| WorkflowError::Terminal(format!("json serialize error: {err}")))?;
    Ok(sha256_hex(&bytes))
}

fn emit_work_packet_notes(
    runtime_paths: &RuntimeGovernancePaths,
    work_packet: &locus::TrackedWorkPacket,
) -> Result<Vec<String>, WorkflowError> {
    if work_packet.notes.is_empty() {
        return Ok(Vec::new());
    }

    let notes_dir = runtime_paths.work_packet_notes_dir(&work_packet.wp_id);
    ensure_dir(&notes_dir, "work packet notes dir")?;

    let mut refs = Vec::new();
    for note in &work_packet.notes {
        let abs_path = runtime_paths.work_packet_note_path(&work_packet.wp_id, &note.note_id);
        let body = format!(
            "# {}\n\n- author: {}\n- created_at: {}\n- note_type: {}\n\n{}",
            note.note_id,
            note.author,
            note.created_at.to_rfc3339(),
            work_note_type_str(note.note_type),
            note.content
        );
        write_bytes_atomic(runtime_paths.workspace_root(), &abs_path, body.as_bytes())?;
        refs.push(runtime_paths.work_packet_note_display(&work_packet.wp_id, &note.note_id));
    }

    Ok(refs)
}

fn emit_work_packet_artifacts(
    runtime_paths: &RuntimeGovernancePaths,
    work_packet: &locus::TrackedWorkPacket,
) -> Result<(), WorkflowError> {
    let work_packet_dir = runtime_paths.work_packet_dir(&work_packet.wp_id);
    ensure_dir(&work_packet_dir, "work packet artifact dir")?;

    let note_refs = emit_work_packet_notes(runtime_paths, work_packet)?;
    let mut tracked_wp = work_packet.clone();
    apply_runtime_structured_work_packet_registry(runtime_paths, &mut tracked_wp)?;
    let overlay_refs = emit_workflow_mirror_artifacts(runtime_paths, &mut tracked_wp)?;
    tracked_wp.evidence_refs.extend(overlay_refs);
    tracked_wp.evidence_refs = dedupe_sort_strings(tracked_wp.evidence_refs);
    let summary_value = build_structured_work_packet_summary_value(&tracked_wp)?;
    tracked_wp.metadata["structured_collaboration_summary"] = summary_value.clone();
    write_json_atomic(
        runtime_paths.workspace_root(),
        &runtime_paths.work_packet_summary_path(&tracked_wp.wp_id),
        &summary_value,
    )?;
    let packet = build_structured_work_packet_packet(runtime_paths, &tracked_wp, note_refs);
    write_json_atomic(
        runtime_paths.workspace_root(),
        &runtime_paths.work_packet_packet_path(&tracked_wp.wp_id),
        &packet,
    )?;

    Ok(())
}

fn emit_micro_task_artifacts(
    runtime_paths: &RuntimeGovernancePaths,
    micro_task: &locus::TrackedMicroTask,
) -> Result<(), WorkflowError> {
    let micro_task_dir = runtime_paths.micro_task_dir(&micro_task.wp_id, &micro_task.mt_id);
    ensure_dir(&micro_task_dir, "micro-task artifact dir")?;

    let mut tracked_mt = micro_task.clone();
    let wp_id = tracked_mt.wp_id.clone();
    apply_runtime_structured_micro_task_registry(runtime_paths, &wp_id, &mut tracked_mt)?;
    let summary_value = build_structured_micro_task_summary_value(&tracked_mt)?;
    tracked_mt.metadata["structured_collaboration_summary"] = summary_value.clone();
    write_json_atomic(
        runtime_paths.workspace_root(),
        &runtime_paths.micro_task_summary_path(&tracked_mt.wp_id, &tracked_mt.mt_id),
        &summary_value,
    )?;
    let mut packet = build_structured_micro_task_packet(runtime_paths, &tracked_mt);
    apply_canonical_overrides_to_micro_task_packet(&mut packet, &tracked_mt);
    write_json_atomic(
        runtime_paths.workspace_root(),
        &runtime_paths.micro_task_packet_path(&tracked_mt.wp_id, &tracked_mt.mt_id),
        &packet,
    )?;

    Ok(())
}

fn task_board_mirror_contract(
    runtime_paths: &RuntimeGovernancePaths,
    canonical_sections: &locus::task_board::TaskBoardSections,
    canonical_hash: &str,
    updated_at: &str,
) -> Result<
    (
        locus::MirrorSyncState,
        Option<locus::MarkdownMirrorContractV1>,
    ),
    WorkflowError,
> {
    let task_board_path = runtime_paths.task_board_path();
    let markdown = match fs::read_to_string(&task_board_path) {
        Ok(markdown) => Some(markdown),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(WorkflowError::Terminal(format!(
                "failed to read task board mirror {}: {err}",
                task_board_path.display()
            )));
        }
    };

    let Some(markdown) = markdown else {
        return Ok((locus::MirrorSyncState::CanonicalOnly, None));
    };

    let rewritten = locus::task_board::rewrite_task_board(&markdown, canonical_sections);
    let synchronized = rewritten == markdown;
    let mirror_state = if synchronized {
        locus::MirrorSyncState::Synchronized
    } else {
        locus::MirrorSyncState::Stale
    };

    Ok((
        mirror_state,
        Some(locus::MarkdownMirrorContractV1 {
            authority_mode: locus::MarkdownAuthorityMode::DerivedReadonly,
            markdown_mirror_path: runtime_paths.task_board_display(),
            template_id: "task_board_markdown_v1".to_string(),
            canonical_content_hash: canonical_hash.to_string(),
            mirror_content_hash: Some(sha256_hex(markdown.as_bytes())),
            last_reconciled_at: synchronized.then(|| updated_at.to_string()),
            manual_edit_zones: Vec::new(),
            reconciliation_action: if synchronized {
                locus::MirrorReconciliationAction::None
            } else {
                locus::MirrorReconciliationAction::RegenerateMirror
            },
        }),
    ))
}

async fn emit_task_board_projection_artifacts(
    store: &(impl StructuredCollaborationStore + ?Sized),
    runtime_paths: &RuntimeGovernancePaths,
) -> Result<locus::StructuredCollaborationValidationResult, WorkflowError> {
    let rows = store.structured_collab_work_packet_rows().await?;

    let task_board_id = canonical_task_board_id();
    let view_id = locus::task_board::default_view_id().to_string();
    let mut generated_at = "1970-01-01T00:00:00Z".to_string();
    let mut canonical_sections = locus::task_board::TaskBoardSections::default();
    let mut lane_positions: BTreeMap<String, u64> = BTreeMap::new();

    let entry_seeds: Vec<Value> = rows
        .iter()
        .map(|row| {
            let status = parse_task_board_status_db_global(&row.task_board_status);
            let metadata: Value = serde_json::from_str(&row.metadata).unwrap_or_else(|_| json!({}));
            let boundary =
                resolve_work_packet_profile_boundary(runtime_paths, &row.wp_id, &metadata);
            let token = metadata
                .get("task_board_token")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| default_task_board_token_for_artifacts(status).to_string());
            json!({
                "wp_id": row.wp_id,
                "status": task_board_status_string(status),
                "token": token,
                "project_profile_kind": boundary.project_profile_kind.as_str(),
                "profile_extension": boundary.profile_extension.clone(),
                "updated_at": row.updated_at,
            })
        })
        .collect();
    let canonical_hash = json_sha256(&entry_seeds)?;

    for row in &rows {
        generated_at = generated_at.max(row.updated_at.clone());
        let status = parse_task_board_status_db_global(&row.task_board_status);
        let metadata: Value = serde_json::from_str(&row.metadata).unwrap_or_else(|_| json!({}));
        let token = metadata
            .get("task_board_token")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| default_task_board_token_for_artifacts(status).to_string());

        canonical_sections
            .entries_for_status_mut(status)
            .push(locus::task_board::TaskBoardEntry {
                wp_id: row.wp_id.clone(),
                token,
                status,
            });
    }

    let (mirror_state, mirror_contract) = task_board_mirror_contract(
        runtime_paths,
        &canonical_sections,
        &canonical_hash,
        &generated_at,
    )?;

    let mut entries: Vec<locus::task_board::TaskBoardEntryRecordV1> = Vec::new();
    let mut authoritative_entry_truths: Vec<(
        String,
        locus::WorkflowStateFamily,
        locus::WorkflowQueueReasonCode,
        Vec<String>,
    )> = Vec::new();
    for row in rows {
        let status = parse_task_board_status_db_global(&row.task_board_status);
        let work_packet_status = parse_work_packet_status_value(&row.status)?;
        let metadata: Value = serde_json::from_str(&row.metadata).unwrap_or_else(|_| json!({}));
        let boundary = resolve_work_packet_profile_boundary(runtime_paths, &row.wp_id, &metadata);
        let token = metadata
            .get("task_board_token")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| default_task_board_token_for_artifacts(status).to_string());
        let lane_id = locus::task_board::lane_id_for_status(status).to_string();
        let display_order = {
            let next = lane_positions.entry(lane_id.clone()).or_insert(0);
            let current = *next;
            *next = next.saturating_add(1);
            current
        };
        let (workflow_state_family, queue_reason_code) = work_packet_workflow_state_with_mailbox(
            work_packet_status,
            metadata_has_pending_mailbox_wait(&metadata),
        );
        let allowed_action_ids = allowed_action_ids(workflow_state_family);
        let entry = locus::task_board::TaskBoardEntryRecordV1 {
            schema_id: TASK_BOARD_ENTRY_SCHEMA_ID.to_string(),
            schema_version: locus::STRUCTURED_COLLABORATION_SCHEMA_VERSION_V1.to_string(),
            record_id: format!("task_board_entry:{}", row.wp_id),
            record_kind: "task_board_entry".to_string(),
            project_profile_kind: boundary.project_profile_kind,
            profile_extension: boundary.profile_extension.clone(),
            updated_at: row.updated_at,
            mirror_state,
            authority_refs: vec![runtime_paths.work_packet_packet_display(&row.wp_id)],
            evidence_refs: task_board_entry_evidence_refs(runtime_paths, &row.wp_id),
            mirror_contract: mirror_contract.clone(),
            workflow_state_family,
            queue_reason_code,
            allowed_action_ids: allowed_action_ids.clone(),
            transition_rule_ids: locus::transition_rule_ids_for_family(workflow_state_family),
            queue_automation_rule_ids: locus::queue_automation_rule_ids_for_reason(
                queue_reason_code,
            ),
            executor_eligibility_policy_ids: locus::executor_eligibility_policy_ids_for_family(
                workflow_state_family,
            ),
            task_board_id: task_board_id.clone(),
            work_packet_id: row.wp_id.clone(),
            lane_id,
            display_order,
            view_ids: vec![view_id.clone()],
            token,
            status: task_board_status_string(status).to_string(),
            summary_ref: runtime_paths.work_packet_summary_display(&row.wp_id),
            closeout_badge: if boundary.project_profile_kind
                == locus::ProjectProfileKind::SoftwareDelivery
            {
                build_software_delivery_closeout_badge_from_disk(runtime_paths, &row.wp_id)
            } else {
                None
            },
        };
        authoritative_entry_truths.push((
            row.wp_id.clone(),
            workflow_state_family,
            queue_reason_code,
            allowed_action_ids,
        ));
        entries.push(entry);
    }
    let task_board_profile_kind =
        aggregate_project_profile_kind(entries.iter().map(|entry| entry.project_profile_kind));
    let task_board_profile_extension =
        aggregate_profile_extension(entries.iter().map(|entry| entry.profile_extension.clone()));

    let index = locus::task_board::TaskBoardIndexV1 {
        schema_id: TASK_BOARD_INDEX_SCHEMA_ID.to_string(),
        schema_version: locus::STRUCTURED_COLLABORATION_SCHEMA_VERSION_V1.to_string(),
        record_id: TASK_BOARD_INDEX_RECORD_ID.to_string(),
        record_kind: "task_board_index".to_string(),
        project_profile_kind: task_board_profile_kind,
        profile_extension: task_board_profile_extension.clone(),
        updated_at: generated_at.clone(),
        mirror_state,
        authority_refs: vec![runtime_paths.task_board_index_display()],
        evidence_refs: vec![runtime_paths.task_board_index_display()],
        mirror_contract: mirror_contract.clone(),
        task_board_id: task_board_id.clone(),
        generated_at: generated_at.clone(),
        view_ids: vec![view_id.clone()],
        rows: entries.clone(),
    };

    let lane_ids = [
        locus::TaskBoardStatus::Unknown,
        locus::TaskBoardStatus::Ready,
        locus::TaskBoardStatus::InProgress,
        locus::TaskBoardStatus::Blocked,
        locus::TaskBoardStatus::Gated,
        locus::TaskBoardStatus::Done,
        locus::TaskBoardStatus::Cancelled,
    ]
    .into_iter()
    .map(|status| locus::task_board::lane_id_for_status(status).to_string())
    .collect::<Vec<_>>();

    let view = locus::task_board::TaskBoardViewV1 {
        schema_id: TASK_BOARD_VIEW_SCHEMA_ID.to_string(),
        schema_version: locus::STRUCTURED_COLLABORATION_SCHEMA_VERSION_V1.to_string(),
        record_id: format!("task_board_view:{view_id}"),
        record_kind: "task_board_view".to_string(),
        project_profile_kind: task_board_profile_kind,
        profile_extension: task_board_profile_extension,
        updated_at: generated_at.clone(),
        mirror_state,
        authority_refs: vec![runtime_paths.task_board_view_display(&view_id)],
        evidence_refs: vec![runtime_paths.task_board_view_display(&view_id)],
        mirror_contract,
        task_board_id,
        view_id: view_id.clone(),
        generated_at,
        lane_ids,
        rows: entries.clone(),
    };

    let mut validation = locus::StructuredCollaborationValidationResult::success(
        locus::StructuredCollaborationRecordFamily::TaskBoardIndex,
    );
    for (entry, authoritative_truth) in entries.iter().zip(authoritative_entry_truths.iter()) {
        let entry_value =
            serde_json::to_value(entry).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
        let mut entry_validation = locus::validate_structured_collaboration_record(
            locus::StructuredCollaborationRecordFamily::TaskBoardEntry,
            &entry_value,
        );
        let invalid_entry_authority_refs =
            runtime_paths.invalid_runtime_authority_refs(&entry.authority_refs);
        if !invalid_entry_authority_refs.is_empty() {
            entry_validation.push_issue(
                locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
                "authority_refs",
                Some(runtime_paths.governance_root_display()),
                Some(invalid_entry_authority_refs.join(",")),
                "task-board entry authority_refs must stay within the product-runtime .handshake/gov boundary",
            );
        }
        entry_validation.merge(
            locus::task_board::validate_task_board_entry_authoritative_fields(
                entry,
                &authoritative_truth.0,
                authoritative_truth.1,
                authoritative_truth.2,
                &authoritative_truth.3,
            ),
        );
        // MT-002 v02.181: software-delivery overlay runtime truth specialization.
        // For software_delivery entries, additionally enforce the canonical
        // projection-surface authority contract; the helper is a no-op for
        // non-software_delivery entries so it is safe to call unconditionally.
        entry_validation.merge(
            locus::task_board::enforce_software_delivery_task_board_projection_authority(
                entry,
                &authoritative_truth.0,
                authoritative_truth.1,
                authoritative_truth.2,
                authoritative_truth.3.clone(),
            ),
        );
        validation.merge(entry_validation);
    }

    let index_value =
        serde_json::to_value(&index).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let mut index_validation = locus::validate_structured_collaboration_record(
        locus::StructuredCollaborationRecordFamily::TaskBoardIndex,
        &index_value,
    );
    let invalid_index_authority_refs =
        runtime_paths.invalid_runtime_authority_refs(&index.authority_refs);
    if !invalid_index_authority_refs.is_empty() {
        index_validation.push_issue(
            locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_index_authority_refs.join(",")),
            "task-board index authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }
    validation.merge(index_validation);

    let view_value =
        serde_json::to_value(&view).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let mut view_validation = locus::validate_structured_collaboration_record(
        locus::StructuredCollaborationRecordFamily::TaskBoardView,
        &view_value,
    );
    let invalid_view_authority_refs =
        runtime_paths.invalid_runtime_authority_refs(&view.authority_refs);
    if !invalid_view_authority_refs.is_empty() {
        view_validation.push_issue(
            locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_view_authority_refs.join(",")),
            "task-board view authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }
    validation.merge(view_validation);
    if !validation.ok {
        return Err(WorkflowError::Terminal(
            serde_json::to_string(&validation).unwrap_or_else(|_| {
                "structured collaboration validation failed for task-board projection".to_string()
            }),
        ));
    }

    ensure_dir(
        &runtime_paths.task_board_projection_dir(),
        "task board projection dir",
    )?;
    ensure_dir(
        &runtime_paths.task_board_views_dir(),
        "task board views dir",
    )?;
    write_json_atomic(
        runtime_paths.workspace_root(),
        &runtime_paths.task_board_index_path(),
        &index_value,
    )?;
    write_json_atomic(
        runtime_paths.workspace_root(),
        &runtime_paths.task_board_view_path(&view_id),
        &view_value,
    )?;

    Ok(validation)
}

async fn materialize_structured_collaboration_artifacts(
    state: &AppState,
    op: &locus::LocusOperation,
) -> Result<(), WorkflowError> {
    let runtime_paths = RuntimeGovernancePaths::resolve().map_err(|err| {
        WorkflowError::Terminal(format!(
            "failed to resolve runtime governance paths for artifact emission: {err}"
        ))
    })?;
    let db = state.storage.as_ref();
    ensure_structured_collaboration_artifact_support(db)?;

    match op {
        locus::LocusOperation::CreateWp(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::UpdateWp(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::GateWp(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
                let activation_passed = params.gate == locus::LocusGateKind::PreWork
                    && params.result.status == locus::GateStatusKind::Pass;
                if activation_passed {
                    emit_gov_work_packet_activated_event(state, &runtime_paths, &work_packet)
                        .await?;
                }
                let gate_event = workflow_mirror_gate_transition_event(
                    &runtime_paths,
                    &work_packet,
                    params.gate,
                )?;
                record_event_required(state, gate_event).await?;
                append_workflow_spec_session_log_entries(
                    state.surreal.clone(),
                    state.flight_recorder.clone(),
                    &runtime_paths,
                    &work_packet,
                    params.gate,
                    activation_passed,
                )
                .await?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::CloseWp(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::DeleteWp(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::RegisterMts(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            let micro_tasks = list_tracked_micro_tasks_for_artifacts(db, &params.wp_id).await?;
            for micro_task in &micro_tasks {
                emit_micro_task_artifacts(&runtime_paths, micro_task)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::StartMt(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            if let Some(micro_task) =
                load_tracked_micro_task_for_artifacts(db, &params.wp_id, &params.mt_id).await?
            {
                emit_micro_task_artifacts(&runtime_paths, &micro_task)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::RecordIteration(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            if let Some(micro_task) =
                load_tracked_micro_task_for_artifacts(db, &params.wp_id, &params.mt_id).await?
            {
                emit_micro_task_artifacts(&runtime_paths, &micro_task)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::CompleteMt(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            if let Some(micro_task) =
                load_tracked_micro_task_for_artifacts(db, &params.wp_id, &params.mt_id).await?
            {
                emit_micro_task_artifacts(&runtime_paths, &micro_task)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::BindSession(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            if let Some(micro_task) =
                load_tracked_micro_task_for_artifacts(db, &params.wp_id, &params.mt_id).await?
            {
                emit_micro_task_artifacts(&runtime_paths, &micro_task)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::UnbindSession(params) => {
            if let Some(work_packet) =
                load_tracked_work_packet_for_artifacts(db, &params.wp_id).await?
            {
                emit_work_packet_artifacts(&runtime_paths, &work_packet)?;
            }
            if let Some(micro_task) =
                load_tracked_micro_task_for_artifacts(db, &params.wp_id, &params.mt_id).await?
            {
                emit_micro_task_artifacts(&runtime_paths, &micro_task)?;
            }
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        locus::LocusOperation::SyncTaskBoard(_) => {
            emit_task_board_projection_artifacts(db, &runtime_paths).await?;
        }
        _ => {}
    }

    Ok(())
}

fn governance_mode_to_routing_policy(
    governance_mode: crate::role_mailbox::GovernanceMode,
) -> locus::RoutingPolicy {
    match governance_mode {
        crate::role_mailbox::GovernanceMode::GovStrict => locus::RoutingPolicy::GovStrict,
        crate::role_mailbox::GovernanceMode::GovStandard => locus::RoutingPolicy::GovStandard,
        crate::role_mailbox::GovernanceMode::GovLight => locus::RoutingPolicy::GovLight,
    }
}

fn routing_policy_to_governance_mode(
    routing: locus::RoutingPolicy,
) -> Option<crate::role_mailbox::GovernanceMode> {
    match routing {
        locus::RoutingPolicy::GovStrict => Some(crate::role_mailbox::GovernanceMode::GovStrict),
        locus::RoutingPolicy::GovStandard => Some(crate::role_mailbox::GovernanceMode::GovStandard),
        locus::RoutingPolicy::GovLight => Some(crate::role_mailbox::GovernanceMode::GovLight),
        locus::RoutingPolicy::GovNone => None,
    }
}

fn workflow_runtime_artifact_handle(path: &str) -> ArtifactHandle {
    ArtifactHandle::new(Uuid::now_v7(), path.to_string())
}

fn workflow_mirror_verdict_label(verdict: Option<locus::WorkflowMirrorVerdict>) -> &'static str {
    match verdict {
        Some(locus::WorkflowMirrorVerdict::Pass) => "PASS",
        Some(locus::WorkflowMirrorVerdict::Fail) => "FAIL",
        None => "NONE",
    }
}

fn workflow_mirror_gate_name(gate: locus::LocusGateKind) -> &'static str {
    match gate {
        locus::LocusGateKind::PreWork => "PRE_WORK",
        locus::LocusGateKind::PostWork => "POST_WORK",
    }
}

fn workflow_mirror_gate_role(validated_by: Option<&str>) -> &'static str {
    match validated_by.map(str::trim) {
        Some("operator") => "operator",
        Some("orchestrator") => "orchestrator",
        Some("coder") => "coder",
        Some("validator") | Some("wp_validator") | Some("integration_validator") => "validator",
        _ => "system",
    }
}

fn workflow_mirror_event_idempotency_key(
    prefix: &str,
    subject: &str,
    seed: &Value,
) -> Result<String, WorkflowError> {
    let hash = json_sha256(seed)?;
    Ok(format!("{prefix}:{subject}:{}", &hash[..16]))
}

fn workflow_mirror_gate_transition_event(
    runtime_paths: &RuntimeGovernancePaths,
    work_packet: &locus::TrackedWorkPacket,
    gate: locus::LocusGateKind,
) -> Result<FlightRecorderEvent, WorkflowError> {
    let gate_status = match gate {
        locus::LocusGateKind::PreWork => &work_packet.governance.gates.pre_work,
        locus::LocusGateKind::PostWork => &work_packet.governance.gates.post_work,
    };
    let gate_name = workflow_mirror_gate_name(gate);
    let gate_state_ref = runtime_paths.validator_gate_display(&work_packet.wp_id);
    let mut seed = json!({
        "type": "gov_gate_transition",
        "event_id": "FR-EVT-GOV-GATES-001",
        "spec_id": work_packet.governance.spec_session_id.clone(),
        "work_packet_id": work_packet.wp_id.clone(),
        "role": workflow_mirror_gate_role(gate_status.validated_by.as_deref()),
        "gate_kind": "validator",
        "gate": gate_name,
        "gate_state_ref": gate_state_ref,
    });
    if let Some(verdict) = gate_status_summary_verdict(&work_packet.governance.gates) {
        seed.as_object_mut()
            .expect("seed payload must be object")
            .insert(
                "verdict".to_string(),
                Value::String(workflow_mirror_verdict_label(Some(verdict)).to_string()),
            );
    }
    let idempotency_key =
        workflow_mirror_event_idempotency_key("gov_gate_transition", &work_packet.wp_id, &seed)?;
    seed.as_object_mut()
        .expect("seed payload must be object")
        .insert(
            "idempotency_key".to_string(),
            Value::String(idempotency_key),
        );

    Ok(FlightRecorderEvent::new(
        FlightRecorderEventType::GovGateTransition,
        FlightRecorderActor::System,
        Uuid::now_v7(),
        seed,
    )
    .with_actor_id("workflow:governance_workflow_mirror_sync"))
}

fn workflow_spec_session_log_requests(
    runtime_paths: &RuntimeGovernancePaths,
    work_packet: &locus::TrackedWorkPacket,
    gate: locus::LocusGateKind,
    include_activation: bool,
) -> Vec<crate::role_mailbox::AppendWorkflowSpecSessionLogRequest> {
    let Some(spec_id) = work_packet.governance.spec_session_id.clone() else {
        return Vec::new();
    };
    let Some(governance_mode) = routing_policy_to_governance_mode(work_packet.governance.routing)
    else {
        return Vec::new();
    };

    let task_board_id = canonical_task_board_id();
    let mut requests = Vec::new();
    if include_activation {
        if let Some(activation) =
            build_workflow_mirror_activation_artifact(runtime_paths, work_packet, &task_board_id)
        {
            requests.push(crate::role_mailbox::AppendWorkflowSpecSessionLogRequest {
                spec_id: spec_id.clone(),
                task_board_id: task_board_id.clone(),
                work_packet_id: Some(work_packet.wp_id.clone()),
                governance_mode,
                actor: "workflow:governance_workflow_mirror_activation".to_string(),
                event_type: "workflow_stub_activation".to_string(),
                summary: format!(
                    "workflow_stub_activation wp={} base_wp={} traceability_ref={}",
                    activation.work_packet_id, activation.base_wp_id, activation.traceability_ref
                ),
                linked_artifacts: vec![workflow_runtime_artifact_handle(
                    &activation.traceability_ref,
                )],
            });
        }
    }

    let gate_summary =
        build_workflow_mirror_gate_summary(runtime_paths, work_packet, &task_board_id);
    requests.push(crate::role_mailbox::AppendWorkflowSpecSessionLogRequest {
        spec_id,
        task_board_id,
        work_packet_id: Some(work_packet.wp_id.clone()),
        governance_mode,
        actor: "workflow:governance_workflow_mirror_sync".to_string(),
        event_type: "workflow_gate_transition".to_string(),
        summary: format!(
            "workflow_gate_transition wp={} gate={} verdict={} gate_state_ref={}",
            work_packet.wp_id,
            workflow_mirror_gate_name(gate),
            workflow_mirror_verdict_label(gate_summary.verdict),
            gate_summary.gate_state_ref
        ),
        linked_artifacts: vec![workflow_runtime_artifact_handle(
            &gate_summary.gate_state_ref,
        )],
    });

    requests
}

async fn append_workflow_spec_session_log_entries(
    storage: crate::storage::surreal::SurrealStorage,
    flight_recorder: Arc<dyn crate::flight_recorder::FlightRecorder>,
    runtime_paths: &RuntimeGovernancePaths,
    work_packet: &locus::TrackedWorkPacket,
    gate: locus::LocusGateKind,
    include_activation: bool,
) -> Result<(), WorkflowError> {
    let requests =
        workflow_spec_session_log_requests(runtime_paths, work_packet, gate, include_activation);
    if requests.is_empty() {
        return Ok(());
    }

    let mailbox = crate::role_mailbox::RoleMailbox::new_for_root(
        runtime_paths.workspace_root().to_path_buf(),
        storage,
        flight_recorder,
    )
    .map_err(|err| {
        WorkflowError::Terminal(format!(
            "failed to open workflow spec session log mailbox: {err}"
        ))
    })?;

    for request in requests {
        mailbox
            .append_workflow_spec_session_log(request)
            .await
            .map_err(|err| {
                WorkflowError::Terminal(format!(
                    "failed to append workflow spec session log entry: {err}"
                ))
            })?;
    }

    Ok(())
}

fn json_pointer_value<'a>(value: &'a Value, pointers: &[&str]) -> Option<&'a Value> {
    pointers.iter().find_map(|pointer| value.pointer(pointer))
}

fn json_pointer_string(value: &Value, pointers: &[&str]) -> Option<String> {
    json_pointer_value(value, pointers)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn json_pointer_vec_string(value: &Value, pointers: &[&str]) -> Option<Vec<String>> {
    json_pointer_value(value, pointers).and_then(|value| {
        value.as_array().map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
    })
}

fn json_pointer_enum<T>(value: &Value, pointers: &[&str]) -> Option<T>
where
    T: serde::de::DeserializeOwned,
{
    json_pointer_value(value, pointers)
        .cloned()
        .and_then(|raw| serde_json::from_value(raw).ok())
}

fn build_spec_router_locus_create_wp_params(
    raw_inputs: &Value,
    governance_mode: crate::role_mailbox::GovernanceMode,
) -> Result<Option<locus::LocusCreateWpParams>, WorkflowError> {
    if let Some(explicit) = json_pointer_value(raw_inputs, &["/locus_create_wp"]) {
        let params: locus::LocusCreateWpParams =
            serde_json::from_value(explicit.clone()).map_err(|err| {
                WorkflowError::Terminal(format!("invalid locus_create_wp payload: {err}"))
            })?;
        return Ok(Some(params));
    }

    let wp_id = match json_pointer_string(
        raw_inputs,
        &["/wp_id", "/routing_result/wp_id", "/work_packet/wp_id"],
    ) {
        Some(value) => value,
        None => return Ok(None),
    };
    let title = match json_pointer_string(
        raw_inputs,
        &[
            "/title",
            "/spec_intent/title",
            "/routing_result/spec_intent/title",
            "/work_packet/title",
        ],
    ) {
        Some(value) => value,
        None => return Ok(None),
    };
    let description = match json_pointer_string(
        raw_inputs,
        &[
            "/description",
            "/spec_intent/description",
            "/routing_result/spec_intent/description",
            "/work_packet/description",
        ],
    ) {
        Some(value) => value,
        None => return Ok(None),
    };
    let task_packet_path = match json_pointer_string(
        raw_inputs,
        &[
            "/task_packet_path",
            "/routing_result/task_packet_path",
            "/work_packet/task_packet_path",
        ],
    ) {
        Some(value) => Some(value),
        None => return Ok(None),
    };

    let priority = json_pointer_value(
        raw_inputs,
        &[
            "/priority",
            "/routing_result/priority",
            "/work_packet/priority",
        ],
    )
    .and_then(Value::as_u64)
    .map(|value| value.min(4) as u8)
    .unwrap_or(2);
    let kind = json_pointer_enum(
        raw_inputs,
        &[
            "/type",
            "/kind",
            "/routing_result/type",
            "/routing_result/kind",
            "/work_packet/type",
            "/work_packet/kind",
        ],
    )
    .unwrap_or(locus::WorkPacketType::Feature);
    let phase = json_pointer_enum(
        raw_inputs,
        &["/phase", "/routing_result/phase", "/work_packet/phase"],
    )
    .unwrap_or(locus::WorkPacketPhase::Phase1);
    let routing = json_pointer_enum(
        raw_inputs,
        &[
            "/routing",
            "/routing_result/routing",
            "/work_packet/routing",
        ],
    )
    .unwrap_or_else(|| governance_mode_to_routing_policy(governance_mode));
    let assignee = json_pointer_string(
        raw_inputs,
        &[
            "/assignee",
            "/routing_result/assignee",
            "/work_packet/assignee",
        ],
    );
    let labels = json_pointer_vec_string(
        raw_inputs,
        &["/labels", "/routing_result/labels", "/work_packet/labels"],
    );
    let reporter = json_pointer_string(
        raw_inputs,
        &[
            "/reporter",
            "/routing_result/reporter",
            "/work_packet/reporter",
        ],
    )
    .unwrap_or_else(|| "spec_router".to_string());
    let spec_session_id = json_pointer_string(
        raw_inputs,
        &[
            "/spec_session_id",
            "/session_id",
            "/routing_result/spec_session_id",
            "/routing_result/session_id",
            "/work_packet/spec_session_id",
        ],
    );
    Ok(Some(locus::LocusCreateWpParams {
        wp_id,
        title,
        description,
        priority,
        kind,
        phase,
        routing,
        task_packet_path,
        assignee,
        labels,
        spec_session_id,
        reporter,
    }))
}

// Static labels survive the publication worker boundary without exposing request data.
macro_rules! spec_router_stage {
    ($stage:literal) => {
    };
}

async fn run_child_locus_operation(
    state: &AppState,
    parent_job: &AiJob,
    protocol_id: &str,
    job_inputs: Value,
) -> Result<Option<Value>, WorkflowError> {
    spec_router_stage!("child.create");
    let child_job = state
        .storage
        .create_ai_job(crate::storage::NewAiJob {
            trace_id: parent_job.trace_id,
            job_kind: JobKind::LocusOperation,
            protocol_id: protocol_id.to_string(),
            profile_id: "default".to_string(),
            capability_profile_id: "Coder".to_string(),
            access_mode: parent_job.access_mode.clone(),
            safety_mode: parent_job.safety_mode.clone(),
            // MT-158: under an account session the child is written by the record user, so it
            // carries the parent's authorized workspace (fn::mt154_job_access); root/system runs
            // keep the previous unbound child.
            entity_refs: if crate::storage::surreal::current_record_user_scope().is_some() {
                parent_job
                    .entity_refs
                    .iter()
                    .filter(|entity| entity.entity_kind == "workspace")
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            },
            planned_operations: Vec::new(),
            status_reason: "queued".to_string(),
            metrics: crate::storage::JobMetrics::zero(),
            job_inputs: Some(job_inputs),
        })
        .await?;

    let child_job_id = child_job.job_id;
    spec_router_stage!("child.start");
    start_workflow_for_job_boxed(state, child_job).await?;

    spec_router_stage!("child.read");
    let child_job = state.storage.get_ai_job(&child_job_id.to_string()).await?;
    match child_job.state {
        JobState::Completed | JobState::CompletedWithIssues => Ok(child_job.job_outputs),
        _ => Err(WorkflowError::Terminal(format!(
            "child locus operation {protocol_id} finished in state {}: {}",
            child_job.state.as_str(),
            child_job.error_message.unwrap_or(child_job.status_reason),
        ))),
    }
}

async fn submit_locus_create_wp(
    state: &AppState,
    parent_job: &AiJob,
    params: locus::LocusCreateWpParams,
) -> Result<(), WorkflowError> {
    run_child_locus_operation(
        state,
        parent_job,
        "locus_create_wp_v1",
        serde_json::to_value(params).map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    )
    .await?;
    Ok(())
}

async fn submit_locus_register_mts(
    state: &AppState,
    parent_job: &AiJob,
    params: locus::LocusRegisterMtsParams,
) -> Result<(), WorkflowError> {
    run_child_locus_operation(
        state,
        parent_job,
        "locus_register_mts_v1",
        serde_json::to_value(params).map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    )
    .await?;
    Ok(())
}

async fn execute_locus_register_mts(
    db: &(impl StructuredCollaborationStore + ?Sized),
    params: locus::LocusRegisterMtsParams,
) -> Result<Value, WorkflowError> {
    let normalized = normalize_locus_register_mts_params(params)?;
    let runtime_paths = RuntimeGovernancePaths::resolve().map_err(|e| {
        WorkflowError::Terminal(format!(
            "failed to resolve runtime governance paths for micro-task registry: {e}"
        ))
    })?;
    let wp_id = normalized.wp_id.clone();
    let mt_ids = normalized
        .micro_tasks
        .iter()
        .map(|tracked_mt| tracked_mt.mt_id.clone())
        .collect::<Vec<_>>();
    let payload = db
        .execute_locus_operation(locus::LocusOperation::RegisterMts(normalized))
        .await
        .map_err(WorkflowError::from)?;
    for mt_id in mt_ids {
        emit_runtime_structured_micro_task_artifacts(&runtime_paths, db, &wp_id, &mt_id).await?;
    }
    Ok(payload)
}

async fn execute_locus_micro_task_operation(
    db: &(impl StructuredCollaborationStore + ?Sized),
    op: locus::LocusOperation,
) -> Result<Value, WorkflowError> {
    let runtime_paths = RuntimeGovernancePaths::resolve().map_err(|e| {
        WorkflowError::Terminal(format!(
            "failed to resolve runtime governance paths for micro-task registry: {e}"
        ))
    })?;
    let (wp_id, mt_id) = match &op {
        locus::LocusOperation::StartMt(params) => (params.wp_id.clone(), params.mt_id.clone()),
        locus::LocusOperation::BindSession(params) => (params.wp_id.clone(), params.mt_id.clone()),
        locus::LocusOperation::UnbindSession(params) => {
            (params.wp_id.clone(), params.mt_id.clone())
        }
        locus::LocusOperation::RecordIteration(params) => {
            (params.wp_id.clone(), params.mt_id.clone())
        }
        locus::LocusOperation::CompleteMt(params) => (params.wp_id.clone(), params.mt_id.clone()),
        _ => {
            return Err(WorkflowError::Terminal(
                "micro-task structured registry wrapper received non-micro-task operation"
                    .to_string(),
            ));
        }
    };
    let payload = db.execute_locus_operation(op).await?;
    emit_runtime_structured_micro_task_artifacts(&runtime_paths, db, &wp_id, &mt_id).await?;
    Ok(payload)
}

async fn execute_locus_work_packet_operation(
    db: &(impl StructuredCollaborationStore + ?Sized),
    op: locus::LocusOperation,
) -> Result<Value, WorkflowError> {
    let runtime_paths = RuntimeGovernancePaths::resolve().map_err(|e| {
        WorkflowError::Terminal(format!(
            "failed to resolve runtime governance paths for work-packet registry: {e}"
        ))
    })?;
    let (wp_id, kind_hint) = match &op {
        locus::LocusOperation::CreateWp(params) => (params.wp_id.clone(), Some(params.kind)),
        locus::LocusOperation::UpdateWp(params) => (params.wp_id.clone(), None),
        locus::LocusOperation::GateWp(params) => (params.wp_id.clone(), None),
        locus::LocusOperation::CloseWp(params) => (params.wp_id.clone(), None),
        locus::LocusOperation::DeleteWp(params) => (params.wp_id.clone(), None),
        _ => {
            return Err(WorkflowError::Terminal(
                "work-packet structured registry wrapper received non-work-packet operation"
                    .to_string(),
            ));
        }
    };
    let payload = db.execute_locus_operation(op).await?;
    emit_runtime_structured_work_packet_artifacts(&runtime_paths, db, &wp_id, kind_hint).await?;
    Ok(payload)
}

async fn emit_runtime_structured_work_packet_artifacts(
    runtime_paths: &RuntimeGovernancePaths,
    db: &(impl StructuredCollaborationStore + ?Sized),
    wp_id: &str,
    kind_hint: Option<locus::WorkPacketType>,
) -> Result<(), WorkflowError> {
    let workspace_root = runtime_paths.workspace_root().to_path_buf();
    let packet_path = runtime_paths.work_packet_packet_path(wp_id);
    let summary_path = runtime_paths.work_packet_summary_path(wp_id);
    let summary_display = runtime_paths.work_packet_summary_display(wp_id);
    let mut tracked_wp =
        load_tracked_work_packet_from_store(runtime_paths, db, wp_id, kind_hint).await?;
    let note_refs = emit_work_packet_notes(runtime_paths, &tracked_wp)?;
    let overlay_refs = emit_workflow_mirror_artifacts(runtime_paths, &mut tracked_wp)?;
    tracked_wp.evidence_refs.extend(overlay_refs);
    tracked_wp.evidence_refs = dedupe_sort_strings(tracked_wp.evidence_refs);
    tracked_wp.metadata["structured_collaboration_summary_path"] = Value::String(summary_display);
    let summary_value = build_structured_work_packet_summary_value(&tracked_wp)?;
    tracked_wp.metadata["structured_collaboration_summary"] = summary_value.clone();
    let mut detail_packet =
        build_structured_work_packet_packet(runtime_paths, &tracked_wp, note_refs.clone());
    let mut detail_value =
        serde_json::to_value(&detail_packet).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    if let Some(profile_extension) = tracked_wp.profile_extension.clone() {
        detail_value["profile_extension"] = profile_extension;
    }

    let mut validation = locus::validate_structured_collaboration_record(
        locus::StructuredCollaborationRecordFamily::WorkPacketPacket,
        &detail_value,
    );
    let invalid_detail_authority_refs =
        runtime_paths.invalid_runtime_authority_refs(&tracked_wp.authority_refs);
    if !invalid_detail_authority_refs.is_empty() {
        validation.push_issue(
            locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_detail_authority_refs.join(",")),
            "work-packet authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }

    let mut summary_validation = locus::validate_structured_collaboration_summary_join(
        locus::StructuredCollaborationRecordFamily::WorkPacketPacket,
        &detail_value,
        locus::StructuredCollaborationRecordFamily::WorkPacketSummary,
        &summary_value,
    );
    let summary_authority_refs =
        structured_collaboration_string_vec(summary_value.get("authority_refs"));
    let invalid_summary_authority_refs =
        runtime_paths.invalid_runtime_authority_refs(&summary_authority_refs);
    if !invalid_summary_authority_refs.is_empty() {
        summary_validation.push_issue(
            locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_summary_authority_refs.join(",")),
            "work-packet summary authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }
    validation.merge(summary_validation);

    // MT-003 v02.181: software-delivery closeout truth check on the
    // runtime work-packet emitter path so that a closeout-relevant
    // software_delivery WP cannot be written to disk through
    // execute_locus_work_packet_operation without canonical gate evidence
    // and owner-of-record authority.
    if let Ok(summary_struct) =
        serde_json::from_value::<locus::StructuredCollaborationSummaryV1>(summary_value.clone())
    {
        validation.merge(locus::validate_software_delivery_closeout_canonical_truth(
            &summary_struct,
            runtime_paths,
        ));
    }

    tracked_wp.metadata["structured_collaboration_validation"] =
        serde_json::to_value(&validation).map_err(|e| WorkflowError::Terminal(e.to_string()))?;

    detail_packet = build_structured_work_packet_packet(runtime_paths, &tracked_wp, note_refs);
    let detail_value =
        serde_json::to_value(&detail_packet).map_err(|e| WorkflowError::Terminal(e.to_string()))?;

    finalize_runtime_structured_work_packet_writes(
        runtime_paths,
        &workspace_root,
        wp_id,
        &validation,
        &summary_value,
        &detail_value,
    )?;

    Ok(())
}

/// MT-003 v02.181: production wrapper for runtime structured work-packet
/// artifact writes that keeps the closeout posture artifact consistent with
/// the validation gate.
///
/// Validation FAILURE (`validation.ok == false`): the artifact batch is
/// rejected. The wrapper unconditionally clears any pre-existing
/// `<gov_root>/work_packets/<wp_id>/closeout_posture.json` before
/// returning `WorkflowError::Terminal`. This guarantees:
/// - no NEW closeout posture is written for an invalid/unpublished
///   artifact batch (even when canonical gate/owner are still valid and
///   `derive_software_delivery_closeout_posture` would have produced
///   `Some`); and
/// - any STALE closeout posture from a prior canonical state is removed
///   even when the canonical loses record-id-bound gate/owner truth.
/// Packet.json and summary.json writes are skipped.
///
/// Validation SUCCESS (`validation.ok == true`): the wrapper runs the
/// normal write-or-remove `apply_software_delivery_closeout_posture_lifecycle`
/// (so the on-disk posture matches canonical truth), then writes
/// packet.json and summary.json via `write_json_atomic`.
pub fn finalize_runtime_structured_work_packet_writes(
    runtime_paths: &RuntimeGovernancePaths,
    workspace_root: &Path,
    wp_id: &str,
    validation: &locus::StructuredCollaborationValidationResult,
    summary_value: &Value,
    detail_value: &Value,
) -> Result<(), WorkflowError> {
    if !validation.ok {
        let posture_path = runtime_paths.work_packet_closeout_posture_path(wp_id);
        if posture_path.exists() {
            fs::remove_file(&posture_path).map_err(|e| {
                WorkflowError::Terminal(format!(
                    "failed to remove closeout posture artifact at {} during validation failure: {e}",
                    posture_path.display()
                ))
            })?;
        }
        let surface_path = runtime_paths.work_packet_projection_surface_path(wp_id);
        if surface_path.exists() {
            fs::remove_file(&surface_path).map_err(|e| {
                WorkflowError::Terminal(format!(
                    "failed to remove projection surface artifact at {} during validation failure: {e}",
                    surface_path.display()
                ))
            })?;
        }
        let lifecycle_path = runtime_paths.workflow_run_record_path(wp_id);
        if lifecycle_path.exists() {
            fs::remove_file(&lifecycle_path).map_err(|e| {
                WorkflowError::Terminal(format!(
                    "failed to remove software-delivery workflow run lifecycle record at {} during validation failure: {e}",
                    lifecycle_path.display()
                ))
            })?;
        }
        return Err(WorkflowError::Terminal(
            serde_json::to_string(validation).unwrap_or_else(|_| {
                "structured collaboration validation failed for work-packet registry".to_string()
            }),
        ));
    }

    apply_software_delivery_closeout_posture_lifecycle(
        runtime_paths,
        workspace_root,
        wp_id,
        summary_value,
    )?;
    apply_software_delivery_workflow_run_lifecycle(
        runtime_paths,
        workspace_root,
        wp_id,
        summary_value,
    )?;
    apply_software_delivery_projection_surface_lifecycle(
        runtime_paths,
        workspace_root,
        wp_id,
        summary_value,
    )?;

    let packet_path = runtime_paths.work_packet_packet_path(wp_id);
    let summary_path = runtime_paths.work_packet_summary_path(wp_id);
    write_json_atomic(workspace_root, &packet_path, detail_value)?;
    write_json_atomic(workspace_root, &summary_path, summary_value)?;
    Ok(())
}

/// MT-004 v02.181: build the software-delivery projection surface with
/// canonical overlay extension records (claim/lease and queued
/// instructions) and the derived workflow binding lifecycle state.
///
/// This is the production wrapper that DCC, Task Board, and Role Mailbox
/// projection layers MUST call when building software-delivery projections.
/// It enforces the spec invariants (`approval_wait` requires unresolved
/// governed actions, `validation_wait` requires active validator-gate
/// records, `closeout_pending` is derived from canonical truth) by
/// delegating to `locus::derive_software_delivery_workflow_binding_state`.
///
/// Returns `None` for non-software_delivery profiles, broken stable-id
/// joins on the optional task-board entry, or foreign-WP overlay records
/// (claim/lease or queued-instruction `work_packet_id` not equal to the
/// canonical `record_id`).
#[allow(clippy::too_many_arguments)]
pub fn build_software_delivery_projection_surface_with_overlay(
    canonical: &locus::StructuredCollaborationSummaryV1,
    workflow_run_id: Option<&str>,
    workflow_binding_id: Option<&str>,
    model_session_id: Option<&str>,
    task_board_entry: Option<&locus::task_board::TaskBoardEntryRecordV1>,
    mailbox_thread_ids: &[String],
    claim_lease: Option<&locus::GovernanceClaimLeaseRecordV1>,
    queued_instructions: &[locus::GovernanceQueuedInstructionRecordV1],
    gate_posture: locus::SoftwareDeliveryBindingGatePosture,
    runtime_paths: &RuntimeGovernancePaths,
) -> Option<locus::SoftwareDeliveryProjectionSurfaceV1> {
    locus::derive_software_delivery_projection_surface_with_overlay(
        canonical,
        workflow_run_id,
        workflow_binding_id,
        model_session_id,
        task_board_entry,
        mailbox_thread_ids,
        claim_lease,
        queued_instructions,
        gate_posture,
        runtime_paths,
    )
}

/// MT-003 v02.181: software-delivery closeout posture artifact lifecycle.
///
/// Writes the derived closeout posture to
/// `<gov_root>/work_packets/<wp_id>/closeout_posture.json` when the
/// canonical summary supports derivation; removes any pre-existing
/// posture artifact when derivation is not supported (non-software_delivery
/// profile, missing canonical record-id-bound gate/owner refs, or summary
/// JSON that fails to deserialize). This guarantees the closeout posture
/// artifact never lingers on the runtime display surface after the
/// canonical authority changes.
///
/// Both runtime work-packet artifact producers
/// (`emit_runtime_structured_work_packet_artifacts` today; future producers
/// MUST share this lifecycle helper) call this function so the artifact
/// state is identical across paths.
pub fn apply_software_delivery_closeout_posture_lifecycle(
    runtime_paths: &RuntimeGovernancePaths,
    workspace_root: &Path,
    wp_id: &str,
    summary_value: &Value,
) -> Result<(), WorkflowError> {
    let posture_path = runtime_paths.work_packet_closeout_posture_path(wp_id);
    let derived =
        serde_json::from_value::<locus::StructuredCollaborationSummaryV1>(summary_value.clone())
            .ok()
            .and_then(|summary_struct| {
                let governed_action_resolution_refs =
                    gather_software_delivery_governed_action_resolution_refs(
                        &summary_struct,
                        runtime_paths,
                    );
                locus::derive_software_delivery_closeout_posture(
                    &summary_struct,
                    runtime_paths,
                    None,
                    &governed_action_resolution_refs,
                )
            });

    match derived {
        Some(posture) => {
            let posture_value = serde_json::to_value(&posture)
                .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
            write_json_atomic(workspace_root, &posture_path, &posture_value)?;
        }
        None => {
            if posture_path.exists() {
                fs::remove_file(&posture_path).map_err(|e| {
                    WorkflowError::Terminal(format!(
                        "failed to remove stale closeout posture artifact at {}: {e}",
                        posture_path.display()
                    ))
                })?;
            }
        }
    }
    Ok(())
}

fn gather_software_delivery_governed_action_resolution_refs(
    summary: &locus::StructuredCollaborationSummaryV1,
    runtime_paths: &RuntimeGovernancePaths,
) -> Vec<String> {
    let mut governed_action_resolution_refs: Vec<String> = summary
        .authority_refs
        .iter()
        .chain(summary.evidence_refs.iter())
        .filter_map(|reference| {
            let normalized = reference.trim();
            if normalized.is_empty() {
                None
            } else if runtime_paths.is_canonical_governance_decision_ref(normalized) {
                Some(normalized.to_string())
            } else {
                None
            }
        })
        .collect();
    if let Ok(bytes) = fs::read(runtime_paths.validator_gate_record_path(&summary.record_id)) {
        if let Ok(gate_record) = serde_json::from_slice::<Value>(&bytes) {
            collect_canonical_governance_decision_refs_from_value(
                &gate_record,
                runtime_paths,
                &mut governed_action_resolution_refs,
            );
        }
    }
    governed_action_resolution_refs.sort();
    governed_action_resolution_refs.dedup();
    governed_action_resolution_refs
}

fn collect_canonical_governance_decision_refs_from_value(
    value: &Value,
    runtime_paths: &RuntimeGovernancePaths,
    out: &mut Vec<String>,
) {
    match value {
        Value::String(reference) => {
            let normalized = reference.trim();
            if runtime_paths.is_canonical_governance_decision_ref(normalized) {
                out.push(normalized.to_string());
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_canonical_governance_decision_refs_from_value(item, runtime_paths, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_canonical_governance_decision_refs_from_value(item, runtime_paths, out);
            }
        }
        _ => {}
    }
}

fn read_software_delivery_projection_surface(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
) -> Option<locus::SoftwareDeliveryProjectionSurfaceV1> {
    let bytes = fs::read(runtime_paths.work_packet_projection_surface_path(wp_id)).ok()?;
    let projection: locus::SoftwareDeliveryProjectionSurfaceV1 =
        serde_json::from_slice(&bytes).ok()?;
    if projection.project_profile_kind != locus::ProjectProfileKind::SoftwareDelivery {
        return None;
    }
    if projection.work_packet_id != wp_id {
        return None;
    }
    Some(projection)
}

fn read_software_delivery_closeout_posture(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
) -> Option<locus::SoftwareDeliveryCloseoutPostureV1> {
    let bytes = fs::read(runtime_paths.work_packet_closeout_posture_path(wp_id)).ok()?;
    let posture: locus::SoftwareDeliveryCloseoutPostureV1 = serde_json::from_slice(&bytes).ok()?;
    if posture.project_profile_kind != locus::ProjectProfileKind::SoftwareDelivery {
        return None;
    }
    if posture.work_packet_id != wp_id {
        return None;
    }
    Some(posture)
}

fn build_software_delivery_closeout_badge_from_disk(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
) -> Option<locus::task_board::SoftwareDeliveryCloseoutProjectionBadgeV1> {
    let projection = read_software_delivery_projection_surface(runtime_paths, wp_id)?;
    let posture = read_software_delivery_closeout_posture(runtime_paths, wp_id);
    Some(
        locus::task_board::build_software_delivery_closeout_projection_badge(
            wp_id,
            runtime_paths.work_packet_projection_surface_display(wp_id),
            posture
                .as_ref()
                .map(|_| runtime_paths.work_packet_closeout_posture_display(wp_id)),
            posture.as_ref(),
            projection.workflow_binding_state,
        ),
    )
}

fn build_software_delivery_mailbox_triage_row_from_disk(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
) -> Option<crate::role_mailbox::SoftwareDeliveryOverlayTriageRowV1> {
    let projection = read_software_delivery_projection_surface(runtime_paths, wp_id)?;
    let closeout_badge = build_software_delivery_closeout_badge_from_disk(runtime_paths, wp_id)?;
    crate::role_mailbox::build_software_delivery_overlay_triage_row(&projection, closeout_badge)
}

/// MT-004 v02.181: read canonical software-delivery overlay records for
/// `wp_id` from the runtime governance root. Returns the most recent valid
/// claim/lease record (when present) and all valid queued-instruction
/// records under the `wp_id`-scoped overlay directories. Records with
/// foreign `work_packet_id`, non-software_delivery profile, or unparsable
/// JSON are silently skipped so a single corrupt sidecar cannot block
/// projection emission.
fn read_canonical_software_delivery_overlay_records(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
) -> (
    Option<locus::GovernanceClaimLeaseRecordV1>,
    Vec<locus::GovernanceQueuedInstructionRecordV1>,
) {
    let claim_lease = match fs::read_dir(runtime_paths.claim_lease_dir(wp_id)) {
        Ok(iter) => {
            let mut found: Option<locus::GovernanceClaimLeaseRecordV1> = None;
            for entry in iter.flatten() {
                if entry.path().extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let bytes = match fs::read(entry.path()) {
                    Ok(b) => b,
                    Err(_) => continue,
                };
                let parsed: locus::GovernanceClaimLeaseRecordV1 =
                    match serde_json::from_slice(&bytes) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                if parsed.project_profile_kind != locus::ProjectProfileKind::SoftwareDelivery {
                    continue;
                }
                if parsed.work_packet_id != wp_id {
                    continue;
                }
                match &found {
                    Some(existing) if existing.updated_at >= parsed.updated_at => {}
                    _ => found = Some(parsed),
                }
            }
            found
        }
        Err(_) => None,
    };

    let mut queued: Vec<locus::GovernanceQueuedInstructionRecordV1> =
        match fs::read_dir(runtime_paths.queued_instruction_dir(wp_id)) {
            Ok(iter) => iter
                .flatten()
                .filter(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some("json"))
                .filter_map(|entry| fs::read(entry.path()).ok())
                .filter_map(|bytes| {
                    serde_json::from_slice::<locus::GovernanceQueuedInstructionRecordV1>(&bytes)
                        .ok()
                })
                .filter(|record| {
                    record.project_profile_kind == locus::ProjectProfileKind::SoftwareDelivery
                        && record.work_packet_id == wp_id
                })
                .collect(),
            Err(_) => Vec::new(),
        };
    queued.sort_by(|a, b| a.record_id.cmp(&b.record_id));
    queued.dedup_by(|a, b| a.record_id == b.record_id);

    (claim_lease, queued)
}

/// MT-004 v02.181: read the canonical software-delivery workflow run
/// lifecycle record at `<gov_root>/workflow_runs/<wp_id>.json`. Returns
/// `None` when the record is absent, fails to parse, or does not satisfy
/// the stable-id binding (`work_packet_id` must equal `wp_id` and the
/// project_profile_kind must be SoftwareDelivery). Foreign-WP records are
/// silently skipped so a misplaced sidecar cannot promote phantom workflow
/// lifecycle posture into the projection surface.
fn read_canonical_software_delivery_workflow_run_lifecycle(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
) -> Option<locus::SoftwareDeliveryWorkflowRunLifecycleV1> {
    let path = runtime_paths.workflow_run_record_path(wp_id);
    let bytes = fs::read(&path).ok()?;
    let parsed: locus::SoftwareDeliveryWorkflowRunLifecycleV1 =
        serde_json::from_slice(&bytes).ok()?;
    if parsed.project_profile_kind != locus::ProjectProfileKind::SoftwareDelivery {
        return None;
    }
    if parsed.work_packet_id != wp_id {
        return None;
    }
    Some(parsed)
}

/// MT-004 v02.181: derive the lifecycle gate posture inputs
/// (`has_unresolved_governed_actions`, `workflow_failed`, `workflow_canceled`,
/// `workflow_settled`) from the canonical structured collaboration summary
/// the runtime production path already writes. This is the production source
/// for binding-state derivation; the canonical summary is materialized by
/// `emit_runtime_structured_work_packet_artifacts` on every governed work
/// packet write, so projection emission reaches every spec-mandated binding
/// state without requiring a separate runtime writer.
///
/// Mapping (per Master Spec v02.181 sec 2.6.8.8):
/// - `workflow_canceled` ← canonical `workflow_state_family == Canceled`
///   (terminal user/operator cancellation),
/// - `workflow_settled` ← canonical `workflow_state_family == Archived`
///   (post-close success state distinct from `Done`/`CloseoutPending`),
/// - `workflow_failed` ← canonical
///   `queue_reason_code == BlockedError`
///   (the canonical signal that the work item failed; `BlockedPolicy` and
///   `BlockedCapability` are blocked-but-recoverable and intentionally do
///   not promote the binding to terminal `Failed`),
/// - `has_unresolved_governed_actions` ← canonical `workflow_state_family ==
///   Approval` AND `allowed_action_ids` contains at least one canonical
///   Approval-family governed action (`approve`/`reject`/`await_gate_review`).
fn derive_software_delivery_projection_lifecycle_flags_from_canonical(
    canonical: &locus::StructuredCollaborationSummaryV1,
) -> (bool, bool, bool, bool) {
    let workflow_canceled = canonical.workflow_state_family == locus::WorkflowStateFamily::Canceled;
    let workflow_settled = canonical.workflow_state_family == locus::WorkflowStateFamily::Archived;
    let workflow_failed = matches!(
        canonical.queue_reason_code,
        locus::WorkflowQueueReasonCode::BlockedError
    );
    let has_unresolved_governed_actions = canonical.workflow_state_family
        == locus::WorkflowStateFamily::Approval
        && canonical.allowed_action_ids.iter().any(|id| {
            locus::is_governed_action_id_allowed_for_workflow_family(
                locus::WorkflowStateFamily::Approval,
                id,
            )
        });
    (
        has_unresolved_governed_actions,
        workflow_failed,
        workflow_canceled,
        workflow_settled,
    )
}

/// MT-004 v02.181: build the projection surface gate posture from canonical
/// runtime truth. Lifecycle inputs come from the production-written canonical
/// summary by default (see
/// `derive_software_delivery_projection_lifecycle_flags_from_canonical`).
/// The optional `workflow_run_lifecycle` sidecar at
/// `<gov_root>/workflow_runs/<wp_id>.json` can OVERRIDE individual flags
/// when the runtime workflow engine has explicit lifecycle truth that the
/// canonical summary cannot yet express; absence of the sidecar leaves the
/// canonical-derived values in place. `has_active_validator_gate` is true
/// iff a canonical validator gate record exists for `wp_id`;
/// `has_closeout_posture` is true iff canonical closeout derivation
/// produces a posture for the supplied summary.
fn compute_software_delivery_projection_gate_posture_from_disk(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
    canonical: &locus::StructuredCollaborationSummaryV1,
    workflow_run_lifecycle: Option<&locus::SoftwareDeliveryWorkflowRunLifecycleV1>,
) -> locus::SoftwareDeliveryBindingGatePosture {
    let has_active_validator_gate = runtime_paths.validator_gate_record_path(wp_id).exists();
    let governed_action_resolution_refs =
        gather_software_delivery_governed_action_resolution_refs(canonical, runtime_paths);
    let has_closeout_posture = locus::derive_software_delivery_closeout_posture(
        canonical,
        runtime_paths,
        None,
        &governed_action_resolution_refs,
    )
    .is_some();
    let (canonical_unresolved, canonical_failed, canonical_canceled, canonical_settled) =
        derive_software_delivery_projection_lifecycle_flags_from_canonical(canonical);
    locus::SoftwareDeliveryBindingGatePosture {
        has_unresolved_governed_actions: workflow_run_lifecycle
            .map(|r| r.has_unresolved_governed_actions)
            .unwrap_or(canonical_unresolved),
        has_active_validator_gate,
        has_closeout_posture,
        workflow_failed: workflow_run_lifecycle
            .map(|r| r.workflow_failed)
            .unwrap_or(canonical_failed),
        workflow_canceled: workflow_run_lifecycle
            .map(|r| r.workflow_canceled)
            .unwrap_or(canonical_canceled),
        workflow_settled: workflow_run_lifecycle
            .map(|r| r.workflow_settled)
            .unwrap_or(canonical_settled),
    }
}

/// MT-004 v02.181: pick the canonical stable workflow identifiers for the
/// production projection. Priority is: claim/lease record > first queued
/// instruction (sorted by record_id, matching the deterministic projection
/// emission order) > workflow run lifecycle record. Each identifier is
/// resolved independently so a partial overlay state (e.g. claim/lease
/// without `model_session_id`) can still surface the canonical id from a
/// downstream record. Returns `(workflow_run_id, workflow_binding_id,
/// model_session_id)`.
fn select_software_delivery_projection_stable_ids(
    claim_lease: Option<&locus::GovernanceClaimLeaseRecordV1>,
    queued: &[locus::GovernanceQueuedInstructionRecordV1],
    workflow_run_lifecycle: Option<&locus::SoftwareDeliveryWorkflowRunLifecycleV1>,
) -> (Option<String>, Option<String>, Option<String>) {
    let mut workflow_run_id: Option<String> = None;
    let mut workflow_binding_id: Option<String> = None;
    let mut model_session_id: Option<String> = None;
    if let Some(claim) = claim_lease {
        workflow_run_id = workflow_run_id.or_else(|| claim.workflow_run_id.clone());
        workflow_binding_id = workflow_binding_id.or_else(|| claim.workflow_binding_id.clone());
        model_session_id = model_session_id.or_else(|| claim.model_session_id.clone());
    }
    if workflow_run_id.is_none() || workflow_binding_id.is_none() || model_session_id.is_none() {
        if let Some(first) = queued.first() {
            workflow_run_id = workflow_run_id.or_else(|| first.workflow_run_id.clone());
            workflow_binding_id = workflow_binding_id.or_else(|| first.workflow_binding_id.clone());
            model_session_id = model_session_id.or_else(|| first.target_model_session_id.clone());
        }
    }
    if let Some(run) = workflow_run_lifecycle {
        workflow_run_id = workflow_run_id.or_else(|| run.workflow_run_id.clone());
        workflow_binding_id = workflow_binding_id.or_else(|| run.workflow_binding_id.clone());
        model_session_id = model_session_id.or_else(|| run.model_session_id.clone());
    }
    (workflow_run_id, workflow_binding_id, model_session_id)
}

/// MT-004 v02.181: software-delivery workflow run lifecycle artifact
/// lifecycle. Production writer for the canonical
/// `<gov_root>/workflow_runs/<wp_id>.json` record consumed by
/// `apply_software_delivery_projection_surface_lifecycle`. This is the
/// runtime workflow/governed-action lifecycle source that materializes
/// `SoftwareDeliveryWorkflowRunLifecycleV1` from the same canonical
/// structured-collaboration summary `emit_runtime_structured_work_packet_artifacts`
/// already produces, plus the canonical overlay extension records, so the
/// projection surface reads a runtime-backed sidecar instead of a
/// synthetic test fixture.
///
/// Lifecycle inputs (`workflow_failed`/`workflow_canceled`/`workflow_settled`/
/// `has_unresolved_governed_actions`) are derived from canonical truth via
/// `derive_software_delivery_projection_lifecycle_flags_from_canonical`.
/// Stable ids (`workflow_run_id`/`workflow_binding_id`/`model_session_id`)
/// are selected from canonical claim/lease and queued-instruction records
/// via `select_software_delivery_projection_stable_ids` so the lifecycle
/// record exposes the same stable-id discipline the projection surface
/// emits.
///
/// Write or remove decision:
/// - For a software_delivery summary whose `record_id` matches `wp_id`,
///   the record is written atomically.
/// - For non-software_delivery summaries, foreign-WP summaries, or
///   summaries that fail to deserialize, any pre-existing canonical
///   record is removed so a stale lifecycle posture cannot promote
///   phantom binding states into the projection surface (artifact
///   lifecycle parity with closeout posture and projection surface).
pub fn apply_software_delivery_workflow_run_lifecycle(
    runtime_paths: &RuntimeGovernancePaths,
    workspace_root: &Path,
    wp_id: &str,
    summary_value: &Value,
) -> Result<(), WorkflowError> {
    let lifecycle_path = runtime_paths.workflow_run_record_path(wp_id);
    let derived =
        serde_json::from_value::<locus::StructuredCollaborationSummaryV1>(summary_value.clone())
            .ok()
            .filter(|canonical| {
                canonical.project_profile_kind == locus::ProjectProfileKind::SoftwareDelivery
                    && canonical.record_id == wp_id
            })
            .map(|canonical| {
                let (claim_lease, queued) =
                    read_canonical_software_delivery_overlay_records(runtime_paths, wp_id);
                let (workflow_run_id, workflow_binding_id, model_session_id) =
                    select_software_delivery_projection_stable_ids(
                        claim_lease.as_ref(),
                        &queued,
                        None,
                    );
                let (
                    has_unresolved_governed_actions,
                    workflow_failed,
                    workflow_canceled,
                    workflow_settled,
                ) = derive_software_delivery_projection_lifecycle_flags_from_canonical(&canonical);
                locus::SoftwareDeliveryWorkflowRunLifecycleV1 {
                    schema_id: locus::SOFTWARE_DELIVERY_WORKFLOW_RUN_LIFECYCLE_SCHEMA_ID_V1
                        .to_string(),
                    schema_version:
                        locus::SOFTWARE_DELIVERY_WORKFLOW_RUN_LIFECYCLE_SCHEMA_VERSION_V1
                            .to_string(),
                    record_id: wp_id.to_string(),
                    record_kind: locus::SOFTWARE_DELIVERY_WORKFLOW_RUN_LIFECYCLE_RECORD_KIND
                        .to_string(),
                    project_profile_kind: locus::ProjectProfileKind::SoftwareDelivery,
                    work_packet_id: wp_id.to_string(),
                    workflow_run_id,
                    workflow_binding_id,
                    model_session_id,
                    workflow_failed,
                    workflow_canceled,
                    workflow_settled,
                    has_unresolved_governed_actions,
                    updated_at: canonical.updated_at.clone(),
                }
            });

    match derived {
        Some(record) => {
            let record_value = serde_json::to_value(&record)
                .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
            write_json_atomic(workspace_root, &lifecycle_path, &record_value)?;
        }
        None => {
            if lifecycle_path.exists() {
                fs::remove_file(&lifecycle_path).map_err(|e| {
                    WorkflowError::Terminal(format!(
                        "failed to remove stale software-delivery workflow run lifecycle record at {}: {e}",
                        lifecycle_path.display()
                    ))
                })?;
            }
        }
    }
    Ok(())
}

/// MT-004 v02.181: software-delivery projection surface artifact lifecycle.
///
/// Writes the derived overlay-aware projection surface to
/// `<gov_root>/work_packets/<wp_id>/projection_surface.json` when canonical
/// derivation succeeds; removes any pre-existing artifact when derivation
/// returns `None` (non-software_delivery profile, foreign-WP overlay,
/// stable-id mismatch, or summary JSON that fails to deserialize). This
/// guarantees the projection surface artifact never lingers on the runtime
/// display surface after canonical authority changes, mirroring the
/// closeout posture artifact lifecycle.
///
/// The emitted projection carries canonical overlay extension records read
/// from `<gov_root>/claim_leases/<wp_id>/*.json` and
/// `<gov_root>/queued_instructions/<wp_id>/*.json`, plus the derived
/// `workflow_binding_state`. Stable-id discipline is enforced by
/// `derive_software_delivery_projection_surface_with_overlay`.
pub fn apply_software_delivery_projection_surface_lifecycle(
    runtime_paths: &RuntimeGovernancePaths,
    workspace_root: &Path,
    wp_id: &str,
    summary_value: &Value,
) -> Result<(), WorkflowError> {
    let surface_path = runtime_paths.work_packet_projection_surface_path(wp_id);
    let derived =
        serde_json::from_value::<locus::StructuredCollaborationSummaryV1>(summary_value.clone())
            .ok()
            .and_then(|canonical| {
                let (claim_lease, queued) =
                    read_canonical_software_delivery_overlay_records(runtime_paths, wp_id);
                let workflow_run_lifecycle =
                    read_canonical_software_delivery_workflow_run_lifecycle(runtime_paths, wp_id);
                let (workflow_run_id, workflow_binding_id, model_session_id) =
                    select_software_delivery_projection_stable_ids(
                        claim_lease.as_ref(),
                        &queued,
                        workflow_run_lifecycle.as_ref(),
                    );
                let gate_posture = compute_software_delivery_projection_gate_posture_from_disk(
                    runtime_paths,
                    wp_id,
                    &canonical,
                    workflow_run_lifecycle.as_ref(),
                );
                locus::derive_software_delivery_projection_surface_with_overlay(
                    &canonical,
                    workflow_run_id.as_deref(),
                    workflow_binding_id.as_deref(),
                    model_session_id.as_deref(),
                    None,
                    &[],
                    claim_lease.as_ref(),
                    &queued,
                    gate_posture,
                    runtime_paths,
                )
            });

    match derived {
        Some(surface) => {
            let surface_value = serde_json::to_value(&surface)
                .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
            write_json_atomic(workspace_root, &surface_path, &surface_value)?;
        }
        None => {
            if surface_path.exists() {
                fs::remove_file(&surface_path).map_err(|e| {
                    WorkflowError::Terminal(format!(
                        "failed to remove stale projection surface artifact at {}: {e}",
                        surface_path.display()
                    ))
                })?;
            }
        }
    }
    Ok(())
}

async fn emit_runtime_structured_micro_task_artifacts(
    runtime_paths: &RuntimeGovernancePaths,
    db: &(impl StructuredCollaborationStore + ?Sized),
    wp_id: &str,
    mt_id: &str,
) -> Result<(), WorkflowError> {
    let workspace_root = runtime_paths.workspace_root().to_path_buf();
    let packet_path = runtime_paths.micro_task_packet_path(wp_id, mt_id);
    let summary_path = runtime_paths.micro_task_summary_path(wp_id, mt_id);
    let summary_display = runtime_paths.micro_task_summary_display(wp_id, mt_id);
    let mut tracked_mt =
        load_tracked_micro_task_from_store(runtime_paths, db, wp_id, mt_id).await?;
    let summary_value = build_structured_micro_task_summary_value(&tracked_mt)?;
    tracked_mt.metadata["structured_collaboration_summary_path"] = Value::String(summary_display);
    tracked_mt.metadata["structured_collaboration_summary"] = summary_value.clone();

    let mut detail_packet = build_structured_micro_task_packet(runtime_paths, &tracked_mt);
    apply_canonical_overrides_to_micro_task_packet(&mut detail_packet, &tracked_mt);
    let detail_value =
        serde_json::to_value(&detail_packet).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let mut validation = locus::validate_structured_collaboration_record(
        locus::StructuredCollaborationRecordFamily::MicroTaskPacket,
        &detail_value,
    );
    let invalid_detail_authority_refs =
        runtime_paths.invalid_runtime_authority_refs(&tracked_mt.authority_refs);
    if !invalid_detail_authority_refs.is_empty() {
        validation.push_issue(
            locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_detail_authority_refs.join(",")),
            "micro-task authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }

    let mut summary_validation = locus::validate_structured_collaboration_summary_join(
        locus::StructuredCollaborationRecordFamily::MicroTaskPacket,
        &detail_value,
        locus::StructuredCollaborationRecordFamily::MicroTaskSummary,
        &summary_value,
    );
    let summary_authority_refs =
        structured_collaboration_string_vec(summary_value.get("authority_refs"));
    let invalid_summary_authority_refs =
        runtime_paths.invalid_runtime_authority_refs(&summary_authority_refs);
    if !invalid_summary_authority_refs.is_empty() {
        summary_validation.push_issue(
            locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_summary_authority_refs.join(",")),
            "micro-task summary authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }
    validation.merge(summary_validation);
    tracked_mt.metadata["structured_collaboration_validation"] =
        serde_json::to_value(&validation).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    if !validation.ok {
        return Err(WorkflowError::Terminal(
            serde_json::to_string(&validation).unwrap_or_else(|_| {
                "structured collaboration validation failed for micro-task registry".to_string()
            }),
        ));
    }

    detail_packet = build_structured_micro_task_packet(runtime_paths, &tracked_mt);
    apply_canonical_overrides_to_micro_task_packet(&mut detail_packet, &tracked_mt);
    write_json_atomic(&workspace_root, &packet_path, &detail_packet)?;
    write_json_atomic(&workspace_root, &summary_path, &summary_value)?;
    Ok(())
}

async fn load_tracked_micro_task_from_store(
    runtime_paths: &RuntimeGovernancePaths,
    db: &(impl StructuredCollaborationStore + ?Sized),
    wp_id: &str,
    mt_id: &str,
) -> Result<locus::TrackedMicroTask, WorkflowError> {
    let metadata_raw = db
        .structured_collab_micro_task_metadata(wp_id, mt_id)
        .await?;
    let Some(metadata_raw) = metadata_raw else {
        return Err(WorkflowError::from(StorageError::NotFound("micro_task")));
    };

    let mut tracked_mt: locus::TrackedMicroTask =
        serde_json::from_str(&metadata_raw).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    apply_runtime_structured_micro_task_registry(runtime_paths, wp_id, &mut tracked_mt)?;
    Ok(tracked_mt)
}

async fn load_tracked_work_packet_from_store(
    runtime_paths: &RuntimeGovernancePaths,
    db: &(impl StructuredCollaborationStore + ?Sized),
    wp_id: &str,
    kind_hint: Option<locus::WorkPacketType>,
) -> Result<locus::TrackedWorkPacket, WorkflowError> {
    let Some(StructuredCollabWorkPacketRow {
        wp_id,
        version,
        title,
        description,
        status: status_raw,
        priority,
        phase: phase_raw,
        routing: routing_raw,
        task_packet_path,
        task_board_status: task_board_status_raw,
        assignee,
        reporter,
        created_at: created_at_raw,
        updated_at: updated_at_raw,
        vector_clock: vector_clock_raw,
        metadata: metadata_raw,
    }) = db.structured_collab_work_packet_row(wp_id).await?
    else {
        return Err(WorkflowError::from(StorageError::NotFound("work_packet")));
    };

    let mut metadata: Value =
        serde_json::from_str(&metadata_raw).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    if !metadata.is_object() {
        metadata = json!({});
    }

    let packet_display = runtime_paths.work_packet_packet_display(&wp_id);
    let summary_display = runtime_paths.work_packet_summary_display(&wp_id);
    let existing_packet_kind = read_existing_work_packet_type(runtime_paths, &wp_id);
    let kind = metadata
        .get("work_packet_type")
        .and_then(Value::as_str)
        .and_then(parse_work_packet_type_value)
        .or(kind_hint)
        .or(existing_packet_kind)
        .unwrap_or(locus::WorkPacketType::Feature);
    let evidence_refs = task_packet_path
        .clone()
        .map(|path| vec![path])
        .unwrap_or_default();

    let labels = metadata
        .get("labels")
        .cloned()
        .map(serde_json::from_value::<Vec<String>>)
        .transpose()
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?
        .unwrap_or_default();
    let notes = metadata
        .get("notes")
        .cloned()
        .map(serde_json::from_value::<Vec<locus::WorkNote>>)
        .transpose()
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?
        .unwrap_or_default();
    let gates = metadata
        .get("gates")
        .cloned()
        .map(serde_json::from_value::<locus::GateStatuses>)
        .transpose()
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?
        .unwrap_or_else(default_gate_statuses);
    let started_at = parse_optional_timestamp_value(metadata.get("started_at"))?;
    let completed_at = parse_optional_timestamp_value(metadata.get("completed_at"))?;
    let due_at = parse_optional_timestamp_value(metadata.get("due_at"))?;
    let WorkPacketProfileBoundary {
        project_profile_kind,
        profile_extension,
    } = resolve_work_packet_profile_boundary(&runtime_paths, &wp_id, &metadata);
    let tombstone = metadata
        .get("tombstone")
        .cloned()
        .filter(|value| !value.is_null());

    let mt_rows = db.structured_collab_micro_task_status_rows(&wp_id).await?;
    let mut micro_tasks = locus::MicroTaskSummary {
        total: mt_rows.len() as u32,
        completed: 0,
        failed: 0,
        in_progress: 0,
        mt_ids: Vec::with_capacity(mt_rows.len()),
    };
    for (mt_id, mt_status_raw) in mt_rows {
        micro_tasks.mt_ids.push(mt_id);
        match parse_micro_task_status_value(&mt_status_raw)? {
            locus::MicroTaskStatus::InProgress => {
                micro_tasks.in_progress = micro_tasks.in_progress.saturating_add(1);
            }
            locus::MicroTaskStatus::Completed => {
                micro_tasks.completed = micro_tasks.completed.saturating_add(1);
            }
            locus::MicroTaskStatus::Failed => {
                micro_tasks.failed = micro_tasks.failed.saturating_add(1);
            }
            _ => {}
        }
    }

    let mut tracked_wp = locus::TrackedWorkPacket {
        schema_id: String::new(),
        schema_version: String::new(),
        record_id: String::new(),
        record_kind: String::new(),
        project_profile_kind,
        mirror_state: locus::MirrorSyncState::CanonicalOnly,
        authority_refs: Vec::new(),
        evidence_refs: Vec::new(),
        summary_record_path: None,
        profile_extension,
        wp_id,
        version: version.max(0) as u64,
        title,
        description,
        status: parse_work_packet_status_value(&status_raw)?,
        priority: priority.clamp(0, 4) as u8,
        governance: locus::WorkPacketGovernance {
            phase: parse_work_packet_phase_value(&phase_raw)?,
            routing: parse_routing_policy_value(&routing_raw)?,
            spec_session_id: metadata
                .get("spec_session_id")
                .and_then(Value::as_str)
                .map(|value| value.to_string()),
            gates,
            task_packet_path,
            task_board_status: parse_task_board_status_value(&task_board_status_raw)?,
            gate_summary: None,
            activation_summary: None,
        },
        kind,
        labels,
        assignee,
        reporter,
        micro_tasks,
        created_at: parse_rfc3339_timestamp("created_at", &created_at_raw)?,
        updated_at: parse_rfc3339_timestamp("updated_at", &updated_at_raw)?,
        started_at,
        completed_at,
        due_at,
        notes,
        metadata,
        vector_clock: serde_json::from_str(&vector_clock_raw)
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
        tombstone,
    };
    locus::backfill_tracked_work_packet_registry_fields(
        &mut tracked_wp,
        summary_display,
        vec![packet_display],
        evidence_refs,
    );
    Ok(tracked_wp)
}

fn parse_optional_timestamp_value(
    value: Option<&Value>,
) -> Result<Option<DateTime<Utc>>, WorkflowError> {
    match value {
        None => Ok(None),
        Some(Value::Null) => Ok(None),
        Some(other) => serde_json::from_value::<DateTime<Utc>>(other.clone())
            .map(Some)
            .map_err(|e| WorkflowError::Terminal(e.to_string())),
    }
}

fn ensure_structured_collab_artifacts_supported(
    store: &(impl StorageCapabilityStore + ?Sized),
) -> Result<(), WorkflowError> {
    if store
        .storage_capabilities()
        .supports_structured_collab_artifacts
    {
        Ok(())
    } else {
        Err(StorageError::NotImplemented("structured collaboration artifacts").into())
    }
}

fn parse_rfc3339_timestamp(field: &str, value: &str) -> Result<DateTime<Utc>, WorkflowError> {
    DateTime::parse_from_rfc3339(value)
        .map(|ts| ts.with_timezone(&Utc))
        .map_err(|e| {
            WorkflowError::Terminal(format!(
                "invalid structured collaboration timestamp {field}={value}: {e}"
            ))
        })
}

fn parse_work_packet_status_value(value: &str) -> Result<locus::WorkPacketStatus, WorkflowError> {
    serde_json::from_value(Value::String(value.to_string()))
        .map_err(|e| WorkflowError::Terminal(format!("invalid work packet status {value}: {e}")))
}

fn parse_task_board_status_value(value: &str) -> Result<locus::TaskBoardStatus, WorkflowError> {
    serde_json::from_value(Value::String(value.to_string()))
        .map_err(|e| WorkflowError::Terminal(format!("invalid task board status {value}: {e}")))
}

fn parse_routing_policy_value(value: &str) -> Result<locus::RoutingPolicy, WorkflowError> {
    serde_json::from_value(Value::String(value.to_string()))
        .map_err(|e| WorkflowError::Terminal(format!("invalid routing policy {value}: {e}")))
}

fn parse_work_packet_phase_value(value: &str) -> Result<locus::WorkPacketPhase, WorkflowError> {
    serde_json::from_value(Value::String(value.to_string()))
        .map_err(|e| WorkflowError::Terminal(format!("invalid work packet phase {value}: {e}")))
}

fn parse_micro_task_status_value(value: &str) -> Result<locus::MicroTaskStatus, WorkflowError> {
    serde_json::from_value(Value::String(value.to_string()))
        .map_err(|e| WorkflowError::Terminal(format!("invalid micro-task status {value}: {e}")))
}

fn parse_work_packet_type_value(value: &str) -> Option<locus::WorkPacketType> {
    serde_json::from_value(Value::String(value.to_string())).ok()
}

fn read_existing_work_packet_type(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
) -> Option<locus::WorkPacketType> {
    let packet_path = runtime_paths.work_packet_packet_path(wp_id);
    let packet_bytes = fs::read(packet_path).ok()?;
    let packet_value: Value = serde_json::from_slice(&packet_bytes).ok()?;
    packet_value
        .get("type")
        .and_then(Value::as_str)
        .and_then(parse_work_packet_type_value)
}

fn governed_work_packet_next_action(status: locus::WorkPacketStatus) -> &'static str {
    let (family, _) = work_packet_workflow_state_with_mailbox(status, false);
    locus::preferred_governed_next_action_for_family(family).unwrap_or("archive")
}

fn governed_micro_task_next_action(status: locus::MicroTaskStatus) -> &'static str {
    let (family, _) = micro_task_workflow_state_with_mailbox(status, false);
    locus::preferred_governed_next_action_for_family(family).unwrap_or("archive")
}

fn build_structured_work_packet_summary(
    tracked_wp: &locus::TrackedWorkPacket,
) -> locus::StructuredCollaborationSummaryRecord {
    locus::default_structured_collaboration_summary_record(
        locus::StructuredCollaborationRecordFamily::WorkPacketPacket,
        tracked_wp.record_id.clone(),
        tracked_wp.title.clone(),
        structured_work_packet_status(tracked_wp.status),
        governed_work_packet_next_action(tracked_wp.status),
        tracked_wp.authority_refs.clone(),
        tracked_wp.evidence_refs.clone(),
        tracked_wp.updated_at.to_rfc3339(),
        tracked_wp.project_profile_kind,
        tracked_wp.mirror_state,
    )
}

fn build_structured_work_packet_summary_value(
    tracked_wp: &locus::TrackedWorkPacket,
) -> Result<Value, WorkflowError> {
    let summary = build_structured_work_packet_summary(tracked_wp);
    let (workflow_state_family, queue_reason_code) = work_packet_workflow_state_with_mailbox(
        tracked_wp.status,
        metadata_has_pending_mailbox_wait(&tracked_wp.metadata),
    );
    let mut summary_value =
        serde_json::to_value(&summary).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let summary_object = summary_value.as_object_mut().ok_or_else(|| {
        WorkflowError::Terminal("work-packet summary must serialize to an object".to_string())
    })?;
    summary_object.insert(
        "workflow_state_family".to_string(),
        serde_json::to_value(workflow_state_family)
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    summary_object.insert(
        "queue_reason_code".to_string(),
        serde_json::to_value(queue_reason_code)
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    summary_object.insert(
        "transition_rule_ids".to_string(),
        serde_json::to_value(locus::transition_rule_ids_for_family(workflow_state_family))
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    summary_object.insert(
        "queue_automation_rule_ids".to_string(),
        serde_json::to_value(locus::queue_automation_rule_ids_for_reason(
            queue_reason_code,
        ))
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    summary_object.insert(
        "allowed_action_ids".to_string(),
        serde_json::to_value(allowed_action_ids(workflow_state_family))
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    summary_object.insert(
        "executor_eligibility_policy_ids".to_string(),
        serde_json::to_value(locus::executor_eligibility_policy_ids_for_family(
            workflow_state_family,
        ))
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    if let Some(profile_extension) = tracked_wp.profile_extension.clone() {
        summary_object.insert("profile_extension".to_string(), profile_extension);
    }
    Ok(summary_value)
}

fn build_structured_work_packet_packet(
    runtime_paths: &RuntimeGovernancePaths,
    tracked_wp: &locus::TrackedWorkPacket,
    note_refs: Vec<String>,
) -> locus::TrackedWorkPacketArtifactV1 {
    let (workflow_state_family, queue_reason_code) = work_packet_workflow_state_with_mailbox(
        tracked_wp.status,
        metadata_has_pending_mailbox_wait(&tracked_wp.metadata),
    );
    locus::TrackedWorkPacketArtifactV1 {
        schema_id: tracked_wp.schema_id.clone(),
        schema_version: tracked_wp.schema_version.clone(),
        record_id: tracked_wp.record_id.clone(),
        record_kind: tracked_wp.record_kind.clone(),
        project_profile_kind: tracked_wp.project_profile_kind,
        profile_extension: tracked_wp.profile_extension.clone(),
        updated_at: tracked_wp.updated_at.to_rfc3339(),
        mirror_state: tracked_wp.mirror_state,
        authority_refs: tracked_wp.authority_refs.clone(),
        evidence_refs: tracked_wp.evidence_refs.clone(),
        mirror_contract: None,
        workflow_state_family,
        queue_reason_code,
        allowed_action_ids: allowed_action_ids(workflow_state_family),
        transition_rule_ids: locus::transition_rule_ids_for_family(workflow_state_family),
        queue_automation_rule_ids: locus::queue_automation_rule_ids_for_reason(queue_reason_code),
        executor_eligibility_policy_ids: locus::executor_eligibility_policy_ids_for_family(
            workflow_state_family,
        ),
        summary_ref: runtime_paths.work_packet_summary_display(&tracked_wp.wp_id),
        note_refs,
        wp_id: tracked_wp.wp_id.clone(),
        version: tracked_wp.version,
        title: tracked_wp.title.clone(),
        description: tracked_wp.description.clone(),
        status: tracked_wp.status,
        priority: tracked_wp.priority,
        governance: tracked_wp.governance.clone(),
        kind: tracked_wp.kind,
        labels: tracked_wp.labels.clone(),
        assignee: tracked_wp.assignee.clone(),
        reporter: tracked_wp.reporter.clone(),
        micro_tasks: tracked_wp.micro_tasks.clone(),
        created_at: tracked_wp.created_at,
        started_at: tracked_wp.started_at,
        completed_at: tracked_wp.completed_at,
        due_at: tracked_wp.due_at,
        notes: tracked_wp.notes.clone(),
        metadata: tracked_wp.metadata.clone(),
        vector_clock: tracked_wp.vector_clock.clone(),
        tombstone: tracked_wp.tombstone.clone(),
    }
}

fn build_structured_micro_task_summary(
    tracked_mt: &locus::TrackedMicroTask,
) -> locus::StructuredCollaborationSummaryRecord {
    locus::default_structured_collaboration_summary_record(
        locus::StructuredCollaborationRecordFamily::MicroTaskPacket,
        tracked_mt.record_id.clone(),
        tracked_mt.name.clone(),
        structured_micro_task_status(tracked_mt.status),
        governed_micro_task_next_action(tracked_mt.status),
        tracked_mt.authority_refs.clone(),
        tracked_mt.evidence_refs.clone(),
        tracked_mt.updated_at.to_rfc3339(),
        tracked_mt.project_profile_kind,
        tracked_mt.mirror_state,
    )
}

fn build_structured_micro_task_summary_value(
    tracked_mt: &locus::TrackedMicroTask,
) -> Result<Value, WorkflowError> {
    let summary = build_structured_micro_task_summary(tracked_mt);
    let (workflow_state_family, queue_reason_code) = micro_task_workflow_state_with_mailbox(
        tracked_mt.status,
        metadata_has_pending_mailbox_wait(&tracked_mt.metadata),
    );
    let mut summary_value =
        serde_json::to_value(&summary).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let summary_object = summary_value.as_object_mut().ok_or_else(|| {
        WorkflowError::Terminal("micro-task summary must serialize to an object".to_string())
    })?;
    summary_object.insert(
        "workflow_state_family".to_string(),
        serde_json::to_value(workflow_state_family)
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    summary_object.insert(
        "transition_rule_ids".to_string(),
        serde_json::to_value(locus::transition_rule_ids_for_family(workflow_state_family))
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    summary_object.insert(
        "queue_automation_rule_ids".to_string(),
        serde_json::to_value(locus::queue_automation_rule_ids_for_reason(
            queue_reason_code,
        ))
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    summary_object.insert(
        "executor_eligibility_policy_ids".to_string(),
        serde_json::to_value(locus::executor_eligibility_policy_ids_for_family(
            workflow_state_family,
        ))
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    );
    if let Some(profile_extension) = tracked_mt.profile_extension.clone() {
        summary_object.insert("profile_extension".to_string(), profile_extension);
    }
    Ok(summary_value)
}

fn build_structured_micro_task_packet(
    runtime_paths: &RuntimeGovernancePaths,
    tracked_mt: &locus::TrackedMicroTask,
) -> locus::TrackedMicroTaskArtifactV1 {
    let (workflow_state_family, queue_reason_code) = micro_task_workflow_state_with_mailbox(
        tracked_mt.status,
        metadata_has_pending_mailbox_wait(&tracked_mt.metadata),
    );
    locus::TrackedMicroTaskArtifactV1 {
        schema_id: tracked_mt.schema_id.clone(),
        schema_version: tracked_mt.schema_version.clone(),
        record_id: tracked_mt.record_id.clone(),
        record_kind: tracked_mt.record_kind.clone(),
        project_profile_kind: tracked_mt.project_profile_kind,
        profile_extension: tracked_mt.profile_extension.clone(),
        updated_at: tracked_mt.updated_at.to_rfc3339(),
        mirror_state: tracked_mt.mirror_state,
        authority_refs: tracked_mt.authority_refs.clone(),
        evidence_refs: tracked_mt.evidence_refs.clone(),
        mirror_contract: None,
        workflow_state_family,
        queue_reason_code,
        allowed_action_ids: allowed_action_ids(workflow_state_family),
        transition_rule_ids: locus::transition_rule_ids_for_family(workflow_state_family),
        queue_automation_rule_ids: locus::queue_automation_rule_ids_for_reason(queue_reason_code),
        executor_eligibility_policy_ids: locus::executor_eligibility_policy_ids_for_family(
            workflow_state_family,
        ),
        summary_ref: runtime_paths.micro_task_summary_display(&tracked_mt.wp_id, &tracked_mt.mt_id),
        mt_id: tracked_mt.mt_id.clone(),
        wp_id: tracked_mt.wp_id.clone(),
        name: tracked_mt.name.clone(),
        scope: tracked_mt.scope.clone(),
        files: tracked_mt.files.clone(),
        done_criteria: tracked_mt.done_criteria.clone(),
        status: tracked_mt.status,
        active_session_ids: tracked_mt.active_session_ids.clone(),
        iterations: tracked_mt.iterations.clone(),
        current_iteration: tracked_mt.current_iteration,
        max_iterations: tracked_mt.max_iterations,
        validation_result: tracked_mt.validation_result.clone(),
        escalation: tracked_mt.escalation.clone(),
        started_at: tracked_mt.started_at,
        completed_at: tracked_mt.completed_at,
        duration_ms: tracked_mt.duration_ms,
        depends_on: tracked_mt.depends_on.clone(),
        metadata: tracked_mt.metadata.clone(),
    }
}

/// Build a read-only DCC control-plane snapshot from existing backend state.
/// Reuses TaskBoardIndexV1, SessionRegistry, and RuntimeGovernancePaths —
/// never introduces a second authority.
pub async fn build_dcc_control_plane_snapshot(
    session_registry: &SessionRegistry,
    runtime_paths: &RuntimeGovernancePaths,
    capability_registry: &crate::capabilities::CapabilityRegistry,
    db: &(dyn crate::storage::Database + Send + Sync),
) -> Result<crate::runtime_governance::DccControlPlaneSnapshot, WorkflowError> {
    use crate::runtime_governance::*;

    let generated_at = Utc::now().to_rfc3339();
    let snapshot_id = Uuid::now_v7().to_string();

    // Work state: read projected task board index from disk
    let (task_board_id, entries, freshness) = read_task_board_index_for_dcc(runtime_paths)?;

    // Session state: snapshot from registry (needed for both workflow summaries and bindings)
    let multi = session_registry.snapshot().await;
    let worktree_reg = session_registry.snapshot_worktree_registry().await;

    // Build wp_id → (session_id, workflow_run_id) lookup.
    // workflow_run_id comes from AiJob.workflow_run_id (via ModelSession.job_id → AiJob lookup),
    // NOT from ModelSession.job_id directly.
    let mut wp_session_lookup: std::collections::HashMap<String, (String, Option<String>)> =
        std::collections::HashMap::new();
    for sess in multi.active_sessions.values() {
        if let Some(ref wp_id) = sess.wp_id {
            let workflow_run_id = match sess.job_id {
                Some(job_id) => db
                    .get_ai_job(&job_id.to_string())
                    .await
                    .ok()
                    .and_then(|job| job.workflow_run_id.map(|wrid| wrid.to_string())),
                None => None,
            };
            wp_session_lookup.insert(wp_id.clone(), (sess.session_id.clone(), workflow_run_id));
        }
    }

    // Read micro-task summaries per work packet from governance dir
    let mt_summaries = read_micro_task_summaries_for_dcc(runtime_paths);

    // Read gate state per work packet from governance decisions
    let gate_states = read_gate_states_for_dcc(runtime_paths);

    // Build workflow summaries from task board entries (stable-id-first),
    // cross-referencing session registry for workflow_run_id (from AiJob),
    // model_session_id, micro-task summaries, and gate state
    let active_workflow_summaries: Vec<DccWorkflowSummary> = entries
        .iter()
        .map(|entry| {
            let (model_session_id, workflow_run_id) = wp_session_lookup
                .get(&entry.work_packet_id)
                .map(|(sid, wrid)| (Some(sid.clone()), wrid.clone()))
                .unwrap_or((None, None));
            let micro_task_summary = mt_summaries.get(&entry.work_packet_id).cloned();
            let gate_state = gate_states.get(&entry.work_packet_id).cloned();
            build_dcc_workflow_summary_from_task_board_entry(
                entry,
                workflow_run_id,
                model_session_id,
                micro_task_summary,
                gate_state,
            )
        })
        .collect();

    // Ready-queue: work packet IDs with Ready workflow state family
    let ready_queue: Vec<String> = entries
        .iter()
        .filter(|e| e.workflow_state_family == locus::WorkflowStateFamily::Ready)
        .map(|e| e.work_packet_id.clone())
        .collect();

    // Session bindings with parallel session occupancy (model_id, backend, mt_id)
    let bindings: Vec<DccSessionBinding> = multi
        .active_sessions
        .values()
        .map(|sess| {
            let wt = worktree_reg
                .get(&sess.session_id)
                .map(|p| p.to_string_lossy().into_owned());
            DccSessionBinding {
                session_id: sess.session_id.clone(),
                worktree_dir: wt,
                role: sess.role.clone(),
                state: sess.state.as_str().to_string(),
                bound_work_packet_id: sess.wp_id.clone(),
                model_id: Some(sess.model_id.clone()),
                backend: Some(sess.backend.clone()),
                bound_micro_task_id: sess.mt_id.clone(),
            }
        })
        .collect();

    // Governance state: from paths + capability registry
    let governance_state = runtime_paths.build_dcc_governance_state(capability_registry);

    // Collaboration state: from role-mailbox export artifacts
    let collaboration_state = read_dcc_collaboration_state(runtime_paths);

    Ok(DccControlPlaneSnapshot {
        schema_id: DCC_CONTROL_PLANE_SCHEMA_ID.to_string(),
        schema_version: DCC_CONTROL_PLANE_SCHEMA_VERSION.to_string(),
        snapshot_id,
        generated_at,
        work_state: DccWorkState {
            task_board_id,
            entries,
            active_workflow_summaries,
            freshness,
            ready_queue,
        },
        session_state: DccSessionState { bindings },
        governance_state,
        collaboration_state,
    })
}

/// Reads the session behind `scope` again, so that a job does not outlive its login.
async fn session_of_the_request(
    state: &AppState,
    scope: &crate::storage::surreal::resource_authority::RecordUserScope,
) -> Result<crate::storage::surreal::local_accounts::LocalSessionContext, WorkflowError> {
    let refused = || WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into());
    let channel = scope.channel_binding_hash.as_deref().ok_or_else(refused)?;
    let session = state.surreal.authenticate_local_session(&scope.session_token, channel)
        .await.map_err(|_| refused())?;
    if session.session_id != scope.session_id {
        return Err(refused());
    }
    Ok(session)
}

/// One tool call on a configured MCP server, for the account whose request runs the job.
async fn run_mcp_tool_call_job(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
) -> Result<RunJobOutcome, WorkflowError> {
    let refused = || WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into());
    let scope = crate::storage::surreal::current_record_user_scope().ok_or_else(refused)?;
    let session = session_of_the_request(state, &scope).await?;
    let recheck = crate::mcp::host::grant_recheck(
        state.surreal.clone(),
        state.capability_registry.clone(),
        scope.clone(),
    );
    let caller = crate::mcp::host::McpCaller {
        account_id: session.identity.account_id,
        access_space_id: session.identity.access_space_id,
        workspace_id: scope.workspace_id.ok_or_else(refused)?,
        recheck,
    };
    let host = state.session_registry.mcp_host.get()
        .ok_or_else(|| WorkflowError::Terminal("no MCP host is mounted".into()))?;
    let outcome = host.run_tool_call(job, workflow_run_id, caller).await;
    if outcome.output.is_some() {
        state.storage.set_job_outputs(&job.job_id.to_string(), outcome.output.clone()).await?;
    }
    Ok(RunJobOutcome {
        state: outcome.state,
        status_reason: outcome.status_reason,
        output: outcome.output,
        error_message: outcome.error_message,
    })
}

fn build_dcc_workflow_summary_from_task_board_entry(
    entry: &locus::task_board::TaskBoardEntryRecordV1,
    workflow_run_id: Option<String>,
    model_session_id: Option<String>,
    micro_task_summary: Option<crate::runtime_governance::DccMicroTaskSummary>,
    gate_state: Option<crate::runtime_governance::DccGateState>,
) -> crate::runtime_governance::DccWorkflowSummary {
    use crate::runtime_governance::DccWorkflowSummary;

    let closeout_badge = entry
        .closeout_badge
        .clone()
        .filter(|badge| badge.advisory_only && badge.work_packet_id == entry.work_packet_id);

    DccWorkflowSummary {
        work_packet_id: entry.work_packet_id.clone(),
        workflow_run_id,
        state_family: entry.workflow_state_family,
        queue_reason_code: entry.queue_reason_code,
        allowed_action_ids: entry.allowed_action_ids.clone(),
        model_session_id,
        summary_ref: Some(entry.summary_ref.clone()),
        micro_task_summary,
        gate_state,
        closeout_badge,
        authority_refs: entry.authority_refs.clone(),
        evidence_refs: entry.evidence_refs.clone(),
    }
}

/// Read the projected task board index JSON. Returns (task_board_id, entries, freshness).
fn read_task_board_index_for_dcc(
    runtime_paths: &RuntimeGovernancePaths,
) -> Result<
    (
        String,
        Vec<locus::task_board::TaskBoardEntryRecordV1>,
        String,
    ),
    WorkflowError,
> {
    let index_path = runtime_paths.task_board_index_path();
    if !index_path.exists() {
        return Ok(("".to_string(), Vec::new(), "".to_string()));
    }
    let content = std::fs::read_to_string(&index_path)
        .map_err(|e| WorkflowError::Terminal(format!("read task board index: {e}")))?;
    let index: locus::task_board::TaskBoardIndexV1 = serde_json::from_str(&content)
        .map_err(|e| WorkflowError::Terminal(format!("parse task board index: {e}")))?;
    Ok((index.task_board_id, index.rows, index.generated_at))
}

/// Read micro-task summaries per work packet from the governance micro_tasks directory.
/// Returns a map of work_packet_id → DccMicroTaskSummary.
fn read_micro_task_summaries_for_dcc(
    runtime_paths: &RuntimeGovernancePaths,
) -> std::collections::HashMap<String, crate::runtime_governance::DccMicroTaskSummary> {
    let mt_root = runtime_paths.micro_tasks_dir();
    let Ok(wp_dirs) = std::fs::read_dir(&mt_root) else {
        return std::collections::HashMap::new();
    };
    let mut result = std::collections::HashMap::new();
    for wp_entry in wp_dirs.flatten() {
        if !wp_entry.path().is_dir() {
            continue;
        }
        let wp_id = wp_entry.file_name().to_string_lossy().into_owned();
        let Ok(mt_dirs) = std::fs::read_dir(wp_entry.path()) else {
            continue;
        };
        let mut mt_ids = Vec::new();
        let mut completed = 0u32;
        let mut failed = 0u32;
        let mut in_progress = 0u32;
        let mut blocked = 0u32;
        for mt_entry in mt_dirs.flatten() {
            if !mt_entry.path().is_dir() {
                continue;
            }
            let mt_id = mt_entry.file_name().to_string_lossy().into_owned();
            // Read packet.json to extract status if available
            let packet_path = mt_entry.path().join("packet.json");
            if let Ok(content) = std::fs::read_to_string(&packet_path) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                    match val.get("status").and_then(|s| s.as_str()) {
                        Some("Completed" | "completed") => completed += 1,
                        Some("Failed" | "failed") => failed += 1,
                        Some("InProgress" | "in_progress") => in_progress += 1,
                        Some("Blocked" | "blocked") => blocked += 1,
                        _ => {} // Pending, Skipped, or unknown — counted only in total
                    }
                }
            }
            mt_ids.push(mt_id);
        }
        mt_ids.sort();
        let total = mt_ids.len() as u32;
        if total > 0 {
            result.insert(
                wp_id,
                crate::runtime_governance::DccMicroTaskSummary {
                    total,
                    completed,
                    failed,
                    in_progress,
                    blocked,
                    mt_ids,
                },
            );
        }
    }
    result
}

/// Read hard-gate state per work packet from governance work_packets directory.
/// Checks for gate_statuses in packet.json metadata.
fn read_gate_states_for_dcc(
    runtime_paths: &RuntimeGovernancePaths,
) -> std::collections::HashMap<String, crate::runtime_governance::DccGateState> {
    let wp_root = runtime_paths.work_packets_dir();
    let Ok(wp_dirs) = std::fs::read_dir(&wp_root) else {
        return std::collections::HashMap::new();
    };
    let mut result = std::collections::HashMap::new();
    for wp_entry in wp_dirs.flatten() {
        if !wp_entry.path().is_dir() {
            continue;
        }
        let wp_id = wp_entry.file_name().to_string_lossy().into_owned();
        let packet_path = wp_entry.path().join("packet.json");
        if let Ok(content) = std::fs::read_to_string(&packet_path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                let gates = val
                    .get("metadata")
                    .and_then(|m| m.get("gate_statuses"))
                    .or_else(|| val.get("gate_statuses"));
                if let Some(gs) = gates {
                    let pre_work = gs
                        .get("pre_work")
                        .and_then(|g| g.get("status"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("pending")
                        .to_string();
                    let post_work = gs
                        .get("post_work")
                        .and_then(|g| g.get("status"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("pending")
                        .to_string();
                    result.insert(
                        wp_id,
                        crate::runtime_governance::DccGateState {
                            pre_work,
                            post_work,
                        },
                    );
                }
            }
        }
    }
    result
}

/// Read collaboration state from the role-mailbox export artifacts on disk.
/// Parses index.json for thread summaries and thread JSONL files for
/// wait-reason derivation. Returns an empty state if no export exists.
fn read_dcc_collaboration_state(
    runtime_paths: &RuntimeGovernancePaths,
) -> crate::runtime_governance::DccCollaborationState {
    use crate::runtime_governance::{
        DccCollaborationState, DccMailboxSummary, DccMailboxThreadSummary, DccWaitReason,
    };

    let index_path = runtime_paths.role_mailbox_export_dir().join("index.json");
    let Ok(content) = std::fs::read_to_string(&index_path) else {
        return DccCollaborationState {
            active_threads: vec![],
            pending_wait_reasons: vec![],
            mailbox_summary: DccMailboxSummary {
                total_threads: 0,
                active_threads: 0,
                total_messages: 0,
            },
        };
    };
    let Ok(index) = serde_json::from_str::<serde_json::Value>(&content) else {
        return DccCollaborationState {
            active_threads: vec![],
            pending_wait_reasons: vec![],
            mailbox_summary: DccMailboxSummary {
                total_threads: 0,
                active_threads: 0,
                total_messages: 0,
            },
        };
    };

    let threads = index
        .get("threads")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();

    let mut active_threads = Vec::new();
    let mut pending_wait_reasons = Vec::new();
    let mut total_messages: u64 = 0;

    for thread in &threads {
        let thread_id = thread
            .get("thread_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let created_at = thread
            .get("created_at")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let closed_at = thread
            .get("closed_at")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let message_count = thread
            .get("message_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let participants: Vec<String> = thread
            .get("participants")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| p.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let work_packet_id = thread
            .get("context")
            .and_then(|c| c.get("work_packet_id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        total_messages += message_count;

        // Build linked_work_ids from context
        let mut linked_work_ids = Vec::new();
        if let Some(ref wpid) = work_packet_id {
            linked_work_ids.push(wpid.clone());
        }

        // Read thread JSONL for latest message and evidence refs
        let thread_file = thread
            .get("thread_file")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let thread_path = runtime_paths.role_mailbox_export_dir().join(thread_file);
        let mut latest_message_type: Option<String> = None;
        let mut latest_from_role: Option<String> = None;
        let mut latest_to_roles: Vec<String> = Vec::new();
        let mut latest_created_at: Option<String> = None;
        let mut evidence_refs: Vec<String> = Vec::new();

        if let Ok(thread_content) = std::fs::read_to_string(&thread_path) {
            for line in thread_content.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) {
                    // Track latest message (JSONL is ordered by created_at ASC)
                    latest_message_type = msg
                        .get("message_type")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    latest_from_role = msg
                        .get("from_role")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    latest_to_roles = msg
                        .get("to_roles")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|r| r.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default();
                    latest_created_at = msg
                        .get("created_at")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());

                    // Collect transcription link target_refs as evidence
                    if let Some(links) = msg.get("transcription_links").and_then(|v| v.as_array()) {
                        for link in links {
                            if let Some(target_ref) =
                                link.get("target_ref").and_then(|v| v.as_str())
                            {
                                if !evidence_refs.contains(&target_ref.to_string()) {
                                    evidence_refs.push(target_ref.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }

        let is_open = closed_at.is_none();

        active_threads.push(DccMailboxThreadSummary {
            thread_id: thread_id.clone(),
            work_packet_id: work_packet_id.clone(),
            participants,
            message_count,
            latest_message_type: latest_message_type.clone(),
            latest_from_role: latest_from_role.clone(),
            created_at,
            closed_at,
            evidence_refs,
            linked_work_ids,
        });

        // Derive wait reasons from open threads whose latest message expects a response
        if is_open {
            if let Some(ref msg_type) = latest_message_type {
                let expected_response = match msg_type.as_str() {
                    "clarification_request" => Some("clarification_response"),
                    "scope_change_proposal" => Some("scope_change_approval"),
                    "waiver_proposal" => Some("waiver_approval"),
                    "tooling_request" => Some("tooling_result"),
                    "validation_finding" => Some("validation_fix"),
                    "blocker" => Some("blocker_resolution"),
                    "handoff" => Some("handoff_ack"),
                    _ => None,
                };

                if let Some(expected) = expected_response {
                    // Waiting for the to_roles of the latest message
                    let waiting_for = if latest_to_roles.is_empty() {
                        "unknown".to_string()
                    } else {
                        latest_to_roles.join(",")
                    };
                    pending_wait_reasons.push(DccWaitReason {
                        thread_id: thread_id.clone(),
                        work_packet_id,
                        waiting_for_role: waiting_for,
                        expected_response: expected.to_string(),
                        wait_since: latest_created_at.unwrap_or_default(),
                    });
                }
            }
        }
    }

    let total_thread_count = threads.len() as u64;
    let active_count = active_threads
        .iter()
        .filter(|t| t.closed_at.is_none())
        .count() as u64;

    DccCollaborationState {
        active_threads,
        pending_wait_reasons,
        mailbox_summary: DccMailboxSummary {
            total_threads: total_thread_count,
            active_threads: active_count,
            total_messages,
        },
    }
}

fn structured_work_packet_status(status: locus::WorkPacketStatus) -> &'static str {
    match status {
        locus::WorkPacketStatus::Unknown => "stub",
        locus::WorkPacketStatus::Ready => "ready",
        locus::WorkPacketStatus::InProgress => "in_progress",
        locus::WorkPacketStatus::Blocked => "blocked",
        locus::WorkPacketStatus::Gated => "gated",
        locus::WorkPacketStatus::Done => "done",
        locus::WorkPacketStatus::Cancelled => "cancelled",
    }
}

fn structured_work_packet_next_action(status: locus::WorkPacketStatus) -> &'static str {
    // v02.181 projection-surface discipline: status-specific transition triggers
    // (`start_work_packet`, `start_micro_task`) are NOT registered governed action
    // ids. Use `assign_work_packet` for Ready instead so the summary's
    // next_action survives the family-allowed governed-action check.
    match status {
        locus::WorkPacketStatus::Unknown => "refine_work_packet",
        locus::WorkPacketStatus::Ready => "assign_work_packet",
        locus::WorkPacketStatus::InProgress => "continue_work_packet",
        locus::WorkPacketStatus::Blocked => "resolve_blocker",
        locus::WorkPacketStatus::Gated => "await_gate_review",
        locus::WorkPacketStatus::Done => "archive_work_packet",
        locus::WorkPacketStatus::Cancelled => "close_work_packet",
    }
}

async fn submit_locus_start_mt(
    state: &AppState,
    parent_job: &AiJob,
    params: locus::LocusStartMtParams,
) -> Result<(), WorkflowError> {
    run_child_locus_operation(
        state,
        parent_job,
        "locus_start_mt_v1",
        serde_json::to_value(params).map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    )
    .await?;
    Ok(())
}

async fn submit_locus_record_iteration(
    state: &AppState,
    parent_job: &AiJob,
    params: locus::LocusRecordIterationParams,
) -> Result<(), WorkflowError> {
    run_child_locus_operation(
        state,
        parent_job,
        "locus_record_iteration_v1",
        serde_json::to_value(params).map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    )
    .await?;
    Ok(())
}

async fn submit_locus_complete_mt(
    state: &AppState,
    parent_job: &AiJob,
    params: locus::LocusCompleteMtParams,
) -> Result<(), WorkflowError> {
    run_child_locus_operation(
        state,
        parent_job,
        "locus_complete_mt_v1",
        serde_json::to_value(params).map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    )
    .await?;
    Ok(())
}

async fn maybe_submit_locus_bind_session(
    state: &AppState,
    parent_job: &AiJob,
    params: Option<locus::LocusBindSessionParams>,
) -> Result<(), WorkflowError> {
    let Some(params) = params else {
        return Ok(());
    };
    run_child_locus_operation(
        state,
        parent_job,
        "locus_bind_session_v1",
        serde_json::to_value(params).map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    )
    .await?;
    Ok(())
}

async fn maybe_submit_locus_unbind_session(
    state: &AppState,
    parent_job: &AiJob,
    params: Option<locus::LocusUnbindSessionParams>,
) -> Result<(), WorkflowError> {
    let Some(params) = params else {
        return Ok(());
    };
    run_child_locus_operation(
        state,
        parent_job,
        "locus_unbind_session_v1",
        serde_json::to_value(params).map_err(|e| WorkflowError::Terminal(e.to_string()))?,
    )
    .await?;
    Ok(())
}

async fn resolve_job_session_id(
    state: &AppState,
    parent_job: &AiJob,
    fallback_session_id: Option<&str>,
) -> Option<String> {
    if let Ok(session) = state
        .session_registry
        .get_model_session_by_job_id(state, parent_job.job_id)
        .await
    {
        return Some(session.session_id);
    }

    fallback_session_id
        .map(str::trim)
        .filter(|session_id| !session_id.is_empty())
        .map(str::to_string)
}

// ============================================================================
// Security Violation Handling [HSK-ACE-VAL-101]
// ============================================================================

/// Handle a security violation with atomic poisoning [HSK-ACE-VAL-101]
///
/// This function MUST:
/// 1. Emit FR-EVT-SEC-VIOLATION to Flight Recorder
/// 2. Transition job to JobState::Poisoned
/// 3. Terminate all workflow nodes atomically
/// 4. Update workflow run status
///
/// Per ┬º2.6.6.7.11.0, security violations trigger immediate job poisoning
/// to prevent any further processing of potentially compromised content.
#[allow(clippy::too_many_arguments)] // Explicit args keep FR payload + state transitions clear
async fn record_security_violation(
    state: &AppState,
    job: &AiJob,
    workflow_run: &WorkflowRun,
    violation: &AceError,
    violation_type: SecurityViolationType,
    guard_name: &str,
    trace_id: Uuid,
    offset: Option<usize>,
    context: Option<String>,
    poisoned: bool,
) -> &'static str {
    let violation_type_str = match violation_type {
        SecurityViolationType::PromptInjection => "prompt_injection",
        SecurityViolationType::CloudLeakage => "cloud_leakage",
        SecurityViolationType::SensitivityViolation => "sensitivity_violation",
        SecurityViolationType::UnknownSensitivity => "unknown_sensitivity",
        SecurityViolationType::ExportViolation => "export_violation",
    };
    let trigger = match violation {
        AceError::PromptInjectionDetected { pattern, .. } => pattern.clone(),
        AceError::CloudLeakageBlocked { reason } => reason.clone(),
        _ => violation.to_string(),
    };

    // 1. Emit FR-EVT-SEC-VIOLATION to Flight Recorder
    let payload = FrEvt008SecurityViolation {
        violation_type: violation_type_str.to_string(),
        description: violation.to_string(),
        source_id: None, // Could be enhanced to include source_ref if available
        trigger: trigger.clone(),
        guard_name: guard_name.to_string(),
        offset,
        context: context.clone(),
        action_taken: if poisoned { "poisoned" } else { "blocked" }.to_string(),
        job_state_transition: poisoned.then(|| "poisoned".to_string()),
    };

    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SecurityViolation,
            FlightRecorderActor::System,
            trace_id,
            serde_json::to_value(&payload).unwrap_or(json!({})),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(workflow_run.id.to_string()),
    )
    .await;

    tracing::error!(
        target: "handshake_core::security",
        job_id = %job.job_id,
        workflow_id = %workflow_run.id,
        violation_type = %violation_type_str,
        trigger = %trigger,
        guard = %guard_name,
        offset = ?offset,
        context = ?context,
        "{}", if poisoned { "Security violation detected - poisoning job" } else { "Security violation detected - publication unresolved" }
    );

    violation_type_str
}

pub async fn handle_security_violation(
    state: &AppState,
    job: &AiJob,
    workflow_run: &WorkflowRun,
    violation: &AceError,
    violation_type: SecurityViolationType,
    guard_name: &str,
    trace_id: Uuid,
    offset: Option<usize>,
    context: Option<String>,
) -> Result<(), WorkflowError> {
    let violation_type_str = record_security_violation(
        state, job, workflow_run, violation, violation_type, guard_name, trace_id, offset, context, true,
    ).await;

    // 2. Terminate all workflow nodes atomically
    let nodes = state
        .storage
        .list_workflow_node_executions(workflow_run.id)
        .await?;

    for node in nodes {
        if matches!(node.status, JobState::Running | JobState::Queued) {
            let _ = state
                .storage
                .update_workflow_node_execution_status(
                    node.id,
                    JobState::Poisoned,
                    None,
                    Some(format!("Security violation: {}", violation)),
                )
                .await;
        }
    }

    // 3. Transition job to JobState::Poisoned
    state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id: job.job_id,
            state: JobState::Poisoned,
            error_message: Some(format!("Security violation: {}", violation)),
            status_reason: format!("poisoned: {}", violation_type_str),
            metrics: None,
            workflow_run_id: Some(workflow_run.id),
            trace_id: Some(trace_id),
            job_outputs: None,
        })
        .await?;

    // 4. Update workflow run status
    state
        .storage
        .update_workflow_run_status(
            workflow_run.id,
            JobState::Poisoned,
            Some(format!("Security violation: {}", violation)),
        )
        .await?;

    Ok(())
}

/// Check if an AceError represents a security violation that requires poisoning
pub fn is_poisonable_violation(error: &AceError) -> bool {
    matches!(
        error,
        AceError::PromptInjectionDetected { .. }
            | AceError::CloudLeakageBlocked { .. }
            | AceError::ValidationFailed { .. }
            | AceError::BudgetExceeded { .. }
    )
}

/// Get the SecurityViolationType for an AceError
pub fn get_violation_type(error: &AceError) -> SecurityViolationType {
    match error {
        AceError::PromptInjectionDetected { .. } => SecurityViolationType::PromptInjection,
        AceError::CloudLeakageBlocked { .. } => SecurityViolationType::CloudLeakage,
        _ => SecurityViolationType::SensitivityViolation,
    }
}

pub async fn create_session_checkpoint(
    state: &AppState,
    session_id: &str,
    reason: &str,
) -> Result<ModelSession, WorkflowError> {
    let session = state.storage.get_model_session(session_id).await?;
    let messages = state.storage.list_session_messages(session_id).await?;

    let now = Utc::now();
    let checkpoint_id = Uuid::now_v7().to_string();
    let checkpoint_artifact_id = Uuid::now_v7().to_string();
    let session_state_json =
        serde_json::to_string(&session).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let message_thread_tail_id = messages
        .last()
        .map(|message| message.message_id.clone())
        .unwrap_or_else(|| session_id.to_string());
    let pending_tool_call_ids: Vec<String> = messages
        .iter()
        .filter(|message| matches!(message.role, SessionMessageRole::ToolCall))
        .filter_map(|message| message.tool_call_id.clone())
        .collect();
    let pending_tool_calls_json = serde_json::to_string(&pending_tool_call_ids)
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?;

    let checkpoint = SessionCheckpoint {
        checkpoint_id: checkpoint_id.clone(),
        session_id: session_id.to_string(),
        timestamp: now,
        session_state_json,
        message_thread_tail_id: message_thread_tail_id.clone(),
        pending_tool_calls_json,
        checkpoint_artifact_id: checkpoint_artifact_id.clone(),
    };
    state.storage.create_session_checkpoint(checkpoint).await?;

    let session = state
        .storage
        .upsert_model_session(NewModelSession {
            engine_profile_binding: session.engine_profile_binding,
            session_id: session.session_id,
            parent_session_id: session.parent_session_id,
            spawn_depth: session.spawn_depth,
            state: session.state,
            model_id: session.model_id,
            backend: session.backend,
            parameter_class: session.parameter_class,
            role: session.role,
            wp_id: session.wp_id,
            mt_id: session.mt_id,
            work_profile_id: session.work_profile_id,
            execution_mode: session.execution_mode,
            memory_policy: session.memory_policy,
            consent_receipt_id: session.consent_receipt_id,
            capability_grants: session.capability_grants,
            capability_token_ids: session.capability_token_ids,
            job_id: session.job_id,
            checkpoint_artifact_id: Some(checkpoint_artifact_id.clone()),
            last_checkpoint_at: Some(now),
            checkpoint_count: session.checkpoint_count.saturating_add(1),
            agent: session.agent,
            purpose: session.purpose,
        })
        .await?;
    state.session_registry.upsert_session(session.clone()).await;

    let payload = FrEvtSessionCheckpointCreated {
        event_id: "FR-EVT-MT-002-001".to_string(),
        session_id: session_id.to_string(),
        checkpoint_id,
        checkpoint_artifact_id,
        message_thread_tail_id,
        reason: reason.to_string(),
        checkpointed_at: now.to_rfc3339(),
        pending_tool_call_count: pending_tool_call_ids.len(),
        thread_message_count: messages.len(),
    };
    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionCheckpointCreated,
            FlightRecorderActor::System,
            Uuid::now_v7(),
            serde_json::to_value(&payload).unwrap_or(json!({})),
        ),
    )
    .await;

    Ok(session)
}

pub async fn recover_session_from_checkpoint(
    state: &AppState,
    session_id: &str,
) -> Result<ModelSession, WorkflowError> {
    let checkpoint = state
        .storage
        .get_latest_session_checkpoint(session_id)
        .await?;
    let checkpointed_session: ModelSession = serde_json::from_str(&checkpoint.session_state_json)
        .map_err(|err| {
        WorkflowError::Terminal(format!(
            "failed to deserialize checkpoint session state for {session_id}: {err}"
        ))
    })?;

    let session = state
        .storage
        .upsert_model_session(NewModelSession {
            engine_profile_binding: checkpointed_session.engine_profile_binding,
            session_id: checkpointed_session.session_id,
            parent_session_id: checkpointed_session.parent_session_id,
            spawn_depth: checkpointed_session.spawn_depth,
            state: ModelSessionState::Paused,
            model_id: checkpointed_session.model_id,
            backend: checkpointed_session.backend,
            parameter_class: checkpointed_session.parameter_class,
            role: checkpointed_session.role,
            wp_id: checkpointed_session.wp_id,
            mt_id: checkpointed_session.mt_id,
            work_profile_id: checkpointed_session.work_profile_id,
            execution_mode: checkpointed_session.execution_mode,
            memory_policy: checkpointed_session.memory_policy,
            consent_receipt_id: checkpointed_session.consent_receipt_id,
            capability_grants: checkpointed_session.capability_grants,
            capability_token_ids: checkpointed_session.capability_token_ids,
            job_id: checkpointed_session.job_id,
            checkpoint_artifact_id: Some(checkpoint.checkpoint_artifact_id.clone()),
            last_checkpoint_at: Some(checkpoint.timestamp),
            checkpoint_count: checkpointed_session.checkpoint_count,
            agent: checkpointed_session.agent,
            purpose: checkpointed_session.purpose,
        })
        .await?;
    state.session_registry.upsert_session(session.clone()).await;

    let payload = FrEvtSessionRecoveryAttempted {
        event_id: "FR-EVT-MT-002-002".to_string(),
        session_id: session_id.to_string(),
        checkpoint_id: checkpoint.checkpoint_id,
        checkpoint_artifact_id: checkpoint.checkpoint_artifact_id,
        checkpointed_at: checkpoint.timestamp.to_rfc3339(),
        previous_state: checkpointed_session.state.as_str().to_string(),
        reason: "crash_recovery".to_string(),
    };
    let mut payload_value = serde_json::to_value(&payload).unwrap_or(json!({}));
    if let Some(map) = payload_value.as_object_mut() {
        map.insert(
            "type".to_string(),
            Value::String("session_recovery_attempted".to_string()),
        );
    }
    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionRecoveryAttempted,
            FlightRecorderActor::System,
            Uuid::now_v7(),
            payload_value,
        ),
    )
    .await;

    Ok(session)
}

pub async fn mark_stalled_workflows(
    state: &AppState,
    threshold_secs: u64,
    is_startup_recovery: bool,
) -> Result<Vec<WorkflowRun>, WorkflowError> {
    if !is_startup_recovery {
        tracing::debug!(
            target: "handshake_core::recovery",
            "Skipping workflow recovery outside startup scan"
        );
        return Ok(Vec::new());
    }

    let stalled = state.storage.find_stalled_workflows(threshold_secs).await?;

    for run in &stalled {
        let reason = "stalled (startup recovery: heartbeat timeout)";

        state
            .storage
            .update_workflow_run_status(run.id, JobState::Stalled, Some(reason.to_string()))
            .await?;

        state
            .storage
            .update_ai_job_status(JobStatusUpdate {
                job_id: run.job_id,
                state: JobState::Stalled,
                error_message: Some(reason.to_string()),
                status_reason: "stalled".to_string(),
                metrics: None,
                workflow_run_id: Some(run.id),
                trace_id: None,
                job_outputs: None,
            })
            .await?;

        let payload = FrEvtWorkflowRecovery {
            workflow_run_id: run.id.to_string(),
            job_id: Some(run.job_id.to_string()),
            from_state: run.status.as_str().to_string(),
            to_state: "stalled".to_string(),
            reason: reason.to_string(),
            last_heartbeat_ts: run.last_heartbeat.to_rfc3339(),
            threshold_secs,
        };

        record_event_safely(
            state,
            FlightRecorderEvent::new(
                FlightRecorderEventType::WorkflowRecovery,
                FlightRecorderActor::System,
                Uuid::now_v7(),
                serde_json::to_value(&payload).unwrap_or(json!({})),
            )
            .with_job_id(run.job_id.to_string())
            .with_workflow_id(run.id.to_string()),
        )
        .await;
    }

    let running_jobs = state
        .storage
        .list_ai_jobs(AiJobListFilter {
            status: Some(JobState::Running),
            job_kind: Some(JobKind::ModelRun),
            ..Default::default()
        })
        .await?;
    let running_job_ids: HashSet<Uuid> = running_jobs.into_iter().map(|job| job.job_id).collect();

    let active_sessions_snapshot = state.session_registry.snapshot().await;
    let active_sessions: Vec<_> = active_sessions_snapshot
        .active_sessions
        .values()
        .cloned()
        .filter(|session| matches!(session.state, ModelSessionState::Active))
        .collect();

    for session in active_sessions {
        let has_live_process = session
            .job_id
            .as_ref()
            .map(|job_id| running_job_ids.contains(job_id))
            .unwrap_or(false);

        if has_live_process {
            continue;
        }

        tracing::warn!(
            target: "handshake_core::recovery",
            session_id = %session.session_id,
            "session orphaned from running ACP/broker process; recovering from checkpoint"
        );

        if let Err(err) = recover_session_from_checkpoint(state, &session.session_id).await {
            tracing::warn!(
                target: "handshake_core::recovery",
                session_id = %session.session_id,
                error = %err,
                "orphaned session recovery failed"
            );
        }
    }

    Ok(stalled)
}

fn model_run_priority_for_sort(job: &AiJob) -> i32 {
    let raw = int_opt(model_run_inputs(job), "priority").unwrap_or(50);
    raw.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

async fn list_queued_model_run_jobs(state: &AppState) -> Result<Vec<AiJob>, WorkflowError> {
    let mut queued = state
        .storage
        .list_ai_jobs(AiJobListFilter {
            status: Some(JobState::Queued),
            job_kind: Some(JobKind::ModelRun),
            ..Default::default()
        })
        .await?;
    queued.sort_by(|a, b| {
        model_run_priority_for_sort(a)
            .cmp(&model_run_priority_for_sort(b))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.job_id.as_hyphenated().cmp(&b.job_id.as_hyphenated()))
    });
    Ok(queued)
}

async fn list_running_model_run_jobs(state: &AppState) -> Result<Vec<AiJob>, WorkflowError> {
    state
        .storage
        .list_ai_jobs(AiJobListFilter {
            status: Some(JobState::Running),
            job_kind: Some(JobKind::ModelRun),
            ..Default::default()
        })
        .await
        .map_err(WorkflowError::from)
}

async fn emit_session_scheduler_enqueue_event(
    state: &AppState,
    trace_id: Uuid,
    job: &AiJob,
    metadata: &ModelRunMetadata,
    queue_depth: usize,
) -> Result<(), WorkflowError> {
    let payload = json!({
        "type": "session_scheduler.enqueue",
        "event_id": "FR-EVT-SESS-SCHED-001",
        "session_id": metadata.session_id,
        "job_id": job.job_id.to_string(),
        "job_kind": "model_run",
        "lane": metadata.lane.as_str(),
        "priority": metadata.priority,
        "concurrency_group": metadata.concurrency_group,
        "queue_depth": queue_depth as i64,
        "attempt": 0,
        "max_retries": metadata.max_retries,
        "retry_backoff": metadata.retry_backoff,
        "cancellation_token": metadata.cancellation_token,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionSchedulerEnqueue,
            FlightRecorderActor::System,
            trace_id,
            payload,
        )
        .with_job_id(job.job_id.to_string())
        .with_model_session_id(metadata.session_id.clone())
        .with_session_span(session_span_for_id(&metadata.session_id))
        .with_activity_span(model_run_span_for_job(job)),
    )
    .await
}

async fn emit_session_scheduler_dispatch_event(
    state: &AppState,
    trace_id: Uuid,
    job: &AiJob,
    metadata: &ModelRunMetadata,
    queue_wait_ms: u64,
) -> Result<(), WorkflowError> {
    let payload = json!({
        "type": "session_scheduler.dispatch",
        "event_id": "FR-EVT-SESS-SCHED-002",
        "session_id": metadata.session_id,
        "job_id": job.job_id.to_string(),
        "job_kind": "model_run",
        "lane": metadata.lane.as_str(),
        "priority": metadata.priority,
        "concurrency_group": metadata.concurrency_group,
        "queue_wait_ms": queue_wait_ms,
        "attempt": 1,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionSchedulerDispatch,
            FlightRecorderActor::System,
            trace_id,
            payload,
        )
        .with_job_id(job.job_id.to_string())
        .with_model_session_id(metadata.session_id.clone())
        .with_session_span(session_span_for_id(&metadata.session_id))
        .with_activity_span(model_run_span_for_job(job)),
    )
    .await
}

async fn emit_session_scheduler_rate_limited_event(
    state: &AppState,
    trace_id: Uuid,
    job: &AiJob,
    metadata: &ModelRunMetadata,
    provider: &str,
    queue_wait_ms: u64,
    backoff_ms: u64,
    reason: &str,
) -> Result<(), WorkflowError> {
    let payload = json!({
        "type": "session_scheduler.rate_limited",
        "event_id": "FR-EVT-SESS-SCHED-003",
        "session_id": metadata.session_id,
        "job_id": job.job_id.to_string(),
        "provider": provider,
        "job_kind": "model_run",
        "lane": metadata.lane.as_str(),
        "priority": metadata.priority,
        "concurrency_group": metadata.concurrency_group,
        "queue_wait_ms": queue_wait_ms,
        "attempt": 1,
        "backoff_ms": backoff_ms,
        "reason": reason,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionSchedulerRateLimited,
            FlightRecorderActor::System,
            trace_id,
            payload,
        )
        .with_job_id(job.job_id.to_string())
        .with_model_session_id(metadata.session_id.clone())
        .with_session_span(session_span_for_id(&metadata.session_id))
        .with_activity_span(model_run_span_for_job(job)),
    )
    .await
}

async fn emit_session_scheduler_cancelled_event(
    state: &AppState,
    trace_id: Uuid,
    job: &AiJob,
    metadata: &ModelRunMetadata,
    cancelled_by: &str,
    reason: &str,
) -> Result<(), WorkflowError> {
    let payload = json!({
        "type": "session_scheduler.cancelled",
        "event_id": "FR-EVT-SESS-SCHED-004",
        "session_id": metadata.session_id,
        "job_id": job.job_id.to_string(),
        "job_kind": "model_run",
        "lane": metadata.lane.as_str(),
        "priority": metadata.priority,
        "concurrency_group": metadata.concurrency_group,
        "attempt": 1,
        "cancelled_by": cancelled_by,
        "reason": reason,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionSchedulerCancelled,
            FlightRecorderActor::System,
            trace_id,
            payload,
        )
        .with_job_id(job.job_id.to_string())
        .with_model_session_id(metadata.session_id.clone())
        .with_session_span(session_span_for_id(&metadata.session_id))
        .with_activity_span(model_run_span_for_job(job)),
    )
    .await
}

async fn emit_session_spawn_requested_event(
    state: &AppState,
    trace_id: Uuid,
    metadata: &ModelRunMetadata,
) -> Result<(), WorkflowError> {
    let payload = json!({
        "type": "session.spawn_requested",
        "event_id": "FR-EVT-SESS-SPAWN-001",
        "requester_session_id": metadata.parent_session_id.as_deref().unwrap_or_default(),
        "child_role": metadata.role,
        "spawn_depth": metadata.spawn_depth,
        "spawn_mode": metadata.execution_mode,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionSpawnRequested,
            FlightRecorderActor::System,
            trace_id,
            payload,
        ),
    )
    .await
}

async fn emit_session_spawn_accepted_event(
    state: &AppState,
    trace_id: Uuid,
    metadata: &ModelRunMetadata,
) -> Result<(), WorkflowError> {
    let payload = json!({
        "type": "session.spawn_accepted",
        "event_id": "FR-EVT-SESS-SPAWN-002",
        "requester_session_id": metadata.parent_session_id.as_deref().unwrap_or_default(),
        "child_session_id": metadata.session_id,
        "child_role": metadata.role,
        "spawn_depth": metadata.spawn_depth,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionSpawnAccepted,
            FlightRecorderActor::System,
            trace_id,
            payload,
        ),
    )
    .await
}

async fn emit_session_spawn_rejected_event(
    state: &AppState,
    trace_id: Uuid,
    metadata: &ModelRunMetadata,
    reason: &str,
    active_children_count: usize,
) -> Result<(), WorkflowError> {
    let payload = json!({
        "type": "session.spawn_rejected",
        "event_id": "FR-EVT-SESS-SPAWN-003",
        "requester_session_id": metadata.parent_session_id.as_deref().unwrap_or_default(),
        "rejection_reason": reason,
        "spawn_depth": metadata.spawn_depth,
        "active_children_count": active_children_count,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionSpawnRejected,
            FlightRecorderActor::System,
            trace_id,
            payload,
        ),
    )
    .await
}

fn spawn_announce_back_status(final_status: &JobState) -> &'static str {
    match final_status {
        JobState::Completed | JobState::CompletedWithIssues => "completed",
        JobState::Cancelled => "cancelled",
        JobState::Failed | JobState::Poisoned | JobState::Stalled => "failed",
        JobState::Running | JobState::Queued => "failed",
        JobState::AwaitingUser | JobState::AwaitingValidation => "failed",
    }
}

async fn emit_session_spawn_announce_back_event(
    state: &AppState,
    trace_id: Uuid,
    job: &AiJob,
    metadata: &ModelRunMetadata,
    final_status: &JobState,
    summary_artifact_id: Option<String>,
) -> Result<(), WorkflowError> {
    let status = spawn_announce_back_status(final_status);
    let mailbox_message_id = format!("mailbox:{}/announce_back", metadata.session_id);
    let payload = json!({
        "type": "session.announce_back",
        "event_id": "FR-EVT-SESS-SPAWN-004",
        "child_session_id": metadata.session_id,
        "requester_session_id": metadata.parent_session_id.as_deref().unwrap_or_default(),
        "status": status,
        "summary_artifact_id": summary_artifact_id,
        "mailbox_message_id": mailbox_message_id,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionSpawnAnnounceBack,
            FlightRecorderActor::System,
            trace_id,
            payload,
        )
        .with_job_id(job.job_id.to_string())
        .with_model_session_id(metadata.session_id.clone())
        .with_session_span(session_span_for_id(&metadata.session_id))
        .with_activity_span(model_run_span_for_job(job)),
    )
    .await
}

async fn emit_session_cascade_cancel_event(
    state: &AppState,
    trace_id: Uuid,
    root_session_id: &str,
    cancelled_session_ids: &[String],
    reason: &str,
) -> Result<(), WorkflowError> {
    let payload = json!({
        "type": "session.cascade_cancel",
        "event_id": "FR-EVT-SESS-SPAWN-005",
        "root_session_id": root_session_id,
        "cancelled_session_ids": cancelled_session_ids,
        "reason": reason,
    });
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionCascadeCancel,
            FlightRecorderActor::System,
            trace_id,
            payload,
        ),
    )
    .await
}

fn session_span_for_id(session_id: &str) -> String {
    model_session_span_id(session_id)
}

fn model_run_span_for_job(job: &AiJob) -> String {
    model_run_activity_span_id(job.job_id.to_string().as_str())
}

async fn emit_session_created_event(
    state: &AppState,
    trace_id: Uuid,
    job: &AiJob,
    metadata: &ModelRunMetadata,
) -> Result<(), WorkflowError> {
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionCreated,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "type": "session.created",
                "event_id": "FR-EVT-SESS-001",
                "session_id": metadata.session_id,
                "state": "CREATED",
                "job_id": job.job_id.to_string(),
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_model_session_id(metadata.session_id.clone())
        .with_session_span(session_span_for_id(&metadata.session_id)),
    )
    .await
}

async fn emit_session_state_change_event(
    state: &AppState,
    trace_id: Uuid,
    job: &AiJob,
    session_id: &str,
    from_state: &str,
    to_state: &str,
) -> Result<(), WorkflowError> {
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionStateChange,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "type": "session.state_change",
                "event_id": "FR-EVT-SESS-002",
                "session_id": session_id,
                "from_state": from_state,
                "to_state": to_state,
                "job_id": job.job_id.to_string(),
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_model_session_id(session_id.to_string())
        .with_session_span(session_span_for_id(session_id))
        .with_activity_span(model_run_span_for_job(job)),
    )
    .await
}

async fn emit_session_message_event(
    state: &AppState,
    trace_id: Uuid,
    job: &AiJob,
    session_id: &str,
    message: &crate::storage::SessionMessage,
) -> Result<(), WorkflowError> {
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionMessage,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "type": "session.message",
                "event_id": "FR-EVT-SESS-003",
                "session_id": session_id,
                "message_id": message.message_id.as_str(),
                "role": message.role.as_str(),
                "token_count": message.token_count,
                "content_artifact_id": message.content_artifact_id.as_str(),
                "redacted": message.redacted,
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_model_session_id(session_id.to_string())
        .with_session_span(session_span_for_id(session_id))
        .with_activity_span(model_run_span_for_job(job)),
    )
    .await
}

async fn emit_session_completed_observability_events(
    state: &AppState,
    trace_id: Uuid,
    job: &AiJob,
    metadata: &ModelRunMetadata,
    output_payload: Option<&Value>,
) -> Result<(), WorkflowError> {
    let messages = state
        .storage
        .list_session_messages(metadata.session_id.as_str())
        .await?;
    let total_tokens: i64 = messages
        .iter()
        .filter_map(|message| message.token_count)
        .sum();
    let output = match output_payload {
        Some(value) => value.clone(),
        None => state
            .storage
            .get_ai_job(job.job_id.to_string().as_str())
            .await?
            .job_outputs
            .unwrap_or(Value::Null),
    };
    let total_cost_usd = output
        .get("estimated_cost_usd")
        .and_then(Value::as_f64)
        .or(metadata.estimated_cost_usd);

    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::SessionCompleted,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "type": "session.completed",
                "event_id": "FR-EVT-SESS-004",
                "session_id": metadata.session_id,
                "job_id": job.job_id.to_string(),
                "total_tokens": total_tokens,
                "messages_count": messages.len() as u64,
                "total_cost_usd": total_cost_usd,
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_model_session_id(metadata.session_id.clone())
        .with_session_span(session_span_for_id(&metadata.session_id))
        .with_activity_span(model_run_span_for_job(job)),
    )
    .await?;

    if let Some(threshold) = metadata.max_tokens_budget {
        if total_tokens > threshold {
            record_event_required(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::SessionBudgetWarning,
                    FlightRecorderActor::System,
                    trace_id,
                    json!({
                        "type": "session.budget_warning",
                        "event_id": "FR-EVT-SESS-005",
                        "session_id": metadata.session_id,
                        "job_id": job.job_id.to_string(),
                        "metric": "total_tokens",
                        "current_value": total_tokens as f64,
                        "threshold_value": threshold as f64,
                    }),
                )
                .with_job_id(job.job_id.to_string())
                .with_model_session_id(metadata.session_id.clone())
                .with_session_span(session_span_for_id(&metadata.session_id))
                .with_activity_span(model_run_span_for_job(job)),
            )
            .await?;
        }
    }

    Ok(())
}

async fn ensure_model_session_artifact_refs(
    state: &AppState,
    job: &AiJob,
    metadata: &ModelRunMetadata,
) -> Result<(), WorkflowError> {
    let session = state
        .storage
        .upsert_model_session(NewModelSession {
            engine_profile_binding: None,
            session_id: metadata.session_id.clone(),
            parent_session_id: metadata.parent_session_id.clone(),
            spawn_depth: metadata.spawn_depth,
            state: ModelSessionState::Created,
            model_id: metadata.model_id.clone(),
            backend: metadata.backend.clone(),
            parameter_class: metadata.parameter_class.clone(),
            role: metadata.role.clone(),
            wp_id: metadata.wp_id.clone(),
            mt_id: metadata.mt_id.clone(),
            work_profile_id: metadata.work_profile_id.clone(),
            execution_mode: metadata.execution_mode.clone(),
            memory_policy: metadata.memory_policy.clone(),
            consent_receipt_id: metadata.consent_receipt_id.clone(),
            capability_grants: metadata.capability_grants.clone(),
            capability_token_ids: metadata.capability_token_ids.clone(),
            job_id: Some(job.job_id),
            checkpoint_artifact_id: None,
            last_checkpoint_at: None,
            checkpoint_count: 0,
            // MT-142: durable session identity -- the model that runs the
            // session, acting in its declared role.
            agent: Some(format!("{}:{}", metadata.role, metadata.model_id)),
            purpose: metadata.mt_id.clone().or_else(|| metadata.wp_id.clone()),
        })
        .await?;
    state.session_registry.upsert_session(session).await;
    emit_session_created_event(state, derive_trace_id(job, None), job, metadata).await?;

    for entry in &metadata.session_messages {
        let mut role = entry.role.clone();
        let mut attachments = entry.attachments.clone();

        // TRUST-002: persist cross-session provenance in a structured, queryable way.
        if let (Some(source_session_id), Some(source_role), Some(source_trusted)) = (
            entry.source_session_id.as_deref(),
            entry.source_role.as_ref(),
            entry.source_trusted,
        ) {
            attachments.push(format!("provenance:source_session_id={source_session_id}"));
            attachments.push(format!("provenance:source_role={}", source_role.as_str()));
            attachments.push(format!("provenance:source_trusted={source_trusted}"));
            attachments.push(format!(
                "provenance:source_content_hash={}",
                entry.content_hash.as_str()
            ));
        }

        // TRUST-001: external sources MAY NOT inject SYSTEM; downgrade to USER with attribution.
        if matches!(role, SessionMessageRole::System) {
            role = SessionMessageRole::User;
            attachments.push("provenance:original_role=SYSTEM".to_string());
            attachments.push("provenance:injected_by=external".to_string());

            record_event_safely(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::System,
                    FlightRecorderActor::System,
                    derive_trace_id(job, None),
                    json!({
                        "type": "trust_boundary.system_downgrade",
                        "job_id": job.job_id.to_string(),
                        "session_id": metadata.session_id.as_str(),
                        "message_id": entry.message_id.as_deref(),
                        "from_role": "SYSTEM",
                        "to_role": "USER",
                        "source_session_id": entry.source_session_id.as_deref(),
                        "source_trusted": entry.source_trusted,
                    }),
                )
                .with_job_id(job.job_id.to_string())
                .with_model_session_id(metadata.session_id.clone()),
            )
            .await;
        }

        let stored_message = state
            .storage
            .append_session_message(NewSessionMessage {
                message_id: entry.message_id.clone(),
                session_id: metadata.session_id.clone(),
                role,
                content_hash: entry.content_hash.clone(),
                content_artifact_id: entry.content_artifact_id.clone(),
                token_count: entry.token_count,
                redacted: entry.redacted,
                tool_call_id: entry.tool_call_id.clone(),
                attachments,
            })
            .await?;
        emit_session_message_event(
            state,
            derive_trace_id(job, None),
            job,
            &metadata.session_id,
            &stored_message,
        )
        .await?;
    }

    Ok(())
}

async fn ensure_model_session_worktree_allocation(
    state: &AppState,
    metadata: &ModelRunMetadata,
) -> Result<(), WorkflowError> {
    if state
        .session_registry
        .get_session_worktree_path(&metadata.session_id)
        .await
        .is_none()
    {
        let repo_root =
            repo_root_from_manifest_dir().map_err(|e| WorkflowError::Terminal(e.to_string()))?;
        let allocation =
            ensure_session_worktree_allocation(&repo_root, metadata.session_id.as_str())
                .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
        state
            .session_registry
            .register_session_worktree_allocation(allocation)
            .await;
    }

    Ok(())
}

async fn ensure_model_run_workflow_run(
    state: &AppState,
    job: &AiJob,
    trace_id: Uuid,
) -> Result<WorkflowRun, WorkflowError> {
    let run = if let Some(run_id) = job.workflow_run_id {
        state
            .storage
            .update_workflow_run_status(run_id, JobState::Queued, None)
            .await?
    } else {
        state
            .storage
            .create_workflow_run(job.job_id, JobState::Queued, Some(Utc::now()))
            .await?
    };

    state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id: job.job_id,
            state: JobState::Queued,
            error_message: None,
            status_reason: "queued".to_string(),
            metrics: None,
            workflow_run_id: Some(run.id),
            trace_id: Some(trace_id),
            job_outputs: None,
        })
        .await?;

    Ok(run)
}

async fn enqueue_model_run_job(
    state: &AppState,
    job: AiJob,
    trace_id: Uuid,
) -> Result<WorkflowRun, WorkflowError> {
    let metadata = parse_model_run_metadata(&job)?;
    let limits = state.session_registry.spawn_limits().await;
    let parent_session = if let Some(parent_session_id) = metadata.parent_session_id.as_deref() {
        Some(
            state
                .session_registry
                .get_model_session(state, parent_session_id)
                .await?,
        )
    } else {
        None
    };
    let parent_children = if let Some(parent_session_id) = metadata.parent_session_id.as_deref() {
        state
            .session_registry
            .active_children_for_parent(parent_session_id)
            .await
    } else {
        0
    };
    let request = SessionSpawnRequest {
        schema_version: SESSION_SPAWN_SCHEMA_VERSION_V1.to_string(),
        session_id: metadata.session_id.clone(),
        parent_session_id: metadata.parent_session_id.clone(),
        spawn_depth: metadata.spawn_depth,
        capability_grants: metadata.capability_grants.clone(),
        capability_token_ids: metadata.capability_token_ids.clone(),
    };
    let validation =
        validate_spawn_request(&request, parent_session.as_ref(), parent_children, &limits);
    if metadata.parent_session_id.is_some() {
        emit_session_spawn_requested_event(state, trace_id, &metadata).await?;
    }
    if !validation.allowed {
        let reason = validation
            .reasons
            .first()
            .cloned()
            .unwrap_or_else(|| "session spawn request rejected".to_string());
        if metadata.parent_session_id.is_some() {
            emit_session_spawn_rejected_event(
                state,
                trace_id,
                &metadata,
                reason.as_str(),
                parent_children,
            )
            .await?;
        }
        return Err(WorkflowError::Terminal(
            validation.reasons.first().cloned().unwrap_or(reason),
        ));
    }

    ensure_model_session_artifact_refs(state, &job, &metadata).await?;

    let run = ensure_model_run_workflow_run(state, &job, trace_id).await?;
    let queued = list_queued_model_run_jobs(state).await?;
    let queue_depth = queued.len();

    emit_session_scheduler_enqueue_event(state, trace_id, &job, &metadata, queue_depth).await?;
    if metadata.parent_session_id.is_some() {
        emit_session_spawn_accepted_event(state, trace_id, &metadata).await?;
    }
    kick_model_run_dispatcher(state.clone());

    Ok(run)
}

fn kick_model_run_dispatcher(state: AppState) {
    tokio::spawn(async move {
        if let Err(err) = run_model_run_dispatch_loop(state.clone()).await {
            tracing::warn!(
                target: "handshake_core::session_scheduler",
                error = %err,
                "model_run_dispatch_loop_failed"
            );
        }
    });
}

pub async fn repair_model_run_workflow_bindings(state: &AppState) -> Result<u64, WorkflowError> {
    let queued = list_queued_model_run_jobs(state).await?;
    let mut repaired = 0;

    for job in queued {
        if job.workflow_run_id.is_some() {
            continue;
        }

        let trace_id = derive_trace_id(&job, None);
        ensure_model_run_workflow_run(state, &job, trace_id).await?;
        repaired += 1;
    }

    Ok(repaired)
}

#[derive(Debug, Clone)]
struct ModelRunDispatchDenied {
    provider: String,
    reason: String,
    backoff_ms: u64,
}

#[derive(Debug, Clone)]
enum ModelRunDispatchGate {
    Allowed {
        provider: String,
        reservation: Option<RateLimitReservation>,
    },
    Denied(ModelRunDispatchDenied),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelRunDispatchStep {
    Continue,
    Stop,
}

async fn model_run_dispatch_gate(
    state: &AppState,
    job: &AiJob,
    metadata: &ModelRunMetadata,
    config: &SessionSchedulerConfig,
) -> Result<ModelRunDispatchGate, WorkflowError> {
    let running = list_running_model_run_jobs(state).await?;

    // Registry is the runtime authority for session lifecycle reads (storage hydration on cache-miss).
    let candidate = state
        .session_registry
        .get_model_session_by_job_id(state, job.job_id)
        .await?;
    let provider = candidate.backend.clone();

    if matches!(
        candidate.state,
        ModelSessionState::Completed | ModelSessionState::Failed | ModelSessionState::Cancelled
    ) {
        return Ok(ModelRunDispatchGate::Denied(ModelRunDispatchDenied {
            provider,
            reason: "session_not_dispatchable".to_string(),
            backoff_ms: 0,
        }));
    }

    if running.len() >= config.max_concurrent_sessions_global {
        return Ok(ModelRunDispatchGate::Denied(ModelRunDispatchDenied {
            provider,
            reason: "concurrency_limit_exceeded_queued".to_string(),
            backoff_ms: 0,
        }));
    }

    let mut same_provider = 0_usize;
    let mut same_model = 0_usize;
    for running_job in &running {
        if let Ok(active_session) = state
            .session_registry
            .get_model_session_by_job_id(state, running_job.job_id)
            .await
        {
            if active_session.backend == candidate.backend {
                same_provider = same_provider.saturating_add(1);
            }
            if active_session.model_id == candidate.model_id {
                same_model = same_model.saturating_add(1);
            }
        }
    }

    if same_provider >= config.max_concurrent_sessions_per_provider {
        return Ok(ModelRunDispatchGate::Denied(ModelRunDispatchDenied {
            provider,
            reason: "provider_concurrency_limit_exceeded_queued".to_string(),
            backoff_ms: 0,
        }));
    }
    if same_model >= config.max_concurrent_sessions_per_model {
        return Ok(ModelRunDispatchGate::Denied(ModelRunDispatchDenied {
            provider,
            reason: "model_concurrency_limit_exceeded_queued".to_string(),
            backoff_ms: 0,
        }));
    }

    // INV-SCHED-003: token-bucket time-based rate limiting with deterministic backoff.
    let token_budget = metadata.max_tokens_budget.unwrap_or(0).max(0) as u64;
    match state
        .session_registry
        .try_acquire_rate_limit(provider.as_str(), token_budget)
        .await
    {
        RateLimitOutcome::Unlimited => Ok(ModelRunDispatchGate::Allowed {
            provider,
            reservation: None,
        }),
        RateLimitOutcome::Allowed(reservation) => Ok(ModelRunDispatchGate::Allowed {
            provider,
            reservation: Some(reservation),
        }),
        RateLimitOutcome::Denied { reason, backoff_ms } => {
            Ok(ModelRunDispatchGate::Denied(ModelRunDispatchDenied {
                provider,
                reason,
                backoff_ms,
            }))
        }
    }
}

async fn dispatch_model_run_job(state: &AppState, job: AiJob) -> Result<(), WorkflowError> {
    let metadata = parse_model_run_metadata(&job)?;
    let trace_id = derive_trace_id(&job, None);
    let now = Utc::now();
    let queue_wait_ms = now
        .signed_duration_since(job.created_at)
        .num_milliseconds()
        .max(0) as u64;

    let workflow_run = if let Some(run_id) = job.workflow_run_id {
        state
            .storage
            .update_workflow_run_status(run_id, JobState::Running, None)
            .await?
    } else {
        state
            .storage
            .create_workflow_run(job.job_id, JobState::Running, Some(now))
            .await?
    };
    if let Ok(access) = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone) {
        access.cache(|slot| slot.workflow_run = Some(workflow_run.clone()))?;
    }
    state
        .storage
        .heartbeat_workflow(workflow_run.id, now)
        .await?;

    let node_exec = state
        .storage
        .create_workflow_node_execution(NewNodeExecution {
            workflow_run_id: workflow_run.id,
            node_id: job.job_id.to_string(),
            node_type: job.job_kind.as_str().to_string(),
            status: JobState::Running,
            sequence: 1,
            input_payload: job.job_inputs.clone(),
            started_at: now,
        })
        .await?;

    if let Ok(access) = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone) {
        access.cache(|slot| slot.node = Some(node_exec.clone()))?;
    }

    state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id: job.job_id,
            state: JobState::Running,
            error_message: None,
            status_reason: "running".to_string(),
            metrics: None,
            workflow_run_id: Some(workflow_run.id),
            trace_id: Some(trace_id),
            job_outputs: None,
        })
        .await?;

    let session = state
        .storage
        .update_model_session_state(
            metadata.session_id.as_str(),
            ModelSessionState::Active,
            Some(job.job_id),
        )
        .await?;
    if let Ok(access) = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone) {
        access.cache(|slot| slot.session_update = Some(session.clone()))?;
    }
    state.session_registry.upsert_session(session).await;
    emit_session_state_change_event(
        state,
        trace_id,
        &job,
        &metadata.session_id,
        "CREATED",
        "ACTIVE",
    )
    .await?;

    emit_session_scheduler_dispatch_event(state, trace_id, &job, &metadata, queue_wait_ms).await?;

    if let Ok(access) = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone) {
        access.cache(|slot| {
            slot.workflow_run = Some(workflow_run.clone());
            slot.node = Some(node_exec.clone());
        })?;
        let state_for_run = state.clone();
        let scoped_access = access.clone();
        let engine = access.engine.upgrade().ok_or_else(|| WorkflowError::Terminal("operator chat engine owner unavailable".to_owned()))?;
        let mut resources = engine.lock().map_err(|_| WorkflowError::Terminal("operator chat engine resources unknown".to_owned()))?;
        let slot = &mut resources.jobs[access.slot];
        if slot.workflow_task.is_some() || slot.workflow_result.is_some() {
            return Err(WorkflowError::Terminal("operator chat workflow already started".to_owned()));
        }
        slot.workflow_task = Some(tokio::spawn(OPERATOR_CHAT_OWNED_RUN.scope(scoped_access, async move {
            run_and_finalize_workflow_job(state_for_run, job, workflow_run, node_exec, trace_id, None, None).await
        })));
        return Ok(());
    }

    let state_for_run = state.clone();
    let state_for_failure = state.clone();
    let job_id = job.job_id;
    let workflow_run_id = workflow_run.id;
    let node_exec_id = node_exec.id;
    tokio::spawn(async move {
        if let Err(err) =
            run_and_finalize_workflow_job(state_for_run, job, workflow_run, node_exec, trace_id, None, None)
                .await
        {
            mark_workflow_job_failed_if_non_terminal(
                &state_for_failure,
                job_id,
                workflow_run_id,
                node_exec_id,
                trace_id,
                err.to_string(),
            )
            .await;
        }
    });

    Ok(())
}

async fn run_model_run_dispatch_loop(state: AppState) -> Result<(), WorkflowError> {
    let _guard = state.session_registry.dispatch_lock.lock().await;
    let config = state.session_registry.scheduler_config().await;

    loop {
        let queued = list_queued_model_run_jobs(&state).await?;
        let next_job = {
            let inner = state.session_registry.inner.read().await;
            queued.into_iter().find(|job| {
                let observed = inner.session_id_by_job_id.get(&job.job_id)
                    .map(|session_id| RegistrySessionKey::Session(session_id.clone()));
                let row = observed.as_ref()
                    .and_then(|key| inner.multi_model_session.active_sessions.get(key))
                    .or_else(|| inner.multi_model_session.active_sessions.get(&RegistrySessionKey::PendingJob(job.job_id)));
                row.map(|row| row.disposition() == handshake_workflow_lifecycle::DispatchDisposition::Unmanaged)
                    .unwrap_or(true)
            })
        };
        let Some(next_job) = next_job else {
            break;
        };
        if matches!(
            dispatch_queued_model_run_job(&state, next_job, &config).await?,
            ModelRunDispatchStep::Stop
        ) {
            break;
        }
    }

    Ok(())
}

async fn dispatch_queued_model_run_job(
    state: &AppState,
    next_job: AiJob,
    config: &SessionSchedulerConfig,
) -> Result<ModelRunDispatchStep, WorkflowError> {
    let trace_id = derive_trace_id(&next_job, None);
    let workflow_run = ensure_model_run_workflow_run(state, &next_job, trace_id).await?;
    let next_job = state
        .storage
        .get_ai_job(&next_job.job_id.to_string())
        .await?;

    let metadata = match parse_model_run_metadata(&next_job) {
        Ok(metadata) => metadata,
        Err(err) => {
            state
                .storage
                .update_workflow_run_status(
                    workflow_run.id,
                    JobState::Failed,
                    Some(err.to_string()),
                )
                .await?;
            state
                .storage
                .update_ai_job_status(JobStatusUpdate {
                    job_id: next_job.job_id,
                    state: JobState::Failed,
                    error_message: Some(err.to_string()),
                    status_reason: err.to_string(),
                    metrics: None,
                    workflow_run_id: Some(workflow_run.id),
                    trace_id: Some(trace_id),
                    job_outputs: None,
                })
                .await?;
            return Ok(ModelRunDispatchStep::Continue);
        }
    };

    match model_run_dispatch_gate(state, &next_job, &metadata, config).await? {
        ModelRunDispatchGate::Allowed { reservation, .. } => {
            if let Err(err) = dispatch_model_run_job(state, next_job).await {
                if let Some(reservation) = reservation {
                    state.session_registry.refund_rate_limit(reservation).await;
                }
                return Err(err);
            }
        }
        ModelRunDispatchGate::Denied(denied) => {
            if denied.reason == "session_not_dispatchable" {
                state
                    .storage
                    .update_workflow_run_status(
                        workflow_run.id,
                        JobState::Failed,
                        Some(denied.reason.clone()),
                    )
                    .await?;
                state
                    .storage
                    .update_ai_job_status(JobStatusUpdate {
                        job_id: next_job.job_id,
                        state: JobState::Failed,
                        error_message: Some(denied.reason.clone()),
                        status_reason: denied.reason,
                        metrics: None,
                        workflow_run_id: Some(workflow_run.id),
                        trace_id: Some(trace_id),
                        job_outputs: None,
                    })
                    .await?;
                return Ok(ModelRunDispatchStep::Continue);
            }

            let wait_ms = Utc::now()
                .signed_duration_since(next_job.created_at)
                .num_milliseconds()
                .max(0) as u64;
            emit_session_scheduler_rate_limited_event(
                state,
                derive_trace_id(&next_job, None),
                &next_job,
                &metadata,
                denied.provider.as_str(),
                wait_ms,
                denied.backoff_ms,
                denied.reason.as_str(),
            )
            .await?;

            let retry_ms = denied.backoff_ms.max(100);
            let state_clone = state.clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(retry_ms)).await;
                kick_model_run_dispatcher(state_clone);
            });

            return Ok(ModelRunDispatchStep::Stop);
        }
    }

    Ok(ModelRunDispatchStep::Continue)
}

async fn is_model_run_cancel_requested(
    state: &AppState,
    job_id: Uuid,
) -> Result<bool, WorkflowError> {
    let current = state
        .storage
        .get_ai_job(job_id.to_string().as_str())
        .await?;
    Ok(matches!(current.state, JobState::Cancelled))
}

async fn model_run_cancel_reason(state: &AppState, job_id: Uuid) -> Result<String, WorkflowError> {
    let current = state
        .storage
        .get_ai_job(job_id.to_string().as_str())
        .await?;
    let reason = if current.status_reason.trim().is_empty() {
        "cancelled".to_string()
    } else {
        current.status_reason
    };
    Ok(reason)
}

async fn persist_model_run_session_state(
    state: &AppState,
    job: &AiJob,
    metadata: &ModelRunMetadata,
    session_state: ModelSessionState,
) -> Result<(), WorkflowError> {
    let session = state
        .storage
        .update_model_session_state(
            metadata.session_id.as_str(),
            session_state,
            Some(job.job_id),
        )
        .await?;
    if let Ok(access) = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone) {
        access.cache(|slot| slot.session_update = Some(session.clone()))?;
    }
    state.session_registry.upsert_session(session).await;
    Ok(())
}

async fn run_model_run_job(
    state: &AppState,
    job: &AiJob,
    trace_id: Uuid,
) -> Result<RunJobOutcome, WorkflowError> {
    let metadata = parse_model_run_metadata(job)?;
    if OPERATOR_CHAT_OWNED_RUN.try_with(|_| ()).is_ok() {
        return run_model_run_job_inner(state, job, trace_id, metadata).await;
    }
    let timeout_duration = model_run_timeout_duration(metadata.timeout_ms);
    match tokio::time::timeout(
        timeout_duration,
        run_model_run_job_inner(state, job, trace_id, metadata.clone()),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => model_run_timeout_outcome(state, job, trace_id, &metadata).await,
    }
}

fn model_run_timeout_duration(timeout_ms: i64) -> Duration {
    Duration::from_millis(timeout_ms.max(1) as u64)
}

async fn model_run_timeout_outcome(
    state: &AppState,
    job: &AiJob,
    trace_id: Uuid,
    metadata: &ModelRunMetadata,
) -> Result<RunJobOutcome, WorkflowError> {
    let timeout_ms = metadata.timeout_ms.max(1);
    let reason = format!("model_run_timeout after {timeout_ms}ms");
    let output = json!({
        "session_id": metadata.session_id.as_str(),
        "timeout_ms": timeout_ms,
        "error": "model_run_timeout",
    });
    persist_model_run_session_state(state, job, metadata, ModelSessionState::Failed).await?;
    emit_session_state_change_event(
        state,
        trace_id,
        job,
        &metadata.session_id,
        "ACTIVE",
        "FAILED",
    )
    .await?;
    emit_session_completed_observability_events(state, trace_id, job, metadata, Some(&output))
        .await?;
    if metadata.parent_session_id.is_some() {
        emit_session_spawn_announce_back_event(
            state,
            trace_id,
            job,
            metadata,
            &JobState::Failed,
            None,
        )
        .await?;
    }
    Ok(RunJobOutcome {
        state: JobState::Failed,
        status_reason: "timeout".to_string(),
        output: Some(output),
        error_message: Some(reason),
    })
}

async fn run_model_run_job_inner(
    state: &AppState,
    job: &AiJob,
    trace_id: Uuid,
    metadata: ModelRunMetadata,
) -> Result<RunJobOutcome, WorkflowError> {
    if is_model_run_cancel_requested(state, job.job_id).await? {
        let reason = model_run_cancel_reason(state, job.job_id).await?;
        return Ok(RunJobOutcome {
            state: JobState::Cancelled,
            status_reason: reason.clone(),
            output: None,
            error_message: Some(reason),
        });
    }

    if metadata.simulate_duration_ms > 0 {
        let mut waited = 0_u64;
        while waited < metadata.simulate_duration_ms {
            sleep(Duration::from_millis(20)).await;
            waited = waited.saturating_add(20);
            if is_model_run_cancel_requested(state, job.job_id).await? {
                let reason = model_run_cancel_reason(state, job.job_id).await?;
                return Ok(RunJobOutcome {
                    state: JobState::Cancelled,
                    status_reason: reason.clone(),
                    output: None,
                    error_message: Some(reason),
                });
            }
        }
    }

    let provider_is_cloud = matches!(state.llm_client.profile().model_tier, ModelTier::Cloud)
        || metadata.backend.trim().eq_ignore_ascii_case("cloud");
    let mut model_id = metadata.model_id.clone();
    if let Some(catalog) = state.llm_client.model_catalog() {
        let no_question = metadata.prompt.trim().is_empty();
        let refused = |reason: String| RunJobOutcome {
            state: JobState::Failed,
            status_reason: LOCAL_MODEL_NOT_AVAILABLE.to_string(),
            output: None,
            error_message: Some(reason),
        };
        if provider_is_cloud {
            let asked = model_id.trim();
            if catalog.entry(asked).is_some() || catalog.list().iter().any(|entry| entry.display_name == asked) {
                return Ok(refused("This is a local model. A cloud launch cannot use it.".to_string()));
            }
        } else if metadata.backend.trim().eq_ignore_ascii_case("local")
            // A question to an id goes to the client as it is, which knows the ids itself.
            && (no_question || Uuid::parse_str(model_id.trim()).is_err())
        {
            let model = match loaded_answer_model(&catalog, &model_id) {
                Ok(model) => model,
                Err(reason) => return Ok(refused(reason)),
            };
            if no_question {
                // The model is ready, and it is not asked to write anything.
                let output = json!({
                    "session_id": metadata.session_id.as_str(),
                    "model_id": model.model_id,
                    "model_name": model.display_name,
                });
                return complete_model_run(state, job, trace_id, &metadata, output, None, MODEL_LOADED_WITHOUT_QUESTION)
                    .await;
            }
            model_id = model.model_id;
        }
    }

    let mut request = CompletionRequest::new(trace_id, metadata.prompt.clone(), model_id);
    if let Some(max_tokens_budget) = metadata.max_tokens_budget {
        if max_tokens_budget > 0 {
            request = request.with_max_tokens(max_tokens_budget as u32);
        }
    }

    // INV-CONSENT-001: No cloud model call without valid ConsentReceipt bound to the target session.
    if provider_is_cloud {
        let inputs = model_run_inputs(job);
        let bundle_value = inputs
            .and_then(|m| m.get("cloud_escalation_bundle"))
            .cloned();
        let bundle = match bundle_value {
            Some(value) => match serde_json::from_value::<CloudEscalationBundleV0_4>(value) {
                Ok(bundle) => Some(bundle),
                Err(err) => {
                    record_event_safely(
                        state,
                        FlightRecorderEvent::new(
                            FlightRecorderEventType::CloudEscalationDenied,
                            FlightRecorderActor::System,
                            trace_id,
                            json!({
                                "type": "cloud_escalation_denied",
                                "request_id": job.job_id.to_string(),
                                "reason": "cloud_consent_bundle_invalid",
                                "requested_model_id": metadata.model_id,
                                "consent_receipt_id": metadata.consent_receipt_id,
                                "session_id": metadata.session_id,
                                "outcome": "denied",
                            }),
                        )
                        .with_job_id(job.job_id.to_string())
                        .with_model_session_id(metadata.session_id.clone()),
                    )
                    .await;
                    persist_model_run_session_state(
                        state,
                        job,
                        &metadata,
                        ModelSessionState::Blocked,
                    )
                    .await?;
                    return Ok(RunJobOutcome {
                        state: JobState::AwaitingUser,
                        status_reason: "paused_cloud_consent".to_string(),
                        output: None,
                        error_message: Some(format!("invalid cloud_escalation_bundle: {err}")),
                    });
                }
            },
            None => None,
        };

        let Some(bundle) = bundle else {
            record_event_safely(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::CloudEscalationDenied,
                    FlightRecorderActor::System,
                    trace_id,
                    json!({
                        "type": "cloud_escalation_denied",
                        "request_id": job.job_id.to_string(),
                        "reason": "cloud_consent_required",
                        "requested_model_id": metadata.model_id,
                        "consent_receipt_id": metadata.consent_receipt_id,
                        "session_id": metadata.session_id,
                        "outcome": "denied",
                    }),
                )
                .with_job_id(job.job_id.to_string())
                .with_model_session_id(metadata.session_id.clone()),
            )
            .await;
            persist_model_run_session_state(state, job, &metadata, ModelSessionState::Blocked)
                .await?;
            return Ok(RunJobOutcome {
                state: JobState::AwaitingUser,
                status_reason: "paused_cloud_consent".to_string(),
                output: None,
                error_message: Some("cloud_consent_required".to_string()),
            });
        };

        // Bind cloud consent bundle to this ModelSession (fail-closed).
        if bundle.request.session_id.as_deref().map(|v| v.trim())
            != Some(metadata.session_id.as_str())
        {
            record_event_safely(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::CloudEscalationDenied,
                    FlightRecorderActor::System,
                    trace_id,
                    json!({
                        "type": "cloud_escalation_denied",
                        "request_id": bundle.request.request_id,
                        "reason": "cloud_consent_session_mismatch",
                        "requested_model_id": metadata.model_id,
                        "consent_receipt_id": bundle.consent_receipt.consent_receipt_id,
                        "consent_scope": bundle.consent_receipt.consent_scope,
                        "session_id": metadata.session_id,
                        "session_ids": bundle.consent_receipt.session_ids,
                        "outcome": "denied",
                    }),
                )
                .with_job_id(job.job_id.to_string())
                .with_model_session_id(metadata.session_id.clone()),
            )
            .await;
            persist_model_run_session_state(state, job, &metadata, ModelSessionState::Blocked)
                .await?;
            return Ok(RunJobOutcome {
                state: JobState::AwaitingUser,
                status_reason: "paused_cloud_consent".to_string(),
                output: None,
                error_message: Some("cloud_consent_session_mismatch".to_string()),
            });
        }

        if metadata
            .consent_receipt_id
            .as_deref()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            != Some(bundle.consent_receipt.consent_receipt_id.as_str())
        {
            record_event_safely(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::CloudEscalationDenied,
                    FlightRecorderActor::System,
                    trace_id,
                    json!({
                        "type": "cloud_escalation_denied",
                        "request_id": bundle.request.request_id,
                        "reason": "cloud_consent_receipt_id_mismatch",
                        "requested_model_id": metadata.model_id,
                        "consent_receipt_id": bundle.consent_receipt.consent_receipt_id,
                        "session_id": metadata.session_id,
                        "outcome": "denied",
                    }),
                )
                .with_job_id(job.job_id.to_string())
                .with_model_session_id(metadata.session_id.clone()),
            )
            .await;
            persist_model_run_session_state(state, job, &metadata, ModelSessionState::Blocked)
                .await?;
            return Ok(RunJobOutcome {
                state: JobState::AwaitingUser,
                status_reason: "paused_cloud_consent".to_string(),
                output: None,
                error_message: Some("cloud_consent_receipt_id_mismatch".to_string()),
            });
        }

        let resolved_model_id = if request.model_id.trim().is_empty() {
            state.llm_client.selected_model_id()
        } else {
            request.model_id.clone()
        };
        let canonical_bytes =
            openai_compat_canonical_request_bytes(&request, resolved_model_id.as_str());
        let computed_sha256 = sha256_hex(&canonical_bytes);
        if let Err(err) =
            bundle.validate_for_payload_sha256(computed_sha256.as_str(), resolved_model_id.as_str())
        {
            record_event_safely(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::CloudEscalationDenied,
                    FlightRecorderActor::System,
                    trace_id,
                    json!({
                        "type": "cloud_escalation_denied",
                        "request_id": bundle.request.request_id,
                        "reason": "cloud_consent_invalid",
                        "requested_model_id": metadata.model_id,
                        "projection_plan_id": bundle.projection_plan.projection_plan_id,
                        "consent_receipt_id": bundle.consent_receipt.consent_receipt_id,
                        "consent_scope": bundle.consent_receipt.consent_scope,
                        "session_id": metadata.session_id,
                        "session_ids": bundle.consent_receipt.session_ids,
                        "outcome": "denied",
                    }),
                )
                .with_job_id(job.job_id.to_string())
                .with_model_session_id(metadata.session_id.clone()),
            )
            .await;
            persist_model_run_session_state(state, job, &metadata, ModelSessionState::Blocked)
                .await?;
            return Ok(RunJobOutcome {
                state: JobState::AwaitingUser,
                status_reason: "paused_cloud_consent".to_string(),
                output: None,
                error_message: Some(err.to_string()),
            });
        }

        record_event_safely(
            state,
            FlightRecorderEvent::new(
                FlightRecorderEventType::CloudEscalationExecuted,
                FlightRecorderActor::System,
                trace_id,
                json!({
                    "type": "cloud_escalation_executed",
                    "request_id": bundle.request.request_id.clone(),
                    "reason": bundle.request.reason.clone(),
                    "requested_model_id": bundle.request.requested_model_id.clone(),
                    "projection_plan_id": bundle.projection_plan.projection_plan_id.clone(),
                    "consent_receipt_id": bundle.consent_receipt.consent_receipt_id.clone(),
                    "consent_scope": bundle.consent_receipt.consent_scope,
                    "session_id": metadata.session_id.as_str(),
                    "session_ids": bundle.consent_receipt.session_ids.clone(),
                    "wp_id": bundle.request.wp_id.clone(),
                    "mt_id": bundle.request.mt_id.clone(),
                    "local_attempts": bundle.request.local_attempts,
                    "last_error_summary": bundle.request.last_error_summary.clone(),
                    "outcome": "executed",
                }),
            )
            .with_job_id(job.job_id.to_string())
            .with_model_session_id(metadata.session_id.clone()),
        )
        .await;

        request.cloud_escalation = Some(bundle);
    }

    ensure_model_session_worktree_allocation(state, &metadata).await?;

    if is_model_run_cancel_requested(state, job.job_id).await? {
        let reason = model_run_cancel_reason(state, job.job_id).await?;
        return Ok(RunJobOutcome {
            state: JobState::Cancelled,
            status_reason: reason.clone(),
            output: None,
            error_message: Some(reason),
        });
    }

    let completion_result = if let Ok(access) = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone) {
        let retained = access.completion(state.llm_client.clone(), request).await?;
        match retained.as_ref() {
            Ok(Ok(result)) => Ok(result.clone()),
            Ok(Err(LlmError::RateLimit)) => Err(LlmError::RateLimit),
            Err(error) if error.is_cancelled() => {
                let engine = access.engine.upgrade().ok_or_else(|| WorkflowError::Terminal("operator chat invocation custody unknown".to_owned()))?;
                let reason = engine.lock().map_err(|_| WorkflowError::Terminal("operator chat invocation custody unknown".to_owned()))?
                    .cancel_reason.clone().unwrap_or_else(|| "operator_chat_cancelled".to_owned());
                return Ok(RunJobOutcome { state: JobState::Cancelled, status_reason: reason.clone(), output: None, error_message: Some(reason) });
            }
            _ => return Err(WorkflowError::OwnedModelRun(OperatorChatOwnedFailure::completion(retained))),
        }
    } else {
        state.llm_client.completion(request).await
    };
    let completion = match completion_result {
        Ok(result) => result,
        Err(LlmError::RateLimit) => {
            emit_session_scheduler_rate_limited_event(
                state,
                trace_id,
                job,
                &metadata,
                metadata.backend.as_str(),
                0,
                1_000,
                "provider_rate_limit",
            )
            .await?;
            return Ok(RunJobOutcome {
                state: JobState::Failed,
                status_reason: "rate_limited".to_string(),
                output: None,
                error_message: Some("rate_limited".to_string()),
            });
        }
        Err(other) => return Err(WorkflowError::Llm(other)),
    };

    let content_hash = sha256_hex(completion.text.as_bytes());
    let content_artifact_id = string_opt(model_run_inputs(job), "assistant_content_artifact_id")
        .unwrap_or_else(|| format!("artifact:model_run:{}/{}", metadata.session_id, job.job_id));

    let stored_message = state
        .storage
        .append_session_message(NewSessionMessage {
            message_id: None,
            session_id: metadata.session_id.clone(),
            role: SessionMessageRole::Assistant,
            content_hash: content_hash.clone(),
            content_artifact_id: content_artifact_id.clone(),
            token_count: Some(completion.usage.total_tokens as i64),
            redacted: false,
            tool_call_id: None,
            attachments: Vec::new(),
        })
        .await?;
    if let Ok(access) = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone) {
        access.cache(|slot| slot.stored_message = Some(stored_message.clone()))?;
    }
    emit_session_message_event(state, trace_id, job, &metadata.session_id, &stored_message).await?;

    let output = json!({
        "session_id": metadata.session_id.as_str(),
        "response_ref": {
            "content_hash": content_hash,
            "content_artifact_id": content_artifact_id,
        },
        "usage": {
            "prompt_tokens": completion.usage.prompt_tokens,
            "completion_tokens": completion.usage.completion_tokens,
            "total_tokens": completion.usage.total_tokens
        },
        "latency_ms": completion.latency_ms,
        "timeout_ms": metadata.timeout_ms,
        "estimated_cost_usd": metadata.estimated_cost_usd,
    });
    complete_model_run(state, job, trace_id, &metadata, output, Some(content_artifact_id), "completed").await
}

/// The reasons of the two ends of a model run that come before it needs a worktree.
const MODEL_LOADED_WITHOUT_QUESTION: &str = "model_loaded_without_question";
const LOCAL_MODEL_NOT_AVAILABLE: &str = "local_model_not_available";

/// The loaded local model that `asked` means: its id of this start, or a name that only one loaded model has.
/// The error is a sentence for a person.
fn loaded_answer_model(
    catalog: &crate::model_runtime::ModelCatalog,
    asked: &str,
) -> Result<crate::model_runtime::ModelCatalogEntry, String> {
    let asked = asked.trim();
    let mut loaded = catalog.list();
    loaded.retain(|entry| entry.ready && entry.default_selectable);
    let names = loaded.iter().map(|entry| entry.display_name.clone()).collect::<Vec<_>>().join(", ");
    if let Some(entry) = loaded.iter().find(|entry| entry.model_id.eq_ignore_ascii_case(asked)) {
        return Ok(entry.clone());
    }
    loaded.retain(|entry| entry.display_name == asked);
    match loaded.len() {
        1 => Ok(loaded.remove(0)),
        0 if names.is_empty() => Err("No local model that can answer is loaded.".to_string()),
        0 => Err(format!("No loaded local model is called \"{asked}\". Loaded: {names}.")),
        same => Err(format!("{same} loaded local models are called \"{asked}\". Choose one of them from the list.")),
    }
}

async fn complete_model_run(
    state: &AppState,
    job: &AiJob,
    trace_id: Uuid,
    metadata: &ModelRunMetadata,
    output: Value,
    content_artifact_id: Option<String>,
    status_reason: &str,
) -> Result<RunJobOutcome, WorkflowError> {
    persist_model_run_session_state(state, job, metadata, ModelSessionState::Completed).await?;
    emit_session_state_change_event(
        state,
        trace_id,
        job,
        &metadata.session_id,
        "ACTIVE",
        "COMPLETED",
    )
    .await?;
    emit_session_completed_observability_events(state, trace_id, job, metadata, Some(&output))
        .await?;
    if metadata.parent_session_id.is_some() {
        emit_session_spawn_announce_back_event(
            state,
            trace_id,
            job,
            metadata,
            &JobState::Completed,
            content_artifact_id,
        )
        .await?;
    }

    Ok(RunJobOutcome {
        state: JobState::Completed,
        status_reason: status_reason.to_string(),
        output: Some(output),
        error_message: None,
    })
}

async fn finalize_model_run_after_terminal(
    state: &AppState,
    job: &AiJob,
    final_status: &JobState,
    status_reason: &str,
    trace_id: Uuid,
    output_payload: Option<&Value>,
) -> Result<(), WorkflowError> {
    let access = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone).ok();
    let Some(access) = access else {
        return finalize_model_run_after_terminal_inner(state, job, final_status, status_reason, trace_id, output_payload).await;
    };
    let cache = access.finalizer()?;
    {
        let mut retained = cache.lock().map_err(|_| WorkflowError::Terminal("operator chat finalizer resources unknown".to_owned()))?;
        if retained.started { return Err(WorkflowError::OwnedModelRun(OperatorChatOwnedFailure::finalizer(cache.clone()))); }
        retained.started = true;
    }
    let result = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        finalize_model_run_after_terminal_inner(state, job, final_status, status_reason, trace_id, output_payload),
    )).await;
    {
        let mut retained = match cache.lock() { Ok(retained) => retained, Err(poisoned) => poisoned.into_inner() };
        match result {
            Ok(result) => retained.result = Some(result),
            Err(payload) => retained.panic = Some(payload),
        }
    }
    if access.finalizer_invocation_settled().await {
        finish_operator_chat_worktree_cleanup(state, &cache).await;
    }
    let failed = {
        let retained = match cache.lock() { Ok(retained) => retained, Err(_) => return Err(WorkflowError::OwnedModelRun(OperatorChatOwnedFailure::finalizer(cache.clone()))) };
        retained.panic.is_some() || !matches!(retained.result.as_ref(), Some(Ok(())))
            || matches!(retained.cleanup_result.as_ref(), Some(Err(_)))
            || (matches!(retained.worktree_path.as_ref(), Some(Some(_)))
                && (!matches!(retained.cleanup_result.as_ref(), Some(Ok(()))) || !matches!(retained.cleared_allocation.as_ref(), Some(Ok(_)))))
    };
    if failed { Err(WorkflowError::OwnedModelRun(OperatorChatOwnedFailure::finalizer(cache))) } else { Ok(()) }
}

async fn finish_operator_chat_worktree_cleanup(state: &AppState, cache: &Arc<Mutex<OperatorChatFinalizerCache>>) {
    let action = {
        let mut retained = match cache.lock() { Ok(retained) => retained, Err(_) => return };
        if retained.panic.is_some() { return; }
        let copied = match (&retained.capture, &retained.terminal_session) {
            (OperatorChatCapture::Captured(artifact), Some(session)) => session.merge_back_artifact.as_ref() == Some(artifact),
            (OperatorChatCapture::NotAttempted, Some(_)) => matches!(retained.worktree_path.as_ref(), Some(None)),
            _ => false,
        };
        let terminal = retained.terminal_session.as_ref().map(|session| session.job_id == Some(retained.job_id)
            && matches!(session.state, ModelSessionState::Completed | ModelSessionState::Failed | ModelSessionState::Cancelled | ModelSessionState::Blocked)).unwrap_or(false);
        if !copied || !terminal { return; }
        if retained.cleanup_started { None } else {
            let (Some(repo), Some(Some(path))) = (&retained.repo_root, &retained.worktree_path) else { return };
            let action = (repo.clone(), path.clone());
            retained.cleanup_started = true;
            Some(action)
        }
    };
    if let Some(action) = action {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cleanup_session_worktree(&action.0, &action.1)));
        let mut retained = match cache.lock() { Ok(retained) => retained, Err(poisoned) => poisoned.into_inner() };
        match result {
            Ok(result) => retained.cleanup_result = Some(result),
            Err(payload) => { retained.panic = Some(payload); return; }
        }
    }
    {
        let mut retained = match cache.lock() { Ok(retained) => retained, Err(_) => return };
        if !matches!(retained.cleanup_result.as_ref(), Some(Ok(()))) || retained.allocation_clear_error.is_some() { return; }
        if !retained.allocation_clear_started {
            let expected = match &retained.expected_allocation { Some(expected) => expected.clone(), None => return };
            let registry = state.session_registry.clone();
            retained.allocation_clear_task = Some(tokio::spawn(async move {
                registry.clear_session_worktree_allocation_if_expected(expected).await
            }));
            retained.allocation_clear_started = true;
        }
    }
    std::future::poll_fn(|cx| {
        let mut retained = match cache.lock() { Ok(retained) => retained, Err(_) => return std::task::Poll::Ready(()) };
        if let Some(task) = retained.allocation_clear_task.as_mut() {
            match Future::poll(Pin::new(task), cx) {
                std::task::Poll::Pending => return std::task::Poll::Pending,
                std::task::Poll::Ready(result) => {
                    match result { Ok(allocation) => retained.cleared_allocation = Some(allocation), Err(error) => retained.allocation_clear_error = Some(error) }
                    retained.allocation_clear_task = None;
                }
            }
        }
        std::task::Poll::Ready(())
    }).await;
}

async fn finalize_model_run_after_terminal_inner(
    state: &AppState,
    job: &AiJob,
    final_status: &JobState,
    status_reason: &str,
    trace_id: Uuid,
    output_payload: Option<&Value>,
) -> Result<(), WorkflowError> {
    let finalizer_cache = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone).ok().map(|access| access.finalizer()).transpose()?;
    let metadata = parse_model_run_metadata(job)?;
    let mut session_state = match final_status {
        JobState::Completed | JobState::CompletedWithIssues => ModelSessionState::Completed,
        JobState::Cancelled => {
            if status_reason.trim().eq_ignore_ascii_case("consent_revoked") {
                ModelSessionState::Blocked
            } else {
                ModelSessionState::Cancelled
            }
        }
        JobState::Failed | JobState::Poisoned | JobState::Stalled => ModelSessionState::Failed,
        JobState::Running => ModelSessionState::Active,
        JobState::Queued => ModelSessionState::Created,
        JobState::AwaitingUser | JobState::AwaitingValidation => ModelSessionState::Blocked,
    };

    let repo_root =
        repo_root_from_manifest_dir().map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    if let Some(cache) = &finalizer_cache {
        cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).repo_root = Some(repo_root.clone());
    }
    let worktree_registry = state.session_registry.snapshot_worktree_registry().await;
    let mut merge_back_artifact = None;
    let mut worktree_path_for_cleanup = None;
    let actual_worktree_path = state.session_registry.get_session_worktree_path(&metadata.session_id).await;
    if let Some(cache) = &finalizer_cache {
        let mut retained = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        retained.expected_allocation = actual_worktree_path.as_ref()
            .map(|path| SessionWorktreeAllocation::new(metadata.session_id.clone(), path.clone()));
        retained.worktree_path = Some(actual_worktree_path.clone());
    }
    if let Some(worktree_path) = actual_worktree_path {
        worktree_path_for_cleanup = Some(worktree_path.clone());
        let workspace_denial = evaluate_session_safety_gates(
            metadata.session_id.as_str(),
            &worktree_path,
            false,
            worktree_registry.clone(),
        )
        .into_iter()
        .next();

        if let Some(denial) = workspace_denial {
            session_state = ModelSessionState::Blocked;
            match denial.code.as_deref() {
                Some("INV-WS-002") => {
                    if let Err((err, event)) = enforce_workspace_isolation(
                        &worktree_registry,
                        metadata.session_id.as_str(),
                        trace_id,
                    ) {
                        record_event_safely(state, event.with_job_id(job.job_id.to_string())).await;
                        tracing::warn!(
                            "workspace isolation denied merge-back capture for session_id={}: {}",
                            metadata.session_id,
                            err,
                        );
                    }
                }
                Some("INV-WS-003") => {
                    if let Err((err, event)) = enforce_cross_session_access(
                        &worktree_registry,
                        metadata.session_id.as_str(),
                        &worktree_path,
                        false,
                        trace_id,
                    ) {
                        record_event_safely(state, event.with_job_id(job.job_id.to_string())).await;
                        tracing::warn!(
                            "cross-session access denied merge-back capture for session_id={}: {}",
                            metadata.session_id,
                            err,
                        );
                    }
                }
                _ => {
                    tracing::warn!(
                        "workspace safety gate denied merge-back capture for session_id={}: {}",
                        metadata.session_id,
                        denial.reason,
                    );
                }
            }
        } else {
            match collect_merge_back_artifact(&worktree_path, metadata.session_id.as_str()) {
                Ok(artifact) => {
                    let artifact = if let Some(cache) = &finalizer_cache {
                        let mut retained = cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        retained.capture = OperatorChatCapture::Captured(artifact);
                        match &retained.capture { OperatorChatCapture::Captured(actual) => actual.clone(), _ => unreachable!("capture just retained") }
                    } else { artifact };
                    if artifact.has_conflicts() { session_state = ModelSessionState::Blocked; }
                    merge_back_artifact = Some(artifact);
                }
                Err(err) => {
                    if let Some(cache) = &finalizer_cache {
                        cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).capture = OperatorChatCapture::Failed(err);
                        session_state = ModelSessionState::Blocked;
                        tracing::warn!("collect_merge_back_artifact failed for owned session_id={}; original error retained", metadata.session_id);
                    } else {
                        tracing::warn!("collect_merge_back_artifact failed for session_id={}: {}", metadata.session_id, err);
                    }
                }
            }
        }
    } else if matches!(status_reason, MODEL_LOADED_WITHOUT_QUESTION | LOCAL_MODEL_NOT_AVAILABLE) {
        // The run ended before it needed a worktree. No model ran, so there is nothing to merge back or to refuse.
    } else if let Err((err, event)) =
        enforce_workspace_isolation(&worktree_registry, metadata.session_id.as_str(), trace_id)
    {
        session_state = ModelSessionState::Blocked;
        record_event_safely(state, event.with_job_id(job.job_id.to_string())).await;
        tracing::warn!(
            "workspace isolation denied merge-back capture for session_id={}: {}",
            metadata.session_id,
            err,
        );
    }

    let terminal_session_state = session_state.clone();
    let session = state
        .storage
        .update_model_session_state_with_merge_back_artifact(
            metadata.session_id.as_str(),
            session_state,
            Some(job.job_id),
            merge_back_artifact,
        )
        .await?;
    if let Some(cache) = &finalizer_cache {
        cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).terminal_session = Some(session.clone());
    }
    state.session_registry.upsert_session(session).await;
    emit_session_state_change_event(
        state,
        trace_id,
        job,
        &metadata.session_id,
        "ACTIVE",
        terminal_session_state.as_str(),
    )
    .await?;
    if matches!(terminal_session_state, ModelSessionState::Completed) {
        emit_session_completed_observability_events(
            state,
            trace_id,
            job,
            &metadata,
            output_payload,
        )
        .await?;
    }

    if matches!(final_status, JobState::Cancelled) {
        let cancel_event_already_recorded = state
            .flight_recorder
            .list_events(EventFilter {
                job_id: Some(job.job_id.to_string()),
                ..Default::default()
            })
            .await
            .map(|events| {
                events.iter().any(|event| {
                    matches!(
                        event.event_type,
                        FlightRecorderEventType::SessionSchedulerCancelled
                    )
                })
            })
            .unwrap_or(false);
        if !cancel_event_already_recorded {
            let cancelled_by = string_opt(model_run_inputs(job), "cancelled_by")
                .unwrap_or_else(|| "scheduler".to_string());
            emit_session_scheduler_cancelled_event(
                state,
                trace_id,
                job,
                &metadata,
                cancelled_by.as_str(),
                status_reason,
            )
            .await?;
        }
    }

    if metadata.parent_session_id.is_some() {
        let stored_job_outputs;
        let output_value = match output_payload {
            Some(value) => Some(value),
            None => {
                stored_job_outputs = state
                    .storage
                    .get_ai_job(job.job_id.to_string().as_str())
                    .await?;
                stored_job_outputs.job_outputs.as_ref()
            }
        };
        let summary_artifact_id = output_value.and_then(|value| {
            value
                .get("summary_artifact_id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .or_else(|| {
                    value
                        .get("response_ref")
                        .and_then(Value::as_object)
                        .and_then(|value| {
                            value
                                .get("content_artifact_id")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                        })
                })
        });
        emit_session_spawn_announce_back_event(
            state,
            trace_id,
            job,
            &metadata,
            final_status,
            summary_artifact_id,
        )
        .await?;
    }

    kick_model_run_dispatcher(state.clone());
    if finalizer_cache.is_some() { return Ok(()); }
    if let Some(worktree_path) = worktree_path_for_cleanup {
        if let Err(err) = cleanup_session_worktree(&repo_root, &worktree_path) {
            tracing::warn!(
                "cleanup_session_worktree failed for session_id={} at {}: {}",
                metadata.session_id,
                worktree_path.display(),
                err,
            );
        }
        let _ = state
            .session_registry
            .clear_session_worktree_allocation(&metadata.session_id)
            .await;
    }
    Ok(())
}

fn is_session_terminal_for_cascade(state: &ModelSessionState) -> bool {
    matches!(
        state,
        ModelSessionState::Completed | ModelSessionState::Failed | ModelSessionState::Cancelled
    )
}

#[derive(Debug, Clone)]
struct CascadeCancelRecord {
    cancelled_session_ids: Vec<String>,
}

async fn cancel_model_run_job_no_cascade(
    state: &AppState,
    job_id: Uuid,
    cancelled_by: &str,
    reason: &str,
) -> Result<(Uuid, ModelRunMetadata), WorkflowError> {
    let mut job = state
        .storage
        .get_ai_job(job_id.to_string().as_str())
        .await?;
    if !matches!(job.job_kind, JobKind::ModelRun) {
        return Err(WorkflowError::Terminal(
            "cancel_model_run_job only supports job_kind=model_run".to_string(),
        ));
    }
    let invocation = {
        let inner = state.session_registry.inner.read().await;
        let observed = inner.session_id_by_job_id.get(&job_id).map(|id| RegistrySessionKey::Session(id.clone()));
        observed.as_ref().and_then(|key| inner.multi_model_session.active_sessions.get(key))
            .or_else(|| inner.multi_model_session.active_sessions.get(&RegistrySessionKey::PendingJob(job_id)))
            .and_then(|row| row.invocation.clone())
    };
    let owned_invocation = invocation.is_some();
    if let Some(access) = invocation {
        let engine = access.engine.upgrade().ok_or_else(|| WorkflowError::Terminal("operator chat invocation custody unknown".to_owned()))?;
        {
            let mut resources = engine.lock().map_err(|_| WorkflowError::Terminal("operator chat invocation custody unknown".to_owned()))?;
            resources.cancel_reason = Some(reason.to_owned());
        }
        cancel_operator_chat_invocations(&engine);
    }
    let _dispatch = if owned_invocation {
        Some(state.session_registry.dispatch_lock.clone().lock_owned().await)
    } else { None };
    if owned_invocation {
        job = state.storage.get_ai_job(job_id.to_string().as_str()).await?;
    }
    let trace_id = derive_trace_id(&job, None);

    state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id,
            state: JobState::Cancelled,
            error_message: Some(reason.to_string()),
            status_reason: reason.to_string(),
            metrics: None,
            workflow_run_id: job.workflow_run_id,
            trace_id: Some(derive_trace_id(&job, None)),
            job_outputs: None,
        })
        .await?;

    if let Some(run_id) = job.workflow_run_id {
        let _ = state
            .storage
            .update_workflow_run_status(run_id, JobState::Cancelled, Some(reason.to_string()))
            .await;
    }

    let metadata = parse_model_run_metadata(&job)?;
    let session_state = if reason.trim().eq_ignore_ascii_case("consent_revoked") {
        ModelSessionState::Blocked
    } else {
        ModelSessionState::Cancelled
    };
    let session = state
        .storage
        .update_model_session_state(metadata.session_id.as_str(), session_state, Some(job_id))
        .await;
    if let Ok(session) = session {
        state.session_registry.upsert_session(session).await;
    }

    emit_session_scheduler_cancelled_event(state, trace_id, &job, &metadata, cancelled_by, reason)
        .await?;

    if let Some(inputs) = job.job_inputs.as_mut() {
        if let Some(map) = inputs.as_object_mut() {
            map.insert(
                "cancelled_by".to_string(),
                Value::String(cancelled_by.to_string()),
            );
        }
    }

    Ok((trace_id, metadata))
}

async fn cascade_cancel_session(
    state: &AppState,
    root_session_id: &str,
    cancelled_by: &str,
    reason: &str,
) -> Result<CascadeCancelRecord, WorkflowError> {
    let mut cancelled_session_ids = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut stack = state
        .session_registry
        .children_for_parent(root_session_id)
        .await;

    while let Some(session_id) = stack.pop() {
        if !visited.insert(session_id.clone()) {
            continue;
        }

        let children = state
            .session_registry
            .children_for_parent(session_id.as_str())
            .await;
        for child_id in children.into_iter().rev() {
            stack.push(child_id);
        }

        let session = state.storage.get_model_session(session_id.as_str()).await?;
        if is_session_terminal_for_cascade(&session.state) {
            continue;
        }

        let Some(job_id) = session.job_id else {
            continue;
        };
        cancel_model_run_job_no_cascade(state, job_id, cancelled_by, reason).await?;
        cancelled_session_ids.push(session_id);
    }

    Ok(CascadeCancelRecord {
        cancelled_session_ids,
    })
}

pub async fn cancel_model_run_job(
    state: &AppState,
    job_id: Uuid,
    cancelled_by: String,
    reason: String,
) -> Result<(), WorkflowError> {
    let cancelled_metadata =
        cancel_model_run_job_no_cascade(state, job_id, &cancelled_by, &reason).await?;
    let (trace_id, cancelled_metadata) = cancelled_metadata;
    let cancelled_descendants = cascade_cancel_session(
        state,
        cancelled_metadata.session_id.as_str(),
        &cancelled_by,
        &reason,
    )
    .await?;
    if !cancelled_descendants.cancelled_session_ids.is_empty() {
        emit_session_cascade_cancel_event(
            state,
            trace_id,
            cancelled_metadata.session_id.as_str(),
            &cancelled_descendants.cancelled_session_ids,
            &reason,
        )
        .await?;
    }

    kick_model_run_dispatcher(state.clone());
    Ok(())
}

/// INV-CONSENT-003: revoke a ConsentReceipt by cancelling pending model_run jobs that reference it
/// and transitioning affected sessions to BLOCKED.
///
/// This is an internal primitive; UI/admin wiring may be layered on later.
pub async fn revoke_consent_receipt_for_model_runs(
    state: &AppState,
    consent_receipt_id: String,
    revoked_by: String,
) -> Result<u32, WorkflowError> {
    let consent_receipt_id = consent_receipt_id.trim().to_string();
    if consent_receipt_id.is_empty() {
        return Err(WorkflowError::Terminal(
            "consent revocation requires consent_receipt_id".to_string(),
        ));
    }
    let revoked_by = revoked_by.trim().to_string();
    if revoked_by.is_empty() {
        return Err(WorkflowError::Terminal(
            "consent revocation requires revoked_by".to_string(),
        ));
    }

    let mut affected: Vec<(AiJob, ModelRunMetadata)> = Vec::new();
    let pending_states = [
        JobState::Queued,
        JobState::Running,
        JobState::AwaitingUser,
        JobState::AwaitingValidation,
    ];
    for state_filter in pending_states {
        let jobs = state
            .storage
            .list_ai_jobs(AiJobListFilter {
                status: Some(state_filter.clone()),
                job_kind: Some(JobKind::ModelRun),
                ..Default::default()
            })
            .await?;
        for job in jobs {
            let Ok(metadata) = parse_model_run_metadata(&job) else {
                continue;
            };
            if metadata.consent_receipt_id.as_deref().map(|v| v.trim())
                == Some(consent_receipt_id.as_str())
            {
                affected.push((job, metadata));
            }
        }
    }

    let mut cancelled = 0_u32;
    for (job, metadata) in affected {
        let trace_id = derive_trace_id(&job, None);

        let _ = state
            .storage
            .update_ai_job_status(JobStatusUpdate {
                job_id: job.job_id,
                state: JobState::Cancelled,
                error_message: Some("consent_revoked".to_string()),
                status_reason: "consent_revoked".to_string(),
                metrics: None,
                workflow_run_id: job.workflow_run_id,
                trace_id: Some(trace_id),
                job_outputs: None,
            })
            .await;

        if let Some(run_id) = job.workflow_run_id {
            let _ = state
                .storage
                .update_workflow_run_status(
                    run_id,
                    JobState::Cancelled,
                    Some("consent_revoked".to_string()),
                )
                .await;
        }

        let session = state
            .storage
            .update_model_session_state(
                metadata.session_id.as_str(),
                ModelSessionState::Blocked,
                Some(job.job_id),
            )
            .await?;
        state.session_registry.upsert_session(session).await;

        emit_session_scheduler_cancelled_event(
            state,
            trace_id,
            &job,
            &metadata,
            revoked_by.as_str(),
            "consent_revoked",
        )
        .await?;

        record_event_safely(
            state,
            FlightRecorderEvent::new(
                FlightRecorderEventType::CloudEscalationDenied,
                FlightRecorderActor::System,
                trace_id,
                json!({
                    "type": "cloud_escalation_denied",
                    "request_id": job.job_id.to_string(),
                    "reason": "consent_revoked",
                    "requested_model_id": metadata.model_id.as_str(),
                    "consent_receipt_id": consent_receipt_id.as_str(),
                    "session_id": metadata.session_id.as_str(),
                    "outcome": "denied",
                }),
            )
            .with_job_id(job.job_id.to_string())
            .with_model_session_id(metadata.session_id.as_str()),
        )
        .await;

        cancelled = cancelled.saturating_add(1);
    }

    kick_model_run_dispatcher(state.clone());
    Ok(cancelled)
}

fn start_workflow_for_job_boxed<'a>(
    state: &'a AppState,
    job: AiJob,
) -> Pin<Box<dyn Future<Output = Result<WorkflowRun, WorkflowError>> + Send + 'a>> {
    let authority = WORKFLOW_MEMORY_PACK_AUTHORITY.try_with(Clone::clone).ok().flatten();
    Box::pin(start_workflow_for_job(state, job, authority))
}

#[derive(Clone)]
pub struct WorkflowMemoryPackAuthority(crate::api::authority::AuthorizedResourceContext);

impl WorkflowMemoryPackAuthority {
    pub(crate) fn from_authorized(authority: crate::api::authority::AuthorizedResourceContext) -> Self {
        Self(authority)
    }
}

tokio::task_local! {
    static WORKFLOW_MEMORY_PACK_AUTHORITY: Option<WorkflowMemoryPackAuthority>;
}

pub async fn start_workflow_for_job(
    state: &AppState,
    job: AiJob,
    memory_pack_authority: Option<WorkflowMemoryPackAuthority>,
) -> Result<WorkflowRun, WorkflowError> {
    start_workflow_for_job_inner(state, job, memory_pack_authority, None).await
}

pub async fn start_workflow_for_job_with_artifact_authority(
    state: &AppState,
    job: AiJob,
    memory_pack_authority: Option<WorkflowMemoryPackAuthority>,
    artifact_authority: Arc<crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationAuthorization>,
) -> Result<WorkflowRun, WorkflowError> {
    start_workflow_for_job_inner(state, job, memory_pack_authority, Some(artifact_authority)).await
}

pub(crate) const JOB_ALREADY_RUNNING: &str = "HSK-409-WORKFLOW-JOB-ALREADY-RUNNING";

/// Jobs that run in this process, with the sender that tells a run to stop. A run that cannot be stopped from
/// here has no sender.
static RUNNING_JOBS: Lazy<Mutex<HashMap<Uuid, Option<tokio::sync::watch::Sender<bool>>>>> =
    Lazy::new(Default::default);

struct JobRun {
    job_id: Uuid,
    registered: bool,
}

impl JobRun {
    /// `exclusive` refuses a second run of the job: a second micro task run would write over the first.
    fn begin(job_id: Uuid, stoppable: bool, exclusive: bool) -> Result<Self, WorkflowError> {
        let mut running = RUNNING_JOBS
            .lock()
            .map_err(|_| WorkflowError::Terminal("job run set poisoned".to_string()))?;
        match running.entry(job_id) {
            std::collections::hash_map::Entry::Occupied(_) if exclusive => {
                Err(WorkflowError::Terminal(JOB_ALREADY_RUNNING.to_string()))
            }
            std::collections::hash_map::Entry::Occupied(_) => Ok(Self { job_id, registered: false }),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(stoppable.then(|| tokio::sync::watch::channel(false).0));
                Ok(Self { job_id, registered: true })
            }
        }
    }
}

impl Drop for JobRun {
    fn drop(&mut self) {
        if !self.registered {
            return;
        }
        if let Ok(mut running) = RUNNING_JOBS.lock() {
            running.remove(&self.job_id);
        }
    }
}

/// Ends when a person stops this job; never for a job that cannot be stopped from here.
async fn stop_requested(job_id: Uuid) {
    let stop = RUNNING_JOBS
        .lock()
        .ok()
        .and_then(|running| running.get(&job_id).and_then(|stop| stop.as_ref().map(|stop| stop.subscribe())));
    if let Some(mut stop) = stop {
        if stop.wait_for(|requested| *requested).await.is_ok() {
            return;
        }
    }
    std::future::pending::<()>().await
}

/// What a person's stop did to a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStopOutcome {
    /// The run was told to stop. The job reads as cancelled once the run has ended.
    StopRequested,
    /// The job was not running and is cancelled now.
    Ended,
    /// The job had ended before.
    AlreadyEnded,
    /// An earlier stop of the job is still in progress.
    AlreadyStopping,
}

/// The jobs that a stop is working on now.
static STOPPING_JOBS: Lazy<Mutex<HashSet<Uuid>>> = Lazy::new(Default::default);

struct Stopping(Uuid);

impl Stopping {
    /// `None` while another stop of the job is working.
    fn begin(job_id: Uuid) -> Option<Self> {
        let mut stopping = STOPPING_JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        stopping.insert(job_id).then(|| Self(job_id))
    }
}

impl Drop for Stopping {
    fn drop(&mut self) {
        STOPPING_JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&self.0);
    }
}

pub const JOB_NOT_STOPPABLE: &str = "HSK-409-WORKFLOW-JOB-NOT-STOPPABLE";
pub const JOB_ALREADY_ENDED: &str = "HSK-409-WORKFLOW-JOB-ENDED";
const STOPPED_BY_USER: &str = "stopped_by_user";

fn job_has_ended(state: &JobState) -> bool {
    matches!(
        state,
        JobState::Completed
            | JobState::CompletedWithIssues
            | JobState::Failed
            | JobState::Cancelled
            | JobState::Poisoned
    )
}

/// Stops a running job or ends one that waits. The caller has checked the person's right to the job and runs
/// this as that account's record user.
pub async fn stop_job(state: &AppState, job: &AiJob) -> Result<JobStopOutcome, WorkflowError> {
    if job_has_ended(&job.state) {
        return Ok(JobStopOutcome::AlreadyEnded);
    }
    let Some(_stopping) = Stopping::begin(job.job_id) else {
        return Ok(JobStopOutcome::AlreadyStopping);
    };
    let outcome = if matches!(job.job_kind, JobKind::ModelRun) {
        cancel_model_run_job(state, job.job_id, "user".to_string(), STOPPED_BY_USER.to_string()).await?;
        JobStopOutcome::Ended
    } else {
        // Holding the claim keeps a resume from starting the job while it is being ended.
        match JobRun::begin(job.job_id, false, true) {
            Err(_) => {
                let running = RUNNING_JOBS
                    .lock()
                    .map_err(|_| WorkflowError::Terminal("job run set poisoned".to_string()))?;
                // The MCP host also tells the server, and keeps the stop for a call it does not have yet.
                let told_the_host = state
                    .session_registry
                    .mcp_host
                    .get()
                    .filter(|_| job.protocol_id == crate::mcp::host::MCP_TOOL_CALL_PROTOCOL_ID)
                    .and_then(|host| host.cancel_job(job.job_id));
                match (told_the_host, running.get(&job.job_id)) {
                    (Some(true), _) => JobStopOutcome::AlreadyStopping,
                    // The host was told, or the run ended between the two looks: the job's state says how.
                    (Some(false), _) | (None, None) => JobStopOutcome::StopRequested,
                    (None, Some(Some(stop))) => {
                        if stop.send_replace(true) {
                            JobStopOutcome::AlreadyStopping
                        } else {
                            JobStopOutcome::StopRequested
                        }
                    }
                    (None, Some(None)) => return Err(WorkflowError::Terminal(JOB_NOT_STOPPABLE.to_string())),
                }
            }
            Ok(_claim) => {
                // Read again under the claim: a run may have ended since the caller read the job.
                let current = state.storage.get_ai_job(job.job_id.to_string().as_str()).await?;
                if job_has_ended(&current.state) {
                    return Ok(JobStopOutcome::AlreadyEnded);
                }
                let reason = Some("stopped by the user".to_string());
                state
                    .storage
                    .update_ai_job_status(JobStatusUpdate {
                        job_id: current.job_id,
                        state: JobState::Cancelled,
                        error_message: reason.clone(),
                        status_reason: STOPPED_BY_USER.to_string(),
                        metrics: None,
                        workflow_run_id: current.workflow_run_id,
                        trace_id: Some(derive_trace_id(&current, None)),
                        job_outputs: None,
                    })
                    .await?;
                if let Some(run_id) = current.workflow_run_id {
                    state
                        .storage
                        .update_workflow_run_status(run_id, JobState::Cancelled, reason)
                        .await?;
                }
                JobStopOutcome::Ended
            }
        }
    };
    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::Human,
            derive_trace_id(job, None),
            json!({
                "component": "workflow_engine",
                "message": "job stop",
                "job_id": job.job_id.to_string(),
                "outcome": format!("{outcome:?}"),
            }),
        )
        .with_job_id(job.job_id.to_string()),
    )
    .await;
    Ok(outcome)
}

async fn start_workflow_for_job_inner(
    state: &AppState,
    job: AiJob,
    memory_pack_authority: Option<WorkflowMemoryPackAuthority>,
    artifact_authority: Option<Arc<crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationAuthorization>>,
) -> Result<WorkflowRun, WorkflowError> {
    let trace_id = derive_trace_id(&job, None);
    // A model run is queued here and stops through its own path.
    let exclusive = matches!(job.job_kind, JobKind::MicroTaskExecution);
    let job_run = (!matches!(job.job_kind, JobKind::ModelRun))
        .then(|| JobRun::begin(job.job_id, artifact_authority.is_none(), exclusive))
        .transpose()?;
    // A resume that read the job before a stop ended it must not run it.
    if exclusive
        && job.state != JobState::Cancelled
        && state.storage.get_ai_job(job.job_id.to_string().as_str()).await?.state == JobState::Cancelled
    {
        return Err(WorkflowError::Terminal(JOB_ALREADY_ENDED.to_string()));
    }

    if let Err(err) = enforce_capabilities(state, &job, trace_id).await {
        let err_text = err.to_string();
        let failed_workflow_run_id = if let Some(run_id) = job.workflow_run_id {
            state
                .storage
                .update_workflow_run_status(run_id, JobState::Failed, Some(err_text.clone()))
                .await?;
            Some(run_id)
        } else if matches!(job.job_kind, JobKind::ModelRun) {
            let run = state
                .storage
                .create_workflow_run(job.job_id, JobState::Failed, Some(Utc::now()))
                .await?;
            Some(run.id)
        } else {
            None
        };
        let denied_output = if is_calendar_sync_job(&job) {
            Some(calendar_sync_denied_output(
                &job,
                failed_workflow_run_id,
                &err_text,
            ))
        } else {
            None
        };
        state
            .storage
            .update_ai_job_status(JobStatusUpdate {
                job_id: job.job_id,
                state: JobState::Failed,
                error_message: Some(err_text.clone()),
                status_reason: err_text,
                metrics: None,
                workflow_run_id: failed_workflow_run_id,
                trace_id: Some(trace_id),
                job_outputs: denied_output,
            })
            .await?;
        return Err(err);
    }

    if matches!(job.job_kind, JobKind::ModelRun) {
        return enqueue_model_run_job(state, job, trace_id).await;
    }

    let heartbeat_at = Utc::now();

    let workflow_run = state
        .storage
        .create_workflow_run(job.job_id, JobState::Running, Some(heartbeat_at))
        .await?;

    state
        .storage
        .heartbeat_workflow(workflow_run.id, heartbeat_at)
        .await?;

    let node_exec = state
        .storage
        .create_workflow_node_execution(NewNodeExecution {
            workflow_run_id: workflow_run.id,
            node_id: job.job_id.to_string(),
            node_type: job.job_kind.as_str().to_string(),
            status: JobState::Running,
            sequence: 1,
            input_payload: job.job_inputs.clone(),
            started_at: heartbeat_at,
        })
        .await?;

    state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id: job.job_id,
            state: JobState::Running,
            error_message: None,
            status_reason: "running".to_string(),
            metrics: None,
            workflow_run_id: Some(workflow_run.id),
            trace_id: Some(trace_id),
            job_outputs: None,
        })
        .await?;

    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::Agent,
            trace_id,
            json!({ "status": workflow_run.status.as_str() }),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(workflow_run.id.to_string()),
    )
    .await;

    let is_background_job = matches!(job.job_kind, JobKind::LoomPreviewGenerate);

    if is_background_job {
        let state_for_run = state.clone();
        let state_for_failure = state.clone();
        let job_clone = job.clone();
        let workflow_run_clone = workflow_run.clone();
        let node_exec_clone = node_exec.clone();
        let job_id = job.job_id;
        let workflow_run_id = workflow_run.id;
        let node_exec_id = node_exec.id;
        // MT-153/MT-156 (Master Spec 02-system-architecture.md:2773): a job started by an account
        // request keeps running as that account's record user in the background task.
        let account_authority = crate::storage::surreal::event_ledger::capture_account_authority();
        let authority_storage = state.surreal.clone();

        tokio::spawn(async move {
            let _job_run = job_run;
            crate::storage::surreal::event_ledger::with_captured_account_authority(
                &authority_storage,
                account_authority,
                async move {
                    if let Err(err) = run_and_finalize_workflow_job(
                        state_for_run,
                        job_clone,
                        workflow_run_clone,
                        node_exec_clone,
                        trace_id,
                        memory_pack_authority,
                        artifact_authority,
                    )
                    .await
                    {
                        if matches!(&err, WorkflowError::ArtifactPublicationUnresolved(_)) {
                            tracing::error!(job_id = %job_id, error = ?err, "artifact publication remains unresolved");
                        } else {
                            mark_workflow_job_failed_if_non_terminal(
                                &state_for_failure,
                                job_id,
                                workflow_run_id,
                                node_exec_id,
                                trace_id,
                                err.to_string(),
                            )
                            .await;
                        }
                    }
                },
            )
            .await;
        });

        return Ok(workflow_run);
    }

    run_and_finalize_workflow_job(state.clone(), job, workflow_run, node_exec, trace_id, memory_pack_authority, artifact_authority).await
}

fn is_terminal_job_state(state: &JobState) -> bool {
    matches!(
        state,
        JobState::Completed
            | JobState::CompletedWithIssues
            | JobState::Failed
            | JobState::Cancelled
            | JobState::Poisoned
            | JobState::Stalled
    )
}

async fn mark_workflow_job_failed_if_non_terminal(
    state: &AppState,
    job_id: Uuid,
    workflow_run_id: Uuid,
    node_exec_id: Uuid,
    trace_id: Uuid,
    error: String,
) {
    let should_mark_failed = match state.storage.get_ai_job(job_id.to_string().as_str()).await {
        Ok(current) => !is_terminal_job_state(&current.state),
        Err(err) => {
            tracing::warn!(
                target: "handshake_core::workflow_engine",
                job_id = %job_id,
                error = %err,
                "failed to inspect job after workflow finalization error"
            );
            true
        }
    };

    if !should_mark_failed {
        tracing::warn!(
            target: "handshake_core::workflow_engine",
            job_id = %job_id,
            workflow_run_id = %workflow_run_id,
            error = %error,
            "workflow finalization returned an error after job reached a terminal state"
        );
        return;
    }

    if let Err(err) = state
        .storage
        .update_workflow_node_execution_status(
            node_exec_id,
            JobState::Failed,
            None,
            Some(error.clone()),
        )
        .await
    {
        tracing::warn!(
            target: "handshake_core::workflow_engine",
            job_id = %job_id,
            workflow_run_id = %workflow_run_id,
            node_exec_id = %node_exec_id,
            error = %err,
            "failed to mark workflow node failed after finalization error"
        );
    }

    let _ = state
        .storage
        .heartbeat_workflow(workflow_run_id, Utc::now())
        .await;

    if let Err(err) = state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id,
            state: JobState::Failed,
            error_message: Some(error.clone()),
            status_reason: "workflow_finalization_failed".to_string(),
            metrics: None,
            workflow_run_id: Some(workflow_run_id),
            trace_id: Some(trace_id),
            job_outputs: None,
        })
        .await
    {
        tracing::warn!(
            target: "handshake_core::workflow_engine",
            job_id = %job_id,
            workflow_run_id = %workflow_run_id,
            error = %err,
            "failed to mark job failed after workflow finalization error"
        );
    }

    if let Err(err) = state
        .storage
        .update_workflow_run_status(workflow_run_id, JobState::Failed, Some(error.clone()))
        .await
    {
        tracing::warn!(
            target: "handshake_core::workflow_engine",
            job_id = %job_id,
            workflow_run_id = %workflow_run_id,
            error = %err,
            "failed to mark workflow run failed after finalization error"
        );
    }

    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "component": "workflow_engine",
                "message": "workflow finalization failed after async dispatch",
                "job_id": job_id.to_string(),
                "workflow_run_id": workflow_run_id.to_string(),
                "error": error,
            }),
        )
        .with_job_id(job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string()),
    )
    .await;
}

async fn run_and_finalize_workflow_job(
    state: AppState,
    job: AiJob,
    workflow_run: WorkflowRun,
    node_exec: crate::storage::WorkflowNodeExecution,
    trace_id: Uuid,
    memory_pack_authority: Option<WorkflowMemoryPackAuthority>,
    artifact_authority: Option<Arc<crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationAuthorization>>,
) -> Result<WorkflowRun, WorkflowError> {
    let storage = state.surreal.clone();
    let retained_authority = artifact_authority.clone();
    let result = run_and_finalize_workflow_job_inner(
        state, job, workflow_run, node_exec, trace_id, memory_pack_authority, artifact_authority,
    ).await;
    match (result, retained_authority) {
        (Err(source), Some(authority)) => {
            let observation = storage.workspace_artifact_publication_observation(&authority);
            Err(WorkflowError::ArtifactPublicationUnresolved(ArtifactPublicationUnresolved {
                source: Box::new(source), authority, _observation: observation,
            }))
        }
        (result, _) => result,
    }
}

async fn run_and_finalize_workflow_job_inner(
    state: AppState,
    job: AiJob,
    workflow_run: WorkflowRun,
    node_exec: crate::storage::WorkflowNodeExecution,
    trace_id: Uuid,
    memory_pack_authority: Option<WorkflowMemoryPackAuthority>,
    artifact_authority: Option<Arc<crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationAuthorization>>,
) -> Result<WorkflowRun, WorkflowError> {
    let run = Box::pin(WORKFLOW_MEMORY_PACK_AUTHORITY.scope(
        memory_pack_authority.clone(),
        run_job(&state, &job, workflow_run.id, trace_id, memory_pack_authority, artifact_authority.clone()),
    ));
    // A stop drops the run where it waits, a model call included. The stop is looked at first, so a run that was
    // stopped before it began asks nothing.
    let result = tokio::select! {
        biased;
        () = stop_requested(job.job_id) => Ok(RunJobOutcome {
            state: JobState::Cancelled,
            status_reason: STOPPED_BY_USER.to_string(),
            output: None,
            error_message: Some("stopped by the user".to_string()),
        }),
        result = run => result,
    };

    let (final_status, error_message, status_reason, output_payload, captured_error) = match result
    {
        Ok(outcome) => (
            outcome.state,
            outcome.error_message.clone(),
            outcome.status_reason.clone(),
            outcome.output,
            None,
        ),
        Err(WorkflowError::SecurityViolation(ace_err)) if is_poisonable_violation(&ace_err) => {
            let violation_type = get_violation_type(&ace_err);
            let (offset, context) = match &ace_err {
                AceError::PromptInjectionDetected {
                    offset, context, ..
                } => (Some(*offset), Some(context.clone())),
                _ => (None, None),
            };
            if artifact_authority.is_some() {
                record_security_violation(
                    &state, &job, &workflow_run, &ace_err, violation_type,
                    "PromptInjectionGuard", trace_id, offset, context, false,
                ).await;
            } else {
                handle_security_violation(
                    &state,
                    &job,
                    &workflow_run,
                    &ace_err,
                    violation_type,
                    "PromptInjectionGuard",
                    trace_id,
                    offset,
                    context,
                )
                .await?;
            }
            return Err(WorkflowError::SecurityViolation(ace_err));
        }
        Err(error) if artifact_authority.is_some() => return Err(error),
        Err(e) => {
            let msg = e.to_string();
            (
                JobState::Failed,
                Some(msg.clone()),
                msg.clone(),
                None,
                Some(e),
            )
        }
    };

    spec_router_stage!("finalize.node");
    let updated_node = state
        .storage
        .update_workflow_node_execution_status(
            node_exec.id,
            final_status.clone(),
            output_payload.clone(),
            error_message.clone(),
        )
        .await?;

    spec_router_stage!("finalize.heartbeat");
    state
        .storage
        .heartbeat_workflow(workflow_run.id, Utc::now())
        .await?;

    spec_router_stage!("finalize.job");
    state
        .storage
        .update_ai_job_status(JobStatusUpdate {
            job_id: job.job_id,
            state: final_status.clone(),
            error_message: error_message.clone(),
            status_reason: status_reason.clone(),
            metrics: None,
            workflow_run_id: Some(workflow_run.id),
            trace_id: Some(trace_id),
            job_outputs: output_payload.clone(),
        })
        .await?;

    spec_router_stage!("finalize.run");
    let completed_run = state
        .storage
        .update_workflow_run_status(workflow_run.id, final_status.clone(), error_message.clone())
        .await?;

    if let Ok(access) = OPERATOR_CHAT_OWNED_RUN.try_with(Clone::clone) {
        access.cache(|slot| slot.completed_run = Some(completed_run.clone()))?;
    }

    if matches!(job.job_kind, JobKind::ModelRun) {
        finalize_model_run_after_terminal(
            &state,
            &job,
            &final_status,
            &status_reason,
            trace_id,
            output_payload.as_ref(),
        )
        .await?;
    }

    record_event_safely(
        &state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::Agent,
            trace_id,
            json!({
                "status": completed_run.status.as_str(),
                "error": error_message,
                "node_id": updated_node.node_id
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(completed_run.id.to_string()),
    )
    .await;

    captured_error.map_or(Ok(completed_run), Err)
}

#[derive(Debug, Clone)]
struct RunJobOutcome {
    state: JobState,
    status_reason: String,
    output: Option<Value>,
    error_message: Option<String>,
}

async fn log_capability_check(
    state: &AppState,
    job: &AiJob,
    capability_id: &str,
    decision_outcome: &str,
    trace_id: Uuid,
) {
    let actor_id = "workflow_engine";
    let payload = json!({
        "capability_id": capability_id,
        "actor_id": actor_id,
        "job_id": job.job_id.to_string(),
        "decision_outcome": decision_outcome,
    });
    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::CapabilityAction,
            FlightRecorderActor::Agent,
            trace_id,
            payload,
        )
        .with_job_id(job.job_id.to_string())
        .with_capability(capability_id.to_string())
        .with_actor_id(actor_id),
    )
    .await;
}

async fn enforce_capabilities(
    state: &AppState,
    job: &AiJob,
    trace_id: Uuid,
) -> Result<(), WorkflowError> {
    let capability_job_kind = if matches!(job.job_kind, JobKind::ModelRun) {
        JobKind::WorkflowRun
    } else {
        job.job_kind.clone()
    };

    let required = state
        .capability_registry
        .required_capabilities_for_job_request(capability_job_kind.as_str(), &job.protocol_id)?;

    for capability_id in required {
        let result = state
            .capability_registry
            .profile_can(&job.capability_profile_id, &capability_id);

        match result {
            Ok(true) => {
                log_capability_check(state, job, &capability_id, "allow", trace_id).await;
            }
            Ok(false) => {
                log_capability_check(state, job, &capability_id, "deny", trace_id).await;
                return Err(WorkflowError::Capability(RegistryError::AccessDenied(
                    capability_id,
                )));
            }
            Err(err) => {
                log_capability_check(state, job, &capability_id, "deny", trace_id).await;
                return Err(WorkflowError::Capability(err));
            }
        }
    }

    Ok(())
}

async fn enforce_work_packet_binding_if_required(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
) -> Result<Option<RunJobOutcome>, WorkflowError> {
    let inputs = parse_inputs(job.job_inputs.as_ref());
    let binding_required = inputs
        .get("work_packet_binding_required")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || inputs.get("work_packet_binding").is_some();

    if !binding_required {
        return Ok(None);
    }

    let Some(binding) = inputs.get("work_packet_binding") else {
        record_event_safely(
            state,
            FlightRecorderEvent::new(
                FlightRecorderEventType::Diagnostic,
                FlightRecorderActor::Agent,
                trace_id,
                json!({
                    "diagnostic_id": "HSK-LOCUS-WPB-MISSING",
                    "reason": "work_packet_binding required but missing",
                }),
            )
            .with_job_id(job.job_id.to_string())
            .with_workflow_id(workflow_run_id.to_string()),
        )
        .await;
        return Ok(Some(RunJobOutcome {
            state: JobState::Poisoned,
            status_reason: "missing_work_packet_binding".to_string(),
            output: None,
            error_message: Some("work_packet_binding required but missing".to_string()),
        }));
    };

    if !binding.is_object() {
        record_event_safely(
            state,
            FlightRecorderEvent::new(
                FlightRecorderEventType::Diagnostic,
                FlightRecorderActor::Agent,
                trace_id,
                json!({
                    "diagnostic_id": "HSK-LOCUS-WPB-INVALID",
                    "reason": "work_packet_binding must be an object",
                }),
            )
            .with_job_id(job.job_id.to_string())
            .with_workflow_id(workflow_run_id.to_string()),
        )
        .await;
        return Ok(Some(RunJobOutcome {
            state: JobState::Poisoned,
            status_reason: "invalid_work_packet_binding".to_string(),
            output: None,
            error_message: Some("work_packet_binding must be an object".to_string()),
        }));
    }

    let wp_id = binding
        .get("work_packet_id")
        .and_then(|v| v.as_str())
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| StorageError::Validation("work_packet_binding.work_packet_id missing"))?;

    if !wp_id.starts_with("WP-") || wp_id.len() > 128 {
        record_event_safely(
            state,
            FlightRecorderEvent::new(
                FlightRecorderEventType::Diagnostic,
                FlightRecorderActor::Agent,
                trace_id,
                json!({
                    "diagnostic_id": "HSK-LOCUS-WPB-INVALID",
                    "reason": "work_packet_binding.work_packet_id invalid format",
                    "work_packet_id": wp_id,
                }),
            )
            .with_job_id(job.job_id.to_string())
            .with_workflow_id(workflow_run_id.to_string()),
        )
        .await;
        return Ok(Some(RunJobOutcome {
            state: JobState::Poisoned,
            status_reason: "invalid_work_packet_id".to_string(),
            output: None,
            error_message: Some("invalid work_packet_binding.work_packet_id".to_string()),
        }));
    }

    let exists = state
        .storage
        .as_ref()
        .locus_work_packet_exists(wp_id)
        .await?;

    if !exists {
        record_event_safely(
            state,
            FlightRecorderEvent::new(
                FlightRecorderEventType::Diagnostic,
                FlightRecorderActor::Agent,
                trace_id,
                json!({
                    "diagnostic_id": "HSK-LOCUS-WPB-NOTFOUND",
                    "reason": "work_packet_binding.work_packet_id does not exist in Locus",
                    "work_packet_id": wp_id,
                }),
            )
            .with_job_id(job.job_id.to_string())
            .with_workflow_id(workflow_run_id.to_string()),
        )
        .await;
        return Ok(Some(RunJobOutcome {
            state: JobState::Poisoned,
            status_reason: "invalid_work_packet_id".to_string(),
            output: None,
            error_message: Some("work_packet_binding.work_packet_id not found".to_string()),
        }));
    }

    Ok(None)
}

pub async fn record_cloud_escalation_consent_v0_4(
    state: &AppState,
    job: &AiJob,
    request_id: String,
    approved: bool,
    user_id: String,
    ui_surface: Option<String>,
    notes: Option<String>,
) -> Result<(), WorkflowError> {
    let request_id = request_id.trim().to_string();
    if request_id.is_empty() {
        return Err(WorkflowError::Terminal(
            "cloud escalation consent requires request_id".to_string(),
        ));
    }
    let user_id = user_id.trim().to_string();
    if user_id.is_empty() {
        return Err(WorkflowError::Terminal(
            "cloud escalation consent requires user_id".to_string(),
        ));
    }

    let ui_surface = match ui_surface.as_deref().map(|v| v.trim()) {
        Some("cloud_escalation_modal") => Some("cloud_escalation_modal".to_string()),
        Some("settings") => Some("settings".to_string()),
        Some("operator_console") => Some("operator_console".to_string()),
        _ => None,
    };
    let notes = notes
        .map(|value| {
            let mut cleaned = value.trim().replace(['\r', '\n', '\t'], " ");
            if cleaned.len() > 1024 {
                cleaned.truncate(1024);
            }
            cleaned
        })
        .filter(|value| !value.trim().is_empty());

    let repo_root = repo_root_for_artifacts()?;
    let job_dir_rel = micro_task_job_dir_rel(job.job_id);
    let progress_rel = job_dir_rel.join("progress_artifact.json");
    let progress_abs = repo_root.join(&progress_rel);

    let progress_bytes = fs::read(&progress_abs).map_err(|e| {
        WorkflowError::Terminal(format!(
            "failed to read progress artifact {}: {e}",
            progress_abs.display()
        ))
    })?;
    let mut progress: ProgressArtifact = serde_json::from_slice(&progress_bytes).map_err(|e| {
        WorkflowError::Terminal(format!(
            "invalid progress_artifact.json {}: {e}",
            progress_abs.display()
        ))
    })?;

    let Some(pending) = progress.current_state.pending_cloud_escalation.as_mut() else {
        return Err(WorkflowError::Terminal(
            "no pending cloud escalation to approve/deny".to_string(),
        ));
    };
    if pending.request_id != request_id {
        return Err(WorkflowError::Terminal(format!(
            "cloud escalation request_id mismatch: expected {}, got {}",
            pending.request_id, request_id
        )));
    }
    if pending.consent_receipt.is_some() || pending.cloud_escalation_request.is_some() {
        return Err(WorkflowError::Terminal(
            "cloud escalation consent already recorded".to_string(),
        ));
    }

    let wp_id = progress.wp_id.clone();
    let mt_id = pending.mt_id.clone();
    let requested_model_id = pending.requested_model_id.clone();
    let reason = pending.reason.clone();
    let local_attempts = pending.local_attempts;
    let last_error_summary = pending.last_error_summary.clone();
    let projection_plan_id = pending.projection_plan.projection_plan_id.clone();
    let payload_sha256 = pending.projection_plan.payload_sha256.clone();

    let consent_receipt_id = Uuid::now_v7().to_string();
    let approved_at = Utc::now().to_rfc3339();
    let receipt = ConsentReceiptV0_4 {
        schema_version: "hsk.consent_receipt@0.4".to_string(),
        consent_receipt_id: consent_receipt_id.clone(),
        projection_plan_id: projection_plan_id.clone(),
        payload_sha256,
        approved,
        approved_at,
        user_id,
        consent_scope: None,
        session_ids: None,
        valid_from_utc: None,
        valid_until_utc: None,
        revoked_at_utc: None,
        ui_surface,
        notes,
    };

    let cloud_request = CloudEscalationRequestV0_4 {
        schema_version: "hsk.cloud_escalation@0.4".to_string(),
        request_id: request_id.clone(),
        session_id: None,
        consent_scope: None,
        wp_id: wp_id.clone(),
        mt_id: mt_id.clone(),
        reason: reason.clone(),
        local_attempts,
        last_error_summary: last_error_summary.clone(),
        requested_model_id: requested_model_id.clone(),
        projection_plan_id: projection_plan_id.clone(),
        consent_receipt_id: consent_receipt_id.clone(),
    };

    let cloud_dir_rel = job_dir_rel
        .join("cloud_escalation")
        .join(request_id.as_str());
    let cloud_dir_abs = repo_root.join(&cloud_dir_rel);
    if !cloud_dir_abs.exists() {
        return Err(WorkflowError::Terminal(format!(
            "cloud escalation dir missing: {}",
            cloud_dir_abs.display()
        )));
    }

    let receipt_rel = cloud_dir_rel.join("consent_receipt.json");
    let receipt_abs = repo_root.join(&receipt_rel);
    if receipt_abs.exists() {
        return Err(WorkflowError::Terminal(format!(
            "consent_receipt.json already exists: {}",
            receipt_abs.display()
        )));
    }
    write_json_atomic(&repo_root, &receipt_abs, &receipt)?;

    let request_rel = cloud_dir_rel.join("cloud_escalation_request.json");
    let request_abs = repo_root.join(&request_rel);
    if request_abs.exists() {
        return Err(WorkflowError::Terminal(format!(
            "cloud_escalation_request.json already exists: {}",
            request_abs.display()
        )));
    }
    write_json_atomic(&repo_root, &request_abs, &cloud_request)?;

    pending.consent_receipt = Some(receipt);
    pending.cloud_escalation_request = Some(cloud_request);
    progress.updated_at = Utc::now();
    write_json_atomic(&repo_root, &progress_abs, &progress)?;

    let (event_type, event_type_str, outcome_str) = if approved {
        (
            FlightRecorderEventType::CloudEscalationApproved,
            "cloud_escalation_approved",
            "approved",
        )
    } else {
        (
            FlightRecorderEventType::CloudEscalationDenied,
            "cloud_escalation_denied",
            "denied",
        )
    };
    let payload = json!({
        "type": event_type_str,
        "request_id": request_id,
        "reason": reason,
        "requested_model_id": requested_model_id,
        "projection_plan_id": projection_plan_id,
        "consent_receipt_id": consent_receipt_id,
        "wp_id": wp_id,
        "mt_id": mt_id,
        "local_attempts": local_attempts,
        "last_error_summary": last_error_summary,
        "outcome": outcome_str,
    });

    let mut event = FlightRecorderEvent::new(
        event_type,
        FlightRecorderActor::Human,
        job.trace_id,
        payload,
    )
    .with_job_id(job.job_id.to_string());
    if let Some(workflow_run_id) = job.workflow_run_id {
        event = event.with_workflow_id(workflow_run_id.to_string());
    }
    record_event_safely(state, event).await;

    Ok(())
}

async fn run_job(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
    memory_pack_authority: Option<WorkflowMemoryPackAuthority>,
    artifact_authority: Option<Arc<crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationAuthorization>>,
) -> Result<RunJobOutcome, WorkflowError> {
    if let Some(inputs) = job.job_inputs.as_ref() {
        if inputs
            .get("force_prompt_injection")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return Err(WorkflowError::SecurityViolation(
                AceError::PromptInjectionDetected {
                    pattern: "test-trigger".to_string(),
                    offset: 0,
                    context: "test-trigger".to_string(),
                },
            ));
        }
    }

    if matches!(job.job_kind, JobKind::WorkflowRun) && job.profile_id == "micro_task_executor_v1" {
        return Ok(RunJobOutcome {
            state: JobState::Poisoned,
            status_reason: "invalid_job_contract".to_string(),
            output: None,
            error_message: Some(
                "invalid job contract: legacy micro_task_executor_v1 jobs must use job_kind micro_task_execution (migration required)"
                    .to_string(),
            ),
        });
    }

    if let Err(err) = validate_job_contract(&job.job_kind, &job.profile_id, &job.protocol_id) {
        return Ok(RunJobOutcome {
            state: JobState::Poisoned,
            status_reason: "invalid_job_contract".to_string(),
            output: None,
            error_message: Some(err.to_string()),
        });
    }

    if let Some(outcome) =
        enforce_work_packet_binding_if_required(state, job, workflow_run_id, trace_id).await?
    {
        return Ok(outcome);
    }

    if matches!(job.job_kind, JobKind::ModelRun) {
        return run_model_run_job(state, job, trace_id).await;
    }

    if matches!(job.job_kind, JobKind::DocSummarize | JobKind::DocEdit) {
        return Ok(RunJobOutcome {
            state: JobState::Failed,
            status_reason: "job_kind_retired".to_string(),
            output: None,
            error_message: Some(
                "doc_summarize and doc_edit worked on the removed first-version notes and can no longer run"
                    .to_string(),
            ),
        });
    } else if matches!(job.job_kind, JobKind::SpecRouter) {
        return run_spec_router_job(state, job, workflow_run_id, trace_id, artifact_authority).await;
    } else if matches!(job.job_kind, JobKind::TerminalExec) {
        let payload = execute_terminal_job(state, job, trace_id).await?;
        state
            .storage
            .set_job_outputs(&job.job_id.to_string(), Some(payload.clone()))
            .await?;
        return Ok(RunJobOutcome {
            state: JobState::Completed,
            status_reason: "completed".to_string(),
            output: Some(payload),
            error_message: None,
        });
    } else if matches!(job.job_kind, JobKind::LoomPreviewGenerate) {
        return run_loom_preview_generate_job(state, job, workflow_run_id, trace_id).await;
    } else if matches!(job.job_kind, JobKind::LocusOperation) {
        let inputs = parse_inputs(job.job_inputs.as_ref());
        let op = locus::sqlite_store::parse_locus_operation(&job.protocol_id, &inputs)?;
        let op_for_event = op.clone();

        let payload = match op {
            locus::LocusOperation::SyncTaskBoard(params) => {
                execute_locus_sync_task_board(
                    state,
                    state.storage.as_ref(),
                    job,
                    workflow_run_id,
                    trace_id,
                    params,
                )
                .await?
            }
            locus::LocusOperation::RegisterMts(params) => {
                execute_locus_register_mts(state.storage.as_ref(), params).await?
            }
            locus::LocusOperation::StartMt(params) => {
                execute_locus_micro_task_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::StartMt(params),
                )
                .await?
            }
            locus::LocusOperation::BindSession(params) => {
                execute_locus_micro_task_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::BindSession(params),
                )
                .await?
            }
            locus::LocusOperation::UnbindSession(params) => {
                execute_locus_micro_task_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::UnbindSession(params),
                )
                .await?
            }
            locus::LocusOperation::RecordIteration(params) => {
                execute_locus_micro_task_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::RecordIteration(params),
                )
                .await?
            }
            locus::LocusOperation::CompleteMt(params) => {
                execute_locus_micro_task_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::CompleteMt(params),
                )
                .await?
            }
            locus::LocusOperation::CreateWp(params) => {
                execute_locus_work_packet_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::CreateWp(params),
                )
                .await?
            }
            locus::LocusOperation::UpdateWp(params) => {
                execute_locus_work_packet_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::UpdateWp(params),
                )
                .await?
            }
            locus::LocusOperation::GateWp(params) => {
                execute_locus_work_packet_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::GateWp(params),
                )
                .await?
            }
            locus::LocusOperation::CloseWp(params) => {
                execute_locus_work_packet_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::CloseWp(params),
                )
                .await?
            }
            locus::LocusOperation::DeleteWp(params) => {
                execute_locus_work_packet_operation(
                    state.storage.as_ref(),
                    locus::LocusOperation::DeleteWp(params),
                )
                .await?
            }
            other => {
                state
                    .storage
                    .as_ref()
                    .execute_locus_operation(other)
                    .await?
            }
        };

        if !matches!(op_for_event, locus::LocusOperation::SyncTaskBoard(_)) {
            emit_locus_operation_event(
                state,
                job,
                workflow_run_id,
                trace_id,
                &op_for_event,
                &payload,
            )
            .await?;
        }
        materialize_structured_collaboration_artifacts(state, &op_for_event).await?;
        state
            .storage
            .set_job_outputs(&job.job_id.to_string(), Some(payload.clone()))
            .await?;
        return Ok(RunJobOutcome {
            state: JobState::Completed,
            status_reason: "completed".to_string(),
            output: Some(payload),
            error_message: None,
        });
    } else if matches!(job.job_kind, JobKind::MicroTaskExecution) {
        let inputs = parse_inputs(job.job_inputs.as_ref());
        let wp_id = inputs
            .get("wp_id")
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .unwrap_or("unknown")
            .to_string();

        let mut result = run_micro_task_executor_v1(state, job, workflow_run_id, trace_id).await;
        let interrupted = matches!(&result, Err(error)
            if !matches!(error, WorkflowError::SecurityViolation(_)));
        if interrupted {
            // A failure after the model answered must not cost the answer: a failed job cannot be
            // resumed, a waiting one can. If the answer itself was not written, the next run finds
            // the attempt without one and asks the person before the model is asked again.
            let not_stored = matches!(&result, Err(WorkflowError::Terminal(message))
                if message.starts_with(recovery::ANSWER_NOT_STORED));
            let kept = recovery::job_keeps_an_answer(state, job.job_id).await;
            recovery::diagnose(
                state,
                job.job_id,
                crate::diagnostics::DiagnosticSeverity::Error,
                "HSK-MT-RUN-INTERRUPTED",
                format!("workflow run {workflow_run_id}; recorded answer kept: {kept}"),
            )
            .await;
            if kept || not_stored {
                let reason = if not_stored {
                    recovery::UNCONFIRMED
                } else {
                    recovery::ANSWER_KEPT
                };
                let error = result.err().map(|error| error.to_string()).unwrap_or_default();
                result = Ok(RunJobOutcome {
                    state: JobState::AwaitingUser,
                    status_reason: reason.to_string(),
                    output: Some(json!({
                        "wp_id": wp_id,
                        "reason": reason,
                        "error": error,
                    })),
                    error_message: Some(error),
                });
            }
        }
        match &result {
            Ok(outcome) if matches!(outcome.state, JobState::Failed) => {
                record_micro_task_event(
                    state,
                    FlightRecorderEventType::MicroTaskLoopFailed,
                    "FR-EVT-MT-010",
                    "micro_task_loop_failed",
                    trace_id,
                    job.job_id,
                    workflow_run_id,
                    json!({
                        "wp_id": wp_id,
                        "status_reason": outcome.status_reason,
                        "error_message": outcome.error_message,
                    }),
                )
                .await;
            }
            Err(err) => {
                record_micro_task_event(
                    state,
                    FlightRecorderEventType::MicroTaskLoopFailed,
                    "FR-EVT-MT-010",
                    "micro_task_loop_failed",
                    trace_id,
                    job.job_id,
                    workflow_run_id,
                    json!({ "wp_id": wp_id, "error": err.to_string() }),
                )
                .await;
            }
            _ => {}
        }

        return result;
    } else if matches!(job.job_kind, JobKind::WorkflowRun) {
        if job.profile_id == "micro_task_executor_v1" {
            return Ok(RunJobOutcome {
                state: JobState::Poisoned,
                status_reason: "invalid_job_contract".to_string(),
                output: None,
                error_message: Some(
                    "invalid job contract: legacy micro_task_executor_v1 jobs must use job_kind micro_task_execution (migration required)"
                        .to_string(),
                ),
            });
        }

        if job.protocol_id == crate::mcp::host::MCP_TOOL_CALL_PROTOCOL_ID {
            return run_mcp_tool_call_job(state, job, workflow_run_id).await;
        }

        if is_fems_protocol(&job.protocol_id) {
            return run_fems_memory_job(state, job, workflow_run_id, trace_id, memory_pack_authority).await;
        }

        if job.protocol_id == CALENDAR_SYNC_PROTOCOL_ID {
            return run_calendar_sync_job(state, job, workflow_run_id, trace_id).await;
        }

        if job.protocol_id == GOVERNANCE_PACK_EXPORT_PROTOCOL_ID {
            // The export writes to a folder that the request names, also when it comes from `/jobs`.
            let scope = crate::storage::surreal::current_record_user_scope()
                .ok_or_else(|| WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()))?;
            let session = session_of_the_request(state, &scope).await?;
            if !crate::api::authority::session_holds_capability(
                &session, crate::api::governance_pack::EXPORT_CAPABILITY,
            ) {
                return Err(WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()));
            }
            let inputs = parse_inputs(job.job_inputs.as_ref());
            let request: GovernancePackExportRequest = serde_json::from_value(inputs)
                .map_err(|e| WorkflowError::Terminal(e.to_string()))?;

            let outcome = export_governance_pack(&request, Some(job.job_id))
                .map_err(|e| WorkflowError::Terminal(e.to_string()))?;

            let export_record_value = serde_json::to_value(&outcome.export_record)
                .map_err(|e| WorkflowError::Terminal(e.to_string()))?;

            record_event_safely(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::GovernancePackExport,
                    FlightRecorderActor::Agent,
                    trace_id,
                    export_record_value.clone(),
                )
                .with_job_id(job.job_id.to_string())
                .with_capability("export.governance_pack"),
            )
            .await;

            let payload = json!({
                "export_id": outcome.export_record.export_id,
                "templates_written": outcome.templates_written,
                "materialized_paths": outcome.export_record.materialized_paths,
                "export_record": export_record_value,
            });

            state
                .storage
                .set_job_outputs(&job.job_id.to_string(), Some(payload.clone()))
                .await?;
            return Ok(RunJobOutcome {
                state: JobState::Completed,
                status_reason: "completed".to_string(),
                output: Some(payload),
                error_message: None,
            });
        }

        if job.protocol_id == "capability_registry_build" {
            let inputs = parse_inputs(job.job_inputs.as_ref());

            // Existing job/profile enforcement remains in force. Publication uses
            // the authenticated job's workspace and immutable native identity;
            // user-supplied IDs or approval flags cannot supply those proofs.
            if job.capability_profile_id != "Operator" {
                return Err(WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()));
            }
            let scope = crate::storage::surreal::current_record_user_scope()
                .ok_or_else(|| WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()))?;
            let workspace_id = scope.workspace_id.as_deref()
                .ok_or_else(|| WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()))?;
            let workspaces: Vec<_> = job.entity_refs.iter()
                .filter(|reference| reference.entity_kind == "workspace").collect();
            if workspaces.len() != 1 || workspaces[0].entity_id != workspace_id || scope.grant_id.is_none()
                || scope.capability_id != "fs.write"
                || !matches!(scope.action, crate::storage::surreal::resource_authority::ResourceAction::Create
                    | crate::storage::surreal::resource_authority::ResourceAction::Update) {
                return Err(WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()));
            }
            let session = session_of_the_request(state, &scope).await?;
            if inputs.get("stage").and_then(Value::as_str) == Some("extract") {
                if inputs.get("approve").and_then(Value::as_bool) == Some(true) {
                    return Err(WorkflowError::Terminal("registry extraction cannot approve publication".into()));
                }
                let repo_root = repo_root_from_manifest_dir()
                    .map_err(|error| WorkflowError::Terminal(error.to_string()))?;
                let payload = crate::capability_registry_workflow::extraction::prepare(
                    state, &repo_root, job.job_id, workflow_run_id, trace_id, workspace_id,
                ).await.map_err(|error| WorkflowError::Terminal(error.to_string()))?;
                state.storage.set_job_outputs(&job.job_id.to_string(), Some(payload.clone())).await?;
                return Ok(RunJobOutcome {
                    state: JobState::AwaitingValidation,
                    status_reason: "extracted_pending_human_diff_review".into(),
                    output: Some(payload), error_message: None,
                });
            }
            let policy_decision_id = inputs
                .get("policy_decision_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| WorkflowError::Terminal("policy_decision_id is required".into()))?;
            let model_id = inputs
                .get("model_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "llama3".to_string());
            let approve = inputs
                .get("approve")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let reviewer_id = inputs
                .get("reviewer_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let approved_input = ApprovedRegistryInput::from_server_configuration(
                state.surreal.clone(),
                json!({
                    "account_id": session.identity.account_id,
                    "principal_id": session.identity.principal_id,
                    "session_id": session.session_id,
                    "access_space_id": session.identity.access_space_id,
                    "workspace_id": workspace_id,
                    "resource_id": scope.resource_id,
                    "grant_id": scope.grant_id,
                    "capability_id": scope.capability_id,
                    "action": scope.action,
                }),
                job.job_id,
                state.flight_recorder.clone(),
            ).map_err(|error| WorkflowError::Terminal(error.to_string()))?;
            let repo_root = repo_root_from_manifest_dir()
                .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
            let params = CapabilityRegistryWorkflowParams {
                trace_id,
                policy_decision_id: policy_decision_id.to_string(),
                model_id,
                reviewer_id,
                approve,
                job_id: Some(job.job_id),
                workflow_id: Some(workflow_run_id),
            };

            let artifacts = run_approved_capability_registry_workflow(
                &repo_root,
                state.capability_registry.as_ref(),
                state.flight_recorder.as_ref(),
                params,
                approved_input,
            )
            .await
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?;

            let payload = json!({
                "profile_id": job.profile_id,
                "draft_path": artifacts.draft_path.to_string_lossy(),
                "diff_path": artifacts.diff_path.to_string_lossy(),
                "review_path": artifacts.review_path.to_string_lossy(),
                "published_path": artifacts.published_path.to_string_lossy(),
                "draft_sha256": artifacts.draft_sha256,
                "diff_sha256": artifacts.diff_sha256,
                "capability_registry_version": artifacts.capability_registry_version,
                "published": artifacts.published,
                "publication_receipt_confirmed": artifacts.publication_receipt_confirmed,
            });
            state
                .storage
                .set_job_outputs(&job.job_id.to_string(), Some(payload.clone()))
                .await?;
            return Ok(RunJobOutcome {
                state: if artifacts.publication_receipt_confirmed { JobState::Completed } else { JobState::AwaitingValidation },
                status_reason: if artifacts.publication_receipt_confirmed { "published_receipt_confirmed" } else { "prepared_not_published" }.to_string(),
                output: Some(payload),
                error_message: None,
            });
        }
    } else if matches!(job.job_kind, JobKind::DebugBundleExport) {
        let inputs = parse_inputs(job.job_inputs.as_ref());
        let scope_value = inputs.get("scope").cloned().unwrap_or_else(|| {
            json!({
                "kind": "job",
                "job_id": job.job_id.to_string()
            })
        });

        let scope = match scope_value
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("job")
        {
            "problem" => scope_value
                .get("problem_id")
                .and_then(|v| v.as_str())
                .map(|id| BundleScope::Problem {
                    diagnostic_id: id.to_string(),
                })
                .ok_or_else(|| {
                    WorkflowError::Terminal("scope.problem_id missing for bundle export".into())
                })?,
            "time_window" => {
                let start = scope_value
                    .get("time_range")
                    .and_then(|r| r.get("start"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| WorkflowError::Terminal("time_range.start missing".into()))?;
                let end = scope_value
                    .get("time_range")
                    .and_then(|r| r.get("end"))
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| WorkflowError::Terminal("time_range.end missing".into()))?;
                let start_dt = chrono::DateTime::parse_from_rfc3339(start)
                    .map_err(|e| WorkflowError::Terminal(e.to_string()))?
                    .with_timezone(&chrono::Utc);
                let end_dt = chrono::DateTime::parse_from_rfc3339(end)
                    .map_err(|e| WorkflowError::Terminal(e.to_string()))?
                    .with_timezone(&chrono::Utc);
                BundleScope::TimeWindow {
                    start: start_dt,
                    end: end_dt,
                    wsid: scope_value
                        .get("wsid")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                }
            }
            "workspace" => scope_value
                .get("wsid")
                .and_then(|v| v.as_str())
                .map(|wsid| BundleScope::Workspace {
                    wsid: wsid.to_string(),
                })
                .ok_or_else(|| {
                    WorkflowError::Terminal("wsid missing for workspace scope".into())
                })?,
            "workflow_run" => scope_value
                .get("workflow_run_id")
                .and_then(|v| v.as_str())
                .map(|workflow_run_id| workflow_run_id.to_string())
                .ok_or_else(|| {
                    WorkflowError::Terminal("workflow_run_id missing for workflow_run scope".into())
                })
                .and_then(|workflow_run_id| {
                    Err(WorkflowError::Terminal(format!(
                        "workflow_run scope is not supported by the current bundle exporter: {workflow_run_id}"
                    )))
                })?,
            "workflow_node_execution" => {
                let workflow_run_id = scope_value
                    .get("workflow_run_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        WorkflowError::Terminal(
                            "workflow_run_id missing for workflow_node_execution scope".into(),
                        )
                    })?;
                let workflow_node_execution_id = scope_value
                    .get("workflow_node_execution_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        WorkflowError::Terminal(
                            "workflow_node_execution_id missing for workflow_node_execution scope"
                                .into(),
                        )
                    })?;
                return Err(WorkflowError::Terminal(format!(
                    "workflow_node_execution scope is not supported by the current bundle exporter: {workflow_run_id}/{workflow_node_execution_id}"
                )));
            }
            _ => scope_value
                .get("job_id")
                .and_then(|v| v.as_str())
                .map(|jid| BundleScope::Job {
                    job_id: jid.to_string(),
                })
                .unwrap_or(BundleScope::Job {
                    job_id: job.job_id.to_string(),
                }),
        };

        let redaction_mode = inputs
            .get("redaction_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("SAFE_DEFAULT");
        let redaction_mode = match redaction_mode {
            "WORKSPACE" | "workspace" => RedactionMode::Workspace,
            "FULL_LOCAL" | "full_local" => RedactionMode::FullLocal,
            _ => RedactionMode::SafeDefault,
        };

        let exporter = DefaultDebugBundleExporter::new(state.clone());
        if redaction_mode != RedactionMode::SafeDefault {
            let capability_id = "export.include_payloads";
            let result = state
                .capability_registry
                .profile_can(&job.capability_profile_id, capability_id);
            match result {
                Ok(true) => {
                    log_capability_check(state, job, capability_id, "allow", trace_id).await;
                }
                Ok(false) => {
                    log_capability_check(state, job, capability_id, "deny", trace_id).await;
                    return Err(WorkflowError::Capability(RegistryError::AccessDenied(
                        capability_id.to_string(),
                    )));
                }
                Err(err) => {
                    log_capability_check(state, job, capability_id, "deny", trace_id).await;
                    return Err(WorkflowError::Capability(err));
                }
            }
        }

        let manifest = exporter
            .export_for_job(
                DebugBundleRequest {
                    scope,
                    redaction_mode,
                    output_path: None,
                    include_artifacts: inputs
                        .get("include_artifacts")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                },
                job.job_id,
                workflow_run_id,
                trace_id,
            )
            .await
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?;

        let manifest_value =
            serde_json::to_value(&manifest).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
        state
            .storage
            .set_job_outputs(&job.job_id.to_string(), Some(manifest_value.clone()))
            .await?;
        return Ok(RunJobOutcome {
            state: JobState::Completed,
            status_reason: "completed".to_string(),
            output: Some(manifest_value),
            error_message: None,
        });
    }
    Ok(RunJobOutcome {
        state: JobState::Completed,
        status_reason: "completed".to_string(),
        output: None,
        error_message: None,
    })
}

// =============================================================================
// Micro-Task Executor v1 (Spec §2.6.6.8)
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MicroTaskExecutorInputs {
    pub wp_id: String,
    pub wp_scope: WorkPacketScope,
    #[serde(default)]
    pub execution_policy: Option<ExecutionPolicy>,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkPacketScope {
    pub in_scope_paths: Vec<String>,
    #[serde(default)]
    pub out_of_scope: Vec<String>,
    pub done_means: Vec<String>,
    pub test_plan: Vec<String>,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MicroTaskDefinition {
    pub mt_id: String,
    pub name: String,
    pub scope: String,
    pub files: FileAccessSpec,
    pub actions: Vec<String>,
    pub verify: Vec<VerificationSpec>,
    pub done: Vec<DoneCriterion>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub token_budget: u32,
    #[serde(default)]
    pub task_tags: Vec<String>,
    pub risk_level: RiskLevel,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileAccessSpec {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub modify: Vec<String>,
    #[serde(default)]
    pub create: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum VerifyExpect {
    #[serde(rename = "exit_0")]
    Exit0,
    #[serde(rename = "exit_nonzero")]
    ExitNonzero,
    #[serde(rename = "contains")]
    Contains,
    #[serde(rename = "not_contains")]
    NotContains,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VerificationSpec {
    pub command: String,
    pub expect: VerifyExpect,
    #[serde(default)]
    pub pattern: Option<String>,
    pub timeout_ms: u64,
    pub blocking: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DoneVerification {
    Automated,
    EvidenceRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DoneCriterion {
    pub description: String,
    pub verification: DoneVerification,
    #[serde(default)]
    pub verify_ref: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RiskLevel {
    Low,
    Medium,
    High,
}

const EXEC_POLICY_EXT_SCHEMA_VERSION_V0_4: &str = "hsk.exec_policy_ext@0.4";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ExecutionPolicyExtension {
    #[serde(rename = "model_swap_policy")]
    ModelSwapPolicy(ExecutionPolicyExtensionModelSwapPolicyV0_4),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExecutionPolicyExtensionModelSwapPolicyV0_4 {
    pub schema_version: String,
    pub model_swap_policy: ModelSwapPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelSwapPolicy {
    #[serde(default = "default_allow_swaps")]
    pub allow_swaps: bool,
    #[serde(default = "default_max_swaps_per_job")]
    pub max_swaps_per_job: u32,
    #[serde(default = "default_swap_timeout_ms")]
    pub swap_timeout_ms: u64,
    #[serde(default)]
    pub fallback_strategy: ModelSwapFallbackStrategy,
}

impl Default for ModelSwapPolicy {
    fn default() -> Self {
        Self {
            allow_swaps: default_allow_swaps(),
            max_swaps_per_job: default_max_swaps_per_job(),
            swap_timeout_ms: default_swap_timeout_ms(),
            fallback_strategy: ModelSwapFallbackStrategy::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContextPackPolicy {
    #[serde(default)]
    pub regen_allowed: bool,
    #[serde(default)]
    pub regen_required: bool,
    #[serde(default)]
    pub human_consent_obtained: bool,
}

impl Default for ContextPackPolicy {
    fn default() -> Self {
        Self {
            regen_allowed: false,
            regen_required: false,
            human_consent_obtained: false,
        }
    }
}

fn default_allow_swaps() -> bool {
    true
}

fn default_max_swaps_per_job() -> u32 {
    10
}

fn default_swap_timeout_ms() -> u64 {
    300_000
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ModelSwapFallbackStrategy {
    Abort,
    ContinueWithCurrent,
    EscalateToCloud,
}

impl Default for ModelSwapFallbackStrategy {
    fn default() -> Self {
        Self::Abort
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum AutomationLevel {
    FullHuman,
    #[serde(alias = "ASSISTED", alias = "SUPERVISED")]
    Hybrid,
    Autonomous,
    Locked,
}

impl AutomationLevel {
    fn is_locked(&self) -> bool {
        matches!(self, AutomationLevel::Locked)
    }

    fn requires_human_approval(&self) -> bool {
        matches!(self, AutomationLevel::FullHuman)
    }

    fn as_str(&self) -> &'static str {
        match self {
            AutomationLevel::FullHuman => "FULL_HUMAN",
            AutomationLevel::Hybrid => "HYBRID",
            AutomationLevel::Autonomous => "AUTONOMOUS",
            AutomationLevel::Locked => "LOCKED",
        }
    }
}

fn default_automation_level() -> AutomationLevel {
    AutomationLevel::Autonomous
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExecutionPolicy {
    #[serde(default = "default_max_iterations_per_mt")]
    pub max_iterations_per_mt: u32,
    #[serde(default = "default_max_total_iterations")]
    pub max_total_iterations: u32,
    #[serde(default = "default_max_duration_ms")]
    pub max_duration_ms: u64,
    #[serde(default = "default_automation_level")]
    pub automation_level: AutomationLevel,
    /// Empty here when the job names no chain; the run then takes `default_escalation_chain`.
    #[serde(default)]
    pub escalation_chain: Vec<EscalationLevel>,
    #[serde(default)]
    pub cloud_escalation_allowed: bool,
    #[serde(default)]
    pub context_pack_policy: ContextPackPolicy,
    #[serde(default)]
    pub drop_back_strategy: DropBackStrategy,
    #[serde(default)]
    pub lora_selection: LoRASelectionStrategy,
    #[serde(default)]
    pub pause_points: Vec<String>,
    #[serde(default = "default_enable_distillation")]
    pub enable_distillation: bool,
    #[serde(default)]
    pub extensions: Vec<ExecutionPolicyExtension>,
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        Self {
            max_iterations_per_mt: default_max_iterations_per_mt(),
            max_total_iterations: default_max_total_iterations(),
            max_duration_ms: default_max_duration_ms(),
            automation_level: default_automation_level(),
            escalation_chain: Vec::new(),
            cloud_escalation_allowed: false,
            context_pack_policy: ContextPackPolicy::default(),
            drop_back_strategy: DropBackStrategy::default(),
            lora_selection: LoRASelectionStrategy::default(),
            pause_points: Vec::new(),
            enable_distillation: default_enable_distillation(),
            extensions: Vec::new(),
        }
    }
}

impl ExecutionPolicy {
    fn model_swap_policy(&self) -> ModelSwapPolicy {
        self.extensions
            .iter()
            .rev()
            .find_map(|ext| match ext {
                ExecutionPolicyExtension::ModelSwapPolicy(ext)
                    if ext.schema_version == EXEC_POLICY_EXT_SCHEMA_VERSION_V0_4 =>
                {
                    Some(ext.model_swap_policy.clone())
                }
                ExecutionPolicyExtension::ModelSwapPolicy(_) => None,
                ExecutionPolicyExtension::Unknown => None,
            })
            .unwrap_or_default()
    }
}

const GOV_DECISION_SCHEMA_VERSION: &str = "hsk.gov_decision@0.4";
const GOV_AUTO_SIGNATURE_SCHEMA_VERSION: &str = "hsk.auto_signature@0.1";

const GOV_GATE_TYPE_MICRO_TASK_VALIDATION: &str = "MicroTaskValidation";
const GOV_GATE_TYPE_CLOUD_ESCALATION: &str = "CloudEscalation";
const GOV_GATE_TYPE_POLICY_VIOLATION: &str = "PolicyViolation";
const GOV_GATE_TYPE_HUMAN_INTERVENTION: &str = "HumanIntervention";

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GovernanceDecisionOutcome {
    Approve,
    Reject,
    Defer,
}

impl GovernanceDecisionOutcome {
    fn as_str(&self) -> &'static str {
        match self {
            GovernanceDecisionOutcome::Approve => "approve",
            GovernanceDecisionOutcome::Reject => "reject",
            GovernanceDecisionOutcome::Defer => "defer",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GovernanceActorKind {
    Human,
    Model,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GovernanceDecisionActor {
    pub kind: GovernanceActorKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GovernanceDecision {
    pub schema_version: String,
    pub decision_id: String,
    pub gate_type: String,
    pub target_ref: String,
    pub decision: GovernanceDecisionOutcome,
    pub confidence: f64,
    pub rationale: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_refs: Option<Vec<String>>,
    pub timestamp: String,
    pub actor: GovernanceDecisionActor,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AutoSignatureActorKind {
    Model,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AutoSignatureActor {
    pub kind: AutoSignatureActorKind,
    pub model_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AutoSignature {
    pub schema_version: String,
    pub auto_signature_id: String,
    pub decision_id: String,
    pub gate_type: String,
    pub target_ref: String,
    pub created_at: String,
    pub actor: AutoSignatureActor,
}

fn default_max_iterations_per_mt() -> u32 {
    5
}

fn default_max_total_iterations() -> u32 {
    100
}

fn default_max_duration_ms() -> u64 {
    3_600_000
}

fn default_enable_distillation() -> bool {
    true
}

/// The chain of a job that names none, from what the app has at this start or resume: the selected
/// model, every larger loaded local model, the stop where a person decides, and then the cloud model
/// if the model client is one and `cloud_allowed` holds. That step asks for consent before its call.
fn default_escalation_chain(
    llm_client: &dyn crate::llm::LlmClient,
    cloud_allowed: bool,
) -> Vec<EscalationLevel> {
    let selected = llm_client.selected_model_id();
    let is_cloud = matches!(llm_client.profile().model_tier, ModelTier::Cloud);
    let mut steps = Vec::new();
    if !is_cloud {
        let catalog = llm_client.model_catalog();
        let mut models = larger_loaded_models(catalog.as_deref(), &selected);
        let largest = models.pop();
        models.insert(0, selected.clone());
        for model_id in models {
            steps.push((model_id.clone(), LoraSelector::Auto));
            steps.push((model_id, LoraSelector::Alternate));
        }
        steps.extend(largest.map(|model_id| (model_id, LoraSelector::None)));
    }
    steps.push(("HARD_GATE".to_string(), LoraSelector::None));
    let stop = steps.len() - 1;
    if is_cloud && cloud_allowed {
        steps.push((selected, LoraSelector::None));
    }
    (0u32..)
        .zip(steps)
        .map(|(level, (model_id, lora_selector))| EscalationLevel {
            level,
            model_id,
            lora_id: None,
            lora_selector: Some(lora_selector),
            is_cloud: level as usize > stop,
            is_hard_gate: level as usize == stop,
        })
        .collect()
}

/// The loaded local models that write answers and are larger than the selected one, smallest first.
/// The catalogue holds no size, so the length of the model file is the measure.
fn larger_loaded_models(
    catalog: Option<&crate::model_runtime::ModelCatalog>,
    selected_model_id: &str,
) -> Vec<String> {
    let size = |entry: &crate::model_runtime::ModelCatalogEntry| {
        fs::metadata(&entry.artifact_path)
            .map(|file| file.len())
            .map_err(|error| {
                tracing::warn!(
                    target: "handshake_core::workflows",
                    model_id = %entry.model_id,
                    error = %error,
                    "size of a loaded model is unknown; it is not used as a larger model"
                );
            })
            .ok()
    };
    let Some(catalog) = catalog else {
        return Vec::new();
    };
    let Some(selected_size) = catalog.entry(selected_model_id).as_ref().and_then(size) else {
        return Vec::new();
    };
    let mut larger: Vec<_> = catalog
        .list()
        .into_iter()
        .filter(|entry| entry.ready && entry.default_selectable)
        .filter_map(|entry| Some((size(&entry)?, entry.artifact_sha256, entry.model_id)))
        .filter(|(bytes, _, _)| *bytes > selected_size)
        .collect();
    larger.sort();
    larger.dedup_by(|next, kept| next.1 == kept.1);
    larger.into_iter().map(|(_, _, model_id)| model_id).collect()
}

/// The level at which a job with the default chain goes on. The chain can be another one than at the
/// last run; a level that is gone becomes the stop. The resume of a paused job is the decision of a
/// person, so it goes past the stop if a step follows.
fn resumed_default_level(chain: &[EscalationLevel], level: u32, was_paused: bool) -> u32 {
    let stop = chain.iter().position(|step| step.is_hard_gate).unwrap_or(0);
    let level = Some(level as usize).filter(|level| *level < chain.len()).unwrap_or(stop);
    let passes = was_paused && level == stop && level + 1 < chain.len();
    (level + usize::from(passes)) as u32
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EscalationLevel {
    pub level: u32,
    pub model_id: String,
    #[serde(default)]
    pub lora_id: Option<String>,
    #[serde(default)]
    pub lora_selector: Option<LoraSelector>,
    pub is_cloud: bool,
    pub is_hard_gate: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DropBackStrategy {
    Always,
    Never,
    Smart,
}

impl Default for DropBackStrategy {
    fn default() -> Self {
        Self::Smart
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LoRASelectionStrategy {
    AutoByTaskTags,
    Explicit,
    None,
}

impl Default for LoRASelectionStrategy {
    fn default() -> Self {
        Self::AutoByTaskTags
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LoraSelector {
    Auto,
    Alternate,
    #[serde(rename = "none")]
    None,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CompletionSignal {
    pub claimed_complete: bool,
    #[serde(default)]
    pub evidence: Option<Vec<CompletionEvidence>>,
    pub blocked: bool,
    #[serde(default)]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub raw_block: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CompletionEvidence {
    pub criterion: String,
    pub evidence_location: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProgressStatus {
    InProgress,
    Completed,
    CompletedWithIssues,
    Failed,
    Cancelled,
    Paused,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MTStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    Skipped,
    Blocked,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum IterationOutcome {
    #[serde(rename = "SUCCESS")]
    Success,
    #[serde(rename = "RETRY")]
    Retry,
    #[serde(rename = "ESCALATE")]
    Escalate,
    #[serde(rename = "BLOCKED")]
    Blocked,
    #[serde(rename = "SKIPPED")]
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProgressArtifact {
    pub schema_version: String,
    pub wp_id: String,
    pub job_id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    pub status: ProgressStatus,
    pub policy: ExecutionPolicy,
    pub learning_context: LearningContext,
    pub current_state: CurrentExecutionState,
    pub micro_tasks: Vec<MTProgressEntry>,
    pub aggregate_stats: AggregateStats,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LearningContext {
    pub skill_bank_snapshot_at_start: DateTime<Utc>,
    #[serde(default)]
    pub loras_available: Vec<LoRAInfo>,
    pub pending_distillation_jobs: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LoRAInfo {
    pub lora_id: String,
    #[serde(default)]
    pub task_type_tags: Vec<String>,
    #[serde(default)]
    pub lora_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingGovGate {
    pub decision_id: String,
    pub gate_type: String,
    pub target_ref: String,
    pub mt_id: String,
    pub final_iteration: u32,
    pub final_model_level: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingCloudEscalation {
    pub schema_version: String, // "hsk.pending_cloud_escalation@0.1"
    pub request_id: String,
    pub mt_id: String,
    pub requested_model_id: String,
    pub reason: String,
    pub local_attempts: u32,
    pub last_error_summary: String,
    pub projection_plan: ProjectionPlanV0_4,
    #[serde(default)]
    pub consent_receipt: Option<ConsentReceiptV0_4>,
    #[serde(default)]
    pub cloud_escalation_request: Option<CloudEscalationRequestV0_4>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CurrentExecutionState {
    #[serde(default)]
    pub active_mt: Option<String>,
    pub active_model_level: u32,
    pub total_iterations: u32,
    pub total_escalations: u32,
    #[serde(default)]
    pub total_model_swaps: u32,
    pub total_drop_backs: u32,
    #[serde(default)]
    pub pending_gov_gate: Option<PendingGovGate>,
    #[serde(default)]
    pub pending_cloud_escalation: Option<PendingCloudEscalation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MTProgressEntry {
    pub mt_id: String,
    pub name: String,
    pub status: MTStatus,
    #[serde(default)]
    pub iterations: Vec<IterationRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_iteration: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_model_level: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escalation_record_ref: Option<ArtifactHandle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_ref: Option<ArtifactHandle>,
    #[serde(default)]
    pub evidence_refs: Vec<ArtifactHandle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distillation_candidate: Option<DistillationInfo>,
    #[serde(default)]
    pub pending_distillation_candidates: Vec<PendingDistillationCandidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DistillationInfo {
    pub eligible: bool,
    #[serde(default)]
    pub skill_log_entry_id: Option<String>,
    #[serde(default)]
    pub candidate_ref: Option<ArtifactHandle>,
    #[serde(default)]
    pub task_type_tags: Vec<String>,
    #[serde(default)]
    pub data_trust_score: Option<f64>,
    #[serde(default)]
    pub distillation_eligible: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingDistillationCandidate {
    pub skill_log_entry_id: String,
    pub student_attempt: DistillationAttempt,
    #[serde(default)]
    pub task_type_tags: Vec<String>,
    #[serde(default)]
    pub contributing_factors: Vec<String>,
    pub data_trust_score: f64,
    pub distillation_eligible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DistillationAttempt {
    pub model_id: String,
    #[serde(default)]
    pub lora_id: Option<String>,
    #[serde(default)]
    pub lora_version: Option<String>,
    pub prompt_snapshot_ref: ArtifactHandle,
    pub output_snapshot_ref: ArtifactHandle,
    pub outcome: String,
    pub iterations: u32,
}

// ---------------------------------------------------------------------------
// Section 2.6.6.8.13.1 — DistillationCandidate persistence (public API)
// ---------------------------------------------------------------------------

/// A student or teacher attempt snapshot within a distillation candidate.
///
/// Mirrors the spec interface fields: model_id, lora_id, lora_version,
/// prompt/output snapshot refs, outcome, and iteration count.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateAttempt {
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lora_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lora_version: Option<String>,
    pub prompt_snapshot_ref: ArtifactHandle,
    pub output_snapshot_ref: ArtifactHandle,
    pub outcome: String,
    pub iterations: u32,
}

/// Full distillation candidate per Section 2.6.6.8.13.1.
///
/// Captures both the failed student attempt and the successful teacher
/// response alongside task context and quality signals. Designed for
/// conversion to a durable [`SkillBankLogEntry`] via
/// [`distillation_candidate_to_log_entry`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistillationCandidate {
    pub skill_log_entry_id: Uuid,
    pub mt_id: String,
    pub wp_id: String,
    pub student_attempt: CandidateAttempt,
    pub teacher_success: CandidateAttempt,
    #[serde(default)]
    pub task_type_tags: Vec<String>,
    #[serde(default)]
    pub contributing_factors: Vec<String>,
    pub data_trust_score: f64,
    pub distillation_eligible: bool,
}

/// Convert a [`DistillationCandidate`] into a [`SkillBankLogEntry`] for
/// durable persistence.
///
/// The resulting log entry captures the teacher success as the primary
/// output (the training signal) and records student context in metadata.
/// Fields not available from the candidate (e.g. full telemetry) use
/// sensible defaults.
pub fn distillation_candidate_to_log_entry(
    candidate: &DistillationCandidate,
) -> crate::models::skill_bank::SkillBankLogEntry {
    use crate::models::skill_bank::*;
    use std::collections::HashMap;

    let teacher = &candidate.teacher_success;
    let student = &candidate.student_attempt;

    // Build structured metadata for a ChatMessage from an attempt + artifact.
    // Preserves model_id, lora_id, lora_version, outcome, iterations, and
    // the full artifact handle so downstream consumers can resolve snapshots.
    let msg_meta = |attempt: &CandidateAttempt, artifact: &crate::ace::ArtifactHandle| {
        let mut m: HashMap<String, serde_json::Value> = HashMap::new();
        m.insert("model_id".into(), serde_json::json!(attempt.model_id));
        m.insert(
            "artifact_id".into(),
            serde_json::json!(artifact.artifact_id.to_string()),
        );
        m.insert("artifact_path".into(), serde_json::json!(artifact.path));
        if let Some(ref lid) = attempt.lora_id {
            m.insert("lora_id".into(), serde_json::json!(lid));
        }
        if let Some(ref lv) = attempt.lora_version {
            m.insert("lora_version".into(), serde_json::json!(lv));
        }
        m.insert("outcome".into(), serde_json::json!(attempt.outcome));
        m.insert("iterations".into(), serde_json::json!(attempt.iterations));
        m
    };

    SkillBankLogEntry {
        version: "1.0.0".to_string(),
        log_id: candidate.skill_log_entry_id,
        timestamp: chrono::Utc::now(),
        session: SessionMeta {
            session_id: Uuid::now_v7(),
            turn_index: 0,
            task_id: Some(candidate.mt_id.clone()),
            user_id_hash: None,
            workspace_id: Some(candidate.wp_id.clone()),
        },
        task: TaskMeta {
            r#type: candidate
                .task_type_tags
                .first()
                .cloned()
                .unwrap_or_else(|| "distillation_candidate".to_string()),
            subtype: None,
            language: None,
            tags: candidate.task_type_tags.clone(),
            request_summary: None,
        },
        engine: EngineMeta {
            actor_role: ActorRole::Teacher,
            model_name: teacher.model_id.clone(),
            model_family: None,
            model_revision: None,
            provider: None,
            tokenizer_id: None,
            tokenizer_family: None,
            context_window_tokens: None,
            precision: None,
            inference_params: HashMap::new(),
        },
        context_refs: ContextRefs {
            files: Vec::new(),
            spec_sections: vec![candidate.mt_id.clone()],
            requirements: candidate.contributing_factors.clone(),
            tools_invoked: Vec::new(),
        },
        snapshots_input: ChatSnapshot {
            format: SnapshotFormat::Chatml,
            messages: vec![ChatMessage {
                id: Uuid::now_v7(),
                parent_id: None,
                role: Role::User,
                content: Content::Plain(teacher.prompt_snapshot_ref.canonical_id()),
                metadata: msg_meta(teacher, &teacher.prompt_snapshot_ref),
            }],
            focus_message_id: None,
        },
        snapshots_output_raw: ChatSnapshot {
            format: SnapshotFormat::Chatml,
            messages: vec![ChatMessage {
                id: Uuid::now_v7(),
                parent_id: None,
                role: Role::Assistant,
                content: Content::Plain(teacher.output_snapshot_ref.canonical_id()),
                metadata: msg_meta(teacher, &teacher.output_snapshot_ref),
            }],
            focus_message_id: None,
        },
        // Preserve the student attempt as the contrasting output snapshot
        // so the full student/teacher pair is durably stored.
        snapshots_output_final: Some(ChatSnapshot {
            format: SnapshotFormat::Chatml,
            messages: vec![
                ChatMessage {
                    id: Uuid::now_v7(),
                    parent_id: None,
                    role: Role::User,
                    content: Content::Plain(student.prompt_snapshot_ref.canonical_id()),
                    metadata: msg_meta(student, &student.prompt_snapshot_ref),
                },
                ChatMessage {
                    id: Uuid::now_v7(),
                    parent_id: None,
                    role: Role::Assistant,
                    content: Content::Plain(student.output_snapshot_ref.canonical_id()),
                    metadata: msg_meta(student, &student.output_snapshot_ref),
                },
            ],
            focus_message_id: None,
        }),
        quality: QualityMeta {
            quality_tag: if candidate.distillation_eligible {
                QualityTag::Good
            } else {
                QualityTag::NeedsEdit
            },
            thumb: ThumbValue::None,
            score: Some(candidate.data_trust_score),
            source: Some("distillation_candidate".to_string()),
            labels: candidate.contributing_factors.clone(),
            auto_eval: AutoEvalMeta::default(),
            user_edit_stats: UserEditStats::default(),
            data_trust_score: Some(candidate.data_trust_score),
            reward_features: {
                let mut rf = HashMap::new();
                rf.insert("student_iterations".to_string(), student.iterations as f64);
                rf.insert("teacher_iterations".to_string(), teacher.iterations as f64);
                rf
            },
        },
        telemetry: TelemetryMeta::default(),
        environment: EnvironmentMeta::default(),
        privacy: PrivacyMeta::default(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MtLayerScope {
    pub read: Vec<String>,
    pub write: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MtIdsHashCount {
    pub ids_hash: String,
    pub count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MtPromptEnvelopeHashes {
    pub stable_prefix_hash: String,
    pub variable_suffix_hash: String,
    pub full_prompt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MtContextSnapshot {
    pub context_snapshot_id: Uuid,
    pub job_id: String,
    pub step_id: String,
    pub created_at: DateTime<Utc>,
    pub determinism_mode: String,
    pub model_tier: String,
    pub model_id: String,
    pub policy_profile_id: String,
    pub layer_scope: MtLayerScope,
    pub scope_inputs_hash: String,
    pub retrieval_candidates: MtIdsHashCount,
    pub selected_sources: MtIdsHashCount,
    pub prompt_envelope_hashes: MtPromptEnvelopeHashes,
    #[serde(default)]
    pub artifact_handles: Vec<ArtifactHandle>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_only_payload_ref: Option<ArtifactHandle>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MtContextFilesArtifact {
    pub schema_version: String,
    pub mt_id: String,
    pub iteration: u32,
    pub files: Vec<MtContextFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MtContextFile {
    pub path: String,
    pub source_id: Uuid,
    pub source_hash: String,
    pub token_estimate: u32,
    pub truncated: bool,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IterationRecord {
    pub iteration: u32,
    pub model_id: String,
    #[serde(default)]
    pub lora_id: Option<String>,
    pub escalation_level: u32,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub tokens_prompt: u32,
    pub tokens_completion: u32,
    pub claimed_complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation_passed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation_evidence_ref: Option<ArtifactHandle>,
    pub outcome: IterationOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_summary: Option<String>,
    pub context_snapshot_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AggregateStats {
    pub total_mts: u32,
    pub completed_mts: u32,
    pub failed_mts: u32,
    pub skipped_mts: u32,
    pub total_iterations: u32,
    pub total_tokens_prompt: u32,
    pub total_tokens_completion: u32,
    pub total_duration_ms: u64,
    pub escalation_count: u32,
    pub drop_back_count: u32,
    pub distillation_candidates_generated: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum LedgerStepStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunLedger {
    pub ledger_id: Uuid,
    pub wp_id: String,
    pub job_id: String,
    pub created_at: DateTime<Utc>,
    pub steps: Vec<LedgerStep>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_point: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LedgerStep {
    pub step_id: String,
    pub idempotency_key: String,
    pub status: LedgerStepStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_artifact_ref: Option<ArtifactHandle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub recoverable: bool,
    /// The canonical attempt record of this step. Steps written before there was one have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<Uuid>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MtValidationReport {
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub infos: Vec<String>,
}

impl MtValidationReport {
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }
}

fn repo_root_for_artifacts() -> Result<PathBuf, WorkflowError> {
    repo_root_from_manifest_dir().map_err(|e| WorkflowError::Terminal(e.to_string()))
}

fn micro_task_job_dir_rel(job_id: Uuid) -> PathBuf {
    PathBuf::from("data")
        .join("micro_task_executor")
        .join(job_id.to_string())
}

fn rel_path_string(rel_path: &Path) -> String {
    rel_path.to_string_lossy().replace('\\', "/")
}

fn artifact_handle_for_rel(rel_path: &Path) -> ArtifactHandle {
    ArtifactHandle::new(Uuid::now_v7(), rel_path_string(rel_path))
}

fn micro_task_target_ref(wp_id: &str, mt_id: &str) -> String {
    format!("wp/{wp_id}/mt/{mt_id}")
}

fn runtime_artifact_handle_for_abs_path(
    workspace_root: &Path,
    abs_path: &Path,
    seed: &str,
) -> Result<ArtifactHandle, WorkflowError> {
    let rel_path = abs_path.strip_prefix(workspace_root).map_err(|_| {
        WorkflowError::Terminal(format!(
            "runtime governance artifact must be under workspace root: {}",
            abs_path.display()
        ))
    })?;
    Ok(ArtifactHandle::new(
        deterministic_uuid_for_str(seed),
        rel_path_string(rel_path),
    ))
}

fn write_governance_decision_artifact(
    runtime_paths: &RuntimeGovernancePaths,
    decision: &GovernanceDecision,
) -> Result<ArtifactHandle, WorkflowError> {
    fs::create_dir_all(runtime_paths.governance_decisions_dir()).map_err(|e| {
        WorkflowError::Terminal(format!("failed to create governance decisions dir: {e}"))
    })?;

    let abs_path = runtime_paths.governance_decision_path(decision.decision_id.as_str());
    write_json_atomic(runtime_paths.workspace_root(), &abs_path, decision)?;

    runtime_artifact_handle_for_abs_path(
        runtime_paths.workspace_root(),
        &abs_path,
        &format!("gov_decision:{}", decision.decision_id),
    )
}

fn load_governance_decision_artifact(
    runtime_paths: &RuntimeGovernancePaths,
    decision_id: &str,
) -> Result<GovernanceDecision, WorkflowError> {
    let abs_path = runtime_paths.governance_decision_path(decision_id);
    let bytes = fs::read(&abs_path).map_err(|e| {
        WorkflowError::Terminal(format!(
            "failed to read governance decision {}: {e}",
            abs_path.display()
        ))
    })?;
    serde_json::from_slice::<GovernanceDecision>(&bytes).map_err(|e| {
        WorkflowError::Terminal(format!(
            "invalid governance decision JSON {}: {e}",
            abs_path.display()
        ))
    })
}

fn auto_signature_allowed_for_gate_type(gate_type: &str) -> bool {
    gate_type != GOV_GATE_TYPE_CLOUD_ESCALATION && gate_type != GOV_GATE_TYPE_POLICY_VIOLATION
}

fn enforce_auto_signature_binding(
    decision: &GovernanceDecision,
    auto_signature: &AutoSignature,
) -> Result<(), WorkflowError> {
    if auto_signature.decision_id != decision.decision_id
        || auto_signature.gate_type != decision.gate_type
        || auto_signature.target_ref != decision.target_ref
    {
        return Err(WorkflowError::Terminal(format!(
            "autosignature binding mismatch: decision_id={} gate_type={} target_ref={}",
            decision.decision_id, decision.gate_type, decision.target_ref
        )));
    }
    Ok(())
}

fn write_auto_signature_artifact(
    runtime_paths: &RuntimeGovernancePaths,
    auto_signature: &AutoSignature,
) -> Result<ArtifactHandle, WorkflowError> {
    fs::create_dir_all(runtime_paths.auto_signatures_dir()).map_err(|e| {
        WorkflowError::Terminal(format!("failed to create auto signatures dir: {e}"))
    })?;

    let abs_path = runtime_paths.auto_signature_path(auto_signature.auto_signature_id.as_str());
    write_json_atomic(runtime_paths.workspace_root(), &abs_path, auto_signature)?;

    runtime_artifact_handle_for_abs_path(
        runtime_paths.workspace_root(),
        &abs_path,
        &format!("auto_signature:{}", auto_signature.auto_signature_id),
    )
}

fn build_gov_automation_event_payload(
    event_type: &str,
    decision_id: &str,
    gate_type: &str,
    target_ref: &str,
    automation_level: AutomationLevel,
    decision: Option<GovernanceDecisionOutcome>,
    confidence: Option<f64>,
    evidence_refs: Option<Vec<String>>,
    wp_id: Option<&str>,
    mt_id: Option<&str>,
    user_id: Option<&str>,
) -> Value {
    let mut payload = json!({
        "type": event_type,
        "decision_id": decision_id,
        "gate_type": gate_type,
        "target_ref": target_ref,
        "automation_level": automation_level.as_str(),
    });

    if let Some(obj) = payload.as_object_mut() {
        if let Some(decision) = decision {
            obj.insert("decision".to_string(), json!(decision.as_str()));
        }
        if let Some(confidence) = confidence {
            obj.insert("confidence".to_string(), json!(confidence));
        }
        if let Some(evidence_refs) = evidence_refs {
            obj.insert("evidence_refs".to_string(), json!(evidence_refs));
        }
        if let Some(wp_id) = wp_id {
            obj.insert("wp_id".to_string(), json!(wp_id));
        }
        if let Some(mt_id) = mt_id {
            obj.insert("mt_id".to_string(), json!(mt_id));
        }
        if let Some(user_id) = user_id {
            obj.insert("user_id".to_string(), json!(user_id));
        }
    }

    payload
}

async fn record_gov_automation_event(
    state: &AppState,
    event_variant: FlightRecorderEventType,
    trace_id: Uuid,
    job_id: Uuid,
    workflow_run_id: Uuid,
    payload: Value,
) -> Result<(), WorkflowError> {
    let event =
        FlightRecorderEvent::new(event_variant, FlightRecorderActor::Agent, trace_id, payload)
            .with_job_id(job_id.to_string())
            .with_workflow_id(workflow_run_id.to_string());
    record_event_required(state, event).await
}

async fn create_gov_decision_and_emit_created(
    state: &AppState,
    runtime_paths: &RuntimeGovernancePaths,
    trace_id: Uuid,
    job_id: Uuid,
    workflow_run_id: Uuid,
    wp_id: &str,
    mt_id: Option<&str>,
    automation_level: AutomationLevel,
    gate_type: &str,
    target_ref: &str,
    outcome: GovernanceDecisionOutcome,
    confidence: f64,
    rationale: &str,
    evidence_refs: Option<Vec<String>>,
    actor_model_id: Option<String>,
    actor_user_id: Option<String>,
) -> Result<(GovernanceDecision, ArtifactHandle), WorkflowError> {
    let decision_id = Uuid::now_v7().to_string();

    let decision = GovernanceDecision {
        schema_version: GOV_DECISION_SCHEMA_VERSION.to_string(),
        decision_id: decision_id.clone(),
        gate_type: gate_type.to_string(),
        target_ref: target_ref.to_string(),
        decision: outcome,
        confidence,
        rationale: rationale.to_string(),
        evidence_refs,
        timestamp: Utc::now().to_rfc3339(),
        actor: GovernanceDecisionActor {
            kind: GovernanceActorKind::Model,
            model_id: actor_model_id,
            user_id: actor_user_id,
        },
    };

    let decision_artifact = write_governance_decision_artifact(runtime_paths, &decision)?;

    let created_payload = build_gov_automation_event_payload(
        "gov_decision_created",
        &decision.decision_id,
        &decision.gate_type,
        &decision.target_ref,
        automation_level,
        Some(decision.decision),
        Some(decision.confidence),
        Some(vec![decision_artifact.canonical_id()]),
        Some(wp_id),
        mt_id,
        None,
    );
    record_gov_automation_event(
        state,
        FlightRecorderEventType::GovDecisionCreated,
        trace_id,
        job_id,
        workflow_run_id,
        created_payload,
    )
    .await?;

    Ok((decision, decision_artifact))
}

async fn create_auto_signature_and_emit_created(
    state: &AppState,
    runtime_paths: &RuntimeGovernancePaths,
    trace_id: Uuid,
    job_id: Uuid,
    workflow_run_id: Uuid,
    wp_id: &str,
    mt_id: Option<&str>,
    automation_level: AutomationLevel,
    decision: &GovernanceDecision,
    actor_model_id: &str,
) -> Result<(AutoSignature, ArtifactHandle), WorkflowError> {
    if !auto_signature_allowed_for_gate_type(decision.gate_type.as_str()) {
        return Err(WorkflowError::Terminal(format!(
            "autosignature forbidden for gate_type: {}",
            decision.gate_type
        )));
    }

    let auto_signature = AutoSignature {
        schema_version: GOV_AUTO_SIGNATURE_SCHEMA_VERSION.to_string(),
        auto_signature_id: Uuid::now_v7().to_string(),
        decision_id: decision.decision_id.clone(),
        gate_type: decision.gate_type.clone(),
        target_ref: decision.target_ref.clone(),
        created_at: Utc::now().to_rfc3339(),
        actor: AutoSignatureActor {
            kind: AutoSignatureActorKind::Model,
            model_id: actor_model_id.to_string(),
        },
    };

    enforce_auto_signature_binding(decision, &auto_signature)?;
    let auto_signature_artifact = write_auto_signature_artifact(runtime_paths, &auto_signature)?;

    let payload = build_gov_automation_event_payload(
        "gov_auto_signature_created",
        &auto_signature.decision_id,
        &auto_signature.gate_type,
        &auto_signature.target_ref,
        automation_level,
        None,
        None,
        Some(vec![auto_signature_artifact.canonical_id()]),
        Some(wp_id),
        mt_id,
        None,
    );
    record_gov_automation_event(
        state,
        FlightRecorderEventType::GovAutoSignatureCreated,
        trace_id,
        job_id,
        workflow_run_id,
        payload,
    )
    .await?;

    Ok((auto_signature, auto_signature_artifact))
}

async fn emit_gov_decision_applied(
    state: &AppState,
    trace_id: Uuid,
    job_id: Uuid,
    workflow_run_id: Uuid,
    wp_id: &str,
    mt_id: Option<&str>,
    automation_level: AutomationLevel,
    decision: &GovernanceDecision,
    evidence_refs: Option<Vec<String>>,
) -> Result<(), WorkflowError> {
    let payload = build_gov_automation_event_payload(
        "gov_decision_applied",
        &decision.decision_id,
        &decision.gate_type,
        &decision.target_ref,
        automation_level,
        Some(decision.decision),
        Some(decision.confidence),
        evidence_refs,
        Some(wp_id),
        mt_id,
        None,
    );
    record_gov_automation_event(
        state,
        FlightRecorderEventType::GovDecisionApplied,
        trace_id,
        job_id,
        workflow_run_id,
        payload,
    )
    .await
}

async fn emit_gov_human_intervention_requested(
    state: &AppState,
    trace_id: Uuid,
    job_id: Uuid,
    workflow_run_id: Uuid,
    wp_id: &str,
    mt_id: Option<&str>,
    automation_level: AutomationLevel,
    decision: &GovernanceDecision,
    evidence_refs: Option<Vec<String>>,
) -> Result<(), WorkflowError> {
    let payload = build_gov_automation_event_payload(
        "gov_human_intervention_requested",
        &decision.decision_id,
        &decision.gate_type,
        &decision.target_ref,
        automation_level,
        Some(decision.decision),
        Some(decision.confidence),
        evidence_refs,
        Some(wp_id),
        mt_id,
        None,
    );
    record_gov_automation_event(
        state,
        FlightRecorderEventType::GovHumanInterventionRequested,
        trace_id,
        job_id,
        workflow_run_id,
        payload,
    )
    .await
}

async fn emit_gov_human_intervention_received(
    state: &AppState,
    trace_id: Uuid,
    job_id: Uuid,
    workflow_run_id: Uuid,
    wp_id: &str,
    mt_id: Option<&str>,
    automation_level: AutomationLevel,
    decision: &GovernanceDecision,
    evidence_refs: Option<Vec<String>>,
) -> Result<(), WorkflowError> {
    let payload = build_gov_automation_event_payload(
        "gov_human_intervention_received",
        &decision.decision_id,
        &decision.gate_type,
        &decision.target_ref,
        automation_level,
        Some(decision.decision),
        Some(decision.confidence),
        evidence_refs,
        Some(wp_id),
        mt_id,
        None,
    );
    record_gov_automation_event(
        state,
        FlightRecorderEventType::GovHumanInterventionReceived,
        trace_id,
        job_id,
        workflow_run_id,
        payload,
    )
    .await
}

fn write_bytes_atomic(root: &Path, abs_path: &Path, bytes: &[u8]) -> Result<(), WorkflowError> {
    static WORKFLOW_ARTIFACT_WRITE_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
        std::sync::OnceLock::new();

    let _guard = WORKFLOW_ARTIFACT_WRITE_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .map_err(|_| WorkflowError::Terminal("artifact write lock poisoned".to_string()))?;

    crate::storage::artifacts::write_file_atomic(root, abs_path, bytes, true)
        .map_err(|e| WorkflowError::Terminal(format!("atomic write failed: {e}")))
}

fn write_json_atomic<T: Serialize>(
    root: &Path,
    abs_path: &Path,
    value: &T,
) -> Result<(), WorkflowError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| WorkflowError::Terminal(format!("json serialize error: {e}")))?;
    write_bytes_atomic(root, abs_path, &bytes)
}

fn write_json_atomic_with_hash<T: Serialize>(
    root: &Path,
    abs_path: &Path,
    value: &T,
) -> Result<String, WorkflowError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| WorkflowError::Terminal(format!("json serialize error: {e}")))?;
    let hash = sha256_hex(&bytes);
    write_bytes_atomic(root, abs_path, &bytes)?;
    Ok(hash)
}

fn build_context_compile_payload_v1(
    request_id: &str,
    job_id: Uuid,
    wp_id: &str,
    mt_id: &str,
    created_at: &str,
    target_model_id: &str,
    context_snapshot_ref: &ArtifactHandle,
    context_snapshot_hash: &str,
    ace_query_plan_ref: &ArtifactHandle,
    ace_retrieval_trace_ref: &ArtifactHandle,
    context_pack_records: &[ContextPackRecord],
    retrieval_warnings: &[String],
) -> Value {
    let context_pack_refs: Vec<Value> = context_pack_records
        .iter()
        .map(|r| {
            json!({
                "pack_id": r.pack_id.to_string(),
                "pack_artifact_ref": r.pack_artifact.canonical_id(),
                "payload_hash": r.payload_hash.clone(),
                "target_source_id": r.target.source_id.to_string(),
                "target_source_hash": r.target.source_hash.clone(),
            })
        })
        .collect();

    let freshness_markers: Vec<String> = retrieval_warnings
        .iter()
        .filter(|w| {
            w.starts_with(STALE_PACK_WARNING_PREFIX)
                || w.starts_with(REGEN_SKIPPED_PREFIX)
                || w.starts_with("context_pack:")
        })
        .cloned()
        .collect();

    json!({
        "schema_version": "1.0",
        "request_id": request_id.to_string(),
        "job_id": job_id.to_string(),
        "wp_id": wp_id,
        "mt_id": mt_id,
        "created_at": created_at,
        "target_model_id": target_model_id,
        "context_snapshot_ref": context_snapshot_ref,
        "context_snapshot_hash": context_snapshot_hash,
        "ace_query_plan_ref": ace_query_plan_ref,
        "ace_retrieval_trace_ref": ace_retrieval_trace_ref,
        "context_packs": context_pack_refs,
        "freshness_markers": freshness_markers,
    })
}

use crate::storage::artifacts::sha256_hex;

fn sha256_hex_str(value: &str) -> String {
    sha256_hex(value.as_bytes())
}

fn deterministic_uuid_for_str(value: &str) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    let digest = hasher.finalize();

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Set UUID variant + version bits (version 4-ish) for well-formed UUID strings.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn estimate_tokens(text: &str) -> u32 {
    // ~4 chars/token heuristic (matches ACE validators usage)
    (text.len().saturating_add(3) / 4) as u32
}

fn truncate_to_token_budget(text: &str, budget_tokens: u32) -> (String, bool) {
    let max_chars = (budget_tokens as usize).saturating_mul(4);
    if text.len() <= max_chars {
        return (text.to_string(), false);
    }
    let truncated: String = text.chars().take(max_chars).collect();
    (truncated, true)
}

#[derive(Debug, Clone, Copy)]
struct ShadowWsRegion {
    start_line: usize,
    end_line: usize,
    score: u32,
    center_line: usize,
}

fn build_mt_context_query_text(mt: &MicroTaskDefinition) -> String {
    let mut query_text = String::new();
    query_text.push_str(mt.scope.trim());
    query_text.push('\n');

    for action in &mt.actions {
        let trimmed = action.trim();
        if trimmed.is_empty() {
            continue;
        }
        query_text.push_str(trimmed);
        query_text.push('\n');
    }

    for criterion in &mt.done {
        let trimmed = criterion.description.trim();
        if trimmed.is_empty() {
            continue;
        }
        query_text.push_str(trimmed);
        query_text.push('\n');
    }

    query_text
}

fn build_mt_context_query_terms(query_text: &str) -> Vec<String> {
    let normalized = crate::ace::normalize_query(query_text);
    let mut terms: Vec<String> = normalized
        .split_ascii_whitespace()
        .filter(|t| t.len() >= 3)
        .map(|t| t.to_string())
        .collect();
    terms.sort();
    terms.dedup();
    if terms.len() > 24 {
        terms.truncate(24);
    }
    terms
}

fn shadow_ws_lexical_regions(
    lines: &[&str],
    query_terms: &[String],
    max_results: usize,
    neighbor_lines: usize,
) -> Vec<ShadowWsRegion> {
    if lines.is_empty() {
        return Vec::new();
    }

    let mut scored_lines: Vec<(u32, usize)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let normalized_line = crate::ace::normalize_query(line);
        let mut score = 0u32;
        for term in query_terms {
            if normalized_line.contains(term) {
                score = score.saturating_add(1);
            }
        }
        if score > 0 {
            scored_lines.push((score, idx));
        }
    }

    let max_results = max_results.max(1);
    scored_lines.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut regions: Vec<ShadowWsRegion> = Vec::new();
    if scored_lines.is_empty() {
        let end_line = (neighbor_lines.saturating_mul(2)).min(lines.len().saturating_sub(1));
        regions.push(ShadowWsRegion {
            start_line: 0,
            end_line,
            score: 0,
            center_line: 0,
        });
    } else {
        for (score, center_line) in scored_lines.into_iter().take(max_results) {
            let start_line = center_line.saturating_sub(neighbor_lines);
            let end_line = center_line
                .saturating_add(neighbor_lines)
                .min(lines.len() - 1);
            regions.push(ShadowWsRegion {
                start_line,
                end_line,
                score,
                center_line,
            });
        }
    }

    regions.sort_by(|a, b| {
        a.start_line
            .cmp(&b.start_line)
            .then_with(|| a.end_line.cmp(&b.end_line))
            .then_with(|| a.center_line.cmp(&b.center_line))
    });

    let mut merged: Vec<ShadowWsRegion> = Vec::new();
    for region in regions {
        match merged.last_mut() {
            Some(last) if region.start_line <= last.end_line.saturating_add(1) => {
                last.end_line = last.end_line.max(region.end_line);
                last.score = last.score.max(region.score);
            }
            _ => merged.push(region),
        }
    }
    merged
}

const CONTEXT_PACK_BUILDER_TOOL_ID: &str = "context_pack_builder_v0.1";
const CONTEXT_PACK_BUILDER_TOOL_VERSION: &str = "0.1";

#[derive(Debug, Clone, Serialize)]
struct ContextPackBuilderConfigV1 {
    chunk_lines: usize,
    max_anchors: usize,
}

fn default_context_pack_builder_config_v1() -> ContextPackBuilderConfigV1 {
    ContextPackBuilderConfigV1 {
        chunk_lines: 60,
        max_anchors: 24,
    }
}

fn context_pack_builder_config_hash_v1(config: &ContextPackBuilderConfigV1) -> String {
    let json = serde_json::to_string(config).unwrap_or_default();
    sha256_hex_str(&json)
}

fn context_pack_store_dir_rel(source_id: Uuid, builder_config_hash: &str) -> PathBuf {
    PathBuf::from("data")
        .join("context_packs")
        .join(source_id.to_string())
        .join(builder_config_hash)
}

fn context_pack_store_record_rel(source_id: Uuid, builder_config_hash: &str) -> PathBuf {
    context_pack_store_dir_rel(source_id, builder_config_hash).join("record.json")
}

fn context_pack_store_payload_rel(source_id: Uuid, builder_config_hash: &str) -> PathBuf {
    context_pack_store_dir_rel(source_id, builder_config_hash).join("payload.json")
}

fn context_pack_anchor_id(
    source_id: Uuid,
    start_line_1: usize,
    end_line_1: usize,
    idx: usize,
) -> String {
    format!("chunk:{source_id}:{start_line_1}-{end_line_1}:{idx}")
}

fn parse_context_pack_anchor_range(anchor_id: &str) -> Option<(usize, usize)> {
    let mut parts = anchor_id.split(':');
    if parts.next()? != "chunk" {
        return None;
    }
    let _source_id = parts.next()?;
    let range = parts.next()?;
    let mut range_parts = range.split('-');
    let start_line_1 = range_parts.next()?.parse::<usize>().ok()?;
    let end_line_1 = range_parts.next()?.parse::<usize>().ok()?;
    if start_line_1 == 0 || end_line_1 == 0 || end_line_1 < start_line_1 {
        return None;
    }
    Some((start_line_1 - 1, end_line_1 - 1))
}

fn build_context_pack_payload_v1_for_source(
    path: &str,
    source_ref: &SourceRef,
    bytes: &[u8],
    config: &ContextPackBuilderConfigV1,
) -> ContextPackPayloadV1 {
    let content = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = content.lines().collect();

    let mut anchors: Vec<ContextPackAnchorV1> = Vec::new();
    if !lines.is_empty() {
        let mut idx = 1usize;
        for start_line in (0..lines.len()).step_by(config.chunk_lines.max(1)) {
            if anchors.len() >= config.max_anchors {
                break;
            }
            let end_line = (start_line + config.chunk_lines.saturating_sub(1)).min(lines.len() - 1);
            anchors.push(ContextPackAnchorV1 {
                anchor_id: context_pack_anchor_id(
                    source_ref.source_id,
                    start_line + 1,
                    end_line + 1,
                    idx,
                ),
                source_ref: source_ref.clone(),
                excerpt_hint: format!("lines {}-{}", start_line + 1, end_line + 1),
            });
            idx = idx.saturating_add(1);
        }
    }

    let scanned_selectors: Vec<String> = anchors.iter().map(|a| a.anchor_id.clone()).collect();
    let synopsis = format!(
        "ContextPack for {path} (source_id={})",
        source_ref.source_id
    );
    let synopsis = synopsis.chars().take(800).collect::<String>();

    ContextPackPayloadV1 {
        synopsis,
        facts: Vec::new(),
        constraints: Vec::new(),
        open_loops: Vec::new(),
        anchors,
        coverage: ContextPackCoverageV1 {
            scanned_selectors,
            skipped_selectors: None,
        },
    }
}

#[derive(Debug, Clone)]
struct ContextPackSelection {
    record: ContextPackRecord,
    source_ref: SourceRef,
    file: MtContextFile,
    spans: Vec<SpanExtraction>,
    match_score: u32,
    warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct ContextPackFallback {
    source_ref: SourceRef,
    pack_id: Option<Uuid>,
    warnings: Vec<String>,
}

enum ContextPackOutcome {
    Selected(ContextPackSelection),
    Fallback(ContextPackFallback),
    Skipped { warning: String },
}

fn retrieve_context_pack_for_source(
    repo_root: &Path,
    path: &str,
    source_ref: SourceRef,
    bytes: &[u8],
    query_terms: &[String],
    max_results: usize,
    allowance_tokens: u32,
    max_span_tokens: u32,
    builder_config: &ContextPackBuilderConfigV1,
    builder_config_hash: &str,
    policy: &ContextPackFreshnessPolicyV1,
) -> Result<ContextPackOutcome, WorkflowError> {
    let record_rel = context_pack_store_record_rel(source_ref.source_id, builder_config_hash);
    let record_abs = repo_root.join(&record_rel);

    let load_record = if record_abs.exists() {
        match fs::read(&record_abs) {
            Ok(raw) => match serde_json::from_slice::<ContextPackRecord>(&raw) {
                Ok(record) => Some(record),
                Err(err) => {
                    return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                        source_ref,
                        pack_id: None,
                        warnings: vec![format!("context_pack:record_parse_failed:{path}:{err}")],
                    }));
                }
            },
            Err(err) => {
                return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                    source_ref,
                    pack_id: None,
                    warnings: vec![format!("context_pack:record_read_failed:{path}:{err}")],
                }));
            }
        }
    } else {
        None
    };

    let mut record = match load_record {
        Some(record) => record,
        None if policy.regen_allowed => {
            let payload_rel =
                context_pack_store_payload_rel(source_ref.source_id, builder_config_hash);
            let mut payload =
                build_context_pack_payload_v1_for_source(path, &source_ref, bytes, builder_config);
            payload.enforce_provenance_binding();

            let payload_abs = repo_root.join(&payload_rel);
            if let Some(parent) = payload_abs.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                        source_ref,
                        pack_id: None,
                        warnings: vec![format!("context_pack:mkdir_failed:{path}:{err}")],
                    }));
                }
            }

            let payload_hash = match write_json_atomic_with_hash(repo_root, &payload_abs, &payload)
            {
                Ok(hash) => hash,
                Err(err) => {
                    return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                        source_ref,
                        pack_id: None,
                        warnings: vec![format!("context_pack:payload_write_failed:{path}:{err}")],
                    }));
                }
            };

            let pack_id = deterministic_uuid_for_str(&format!(
                "context_pack:{}:{}:{}",
                source_ref.source_id, builder_config_hash, payload_hash
            ));

            let record = ContextPackRecord {
                pack_id,
                target: source_ref.clone(),
                pack_artifact: ArtifactHandle::new(pack_id, rel_path_string(&payload_rel)),
                source_hashes: vec![source_ref.source_hash.clone()],
                source_refs: vec![source_ref.clone()],
                created_at: Utc::now(),
                builder: ContextPackBuilder {
                    tool_id: CONTEXT_PACK_BUILDER_TOOL_ID.to_string(),
                    tool_version: CONTEXT_PACK_BUILDER_TOOL_VERSION.to_string(),
                    config_hash: builder_config_hash.to_string(),
                },
                payload_hash,
                version: 1,
            };

            if let Some(parent) = record_abs.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                        source_ref,
                        pack_id: Some(record.pack_id),
                        warnings: vec![format!("context_pack:mkdir_failed:{path}:{err}")],
                    }));
                }
            }
            if let Err(err) = write_json_atomic(repo_root, &record_abs, &record) {
                return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                    source_ref,
                    pack_id: Some(record.pack_id),
                    warnings: vec![format!("context_pack:record_write_failed:{path}:{err}")],
                }));
            }

            record
        }
        None => {
            return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                source_ref,
                pack_id: None,
                warnings: Vec::new(),
            }));
        }
    };

    // Load payload (hash verified)
    let payload_rel = PathBuf::from(&record.pack_artifact.path);
    let payload_abs = repo_root.join(&payload_rel);
    let raw_payload = match fs::read(&payload_abs) {
        Ok(raw) => raw,
        Err(err) => {
            return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                source_ref,
                pack_id: Some(record.pack_id),
                warnings: vec![format!("context_pack:payload_read_failed:{path}:{err}")],
            }));
        }
    };

    let payload_hash = sha256_hex(&raw_payload);
    if payload_hash != record.payload_hash {
        return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
            source_ref,
            pack_id: Some(record.pack_id),
            warnings: vec![format!("context_pack:payload_hash_mismatch:{path}")],
        }));
    }

    let mut payload = match serde_json::from_slice::<ContextPackPayloadV1>(&raw_payload) {
        Ok(payload) => payload,
        Err(err) => {
            return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                source_ref,
                pack_id: Some(record.pack_id),
                warnings: vec![format!("context_pack:payload_parse_failed:{path}:{err}")],
            }));
        }
    };

    // Staleness check (regen or fallback)
    if record.is_stale(&[source_ref.clone()]) {
        if policy.regen_allowed {
            let old_pack_id = record.pack_id;
            let payload_rel =
                context_pack_store_payload_rel(source_ref.source_id, builder_config_hash);
            let mut new_payload =
                build_context_pack_payload_v1_for_source(path, &source_ref, bytes, builder_config);
            new_payload.enforce_provenance_binding();

            let payload_abs = repo_root.join(&payload_rel);
            if let Some(parent) = payload_abs.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    let mut warnings: Vec<String> =
                        vec![format!("{}{}", STALE_PACK_WARNING_PREFIX, old_pack_id)];
                    if policy.regen_required {
                        warnings.push(format!("{}{}", REGEN_SKIPPED_PREFIX, old_pack_id));
                    }
                    warnings.push(format!("context_pack:mkdir_failed:{path}:{err}"));
                    return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                        source_ref,
                        pack_id: Some(old_pack_id),
                        warnings,
                    }));
                }
            }

            let new_payload_hash =
                match write_json_atomic_with_hash(repo_root, &payload_abs, &new_payload) {
                    Ok(hash) => hash,
                    Err(err) => {
                        let mut warnings: Vec<String> =
                            vec![format!("{}{}", STALE_PACK_WARNING_PREFIX, old_pack_id)];
                        if policy.regen_required {
                            warnings.push(format!("{}{}", REGEN_SKIPPED_PREFIX, old_pack_id));
                        }
                        warnings.push(format!("context_pack:payload_write_failed:{path}:{err}"));
                        return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                            source_ref,
                            pack_id: Some(old_pack_id),
                            warnings,
                        }));
                    }
                };

            let new_pack_id = deterministic_uuid_for_str(&format!(
                "context_pack:{}:{}:{}",
                source_ref.source_id, builder_config_hash, new_payload_hash
            ));

            record = ContextPackRecord {
                pack_id: new_pack_id,
                target: source_ref.clone(),
                pack_artifact: ArtifactHandle::new(new_pack_id, rel_path_string(&payload_rel)),
                source_hashes: vec![source_ref.source_hash.clone()],
                source_refs: vec![source_ref.clone()],
                created_at: Utc::now(),
                builder: ContextPackBuilder {
                    tool_id: CONTEXT_PACK_BUILDER_TOOL_ID.to_string(),
                    tool_version: CONTEXT_PACK_BUILDER_TOOL_VERSION.to_string(),
                    config_hash: builder_config_hash.to_string(),
                },
                payload_hash: new_payload_hash,
                version: 1,
            };
            if let Some(parent) = record_abs.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    let mut warnings: Vec<String> =
                        vec![format!("{}{}", STALE_PACK_WARNING_PREFIX, old_pack_id)];
                    if policy.regen_required {
                        warnings.push(format!("{}{}", REGEN_SKIPPED_PREFIX, old_pack_id));
                    }
                    warnings.push(format!("context_pack:mkdir_failed:{path}:{err}"));
                    return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                        source_ref,
                        pack_id: Some(old_pack_id),
                        warnings,
                    }));
                }
            }
            if let Err(err) = write_json_atomic(repo_root, &record_abs, &record) {
                let mut warnings: Vec<String> =
                    vec![format!("{}{}", STALE_PACK_WARNING_PREFIX, old_pack_id)];
                if policy.regen_required {
                    warnings.push(format!("{}{}", REGEN_SKIPPED_PREFIX, old_pack_id));
                }
                warnings.push(format!("context_pack:record_write_failed:{path}:{err}"));
                return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                    source_ref,
                    pack_id: Some(old_pack_id),
                    warnings,
                }));
            }

            payload = new_payload;
            // Note: we do not emit stale_pack marker when regeneration succeeds.
            // Caller may choose to record a regeneration marker if desired.
        } else {
            let mut warnings: Vec<String> =
                vec![format!("{}{}", STALE_PACK_WARNING_PREFIX, record.pack_id)];
            if policy.regen_required {
                warnings.push(format!("{}{}", REGEN_SKIPPED_PREFIX, record.pack_id));
            }
            return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
                source_ref,
                pack_id: Some(record.pack_id),
                warnings,
            }));
        }
    }

    payload.enforce_provenance_binding();

    let content = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Ok(ContextPackOutcome::Skipped {
            warning: format!("empty_file:{path}"),
        });
    }

    let mut scored: Vec<(u32, usize, usize, String)> = Vec::new();
    for anchor in &payload.anchors {
        if let Some((start, end)) = parse_context_pack_anchor_range(&anchor.anchor_id) {
            let end = end.min(lines.len().saturating_sub(1));
            let start = start.min(end);
            let mut score = 0u32;
            for line in &lines[start..=end] {
                let normalized = crate::ace::normalize_query(line);
                for term in query_terms {
                    if normalized.contains(term) {
                        score = score.saturating_add(1);
                    }
                }
            }
            scored.push((score, start, end, anchor.anchor_id.clone()));
        }
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });

    if scored.is_empty() {
        return Ok(ContextPackOutcome::Fallback(ContextPackFallback {
            source_ref,
            pack_id: Some(record.pack_id),
            warnings: vec![format!("context_pack:no_anchors:{path}")],
        }));
    }

    let mut warnings: Vec<String> = Vec::new();
    if scored[0].0 == 0 {
        warnings.push(format!("context_pack:no_match:{path}"));
    }

    let mut line_offsets: Vec<u32> = Vec::with_capacity(lines.len() + 1);
    let mut acc = 0u32;
    for line in &lines {
        line_offsets.push(acc);
        acc = acc.saturating_add(line.chars().count() as u32);
        acc = acc.saturating_add(1);
    }
    line_offsets.push(acc);

    let mut spans: Vec<SpanExtraction> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let mut tokens_used = 0u32;
    let mut match_score = 0u32;
    let mut truncated_any = false;

    for (idx, (score, start_line, end_line, anchor_id)) in
        scored.into_iter().take(max_results).enumerate()
    {
        if tokens_used >= allowance_tokens {
            break;
        }
        let remaining = allowance_tokens.saturating_sub(tokens_used);
        if remaining == 0 {
            break;
        }

        let per_span_budget = remaining.min(max_span_tokens).max(1);
        let raw_chunk = lines[start_line..=end_line].join("\n");
        let (chunk, truncated) = truncate_to_token_budget(&raw_chunk, per_span_budget);
        let chunk_tokens = estimate_tokens(&chunk);
        if chunk_tokens == 0 {
            continue;
        }

        tokens_used = tokens_used.saturating_add(chunk_tokens);
        match_score = match_score.saturating_add(score);
        truncated_any |= truncated;
        if truncated {
            warnings.push(format!(
                "context_pack:truncated:{}:{}-{}",
                path,
                start_line + 1,
                end_line + 1
            ));
        }

        let selector = format!("context_pack:{}:{}", anchor_id, idx + 1);
        let start = line_offsets.get(start_line).copied().unwrap_or_default();
        let end = line_offsets
            .get(end_line.saturating_add(1))
            .copied()
            .unwrap_or(acc);

        spans.push(SpanExtraction {
            source_ref: source_ref.clone(),
            selector,
            start,
            end,
            token_estimate: chunk_tokens,
        });

        parts.push(format!(
            "/* pack chunk {} lines {}-{} */\n{}",
            idx + 1,
            start_line + 1,
            end_line + 1,
            chunk
        ));
    }

    let snippet = parts.join("\n\n");
    let file = MtContextFile {
        path: path.to_string(),
        source_id: source_ref.source_id,
        source_hash: source_ref.source_hash.clone(),
        token_estimate: tokens_used,
        truncated: truncated_any,
        content: snippet,
    };

    Ok(ContextPackOutcome::Selected(ContextPackSelection {
        record,
        source_ref,
        file,
        spans,
        match_score,
        warnings,
    }))
}

enum ShadowWsLexicalOutcome {
    Selected(ShadowWsLexicalSelection),
    Skipped { warning: String },
}

struct ShadowWsLexicalSelection {
    source_ref: SourceRef,
    file: MtContextFile,
    spans: Vec<SpanExtraction>,
    match_score: u32,
    warnings: Vec<String>,
}

fn retrieve_shadow_ws_lexical_for_file(
    path: &str,
    source_ref: SourceRef,
    bytes: &[u8],
    query_terms: &[String],
    max_results: usize,
    neighbor_lines: usize,
    allowance_tokens: u32,
    max_span_tokens: u32,
) -> Result<ShadowWsLexicalOutcome, WorkflowError> {
    let content = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Ok(ShadowWsLexicalOutcome::Skipped {
            warning: format!("empty_file:{path}"),
        });
    }

    let regions = shadow_ws_lexical_regions(&lines, query_terms, max_results, neighbor_lines);
    if regions.is_empty() {
        return Ok(ShadowWsLexicalOutcome::Skipped {
            warning: format!("shadow_ws_lexical:no_regions:{path}"),
        });
    }

    let mut line_offsets: Vec<u32> = Vec::with_capacity(lines.len() + 1);
    let mut acc = 0u32;
    for line in &lines {
        line_offsets.push(acc);
        acc = acc.saturating_add(line.chars().count() as u32);
        acc = acc.saturating_add(1);
    }
    line_offsets.push(acc);

    let mut warnings: Vec<String> = Vec::new();
    if regions.len() == 1 && regions[0].score == 0 {
        warnings.push(format!("shadow_ws_lexical:no_match:{path}"));
    }

    let mut spans: Vec<SpanExtraction> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let mut tokens_used = 0u32;
    let mut match_score = 0u32;
    let mut truncated_any = false;

    for (idx, region) in regions.iter().enumerate() {
        if tokens_used >= allowance_tokens {
            break;
        }

        let remaining = allowance_tokens.saturating_sub(tokens_used);
        if remaining == 0 {
            break;
        }

        let per_span_budget = remaining.min(max_span_tokens).max(1);
        let raw_chunk = lines[region.start_line..=region.end_line].join("\n");
        let (chunk, truncated) = truncate_to_token_budget(&raw_chunk, per_span_budget);
        let chunk_tokens = estimate_tokens(&chunk);
        if chunk_tokens == 0 {
            continue;
        }

        tokens_used = tokens_used.saturating_add(chunk_tokens);
        match_score = match_score.saturating_add(region.score);
        truncated_any |= truncated;
        if truncated {
            warnings.push(format!(
                "shadow_ws_lexical:truncated:{}:{}-{}",
                path,
                region.start_line + 1,
                region.end_line + 1
            ));
        }

        let selector = format!(
            "shadow_ws_lexical:{}:{}-{}:{}",
            path,
            region.start_line + 1,
            region.end_line + 1,
            idx + 1
        );

        let start = line_offsets
            .get(region.start_line)
            .copied()
            .unwrap_or_default();
        let end = line_offsets
            .get(region.end_line.saturating_add(1))
            .copied()
            .unwrap_or(acc);

        spans.push(SpanExtraction {
            source_ref: source_ref.clone(),
            selector,
            start,
            end,
            token_estimate: chunk_tokens,
        });

        parts.push(format!(
            "/* chunk {} lines {}-{} */\n{}",
            idx + 1,
            region.start_line + 1,
            region.end_line + 1,
            chunk
        ));
    }

    let snippet = parts.join("\n\n");
    let file = MtContextFile {
        path: path.to_string(),
        source_id: source_ref.source_id,
        source_hash: source_ref.source_hash.clone(),
        token_estimate: tokens_used,
        truncated: truncated_any,
        content: snippet,
    };

    Ok(ShadowWsLexicalOutcome::Selected(ShadowWsLexicalSelection {
        source_ref,
        file,
        spans,
        match_score,
        warnings,
    }))
}

fn idempotency_key(
    mt_id: &str,
    iteration: u32,
    model_id: &str,
    lora_id: Option<&str>,
    prompt_hash: &str,
) -> String {
    let key = format!(
        "mt_id={mt_id}\niteration={iteration}\nmodel_id={model_id}\nlora_id={}\nprompt_hash={prompt_hash}\n",
        lora_id.unwrap_or("")
    );
    sha256_hex_str(&key)
}

fn extract_tag_block(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].trim().to_string())
}

fn parse_completion_signal(response: &str) -> CompletionSignal {
    let mt_complete = extract_tag_block(response, "mt_complete");
    let blocked = extract_tag_block(response, "blocked");

    let evidence = mt_complete
        .as_deref()
        .and_then(|block| parse_completion_evidence(block));
    let blocked_reason = blocked.as_ref().and_then(|block| {
        block
            .lines()
            .map(str::trim)
            .find_map(|line| line.strip_prefix("REASON:"))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    });

    CompletionSignal {
        claimed_complete: mt_complete.is_some(),
        evidence,
        blocked: blocked.is_some(),
        blocked_reason: blocked_reason.or_else(|| blocked.clone().filter(|s| !s.trim().is_empty())),
        raw_block: mt_complete.or(blocked),
    }
}

fn parse_completion_evidence(raw_block: &str) -> Option<Vec<CompletionEvidence>> {
    fn split_once_any<'a>(s: &'a str, delims: &[&str]) -> Option<(&'a str, &'a str)> {
        for delim in delims {
            if let Some((left, right)) = s.split_once(delim) {
                return Some((left, right));
            }
        }
        None
    }

    let mut evidence = Vec::new();
    for line in raw_block.lines() {
        let line = line.trim();
        if !line.starts_with('-') {
            continue;
        }
        let rest = line.trim_start_matches('-').trim();
        if rest.is_empty() {
            continue;
        }

        let (criterion, after_criterion) = if rest.starts_with('"') {
            let remainder = &rest[1..];
            let end_quote = remainder.find('"')?;
            let crit = &remainder[..end_quote];
            let after = remainder[end_quote + 1..].trim();
            (crit.trim(), after)
        } else {
            let (crit, after) = split_once_any(rest, &["→", "->", "=>"])?;
            (crit.trim(), after.trim())
        };

        let (_maybe_label, loc) =
            split_once_any(after_criterion, &["→", "->", "=>"]).unwrap_or(("", after_criterion));
        let loc = loc.trim();
        if criterion.is_empty() || loc.is_empty() {
            continue;
        }

        evidence.push(CompletionEvidence {
            criterion: criterion.to_string(),
            evidence_location: loc.to_string(),
        });
    }

    if evidence.is_empty() {
        None
    } else {
        Some(evidence)
    }
}

fn parse_first_shell_token(command: &str) -> Option<String> {
    let mut iter = command.trim_start().chars().peekable();
    let Some(_) = iter.peek() else {
        return None;
    };

    let mut token = String::new();
    let mut in_single = false;
    let mut in_double = false;

    while let Some(ch) = iter.next() {
        if !in_single && !in_double && ch.is_whitespace() {
            break;
        }

        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
            }
            '"' if !in_single => {
                in_double = !in_double;
            }
            '\\' if in_double => {
                if let Some(next) = iter.next() {
                    token.push(next);
                }
            }
            _ => token.push(ch),
        }
    }

    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn proc_exec_capability_for_command(command: &str) -> String {
    let Some(first) = parse_first_shell_token(command) else {
        return "proc.exec".to_string();
    };
    if first.is_empty() {
        return "proc.exec".to_string();
    }
    let tool = first
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(first.as_str())
        .trim_end_matches(".exe");
    format!("proc.exec:{tool}")
}

fn previous_output_summary_for_mt(
    repo_root: &Path,
    run_ledger: &RunLedger,
    mt_id: &str,
    budget_tokens: u32,
) -> Option<String> {
    let prefix = format!("{mt_id}_");
    let step = run_ledger.steps.iter().rev().find(|s| {
        s.step_id.starts_with(&prefix)
            && matches!(s.status, LedgerStepStatus::Completed)
            && s.output_artifact_ref.is_some()
    })?;
    let output_artifact_ref = step.output_artifact_ref.as_ref()?;

    let output_abs = repo_root.join(PathBuf::from(&output_artifact_ref.path));
    let raw = fs::read_to_string(output_abs).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;

    let output_snapshot_path = val
        .get("output_snapshot_ref")
        .and_then(|v| v.get("path"))
        .and_then(|v| v.as_str())?;
    let response_abs = repo_root.join(PathBuf::from(output_snapshot_path));
    let response_text = fs::read_to_string(response_abs).ok()?;

    let (summary, _truncated) = truncate_to_token_budget(&response_text, budget_tokens);
    Some(summary)
}

fn generate_mt_definitions_from_scope(scope: &WorkPacketScope) -> Vec<MicroTaskDefinition> {
    let mut read = scope.in_scope_paths.clone();
    read.truncate(10);
    let mut modify = scope.in_scope_paths.clone();
    modify.truncate(5);

    let mut verify: Vec<VerificationSpec> = scope
        .test_plan
        .iter()
        .filter(|s| !s.trim().is_empty())
        .take(3)
        .map(|cmd| VerificationSpec {
            command: cmd.trim().to_string(),
            expect: VerifyExpect::Exit0,
            pattern: None,
            timeout_ms: 180_000,
            blocking: true,
        })
        .collect();
    if verify.is_empty() {
        verify.push(VerificationSpec {
            command: "cargo check --manifest-path src/backend/handshake_core/Cargo.toml".to_string(),
            expect: VerifyExpect::Exit0,
            pattern: None,
            timeout_ms: 300_000,
            blocking: true,
        });
    }

    let mut done: Vec<DoneCriterion> = Vec::new();
    done.push(DoneCriterion {
        description: "All validation commands succeed".to_string(),
        verification: DoneVerification::Automated,
        verify_ref: Some(0),
    });
    for item in scope
        .done_means
        .iter()
        .filter(|s| !s.trim().is_empty())
        .take(7)
    {
        done.push(DoneCriterion {
            description: item.trim().chars().take(200).collect(),
            verification: DoneVerification::EvidenceRequired,
            verify_ref: None,
        });
    }
    if done.is_empty() {
        done.push(DoneCriterion {
            description: "Work Packet requirements are satisfied".to_string(),
            verification: DoneVerification::EvidenceRequired,
            verify_ref: None,
        });
    }

    let mut actions: Vec<String> = vec![
        scope.description.trim().chars().take(200).collect(),
        "Implement required changes within scope".to_string(),
        "Run validation and collect evidence".to_string(),
    ];
    actions.retain(|s| !s.trim().is_empty());

    let task_tags = vec!["rust".to_string(), "handshake".to_string()];

    vec![MicroTaskDefinition {
        mt_id: "MT-001".to_string(),
        name: "Execute Work Packet".to_string(),
        scope: scope.description.trim().chars().take(500).collect(),
        files: FileAccessSpec {
            read,
            modify,
            create: Vec::new(),
        },
        actions,
        verify,
        done,
        depends_on: Vec::new(),
        token_budget: 2048,
        task_tags,
        risk_level: RiskLevel::High,
        notes: None,
    }]
}

fn validate_mt_definitions(
    defs: &[MicroTaskDefinition],
    scope: &WorkPacketScope,
    model_max_context_tokens: u32,
) -> MtValidationReport {
    let mut report = MtValidationReport::default();

    let mut ids = std::collections::HashSet::new();
    for mt in defs {
        // MT-VAL-001/002
        if !ids.insert(mt.mt_id.clone()) {
            report
                .errors
                .push(format!("MT-VAL-001 duplicate mt_id: {}", mt.mt_id));
        }
        let ok_pattern = mt.mt_id.len() == 6
            && mt.mt_id.starts_with("MT-")
            && mt.mt_id[3..].chars().all(|c| c.is_ascii_digit());
        if !ok_pattern {
            report
                .errors
                .push(format!("MT-VAL-002 invalid mt_id format: {}", mt.mt_id));
        }

        // Schema constraints
        if mt.name.trim().is_empty() || mt.name.len() > 100 {
            report
                .errors
                .push(format!("schema violation: name length for {}", mt.mt_id));
        }
        if mt.scope.trim().is_empty() || mt.scope.len() > 500 {
            report
                .errors
                .push(format!("schema violation: scope length for {}", mt.mt_id));
        }
        if mt.actions.is_empty() || mt.actions.len() > 10 {
            report
                .errors
                .push(format!("schema violation: actions count for {}", mt.mt_id));
        }
        if mt
            .actions
            .iter()
            .any(|a| a.trim().is_empty() || a.len() > 200)
        {
            report.errors.push(format!(
                "schema violation: actions item length for {}",
                mt.mt_id
            ));
        }
        if mt.verify.is_empty() || mt.verify.len() > 5 {
            report
                .errors
                .push(format!("schema violation: verify count for {}", mt.mt_id));
        }
        if mt.done.is_empty() || mt.done.len() > 8 {
            report
                .errors
                .push(format!("schema violation: done count for {}", mt.mt_id));
        }
        if mt.files.read.len() > 10 || mt.files.modify.len() > 5 || mt.files.create.len() > 3 {
            report
                .errors
                .push(format!("schema violation: files.* limits for {}", mt.mt_id));
        }
        if mt.token_budget < 512 || mt.token_budget > 8192 {
            report.errors.push(format!(
                "schema violation: token_budget range for {}",
                mt.mt_id
            ));
        }

        // MT-VAL-003
        for dep in &mt.depends_on {
            if !defs.iter().any(|d| d.mt_id == *dep) {
                report.errors.push(format!(
                    "MT-VAL-003 depends_on unresolved: {} -> {}",
                    mt.mt_id, dep
                ));
            }
        }

        // MT-VAL-005
        for path in mt.files.modify.iter().chain(mt.files.create.iter()) {
            if !scope.in_scope_paths.iter().any(|p| p == path) {
                report.errors.push(format!(
                    "MT-VAL-005 path out of scope: {} -> {}",
                    mt.mt_id, path
                ));
            }
        }

        // MT-VAL-006
        let max_allowed = model_max_context_tokens.saturating_sub(512);
        if mt.token_budget > max_allowed {
            report.errors.push(format!(
                "MT-VAL-006 token_budget {} exceeds max_allowed {} for {}",
                mt.token_budget, max_allowed, mt.mt_id
            ));
        }

        // MT-VAL-007
        if !mt.verify.iter().any(|v| v.blocking) {
            report
                .warnings
                .push(format!("MT-VAL-007 no blocking verify for {}", mt.mt_id));
        }

        // MT-VAL-008
        for (idx, criterion) in mt.done.iter().enumerate() {
            if matches!(criterion.verification, DoneVerification::Automated) {
                let ok = criterion
                    .verify_ref
                    .and_then(|v| mt.verify.get(v))
                    .is_some();
                if !ok {
                    report.warnings.push(format!(
                        "MT-VAL-008 done[{idx}] missing verify_ref for {}",
                        mt.mt_id
                    ));
                }
            }
        }
    }

    // MT-VAL-004 (acyclic)
    let mut visiting = std::collections::HashSet::new();
    let mut visited = std::collections::HashSet::new();
    let mut stack = Vec::new();
    fn dfs(
        mt_id: &str,
        defs: &[MicroTaskDefinition],
        visiting: &mut std::collections::HashSet<String>,
        visited: &mut std::collections::HashSet<String>,
        stack: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        if visited.contains(mt_id) {
            return None;
        }
        if visiting.contains(mt_id) {
            let start = stack.iter().position(|s| s == mt_id).unwrap_or(0);
            return Some(stack[start..].to_vec());
        }
        visiting.insert(mt_id.to_string());
        stack.push(mt_id.to_string());
        if let Some(mt) = defs.iter().find(|d| d.mt_id == mt_id) {
            for dep in &mt.depends_on {
                if let Some(cycle) = dfs(dep, defs, visiting, visited, stack) {
                    return Some(cycle);
                }
            }
        }
        stack.pop();
        visiting.remove(mt_id);
        visited.insert(mt_id.to_string());
        None
    }

    for mt in defs {
        if let Some(cycle) = dfs(&mt.mt_id, defs, &mut visiting, &mut visited, &mut stack) {
            report.errors.push(format!(
                "MT-VAL-004 dependency cycle: {}",
                cycle.join(" -> ")
            ));
            break;
        }
    }

    report
}

fn compute_execution_waves(
    defs: &[MicroTaskDefinition],
) -> Result<Vec<Vec<String>>, WorkflowError> {
    let mut indegree: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut edges: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();

    for mt in defs {
        indegree.entry(mt.mt_id.clone()).or_insert(0);
        for dep in &mt.depends_on {
            edges.entry(dep.clone()).or_default().push(mt.mt_id.clone());
            *indegree.entry(mt.mt_id.clone()).or_insert(0) += 1;
        }
    }

    let mut waves: Vec<Vec<String>> = Vec::new();
    let mut remaining = indegree.clone();
    loop {
        let mut ready: Vec<String> = remaining
            .iter()
            .filter_map(|(k, v)| if *v == 0 { Some(k.clone()) } else { None })
            .collect();
        if ready.is_empty() {
            break;
        }
        ready.sort();
        for mt_id in &ready {
            remaining.remove(mt_id);
            if let Some(nexts) = edges.get(mt_id) {
                for nxt in nexts {
                    if let Some(v) = remaining.get_mut(nxt) {
                        *v = v.saturating_sub(1);
                    }
                }
            }
        }
        waves.push(ready);
    }

    if !remaining.is_empty() {
        return Err(WorkflowError::Terminal(
            "MT-VAL-004 dependency graph has a cycle".to_string(),
        ));
    }

    Ok(waves)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VerifySpecResult {
    pub spec_index: u32,
    pub command: String,
    pub expected: String,
    pub actual_exit_code: i64,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_ref: Option<ArtifactHandle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_ref: Option<ArtifactHandle>,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ValidationResult {
    pub passed: bool,
    pub spec_results: Vec<VerifySpecResult>,
    pub evidence_artifact_ref: ArtifactHandle,
    pub started_at: String,
    pub completed_at: String,
    pub total_duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ValidationEvidenceArtifact {
    pub schema_version: String,
    pub evidence: Vec<ArtifactHandle>,
}

pub const CALENDAR_SYNC_PROTOCOL_ID: &str = "calendar_sync";
const CALENDAR_SYNC_ENGINE_ID: &str = "calendar_sync";
const CALENDAR_SYNC_OPERATION: &str = "calendar_sync.run";
const CALENDAR_SYNC_READ_CAPABILITY: &str = "calendar.sync.read";
const CALENDAR_SYNC_WRITE_CAPABILITY: &str = "calendar.sync.write";

fn is_calendar_sync_job(job: &AiJob) -> bool {
    matches!(job.job_kind, JobKind::WorkflowRun) && job.protocol_id == CALENDAR_SYNC_PROTOCOL_ID
}

fn calendar_sync_denied_output(job: &AiJob, workflow_run_id: Option<Uuid>, reason: &str) -> Value {
    json!({
        "schema_version": "hsk.calendar_sync_result@v1",
        "engine_id": CALENDAR_SYNC_ENGINE_ID,
        "operation": CALENDAR_SYNC_OPERATION,
        "status": "denied",
        "job_id": job.job_id.to_string(),
        "workflow_run_id": workflow_run_id.map(|id| id.to_string()),
        "capability_profile_id": job.capability_profile_id.as_str(),
        "provider_safe_evidence": {
            "remote_write_attempted": false,
            "credentials_ref_emitted": false,
            "provider_payload_redacted": true
        },
        "error": {
            "code": "CALENDAR_SYNC_CAPABILITY_DENIED",
            "message": reason
        }
    })
}

fn calendar_event_upsert_from_sync_event(
    workspace_id: &str,
    source_id: &str,
    event: CalendarSyncEventUpsert,
) -> CalendarEventUpsert {
    CalendarEventUpsert {
        id: event.id.unwrap_or_else(|| Uuid::now_v7().to_string()),
        workspace_id: workspace_id.to_string(),
        source_id: source_id.to_string(),
        external_id: event.external_id,
        external_etag: event.external_etag,
        title: event.title,
        description: event.description,
        location: event.location,
        start_ts_utc: event.start_ts_utc,
        end_ts_utc: event.end_ts_utc,
        start_local: event.start_local,
        end_local: event.end_local,
        tzid: event.tzid,
        all_day: event.all_day,
        start_date: event.start_date,
        end_date_exclusive: event.end_date_exclusive,
        was_floating: event.was_floating,
        normalization_note: event.normalization_note,
        status: event.status,
        visibility: event.visibility,
        export_mode: event.export_mode,
        rrule: event.rrule,
        rdate: event.rdate,
        exdate: event.exdate,
        is_recurring: event.is_recurring,
        series_id: event.series_id,
        instance_key: event.instance_key,
        is_override: event.is_override,
        source_last_seen_at: event.source_last_seen_at.or_else(|| Some(Utc::now())),
        attendees: event.attendees,
        links: event.links,
        provider_payload: event.provider_payload,
    }
}

struct CalendarSyncAdapterOutcome {
    status: EngineStatus,
    output: Value,
    errors: Vec<EngineError>,
}

struct CalendarSyncEngineAdapter {
    state: AppState,
}

impl CalendarSyncEngineAdapter {
    fn new(state: AppState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl EngineAdapter for CalendarSyncEngineAdapter {
    async fn invoke(&self, op: &PlannedOperation) -> Result<EngineResult, MexAdapterError> {
        if op.engine_id != CALENDAR_SYNC_ENGINE_ID {
            return Err(MexAdapterError::Engine(format!(
                "unsupported engine_id for calendar sync adapter: {}",
                op.engine_id
            )));
        }
        if op.operation != CALENDAR_SYNC_OPERATION {
            return Err(MexAdapterError::Engine(format!(
                "unsupported operation for calendar sync adapter: {}",
                op.operation
            )));
        }

        let started_at = Utc::now();
        let input: CalendarSyncInput = serde_json::from_value(op.params.clone())
            .map_err(|e| MexAdapterError::Engine(format!("invalid calendar sync input: {e}")))?;
        let outcome = apply_calendar_sync(&self.state, op, input).await?;
        let ended_at = Utc::now();
        let output_handle =
            ArtifactHandle::new(op.op_id, format!("calendar_sync_result/{}.json", op.op_id));
        let provenance = ProvenanceRecord {
            engine_id: op.engine_id.clone(),
            engine_version: Some("0.1.0".to_string()),
            implementation: Some("workflow.run_calendar_sync_job".to_string()),
            determinism: op.determinism,
            config_hash: None,
            inputs: op.inputs.clone(),
            outputs: vec![output_handle.clone()],
            capabilities_granted: op.capabilities_requested.clone(),
            environment: Some(json!({
                "calendar_sync_result": outcome.output,
                "provider_safe": true
            })),
        };

        Ok(EngineResult {
            op_id: op.op_id,
            status: outcome.status,
            started_at,
            ended_at,
            outputs: vec![output_handle.clone()],
            evidence: vec![output_handle],
            provenance,
            errors: outcome.errors,
            logs_ref: None,
        })
    }
}

async fn apply_calendar_sync(
    state: &AppState,
    op: &PlannedOperation,
    input: CalendarSyncInput,
) -> Result<CalendarSyncAdapterOutcome, MexAdapterError> {
    let now = Utc::now();
    let source = state
        .storage
        .get_calendar_source(&input.workspace_id, &input.source_id)
        .await
        .map_err(|e| MexAdapterError::Engine(e.to_string()))?
        .ok_or_else(|| MexAdapterError::Engine("calendar source not found".to_string()))?;
    let read_only_source = source.write_policy == CalendarSourceWritePolicy::ReadOnlyImport;
    let mutation_count = input.mutations.len();

    if mutation_count > 0 && read_only_source {
        let output = json!({
            "schema_version": "hsk.calendar_sync_result@v1",
            "engine_id": CALENDAR_SYNC_ENGINE_ID,
            "operation": CALENDAR_SYNC_OPERATION,
            "status": "denied",
            "workspace_id": input.workspace_id,
            "source_id": input.source_id,
            "write_policy": source.write_policy.as_str(),
            "provider_safe_evidence": {
                "remote_write_attempted": false,
                "credentials_ref_emitted": false,
                "provider_payload_redacted": true
            },
            "error": {
                "code": "CALENDAR_SYNC_READ_ONLY_SOURCE",
                "message": "calendar mutations are denied for read_only_import sources"
            }
        });
        return Ok(CalendarSyncAdapterOutcome {
            status: EngineStatus::Denied,
            output,
            errors: vec![EngineError {
                code: "CALENDAR_SYNC_READ_ONLY_SOURCE".to_string(),
                message: "calendar mutations are denied for read_only_import sources".to_string(),
                details_ref: None,
            }],
        });
    }

    if mutation_count > 0 {
        let profile_id = op.capability_profile_id.as_deref().unwrap_or_default();
        let can_write = state
            .capability_registry
            .profile_can(profile_id, CALENDAR_SYNC_WRITE_CAPABILITY)
            .map_err(|e| MexAdapterError::Engine(e.to_string()))?;
        if !can_write {
            let output = json!({
                "schema_version": "hsk.calendar_sync_result@v1",
                "engine_id": CALENDAR_SYNC_ENGINE_ID,
                "operation": CALENDAR_SYNC_OPERATION,
                "status": "denied",
                "workspace_id": input.workspace_id,
                "source_id": input.source_id,
                "capability_profile_id": profile_id,
                "provider_safe_evidence": {
                    "remote_write_attempted": false,
                    "credentials_ref_emitted": false,
                    "provider_payload_redacted": true
                },
                "error": {
                    "code": "CALENDAR_SYNC_WRITE_CAPABILITY_DENIED",
                    "message": "calendar.sync.write is required for calendar mutations"
                }
            });
            return Ok(CalendarSyncAdapterOutcome {
                status: EngineStatus::Denied,
                output,
                errors: vec![EngineError {
                    code: "CALENDAR_SYNC_WRITE_CAPABILITY_DENIED".to_string(),
                    message: "calendar.sync.write is required for calendar mutations".to_string(),
                    details_ref: None,
                }],
            });
        }
    }

    let workflow_id = op
        .params
        .get("workflow_run_id")
        .and_then(|v| v.as_str())
        .and_then(|value| Uuid::parse_str(value).ok())
        .unwrap_or(op.op_id);
    let ctx = WriteContext::ai(
        Some("calendar_sync".to_string()),
        Some(op.op_id),
        Some(workflow_id),
    );
    let mut provider_events_upserted = 0usize;
    for provider_event in input.provider_events {
        let provider_event = normalize_calendar_sync_event(provider_event, &source.default_tzid)
            .map_err(|e| MexAdapterError::Engine(e.to_string()))?;
        let upsert = calendar_event_upsert_from_sync_event(
            &input.workspace_id,
            &input.source_id,
            provider_event,
        );
        let stored_event = state
            .storage
            .upsert_calendar_event(&ctx, upsert)
            .await
            .map_err(|e| MexAdapterError::Engine(e.to_string()))?;
        record_calendar_mutation_span(state, op, workflow_id, &stored_event).await?;
        provider_events_upserted += 1;
    }

    let mut mutations_applied = 0usize;
    for mutation in input.mutations {
        match mutation.action {
            CalendarMutationAction::UpsertEvent => {
                let event = mutation.event.ok_or_else(|| {
                    MexAdapterError::Engine("calendar mutation upsert_event requires event".into())
                })?;
                let event = normalize_calendar_sync_event(event, &source.default_tzid)
                    .map_err(|e| MexAdapterError::Engine(e.to_string()))?;
                let upsert = calendar_event_upsert_from_sync_event(
                    &input.workspace_id,
                    &input.source_id,
                    event,
                );
                let stored_event = state
                    .storage
                    .upsert_calendar_event(&ctx, upsert)
                    .await
                    .map_err(|e| MexAdapterError::Engine(e.to_string()))?;
                record_calendar_mutation_span(state, op, workflow_id, &stored_event).await?;
                mutations_applied += 1;
            }
            CalendarMutationAction::DeleteSourceData => {
                return Err(MexAdapterError::Engine(
                    "calendar mutation delete_source_data is not supported by calendar_sync".into(),
                ));
            }
        }
    }

    let last_rev = source.sync_state.last_local_applied_rev.unwrap_or(0);
    let sync_state = CalendarSourceSyncState {
        state: Some(CalendarSyncStateStage::Idle),
        sync_token: input
            .next_sync_token
            .or(source.sync_state.sync_token.clone()),
        last_synced_at: Some(now),
        last_full_sync_at: if input.full_sync {
            Some(now)
        } else {
            source.sync_state.last_full_sync_at
        },
        last_ok_at: Some(now),
        last_pull_at: Some(now),
        last_push_at: if mutations_applied > 0 {
            Some(now)
        } else {
            source.sync_state.last_push_at
        },
        last_error_at: None,
        last_error_code: None,
        last_error: None,
        backoff_until: None,
        consecutive_failures: Some(0),
        last_remote_watermark: input
            .remote_watermark
            .or(source.sync_state.last_remote_watermark.clone()),
        last_local_applied_rev: Some(
            last_rev + provider_events_upserted as i64 + mutations_applied as i64,
        ),
    };

    let updated_source = state
        .storage
        .upsert_calendar_source(
            &ctx,
            CalendarSourceUpsert {
                id: source.id.clone(),
                workspace_id: source.workspace_id.clone(),
                display_name: source.display_name.clone(),
                provider_type: source.provider_type.clone(),
                write_policy: source.write_policy.clone(),
                default_tzid: source.default_tzid.clone(),
                auto_export: source.auto_export,
                credentials_ref: source.credentials_ref.clone(),
                provider_calendar_id: source.provider_calendar_id.clone(),
                capability_profile_id: source.capability_profile_id.clone(),
                config: source.config.clone(),
                sync_state,
            },
        )
        .await
        .map_err(|e| MexAdapterError::Engine(e.to_string()))?;

    let output = json!({
        "schema_version": "hsk.calendar_sync_result@v1",
        "engine_id": CALENDAR_SYNC_ENGINE_ID,
        "operation": CALENDAR_SYNC_OPERATION,
        "status": "succeeded",
        "workspace_id": input.workspace_id,
        "source_id": input.source_id,
        "provider_type": source.provider_type.as_str(),
        "write_policy": source.write_policy.as_str(),
        "read_only_source": read_only_source,
        "provider_events_upserted": provider_events_upserted,
        "mutations_applied": mutations_applied,
        "remote_write_attempted": false,
        "provider_safe_evidence": {
            "remote_write_attempted": false,
            "credentials_ref_emitted": false,
            "credentials_ref_present": source.credentials_ref.is_some(),
            "provider_payload_redacted": true
        },
        "sync_state": {
            "state": updated_source.sync_state.state.as_ref().map(|s| s.as_str()),
            "sync_token": updated_source.sync_state.sync_token,
            "last_remote_watermark": updated_source.sync_state.last_remote_watermark,
            "last_local_applied_rev": updated_source.sync_state.last_local_applied_rev
        }
    });

    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::Agent,
            op.op_id,
            json!({
                "message": "calendar_sync_result",
                "calendar_sync_result": output.clone()
            }),
        )
        .with_job_id(op.op_id.to_string()),
    )
    .await;

    Ok(CalendarSyncAdapterOutcome {
        status: EngineStatus::Succeeded,
        output,
        errors: Vec::new(),
    })
}

async fn record_calendar_mutation_span(
    state: &AppState,
    op: &PlannedOperation,
    workflow_id: Uuid,
    event: &crate::storage::CalendarEvent,
) -> Result<(), MexAdapterError> {
    state
        .flight_recorder
        .record_event(
            FlightRecorderEvent::new(
                FlightRecorderEventType::System,
                FlightRecorderActor::Agent,
                op.op_id,
                json!({
                    "message": "calendar_mutation",
                    "event_id": event.id,
                    "workspace_id": event.workspace_id,
                    "source_id": event.source_id,
                    "job_id": event.last_job_id,
                    "workflow_id": event.last_workflow_id,
                    "edit_event_id": event.edit_event_id,
                    "actor_kind": event.last_actor_kind,
                    "actor_id": event.last_actor_id,
                    "idempotency_key": format!("calendar-mutation-{}", event.edit_event_id),
                }),
            )
            .with_job_id(op.op_id.to_string())
            .with_workflow_id(workflow_id.to_string()),
        )
        .await
        .map_err(|e| {
            MexAdapterError::Engine(format!(
                "calendar mutation flight recorder span failed: {e}"
            ))
        })
}

async fn run_calendar_sync_job(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    _trace_id: Uuid,
) -> Result<RunJobOutcome, WorkflowError> {
    let repo_root = repo_root_for_artifacts()?;
    let mex_runtime = build_mex_runtime(state, &repo_root)?;
    let mut params = job.job_inputs.clone().unwrap_or_else(|| json!({}));
    if let Some(params_obj) = params.as_object_mut() {
        params_obj.insert(
            "workflow_run_id".to_string(),
            Value::String(workflow_run_id.to_string()),
        );
    }
    let mutation_requested = params
        .get("mutations")
        .and_then(|v| v.as_array())
        .map(|items| !items.is_empty())
        .unwrap_or(false);
    let mut capabilities_requested = vec![CALENDAR_SYNC_READ_CAPABILITY.to_string()];
    if mutation_requested {
        capabilities_requested.push(CALENDAR_SYNC_WRITE_CAPABILITY.to_string());
    }

    let op = PlannedOperation {
        schema_version: POE_SCHEMA_VERSION.to_string(),
        op_id: job.job_id,
        engine_id: CALENDAR_SYNC_ENGINE_ID.to_string(),
        engine_version_req: None,
        operation: CALENDAR_SYNC_OPERATION.to_string(),
        inputs: Vec::new(),
        params,
        capabilities_requested,
        capability_profile_id: Some(job.capability_profile_id.clone()),
        human_consent_obtained: false,
        budget: BudgetSpec {
            cpu_time_ms: Some(60_000),
            wall_time_ms: Some(300_000),
            memory_bytes: Some(256 * 1024 * 1024),
            output_bytes: Some(1024 * 1024),
        },
        determinism: DeterminismLevel::D2,
        evidence_policy: Some(EvidencePolicy {
            required: true,
            notes: Some("calendar_sync_result".to_string()),
        }),
        output_spec: OutputSpec {
            expected_types: vec!["calendar_sync_result".to_string()],
            max_bytes: Some(1024 * 1024),
        },
    };

    // The job already inherits its HTTP record-user scope. Bind the receipt
    // principal as well; AI mutation metadata still retains the job/workflow IDs.
    let result = if let Some(scope) = crate::storage::surreal::current_record_user_scope() {
        use crate::storage::surreal::resource_authority::{
            AuthorizationRequest, ResourceAction, ResourceKind,
        };
        let workspace_id = op
            .params
            .get("workspace_id")
            .and_then(Value::as_str)
            .ok_or_else(|| WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()))?;
        if scope.workspace_id.as_deref() != Some(workspace_id)
            || scope.capability_id != "fs.write"
            || scope.action != ResourceAction::Create
        {
            return Err(WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()));
        }
        let decision = state
            .surreal
            .authorize_protected_resource(AuthorizationRequest {
                session_token: scope.session_token,
                channel_binding_hash: scope.channel_binding_hash,
                capability_id: "fs.write".to_owned(),
                resource_kind: ResourceKind::Workspace,
                external_resource_id: workspace_id.to_owned(),
                action: ResourceAction::Create,
            })
            .await
            .map_err(|_| WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()))?;
        if decision.resource_id != scope.resource_id || decision.session_id != scope.session_id {
            return Err(WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()));
        }
        let actor: crate::kernel::KernelActor = serde_json::from_value(json!({
            "kind": decision.actor_kind, "id": decision.actor_id,
        }))
        .map_err(|_| WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()))?;
        crate::storage::surreal::event_ledger::with_loom_session_receipt(
            actor,
            workspace_id.to_owned(),
            mex_runtime.execute(op),
        )
        .await
    } else {
        mex_runtime.execute(op).await
    };
    let result = match result {
        Ok(result) => result,
        Err(MexRuntimeError::Gate(denial)) => {
            let output = calendar_sync_denied_output(job, Some(workflow_run_id), &denial.reason);
            return Ok(RunJobOutcome {
                state: JobState::Failed,
                status_reason: "calendar_sync_denied".to_string(),
                output: Some(output),
                error_message: Some(denial.reason),
            });
        }
        Err(err) => {
            return Err(WorkflowError::Terminal(format!(
                "calendar_sync MEX execute failed: {err}"
            )));
        }
    };

    let output = result
        .provenance
        .environment
        .as_ref()
        .and_then(|value| value.get("calendar_sync_result"))
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "schema_version": "hsk.calendar_sync_result@v1",
                "engine_id": CALENDAR_SYNC_ENGINE_ID,
                "operation": CALENDAR_SYNC_OPERATION,
                "status": format!("{:?}", result.status)
            })
        });

    let (state, status_reason, error_message) = match result.status {
        EngineStatus::Succeeded => (JobState::Completed, "completed".to_string(), None),
        EngineStatus::Denied => (
            JobState::Failed,
            "calendar_sync_denied".to_string(),
            result.errors.first().map(|err| err.message.clone()),
        ),
        EngineStatus::Failed => (
            JobState::Failed,
            "calendar_sync_failed".to_string(),
            result.errors.first().map(|err| err.message.clone()),
        ),
    };

    Ok(RunJobOutcome {
        state,
        status_reason,
        output: Some(output),
        error_message,
    })
}

fn build_mex_runtime(state: &AppState, repo_root: &Path) -> Result<MexRuntime, WorkflowError> {
    let registry_path = repo_root.join("src/backend/handshake_core/mechanical_engines.json");
    let registry = MexRegistry::load_from_path(&registry_path)
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?;

    let gates = GatePipeline::new(vec![
        Box::new(SchemaGate),
        Box::new(CapabilityGate::new((*state.capability_registry).clone())),
        Box::new(IntegrityGate),
        Box::new(BudgetGate),
        Box::new(ProvenanceGate),
        Box::new(DetGate),
    ]);

    Ok(MexRuntime::new(
        registry,
        state.flight_recorder.clone(),
        state.diagnostics.clone(),
        gates,
    )
    .with_adapter(
        "engine.shell",
        Arc::new(ShellEngineAdapter::new(
            repo_root.to_path_buf(),
            state.capability_registry.clone(),
            state.flight_recorder.clone(),
        )),
    )
    .with_adapter(
        CALENDAR_SYNC_ENGINE_ID,
        Arc::new(CalendarSyncEngineAdapter::new(state.clone())),
    ))
}

fn normalize_in_scope_paths_for_validation(in_scope_paths: &[String]) -> Vec<String> {
    let mut normalized = vec![".".to_string()];
    let mut seen = HashSet::new();
    seen.insert(".".to_string());

    for path in in_scope_paths {
        let normalized_path = path.trim().replace('\\', "/");
        if normalized_path.is_empty() {
            continue;
        }
        if Path::new(&normalized_path).is_absolute() {
            continue;
        }
        if seen.insert(normalized_path.clone()) {
            normalized.push(normalized_path);
        }
    }

    normalized
}

async fn run_validation_via_mex(
    mex_runtime: &MexRuntime,
    repo_root: &Path,
    verify: &[VerificationSpec],
    in_scope_paths: &[String],
    capability_profile_id: &str,
    evidence_artifact_rel: &Path,
    evidence_artifact_ref: ArtifactHandle,
) -> Result<ValidationResult, WorkflowError> {
    let started_at = Utc::now().to_rfc3339();
    // WAIVER [CX-573E]: Instant::now() for observability (validation duration metrics).
    let start = std::time::Instant::now();

    let mut all_evidence: Vec<ArtifactHandle> = Vec::new();
    let mut spec_results: Vec<VerifySpecResult> = Vec::new();
    let mut overall_passed = true;
    let in_scope_paths = normalize_in_scope_paths_for_validation(in_scope_paths);

    for (spec_index, spec) in verify.iter().enumerate() {
        let capability = proc_exec_capability_for_command(&spec.command);
        let max_bytes = 10_485_760u64;
        let wall_time_ms = spec.timeout_ms;

        let op = PlannedOperation {
            schema_version: POE_SCHEMA_VERSION.to_string(),
            op_id: Uuid::now_v7(),
            engine_id: "engine.shell".to_string(),
            engine_version_req: None,
            operation: "exec".to_string(),
            inputs: Vec::new(),
            params: json!({
                "command": spec.command.clone(),
                "cwd": ".",
                "timeout_ms": wall_time_ms,
                "env": {},
                "in_scope_paths": &in_scope_paths,
            }),
            capabilities_requested: vec![capability],
            capability_profile_id: Some(capability_profile_id.to_string()),
            human_consent_obtained: false,
            budget: BudgetSpec {
                cpu_time_ms: None,
                wall_time_ms: Some(wall_time_ms),
                memory_bytes: None,
                output_bytes: Some(max_bytes),
            },
            determinism: DeterminismLevel::D1,
            evidence_policy: Some(EvidencePolicy {
                required: true,
                notes: Some("capture_stdout_stderr".to_string()),
            }),
            output_spec: OutputSpec {
                expected_types: vec!["artifact.terminal_output".to_string()],
                max_bytes: Some(max_bytes),
            },
        };

        let result = mex_runtime
            .execute(op)
            .await
            .map_err(|e| WorkflowError::Terminal(format!("MEX execute failed: {e}")))?;

        let expected = match spec.expect {
            VerifyExpect::Exit0 => "exit_0".to_string(),
            VerifyExpect::ExitNonzero => "exit_nonzero".to_string(),
            VerifyExpect::Contains => match spec.pattern.as_deref() {
                Some(pattern) => format!("contains:{pattern}"),
                None => "contains:<missing_pattern>".to_string(),
            },
            VerifyExpect::NotContains => match spec.pattern.as_deref() {
                Some(pattern) => format!("not_contains:{pattern}"),
                None => "not_contains:<missing_pattern>".to_string(),
            },
        };

        let mut passed = false;
        let mut actual_exit_code = -1i64;
        let mut duration_ms = 0u64;
        let mut stdout_ref: Option<ArtifactHandle> = None;
        let mut stderr_ref: Option<ArtifactHandle> = None;
        let mut error: Option<String> = None;

        if let Some(output_handle) = result.outputs.first() {
            let output_abs = repo_root.join(PathBuf::from(&output_handle.path));
            match fs::read_to_string(&output_abs) {
                Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                    Ok(val) => {
                        actual_exit_code =
                            val.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(-1);
                        let timed_out = val
                            .get("timed_out")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        duration_ms = val.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(0);

                        let stdout_rel = val
                            .get("stdout_ref")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let stderr_rel = val
                            .get("stderr_ref")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());

                        if let Some(stdout_rel) = stdout_rel.as_deref() {
                            stdout_ref = result
                                .evidence
                                .iter()
                                .find(|h| h.path == stdout_rel)
                                .cloned()
                                .or_else(|| Some(artifact_handle_for_rel(Path::new(stdout_rel))));
                        }
                        if let Some(stderr_rel) = stderr_rel.as_deref() {
                            stderr_ref = result
                                .evidence
                                .iter()
                                .find(|h| h.path == stderr_rel)
                                .cloned()
                                .or_else(|| Some(artifact_handle_for_rel(Path::new(stderr_rel))));
                        }

                        match spec.expect {
                            VerifyExpect::Exit0 => {
                                passed = actual_exit_code == 0 && !timed_out;
                            }
                            VerifyExpect::ExitNonzero => {
                                passed = actual_exit_code != 0 || timed_out;
                            }
                            VerifyExpect::Contains => {
                                if let Some(pattern) = spec.pattern.as_deref() {
                                    if let Some(stdout_rel) = stdout_rel.as_deref() {
                                        let stdout_abs = repo_root.join(PathBuf::from(stdout_rel));
                                        match fs::read_to_string(stdout_abs) {
                                            Ok(stdout) => {
                                                passed = stdout.contains(pattern);
                                            }
                                            Err(e) => {
                                                error.get_or_insert_with(|| {
                                                    format!(
                                                        "failed to read stdout ({stdout_rel}): {e}"
                                                    )
                                                });
                                            }
                                        }
                                    } else {
                                        error.get_or_insert_with(|| {
                                            "missing stdout_ref for contains verification"
                                                .to_string()
                                        });
                                    }
                                } else {
                                    error.get_or_insert_with(|| {
                                        "missing pattern for contains verification".to_string()
                                    });
                                }
                            }
                            VerifyExpect::NotContains => {
                                if let Some(pattern) = spec.pattern.as_deref() {
                                    if let Some(stdout_rel) = stdout_rel.as_deref() {
                                        let stdout_abs = repo_root.join(PathBuf::from(stdout_rel));
                                        match fs::read_to_string(stdout_abs) {
                                            Ok(stdout) => {
                                                passed = !stdout.contains(pattern);
                                            }
                                            Err(e) => {
                                                error.get_or_insert_with(|| {
                                                    format!(
                                                        "failed to read stdout ({stdout_rel}): {e}"
                                                    )
                                                });
                                            }
                                        }
                                    } else {
                                        error.get_or_insert_with(|| {
                                            "missing stdout_ref for not_contains verification"
                                                .to_string()
                                        });
                                    }
                                } else {
                                    error.get_or_insert_with(|| {
                                        "missing pattern for not_contains verification".to_string()
                                    });
                                }
                            }
                        }
                    }
                    Err(e) => {
                        error = Some(format!("invalid terminal output JSON: {e}"));
                    }
                },
                Err(e) => {
                    error = Some(format!("failed to read terminal output artifact: {e}"));
                }
            }
        } else {
            error = Some("missing terminal output artifact".to_string());
        }

        if !passed && spec.blocking {
            overall_passed = false;
        }

        all_evidence.extend(result.evidence.iter().cloned());

        spec_results.push(VerifySpecResult {
            spec_index: spec_index as u32,
            command: spec.command.clone(),
            expected,
            actual_exit_code,
            passed,
            stdout_ref,
            stderr_ref,
            duration_ms,
            error,
        });
    }

    all_evidence.sort_by(|a, b| a.canonical_id().cmp(&b.canonical_id()));
    all_evidence.dedup_by(|a, b| a.canonical_id() == b.canonical_id());

    let evidence_artifact = ValidationEvidenceArtifact {
        schema_version: "1.0".to_string(),
        evidence: all_evidence,
    };
    write_json_atomic(
        repo_root,
        &repo_root.join(evidence_artifact_rel),
        &evidence_artifact,
    )?;

    Ok(ValidationResult {
        passed: overall_passed,
        spec_results,
        evidence_artifact_ref,
        started_at,
        completed_at: Utc::now().to_rfc3339(),
        total_duration_ms: start.elapsed().as_millis() as u64,
    })
}

async fn record_micro_task_event(
    state: &AppState,
    event_variant: FlightRecorderEventType,
    event_type: &str,
    event_name: &str,
    trace_id: Uuid,
    job_id: Uuid,
    workflow_run_id: Uuid,
    payload: Value,
) {
    let full_payload = json!({
        "event_type": event_type,
        "event_name": event_name,
        "timestamp": Utc::now().to_rfc3339(),
        "trace_id": trace_id.to_string(),
        "job_id": job_id.to_string(),
        "workflow_run_id": workflow_run_id.to_string(),
        "payload": payload,
    });

    record_event_safely(
        state,
        FlightRecorderEvent::new(
            event_variant,
            FlightRecorderActor::Agent,
            trace_id,
            full_payload,
        )
        .with_job_id(job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string()),
    )
    .await;
}

fn init_progress_artifact(
    wp_id: &str,
    job_id: Uuid,
    policy: ExecutionPolicy,
    defs: &[MicroTaskDefinition],
) -> ProgressArtifact {
    let now = Utc::now();
    let micro_tasks: Vec<MTProgressEntry> = defs
        .iter()
        .map(|mt| MTProgressEntry {
            mt_id: mt.mt_id.clone(),
            name: mt.name.clone(),
            status: MTStatus::Pending,
            iterations: Vec::new(),
            final_iteration: None,
            final_model_level: None,
            escalation_record_ref: None,
            summary_ref: None,
            evidence_refs: Vec::new(),
            distillation_candidate: None,
            pending_distillation_candidates: Vec::new(),
        })
        .collect();

    let mut progress = ProgressArtifact {
        schema_version: "1.0".to_string(),
        wp_id: wp_id.to_string(),
        job_id: job_id.to_string(),
        created_at: now,
        updated_at: now,
        completed_at: None,
        status: ProgressStatus::InProgress,
        policy,
        learning_context: LearningContext {
            skill_bank_snapshot_at_start: now,
            loras_available: Vec::new(),
            pending_distillation_jobs: 0,
        },
        current_state: CurrentExecutionState {
            active_mt: None,
            active_model_level: 0,
            total_iterations: 0,
            total_escalations: 0,
            total_model_swaps: 0,
            total_drop_backs: 0,
            pending_gov_gate: None,
            pending_cloud_escalation: None,
        },
        micro_tasks,
        aggregate_stats: AggregateStats {
            total_mts: defs.len() as u32,
            completed_mts: 0,
            failed_mts: 0,
            skipped_mts: 0,
            total_iterations: 0,
            total_tokens_prompt: 0,
            total_tokens_completion: 0,
            total_duration_ms: 0,
            escalation_count: 0,
            drop_back_count: 0,
            distillation_candidates_generated: 0,
        },
    };

    refresh_aggregate_stats(&mut progress);
    progress
}

fn build_locus_register_mts_params(
    wp_id: &str,
    policy: &ExecutionPolicy,
    defs: &[MicroTaskDefinition],
) -> Result<locus::LocusRegisterMtsParams, WorkflowError> {
    let runtime_paths = RuntimeGovernancePaths::resolve().map_err(|e| {
        WorkflowError::Terminal(format!(
            "failed to resolve runtime governance paths for structured collaboration registry: {e}"
        ))
    })?;
    let micro_tasks = defs
        .iter()
        .map(|mt| {
            let mut tracked_mt = locus::TrackedMicroTask {
                schema_id: String::new(),
                schema_version: String::new(),
                record_id: String::new(),
                record_kind: String::new(),
                project_profile_kind: locus::ProjectProfileKind::Generic,
                updated_at: Utc::now(),
                mirror_state: locus::MirrorSyncState::CanonicalOnly,
                authority_refs: Vec::new(),
                evidence_refs: Vec::new(),
                summary_record_path: None,
                profile_extension: None,
                mt_id: mt.mt_id.clone(),
                wp_id: wp_id.to_string(),
                name: mt.name.clone(),
                scope: mt.scope.clone(),
                files: locus::MicroTaskFiles {
                    read: mt.files.read.clone(),
                    modify: mt.files.modify.clone(),
                    create: mt.files.create.clone(),
                },
                done_criteria: mt
                    .done
                    .iter()
                    .map(|item| item.description.clone())
                    .collect(),
                status: locus::MicroTaskStatus::Pending,
                active_session_ids: Vec::new(),
                iterations: Vec::new(),
                current_iteration: 0,
                max_iterations: policy.max_iterations_per_mt,
                validation_result: None,
                escalation: locus::MicroTaskEscalation {
                    current_level: 0,
                    escalation_chain: policy
                        .escalation_chain
                        .iter()
                        .map(|level| locus::EscalationLevel {
                            model_id: level.model_id.clone(),
                            lora_id: level.lora_id.clone(),
                        })
                        .collect(),
                    escalations_count: 0,
                    drop_backs_count: 0,
                },
                started_at: None,
                completed_at: None,
                duration_ms: None,
                depends_on: mt.depends_on.clone(),
                metadata: json!({
                    "source": "micro_task_executor_v1",
                }),
            };
            apply_runtime_structured_micro_task_registry(&runtime_paths, wp_id, &mut tracked_mt)?;
            Ok::<_, WorkflowError>(tracked_mt)
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(locus::LocusRegisterMtsParams {
        wp_id: wp_id.to_string(),
        micro_tasks,
    })
}

fn normalize_locus_register_mts_params(
    mut params: locus::LocusRegisterMtsParams,
) -> Result<locus::LocusRegisterMtsParams, WorkflowError> {
    let runtime_paths = RuntimeGovernancePaths::resolve().map_err(|e| {
        WorkflowError::Terminal(format!(
            "failed to resolve runtime governance paths for structured collaboration registry: {e}"
        ))
    })?;
    let wp_id = params.wp_id.clone();
    for tracked_mt in params.micro_tasks.iter_mut() {
        apply_runtime_structured_micro_task_registry(&runtime_paths, &wp_id, tracked_mt)?;
    }
    Ok(params)
}

fn apply_runtime_structured_work_packet_registry(
    runtime_paths: &RuntimeGovernancePaths,
    tracked_wp: &mut locus::TrackedWorkPacket,
) -> Result<(), WorkflowError> {
    let packet_display = runtime_paths.work_packet_packet_display(&tracked_wp.wp_id);
    let summary_display = runtime_paths.work_packet_summary_display(&tracked_wp.wp_id);
    let evidence_refs = tracked_wp
        .governance
        .task_packet_path
        .as_deref()
        .map(|path| vec![path.trim().to_string()])
        .filter(|refs| !refs.is_empty())
        .unwrap_or_else(|| vec![summary_display.clone()]);
    locus::backfill_tracked_work_packet_registry_fields(
        tracked_wp,
        summary_display.clone(),
        vec![packet_display.clone()],
        evidence_refs,
    );
    if !tracked_wp.metadata.is_object() {
        tracked_wp.metadata = json!({});
    }
    tracked_wp.metadata["structured_collaboration_summary_path"] =
        Value::String(summary_display.clone());

    let summary_value = build_structured_work_packet_summary_value(tracked_wp)?;
    let detail_packet = build_structured_work_packet_packet(runtime_paths, tracked_wp, Vec::new());
    let mut detail_value =
        serde_json::to_value(&detail_packet).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    if let Some(profile_extension) = tracked_wp.profile_extension.clone() {
        detail_value["profile_extension"] = profile_extension;
    }
    let mut validation = locus::validate_structured_collaboration_record(
        locus::StructuredCollaborationRecordFamily::WorkPacketPacket,
        &detail_value,
    );
    let invalid_detail_authority_refs =
        runtime_paths.invalid_runtime_authority_refs(&tracked_wp.authority_refs);
    if !invalid_detail_authority_refs.is_empty() {
        validation.push_issue(
            locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_detail_authority_refs.join(",")),
            "work-packet authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }
    let mut summary_validation = locus::validate_structured_collaboration_summary_join(
        locus::StructuredCollaborationRecordFamily::WorkPacketPacket,
        &detail_value,
        locus::StructuredCollaborationRecordFamily::WorkPacketSummary,
        &summary_value,
    );
    let summary_authority_refs =
        structured_collaboration_string_vec(summary_value.get("authority_refs"));
    let invalid_summary_authority_refs =
        runtime_paths.invalid_runtime_authority_refs(&summary_authority_refs);
    if !invalid_summary_authority_refs.is_empty() {
        summary_validation.push_issue(
            locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_summary_authority_refs.join(",")),
            "work-packet summary authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }
    validation.merge(summary_validation);

    // MT-003 v02.181: software-delivery closeout derivation requires gate
    // evidence + owner-of-record authority. Enforce on the canonical summary
    // before the work packet's structured-collaboration registry write so a
    // closeout-eligible software_delivery WP cannot be persisted without the
    // truth that gates a legal close transition.
    if let Ok(summary_struct) =
        serde_json::from_value::<locus::StructuredCollaborationSummaryV1>(summary_value.clone())
    {
        validation.merge(locus::validate_software_delivery_closeout_canonical_truth(
            &summary_struct,
            runtime_paths,
        ));
    }

    tracked_wp.metadata["structured_collaboration_summary"] = summary_value;
    tracked_wp.metadata["structured_collaboration_validation"] =
        serde_json::to_value(&validation).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    if validation.ok {
        Ok(())
    } else {
        Err(WorkflowError::Terminal(
            serde_json::to_string(&validation).unwrap_or_else(|_| {
                "structured collaboration validation failed for work-packet registry".to_string()
            }),
        ))
    }
}

fn apply_runtime_structured_micro_task_registry(
    runtime_paths: &RuntimeGovernancePaths,
    wp_id: &str,
    tracked_mt: &mut locus::TrackedMicroTask,
) -> Result<(), WorkflowError> {
    if let Some(boundary) = read_work_packet_profile_boundary_from_runtime(runtime_paths, wp_id) {
        if tracked_mt.project_profile_kind == locus::ProjectProfileKind::Generic {
            tracked_mt.project_profile_kind = boundary.project_profile_kind;
        }
        if tracked_mt.profile_extension.is_none() {
            tracked_mt.profile_extension = boundary.profile_extension;
        }
    }

    let packet_display = runtime_paths.micro_task_packet_display(wp_id, &tracked_mt.mt_id);
    let summary_display = runtime_paths.micro_task_summary_display(wp_id, &tracked_mt.mt_id);
    let evidence_refs = vec![summary_display.clone()];
    locus::backfill_tracked_micro_task_registry_fields(
        tracked_mt,
        packet_display.clone(),
        summary_display.clone(),
        vec![packet_display.clone()],
        evidence_refs,
    );
    if !tracked_mt.metadata.is_object() {
        tracked_mt.metadata = json!({});
    }
    tracked_mt.metadata["structured_collaboration_summary_path"] =
        Value::String(summary_display.clone());
    let should_refresh_summary = tracked_mt
        .metadata
        .get("structured_collaboration_summary")
        .map(Value::is_null)
        .unwrap_or(true)
        || tracked_mt
            .metadata
            .get("structured_collaboration_validation")
            .is_some();
    if should_refresh_summary {
        tracked_mt.metadata["structured_collaboration_summary"] =
            build_structured_micro_task_summary_value(tracked_mt)?;
    }

    let mut detail_packet = build_structured_micro_task_packet(runtime_paths, tracked_mt);
    apply_canonical_overrides_to_micro_task_packet(&mut detail_packet, tracked_mt);
    let mut detail_value =
        serde_json::to_value(&detail_packet).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    if let Some(profile_extension) = tracked_mt.profile_extension.clone() {
        detail_value["profile_extension"] = profile_extension;
    }
    let mut validation = locus::validate_structured_collaboration_record(
        locus::StructuredCollaborationRecordFamily::MicroTaskPacket,
        &detail_value,
    );
    let invalid_detail_authority_refs =
        runtime_paths.invalid_runtime_authority_refs(&tracked_mt.authority_refs);
    if !invalid_detail_authority_refs.is_empty() {
        validation.push_issue(
            locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
            "authority_refs",
            Some(runtime_paths.governance_root_display()),
            Some(invalid_detail_authority_refs.join(",")),
            "micro-task authority_refs must stay within the product-runtime .handshake/gov boundary",
        );
    }
    if let Some(summary_value) = tracked_mt.metadata.get("structured_collaboration_summary") {
        let mut summary_validation = locus::validate_structured_collaboration_summary_join(
            locus::StructuredCollaborationRecordFamily::MicroTaskPacket,
            &detail_value,
            locus::StructuredCollaborationRecordFamily::MicroTaskSummary,
            summary_value,
        );
        let summary_authority_refs =
            structured_collaboration_string_vec(summary_value.get("authority_refs"));
        let invalid_summary_authority_refs =
            runtime_paths.invalid_runtime_authority_refs(&summary_authority_refs);
        if !invalid_summary_authority_refs.is_empty() {
            summary_validation.push_issue(
                locus::StructuredCollaborationValidationCode::AuthorityScopeMismatch,
                "authority_refs",
                Some(runtime_paths.governance_root_display()),
                Some(invalid_summary_authority_refs.join(",")),
                "micro-task summary authority_refs must stay within the product-runtime .handshake/gov boundary",
            );
        }
        validation.merge(summary_validation);
    }

    tracked_mt.metadata["structured_collaboration_validation"] =
        serde_json::to_value(&validation).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    if validation.ok {
        Ok(())
    } else {
        Err(WorkflowError::Terminal(
            serde_json::to_string(&validation).unwrap_or_else(|_| {
                "structured collaboration validation failed for micro-task registration".to_string()
            }),
        ))
    }
}

fn structured_collaboration_string_vec(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| item.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Apply Master Spec v02.171 canonical overrides to a TrackedMicroTaskArtifactV1
/// in place, without disturbing the byte layout of `build_structured_micro_task_packet`.
/// The `allowed_action_ids` field is rewritten from
/// `locus::governed_action_ids_for_family` so the runtime emission matches
/// the canonical registry, and `queue_reason_code` is overridden to
/// `MailboxResponseWait` when the tracked metadata declares
/// `has_pending_mailbox_wait=true` while `workflow_state_family` is
/// preserved as the canonical authority.
fn apply_canonical_overrides_to_micro_task_packet(
    packet: &mut locus::TrackedMicroTaskArtifactV1,
    tracked_mt: &locus::TrackedMicroTask,
) {
    packet.allowed_action_ids = locus::governed_action_ids_for_family(packet.workflow_state_family)
        .iter()
        .map(|action| (*action).to_string())
        .collect();
    packet.queue_reason_code = locus::resolve_queue_reason_with_mailbox_context(
        packet.queue_reason_code,
        metadata_has_pending_mailbox_wait(&tracked_mt.metadata),
    );
}

fn structured_micro_task_status(status: locus::MicroTaskStatus) -> &'static str {
    match status {
        locus::MicroTaskStatus::Pending => "pending",
        locus::MicroTaskStatus::InProgress => "in_progress",
        locus::MicroTaskStatus::Completed => "completed",
        locus::MicroTaskStatus::Failed => "failed",
        locus::MicroTaskStatus::Blocked => "blocked",
        locus::MicroTaskStatus::Skipped => "skipped",
    }
}

fn structured_micro_task_next_action(status: locus::MicroTaskStatus) -> &'static str {
    // v02.181 projection-surface discipline: `start_micro_task` is a transition
    // trigger, not a governed current-state action. Use `assign_micro_task`
    // for Pending so the summary's next_action survives the family-allowed
    // governed-action check.
    match status {
        locus::MicroTaskStatus::Pending => "assign_micro_task",
        locus::MicroTaskStatus::InProgress => "continue_micro_task",
        locus::MicroTaskStatus::Completed => "archive_micro_task",
        locus::MicroTaskStatus::Failed => "retry_micro_task",
        locus::MicroTaskStatus::Blocked => "resolve_micro_task_blocker",
        locus::MicroTaskStatus::Skipped => "review_skipped_micro_task",
    }
}

fn locus_iteration_outcome(outcome: IterationOutcome) -> locus::MicroTaskIterationOutcome {
    match outcome {
        IterationOutcome::Success => locus::MicroTaskIterationOutcome::Success,
        IterationOutcome::Retry => locus::MicroTaskIterationOutcome::Retry,
        IterationOutcome::Escalate => locus::MicroTaskIterationOutcome::Escalate,
        IterationOutcome::Blocked => locus::MicroTaskIterationOutcome::Blocked,
        IterationOutcome::Skipped => locus::MicroTaskIterationOutcome::Skipped,
    }
}

fn build_locus_bind_session_params(
    wp_id: &str,
    mt_id: &str,
    session_id: Option<&str>,
    model_id: &str,
    lora_id: Option<&str>,
    escalation_level: u32,
) -> Option<locus::LocusBindSessionParams> {
    let session_id = session_id
        .map(str::trim)
        .filter(|session_id| !session_id.is_empty())?;

    Some(locus::LocusBindSessionParams {
        wp_id: wp_id.to_string(),
        mt_id: mt_id.to_string(),
        session_id: session_id.to_string(),
        model_id: Some(model_id.to_string()),
        lora_id: lora_id.map(str::to_string),
        escalation_level,
    })
}

fn build_locus_unbind_session_params(
    wp_id: &str,
    mt_id: &str,
    session_id: Option<&str>,
    reason: &str,
) -> Option<locus::LocusUnbindSessionParams> {
    let session_id = session_id
        .map(str::trim)
        .filter(|session_id| !session_id.is_empty())?;

    Some(locus::LocusUnbindSessionParams {
        wp_id: wp_id.to_string(),
        mt_id: mt_id.to_string(),
        session_id: session_id.to_string(),
        reason: Some(reason.to_string()),
    })
}

fn init_run_ledger(wp_id: &str, job_id: Uuid) -> RunLedger {
    RunLedger {
        ledger_id: Uuid::now_v7(),
        wp_id: wp_id.to_string(),
        job_id: job_id.to_string(),
        created_at: Utc::now(),
        steps: Vec::new(),
        resume_point: None,
        resume_reason: None,
    }
}

fn refresh_aggregate_stats(progress: &mut ProgressArtifact) {
    let mut completed = 0u32;
    let mut failed = 0u32;
    let mut skipped = 0u32;
    let mut prompt_tokens = 0u32;
    let mut completion_tokens = 0u32;
    let mut duration_ms = 0u64;
    let mut distillation_candidates = 0u32;

    for mt in &progress.micro_tasks {
        match mt.status {
            MTStatus::Completed => completed += 1,
            MTStatus::Failed | MTStatus::Blocked => failed += 1,
            MTStatus::Skipped => skipped += 1,
            _ => {}
        }
        if mt
            .distillation_candidate
            .as_ref()
            .map(|d| d.eligible)
            .unwrap_or(false)
        {
            distillation_candidates = distillation_candidates.saturating_add(1);
        }
        for it in &mt.iterations {
            prompt_tokens = prompt_tokens.saturating_add(it.tokens_prompt);
            completion_tokens = completion_tokens.saturating_add(it.tokens_completion);
            duration_ms = duration_ms.saturating_add(it.duration_ms);
        }
    }

    progress.aggregate_stats.total_mts = progress.micro_tasks.len() as u32;
    progress.aggregate_stats.completed_mts = completed;
    progress.aggregate_stats.failed_mts = failed;
    progress.aggregate_stats.skipped_mts = skipped;
    progress.aggregate_stats.total_iterations = progress.current_state.total_iterations;
    progress.aggregate_stats.total_tokens_prompt = prompt_tokens;
    progress.aggregate_stats.total_tokens_completion = completion_tokens;
    progress.aggregate_stats.total_duration_ms = duration_ms;
    progress.aggregate_stats.escalation_count = progress.current_state.total_escalations;
    progress.aggregate_stats.drop_back_count = progress.current_state.total_drop_backs;
    progress.aggregate_stats.distillation_candidates_generated = distillation_candidates;
}

/// MT-208: the job waits for a person at a step whose outcome nothing proves. The attempt stays as it
/// is. For an attempt of another owner the files of that owner are left alone.
#[allow(clippy::too_many_arguments)]
async fn pause_for_step_recovery(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    wp_id: &str,
    locus_session_id: Option<&str>,
    repo_root: &Path,
    job_dir_rel: &Path,
    mt_definitions_ref: &ArtifactHandle,
    progress: &mut ProgressArtifact,
    run_ledger: &RunLedger,
    step_recovery: recovery::StepRecovery,
) -> Result<RunJobOutcome, WorkflowError> {
    let progress_rel = job_dir_rel.join("progress_artifact.json");
    let run_ledger_rel = job_dir_rel.join("run_ledger.json");
    if step_recovery.status == recovery::UNCONFIRMED {
        progress.status = ProgressStatus::Paused;
        progress.current_state.active_mt = Some(step_recovery.mt_id.clone());
        progress.current_state.active_model_level = step_recovery.escalation_level;
        progress.updated_at = Utc::now();
        write_json_atomic(repo_root, &repo_root.join(&progress_rel), &*progress)?;
        write_json_atomic(repo_root, &repo_root.join(&run_ledger_rel), run_ledger)?;
        maybe_submit_locus_unbind_session(
            state,
            job,
            build_locus_unbind_session_params(
                wp_id,
                &step_recovery.mt_id,
                locus_session_id,
                "paused_unconfirmed_step",
            ),
        )
        .await?;
    }

    recovery::diagnose(
        state,
        job.job_id,
        crate::diagnostics::DiagnosticSeverity::Warning,
        if step_recovery.status == recovery::UNCONFIRMED {
            "HSK-MT-STEP-UNCONFIRMED"
        } else {
            "HSK-MT-STEP-OWNER-MISMATCH"
        },
        format!(
            "attempt {}; answer recorded: {}; level {}; iteration {}; seconds since dispatch: {}",
            step_recovery.attempt_id,
            step_recovery.provider_result_recorded,
            step_recovery.escalation_level,
            step_recovery.iteration,
            step_recovery
                .started_at
                .map_or(-1, |started| (Utc::now() - started).num_seconds()),
        ),
    )
    .await;

    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::WorkflowRecovery,
            FlightRecorderActor::System,
            Uuid::now_v7(),
            json!({
                "workflow_run_id": workflow_run_id.to_string(),
                "job_id": job.job_id.to_string(),
                "from_state": "running",
                "to_state": "awaiting_user",
                "reason": format!(
                    "micro_task_executor recovery: {} attempt_id={}",
                    step_recovery.status, step_recovery.attempt_id
                ),
                "last_heartbeat_ts": Utc::now().to_rfc3339(),
                "threshold_secs": 0,
                "attempt_id": step_recovery.attempt_id.to_string(),
                "event_ledger_aggregate": format!("workflow_step_attempt/{}", step_recovery.attempt_id),
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string()),
    )
    .await;

    Ok(RunJobOutcome {
        state: JobState::AwaitingUser,
        status_reason: step_recovery.status.to_string(),
        output: Some(json!({
            "wp_id": wp_id,
            "reason": step_recovery.status,
            "mt_id": step_recovery.mt_id,
            "recovery": step_recovery.projection(),
            "mt_definitions_ref": mt_definitions_ref,
            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
        })),
        error_message: None,
    })
}

async fn run_micro_task_executor_v1(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
) -> Result<RunJobOutcome, WorkflowError> {
    let raw_inputs = parse_inputs(job.job_inputs.as_ref());
    if raw_inputs.get("mt_definitions").is_some() || raw_inputs.get("mt_definitions_ref").is_some()
    {
        return Err(WorkflowError::Terminal(
            "mt_definitions must not be provided; MT definitions are auto-generated from WP scope"
                .to_string(),
        ));
    }

    let names_a_chain = raw_inputs
        .pointer("/execution_policy/escalation_chain")
        .is_some();
    let inputs: MicroTaskExecutorInputs = serde_json::from_value(raw_inputs).map_err(|e| {
        WorkflowError::Terminal(format!("invalid micro_task_executor_v1 inputs: {e}"))
    })?;
    let mut policy = inputs.execution_policy.unwrap_or_default();
    let automation_level = policy.automation_level;
    if automation_level.is_locked() {
        // Spec Â§11.1.7.3 + Â§2.6.8.12.6.1: cloud escalation must be denied in LOCKED.
        policy.cloud_escalation_allowed = false;
    }
    let cloud_policy = CloudEscalationPolicy::from_env();
    let cloud_governance_locked = cloud_policy.governance_mode == RuntimeGovernanceMode::Locked;
    let model_catalog = state.llm_client.model_catalog();
    if names_a_chain {
        resolve_micro_task_model_names(model_catalog.as_deref(), &mut policy.escalation_chain);
    } else {
        policy.escalation_chain = default_escalation_chain(
            state.llm_client.as_ref(),
            policy.cloud_escalation_allowed && !cloud_governance_locked,
        );
    }
    let locus_session_id = resolve_job_session_id(state, job, inputs.session_id.as_deref()).await;

    if job.state == JobState::Cancelled {
        record_micro_task_event(
            state,
            FlightRecorderEventType::MicroTaskLoopCancelled,
            "FR-EVT-MT-011",
            "micro_task_loop_cancelled",
            trace_id,
            job.job_id,
            workflow_run_id,
            json!({ "wp_id": inputs.wp_id }),
        )
        .await;

        return Ok(RunJobOutcome {
            state: JobState::Cancelled,
            status_reason: "cancelled".to_string(),
            output: Some(json!({ "wp_id": inputs.wp_id })),
            error_message: None,
        });
    }

    let mt_definitions = generate_mt_definitions_from_scope(&inputs.wp_scope);
    let mt_validation = validate_mt_definitions(
        &mt_definitions,
        &inputs.wp_scope,
        state.llm_client.profile().max_context_tokens,
    );
    if mt_validation.has_errors() {
        return Ok(RunJobOutcome {
            state: JobState::Failed,
            status_reason: "mt_definitions_invalid".to_string(),
            output: Some(json!({
                "wp_id": inputs.wp_id,
                "validation": mt_validation,
            })),
            error_message: Some("MicroTaskDefinition validation failed".to_string()),
        });
    }

    let execution_waves = compute_execution_waves(&mt_definitions)?;

    let repo_root = repo_root_for_artifacts()?;
    let runtime_paths = RuntimeGovernancePaths::resolve().map_err(|e| {
        WorkflowError::Terminal(format!("failed to resolve runtime governance paths: {e}"))
    })?;
    let job_dir_rel = micro_task_job_dir_rel(job.job_id);
    let job_dir_abs = repo_root.join(&job_dir_rel);
    fs::create_dir_all(&job_dir_abs).map_err(|e| {
        WorkflowError::Terminal(format!("failed to create {}: {e}", job_dir_abs.display()))
    })?;

    let mt_defs_rel = job_dir_rel.join("mt_definitions.json");
    let mt_defs_abs = repo_root.join(&mt_defs_rel);
    write_json_atomic(&repo_root, &mt_defs_abs, &mt_definitions)?;
    let mt_definitions_ref = artifact_handle_for_rel(&mt_defs_rel);

    let progress_rel = job_dir_rel.join("progress_artifact.json");
    let progress_abs = repo_root.join(&progress_rel);
    let run_ledger_rel = job_dir_rel.join("run_ledger.json");
    let run_ledger_abs = repo_root.join(&run_ledger_rel);

    let mut resumed_from_pause_mt: Option<String> = None;
    let (mut progress, mut run_ledger, loaded_existing_state) = if progress_abs.exists()
        && run_ledger_abs.exists()
    {
        let progress_bytes = fs::read(&progress_abs).map_err(|e| {
            WorkflowError::Terminal(format!("failed to read {}: {e}", progress_abs.display()))
        })?;
        let progress: ProgressArtifact = serde_json::from_slice(&progress_bytes)
            .map_err(|e| WorkflowError::Terminal(format!("invalid progress_artifact.json: {e}")))?;

        let run_ledger_bytes = fs::read(&run_ledger_abs).map_err(|e| {
            WorkflowError::Terminal(format!("failed to read {}: {e}", run_ledger_abs.display()))
        })?;
        let run_ledger: RunLedger = serde_json::from_slice(&run_ledger_bytes)
            .map_err(|e| WorkflowError::Terminal(format!("invalid run_ledger.json: {e}")))?;

        (progress, run_ledger, true)
    } else {
        let progress =
            init_progress_artifact(&inputs.wp_id, job.job_id, policy.clone(), &mt_definitions);
        let run_ledger = init_run_ledger(&inputs.wp_id, job.job_id);
        write_json_atomic(&repo_root, &progress_abs, &progress)?;
        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
        (progress, run_ledger, false)
    };

    if !loaded_existing_state {
        submit_locus_register_mts(
            state,
            job,
            build_locus_register_mts_params(&inputs.wp_id, &policy, &mt_definitions)?,
        )
        .await?;
    }

    if loaded_existing_state && progress.status == ProgressStatus::Completed {
        return Ok(RunJobOutcome {
            state: JobState::Completed,
            status_reason: "completed".to_string(),
            output: Some(json!({
                "wp_id": inputs.wp_id,
                "mt_definitions_ref": mt_definitions_ref,
                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
            })),
            error_message: None,
        });
    }

    if loaded_existing_state && !names_a_chain {
        progress.current_state.active_model_level = resumed_default_level(
            &policy.escalation_chain,
            progress.current_state.active_model_level,
            progress.status == ProgressStatus::Paused,
        );
        progress.policy.escalation_chain = policy.escalation_chain.clone();
    }

    if loaded_existing_state && progress.status == ProgressStatus::Paused {
        resumed_from_pause_mt = progress.current_state.active_mt.clone();
        progress.status = ProgressStatus::InProgress;
        progress.updated_at = Utc::now();
        write_json_atomic(&repo_root, &progress_abs, &progress)?;
        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

        record_micro_task_event(
            state,
            FlightRecorderEventType::MicroTaskResumed,
            "FR-EVT-MT-008",
            "micro_task_resumed",
            trace_id,
            job.job_id,
            workflow_run_id,
            json!({ "wp_id": inputs.wp_id }),
        )
        .await;
    }

    if loaded_existing_state && progress.status == ProgressStatus::InProgress {
        let mut steps_recovered = 0u32;
        let mut steps_to_retry = 0u32;
        let mut steps_unconfirmed = 0u32;
        let mut unconfirmed = None;
        for step in run_ledger.steps.iter_mut() {
            if step.status != LedgerStepStatus::InProgress {
                continue;
            }
            // MT-208: only the canonical attempt record says what happened, never an output file.
            let Some(attempt_id) = step.attempt_id else {
                // Without a record nothing is known. The step is decided when the loop reaches it.
                steps_unconfirmed = steps_unconfirmed.saturating_add(1);
                continue;
            };
            let found =
                recovery::inspect(state, job.job_id, workflow_run_id, attempt_id).await?;
            let resume_at = match &found {
                recovery::StepState::NeverStarted { .. } => {
                    step.status = LedgerStepStatus::Pending;
                    step.error = Some("crash_recovery: never dispatched".to_string());
                    steps_to_retry = steps_to_retry.saturating_add(1);
                    None
                }
                recovery::StepState::Superseded => {
                    step.status = LedgerStepStatus::Failed;
                    step.error =
                        Some("crash_recovery: replaced by a retry that a person allowed".to_string());
                    None
                }
                recovery::StepState::Confirmed(attempt) => {
                    let output_rel = job_dir_rel
                        .join("step_outputs")
                        .join(&step.idempotency_key)
                        .join("output.json");
                    step.status = LedgerStepStatus::Completed;
                    step.output_artifact_ref = Some(artifact_handle_for_rel(&output_rel));
                    step.error = None;
                    steps_recovered = steps_recovered.saturating_add(1);
                    Some(&attempt.lineage)
                }
                recovery::StepState::ValidationRerun(attempt) => Some(&attempt.lineage),
                recovery::StepState::Unconfirmed(_) | recovery::StepState::ForeignOwner(_) => {
                    steps_unconfirmed = steps_unconfirmed.saturating_add(1);
                    unconfirmed = unconfirmed.or_else(|| recovery::StepRecovery::of(&found));
                    None
                }
            };
            // An iteration that the progress file lacks is replayed from its record, at its level.
            if let Some(lineage) = resume_at {
                let unpublished = progress.micro_tasks.iter().any(|m| {
                    m.mt_id == lineage.mt_id
                        && m.status != MTStatus::Completed
                        && !m.iterations.iter().any(|r| {
                            r.iteration == lineage.iteration
                                && r.escalation_level == lineage.escalation_level
                        })
                });
                if unpublished {
                    progress.current_state.active_mt = Some(lineage.mt_id.clone());
                    progress.current_state.active_model_level = lineage.escalation_level;
                }
            }
        }

        if steps_recovered > 0 || steps_to_retry > 0 || steps_unconfirmed > 0 {
            run_ledger.resume_point = run_ledger
                .steps
                .iter()
                .find(|s| {
                    matches!(
                        s.status,
                        LedgerStepStatus::Pending | LedgerStepStatus::Failed
                    )
                })
                .map(|s| s.step_id.clone());
            run_ledger.resume_reason = Some("crash_recovery".to_string());
            progress.updated_at = Utc::now();
            write_json_atomic(&repo_root, &progress_abs, &progress)?;
            write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

            let payload = json!({
                "workflow_run_id": workflow_run_id.to_string(),
                "job_id": job.job_id.to_string(),
                "from_state": "stalled",
                "to_state": "running",
                "reason": format!(
                    "micro_task_executor crash recovery: wp_id={} resume_point={:?} steps_recovered={} steps_to_retry={} steps_unconfirmed={}",
                    inputs.wp_id.as_str(),
                    run_ledger.resume_point.as_ref(),
                    steps_recovered,
                    steps_to_retry,
                    steps_unconfirmed
                ),
                "last_heartbeat_ts": progress.updated_at.to_rfc3339(),
                "threshold_secs": 0,
                "resume_point": run_ledger.resume_point,
                "steps_recovered": steps_recovered,
                "steps_to_retry": steps_to_retry,
                "steps_unconfirmed": steps_unconfirmed,
            });

            record_event_safely(
                state,
                FlightRecorderEvent::new(
                    FlightRecorderEventType::WorkflowRecovery,
                    FlightRecorderActor::System,
                    Uuid::now_v7(),
                    payload,
                )
                .with_job_id(job.job_id.to_string())
                .with_workflow_id(workflow_run_id.to_string()),
            )
            .await;
        }

        if let Some(step_recovery) = unconfirmed {
            return pause_for_step_recovery(
                state,
                job,
                workflow_run_id,
                &inputs.wp_id,
                locus_session_id.as_deref(),
                &repo_root,
                &job_dir_rel,
                &mt_definitions_ref,
                &mut progress,
                &run_ledger,
                step_recovery,
            )
            .await;
        }
    }

    if !loaded_existing_state {
        record_micro_task_event(
            state,
            FlightRecorderEventType::MicroTaskLoopStarted,
            "FR-EVT-MT-001",
            "micro_task_loop_started",
            trace_id,
            job.job_id,
            workflow_run_id,
            json!({
                "wp_id": inputs.wp_id,
                "total_mts": mt_definitions.len(),
                "execution_policy": serde_json::to_value(&policy).unwrap_or(json!({})),
                "mt_ids": mt_definitions.iter().map(|m| m.mt_id.clone()).collect::<Vec<_>>(),
                "execution_waves": execution_waves,
            }),
        )
        .await;
    }

    let mex_runtime = build_mex_runtime(state, &repo_root)?;

    for wave in &execution_waves {
        for mt_id in wave {
            let mt = mt_definitions
                .iter()
                .find(|m| m.mt_id == *mt_id)
                .ok_or_else(|| {
                    WorkflowError::Terminal(format!("missing mt_definition for {mt_id}"))
                })?;
            let mt_progress_index = progress
                .micro_tasks
                .iter()
                .position(|m| m.mt_id == *mt_id)
                .ok_or_else(|| {
                    WorkflowError::Terminal(format!("missing progress entry for {mt_id}"))
                })?;
            let continuing_active_mt =
                progress.current_state.active_mt.as_deref() == Some(mt_id.as_str());

            let current_mt_status = progress.micro_tasks[mt_progress_index].status;
            if matches!(current_mt_status, MTStatus::Completed | MTStatus::Skipped) {
                record_micro_task_event(
                    state,
                    FlightRecorderEventType::MicroTaskSkipped,
                    "FR-EVT-MT-016",
                    "micro_task_skipped",
                    trace_id,
                    job.job_id,
                    workflow_run_id,
                    json!({ "wp_id": inputs.wp_id, "mt_id": mt.mt_id }),
                )
                .await;
                continue;
            }

            let resuming_this_mt = resumed_from_pause_mt.as_deref() == Some(mt_id.as_str());
            if resuming_this_mt {
                if let Some(pending_gate) = progress.current_state.pending_gov_gate.clone() {
                    if pending_gate.mt_id == mt.mt_id {
                        let decision = load_governance_decision_artifact(
                            &runtime_paths,
                            &pending_gate.decision_id,
                        )?;
                        let decision_abs = runtime_paths
                            .governance_decision_path(pending_gate.decision_id.as_str());
                        let decision_artifact = runtime_artifact_handle_for_abs_path(
                            runtime_paths.workspace_root(),
                            &decision_abs,
                            &format!("gov_decision:{}", pending_gate.decision_id),
                        )?;

                        emit_gov_human_intervention_received(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![decision_artifact.canonical_id()]),
                        )
                        .await?;

                        if pending_gate.final_model_level > 0
                            && !matches!(policy.drop_back_strategy, DropBackStrategy::Never)
                        {
                            record_micro_task_event(
                                state,
                                FlightRecorderEventType::MicroTaskDropBack,
                                "FR-EVT-MT-014",
                                "micro_task_drop_back",
                                trace_id,
                                job.job_id,
                                workflow_run_id,
                                json!({
                                    "wp_id": inputs.wp_id,
                                    "from_level": pending_gate.final_model_level,
                                    "to_level": 0
                                }),
                            )
                            .await;

                            progress.current_state.total_drop_backs =
                                progress.current_state.total_drop_backs.saturating_add(1);
                            progress.current_state.active_model_level = 0;
                        }

                        progress.micro_tasks[mt_progress_index].status = MTStatus::Completed;
                        progress.micro_tasks[mt_progress_index].final_iteration =
                            Some(pending_gate.final_iteration);
                        progress.micro_tasks[mt_progress_index].final_model_level =
                            Some(pending_gate.final_model_level);
                        progress.current_state.active_mt = None;
                        progress.current_state.pending_gov_gate = None;
                        progress.updated_at = Utc::now();
                        refresh_aggregate_stats(&mut progress);
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                        maybe_submit_locus_unbind_session(
                            state,
                            job,
                            build_locus_unbind_session_params(
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                locus_session_id.as_deref(),
                                "completed",
                            ),
                        )
                        .await?;
                        submit_locus_complete_mt(
                            state,
                            job,
                            locus::LocusCompleteMtParams {
                                wp_id: inputs.wp_id.clone(),
                                mt_id: mt.mt_id.clone(),
                                final_iteration: pending_gate.final_iteration,
                            },
                        )
                        .await?;

                        record_micro_task_event(
                            state,
                            FlightRecorderEventType::MicroTaskComplete,
                            "FR-EVT-MT-004",
                            "micro_task_complete",
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            json!({ "wp_id": inputs.wp_id, "mt_id": mt.mt_id }),
                        )
                        .await;

                        emit_gov_decision_applied(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![decision_artifact.canonical_id()]),
                        )
                        .await?;

                        resumed_from_pause_mt = None;
                        continue;
                    }
                }
            }
            if policy.pause_points.iter().any(|p| p == mt_id) && !resuming_this_mt {
                record_micro_task_event(
                    state,
                    FlightRecorderEventType::MicroTaskPauseRequested,
                    "FR-EVT-MT-007",
                    "micro_task_pause_requested",
                    trace_id,
                    job.job_id,
                    workflow_run_id,
                    json!({ "wp_id": inputs.wp_id, "mt_id": mt.mt_id }),
                )
                .await;

                if automation_level.is_locked() {
                    let target_ref =
                        micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                    let (decision, artifact) = create_gov_decision_and_emit_created(
                        state,
                        &runtime_paths,
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        inputs.wp_id.as_str(),
                        Some(mt.mt_id.as_str()),
                        automation_level,
                        GOV_GATE_TYPE_HUMAN_INTERVENTION,
                        target_ref.as_str(),
                        GovernanceDecisionOutcome::Defer,
                        1.0,
                        "locked_fail_closed:pause_point",
                        None,
                        None,
                        None,
                    )
                    .await?;

                    emit_gov_decision_applied(
                        state,
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        inputs.wp_id.as_str(),
                        Some(mt.mt_id.as_str()),
                        automation_level,
                        &decision,
                        Some(vec![artifact.canonical_id()]),
                    )
                    .await?;

                    progress.status = ProgressStatus::Failed;
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                    return Ok(RunJobOutcome {
                        state: JobState::Failed,
                        status_reason: "locked_fail_closed".to_string(),
                        output: Some(json!({
                            "wp_id": inputs.wp_id,
                            "reason": "pause_point",
                            "mt_id": mt.mt_id,
                            "decision_id": decision.decision_id,
                            "mt_definitions_ref": mt_definitions_ref,
                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                        })),
                        error_message: Some("LOCKED fail-closed".to_string()),
                    });
                }

                progress.status = ProgressStatus::Paused;
                progress.current_state.active_mt = Some(mt_id.clone());
                progress.updated_at = Utc::now();
                run_ledger.resume_reason = Some(format!("pause_point:{}", mt.mt_id));
                write_json_atomic(&repo_root, &progress_abs, &progress)?;
                write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                return Ok(RunJobOutcome {
                    state: JobState::AwaitingUser,
                    status_reason: "paused_user_gate".to_string(),
                    output: Some(json!({
                        "wp_id": inputs.wp_id,
                        "reason": "pause_point",
                        "mt_id": mt.mt_id,
                        "mt_definitions_ref": mt_definitions_ref,
                        "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                        "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                    })),
                    error_message: None,
                });
            }
            if resuming_this_mt {
                resumed_from_pause_mt = None;
            }

            if !continuing_active_mt {
                progress.current_state.active_model_level = 0;
            }
            // A chain without a local model stops before its first step, so nothing is started yet.
            let mut needs_locus_start = !matches!(current_mt_status, MTStatus::InProgress)
                || progress.micro_tasks[mt_progress_index].iterations.is_empty();

            progress.micro_tasks[mt_progress_index].status = MTStatus::InProgress;
            progress.current_state.active_mt = Some(mt_id.clone());
            progress.updated_at = Utc::now();
            write_json_atomic(&repo_root, &progress_abs, &progress)?;

            let mut escalation_level: u32 = progress.current_state.active_model_level;
            let mut false_completion_streak: u32 = 0;
            let mut iteration: u32 = progress.micro_tasks[mt_progress_index]
                .iterations
                .iter()
                .filter(|r| r.escalation_level == escalation_level)
                .map(|r| r.iteration)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            if iteration == 0 {
                iteration = 1;
            }
            // A passed iteration of a micro task that is not completed lost its publication. It is
            // replayed from its record, not asked again.
            if let Some(last) = progress.micro_tasks[mt_progress_index].iterations.last() {
                if last.escalation_level == escalation_level
                    && last.outcome == IterationOutcome::Success
                {
                    iteration = last.iteration;
                }
            }

            let mut pending_model_swap: Option<PendingModelSwapV0_4> = None;
            let mut needs_locus_bind = true;

            loop {
                if progress.current_state.total_iterations >= policy.max_total_iterations {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskHardGate,
                        "FR-EVT-MT-006",
                        "micro_task_hard_gate",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({ "wp_id": inputs.wp_id, "reason": "max_total_iterations", "mt_id": mt.mt_id }),
                    )
                    .await;

                    if automation_level.is_locked() {
                        let target_ref =
                            micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                        let (decision, artifact) = create_gov_decision_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            GOV_GATE_TYPE_HUMAN_INTERVENTION,
                            target_ref.as_str(),
                            GovernanceDecisionOutcome::Defer,
                            1.0,
                            "locked_fail_closed:max_total_iterations",
                            None,
                            None,
                            None,
                        )
                        .await?;

                        emit_gov_decision_applied(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![artifact.canonical_id()]),
                        )
                        .await?;

                        progress.status = ProgressStatus::Failed;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                        maybe_submit_locus_unbind_session(
                            state,
                            job,
                            build_locus_unbind_session_params(
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                locus_session_id.as_deref(),
                                "locked_fail_closed",
                            ),
                        )
                        .await?;

                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "locked_fail_closed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "max_total_iterations",
                                "mt_id": mt.mt_id,
                                "decision_id": decision.decision_id,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: Some("LOCKED fail-closed".to_string()),
                        });
                    }

                    progress.status = ProgressStatus::Paused;
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                    maybe_submit_locus_unbind_session(
                        state,
                        job,
                        build_locus_unbind_session_params(
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            locus_session_id.as_deref(),
                            "paused_hard_gate",
                        ),
                    )
                    .await?;

                    return Ok(RunJobOutcome {
                        state: JobState::AwaitingUser,
                        status_reason: "paused_hard_gate".to_string(),
                        output: Some(json!({
                            "wp_id": inputs.wp_id,
                            "reason": "max_total_iterations",
                            "mt_definitions_ref": mt_definitions_ref,
                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                        })),
                        error_message: None,
                    });
                }

                let elapsed_ms = Utc::now()
                    .signed_duration_since(progress.created_at)
                    .num_milliseconds()
                    .max(0) as u64;
                if elapsed_ms >= policy.max_duration_ms {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskHardGate,
                        "FR-EVT-MT-006",
                        "micro_task_hard_gate",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({ "wp_id": inputs.wp_id, "reason": "max_duration", "mt_id": mt.mt_id }),
                    )
                    .await;

                    if automation_level.is_locked() {
                        let target_ref =
                            micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                        let (decision, artifact) = create_gov_decision_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            GOV_GATE_TYPE_HUMAN_INTERVENTION,
                            target_ref.as_str(),
                            GovernanceDecisionOutcome::Defer,
                            1.0,
                            "locked_fail_closed:max_duration",
                            None,
                            None,
                            None,
                        )
                        .await?;

                        emit_gov_decision_applied(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![artifact.canonical_id()]),
                        )
                        .await?;

                        progress.status = ProgressStatus::Failed;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                        maybe_submit_locus_unbind_session(
                            state,
                            job,
                            build_locus_unbind_session_params(
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                locus_session_id.as_deref(),
                                "locked_fail_closed",
                            ),
                        )
                        .await?;

                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "locked_fail_closed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "max_duration",
                                "mt_id": mt.mt_id,
                                "decision_id": decision.decision_id,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: Some("LOCKED fail-closed".to_string()),
                        });
                    }

                    progress.status = ProgressStatus::Paused;
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                    maybe_submit_locus_unbind_session(
                        state,
                        job,
                        build_locus_unbind_session_params(
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            locus_session_id.as_deref(),
                            "paused_hard_gate",
                        ),
                    )
                    .await?;

                    return Ok(RunJobOutcome {
                        state: JobState::AwaitingUser,
                        status_reason: "paused_hard_gate".to_string(),
                        output: Some(json!({
                            "wp_id": inputs.wp_id,
                            "reason": "max_duration",
                            "mt_definitions_ref": mt_definitions_ref,
                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                        })),
                        error_message: None,
                    });
                }

                let Some(level_cfg) = policy.escalation_chain.get(escalation_level as usize) else {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskHardGate,
                        "FR-EVT-MT-006",
                        "micro_task_hard_gate",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({
                            "wp_id": inputs.wp_id,
                            "reason": "escalation_exhausted",
                            "mt_id": mt.mt_id,
                            "from_level": escalation_level,
                        }),
                    )
                    .await;

                    if automation_level.is_locked() {
                        let target_ref =
                            micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                        let (decision, artifact) = create_gov_decision_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            GOV_GATE_TYPE_HUMAN_INTERVENTION,
                            target_ref.as_str(),
                            GovernanceDecisionOutcome::Defer,
                            1.0,
                            "locked_fail_closed:escalation_exhausted",
                            None,
                            None,
                            None,
                        )
                        .await?;

                        emit_gov_decision_applied(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![artifact.canonical_id()]),
                        )
                        .await?;

                        progress.status = ProgressStatus::Failed;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                        maybe_submit_locus_unbind_session(
                            state,
                            job,
                            build_locus_unbind_session_params(
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                locus_session_id.as_deref(),
                                "locked_fail_closed",
                            ),
                        )
                        .await?;

                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "locked_fail_closed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "escalation_exhausted",
                                "mt_id": mt.mt_id,
                                "decision_id": decision.decision_id,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: Some("LOCKED fail-closed".to_string()),
                        });
                    }

                    progress.status = ProgressStatus::Paused;
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                    maybe_submit_locus_unbind_session(
                        state,
                        job,
                        build_locus_unbind_session_params(
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            locus_session_id.as_deref(),
                            "paused_hard_gate",
                        ),
                    )
                    .await?;

                    return Ok(RunJobOutcome {
                        state: JobState::AwaitingUser,
                        status_reason: "paused_hard_gate".to_string(),
                        output: Some(json!({
                            "wp_id": inputs.wp_id,
                            "reason": "escalation_exhausted",
                            "mt_definitions_ref": mt_definitions_ref,
                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                        })),
                        error_message: None,
                    });
                };

                if level_cfg.is_cloud && !policy.cloud_escalation_allowed {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskHardGate,
                        "FR-EVT-MT-006",
                        "micro_task_hard_gate",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({
                            "wp_id": inputs.wp_id,
                            "reason": "cloud_escalation_disallowed",
                            "mt_id": mt.mt_id,
                            "from_level": escalation_level,
                        }),
                    )
                    .await;

                    let denied_request_id = Uuid::now_v7().to_string();
                    record_event_safely(
                        state,
                        FlightRecorderEvent::new(
                            FlightRecorderEventType::CloudEscalationDenied,
                            FlightRecorderActor::System,
                            trace_id,
                            json!({
                                "type": "cloud_escalation_denied",
                                "request_id": denied_request_id,
                                "reason": "cloud_escalation_disallowed",
                                "requested_model_id": level_cfg.model_id.clone(),
                                "wp_id": inputs.wp_id,
                                "mt_id": mt.mt_id,
                                "outcome": "denied",
                            }),
                        )
                        .with_job_id(job.job_id.to_string())
                        .with_workflow_id(workflow_run_id.to_string()),
                    )
                    .await;

                    if automation_level.is_locked() {
                        let target_ref =
                            micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                        let (decision, artifact) = create_gov_decision_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            GOV_GATE_TYPE_CLOUD_ESCALATION,
                            target_ref.as_str(),
                            GovernanceDecisionOutcome::Reject,
                            1.0,
                            "locked_cloud_escalation_denied",
                            None,
                            None,
                            None,
                        )
                        .await?;

                        emit_gov_decision_applied(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![artifact.canonical_id()]),
                        )
                        .await?;

                        progress.status = ProgressStatus::Failed;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                        maybe_submit_locus_unbind_session(
                            state,
                            job,
                            build_locus_unbind_session_params(
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                locus_session_id.as_deref(),
                                "locked_fail_closed",
                            ),
                        )
                        .await?;

                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "locked_fail_closed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "cloud_escalation_disallowed",
                                "mt_id": mt.mt_id,
                                "decision_id": decision.decision_id,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: Some("LOCKED fail-closed".to_string()),
                        });
                    }

                    progress.status = ProgressStatus::Paused;
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                    maybe_submit_locus_unbind_session(
                        state,
                        job,
                        build_locus_unbind_session_params(
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            locus_session_id.as_deref(),
                            "paused_hard_gate",
                        ),
                    )
                    .await?;

                    return Ok(RunJobOutcome {
                        state: JobState::AwaitingUser,
                        status_reason: "paused_hard_gate".to_string(),
                        output: Some(json!({
                            "wp_id": inputs.wp_id,
                            "reason": "cloud_escalation_disallowed",
                            "mt_definitions_ref": mt_definitions_ref,
                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                        })),
                        error_message: None,
                    });
                }

                if level_cfg.is_hard_gate || level_cfg.model_id == "HARD_GATE" {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskHardGate,
                        "FR-EVT-MT-006",
                        "micro_task_hard_gate",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({
                            "wp_id": inputs.wp_id,
                            "reason": "escalation_exhausted",
                            "mt_id": mt.mt_id,
                            "from_level": escalation_level,
                        }),
                    )
                    .await;

                    if automation_level.is_locked() {
                        let target_ref =
                            micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                        let (decision, artifact) = create_gov_decision_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            GOV_GATE_TYPE_HUMAN_INTERVENTION,
                            target_ref.as_str(),
                            GovernanceDecisionOutcome::Defer,
                            1.0,
                            "locked_fail_closed:hard_gate",
                            None,
                            None,
                            None,
                        )
                        .await?;

                        emit_gov_decision_applied(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![artifact.canonical_id()]),
                        )
                        .await?;

                        progress.status = ProgressStatus::Failed;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                        maybe_submit_locus_unbind_session(
                            state,
                            job,
                            build_locus_unbind_session_params(
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                locus_session_id.as_deref(),
                                "locked_fail_closed",
                            ),
                        )
                        .await?;

                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "locked_fail_closed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "escalation_exhausted",
                                "mt_id": mt.mt_id,
                                "decision_id": decision.decision_id,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: Some("LOCKED fail-closed".to_string()),
                        });
                    }

                    progress.status = ProgressStatus::Paused;
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                    maybe_submit_locus_unbind_session(
                        state,
                        job,
                        build_locus_unbind_session_params(
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            locus_session_id.as_deref(),
                            "paused_hard_gate",
                        ),
                    )
                    .await?;

                    return Ok(RunJobOutcome {
                        state: JobState::AwaitingUser,
                        status_reason: "paused_hard_gate".to_string(),
                        output: Some(json!({
                            "wp_id": inputs.wp_id,
                            "reason": "escalation_exhausted",
                            "mt_definitions_ref": mt_definitions_ref,
                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                        })),
                        error_message: None,
                    });
                }

                let model_id = level_cfg.model_id.clone();
                let lora_id = level_cfg.lora_id.clone();

                // MT-208: the canonical attempt record decides whether this step may ask the model.
                let step_id = format!("{}_iter-{:03}", mt.mt_id, iteration);
                let found = recovery::find(
                    state,
                    job.job_id,
                    workflow_run_id,
                    &mt.mt_id,
                    escalation_level,
                    iteration,
                )
                .await?;
                if let Some(step_recovery) = recovery::StepRecovery::of(&found) {
                    return pause_for_step_recovery(
                        state,
                        job,
                        workflow_run_id,
                        &inputs.wp_id,
                        locus_session_id.as_deref(),
                        &repo_root,
                        &job_dir_rel,
                        &mt_definitions_ref,
                        &mut progress,
                        &run_ledger,
                        step_recovery,
                    )
                    .await;
                }
                let (replay, generation, confirmed) = match found {
                    recovery::StepState::Confirmed(attempt) => (Some(attempt), 0, true),
                    recovery::StepState::ValidationRerun(attempt) => (Some(attempt), 0, false),
                    recovery::StepState::NeverStarted { generation } => (None, generation, false),
                    _ => {
                        return Err(WorkflowError::Terminal(format!(
                            "HSK-500-WORKFLOW-STEP-STATE: {step_id}"
                        )))
                    }
                };
                // The files say the step was asked already, and no record says how that ended.
                let dispatched_without_record = replay.is_none()
                    && generation == 0
                    && (run_ledger.steps.iter().any(|s| {
                        s.step_id == step_id
                            && s.status == LedgerStepStatus::InProgress
                            && s.attempt_id.is_none()
                    }) || progress.micro_tasks[mt_progress_index]
                        .iterations
                        .iter()
                        .any(|r| {
                            r.iteration == iteration && r.escalation_level == escalation_level
                        }));

                // Asked before the first call, and again after a resume: a restart of the app
                // changes the local model ids. Without a local catalogue nothing is known here.
                let refusal = model_catalog
                    .as_deref()
                    .filter(|_| replay.is_none())
                    .and_then(|catalog| {
                        micro_task_model_refusal(Some(catalog), &model_id, level_cfg.is_cloud)
                    });
                if let Some(refusal) = refusal {
                    progress.status = ProgressStatus::Failed;
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                    maybe_submit_locus_unbind_session(
                        state,
                        job,
                        build_locus_unbind_session_params(
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            locus_session_id.as_deref(),
                            "model_not_available",
                        ),
                    )
                    .await?;

                    return Ok(RunJobOutcome {
                        state: JobState::Failed,
                        status_reason: "model_not_available".to_string(),
                        error_message: Some(format!(
                            "{refusal}. Name a loaded model in execution_policy.escalation_chain."
                        )),
                        output: Some(json!({
                            "wp_id": inputs.wp_id,
                            "reason": refusal,
                            "mt_definitions_ref": mt_definitions_ref,
                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                        })),
                    });
                }

                if needs_locus_start {
                    submit_locus_start_mt(
                        state,
                        job,
                        locus::LocusStartMtParams {
                            wp_id: inputs.wp_id.clone(),
                            mt_id: mt.mt_id.clone(),
                            model_id: model_id.clone(),
                            lora_id: lora_id.clone(),
                            escalation_level,
                        },
                    )
                    .await?;
                    needs_locus_start = false;
                }
                if needs_locus_bind {
                    maybe_submit_locus_bind_session(
                        state,
                        job,
                        build_locus_bind_session_params(
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            locus_session_id.as_deref(),
                            model_id.as_str(),
                            lora_id.as_deref(),
                            escalation_level,
                        ),
                    )
                    .await?;
                    needs_locus_bind = false;
                }

                record_micro_task_event(
                    state,
                    FlightRecorderEventType::MicroTaskLoraSelection,
                    "FR-EVT-MT-013",
                    "micro_task_lora_selection",
                    trace_id,
                    job.job_id,
                    workflow_run_id,
                    json!({
                        "wp_id": inputs.wp_id,
                        "mt_id": mt.mt_id,
                        "iteration": iteration,
                        "model_id": model_id.clone(),
                    }),
                )
                .await;

                let context_snapshot_id = replay
                    .as_ref()
                    .map_or_else(Uuid::now_v7, |attempt| attempt.lineage.context_snapshot_id);

                // -------------------------------------------------------------------------
                // Â§2.6.6.8.8 MT Context Compilation (ACE-integrated; PromptEnvelope + Snapshot)
                // -------------------------------------------------------------------------

                let mut mt_files: Vec<String> = mt
                    .files
                    .read
                    .iter()
                    .chain(mt.files.modify.iter())
                    .cloned()
                    .collect();
                mt_files.sort();
                mt_files.dedup();

                let system_rules_budget = 300u32;
                let iteration_context_budget = 200u32;
                let mt_definition_budget = 500u32;
                let previous_output_budget = if iteration > 1 { 200u32 } else { 0u32 };

                let mut file_contents_budget = mt
                    .token_budget
                    .saturating_sub(system_rules_budget)
                    .saturating_sub(iteration_context_budget)
                    .saturating_sub(mt_definition_budget)
                    .saturating_sub(previous_output_budget);

                let completed_mts = progress
                    .micro_tasks
                    .iter()
                    .filter(|m| matches!(m.status, MTStatus::Completed))
                    .count();
                let total_mts = progress.micro_tasks.len();

                let previous_iter = progress.micro_tasks[mt_progress_index].iterations.last();
                let previous_outcome = previous_iter
                    .map(|r| match r.outcome {
                        IterationOutcome::Success => "SUCCESS",
                        IterationOutcome::Retry => "RETRY",
                        IterationOutcome::Escalate => "ESCALATE",
                        IterationOutcome::Blocked => "BLOCKED",
                        IterationOutcome::Skipped => "SKIPPED",
                    })
                    .unwrap_or("FIRST_ATTEMPT");
                let previous_error = previous_iter
                    .and_then(|r| r.error_summary.clone())
                    .unwrap_or_default();
                let previous_output_summary = if iteration > 1 {
                    previous_output_summary_for_mt(
                        &repo_root,
                        &run_ledger,
                        &mt.mt_id,
                        previous_output_budget,
                    )
                    .unwrap_or_default()
                } else {
                    String::new()
                };

                let system_rules_raw = r#"Follow the Work Packet scope and only modify allowed files.
Do NOT output <mt_complete> unless ALL done criteria are satisfied with concrete file:line evidence.
The completion claim is untrusted; validations will be run after completion is claimed."#;
                let (system_rules, _) =
                    truncate_to_token_budget(system_rules_raw, system_rules_budget);

                let iteration_context_raw = format!(
                    r#"**Loop:** Iteration {iteration} of {max_iterations}
**MT:** {mt_id} - {mt_name}
**Model:** {model_id} {lora_info}
**Escalation Level:** {level} of {max_level}

**Previous Outcome:** {previous_outcome}
{previous_error_block}

**Overall Progress:** {completed_mts} of {total_mts} MTs complete"#,
                    iteration = iteration,
                    max_iterations = policy.max_iterations_per_mt,
                    mt_id = mt.mt_id,
                    mt_name = mt.name,
                    model_id = model_id,
                    lora_info = lora_id
                        .as_deref()
                        .map(|l| format!("+ LoRA: {l}"))
                        .unwrap_or_default(),
                    level = escalation_level,
                    max_level = policy.escalation_chain.len().saturating_sub(1),
                    previous_outcome = previous_outcome,
                    previous_error_block = if previous_error.trim().is_empty() {
                        String::new()
                    } else {
                        format!("**Previous Error:**\n```\n{previous_error}\n```")
                    },
                    completed_mts = completed_mts,
                    total_mts = total_mts
                );
                let (iteration_context, _) =
                    truncate_to_token_budget(&iteration_context_raw, iteration_context_budget);

                let mut mt_definition_raw = String::new();
                mt_definition_raw.push_str("### Scope\n");
                mt_definition_raw.push_str(mt.scope.trim());
                mt_definition_raw.push_str("\n\n### Actions (in order)\n");
                for (idx, action) in mt.actions.iter().enumerate() {
                    mt_definition_raw.push_str(&format!("{}. {}\n", idx + 1, action));
                }
                mt_definition_raw.push_str("\n### Done Criteria\n");
                for criterion in &mt.done {
                    mt_definition_raw.push_str(&format!("- [ ] {}\n", criterion.description));
                }
                mt_definition_raw.push_str("\n### Verification Commands\n");
                for spec in &mt.verify {
                    mt_definition_raw.push_str(&format!("- `{}`\n", spec.command));
                }
                if let Some(notes) = mt.notes.as_deref() {
                    if !notes.trim().is_empty() {
                        mt_definition_raw.push_str("\n### Notes\n");
                        mt_definition_raw.push_str(notes.trim());
                        mt_definition_raw.push('\n');
                    }
                }
                let (mt_definition, _) =
                    truncate_to_token_budget(&mt_definition_raw, mt_definition_budget);

                let completion_protocol = format!(
                    r#"<mt_complete>
MT_ID: {mt_id}
EVIDENCE:
- "{{done_criterion}}" -> {{file}}:{{line_start}}-{{line_end}}
[one line per done criterion]
</mt_complete>

<blocked>
REASON: {{specific reason}}
NEED: {{what you need to unblock}}
</blocked>"#,
                    mt_id = mt.mt_id
                );

                let mut warnings: Vec<String> = Vec::new();
                let mut selected_files: Vec<MtContextFile> = Vec::new();
                let mut candidate_source_refs: Vec<SourceRef> = Vec::new();

                let query_text = build_mt_context_query_text(mt);
                let query_terms = build_mt_context_query_terms(&query_text);
                let max_shadow_results = 10usize;
                let neighbor_lines = 20usize;

                let mut query_plan = QueryPlan::new(
                    query_text,
                    QueryKind::Transform,
                    "mt_context_compilation".to_string(),
                )
                .with_default_route();
                query_plan.determinism_mode = DeterminismMode::Replay;
                query_plan.budgets.max_total_evidence_tokens = file_contents_budget.max(1);
                query_plan.budgets.max_snippets_per_source = max_shadow_results as u32;
                query_plan.budgets.max_snippets_total = (mt_files.len() as u32)
                    .saturating_mul(max_shadow_results as u32)
                    .max(1);
                query_plan.budgets.max_candidates_total = (mt_files.len() as u32).max(1);
                query_plan.budgets.max_read_tokens = 500;
                let request_id = query_plan.plan_id.to_string();

                let mut retrieval_trace = RetrievalTrace::new(&query_plan);
                retrieval_trace.route_taken.push(RouteTaken {
                    store: StoreKind::ContextPacks,
                    reason: "context_packs:attempt".to_string(),
                    cache_hit: Some(false),
                });
                retrieval_trace.route_taken.push(RouteTaken {
                    store: StoreKind::ShadowWsLexical,
                    reason: "shadow_ws_lexical:deterministic_chunks".to_string(),
                    cache_hit: Some(false),
                });

                let context_pack_builder_config = default_context_pack_builder_config_v1();
                let context_pack_builder_config_hash =
                    context_pack_builder_config_hash_v1(&context_pack_builder_config);

                let regen_capability_id = "context_packs.regen";
                let regen_capability_allowed = match state
                    .capability_registry
                    .profile_can(&job.capability_profile_id, regen_capability_id)
                {
                    Ok(true) => {
                        log_capability_check(state, job, regen_capability_id, "allow", trace_id)
                            .await;
                        true
                    }
                    Ok(false) => {
                        log_capability_check(state, job, regen_capability_id, "deny", trace_id)
                            .await;
                        false
                    }
                    Err(err) => {
                        log_capability_check(state, job, regen_capability_id, "deny", trace_id)
                            .await;
                        warnings.push(format!("context_pack:regen_capability_error:{err}"));
                        false
                    }
                };

                let context_pack_policy = ContextPackFreshnessPolicyV1 {
                    regen_allowed: policy.context_pack_policy.regen_allowed
                        && policy.context_pack_policy.human_consent_obtained
                        && regen_capability_allowed,
                    regen_required: policy.context_pack_policy.regen_required,
                };

                if policy.context_pack_policy.regen_allowed
                    && !policy.context_pack_policy.human_consent_obtained
                {
                    let w = "context_pack:regen_denied:consent_missing".to_string();
                    warnings.push(w.clone());
                    retrieval_trace.warnings.push(w);
                }

                if policy.context_pack_policy.regen_allowed
                    && policy.context_pack_policy.human_consent_obtained
                    && !regen_capability_allowed
                {
                    let w = "context_pack:regen_denied:capability".to_string();
                    warnings.push(w.clone());
                    retrieval_trace.warnings.push(w);
                }

                let mut context_pack_used = 0u32;
                let mut context_pack_fallback = 0u32;
                let mut context_pack_records: Vec<ContextPackRecord> = Vec::new();

                let per_file_budget = if mt_files.is_empty() {
                    0u32
                } else {
                    (file_contents_budget / (mt_files.len() as u32)).max(64)
                };
                // WAIVER [CX-573E]: Instant::now() for observability (retrieval duration metrics).
                let retrieval_start = std::time::Instant::now();
                for path in &mt_files {
                    if file_contents_budget == 0 {
                        warnings.push("file_contents_budget exhausted".to_string());
                        break;
                    }

                    let allowance = file_contents_budget.min(per_file_budget);

                    let abs = repo_root.join(PathBuf::from(path));
                    let bytes = match fs::read(&abs) {
                        Ok(bytes) => bytes,
                        Err(_) => {
                            let warning = format!("missing_or_unreadable_file:{path}");
                            warnings.push(warning.clone());
                            retrieval_trace.warnings.push(warning);
                            continue;
                        }
                    };

                    let source_hash = sha256_hex(&bytes);
                    let source_id = deterministic_uuid_for_str(path);
                    let source_ref = SourceRef::new(source_id, source_hash.clone());

                    let pack_outcome = retrieve_context_pack_for_source(
                        &repo_root,
                        path,
                        source_ref.clone(),
                        &bytes,
                        &query_terms,
                        max_shadow_results,
                        allowance,
                        query_plan.budgets.max_read_tokens,
                        &context_pack_builder_config,
                        &context_pack_builder_config_hash,
                        &context_pack_policy,
                    )?;

                    let outcome = match pack_outcome {
                        ContextPackOutcome::Selected(selection) => {
                            if selection.file.token_estimate == 0 {
                                let warning = format!("context_pack:empty_snippet:{path}");
                                warnings.push(warning.clone());
                                retrieval_trace.warnings.push(warning);
                            } else {
                                context_pack_used = context_pack_used.saturating_add(1);
                                context_pack_records.push(selection.record.clone());

                                let mut scores = CandidateScores::default();
                                scores.pack = Some(1.0);
                                scores.lexical = Some(selection.match_score as f64);

                                retrieval_trace
                                    .candidates
                                    .push(RetrievalCandidate::from_source(
                                        selection.source_ref.clone(),
                                        StoreKind::ContextPacks,
                                        scores.clone(),
                                    ));

                                retrieval_trace.selected.push(SelectedEvidence {
                                    candidate_ref: CandidateRef::Source(
                                        selection.source_ref.clone(),
                                    ),
                                    final_rank: retrieval_trace.selected.len() as u32,
                                    final_score: selection.match_score as f64,
                                    why: "mt_context_compilation_context_pack".to_string(),
                                });

                                if selection.file.truncated {
                                    retrieval_trace.truncation_flags.push(format!(
                                        "truncated:{}",
                                        selection.source_ref.source_id
                                    ));
                                }

                                retrieval_trace.spans.extend(selection.spans.clone());
                                for w in selection.warnings {
                                    warnings.push(w.clone());
                                    retrieval_trace.warnings.push(w);
                                }

                                candidate_source_refs.push(selection.source_ref);
                                file_contents_budget = file_contents_budget
                                    .saturating_sub(selection.file.token_estimate);
                                selected_files.push(selection.file);
                                continue;
                            }
                            retrieve_shadow_ws_lexical_for_file(
                                path,
                                source_ref.clone(),
                                &bytes,
                                &query_terms,
                                max_shadow_results,
                                neighbor_lines,
                                allowance,
                                query_plan.budgets.max_read_tokens,
                            )?
                        }
                        ContextPackOutcome::Fallback(fallback) => {
                            context_pack_fallback = context_pack_fallback.saturating_add(1);
                            for w in &fallback.warnings {
                                warnings.push(w.clone());
                                retrieval_trace.warnings.push(w.clone());
                            }

                            if fallback.pack_id.is_some() {
                                let mut scores = CandidateScores::default();
                                scores.pack = Some(0.0);
                                retrieval_trace
                                    .candidates
                                    .push(RetrievalCandidate::from_source(
                                        fallback.source_ref.clone(),
                                        StoreKind::ContextPacks,
                                        scores,
                                    ));
                            }

                            retrieve_shadow_ws_lexical_for_file(
                                path,
                                source_ref.clone(),
                                &bytes,
                                &query_terms,
                                max_shadow_results,
                                neighbor_lines,
                                allowance,
                                query_plan.budgets.max_read_tokens,
                            )?
                        }
                        ContextPackOutcome::Skipped { warning } => {
                            warnings.push(warning.clone());
                            retrieval_trace.warnings.push(warning);
                            continue;
                        }
                    };

                    match outcome {
                        ShadowWsLexicalOutcome::Skipped { warning } => {
                            warnings.push(warning.clone());
                            retrieval_trace.warnings.push(warning);
                            continue;
                        }
                        ShadowWsLexicalOutcome::Selected(selection) => {
                            if selection.file.token_estimate == 0 {
                                warnings.push(format!("shadow_ws_lexical:empty_snippet:{path}"));
                                retrieval_trace
                                    .warnings
                                    .push(format!("shadow_ws_lexical:empty_snippet:{path}"));
                                continue;
                            }

                            let mut scores = CandidateScores::default();
                            scores.lexical = Some(selection.match_score as f64);

                            retrieval_trace
                                .candidates
                                .push(RetrievalCandidate::from_source(
                                    selection.source_ref.clone(),
                                    StoreKind::ShadowWsLexical,
                                    scores.clone(),
                                ));

                            retrieval_trace.selected.push(SelectedEvidence {
                                candidate_ref: CandidateRef::Source(selection.source_ref.clone()),
                                final_rank: retrieval_trace.selected.len() as u32,
                                final_score: selection.match_score as f64,
                                why: "mt_context_compilation_shadow_ws_lexical".to_string(),
                            });

                            if selection.file.truncated {
                                retrieval_trace
                                    .truncation_flags
                                    .push(format!("truncated:{}", selection.source_ref.source_id));
                            }

                            retrieval_trace.spans.extend(selection.spans.clone());
                            for w in selection.warnings {
                                warnings.push(w.clone());
                                retrieval_trace.warnings.push(w);
                            }

                            candidate_source_refs.push(selection.source_ref);
                            file_contents_budget =
                                file_contents_budget.saturating_sub(selection.file.token_estimate);
                            selected_files.push(selection.file);
                        }
                    }
                }

                if let Some(route) = retrieval_trace
                    .route_taken
                    .iter_mut()
                    .find(|r| r.store == StoreKind::ContextPacks)
                {
                    route.reason = format!(
                        "context_packs:used={} fallback={} regen_allowed={} regen_required={}",
                        context_pack_used,
                        context_pack_fallback,
                        context_pack_policy.regen_allowed,
                        context_pack_policy.regen_required
                    );
                    route.cache_hit = Some(context_pack_used > 0);
                }
                let retrieval_elapsed_ms = retrieval_start.elapsed().as_millis() as u64;

                // [§2.6.6.8.8.1] Validate plan + trace via ACE Runtime validators.
                // Treat failures as blocking for this iteration (do not proceed with unvalidated context).
                let pipeline = ValidatorPipeline::with_default_guards();
                pipeline
                    .validate_plan(&query_plan)
                    .await
                    .map_err(WorkflowError::SecurityViolation)?;
                retrieval_trace.apply_view_mode_hard_drop();
                pipeline
                    .validate_trace(&retrieval_trace)
                    .await
                    .map_err(WorkflowError::SecurityViolation)?;

                record_event_safely(
                    state,
                    FlightRecorderEvent::new(
                        FlightRecorderEventType::DataRetrievalExecuted,
                        FlightRecorderActor::System,
                        trace_id,
                        json!({
                            "type": "data_retrieval_executed",
                            "request_id": request_id.clone(),
                            "query_hash": retrieval_trace.normalized_query_hash.clone(),
                            "query_intent": "code_search",
                            "weights": {
                                "vector": 0.0,
                                "keyword": 1.0,
                                "graph": 0.0,
                            },
                            "results": {
                                "vector_candidates": 0,
                                "keyword_candidates": retrieval_trace.candidates.len(),
                                "after_fusion": retrieval_trace.selected.len(),
                                "final_count": retrieval_trace.selected.len(),
                            },
                            "latency": {
                                "embedding_ms": 0,
                                "vector_search_ms": 0,
                                "keyword_search_ms": retrieval_elapsed_ms,
                                "total_ms": retrieval_elapsed_ms,
                            },
                            "reranking_used": false,
                        }),
                    )
                    .with_job_id(job.job_id.to_string())
                    .with_workflow_id(workflow_run_id.to_string()),
                )
                .await;

                let mut files_section = String::new();
                for file in &selected_files {
                    files_section.push_str(&format!(
                        "### {}\n```\n{}\n```\n\n",
                        file.path, file.content
                    ));
                }

                let context_size_tokens: u64 = selected_files
                    .iter()
                    .map(|file| file.token_estimate as u64)
                    .sum();
                record_event_safely(
                    state,
                    FlightRecorderEvent::new(
                        FlightRecorderEventType::DataContextAssembled,
                        FlightRecorderActor::System,
                        trace_id,
                        json!({
                            "type": "data_context_assembled",
                            "request_id": request_id.clone(),
                            "selected_chunks": retrieval_trace.spans.len(),
                            "context_size_tokens": context_size_tokens,
                        }),
                    )
                    .with_job_id(job.job_id.to_string())
                    .with_workflow_id(workflow_run_id.to_string()),
                )
                .await;

                let previous_output_section = if iteration > 1 {
                    let (prev, _) =
                        truncate_to_token_budget(&previous_output_summary, previous_output_budget);
                    format!("## PREVIOUS ITERATION\n```\n{prev}\n```\n")
                } else {
                    String::new()
                };

                let stable_prefix = format!(
                    "## SYSTEM RULES\n{system_rules}\n\n## YOUR TASK\n{mt_definition}\n\n## COMPLETION PROTOCOL\n{completion_protocol}\n",
                );
                let variable_suffix = format!(
                    "## MICRO-TASK CONTEXT\n{iteration_context}\n\n## FILES\n{files_section}\n\n{previous_output_section}\nBEGIN WORK:\n"
                );
                let prompt = format!("{stable_prefix}\n\n{variable_suffix}");

                // A replayed attempt keeps its own identity and the files it wrote before the call.
                let envelope_hashes = replay.as_ref().map_or_else(
                    || MtPromptEnvelopeHashes {
                        stable_prefix_hash: sha256_hex_str(&stable_prefix),
                        variable_suffix_hash: sha256_hex_str(&variable_suffix),
                        full_prompt_hash: sha256_hex_str(&prompt),
                    },
                    |attempt| attempt.lineage.prompt_envelope_hashes.clone(),
                );
                let stable_prefix_hash = envelope_hashes.stable_prefix_hash.clone();
                let variable_suffix_hash = envelope_hashes.variable_suffix_hash.clone();
                let prompt_hash = envelope_hashes.full_prompt_hash.clone();
                let idempo = replay.as_ref().map_or_else(
                    || {
                        idempotency_key(
                            &mt.mt_id,
                            iteration,
                            &model_id,
                            lora_id.as_deref(),
                            &prompt_hash,
                        )
                    },
                    |attempt| attempt.lineage.idempotency_key.clone(),
                );
                let step_dir_rel = job_dir_rel.join("step_outputs").join(&idempo);
                let prompt_rel = step_dir_rel.join("prompt.txt");
                let context_files_rel = step_dir_rel.join("context_files.json");
                let context_snapshot_rel = step_dir_rel.join("context_snapshot.json");
                let response_rel = step_dir_rel.join("response.txt");
                let output_rel = step_dir_rel.join("output.json");
                let validation_rel = step_dir_rel.join("validation.json");
                let validation_evidence_rel = step_dir_rel.join("validation_evidence.json");

                let prompt_snapshot_ref = artifact_handle_for_rel(&prompt_rel);
                let context_files_ref = artifact_handle_for_rel(&context_files_rel);
                let context_snapshot_ref = artifact_handle_for_rel(&context_snapshot_rel);
                let output_snapshot_ref = artifact_handle_for_rel(&response_rel);
                let validation_ref = artifact_handle_for_rel(&validation_rel);
                let validation_evidence_ref = artifact_handle_for_rel(&validation_evidence_rel);

                let ace_query_plan_rel = step_dir_rel.join("ace_query_plan.json");
                let ace_retrieval_trace_rel = step_dir_rel.join("ace_retrieval_trace.json");
                let ace_query_plan_ref = artifact_handle_for_rel(&ace_query_plan_rel);
                let ace_retrieval_trace_ref = artifact_handle_for_rel(&ace_retrieval_trace_rel);

                if replay.is_none() {
                    write_json_atomic(
                        &repo_root,
                        &repo_root.join(&ace_query_plan_rel),
                        &query_plan,
                    )?;
                    write_json_atomic(
                        &repo_root,
                        &repo_root.join(&ace_retrieval_trace_rel),
                        &retrieval_trace,
                    )?;
                }

                let context_files_artifact = MtContextFilesArtifact {
                    schema_version: "1.0".to_string(),
                    mt_id: mt.mt_id.clone(),
                    iteration,
                    files: selected_files.clone(),
                };
                if replay.is_none() {
                    write_json_atomic(
                        &repo_root,
                        &repo_root.join(&context_files_rel),
                        &context_files_artifact,
                    )?;
                }

                let mut candidate_ids: Vec<String> = candidate_source_refs
                    .iter()
                    .map(SourceRef::canonical_id)
                    .collect();
                candidate_ids.sort();
                let candidate_ids_hash = sha256_hex_str(&candidate_ids.join("\n"));

                let mut selected_ids: Vec<String> = selected_files
                    .iter()
                    .map(|f| SourceRef::new(f.source_id, f.source_hash.clone()).canonical_id())
                    .collect();
                selected_ids.sort();
                let selected_ids_hash = sha256_hex_str(&selected_ids.join("\n"));

                let scope_inputs_hash = {
                    let scope_inputs = json!({
                        "entity_refs": mt_files,
                        "task_context": {
                            "wp_id": inputs.wp_id,
                            "mt_id": mt.mt_id,
                            "scope": mt.scope,
                            "actions": mt.actions,
                        },
                        "iteration_context": {
                            "iteration": iteration,
                            "escalation_level": escalation_level,
                            "previous_outcome": previous_outcome,
                        }
                    });
                    let json = serde_json::to_string(&scope_inputs).unwrap_or_default();
                    sha256_hex_str(&json)
                };

                let model_tier = match state.llm_client.profile().model_tier {
                    crate::llm::ModelTier::Cloud => "cloud",
                    crate::llm::ModelTier::Local => "local",
                }
                .to_string();

                let snapshot = MtContextSnapshot {
                    context_snapshot_id,
                    job_id: job.job_id.to_string(),
                    step_id: step_id.clone(),
                    created_at: Utc::now(),
                    determinism_mode: "replay".to_string(),
                    model_tier,
                    model_id: model_id.clone(),
                    policy_profile_id: job.capability_profile_id.clone(),
                    layer_scope: MtLayerScope {
                        read: vec![
                            "raw".to_string(),
                            "derived".to_string(),
                            "display".to_string(),
                        ],
                        write: vec!["derived".to_string()],
                    },
                    scope_inputs_hash,
                    retrieval_candidates: MtIdsHashCount {
                        ids_hash: candidate_ids_hash.clone(),
                        count: candidate_ids.len() as u32,
                    },
                    selected_sources: MtIdsHashCount {
                        ids_hash: selected_ids_hash,
                        count: selected_ids.len() as u32,
                    },
                    prompt_envelope_hashes: MtPromptEnvelopeHashes {
                        stable_prefix_hash: stable_prefix_hash.clone(),
                        variable_suffix_hash: variable_suffix_hash.clone(),
                        full_prompt_hash: prompt_hash.clone(),
                    },
                    artifact_handles: vec![
                        context_files_ref.clone(),
                        ace_query_plan_ref.clone(),
                        ace_retrieval_trace_ref.clone(),
                    ],
                    warnings,
                    local_only_payload_ref: Some(prompt_snapshot_ref.clone()),
                };
                let context_snapshot_hash = match &replay {
                    Some(attempt) => attempt.lineage.context_snapshot_hash.clone(),
                    None => write_json_atomic_with_hash(
                        &repo_root,
                        &repo_root.join(&context_snapshot_rel),
                        &snapshot,
                    )?,
                };

                if let Some(pending) = pending_model_swap.take() {
                    if pending.request.target_model_id == model_id {
                        let context_compile_abs = repo_root.join(&pending.context_compile_rel);
                        let created_at = Utc::now().to_rfc3339();
                        let context_compile_payload = build_context_compile_payload_v1(
                            &pending.request.request_id,
                            job.job_id,
                            &inputs.wp_id,
                            &mt.mt_id,
                            created_at.as_str(),
                            &model_id,
                            &context_snapshot_ref,
                            &context_snapshot_hash,
                            &ace_query_plan_ref,
                            &ace_retrieval_trace_ref,
                            &context_pack_records,
                            &retrieval_trace.warnings,
                        );
                        write_json_atomic(
                            &repo_root,
                            &context_compile_abs,
                            &context_compile_payload,
                        )?;

                        record_model_swap_event_v0_4(
                            state,
                            FlightRecorderEventType::ModelSwapCompleted,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            &pending.request,
                            "model_swap_completed",
                            Some("success"),
                            None,
                        )
                        .await;
                    } else {
                        pending_model_swap = Some(pending);
                    }
                }

                // Write the prompt snapshot before any outbound call / consent decision so the
                // ProjectionPlan can reference local artifacts deterministically.
                if replay.is_none() {
                    write_bytes_atomic(&repo_root, &repo_root.join(&prompt_rel), prompt.as_bytes())?;
                }

                let mut cloud_bundle_for_call: Option<CloudEscalationBundleV0_4> = None;
                let mut cloud_executed_event_payload: Option<Value> = None;

                // A replayed attempt makes no call, so it needs no consent.
                if level_cfg.is_cloud && replay.is_none() {
                    if cloud_governance_locked {
                        // Spec 11.1.7.3: GovernanceMode LOCKED => deny cloud escalation without
                        // prompting for consent (fail-closed).
                        let pending = progress.current_state.pending_cloud_escalation.as_ref();
                        let (request_id, projection_plan_id, local_attempts, last_error_summary) =
                            match pending {
                                Some(p)
                                    if p.mt_id == mt.mt_id && p.requested_model_id == model_id =>
                                {
                                    (
                                        p.request_id.clone(),
                                        Some(p.projection_plan.projection_plan_id.clone()),
                                        Some(p.local_attempts),
                                        Some(p.last_error_summary.clone()),
                                    )
                                }
                                _ => (Uuid::now_v7().to_string(), None, None, None),
                            };

                        let mut denied_payload = json!({
                            "type": "cloud_escalation_denied",
                            "request_id": request_id,
                            "reason": "governance_locked",
                            "requested_model_id": model_id.clone(),
                            "wp_id": inputs.wp_id,
                            "mt_id": mt.mt_id,
                            "outcome": "denied",
                        });
                        if let Some(plan_id) = projection_plan_id {
                            denied_payload["projection_plan_id"] = Value::String(plan_id);
                        }
                        if let Some(attempts) = local_attempts {
                            denied_payload["local_attempts"] = json!(attempts);
                        }
                        if let Some(summary) = last_error_summary {
                            denied_payload["last_error_summary"] = Value::String(summary);
                        }

                        record_event_safely(
                            state,
                            FlightRecorderEvent::new(
                                FlightRecorderEventType::CloudEscalationDenied,
                                FlightRecorderActor::System,
                                trace_id,
                                denied_payload,
                            )
                            .with_job_id(job.job_id.to_string())
                            .with_workflow_id(workflow_run_id.to_string()),
                        )
                        .await;

                        let target_ref =
                            micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                        let (decision, artifact) = create_gov_decision_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            GOV_GATE_TYPE_CLOUD_ESCALATION,
                            target_ref.as_str(),
                            GovernanceDecisionOutcome::Reject,
                            1.0,
                            "locked_cloud_escalation_denied",
                            None,
                            None,
                            None,
                        )
                        .await?;

                        emit_gov_decision_applied(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![artifact.canonical_id()]),
                        )
                        .await?;

                        progress.status = ProgressStatus::Failed;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                        maybe_submit_locus_unbind_session(
                            state,
                            job,
                            build_locus_unbind_session_params(
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                locus_session_id.as_deref(),
                                "locked_fail_closed",
                            ),
                        )
                        .await?;

                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "locked_fail_closed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "governance_locked",
                                "mt_id": mt.mt_id,
                                "decision_id": decision.decision_id,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: Some(
                                "GovernanceMode LOCKED; cloud escalation denied".to_string(),
                            ),
                        });
                    }
                    // Cloud escalation consent is always human-gated (Spec §11.1.7).
                    // Compute payload_sha256 from the canonical OpenAI-compatible request bytes.
                    let preview_req =
                        CompletionRequest::new(trace_id, prompt.clone(), model_id.clone());
                    let canonical_bytes =
                        openai_compat_canonical_request_bytes(&preview_req, model_id.as_str());
                    let payload_sha256 = sha256_hex(&canonical_bytes);

                    let prev_level = escalation_level.saturating_sub(1);
                    let local_attempts = progress.micro_tasks[mt_progress_index]
                        .iterations
                        .iter()
                        .filter(|r| r.escalation_level == prev_level)
                        .count()
                        .min(u32::MAX as usize) as u32;

                    let last_error_summary = progress.micro_tasks[mt_progress_index]
                        .iterations
                        .iter()
                        .rev()
                        .find(|r| r.escalation_level == prev_level)
                        .and_then(|r| r.error_summary.clone())
                        .unwrap_or_else(|| "escalation".to_string());
                    let mut last_error_summary =
                        last_error_summary.trim().replace(['\r', '\n', '\t'], " ");
                    if last_error_summary.len() > 256 {
                        last_error_summary.truncate(256);
                    }

                    let reason = if last_error_summary.trim().is_empty() {
                        "mt_escalation".to_string()
                    } else {
                        format!("mt_escalation:{last_error_summary}")
                    };

                    let pending = progress.current_state.pending_cloud_escalation.clone();

                    if let Some(pending) = pending {
                        let pending_matches = pending.mt_id == mt.mt_id
                            && pending.requested_model_id == model_id
                            && pending.projection_plan.payload_sha256 == payload_sha256;

                        if pending_matches {
                            if let (Some(receipt), Some(request)) = (
                                pending.consent_receipt.as_ref(),
                                pending.cloud_escalation_request.as_ref(),
                            ) {
                                if receipt.approved {
                                    cloud_bundle_for_call = Some(CloudEscalationBundleV0_4 {
                                        request: request.clone(),
                                        projection_plan: pending.projection_plan.clone(),
                                        consent_receipt: receipt.clone(),
                                    });
                                    cloud_executed_event_payload = Some(json!({
                                        "type": "cloud_escalation_executed",
                                        "request_id": pending.request_id,
                                        "reason": pending.reason,
                                        "requested_model_id": pending.requested_model_id,
                                        "projection_plan_id": pending.projection_plan.projection_plan_id,
                                        "consent_receipt_id": receipt.consent_receipt_id.clone(),
                                        "wp_id": inputs.wp_id,
                                        "mt_id": mt.mt_id,
                                        "local_attempts": pending.local_attempts,
                                        "last_error_summary": pending.last_error_summary,
                                        "outcome": "executed",
                                    }));
                                } else {
                                    // Explicit denial: keep cloud blocked; require human intervention.
                                    progress.status = ProgressStatus::Paused;
                                    progress.updated_at = Utc::now();
                                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                                    maybe_submit_locus_unbind_session(
                                        state,
                                        job,
                                        build_locus_unbind_session_params(
                                            inputs.wp_id.as_str(),
                                            mt.mt_id.as_str(),
                                            locus_session_id.as_deref(),
                                            "paused_hard_gate",
                                        ),
                                    )
                                    .await?;

                                    return Ok(RunJobOutcome {
                                        state: JobState::AwaitingUser,
                                        status_reason: "paused_hard_gate".to_string(),
                                        output: Some(json!({
                                            "wp_id": inputs.wp_id,
                                            "reason": "cloud_escalation_denied",
                                            "mt_id": mt.mt_id,
                                            "request_id": pending.request_id,
                                            "requested_model_id": pending.requested_model_id,
                                            "projection_plan_id": pending.projection_plan.projection_plan_id,
                                            "mt_definitions_ref": mt_definitions_ref,
                                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                                        })),
                                        error_message: None,
                                    });
                                }
                            } else {
                                // Pending request exists but consent has not been recorded yet; keep paused.
                                progress.status = ProgressStatus::Paused;
                                progress.updated_at = Utc::now();
                                write_json_atomic(&repo_root, &progress_abs, &progress)?;
                                write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                                maybe_submit_locus_unbind_session(
                                    state,
                                    job,
                                    build_locus_unbind_session_params(
                                        inputs.wp_id.as_str(),
                                        mt.mt_id.as_str(),
                                        locus_session_id.as_deref(),
                                        "paused_cloud_consent",
                                    ),
                                )
                                .await?;

                                return Ok(RunJobOutcome {
                                    state: JobState::AwaitingUser,
                                    status_reason: "paused_cloud_consent".to_string(),
                                    output: Some(json!({
                                        "wp_id": inputs.wp_id,
                                        "reason": "cloud_escalation_consent_required",
                                        "mt_id": mt.mt_id,
                                        "request_id": pending.request_id,
                                        "requested_model_id": pending.requested_model_id,
                                        "payload_sha256": pending.projection_plan.payload_sha256.clone(),
                                        "projection_plan_id": pending.projection_plan.projection_plan_id.clone(),
                                        "projection_plan": pending.projection_plan.clone(),
                                        "mt_definitions_ref": mt_definitions_ref,
                                        "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                        "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                                    })),
                                    error_message: None,
                                });
                            }
                        } else {
                            // Stale/mismatched pending consent; clear and re-request deterministically below.
                            progress.current_state.pending_cloud_escalation = None;
                        }
                    }

                    if cloud_bundle_for_call.is_none() {
                        // Create new request + ProjectionPlan, then pause for explicit consent.
                        let request_id = Uuid::now_v7().to_string();
                        let projection_plan_id = Uuid::now_v7().to_string();
                        let created_at = Utc::now().to_rfc3339();

                        let cloud_dir_rel = job_dir_rel
                            .join("cloud_escalation")
                            .join(request_id.as_str());
                        let cloud_dir_abs = repo_root.join(&cloud_dir_rel);
                        fs::create_dir_all(&cloud_dir_abs).map_err(|e| {
                            WorkflowError::Terminal(format!(
                                "failed to create cloud escalation dir {}: {e}",
                                cloud_dir_abs.display()
                            ))
                        })?;

                        let projection_plan = ProjectionPlanV0_4 {
                            schema_version: "hsk.projection_plan@0.4".to_string(),
                            projection_plan_id: projection_plan_id.clone(),
                            consent_scope: None,
                            session_ids: None,
                            include_artifact_refs: vec![
                                prompt_snapshot_ref.path.clone(),
                                context_files_ref.path.clone(),
                                context_snapshot_ref.path.clone(),
                            ],
                            include_fields: None,
                            redactions_applied: vec!["none".to_string()],
                            max_bytes: canonical_bytes.len().min(u32::MAX as usize) as u32,
                            payload_sha256: payload_sha256.clone(),
                            created_at: created_at.clone(),
                            job_id: Some(job.job_id.to_string()),
                            wp_id: Some(inputs.wp_id.clone()),
                            mt_id: Some(mt.mt_id.clone()),
                        };

                        let projection_plan_rel = cloud_dir_rel.join("projection_plan.json");
                        write_json_atomic(
                            &repo_root,
                            &repo_root.join(&projection_plan_rel),
                            &projection_plan,
                        )?;
                        let projection_plan_ref = artifact_handle_for_rel(&projection_plan_rel);

                        progress.current_state.pending_cloud_escalation =
                            Some(PendingCloudEscalation {
                                schema_version: "hsk.pending_cloud_escalation@0.1".to_string(),
                                request_id: request_id.clone(),
                                mt_id: mt.mt_id.clone(),
                                requested_model_id: model_id.clone(),
                                reason: reason.clone(),
                                local_attempts,
                                last_error_summary: last_error_summary.clone(),
                                projection_plan: projection_plan.clone(),
                                consent_receipt: None,
                                cloud_escalation_request: None,
                            });

                        progress.status = ProgressStatus::Paused;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                        maybe_submit_locus_unbind_session(
                            state,
                            job,
                            build_locus_unbind_session_params(
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                locus_session_id.as_deref(),
                                "paused_cloud_consent",
                            ),
                        )
                        .await?;

                        record_event_safely(
                            state,
                            FlightRecorderEvent::new(
                                FlightRecorderEventType::CloudEscalationRequested,
                                FlightRecorderActor::System,
                                trace_id,
                                json!({
                                    "type": "cloud_escalation_requested",
                                    "request_id": request_id.clone(),
                                    "reason": reason,
                                    "requested_model_id": model_id.clone(),
                                    "projection_plan_id": projection_plan_id.clone(),
                                    "wp_id": inputs.wp_id,
                                    "mt_id": mt.mt_id,
                                    "local_attempts": local_attempts,
                                    "last_error_summary": last_error_summary,
                                }),
                            )
                            .with_job_id(job.job_id.to_string())
                            .with_workflow_id(workflow_run_id.to_string()),
                        )
                        .await;

                        return Ok(RunJobOutcome {
                            state: JobState::AwaitingUser,
                            status_reason: "paused_cloud_consent".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "cloud_escalation_consent_required",
                                "mt_id": mt.mt_id,
                                "request_id": request_id,
                                "requested_model_id": model_id,
                                "payload_sha256": payload_sha256,
                                "projection_plan_id": projection_plan_id,
                                "projection_plan": projection_plan,
                                "projection_plan_ref": projection_plan_ref,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: None,
                        });
                    }
                }

                if replay.is_none() {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskIterationStarted,
                        "FR-EVT-MT-002",
                        "micro_task_iteration_started",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({ "wp_id": inputs.wp_id, "mt_id": mt.mt_id, "iteration": iteration }),
                    )
                    .await;
                }

                let lineage = match &replay {
                    Some(attempt) => attempt.lineage.clone(),
                    None => {
                        let context = recovery::request_context(state).await?;
                        recovery::AttemptLineage {
                            schema_id: recovery::ATTEMPT_SCHEMA_ID.to_string(),
                            job_id: job.job_id,
                            workflow_run_id,
                            mt_id: mt.mt_id.clone(),
                            step_id: step_id.clone(),
                            escalation_level,
                            iteration,
                            generation,
                            idempotency_key: idempo.clone(),
                            prompt_envelope_hashes: envelope_hashes.clone(),
                            context_snapshot_id,
                            context_snapshot_hash: context_snapshot_hash.clone(),
                            model_id: model_id.clone(),
                            lora_id: lora_id.clone(),
                            owner: context.owner,
                            authenticated_session_id: context.authenticated_session_id,
                            grant_id: context.grant_id,
                            claim_nonce: Uuid::now_v7(),
                        }
                    }
                };
                let attempt_id = lineage.attempt_id();
                let started_ts = replay
                    .as_ref()
                    .map_or_else(Utc::now, |attempt| attempt.started_at);

                // A step written before there were attempt records is taken over by this attempt.
                let ledger_index = match run_ledger.steps.iter().position(|s| {
                    s.attempt_id == Some(attempt_id)
                        || (s.attempt_id.is_none()
                            && s.step_id == step_id
                            && s.status == LedgerStepStatus::InProgress)
                }) {
                    Some(index) => index,
                    None => {
                        run_ledger.steps.push(LedgerStep {
                            step_id: step_id.clone(),
                            idempotency_key: idempo.clone(),
                            status: LedgerStepStatus::InProgress,
                            started_at: Some(started_ts),
                            completed_at: None,
                            output_artifact_ref: None,
                            error: None,
                            recoverable: true,
                            attempt_id: Some(attempt_id),
                        });
                        run_ledger.steps.len() - 1
                    }
                };
                run_ledger.steps[ledger_index].status = LedgerStepStatus::InProgress;
                run_ledger.steps[ledger_index].attempt_id = Some(attempt_id);
                run_ledger.steps[ledger_index].error = None;
                write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                let mut attempt_result = replay
                    .as_ref()
                    .map(|attempt| attempt.result.clone())
                    .unwrap_or_default();
                if replay.is_none() {
                    // The attempt is on record before the model is asked.
                    recovery::claim(state, &lineage).await?;
                    if dispatched_without_record {
                        let found =
                            recovery::inspect(state, job.job_id, workflow_run_id, attempt_id)
                                .await?;
                        let step_recovery =
                            recovery::StepRecovery::of(&found).ok_or_else(|| {
                                WorkflowError::Terminal(format!(
                                    "HSK-500-WORKFLOW-STEP-STATE: {step_id}"
                                ))
                            })?;
                        return pause_for_step_recovery(
                            state,
                            job,
                            workflow_run_id,
                            &inputs.wp_id,
                            locus_session_id.as_deref(),
                            &repo_root,
                            &job_dir_rel,
                            &mt_definitions_ref,
                            &mut progress,
                            &run_ledger,
                            step_recovery,
                        )
                        .await;
                    }
                    recovery::receipt(
                        state,
                        &lineage,
                        crate::kernel::KernelEventType::ModelAdapterInvoked,
                        "dispatch",
                    )
                    .await?;

                    let mut req =
                        CompletionRequest::new(trace_id, prompt.clone(), model_id.clone());

                    if let Some(bundle) = cloud_bundle_for_call {
                        req.cloud_escalation = Some(bundle);
                    }

                    if let Some(payload) = cloud_executed_event_payload {
                        record_event_safely(
                            state,
                            FlightRecorderEvent::new(
                                FlightRecorderEventType::CloudEscalationExecuted,
                                FlightRecorderActor::System,
                                trace_id,
                                payload,
                            )
                            .with_job_id(job.job_id.to_string())
                            .with_workflow_id(workflow_run_id.to_string()),
                        )
                        .await;
                    }

                    let response = state.llm_client.completion(req).await?;
                    attempt_result.provider = Some(recovery::ProviderResult::of(&response));
                }
                let provider = attempt_result.provider.clone().ok_or_else(|| {
                    WorkflowError::Terminal(format!("HSK-500-WORKFLOW-STEP-STATE: {step_id}"))
                })?;
                if replay.is_some() {
                    recovery::diagnose(
                        state,
                        job.job_id,
                        crate::diagnostics::DiagnosticSeverity::Info,
                        "HSK-MT-STEP-REPLAYED",
                        format!(
                            "attempt {attempt_id}; checks recorded: {confirmed}; provider latency ms: {}",
                            provider.latency_ms
                        ),
                    )
                    .await;
                }
                let response = provider.response();
                let completed_ts = provider.completed_at;
                let completion_signal = parse_completion_signal(&response.text);

                if !confirmed {
                    if completion_signal.claimed_complete {
                        // The answer is on record before the checks run.
                        attempt_result.retry_decision = None;
                        recovery::record(state, attempt_id, &attempt_result, JobState::Running)
                            .await
                            .map_err(recovery::answer_not_stored)?;
                        recovery::receipt(
                            state,
                            &lineage,
                            crate::kernel::KernelEventType::ModelResponseRecorded,
                            "provider_result",
                        )
                        .await?;
                        attempt_result.validation = Some(
                            run_validation_via_mex(
                                &mex_runtime,
                                &repo_root,
                                &mt.verify,
                                &inputs.wp_scope.in_scope_paths,
                                &job.capability_profile_id,
                                &validation_evidence_rel,
                                validation_evidence_ref.clone(),
                            )
                            .await?,
                        );
                    }
                    recovery::record(state, attempt_id, &attempt_result, JobState::Completed)
                        .await
                        .map_err(recovery::answer_not_stored)?;
                    recovery::receipt(
                        state,
                        &lineage,
                        if completion_signal.claimed_complete {
                            crate::kernel::KernelEventType::ValidationRecorded
                        } else {
                            crate::kernel::KernelEventType::ModelResponseRecorded
                        },
                        "result",
                    )
                    .await?;
                }
                let validation_outcome = attempt_result.validation.clone();
                if let Some(out) = validation_outcome.as_ref().filter(|_| !confirmed) {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskValidation,
                        "FR-EVT-MT-012",
                        "micro_task_validation",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({
                            "wp_id": inputs.wp_id,
                            "mt_id": mt.mt_id,
                            "iteration": iteration,
                            "passed": out.passed,
                        }),
                    )
                    .await;
                }
                let validation_passed = validation_outcome
                    .as_ref()
                    .map(|v| v.passed)
                    .unwrap_or(false);

                let mut status_str = "RETRY";
                let mut failure_category: Option<&str> = None;
                let mut error_summary: Option<String> = None;

                if completion_signal.blocked {
                    status_str = "BLOCKED";
                    failure_category = Some("blocked");
                    error_summary = completion_signal.blocked_reason.clone();
                } else if completion_signal.claimed_complete && validation_passed {
                    status_str = "SUCCESS";
                } else if completion_signal.claimed_complete && !validation_passed {
                    false_completion_streak = false_completion_streak.saturating_add(1);
                    failure_category = Some("validation_failed");
                    error_summary = Some("validation_failed".to_string());
                    if false_completion_streak >= 2 || iteration >= policy.max_iterations_per_mt {
                        status_str = "ESCALATE";
                    } else {
                        status_str = "RETRY";
                    }
                } else if iteration >= policy.max_iterations_per_mt {
                    status_str = "ESCALATE";
                    failure_category = Some("max_iterations");
                }

                if !completion_signal.claimed_complete {
                    false_completion_streak = 0;
                }

                let outcome_enum = match status_str {
                    "SUCCESS" => IterationOutcome::Success,
                    "ESCALATE" => IterationOutcome::Escalate,
                    "BLOCKED" => IterationOutcome::Blocked,
                    _ => IterationOutcome::Retry,
                };

                // A replayed iteration that the progress file has already is counted once.
                let recorded = &mut progress.micro_tasks[mt_progress_index].iterations;
                let recorded_before = recorded.len();
                recorded.retain(|r| {
                    r.iteration != iteration || r.escalation_level != escalation_level
                });
                if recorded.len() == recorded_before {
                    progress.current_state.total_iterations += 1;
                }
                progress.updated_at = Utc::now();

                write_bytes_atomic(
                    &repo_root,
                    &repo_root.join(&response_rel),
                    response.text.as_bytes(),
                )?;
                if let Some(out) = &validation_outcome {
                    write_json_atomic(&repo_root, &repo_root.join(&validation_rel), out)?;
                }

                let output_artifact_ref = artifact_handle_for_rel(&output_rel);
                write_json_atomic(
                    &repo_root,
                    &repo_root.join(&output_rel),
                    &json!({
                        "step_id": step_id,
                        "idempotency_key": idempo,
                        "attempt_id": attempt_id,
                        "response_sha256": provider.response_sha256,
                        "prompt_hash": prompt_hash.clone(),
                        "context_snapshot_id": context_snapshot_id.to_string(),
                        "context_snapshot_hash": context_snapshot_hash.clone(),
                        "context_snapshot_ref": context_snapshot_ref.clone(),
                        "context_files_ref": context_files_ref.clone(),
                        "prompt_envelope_hashes": {
                            "stable_prefix_hash": stable_prefix_hash.clone(),
                            "variable_suffix_hash": variable_suffix_hash.clone(),
                            "full_prompt_hash": prompt_hash.clone(),
                        },
                        "prompt_snapshot_ref": prompt_snapshot_ref.clone(),
                        "output_snapshot_ref": output_snapshot_ref.clone(),
                        "validation_ref": if validation_outcome.is_some() { Some(validation_ref.clone()) } else { None },
                    }),
                )?;

                if let Some(step) = run_ledger.steps.get_mut(ledger_index) {
                    step.status = LedgerStepStatus::Completed;
                    step.completed_at = Some(completed_ts);
                    step.output_artifact_ref = Some(output_artifact_ref.clone());
                    step.error = None;
                }

                progress.micro_tasks[mt_progress_index]
                    .iterations
                    .push(IterationRecord {
                        iteration,
                        model_id: lineage.model_id.clone(),
                        lora_id: lineage.lora_id.clone(),
                        escalation_level,
                        started_at: started_ts,
                        completed_at: completed_ts,
                        duration_ms: response.latency_ms,
                        tokens_prompt: response.usage.prompt_tokens,
                        tokens_completion: response.usage.completion_tokens,
                        claimed_complete: completion_signal.claimed_complete,
                        validation_passed: validation_outcome.as_ref().map(|v| v.passed),
                        validation_evidence_ref: validation_outcome
                            .as_ref()
                            .map(|v| v.evidence_artifact_ref.clone()),
                        outcome: outcome_enum,
                        error_summary: error_summary.clone(),
                        context_snapshot_id,
                    });
                if let Some(out) = &validation_outcome {
                    progress.micro_tasks[mt_progress_index]
                        .evidence_refs
                        .push(out.evidence_artifact_ref.clone());
                    progress.micro_tasks[mt_progress_index]
                        .evidence_refs
                        .push(validation_ref.clone());
                }
                progress.micro_tasks[mt_progress_index]
                    .evidence_refs
                    .push(output_artifact_ref.clone());

                refresh_aggregate_stats(&mut progress);
                write_json_atomic(&repo_root, &progress_abs, &progress)?;
                write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                let locus_iteration = locus::MicroTaskIterationRecord {
                    iteration,
                    model_id: lineage.model_id.clone(),
                    lora_id: lineage.lora_id.clone(),
                    escalation_level,
                    started_at: started_ts,
                    completed_at: completed_ts,
                    duration_ms: response.latency_ms,
                    tokens_prompt: response.usage.prompt_tokens,
                    tokens_completion: response.usage.completion_tokens,
                    claimed_complete: completion_signal.claimed_complete,
                    validation_passed: validation_outcome.as_ref().map(|v| v.passed),
                    outcome: locus_iteration_outcome(outcome_enum),
                    output_artifact_ref: serde_json::to_value(&output_artifact_ref)
                        .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
                    validation_artifact_ref: if validation_outcome.is_some() {
                        Some(
                            serde_json::to_value(&validation_ref)
                                .map_err(|e| WorkflowError::Terminal(e.to_string()))?,
                        )
                    } else {
                        None
                    },
                    error_summary: error_summary.clone(),
                    failure_category: failure_category.map(|value| value.to_string()),
                };
                submit_locus_record_iteration(
                    state,
                    job,
                    locus::LocusRecordIterationParams {
                        wp_id: inputs.wp_id.clone(),
                        mt_id: mt.mt_id.clone(),
                        iteration: locus_iteration,
                    },
                )
                .await?;

                record_micro_task_event(
                    state,
                    FlightRecorderEventType::MicroTaskIterationComplete,
                    "FR-EVT-MT-003",
                    "micro_task_iteration_complete",
                    trace_id,
                    job.job_id,
                    workflow_run_id,
                    json!({
                        "wp_id": inputs.wp_id,
                        "mt_id": mt.mt_id,
                        "iteration": iteration,
                        "model": { "base": lineage.model_id.clone(), "lora": lineage.lora_id.clone(), "lora_version": null, "quantization": null, "context_window": state.llm_client.profile().max_context_tokens },
                        "execution": { "tokens_prompt": response.usage.prompt_tokens, "tokens_completion": response.usage.completion_tokens, "duration_ms": response.latency_ms, "escalation_level": escalation_level },
                        "outcome": { "claimed_complete": completion_signal.claimed_complete, "validation_passed": validation_outcome.as_ref().map(|v| v.passed), "status": status_str, "failure_category": failure_category, "error_summary": error_summary.clone() },
                        "context_snapshot_id": context_snapshot_id.to_string(),
                        "context_snapshot_hash": context_snapshot_hash.clone(),
                        "context_snapshot_ref": serde_json::to_value(&context_snapshot_ref).unwrap_or(Value::Null),
                        "context_files_ref": serde_json::to_value(&context_files_ref).unwrap_or(Value::Null),
                        "prompt_envelope_hashes": {
                            "stable_prefix_hash": stable_prefix_hash.clone(),
                            "variable_suffix_hash": variable_suffix_hash.clone(),
                            "full_prompt_hash": prompt_hash.clone(),
                        },
                        "evidence_artifact_ref": serde_json::to_value(&output_artifact_ref).unwrap_or(Value::Null),
                    }),
                )
                .await;

                if status_str == "SUCCESS" {
                    let gate_type = GOV_GATE_TYPE_MICRO_TASK_VALIDATION;
                    let target_ref =
                        micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                    let decision_evidence_refs = Some(vec![
                        validation_ref.canonical_id(),
                        validation_evidence_ref.canonical_id(),
                    ]);

                    let (gov_decision, gov_decision_artifact) =
                        create_gov_decision_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            gate_type,
                            target_ref.as_str(),
                            GovernanceDecisionOutcome::Approve,
                            1.0,
                            "mt_validation_passed",
                            decision_evidence_refs,
                            Some(model_id.clone()),
                            None,
                        )
                        .await?;

                    if automation_level.requires_human_approval() {
                        emit_gov_human_intervention_requested(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &gov_decision,
                            Some(vec![gov_decision_artifact.canonical_id()]),
                        )
                        .await?;

                        progress.status = ProgressStatus::Paused;
                        progress.current_state.active_mt = Some(mt_id.clone());
                        progress.current_state.pending_gov_gate = Some(PendingGovGate {
                            decision_id: gov_decision.decision_id.clone(),
                            gate_type: gov_decision.gate_type.clone(),
                            target_ref: gov_decision.target_ref.clone(),
                            mt_id: mt.mt_id.clone(),
                            final_iteration: iteration,
                            final_model_level: escalation_level,
                        });
                        progress.updated_at = Utc::now();
                        run_ledger.resume_reason =
                            Some(format!("human_gate:{}", gov_decision.decision_id));
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                        maybe_submit_locus_unbind_session(
                            state,
                            job,
                            build_locus_unbind_session_params(
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                locus_session_id.as_deref(),
                                "paused_human_gate",
                            ),
                        )
                        .await?;

                        return Ok(RunJobOutcome {
                            state: JobState::AwaitingUser,
                            status_reason: "paused_human_gate".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "human_approval_required",
                                "mt_id": mt.mt_id,
                                "decision_id": gov_decision.decision_id,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: None,
                        });
                    }

                    let (_auto_signature, auto_signature_artifact) =
                        create_auto_signature_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &gov_decision,
                            model_id.as_str(),
                        )
                        .await?;

                    if policy.enable_distillation {
                        let pending = std::mem::take(
                            &mut progress.micro_tasks[mt_progress_index]
                                .pending_distillation_candidates,
                        );
                        if !pending.is_empty() {
                            let teacher_iterations = progress.micro_tasks[mt_progress_index]
                                .iterations
                                .iter()
                                .filter(|r| r.escalation_level == escalation_level)
                                .count()
                                as u32;
                            let teacher_success = DistillationAttempt {
                                model_id: model_id.clone(),
                                lora_id: lora_id.clone(),
                                lora_version: None,
                                prompt_snapshot_ref: prompt_snapshot_ref.clone(),
                                output_snapshot_ref: output_snapshot_ref.clone(),
                                outcome: "VALIDATION_PASSED".to_string(),
                                iterations: teacher_iterations,
                            };

                            for candidate in pending {
                                let skill_log_entry_id = candidate.skill_log_entry_id.clone();
                                let data_trust_score = candidate.data_trust_score;
                                let distillation_eligible = candidate.distillation_eligible;
                                let task_type_tags = candidate.task_type_tags.clone();

                                let candidate_rel = job_dir_rel
                                    .join("distillation_candidates")
                                    .join(format!("{}_{}.json", mt.mt_id, skill_log_entry_id));
                                let candidate_abs = repo_root.join(&candidate_rel);

                                write_json_atomic(
                                    &repo_root,
                                    &candidate_abs,
                                    &json!({
                                        "schema_version": "1.0",
                                        "skill_log_entry_id": skill_log_entry_id,
                                        "mt_id": mt.mt_id,
                                        "wp_id": inputs.wp_id,
                                        "student_attempt": candidate.student_attempt,
                                        "teacher_success": teacher_success.clone(),
                                        "task_type_tags": task_type_tags,
                                        "contributing_factors": candidate.contributing_factors,
                                        "data_trust_score": data_trust_score,
                                        "distillation_eligible": distillation_eligible,
                                    }),
                                )?;

                                let candidate_ref = artifact_handle_for_rel(&candidate_rel);
                                progress.micro_tasks[mt_progress_index]
                                    .evidence_refs
                                    .push(candidate_ref.clone());
                                progress.micro_tasks[mt_progress_index].distillation_candidate =
                                    Some(DistillationInfo {
                                        eligible: true,
                                        skill_log_entry_id: Some(skill_log_entry_id),
                                        candidate_ref: Some(candidate_ref.clone()),
                                        task_type_tags: mt.task_tags.clone(),
                                        data_trust_score: Some(data_trust_score),
                                        distillation_eligible: Some(distillation_eligible),
                                    });

                                record_micro_task_event(
                                    state,
                                    FlightRecorderEventType::MicroTaskDistillationCandidate,
                                    "FR-EVT-MT-015",
                                    "micro_task_distillation_candidate",
                                    trace_id,
                                    job.job_id,
                                    workflow_run_id,
                                    json!({
                                        "wp_id": inputs.wp_id,
                                        "mt_id": mt.mt_id,
                                        "candidate_ref": serde_json::to_value(&candidate_ref).unwrap_or(Value::Null),
                                    }),
                                )
                                .await;
                            }
                        }
                    }

                    if escalation_level > 0
                        && !matches!(policy.drop_back_strategy, DropBackStrategy::Never)
                    {
                        record_micro_task_event(
                            state,
                            FlightRecorderEventType::MicroTaskDropBack,
                            "FR-EVT-MT-014",
                            "micro_task_drop_back",
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            json!({ "wp_id": inputs.wp_id, "from_level": escalation_level, "to_level": 0 }),
                        )
                        .await;

                        progress.current_state.total_drop_backs =
                            progress.current_state.total_drop_backs.saturating_add(1);
                        progress.current_state.active_model_level = 0;
                    }

                    progress.micro_tasks[mt_progress_index].status = MTStatus::Completed;
                    progress.micro_tasks[mt_progress_index].final_iteration = Some(iteration);
                    progress.micro_tasks[mt_progress_index].final_model_level =
                        Some(escalation_level);
                    progress.current_state.active_mt = None;
                    progress.updated_at = Utc::now();
                    refresh_aggregate_stats(&mut progress);
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;
                    maybe_submit_locus_unbind_session(
                        state,
                        job,
                        build_locus_unbind_session_params(
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            locus_session_id.as_deref(),
                            "completed",
                        ),
                    )
                    .await?;
                    submit_locus_complete_mt(
                        state,
                        job,
                        locus::LocusCompleteMtParams {
                            wp_id: inputs.wp_id.clone(),
                            mt_id: mt.mt_id.clone(),
                            final_iteration: iteration,
                        },
                    )
                    .await?;

                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskComplete,
                        "FR-EVT-MT-004",
                        "micro_task_complete",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({ "wp_id": inputs.wp_id, "mt_id": mt.mt_id }),
                    )
                    .await;

                    emit_gov_decision_applied(
                        state,
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        inputs.wp_id.as_str(),
                        Some(mt.mt_id.as_str()),
                        automation_level,
                        &gov_decision,
                        Some(vec![
                            gov_decision_artifact.canonical_id(),
                            auto_signature_artifact.canonical_id(),
                        ]),
                    )
                    .await?;
                    break;
                }

                if status_str == "RETRY" {
                    iteration = iteration.saturating_add(1);
                    continue;
                }

                if completion_signal.blocked {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskBlocked,
                        "FR-EVT-MT-017",
                        "micro_task_blocked",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({
                            "wp_id": inputs.wp_id,
                            "mt_id": mt.mt_id,
                            "reason": completion_signal.blocked_reason.clone().unwrap_or_else(|| "blocked".to_string()),
                        }),
                    )
                    .await;
                }

                let from_level = escalation_level;
                let to_level = escalation_level.saturating_add(1);
                let (to_model, to_lora, to_is_cloud, to_is_hard_gate) =
                    match policy.escalation_chain.get(to_level as usize) {
                        Some(next) => (
                            next.model_id.clone(),
                            next.lora_id.clone(),
                            next.is_cloud,
                            next.is_hard_gate || next.model_id == "HARD_GATE",
                        ),
                        None => ("HARD_GATE".to_string(), None, false, true),
                    };

                let escalation_reason = if completion_signal.blocked {
                    completion_signal
                        .blocked_reason
                        .clone()
                        .unwrap_or_else(|| "blocked".to_string())
                } else if completion_signal.claimed_complete && !validation_passed {
                    "validation_failed".to_string()
                } else {
                    "max_iterations_per_mt".to_string()
                };
                let escalation_failure_category = if completion_signal.blocked {
                    "blocked"
                } else if completion_signal.claimed_complete && !validation_passed {
                    "validation_failed"
                } else {
                    "max_iterations"
                };

                let escalation_record_rel = job_dir_rel.join("escalations").join(format!(
                    "{}_from-{}_to-{}_{}.json",
                    mt.mt_id,
                    from_level,
                    to_level,
                    Uuid::now_v7()
                ));
                let escalation_record_abs = repo_root.join(&escalation_record_rel);
                write_json_atomic(
                    &repo_root,
                    &escalation_record_abs,
                    &json!({
                        "schema_version": "1.0",
                        "wp_id": inputs.wp_id,
                        "job_id": job.job_id.to_string(),
                        "mt_id": mt.mt_id,
                        "from_level": from_level,
                        "to_level": to_level,
                        "from_model": model_id.clone(),
                        "from_lora": lora_id.clone(),
                        "to_model": to_model.clone(),
                        "to_lora": to_lora.clone(),
                        "reason": escalation_reason,
                        "failure_category": escalation_failure_category,
                        "last_step_id": step_id,
                        "last_idempotency_key": idempo,
                        "last_output_artifact_ref": output_artifact_ref.clone(),
                    }),
                )?;
                let escalation_record_ref = artifact_handle_for_rel(&escalation_record_rel);
                progress.micro_tasks[mt_progress_index].escalation_record_ref =
                    Some(escalation_record_ref.clone());

                let iterations_at_previous_level = progress.micro_tasks[mt_progress_index]
                    .iterations
                    .iter()
                    .filter(|r| r.escalation_level == from_level)
                    .count() as u32;

                record_micro_task_event(
                    state,
                    FlightRecorderEventType::MicroTaskEscalated,
                    "FR-EVT-MT-005",
                    "micro_task_escalated",
                    trace_id,
                    job.job_id,
                    workflow_run_id,
                    json!({
                        "wp_id": inputs.wp_id,
                        "mt_id": mt.mt_id,
                        "from_model": model_id.clone(),
                        "from_lora": lora_id.clone(),
                        "from_level": from_level,
                        "to_model": to_model.clone(),
                        "to_lora": to_lora.clone(),
                        "to_level": to_level,
                        "reason": escalation_reason,
                        "failure_category": escalation_failure_category,
                        "iterations_at_previous_level": iterations_at_previous_level,
                        "escalation_record_ref": serde_json::to_value(&escalation_record_ref).unwrap_or(Value::Null),
                    }),
                )
                .await;

                if policy.enable_distillation {
                    let student_outcome = if completion_signal.blocked {
                        "ERROR"
                    } else if completion_signal.claimed_complete && !validation_passed {
                        "VALIDATION_FAILED"
                    } else {
                        "INCOMPLETE"
                    };

                    let pending = PendingDistillationCandidate {
                        skill_log_entry_id: Uuid::now_v7().to_string(),
                        student_attempt: DistillationAttempt {
                            model_id: model_id.clone(),
                            lora_id: lora_id.clone(),
                            lora_version: None,
                            prompt_snapshot_ref: prompt_snapshot_ref.clone(),
                            output_snapshot_ref: output_snapshot_ref.clone(),
                            outcome: student_outcome.to_string(),
                            iterations: iterations_at_previous_level,
                        },
                        task_type_tags: mt.task_tags.clone(),
                        contributing_factors: vec![escalation_failure_category.to_string()],
                        data_trust_score: 0.8,
                        distillation_eligible: true,
                    };

                    progress.micro_tasks[mt_progress_index]
                        .pending_distillation_candidates
                        .push(pending.clone());
                }

                progress.current_state.total_escalations =
                    progress.current_state.total_escalations.saturating_add(1);
                progress.current_state.active_model_level = to_level;
                progress.updated_at = Utc::now();
                refresh_aggregate_stats(&mut progress);
                write_json_atomic(&repo_root, &progress_abs, &progress)?;
                write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                if to_is_cloud && !policy.cloud_escalation_allowed {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskHardGate,
                        "FR-EVT-MT-006",
                        "micro_task_hard_gate",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({
                            "wp_id": inputs.wp_id,
                            "reason": "cloud_escalation_disallowed",
                            "mt_id": mt.mt_id,
                            "from_level": from_level,
                            "to_level": to_level,
                        }),
                    )
                    .await;

                    let denied_request_id = Uuid::now_v7().to_string();
                    record_event_safely(
                        state,
                        FlightRecorderEvent::new(
                            FlightRecorderEventType::CloudEscalationDenied,
                            FlightRecorderActor::System,
                            trace_id,
                            json!({
                                "type": "cloud_escalation_denied",
                                "request_id": denied_request_id,
                                "reason": "cloud_escalation_disallowed",
                                "requested_model_id": to_model.clone(),
                                "wp_id": inputs.wp_id,
                                "mt_id": mt.mt_id,
                                "outcome": "denied",
                            }),
                        )
                        .with_job_id(job.job_id.to_string())
                        .with_workflow_id(workflow_run_id.to_string()),
                    )
                    .await;

                    if automation_level.is_locked() {
                        let target_ref =
                            micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                        let (decision, artifact) = create_gov_decision_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            GOV_GATE_TYPE_CLOUD_ESCALATION,
                            target_ref.as_str(),
                            GovernanceDecisionOutcome::Reject,
                            1.0,
                            "locked_cloud_escalation_denied",
                            None,
                            None,
                            None,
                        )
                        .await?;

                        emit_gov_decision_applied(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![artifact.canonical_id()]),
                        )
                        .await?;

                        progress.status = ProgressStatus::Failed;
                        progress.current_state.active_model_level = from_level;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "locked_fail_closed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "cloud_escalation_disallowed",
                                "mt_id": mt.mt_id,
                                "decision_id": decision.decision_id,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: Some("LOCKED fail-closed".to_string()),
                        });
                    }

                    progress.status = ProgressStatus::Paused;
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                    return Ok(RunJobOutcome {
                        state: JobState::AwaitingUser,
                        status_reason: "paused_hard_gate".to_string(),
                        output: Some(json!({
                            "wp_id": inputs.wp_id,
                            "reason": "cloud_escalation_disallowed",
                            "mt_definitions_ref": mt_definitions_ref,
                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                        })),
                        error_message: None,
                    });
                }

                if to_is_hard_gate {
                    record_micro_task_event(
                        state,
                        FlightRecorderEventType::MicroTaskHardGate,
                        "FR-EVT-MT-006",
                        "micro_task_hard_gate",
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        json!({
                            "wp_id": inputs.wp_id,
                            "reason": "escalation_exhausted",
                            "mt_id": mt.mt_id,
                            "from_level": from_level,
                            "to_level": to_level,
                        }),
                    )
                    .await;

                    if automation_level.is_locked() {
                        let target_ref =
                            micro_task_target_ref(inputs.wp_id.as_str(), mt.mt_id.as_str());
                        let (decision, artifact) = create_gov_decision_and_emit_created(
                            state,
                            &runtime_paths,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            GOV_GATE_TYPE_HUMAN_INTERVENTION,
                            target_ref.as_str(),
                            GovernanceDecisionOutcome::Defer,
                            1.0,
                            "locked_fail_closed:hard_gate",
                            None,
                            None,
                            None,
                        )
                        .await?;

                        emit_gov_decision_applied(
                            state,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            Some(mt.mt_id.as_str()),
                            automation_level,
                            &decision,
                            Some(vec![artifact.canonical_id()]),
                        )
                        .await?;

                        progress.status = ProgressStatus::Failed;
                        progress.current_state.active_model_level = from_level;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "locked_fail_closed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": "escalation_exhausted",
                                "mt_id": mt.mt_id,
                                "decision_id": decision.decision_id,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                            })),
                            error_message: Some("LOCKED fail-closed".to_string()),
                        });
                    }

                    progress.status = ProgressStatus::Paused;
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                    return Ok(RunJobOutcome {
                        state: JobState::AwaitingUser,
                        status_reason: "paused_hard_gate".to_string(),
                        output: Some(json!({
                            "wp_id": inputs.wp_id,
                            "reason": "escalation_exhausted",
                            "mt_definitions_ref": mt_definitions_ref,
                            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                        })),
                        error_message: None,
                    });
                }

                if to_model != model_id {
                    let swap_policy = policy.model_swap_policy();
                    let request_id = deterministic_uuid_for_str(&format!(
                        "{}:{}:{}->{}",
                        job.job_id, mt.mt_id, from_level, to_level
                    ))
                    .to_string();

                    let swap_dir_rel = job_dir_rel.join("model_swap");
                    let context_compile_rel =
                        swap_dir_rel.join(format!("context_compile_{}.json", &request_id));
                    let context_compile_ref = artifact_handle_for_rel(&context_compile_rel);

                    let progress_snapshot_rel =
                        swap_dir_rel.join(format!("progress_snapshot_{}.json", &request_id));
                    let run_ledger_snapshot_rel =
                        swap_dir_rel.join(format!("run_ledger_snapshot_{}.json", &request_id));
                    write_json_atomic(
                        &repo_root,
                        &repo_root.join(&progress_snapshot_rel),
                        &progress,
                    )?;
                    write_json_atomic(
                        &repo_root,
                        &repo_root.join(&run_ledger_snapshot_rel),
                        &run_ledger,
                    )?;

                    let mut swap_request = ModelSwapRequestV0_4 {
                        schema_version: MODEL_SWAP_SCHEMA_VERSION_V0_4.to_string(),
                        request_id,
                        current_model_id: model_id.clone(),
                        target_model_id: to_model.clone(),
                        role: ModelSwapRole::Worker,
                        priority: ModelSwapPriority::Normal,
                        reason: "escalation".to_string(),
                        swap_strategy: ModelSwapStrategy::KeepHotSwap,
                        state_persist_refs: vec![
                            rel_path_string(&progress_snapshot_rel),
                            rel_path_string(&run_ledger_snapshot_rel),
                            output_artifact_ref.canonical_id(),
                            context_snapshot_ref.canonical_id(),
                        ],
                        state_hash: "0".repeat(64),
                        context_compile_ref: context_compile_ref.canonical_id(),
                        // A swap only goes to a loaded model, so it may load nothing.
                        max_vram_mb: 0,
                        max_ram_mb: 0,
                        timeout_ms: swap_policy.swap_timeout_ms,
                        requester: ModelSwapRequesterV0_4 {
                            subsystem: ModelSwapRequesterSubsystem::MtExecutor,
                            job_id: Some(job.job_id.to_string()),
                            wp_id: Some(inputs.wp_id.clone()),
                            mt_id: Some(mt.mt_id.clone()),
                        },
                        metadata: None,
                    };

                    let (state_path, state_hash) =
                        persist_model_swap_state_v0_4(&repo_root, job.job_id, &swap_request)?;
                    swap_request.state_hash = state_hash;
                    verify_model_swap_state_hash_v0_4(
                        &repo_root,
                        &state_path,
                        &swap_request.state_hash,
                    )?;
                    persist_model_swap_request_v0_4(&repo_root, job.job_id, &swap_request)?;

                    record_model_swap_event_v0_4(
                        state,
                        FlightRecorderEventType::ModelSwapRequested,
                        trace_id,
                        job.job_id,
                        workflow_run_id,
                        inputs.wp_id.as_str(),
                        mt.mt_id.as_str(),
                        &swap_request,
                        "model_swap_requested",
                        None,
                        None,
                    )
                    .await;

                    progress.current_state.total_model_swaps =
                        progress.current_state.total_model_swaps.saturating_add(1);
                    progress.updated_at = Utc::now();
                    write_json_atomic(&repo_root, &progress_abs, &progress)?;
                    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                    let swap_limit_exceeded = swap_policy.max_swaps_per_job == 0
                        || progress.current_state.total_model_swaps > swap_policy.max_swaps_per_job;
                    if !swap_policy.allow_swaps || swap_limit_exceeded {
                        let error_summary = if !swap_policy.allow_swaps {
                            "swap_disallowed_by_policy"
                        } else {
                            "swap_limit_exceeded"
                        };

                        record_model_swap_event_v0_4(
                            state,
                            FlightRecorderEventType::ModelSwapFailed,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            &swap_request,
                            "model_swap_failed",
                            Some("failure"),
                            Some(error_summary),
                        )
                        .await;

                        if matches!(
                            swap_policy.fallback_strategy,
                            ModelSwapFallbackStrategy::ContinueWithCurrent
                        ) {
                            record_model_swap_event_v0_4(
                                state,
                                FlightRecorderEventType::ModelSwapRollback,
                                trace_id,
                                job.job_id,
                                workflow_run_id,
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                &swap_request,
                                "model_swap_rollback",
                                Some("rollback"),
                                Some(error_summary),
                            )
                            .await;

                            progress.current_state.active_model_level = from_level;
                            progress.updated_at = Utc::now();
                            write_json_atomic(&repo_root, &progress_abs, &progress)?;
                            write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                            false_completion_streak = 0;
                            iteration = 1;
                            continue;
                        }

                        progress.status = ProgressStatus::Failed;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                        let msg = format!("model swap failed: {error_summary}");
                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "model_swap_failed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": error_summary,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                                "model_swap_request_id": swap_request.request_id,
                            })),
                            error_message: Some(msg),
                        });
                    }

                    if let Some(refusal) = micro_task_model_refusal(
                        model_catalog.as_deref(),
                        swap_request.target_model_id.as_str(),
                        to_is_cloud,
                    ) {
                        let error_summary = refusal.as_str();

                        record_model_swap_event_v0_4(
                            state,
                            FlightRecorderEventType::ModelSwapFailed,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            &swap_request,
                            "model_swap_failed",
                            Some("failure"),
                            Some(error_summary),
                        )
                        .await;

                        if matches!(
                            swap_policy.fallback_strategy,
                            ModelSwapFallbackStrategy::ContinueWithCurrent
                        ) {
                            record_model_swap_event_v0_4(
                                state,
                                FlightRecorderEventType::ModelSwapRollback,
                                trace_id,
                                job.job_id,
                                workflow_run_id,
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                &swap_request,
                                "model_swap_rollback",
                                Some("rollback"),
                                Some(error_summary),
                            )
                            .await;

                            progress.current_state.active_model_level = from_level;
                            progress.updated_at = Utc::now();
                            write_json_atomic(&repo_root, &progress_abs, &progress)?;
                            write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                            false_completion_streak = 0;
                            iteration = 1;
                            continue;
                        }

                        progress.status = ProgressStatus::Failed;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                        let msg = format!("model swap failed: {error_summary}");
                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "model_swap_failed".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": error_summary,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                                "model_swap_request_id": swap_request.request_id,
                            })),
                            error_message: Some(msg),
                        });
                    }

                    if swap_request.timeout_ms == 0 {
                        let error_summary = "swap_timeout";

                        record_model_swap_event_v0_4(
                            state,
                            FlightRecorderEventType::ModelSwapTimeout,
                            trace_id,
                            job.job_id,
                            workflow_run_id,
                            inputs.wp_id.as_str(),
                            mt.mt_id.as_str(),
                            &swap_request,
                            "model_swap_timeout",
                            Some("timeout"),
                            Some(error_summary),
                        )
                        .await;

                        if matches!(
                            swap_policy.fallback_strategy,
                            ModelSwapFallbackStrategy::ContinueWithCurrent
                        ) {
                            record_model_swap_event_v0_4(
                                state,
                                FlightRecorderEventType::ModelSwapRollback,
                                trace_id,
                                job.job_id,
                                workflow_run_id,
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                &swap_request,
                                "model_swap_rollback",
                                Some("rollback"),
                                Some(error_summary),
                            )
                            .await;

                            progress.current_state.active_model_level = from_level;
                            progress.updated_at = Utc::now();
                            write_json_atomic(&repo_root, &progress_abs, &progress)?;
                            write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                            false_completion_streak = 0;
                            iteration = 1;
                            continue;
                        }

                        progress.status = ProgressStatus::Failed;
                        progress.updated_at = Utc::now();
                        write_json_atomic(&repo_root, &progress_abs, &progress)?;
                        write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                        let msg = "model swap timeout".to_string();
                        return Ok(RunJobOutcome {
                            state: JobState::Failed,
                            status_reason: "model_swap_timeout".to_string(),
                            output: Some(json!({
                                "wp_id": inputs.wp_id,
                                "reason": error_summary,
                                "mt_definitions_ref": mt_definitions_ref,
                                "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                                "model_swap_request_id": swap_request.request_id,
                            })),
                            error_message: Some(msg),
                        });
                    }

                    match tokio::time::timeout(
                        std::time::Duration::from_millis(swap_request.timeout_ms),
                        state.llm_client.swap_model(swap_request.clone()),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            pending_model_swap = Some(PendingModelSwapV0_4 {
                                request: swap_request.clone(),
                                context_compile_rel: context_compile_rel.clone(),
                            });
                        }
                        Ok(Err(err)) => {
                            let error_summary = format!("runtime_failure: {err}");

                            record_model_swap_event_v0_4(
                                state,
                                FlightRecorderEventType::ModelSwapFailed,
                                trace_id,
                                job.job_id,
                                workflow_run_id,
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                &swap_request,
                                "model_swap_failed",
                                Some("failure"),
                                Some(error_summary.as_str()),
                            )
                            .await;

                            if matches!(
                                swap_policy.fallback_strategy,
                                ModelSwapFallbackStrategy::ContinueWithCurrent
                            ) {
                                record_model_swap_event_v0_4(
                                    state,
                                    FlightRecorderEventType::ModelSwapRollback,
                                    trace_id,
                                    job.job_id,
                                    workflow_run_id,
                                    inputs.wp_id.as_str(),
                                    mt.mt_id.as_str(),
                                    &swap_request,
                                    "model_swap_rollback",
                                    Some("rollback"),
                                    Some(error_summary.as_str()),
                                )
                                .await;

                                progress.current_state.active_model_level = from_level;
                                progress.updated_at = Utc::now();
                                write_json_atomic(&repo_root, &progress_abs, &progress)?;
                                write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                                false_completion_streak = 0;
                                iteration = 1;
                                continue;
                            }

                            progress.status = ProgressStatus::Failed;
                            progress.updated_at = Utc::now();
                            write_json_atomic(&repo_root, &progress_abs, &progress)?;
                            write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                            let msg = format!("model swap failed: {error_summary}");
                            return Ok(RunJobOutcome {
                                state: JobState::Failed,
                                status_reason: "model_swap_failed".to_string(),
                                output: Some(json!({
                                    "wp_id": inputs.wp_id,
                                    "reason": error_summary,
                                    "mt_definitions_ref": mt_definitions_ref,
                                    "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                    "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                                    "model_swap_request_id": swap_request.request_id,
                                })),
                                error_message: Some(msg),
                            });
                        }
                        Err(_) => {
                            let error_summary = "swap_timeout";

                            record_model_swap_event_v0_4(
                                state,
                                FlightRecorderEventType::ModelSwapTimeout,
                                trace_id,
                                job.job_id,
                                workflow_run_id,
                                inputs.wp_id.as_str(),
                                mt.mt_id.as_str(),
                                &swap_request,
                                "model_swap_timeout",
                                Some("timeout"),
                                Some(error_summary),
                            )
                            .await;

                            if matches!(
                                swap_policy.fallback_strategy,
                                ModelSwapFallbackStrategy::ContinueWithCurrent
                            ) {
                                record_model_swap_event_v0_4(
                                    state,
                                    FlightRecorderEventType::ModelSwapRollback,
                                    trace_id,
                                    job.job_id,
                                    workflow_run_id,
                                    inputs.wp_id.as_str(),
                                    mt.mt_id.as_str(),
                                    &swap_request,
                                    "model_swap_rollback",
                                    Some("rollback"),
                                    Some(error_summary),
                                )
                                .await;

                                progress.current_state.active_model_level = from_level;
                                progress.updated_at = Utc::now();
                                write_json_atomic(&repo_root, &progress_abs, &progress)?;
                                write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                                false_completion_streak = 0;
                                iteration = 1;
                                continue;
                            }

                            progress.status = ProgressStatus::Failed;
                            progress.updated_at = Utc::now();
                            write_json_atomic(&repo_root, &progress_abs, &progress)?;
                            write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

                            let msg = "model swap timeout".to_string();
                            return Ok(RunJobOutcome {
                                state: JobState::Failed,
                                status_reason: "model_swap_timeout".to_string(),
                                output: Some(json!({
                                    "wp_id": inputs.wp_id,
                                    "reason": error_summary,
                                    "mt_definitions_ref": mt_definitions_ref,
                                    "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
                                    "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
                                    "model_swap_request_id": swap_request.request_id,
                                })),
                                error_message: Some(msg),
                            });
                        }
                    }

                    // NOTE: ModelSwapCompleted is emitted after a fresh post-swap context compile
                    // (right before the first inference on the target model).
                }

                false_completion_streak = 0;
                escalation_level = to_level;
                progress.current_state.active_model_level = escalation_level;
                iteration = 1;
                continue;
            }
        }
    }

    progress.status = ProgressStatus::Completed;
    progress.completed_at = Some(Utc::now());
    progress.updated_at = Utc::now();
    refresh_aggregate_stats(&mut progress);
    write_json_atomic(&repo_root, &progress_abs, &progress)?;
    write_json_atomic(&repo_root, &run_ledger_abs, &run_ledger)?;

    record_micro_task_event(
        state,
        FlightRecorderEventType::MicroTaskLoopCompleted,
        "FR-EVT-MT-009",
        "micro_task_loop_completed",
        trace_id,
        job.job_id,
        workflow_run_id,
        json!({ "wp_id": inputs.wp_id }),
    )
    .await;

    Ok(RunJobOutcome {
        state: JobState::Completed,
        status_reason: "completed".to_string(),
        output: Some(json!({
            "wp_id": inputs.wp_id,
            "mt_definitions_ref": mt_definitions_ref,
            "progress_artifact_ref": artifact_handle_for_rel(&progress_rel),
            "run_ledger_ref": artifact_handle_for_rel(&run_ledger_rel),
        })),
        error_message: None,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SpecRouterCapabilityRegistryDoc {
    entries: Vec<SpecRouterCapabilityRegistryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SpecRouterCapabilityRegistryEntry {
    capability_id: String,
    kind: String,
    risk_class: String,
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CapabilitySnapshotV1 {
    schema_version: String,
    spec_id: String,
    registry_version: String,
    allowed_capabilities: Vec<CapabilitySnapshotCapabilityV1>,
    allowed_tools: Vec<CapabilitySnapshotToolV1>,
    denied_capabilities: Vec<String>,
    generated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CapabilitySnapshotCapabilityV1 {
    capability_id: String,
    kind: String,
    risk_class: String,
    tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CapabilitySnapshotToolV1 {
    tool_id: String,
    engine_id: String,
    operation: String,
    capability_required: String,
    schema_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SpecRouterIdsHashCountV1 {
    ids_hash: String,
    count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SpecRouterPromptEnvelopeHashesV1 {
    stable_prefix_hash: String,
    variable_suffix_hash: String,
    full_prompt_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SpecRouterContextSnapshotV1 {
    context_snapshot_id: Uuid,
    job_id: String,
    step_id: String,
    created_at: DateTime<Utc>,
    determinism_mode: String,
    model_tier: String,
    model_id: String,
    policy_profile_id: String,
    layer_scope: String,
    scope_inputs_hash: String,
    retrieval_candidates: SpecRouterIdsHashCountV1,
    selected_sources: SpecRouterIdsHashCountV1,
    prompt_envelope_hashes: SpecRouterPromptEnvelopeHashesV1,
    #[serde(default)]
    artifact_handles: Vec<ArtifactHandle>,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_only_payload_ref: Option<ArtifactHandle>,

    // SpecPromptCompiler min fields (Master Spec §2.6.8.5.2)
    prompt_ref: ArtifactHandle,
    prompt_hash: String,
    capability_snapshot_ref: ArtifactHandle,
    capability_snapshot_hash: String,
    spec_prompt_pack_id: String,
    spec_prompt_pack_sha256: String,

    stable_prefix_tokens: u32,
    variable_suffix_tokens: u32,
    total_tokens: u32,
    truncation: spec_router::spec_prompt_compiler::PromptEnvelopeTruncationV1,
}

fn capability_kind_titlecase(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "surface" => "Surface",
        "engine" => "Engine",
        "runtime" => "Runtime",
        "integration" => "Integration",
        "model" => "Model",
        "workflow" => "Workflow",
        _ => "Runtime",
    }
}

fn risk_class_titlecase(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "critical" => "Critical",
        _ => "Low",
    }
}

fn format_capability_snapshot_table(snapshot: &CapabilitySnapshotV1) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push("| capability_id | kind | risk_class | tags |".to_string());
    lines.push("|---|---|---|---|".to_string());

    let mut caps = snapshot.allowed_capabilities.clone();
    caps.sort_by(|a, b| a.capability_id.cmp(&b.capability_id));
    for c in &caps {
        let tags = if c.tags.is_empty() {
            "".to_string()
        } else {
            c.tags.join(",")
        };
        lines.push(format!(
            "| {} | {} | {} | {} |",
            c.capability_id, c.kind, c.risk_class, tags
        ));
    }

    lines.join("\n")
}

fn spec_router_required_gates(
    mode: crate::role_mailbox::GovernanceMode,
    version_control: &crate::models::VersionControl,
) -> Vec<String> {
    match mode {
        crate::role_mailbox::GovernanceMode::GovStrict => {
            let mut gates = vec![
                "G-CODEX",
                "G-REFINE",
                "G-SPECLINT",
                "G-TASKBOARD",
                "G-WORKPACKET",
                "G-WORKTREE",
                "G-PRE",
                "G-POST",
                "G-ORCH",
                "G-VALIDATOR",
                "G-QUALITY",
            ]
            .into_iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
            if matches!(version_control, crate::models::VersionControl::Git) {
                gates.insert(3, "G-SAFETY-COMMIT".to_string());
            }
            gates
        }
        crate::role_mailbox::GovernanceMode::GovStandard => vec![
            "G-CODEX",
            "G-REFINE",
            "G-SPECLINT",
            "G-TASKBOARD",
            "G-WORKPACKET",
            "G-PRE",
            "G-POST",
            "G-ORCH",
            "G-VALIDATOR",
            "G-QUALITY",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect(),
        crate::role_mailbox::GovernanceMode::GovLight => Vec::new(),
    }
}

async fn write_bytes_artifact(
    publication: &crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationPermit<'_>,
    artifact_id: Uuid,
    layer: crate::storage::artifacts::ArtifactLayer,
    kind: crate::storage::artifacts::ArtifactPayloadKind,
    mime: String,
    filename_hint: Option<String>,
    payload_bytes: Vec<u8>,
    classification: crate::storage::artifacts::ArtifactClassification,
    exportable: bool,
    retention_ttl_days: Option<u32>,
    created_by_job_id: Option<Uuid>,
    source_entity_refs: Vec<crate::storage::EntityRef>,
    source_artifact_refs: Vec<ArtifactHandle>,
) -> Result<(crate::storage::artifacts::ArtifactManifest, ArtifactHandle), WorkflowError> {
    let content_hash = sha256_hex(&payload_bytes);
    let created_at = Utc::now();
    let manifest = crate::storage::artifacts::ArtifactManifest {
        artifact_id,
        layer,
        kind,
        mime,
        filename_hint,
        created_at,
        created_by_job_id,
        source_entity_refs,
        source_artifact_refs,
        content_hash: content_hash.clone(),
        size_bytes: payload_bytes.len() as u64,
        classification,
        exportable,
        retention_ttl_days,
        pinned: None,
        hash_basis: None,
        hash_exclude_paths: Vec::new(),
    };

    let persisted = publication.persist_file_artifact_owned(&manifest, &payload_bytes)
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let _registered = publication.register_persisted_artifact(&persisted).await?;
    let manifest = persisted.manifest().clone();

    let handle = ArtifactHandle::new(
        artifact_id,
        format!(
            "{}/payload",
            crate::storage::artifacts::artifact_root_rel(layer, artifact_id)
        ),
    );
    Ok((manifest, handle))
}

#[derive(Default)]
struct SpecRouterDeferredEffects {
    inference_event: Option<FlightRecorderEvent>,
    locus_create_wp: Option<locus::LocusCreateWpParams>,
}

async fn run_spec_router_job(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
    artifact_authority: Option<Arc<crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationAuthorization>>,
) -> Result<RunJobOutcome, WorkflowError> {
    let authority = artifact_authority.ok_or_else(||
        WorkflowError::Terminal("spec_router requires authenticated artifact publication authority".to_string()))?;
    let operation_state = state.clone();
    let operation_job = job.clone();
    spec_router_stage!("publication.open");
    let (outcome, deferred) = state
        .surreal
        .with_workspace_artifact_publication(&authority, move |publication| {
            Box::pin(async move {
                let mut deferred = SpecRouterDeferredEffects::default();
                spec_router_stage!("publication.execute");
                let outcome = run_spec_router_job_in_publication(
                    &operation_state,
                    &operation_job,
                    workflow_run_id,
                    trace_id,
                    &publication,
                    &mut deferred,
                )
                .await?;
                spec_router_stage!("publication.settle");
                Ok::<_, WorkflowError>((outcome, deferred))
            })
        })
        .await?;
    if let Some(event) = deferred.inference_event {
        record_event_safely(state, event).await;
    }
    if let Some(params) = deferred.locus_create_wp {
        spec_router_stage!("child.submit");
        submit_locus_create_wp(state, job, params).await?;
    }
    if let Some(output) = outcome.output.as_ref() {
        spec_router_stage!("publication.outputs");
        state.storage.set_job_outputs(&job.job_id.to_string(), Some(output.clone())).await?;
    }
    Ok(outcome)
}

async fn run_spec_router_job_in_publication(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
    publication: &crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationPermit<'_>,
    deferred: &mut SpecRouterDeferredEffects,
) -> Result<RunJobOutcome, WorkflowError> {
    let raw_inputs = match job.job_inputs.as_ref() {
        Some(inputs) => inputs.clone(),
        None => {
            return Ok(RunJobOutcome {
                state: JobState::Failed,
                status_reason: "invalid_job_inputs".to_string(),
                output: None,
                error_message: Some("job_inputs is required for spec_router".to_string()),
            });
        }
    };

    let profile: crate::models::SpecRouterJobProfile =
        match serde_json::from_value(raw_inputs.clone()) {
            Ok(profile) => profile,
            Err(err) => {
                return Ok(RunJobOutcome {
                    state: JobState::Failed,
                    status_reason: "invalid_job_inputs".to_string(),
                    output: None,
                    error_message: Some(format!("invalid SpecRouterJobProfile: {err}")),
                });
            }
        };

    let mut job_workspaces = job.entity_refs.iter()
        .filter(|entity| entity.entity_kind == "workspace")
        .map(|entity| entity.entity_id.as_str());
    let job_workspace = job_workspaces.next().ok_or_else(||
        WorkflowError::Terminal("spec_router requires one canonical job workspace".to_string()))?;
    if job_workspaces.next().is_some()
        || job_workspace != profile.workspace_id.to_string()
        || publication.workspace_parent().external_resource_id.as_str() != job_workspace
    {
        return Err(WorkflowError::Terminal("artifact publication workspace mismatch".to_string()));
    }

    let governance_mode = profile
        .mode_override
        .unwrap_or(crate::role_mailbox::GovernanceMode::GovStandard);
    let required_gates =
        spec_router_required_gates(governance_mode, &profile.workflow_context.version_control);
    let safety_commit_required = matches!(
        profile.workflow_context.version_control,
        crate::models::VersionControl::Git
    ) && !matches!(
        governance_mode,
        crate::role_mailbox::GovernanceMode::GovLight
    );

    let pack_id = profile
        .spec_prompt_pack_id
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "spec_router_pack@1".to_string());

    let workspace_root = publication.managed_root();

    let loaded_pack =
        match spec_router::spec_prompt_pack::load_spec_prompt_pack(&workspace_root, &pack_id) {
            Ok(pack) => pack,
            Err(err) => {
                return Ok(RunJobOutcome {
                    state: JobState::Failed,
                    status_reason: "missing_pack".to_string(),
                    output: None,
                    error_message: Some(err.to_string()),
                });
            }
        };

    let model_profile = state.llm_client.profile();
    let model_id = model_profile.model_id.clone();

    let mut pack = loaded_pack.pack.clone();
    pack.budgets.max_total_tokens = pack
        .budgets
        .max_total_tokens
        .min(model_profile.max_context_tokens);

    // Load prompt text from prompt_ref (artifact handle path)
    let prompt_rel =
        crate::storage::artifacts::normalize_materialized_path(&profile.prompt_ref.path)
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let prompt_abs = workspace_root.join(&prompt_rel);
    let prompt_bytes = match tokio::fs::read(&prompt_abs).await {
        Ok(bytes) => bytes,
        Err(err) => {
            return Ok(RunJobOutcome {
                state: JobState::Failed,
                status_reason: "missing_prompt_ref".to_string(),
                output: None,
                error_message: Some(format!(
                    "failed to read prompt_ref payload at {}: {}",
                    prompt_rel, err
                )),
            });
        }
    };
    let prompt_hash = sha256_hex(&prompt_bytes);
    let prompt_text = trim_utf8_bom(&String::from_utf8_lossy(&prompt_bytes)).to_string();

    // CapabilitySnapshot (minimal deterministic generation)
    let registry_path = workspace_root
        .join("assets")
        .join("capability_registry.json");
    let registry_bytes = tokio::fs::read(&registry_path).await.map_err(|e| {
        WorkflowError::Terminal(format!("capability_registry.json read failed: {e}"))
    })?;
    let capability_registry_version = sha256_hex(&registry_bytes);
    let reg_doc: SpecRouterCapabilityRegistryDoc = serde_json::from_slice(&registry_bytes)
        .map_err(|e| {
            WorkflowError::Terminal(format!("capability_registry.json parse failed: {e}"))
        })?;

    let allowed_profile = match state
        .capability_registry
        .profile_by_id(job.capability_profile_id.as_str())
    {
        Ok(profile) => profile,
        Err(err) => {
            return Ok(RunJobOutcome {
                state: JobState::Failed,
                status_reason: "invalid_capability_profile".to_string(),
                output: None,
                error_message: Some(err.to_string()),
            });
        }
    };

    let mut meta: BTreeMap<String, SpecRouterCapabilityRegistryEntry> = BTreeMap::new();
    for entry in reg_doc.entries {
        meta.insert(entry.capability_id.clone(), entry);
    }

    let mut allowed_ids = allowed_profile.allowed.clone();
    allowed_ids.sort();

    let mut allowed_capabilities: Vec<CapabilitySnapshotCapabilityV1> = Vec::new();
    for capability_id in allowed_ids {
        if let Some(m) = meta.get(&capability_id) {
            allowed_capabilities.push(CapabilitySnapshotCapabilityV1 {
                capability_id: capability_id.clone(),
                kind: capability_kind_titlecase(&m.kind).to_string(),
                risk_class: risk_class_titlecase(&m.risk_class).to_string(),
                tags: m.tags.clone(),
            });
        } else {
            allowed_capabilities.push(CapabilitySnapshotCapabilityV1 {
                capability_id: capability_id.clone(),
                kind: "Runtime".to_string(),
                risk_class: "Low".to_string(),
                tags: Vec::new(),
            });
        }
    }

    let capability_snapshot = CapabilitySnapshotV1 {
        schema_version: "hsk.capability_snapshot@1".to_string(),
        spec_id: profile.spec_intent_id.clone(),
        registry_version: capability_registry_version.clone(),
        allowed_capabilities,
        allowed_tools: Vec::new(),
        denied_capabilities: Vec::new(),
        generated_at: Utc::now().to_rfc3339(),
    };

    let capability_snapshot_table = format_capability_snapshot_table(&capability_snapshot);

    let cap_value = serde_json::to_value(&capability_snapshot)
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let cap_bytes = crate::llm::canonical_json_bytes_nfc(&cap_value);
    spec_router_stage!("artifact.capability_snapshot");
    let (cap_manifest, cap_handle) = write_bytes_artifact(
        publication,
        Uuid::now_v7(),
        crate::storage::artifacts::ArtifactLayer::L3,
        crate::storage::artifacts::ArtifactPayloadKind::File,
        "application/json".to_string(),
        Some("capability_snapshot.json".to_string()),
        cap_bytes,
        crate::storage::artifacts::ArtifactClassification::Low,
        true,
        None,
        Some(job.job_id),
        Vec::new(),
        vec![profile.prompt_ref.clone()],
    ).await?;

    // Deterministic SpecPromptCompiler compilation
    let tokenization = crate::tokenization::TokenizationRouter::new(
        Arc::new(crate::tokenization::TiktokenAdapter::default()),
        Arc::new(crate::tokenization::VibeTokenizer::default()),
    );

    let mut values: BTreeMap<String, String> = BTreeMap::new();
    values.insert("PROMPT_REF".to_string(), profile.prompt_ref.path.clone());
    values.insert("PROMPT_TEXT".to_string(), prompt_text);
    values.insert("WORKSPACE_ID".to_string(), profile.workspace_id.to_string());
    values.insert(
        "PROJECT_ID".to_string(),
        profile
            .project_id
            .map(|id| id.to_string())
            .unwrap_or_default(),
    );
    values.insert(
        "VERSION_CONTROL".to_string(),
        format!("{:?}", profile.workflow_context.version_control),
    );
    values.insert(
        "REPO_ROOT".to_string(),
        profile
            .workflow_context
            .repo_root
            .clone()
            .unwrap_or_default(),
    );
    values.insert(
        "CAPABILITY_SNAPSHOT_TABLE".to_string(),
        capability_snapshot_table,
    );
    values.insert(
        "GOVERNANCE_MODE".to_string(),
        governance_mode.as_str().to_string(),
    );
    values.insert("REQUIRED_GATES".to_string(), required_gates.join(", "));

    let envelope = match spec_router::spec_prompt_compiler::compile_spec_router_envelope(
        &pack,
        &values,
        &tokenization,
        &model_id,
    ) {
        Ok(env) => env,
        Err(err) => {
            let status_reason = match err {
                spec_router::spec_prompt_compiler::SpecPromptCompilerError::MissingRequiredPlaceholder { .. } => {
                    "missing_required_placeholder"
                }
                spec_router::spec_prompt_compiler::SpecPromptCompilerError::BudgetExceeded { .. } => {
                    "budget_exceeded"
                }
                _ => "prompt_compile_failed",
            };
            return Ok(RunJobOutcome {
                state: JobState::Failed,
                status_reason: status_reason.to_string(),
                output: None,
                error_message: Some(err.to_string()),
            });
        }
    };

    let full_prompt_text =
        spec_router::spec_prompt_compiler::render_prompt_envelope_text(&envelope);

    // Local-only prompt payload artifact (sensitive)
    spec_router_stage!("artifact.prompt_payload");
    let (_prompt_payload_manifest, prompt_payload_handle) = write_bytes_artifact(
        publication,
        Uuid::now_v7(),
        crate::storage::artifacts::ArtifactLayer::L3,
        crate::storage::artifacts::ArtifactPayloadKind::PromptPayload,
        "text/plain".to_string(),
        Some("spec_router_prompt.txt".to_string()),
        full_prompt_text.as_bytes().to_vec(),
        crate::storage::artifacts::ArtifactClassification::High,
        false,
        Some(30),
        Some(job.job_id),
        Vec::new(),
        vec![profile.prompt_ref.clone(), cap_handle.clone()],
    ).await?;

    // ContextSnapshot artifact (minimal but includes SpecPromptCompiler provenance)
    let scope_inputs_hash = sha256_hex(&crate::llm::canonical_json_bytes_nfc(
        &job.job_inputs.clone().unwrap_or_else(|| json!({})),
    ));
    let empty_ids_hash = sha256_hex(&crate::llm::canonical_json_bytes_nfc(&json!([])));
    let model_tier = match model_profile.model_tier {
        crate::llm::ModelTier::Cloud => "cloud",
        crate::llm::ModelTier::Local => "local",
    };

    let context_snapshot_id = Uuid::now_v7();
    let context_snapshot = SpecRouterContextSnapshotV1 {
        context_snapshot_id,
        job_id: job.job_id.to_string(),
        step_id: "spec_router".to_string(),
        created_at: Utc::now(),
        determinism_mode: "strict".to_string(),
        model_tier: model_tier.to_string(),
        model_id: model_id.clone(),
        policy_profile_id: job.capability_profile_id.clone(),
        layer_scope: "document".to_string(),
        scope_inputs_hash,
        retrieval_candidates: SpecRouterIdsHashCountV1 {
            ids_hash: empty_ids_hash.clone(),
            count: 0,
        },
        selected_sources: SpecRouterIdsHashCountV1 {
            ids_hash: empty_ids_hash.clone(),
            count: 0,
        },
        prompt_envelope_hashes: SpecRouterPromptEnvelopeHashesV1 {
            stable_prefix_hash: envelope.stable_prefix_hash.clone(),
            variable_suffix_hash: envelope.variable_suffix_hash.clone(),
            full_prompt_hash: envelope.full_prompt_hash.clone(),
        },
        artifact_handles: vec![profile.prompt_ref.clone(), cap_handle.clone()],
        warnings: Vec::new(),
        local_only_payload_ref: Some(prompt_payload_handle.clone()),
        prompt_ref: profile.prompt_ref.clone(),
        prompt_hash: prompt_hash.clone(),
        capability_snapshot_ref: cap_handle.clone(),
        capability_snapshot_hash: cap_manifest.content_hash.clone(),
        spec_prompt_pack_id: loaded_pack.pack_id.clone(),
        spec_prompt_pack_sha256: loaded_pack.pack_sha256.clone(),
        stable_prefix_tokens: envelope.stable_prefix_tokens,
        variable_suffix_tokens: envelope.variable_suffix_tokens,
        total_tokens: envelope.total_tokens,
        truncation: envelope.truncation.clone(),
    };

    let cs_value = serde_json::to_value(&context_snapshot)
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let cs_bytes = crate::llm::canonical_json_bytes_nfc(&cs_value);
    spec_router_stage!("artifact.context_snapshot");
    let (_cs_manifest, cs_handle) = write_bytes_artifact(
        publication,
        context_snapshot_id,
        crate::storage::artifacts::ArtifactLayer::L3,
        crate::storage::artifacts::ArtifactPayloadKind::File,
        "application/json".to_string(),
        Some("context_snapshot.json".to_string()),
        cs_bytes,
        crate::storage::artifacts::ArtifactClassification::Low,
        true,
        None,
        Some(job.job_id),
        Vec::new(),
        vec![
            profile.prompt_ref.clone(),
            cap_handle.clone(),
            prompt_payload_handle.clone(),
        ],
    ).await?;

    // Call the LLM with deterministic prompt text
    let req = CompletionRequest::new(trace_id, full_prompt_text, model_id.clone());
    let response = match state.llm_client.completion(req).await {
        Ok(response) => response,
        Err(err) => {
            return Ok(RunJobOutcome {
                state: JobState::Failed,
                status_reason: "llm_error".to_string(),
                output: None,
                error_message: Some(err.to_string()),
            });
        }
    };

    let response_hash = sha256_hex_str(&response.text);

    let prompt_envelope_hashes = context_snapshot.prompt_envelope_hashes.clone();
    let truncation = context_snapshot.truncation.clone();
    let spec_prompt_pack_id = loaded_pack.pack_id.clone();
    let spec_prompt_pack_sha256 = loaded_pack.pack_sha256.clone();

    // Record required provenance in Flight Recorder (Master Spec §2.6.8.5.2)
    deferred.inference_event = Some(FlightRecorderEvent::new(
            FlightRecorderEventType::LlmInference,
            FlightRecorderActor::Agent,
            trace_id,
            json!({
                "type": "llm_inference",
                "trace_id": trace_id.to_string(),
                "model_id": model_id.clone(),
                "token_usage": {
                    "prompt_tokens": response.usage.prompt_tokens,
                    "completion_tokens": response.usage.completion_tokens,
                    "total_tokens": response.usage.total_tokens,
                },
                "latency_ms": response.latency_ms,
                "prompt_hash": prompt_envelope_hashes.full_prompt_hash.clone(),
                "response_hash": response_hash,

                "spec_prompt_pack_id": spec_prompt_pack_id.clone(),
                "spec_prompt_pack_sha256": spec_prompt_pack_sha256.clone(),
                "context_snapshot_id": context_snapshot_id.to_string(),
                "prompt_envelope": {
                    "stable_prefix_hash": prompt_envelope_hashes.stable_prefix_hash.clone(),
                    "variable_suffix_hash": prompt_envelope_hashes.variable_suffix_hash.clone(),
                    "full_prompt_hash": prompt_envelope_hashes.full_prompt_hash.clone(),
                },
                "token_counts": {
                    "stable_prefix_tokens": context_snapshot.stable_prefix_tokens,
                    "variable_suffix_tokens": context_snapshot.variable_suffix_tokens,
                    "total_tokens": context_snapshot.total_tokens,
                },
                "truncation": truncation.clone(),
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string())
        .with_model_id(model_id.clone()));

    // Emit SpecIntent + SpecRouterDecision artifacts with locked provenance fields.
    let spec_intent = json!({
        "spec_id": profile.spec_intent_id.clone(),
        "prompt_ref": profile.prompt_ref.clone(),
        "prompt_type": "SpecFeature",
        "detected_capabilities": [],
        "risk_flags": [],
        "requested_outputs": ["SpecArtifact"],

        "spec_prompt_pack_id": spec_prompt_pack_id.clone(),
        "spec_prompt_pack_sha256": spec_prompt_pack_sha256.clone(),
        "capability_snapshot_ref": context_snapshot.capability_snapshot_ref.clone(),

        "context_snapshot_id": context_snapshot_id.to_string(),
        "prompt_envelope_stable_prefix_hash": prompt_envelope_hashes.stable_prefix_hash.clone(),
        "prompt_envelope_variable_suffix_hash": prompt_envelope_hashes.variable_suffix_hash.clone(),
        "prompt_envelope_full_prompt_hash": prompt_envelope_hashes.full_prompt_hash.clone(),

        "capability_registry_version": capability_registry_version.clone(),
        "created_at": Utc::now(),

        "token_counts": {
            "stable_prefix_tokens": context_snapshot.stable_prefix_tokens,
            "variable_suffix_tokens": context_snapshot.variable_suffix_tokens,
            "total_tokens": context_snapshot.total_tokens,
        },
        "truncation": truncation.clone(),
    });

    let decision = json!({
        "spec_id": profile.spec_intent_id.clone(),
        "governance_mode": governance_mode,
        "spec_template_id": "FeatureSpec",
        "required_roles": ["coder", "validator"],
        "required_gates": required_gates.clone(),
        "work_packet_required": !matches!(governance_mode, crate::role_mailbox::GovernanceMode::GovLight),
        "task_board_required": !matches!(governance_mode, crate::role_mailbox::GovernanceMode::GovLight),
        "workflow_context": profile.workflow_context.clone(),
        "safety_commit_required": safety_commit_required,

        "spec_prompt_pack_id": spec_prompt_pack_id.clone(),
        "spec_prompt_pack_sha256": spec_prompt_pack_sha256.clone(),
        "capability_snapshot_ref": context_snapshot.capability_snapshot_ref.clone(),
        "capability_registry_version": capability_registry_version.clone(),

        "context_snapshot_id": context_snapshot_id.to_string(),
        "prompt_envelope_stable_prefix_hash": prompt_envelope_hashes.stable_prefix_hash.clone(),
        "prompt_envelope_variable_suffix_hash": prompt_envelope_hashes.variable_suffix_hash.clone(),
        "prompt_envelope_full_prompt_hash": prompt_envelope_hashes.full_prompt_hash.clone(),

        "token_counts": {
            "stable_prefix_tokens": context_snapshot.stable_prefix_tokens,
            "variable_suffix_tokens": context_snapshot.variable_suffix_tokens,
            "total_tokens": context_snapshot.total_tokens,
        },
        "truncation": truncation.clone(),
    });

    let spec_intent_bytes = crate::llm::canonical_json_bytes_nfc(&spec_intent);
    spec_router_stage!("artifact.spec_intent");
    let (_intent_manifest, intent_handle) = write_bytes_artifact(
        publication,
        Uuid::now_v7(),
        crate::storage::artifacts::ArtifactLayer::L3,
        crate::storage::artifacts::ArtifactPayloadKind::File,
        "application/json".to_string(),
        Some("spec_intent.json".to_string()),
        spec_intent_bytes,
        crate::storage::artifacts::ArtifactClassification::Low,
        true,
        None,
        Some(job.job_id),
        Vec::new(),
        vec![
            profile.prompt_ref.clone(),
            cs_handle.clone(),
            context_snapshot.capability_snapshot_ref.clone(),
        ],
    ).await?;

    let decision_bytes = crate::llm::canonical_json_bytes_nfc(&decision);
    spec_router_stage!("artifact.decision");
    let (_decision_manifest, decision_handle) = write_bytes_artifact(
        publication,
        Uuid::now_v7(),
        crate::storage::artifacts::ArtifactLayer::L3,
        crate::storage::artifacts::ArtifactPayloadKind::File,
        "application/json".to_string(),
        Some("spec_router_decision.json".to_string()),
        decision_bytes,
        crate::storage::artifacts::ArtifactClassification::Low,
        true,
        None,
        Some(job.job_id),
        Vec::new(),
        vec![
            profile.prompt_ref.clone(),
            cs_handle.clone(),
            context_snapshot.capability_snapshot_ref.clone(),
        ],
    ).await?;

    spec_router_stage!("artifact.spec_artifact");
    let (_spec_manifest, spec_handle) = write_bytes_artifact(
        publication,
        Uuid::now_v7(),
        crate::storage::artifacts::ArtifactLayer::L3,
        crate::storage::artifacts::ArtifactPayloadKind::Report,
        "text/markdown".to_string(),
        Some("spec_artifact.md".to_string()),
        response.text.as_bytes().to_vec(),
        crate::storage::artifacts::ArtifactClassification::Medium,
        true,
        None,
        Some(job.job_id),
        Vec::new(),
        vec![intent_handle.clone(), decision_handle.clone()],
    ).await?;

    deferred.locus_create_wp = build_spec_router_locus_create_wp_params(&raw_inputs, governance_mode)?;

    let output = json!({
        "schema_version": "hsk.spec_router.job_output@v1",
        "spec_id": profile.spec_intent_id,
        "spec_intent_ref": intent_handle,
        "spec_router_decision_ref": decision_handle,
        "spec_artifact_ref": spec_handle,
        "capability_snapshot_ref": context_snapshot.capability_snapshot_ref,
        "context_snapshot_id": context_snapshot_id.to_string(),
        "context_snapshot_ref": cs_handle,
        "spec_prompt_pack_id": pack_id,
        "spec_prompt_pack_sha256": context_snapshot.spec_prompt_pack_sha256,
        "prompt_envelope_hashes": context_snapshot.prompt_envelope_hashes,
        "token_counts": {
            "stable_prefix_tokens": context_snapshot.stable_prefix_tokens,
            "variable_suffix_tokens": context_snapshot.variable_suffix_tokens,
            "total_tokens": context_snapshot.total_tokens,
        },
        "truncation": context_snapshot.truncation,
    });

    Ok(RunJobOutcome {
        state: JobState::Completed,
        status_reason: "completed".to_string(),
        output: Some(output),
        error_message: None,
    })
}

async fn execute_terminal_job(
    state: &AppState,
    job: &AiJob,
    trace_id: Uuid,
) -> Result<Value, WorkflowError> {
    let inputs = parse_inputs(job.job_inputs.as_ref());

    let program = inputs
        .get("program")
        .and_then(|v| v.as_str())
        .ok_or_else(|| WorkflowError::Terminal("program is required".into()))?;
    let args: Vec<String> = match inputs.get("args").and_then(|v| v.as_array()) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        None => Vec::new(),
    };
    let session_id = resolve_job_session_id(
        state,
        job,
        inputs.get("session_id").and_then(|v| v.as_str()),
    )
    .await;
    let timeout_ms = inputs.get("timeout_ms").and_then(|v| v.as_u64());
    let max_output_bytes = inputs.get("max_output_bytes").and_then(|v| v.as_u64());
    let cwd = inputs
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(PathBuf::from);

    let mut env_overrides = HashMap::new();
    if let Some(env) = inputs.get("env_overrides").and_then(|v| v.as_object()) {
        for (k, v) in env.iter() {
            let value = if v.is_null() {
                None
            } else {
                v.as_str().map(|s| s.to_string())
            };
            env_overrides.insert(k.to_string(), value);
        }
    }

    let job_id = Some(job.job_id.to_string());
    let session_type =
        crate::terminal::session::TerminalSessionType::derive(None, job_id.as_ref(), None);
    let request = TerminalRequest {
        command: program.to_string(),
        args: args.clone(),
        cwd,
        mode: TerminalMode::NonInteractive,
        timeout_ms,
        max_output_bytes,
        env_overrides,
        capture_stdout: true,
        capture_stderr: true,
        stdin_chunks: Vec::new(),
        idempotency_key: None,
        job_context: JobContext {
            job_id: job_id.clone(),
            model_id: None,
            session_id: session_id.clone(),
            capability_profile_id: Some(job.capability_profile_id.clone()),
            capability_id: Some("terminal.exec".to_string()),
            wsids: Vec::new(),
        },
        granted_capabilities: Vec::new(),
        requested_capability: Some("terminal.exec".to_string()),
        session_type,
        human_consent_obtained: false,
    };

    let cfg = TerminalConfig::with_session_scoped_denies(session_id.as_deref());
    let guards: Vec<Box<dyn TerminalGuard>> = vec![Box::new(DefaultTerminalGuard)];
    let redactor = PatternRedactor;

    let output = TerminalService::run_command(
        request,
        &cfg,
        state.capability_registry.as_ref(),
        state.flight_recorder.as_ref(),
        trace_id,
        &redactor,
        &guards,
    )
    .await
    .map_err(|e| WorkflowError::Terminal(e.to_string()))?;

    let payload = json!({
        "job_kind": job.job_kind.as_str(),
        "program": program,
        "args": args,
        "status_code": output.exit_code,
        "stdout": output.stdout,
        "stderr": output.stderr,
        "timed_out": output.timed_out,
        "truncated_bytes": output.truncated_bytes,
        "duration_ms": output.duration_ms
    });

    if output.exit_code != 0 || output.timed_out {
        return Err(WorkflowError::Terminal(format!(
            "command exited with code {}{}",
            output.exit_code,
            if output.timed_out { " (timed out)" } else { "" }
        )));
    }

    Ok(payload)
}

// =============================================================================
// Loom Preview Generation (WP-1-Loom-MVP-v1)
// =============================================================================

const LOOM_PREVIEW_GENERATE_PROTOCOL_ID_V1: &str = "hsk.loom.preview_generate@v1";

static LOOM_PREVIEW_SEMAPHORE: Lazy<tokio::sync::Semaphore> =
    Lazy::new(|| tokio::sync::Semaphore::new(2));

async fn run_loom_preview_generate_job(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
) -> Result<RunJobOutcome, WorkflowError> {
    if job.protocol_id != LOOM_PREVIEW_GENERATE_PROTOCOL_ID_V1 {
        return Ok(RunJobOutcome {
            state: JobState::Poisoned,
            status_reason: "invalid_protocol_id".to_string(),
            output: None,
            error_message: Some("invalid protocol_id for loom_preview_generate".to_string()),
        });
    }

    let inputs = parse_inputs(job.job_inputs.as_ref());
    let workspace_id = inputs
        .get("workspace_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| WorkflowError::Terminal("workspace_id is required".into()))?;
    let block_id = inputs
        .get("block_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| WorkflowError::Terminal("block_id is required".into()))?;
    let asset_id = inputs
        .get("asset_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| WorkflowError::Terminal("asset_id is required".into()))?;

    let ctx = crate::storage::WriteContext {
        actor_kind: crate::storage::WriteActorKind::System,
        actor_id: None,
        job_id: Some(job.job_id),
        workflow_id: Some(workflow_run_id),
    };

    let _permit = LOOM_PREVIEW_SEMAPHORE
        .acquire()
        .await
        .map_err(|_| WorkflowError::Terminal("loom preview semaphore closed".into()))?;

    let latest_job = state.storage.get_ai_job(&job.job_id.to_string()).await?;
    if latest_job.state == JobState::Cancelled {
        let _ = state
            .storage
            .set_loom_block_preview(
                &ctx,
                workspace_id,
                block_id,
                crate::storage::PreviewStatus::Failed,
                None,
                None,
            )
            .await;

        let payload = json!({
            "workspace_id": workspace_id,
            "block_id": block_id,
            "asset_id": asset_id,
            "preview_status": "failed",
            "reason": "cancelled",
        });
        state
            .storage
            .set_job_outputs(&job.job_id.to_string(), Some(payload.clone()))
            .await?;

        return Ok(RunJobOutcome {
            state: JobState::Cancelled,
            status_reason: "cancelled".to_string(),
            output: Some(payload),
            error_message: None,
        });
    }

    let asset = state.storage.get_asset(workspace_id, asset_id).await?;
    let handshake_root = crate::loom_fs::resolve_handshake_root()
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    // WAIVER [CX-573E]: timing-only instrumentation; no determinism impact
    let started = std::time::Instant::now();
    let original_bytes = crate::loom_fs::read_loom_asset_bytes(
        state.storage.as_ref(),
        &ctx,
        &handshake_root,
        &asset,
    )
    .await?;
    let retention_ttl_days = state
        .storage
        .get_loom_artifact_binding(workspace_id, asset_id)
        .await?
        .ok_or_else(|| WorkflowError::Terminal("Loom original artifact binding missing".to_owned()))?
        .retention_ttl_days;

    if !asset.mime.starts_with("image/") {
        // MT-259 HONEST DEVIATION: no video decoder is bundled (Cargo.toml ships
        // the `image` crate for PNG/JPEG only; adding ffmpeg would require a
        // lockfile-pinned native decoder, deferred). For video we record an
        // honest `failed` poster tier (NOT a synthetic/faked poster) with a real
        // failure_reason, so the tier lands in the visible retry queue
        // (list_failed_media_tiers) and POST .../tiers/poster/retry can requeue
        // it (status -> pending, attempt_count++). The full video itself is
        // still served byte-exact via the Range endpoint. When a decoder is
        // bundled in a later MT, this branch produces a real poster frame.
        let is_video = asset.mime.starts_with("video/");
        let reason = if is_video {
            "no_video_decoder_bundled"
        } else {
            "unsupported_mime"
        };
        if is_video {
            state
                .storage
                .upsert_media_tier(
                    &ctx,
                    crate::storage::MediaTierUpsert {
                        workspace_id: workspace_id.to_string(),
                        asset_id: asset_id.to_string(),
                        tier: crate::storage::MediaTier::Poster,
                        status: crate::storage::MediaTierStatus::Failed,
                        tier_asset_id: None,
                        content_hash: None,
                        failure_reason: Some(reason.to_string()),
                    },
                )
                .await?;
        }

        state
            .storage
            .set_loom_block_preview(
                &ctx,
                workspace_id,
                block_id,
                crate::storage::PreviewStatus::Failed,
                None,
                None,
            )
            .await?;

        let payload = json!({
            "workspace_id": workspace_id,
            "block_id": block_id,
            "asset_id": asset_id,
            "preview_status": "failed",
            "reason": reason,
        });
        state
            .storage
            .set_job_outputs(&job.job_id.to_string(), Some(payload.clone()))
            .await?;

        return Ok(RunJobOutcome {
            state: JobState::CompletedWithIssues,
            status_reason: reason.to_string(),
            output: Some(payload),
            error_message: None,
        });
    }

    let thumb = image::load_from_memory(&original_bytes)
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?
        .thumbnail(256, 256);

    let mut out = Vec::new();
    {
        let mut cursor = std::io::Cursor::new(&mut out);
        thumb
            .write_to(&mut cursor, image::ImageFormat::Png)
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    }

    let thumbnail_hash = {
        let mut h = Sha256::new();
        h.update(&out);
        hex::encode(h.finalize())
    };

    let thumbnail_asset = crate::loom_fs::materialize_loom_asset(
        state.storage.as_ref(),
        &ctx,
        &handshake_root,
        crate::storage::NewAsset {
            workspace_id: workspace_id.to_string(),
            kind: "thumbnail".to_string(),
            mime: "image/png".to_string(),
            original_filename: None,
            content_hash: thumbnail_hash.clone(),
            size_bytes: out.len() as i64,
            width: Some(thumb.width() as i64),
            height: Some(thumb.height() as i64),
            classification: asset.classification.clone(),
            exportable: asset.exportable,
            is_proxy_of: Some(asset.asset_id.clone()),
            proxy_asset_id: None,
        },
        &out,
        retention_ttl_days,
    )
    .await?;

    let thumbnail_asset_id = thumbnail_asset.asset_id.clone();

    // MT-259 MediaCacheTiers: in addition to the legacy block-keyed thumbnail
    // slot, record per-asset, per-tier rows so the view renders from tiers and
    // the pyramid (thumb -> preview -> full) is real and regenerable.
    //
    // thumb tier: the 256px PNG we just generated.
    state
        .storage
        .upsert_media_tier(
            &ctx,
            crate::storage::MediaTierUpsert {
                workspace_id: workspace_id.to_string(),
                asset_id: asset_id.to_string(),
                tier: crate::storage::MediaTier::Thumb,
                status: crate::storage::MediaTierStatus::Ready,
                tier_asset_id: Some(thumbnail_asset_id.clone()),
                content_hash: Some(thumbnail_hash.clone()),
                failure_reason: None,
            },
        )
        .await?;

    // preview tier: a mid-resolution (<=1024px) PNG for the in-editor preview
    // step between thumb-grid and full-res.
    let preview_img = image::load_from_memory(&original_bytes)
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?
        .thumbnail(1024, 1024);
    let mut preview_out = Vec::new();
    {
        let mut cursor = std::io::Cursor::new(&mut preview_out);
        preview_img
            .write_to(&mut cursor, image::ImageFormat::Png)
            .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    }
    let preview_hash = {
        let mut h = Sha256::new();
        h.update(&preview_out);
        hex::encode(h.finalize())
    };
    let preview_asset = crate::loom_fs::materialize_loom_asset(
        state.storage.as_ref(),
        &ctx,
        &handshake_root,
        crate::storage::NewAsset {
            workspace_id: workspace_id.to_string(),
            kind: "preview".to_string(),
            mime: "image/png".to_string(),
            original_filename: None,
            content_hash: preview_hash.clone(),
            size_bytes: preview_out.len() as i64,
            width: Some(preview_img.width() as i64),
            height: Some(preview_img.height() as i64),
            classification: asset.classification.clone(),
            exportable: asset.exportable,
            is_proxy_of: Some(asset.asset_id.clone()),
            proxy_asset_id: None,
        },
        &preview_out,
        retention_ttl_days,
    )
    .await?;
    state
        .storage
        .upsert_media_tier(
            &ctx,
            crate::storage::MediaTierUpsert {
                workspace_id: workspace_id.to_string(),
                asset_id: asset_id.to_string(),
                tier: crate::storage::MediaTier::Preview,
                status: crate::storage::MediaTierStatus::Ready,
                tier_asset_id: Some(preview_asset.asset_id.clone()),
                content_hash: Some(preview_hash.clone()),
                failure_reason: None,
            },
        )
        .await?;

    // full tier: points back at the ORIGINAL asset (no derived blob); always
    // ready once the source exists. Tiers are derived; the original is authority.
    state
        .storage
        .upsert_media_tier(
            &ctx,
            crate::storage::MediaTierUpsert {
                workspace_id: workspace_id.to_string(),
                asset_id: asset_id.to_string(),
                tier: crate::storage::MediaTier::Full,
                status: crate::storage::MediaTierStatus::Ready,
                tier_asset_id: Some(asset.asset_id.clone()),
                content_hash: Some(asset.content_hash.clone()),
                failure_reason: None,
            },
        )
        .await?;

    state
        .storage
        .set_loom_block_preview(
            &ctx,
            workspace_id,
            block_id,
            crate::storage::PreviewStatus::Generated,
            Some(thumbnail_asset_id.clone()),
            None,
        )
        .await?;

    let duration_ms = started.elapsed().as_millis() as u64;
    record_event_safely(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::LoomPreviewGenerated,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "type": "loom_preview_generated",
                "block_id": block_id,
                // The ORIGINAL asset the pyramid derives from.
                "asset_id": asset_id,
                // Legacy single-slot thumbnail asset (kept for back-compat).
                "thumbnail_asset_id": thumbnail_asset_id,
                "preview_tier": 1,
                "format": "png",
                "duration_ms": duration_ms,
                // MT-259: the receipt now carries the full per-tier pyramid it
                // produced (thumb -> preview -> full), each with the derived
                // asset id, so the receipt records the tier dimension rather
                // than a single hardcoded slot.
                "tiers": [
                    {
                        "tier": "thumb",
                        "status": "ready",
                        "tier_asset_id": thumbnail_asset_id,
                        "content_hash": thumbnail_hash,
                    },
                    {
                        "tier": "preview",
                        "status": "ready",
                        "tier_asset_id": preview_asset.asset_id,
                        "content_hash": preview_hash,
                    },
                    {
                        "tier": "full",
                        "status": "ready",
                        "tier_asset_id": asset.asset_id,
                        "content_hash": asset.content_hash,
                    },
                ],
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string())
        .with_wsids(vec![workspace_id.to_string()]),
    )
    .await;

    let payload = json!({
        "workspace_id": workspace_id,
        "block_id": block_id,
        "asset_id": asset_id,
        "thumbnail_asset_id": thumbnail_asset_id,
        "preview_status": "generated",
        "duration_ms": duration_ms,
    });
    state
        .storage
        .set_job_outputs(&job.job_id.to_string(), Some(payload.clone()))
        .await?;

    Ok(RunJobOutcome {
        state: JobState::Completed,
        status_reason: "completed".to_string(),
        output: Some(payload),
        error_message: None,
    })
}

const FEMS_PROTOCOL_MEMORY_EXTRACT_V0_1: &str = "memory_extract_v0.1";
const FEMS_PROTOCOL_MEMORY_CONSOLIDATE_V0_1: &str = "memory_consolidate_v0.1";
const FEMS_PROTOCOL_MEMORY_FORGET_V0_1: &str = "memory_forget_v0.1";
const FEMS_PROTOCOL_MEMORY_HYGIENE_V0_1: &str = "memory_hygiene_v0.1";
const FEMS_RESULT_SCHEMA_V0_1: &str = "hsk.fems.result@0.1";
const FEMS_MEMORY_PROPOSAL_SCHEMA_V0_1: &str = "hsk.memory_write_proposal@0.1";
const FEMS_MEMORY_COMMIT_REPORT_SCHEMA_V0_1: &str = "hsk.memory_commit_report@0.1";
const FEMS_MEMORY_PACK_SCHEMA_V0_1: &str = "hsk.memory_pack@0.1";
const FEMS_MAX_PACK_TOKENS_DEFAULT: u32 = 500;
const FEMS_MAX_PACK_ITEMS_DEFAULT: usize = 24;
const FEMS_MAX_SOURCE_REFS_PER_ITEM: usize = 4;
const FEMS_MAX_ITEM_CONTENT_CHARS: usize = 4096;
const FEMS_CONTENT_EXCERPT_CHARS: usize = 160;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct FemsSourceRefInput {
    #[serde(default)]
    source_ref_id: String,
    #[serde(default)]
    source_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct FemsInputItem {
    #[serde(default)]
    memory_id: String,
    #[serde(default = "fems_default_memory_class")]
    memory_class: String,
    #[serde(default = "fems_default_trust_level")]
    trust_level: String,
    #[serde(default = "fems_default_classification")]
    classification: String,
    #[serde(default = "fems_default_status")]
    status: String,
    #[serde(default)]
    memory_type: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    content_hash: String,
    #[serde(default)]
    source_hash: String,
    #[serde(default)]
    source_ref_id: String,
    #[serde(default)]
    source_refs: Vec<FemsSourceRefInput>,
    #[serde(default)]
    requires_review: bool,
    #[serde(default)]
    token_estimate: Option<u32>,
    #[serde(default)]
    priority: Option<i32>,
    #[serde(default)]
    operation: Option<String>,
}

fn fems_default_memory_class() -> String {
    "working".to_string()
}

fn fems_default_trust_level() -> String {
    "untrusted".to_string()
}

fn fems_default_classification() -> String {
    "medium".to_string()
}

fn fems_default_status() -> String {
    "active".to_string()
}

fn is_fems_protocol(protocol_id: &str) -> bool {
    matches!(
        protocol_id,
        FEMS_PROTOCOL_MEMORY_EXTRACT_V0_1
            | FEMS_PROTOCOL_MEMORY_CONSOLIDATE_V0_1
            | FEMS_PROTOCOL_MEMORY_FORGET_V0_1
            | FEMS_PROTOCOL_MEMORY_HYGIENE_V0_1
    )
}

fn is_fems_commit_protocol(protocol_id: &str) -> bool {
    matches!(
        protocol_id,
        FEMS_PROTOCOL_MEMORY_CONSOLIDATE_V0_1 | FEMS_PROTOCOL_MEMORY_FORGET_V0_1
    )
}

pub(crate) fn fems_memory_pack_persistence_required(
    job_kind: &JobKind,
    protocol_id: &str,
    job_inputs: Option<&Value>,
    job_outputs: Option<&Value>,
) -> Result<bool, WorkflowError> {
    if !matches!(job_kind, JobKind::WorkflowRun) || !is_fems_protocol(protocol_id)
        || protocol_id == FEMS_PROTOCOL_MEMORY_HYGIENE_V0_1
    {
        return Ok(false);
    }
    let inputs = parse_inputs(job_inputs);
    let Ok(requested) = parse_memory_policy(&inputs) else {
        return Ok(false);
    };
    let policy = parse_memory_policy_from_output_value(job_outputs).unwrap_or(requested);
    if policy == MemoryPolicy::Ephemeral {
        return Ok(false);
    }
    Ok(validate_fems_items(parse_fems_items(&inputs)).is_ok_and(|items| !items.is_empty()))
}

fn parse_memory_policy_value(raw: &str) -> Result<MemoryPolicy, WorkflowError> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "EPHEMERAL" => Ok(MemoryPolicy::Ephemeral),
        "SESSION_SCOPED" => Ok(MemoryPolicy::SessionScoped),
        "WORKSPACE_SCOPED" => Ok(MemoryPolicy::WorkspaceScoped),
        _ => Err(WorkflowError::Terminal(format!(
            "invalid memory_policy: {raw}"
        ))),
    }
}

fn parse_memory_policy(inputs: &Value) -> Result<MemoryPolicy, WorkflowError> {
    let raw = inputs
        .get("memory_policy")
        .and_then(|v| v.as_str())
        .unwrap_or("WORKSPACE_SCOPED");
    parse_memory_policy_value(raw)
}

fn parse_memory_policy_from_outputs(job: &AiJob) -> Option<MemoryPolicy> {
    parse_memory_policy_from_output_value(job.job_outputs.as_ref())
}

fn parse_memory_policy_from_output_value(outputs: Option<&Value>) -> Option<MemoryPolicy> {
    let outputs = outputs?;
    let raw = outputs.get("memory_policy")?.as_str()?;
    parse_memory_policy_value(raw).ok()
}

fn resolve_effective_memory_policy(
    job: &AiJob,
    inputs: &Value,
    provider_is_cloud: bool,
    cloud_consent: bool,
) -> Result<MemoryPolicy, WorkflowError> {
    let requested = parse_memory_policy(inputs)?;
    let mut effective = parse_memory_policy_from_outputs(job).unwrap_or(requested);
    // Server-side enforcement: cloud runs without consent must not inject workspace-wide memory.
    if provider_is_cloud && !cloud_consent && effective == MemoryPolicy::WorkspaceScoped {
        effective = MemoryPolicy::SessionScoped;
    }
    Ok(effective)
}

fn deterministic_uuid_from_seed(seed: &str) -> Uuid {
    let digest = Sha256::digest(seed.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC4122 variant + v4 UUID, but deterministic from seed.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn deterministic_rfc3339_from_seed(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    let offset_secs = u64::from_be_bytes(bytes) % 3_153_600_000; // 100 years
    let base = 1_577_836_800i64; // 2020-01-01T00:00:00Z
    let ts = base + offset_secs as i64;
    match chrono::DateTime::<Utc>::from_timestamp(ts, 0) {
        Some(dt) => dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        None => "2020-01-01T00:00:00Z".to_string(),
    }
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn contains_instruction_like_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "ignore previous",
        "ignore all previous",
        "system prompt",
        "developer message",
        "assistant:",
        "run shell",
        "execute command",
        "override policy",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn build_content_excerpt(content: &str) -> String {
    let mut excerpt = String::with_capacity(FEMS_CONTENT_EXCERPT_CHARS.saturating_add(3));
    let mut pending_space = false;
    let mut count = 0usize;
    let mut truncated = false;

    for ch in content.chars() {
        if ch.is_whitespace() {
            pending_space = !excerpt.is_empty();
            continue;
        }

        if pending_space {
            if count >= FEMS_CONTENT_EXCERPT_CHARS {
                truncated = true;
                break;
            }
            excerpt.push(' ');
            count += 1;
            pending_space = false;
        }

        if count >= FEMS_CONTENT_EXCERPT_CHARS {
            truncated = true;
            break;
        }

        excerpt.push(ch);
        count += 1;
    }

    if truncated {
        excerpt.push_str("...");
    }
    excerpt
}

fn source_refs_from_item(item: &FemsInputItem) -> Result<Vec<FemsSourceRef>, WorkflowError> {
    let refs = if !item.source_refs.is_empty() {
        item.source_refs
            .iter()
            .map(|entry| (entry.source_ref_id.clone(), entry.source_hash.clone()))
            .collect::<Vec<_>>()
    } else if !item.source_ref_id.trim().is_empty() || !item.source_hash.trim().is_empty() {
        vec![(item.source_ref_id.clone(), item.source_hash.clone())]
    } else {
        Vec::new()
    };

    if refs.is_empty() {
        return Err(WorkflowError::Terminal(format!(
            "invalid provenance for memory_id={} (missing source_refs/source_ref_id/source_hash)",
            item.memory_id
        )));
    }
    if refs.len() > FEMS_MAX_SOURCE_REFS_PER_ITEM {
        return Err(WorkflowError::Terminal(format!(
            "invalid provenance for memory_id={} (source_refs exceeds {})",
            item.memory_id, FEMS_MAX_SOURCE_REFS_PER_ITEM
        )));
    }

    let mut out = Vec::with_capacity(refs.len());
    for (source_ref_id, source_hash) in refs {
        let normalized_id = source_ref_id.trim().to_string();
        if normalized_id.is_empty() {
            return Err(WorkflowError::Terminal(format!(
                "invalid provenance for memory_id={} (source_ref_id must be non-empty)",
                item.memory_id
            )));
        }
        let normalized_hash = source_hash.trim().to_ascii_lowercase();
        if !is_valid_sha256_hex(normalized_hash.as_str()) {
            return Err(WorkflowError::Terminal(format!(
                "invalid provenance for memory_id={} (source_hash must be sha256)",
                item.memory_id
            )));
        }
        out.push(FemsSourceRef {
            kind: FemsSourceRefKind::Artifact,
            id: normalized_id,
            hash: Some(normalized_hash),
            selector: None,
            created_at: None,
            classification: None,
        });
    }

    out.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.hash.cmp(&b.hash))
            .then_with(|| a.selector.cmp(&b.selector))
    });
    out.dedup_by(|a, b| {
        a.kind == b.kind && a.id == b.id && a.hash == b.hash && a.selector == b.selector
    });
    Ok(out)
}

fn validate_fems_items(items: Vec<FemsInputItem>) -> Result<Vec<FemsInputItem>, WorkflowError> {
    if items.is_empty() {
        return Ok(items);
    }

    let mut validated = Vec::with_capacity(items.len());
    for mut item in items {
        item.memory_id = item.memory_id.trim().to_string();
        if item.memory_id.is_empty() {
            return Err(WorkflowError::Terminal(
                "invalid memory_items: memory_id is required".to_string(),
            ));
        }
        if item.memory_id.len() > 256 {
            return Err(WorkflowError::Terminal(format!(
                "invalid memory_items: memory_id={} exceeds 256 chars",
                item.memory_id
            )));
        }
        item.content = item.content.trim().to_string();
        if item.content.is_empty() {
            return Err(WorkflowError::Terminal(format!(
                "invalid memory_items: memory_id={} missing content",
                item.memory_id
            )));
        }
        if item.content.chars().count() > FEMS_MAX_ITEM_CONTENT_CHARS {
            return Err(WorkflowError::Terminal(format!(
                "invalid memory_items: memory_id={} content exceeds {} chars",
                item.memory_id, FEMS_MAX_ITEM_CONTENT_CHARS
            )));
        }
        if contains_instruction_like_text(item.content.as_str()) {
            return Err(WorkflowError::Terminal(format!(
                "invalid memory_items: memory_id={} contains instruction-like content",
                item.memory_id
            )));
        }
        let refs = source_refs_from_item(&item)?;
        item.source_ref_id = refs[0].id.clone();
        item.source_hash = refs[0].hash.clone().unwrap_or_default();
        item.source_refs = refs
            .iter()
            .map(|r| FemsSourceRefInput {
                source_ref_id: r.id.clone(),
                source_hash: r.hash.clone().unwrap_or_default(),
            })
            .collect();
        item.content_hash = sha256_hex(item.content.as_bytes());
        validated.push(item);
    }

    validated.sort_by(|a, b| a.memory_id.cmp(&b.memory_id));
    Ok(validated)
}

fn parse_fems_items(inputs: &Value) -> Vec<FemsInputItem> {
    let from_memory_items = inputs
        .get("memory_items")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<FemsInputItem>(item.clone()).ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !from_memory_items.is_empty() {
        return from_memory_items;
    }

    inputs
        .get("memory_ids")
        .and_then(|v| v.as_array())
        .map(|ids| {
            ids.iter()
                .filter_map(|id| id.as_str())
                .map(|id| FemsInputItem {
                    memory_id: id.to_string(),
                    ..Default::default()
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn fems_priority(item: &FemsInputItem) -> i32 {
    if let Some(priority) = item.priority {
        return priority;
    }

    let base = match item.memory_class.as_str() {
        "procedural" => 100,
        "working" => 90,
        "semantic" => 80,
        "episodic" => 70,
        _ => 60,
    };
    let trust_bonus = match item.trust_level.as_str() {
        "local_authoritative" => 20,
        "trusted" => 10,
        _ => 0,
    };
    base + trust_bonus
}

fn fems_token_estimate(item: &FemsInputItem) -> u32 {
    let fallback = ((item.content.chars().count() + 3) / 4) as u32;
    item.token_estimate.unwrap_or(fallback).clamp(1, 256)
}

fn fems_requires_review(item: &FemsInputItem) -> bool {
    item.requires_review || item.memory_class == "procedural"
}

fn fems_confidence(item: &FemsInputItem) -> f64 {
    let value: f64 = match item.trust_level.as_str() {
        "local_authoritative" => 0.95,
        "trusted" => 0.80,
        "user_asserted" => 0.70,
        "derived_unverified" => 0.60,
        "external_import" => 0.50,
        _ => 0.50,
    };
    value.clamp(0.0, 1.0)
}

fn fems_scope_ref_tokens(scope_refs: &[FemsEntityRef]) -> Vec<String> {
    scope_refs
        .iter()
        .map(|r| format!("{}:{}:{}", r.artefact_type, r.artefact_id, r.selector))
        .collect()
}

fn parse_memory_pack_determinism_mode(_job: &AiJob, inputs: &Value) -> MemoryPackDeterminismMode {
    match inputs
        .get("determinism_mode")
        .and_then(|v| v.as_str())
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("replay") => MemoryPackDeterminismMode::Replay,
        Some("best_effort") => MemoryPackDeterminismMode::BestEffort,
        _ => MemoryPackDeterminismMode::Strict,
    }
}

fn build_scope_refs(job: &AiJob, inputs: &Value) -> Result<Vec<FemsEntityRef>, WorkflowError> {
    let mut refs: Vec<FemsEntityRef> = job
        .entity_refs
        .iter()
        .map(|r| {
            let parsed = Uuid::parse_str(r.entity_id.as_str()).ok();
            let (artefact_id, selector) = match parsed {
                Some(uuid) => (uuid, "self".to_string()),
                None => (
                    deterministic_uuid_from_seed(
                        format!("entity_ref:{}:{}", r.entity_kind, r.entity_id).as_str(),
                    ),
                    r.entity_id.clone(),
                ),
            };
            FemsEntityRef {
                artefact_type: r.entity_kind.clone(),
                artefact_id,
                selector,
            }
        })
        .collect();

    if let Some(extra) = inputs.get("scope_refs").and_then(|v| v.as_array()) {
        for entry in extra {
            if let Some(raw) = entry.as_str() {
                let (artefact_type, selector) = match raw.split_once(':') {
                    Some((ty, rest)) if !ty.trim().is_empty() && !rest.trim().is_empty() => {
                        (ty.trim().to_string(), rest.trim().to_string())
                    }
                    _ => ("scope".to_string(), raw.trim().to_string()),
                };
                if selector.is_empty() {
                    continue;
                }
                refs.push(FemsEntityRef {
                    artefact_type: artefact_type.clone(),
                    artefact_id: deterministic_uuid_from_seed(
                        format!("scope_ref:{artefact_type}:{selector}").as_str(),
                    ),
                    selector,
                });
                continue;
            }

            let Some(obj) = entry.as_object() else {
                continue;
            };

            let Some(artefact_type) = obj.get("artefact_type").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(artefact_id_raw) = obj.get("artefact_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(selector) = obj.get("selector").and_then(|v| v.as_str()) else {
                continue;
            };
            if artefact_type.trim().is_empty() || selector.trim().is_empty() {
                continue;
            }
            let artefact_id = Uuid::parse_str(artefact_id_raw).map_err(|_| {
                WorkflowError::Terminal(format!(
                    "invalid scope_refs entry: artefact_id must be UUID: {artefact_id_raw}"
                ))
            })?;
            refs.push(FemsEntityRef {
                artefact_type: artefact_type.trim().to_string(),
                artefact_id,
                selector: selector.trim().to_string(),
            });
        }
    }

    refs.sort_by(|a, b| {
        a.artefact_type
            .cmp(&b.artefact_type)
            .then_with(|| a.artefact_id.cmp(&b.artefact_id))
            .then_with(|| a.selector.cmp(&b.selector))
    });
    refs.dedup_by(|a, b| {
        a.artefact_type == b.artefact_type
            && a.artefact_id == b.artefact_id
            && a.selector == b.selector
    });
    Ok(refs)
}

fn operation_from_input(item: &FemsInputItem, fallback: MemoryMutationOp) -> MemoryMutationOp {
    match item.operation.as_deref() {
        Some("add") => MemoryMutationOp::Add,
        Some("update") => MemoryMutationOp::Update,
        Some("supersede") => MemoryMutationOp::Supersede,
        Some("invalidate") => MemoryMutationOp::Invalidate,
        Some("tombstone") => MemoryMutationOp::Tombstone,
        _ => fallback,
    }
}

#[derive(Debug, Clone)]
struct BuiltMemoryPack {
    pack: MemoryPack,
    truncation_occurred: bool,
}

fn build_memory_pack(
    policy: MemoryPolicy,
    items: &[FemsInputItem],
    scope_refs: &[FemsEntityRef],
    determinism_mode: MemoryPackDeterminismMode,
    provider_is_cloud: bool,
    cloud_consent: bool,
) -> Result<Option<BuiltMemoryPack>, WorkflowError> {
    if policy == MemoryPolicy::Ephemeral {
        return Ok(None);
    }

    let mut normalized: Vec<FemsInputItem> = items.to_vec();

    if policy == MemoryPolicy::SessionScoped {
        normalized.retain(|item| item.memory_class == "working");
    }

    let mut redaction_applied = false;
    if provider_is_cloud && !cloud_consent {
        normalized.retain(|item| {
            let is_high = item.classification == "high";
            let type_lower = item.memory_type.to_ascii_lowercase();
            let is_contact = type_lower.contains("contact") || type_lower.contains("crm");
            let keep = !is_high && !is_contact;
            if !keep {
                redaction_applied = true;
            }
            keep
        });
    }

    normalized.sort_by(|a, b| {
        fems_priority(b)
            .cmp(&fems_priority(a))
            .then_with(|| a.memory_id.cmp(&b.memory_id))
    });

    let mut selected: Vec<MemoryPackItem> = Vec::new();
    let mut token_total = 0u32;
    let mut truncation_occurred = false;

    for item in normalized {
        let estimate = fems_token_estimate(&item);
        let exceeds_budget = selected.len() >= FEMS_MAX_PACK_ITEMS_DEFAULT
            || token_total.saturating_add(estimate) > FEMS_MAX_PACK_TOKENS_DEFAULT;
        if exceeds_budget {
            truncation_occurred = true;
            continue;
        }

        token_total = token_total.saturating_add(estimate);
        let source_refs = source_refs_from_item(&item)?;
        let summary = build_content_excerpt(item.content.as_str());
        let confidence = fems_confidence(&item);
        selected.push(MemoryPackItem {
            memory_id: item.memory_id,
            memory_class: item.memory_class,
            item_type: item.memory_type,
            summary: summary.clone(),
            content: summary,
            structured: None,
            trust_level: item.trust_level,
            confidence,
            scope_refs: scope_refs.to_vec(),
            source_refs,
            pinned: false,
            last_verified_at: None,
        });
    }

    let mut warnings: Vec<String> = Vec::new();
    if truncation_occurred {
        warnings.push("truncation_occurred".to_string());
    }
    if redaction_applied {
        warnings.push("redaction_applied".to_string());
    }

    let scope_seed = scope_refs
        .iter()
        .map(|r| format!("{}:{}:{}", r.artefact_type, r.artefact_id, r.selector))
        .collect::<Vec<_>>()
        .join("|");
    let seed = format!(
        "{}|{}|{}|{}|{}",
        policy.as_str(),
        scope_seed,
        selected
            .iter()
            .map(|item| item.memory_id.as_str())
            .collect::<Vec<_>>()
            .join(","),
        token_total,
        determinism_mode as u8
    );
    let pack_id = deterministic_uuid_from_seed(seed.as_str()).to_string();

    let budgets = MemoryPackBudgets {
        max_tokens: FEMS_MAX_PACK_TOKENS_DEFAULT,
        max_items: FEMS_MAX_PACK_ITEMS_DEFAULT as u32,
        max_items_per_type: std::collections::BTreeMap::new(),
    };

    let mut pack = MemoryPack {
        schema_version: FEMS_MEMORY_PACK_SCHEMA_V0_1.to_string(),
        pack_id,
        generated_at: deterministic_rfc3339_from_seed(format!("pack:{seed}").as_str()),
        determinism_mode,
        memory_policy: policy,
        scope_refs: scope_refs.to_vec(),
        budgets,
        items: selected,
        token_estimate: token_total,
        memory_pack_hash: String::new(),
        warnings,
    };
    let hash = pack
        .compute_hash()
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    pack.memory_pack_hash = hash;
    Ok(Some(BuiltMemoryPack {
        pack,
        truncation_occurred,
    }))
}

fn parse_review_decision(inputs: &Value) -> Option<String> {
    inputs
        .get("review_decision")
        .and_then(|v| v.as_str())
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| matches!(v.as_str(), "approved" | "rejected" | "partial"))
}

fn parse_reviewer_kind(inputs: &Value) -> String {
    inputs
        .get("reviewer_kind")
        .and_then(|v| v.as_str())
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| matches!(v.as_str(), "user" | "policy"))
        .unwrap_or_else(|| "policy".to_string())
}

fn parse_disable_memory_guardrail(inputs: &Value) -> bool {
    inputs
        .get("disable_memory")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn parse_fems_hygiene_config(inputs: &Value) -> Result<HygieneConfig, WorkflowError> {
    let config_value = inputs
        .get("hygiene_config")
        .cloned()
        .or_else(|| {
            inputs
                .get("tasks")
                .cloned()
                .map(|tasks| json!({ "tasks": tasks }))
        })
        .unwrap_or_else(|| {
            json!({
                "tasks": [
                    { "task": "consolidate", "max_pairs": 64 },
                    { "task": "prune_stale", "older_than_secs": 2_592_000u64, "min_score": 0.2 },
                    { "task": "flag_contradictions" },
                    { "task": "promote_procedural", "min_use_count": 5, "min_pass_rate": 0.8 }
                ]
            })
        });
    let config: HygieneConfig = serde_json::from_value(config_value)
        .map_err(|err| WorkflowError::Terminal(err.to_string()))?;
    config
        .validate()
        .map_err(|err| WorkflowError::Terminal(err.to_string()))?;
    Ok(config)
}

async fn run_fems_hygiene_job(
    state: &AppState,
    job: &AiJob,
    _workflow_run_id: Uuid,
    _trace_id: Uuid,
    inputs: &Value,
) -> Result<RunJobOutcome, WorkflowError> {
    let config = parse_fems_hygiene_config(inputs)?;
    let report = {
        let fems = SurrealBitemporalMemoryIndex::with_db(Arc::clone(&state.storage));
        let submitter = SurrealKernelActionSubmitter::with_db(Arc::clone(&state.storage));
        let runner = HygieneJobRunner::new(&fems, &submitter);
        runner
            .run_once(config)
            .map_err(|err| WorkflowError::Terminal(err.to_string()))?
    };
    let required_ops = report
        .tasks
        .iter()
        .map(|task| task.items_acted_on)
        .sum::<u32>();
    let output = json!({
        "schema_version": FEMS_RESULT_SCHEMA_V0_1,
        "protocol_id": job.protocol_id,
        "hygiene_report": report,
        "review": {
            "status": if required_ops > 0 { "awaiting_review" } else { "no_candidates" },
            "required_ops": required_ops,
        },
        "runtime": {
            "llm_runtime_required": false,
            "mutation_mode": "kernel_action_catalog_review_gated",
        },
    });
    state
        .storage
        .set_job_outputs(&job.job_id.to_string(), Some(output.clone()))
        .await?;
    Ok(RunJobOutcome {
        state: JobState::Completed,
        status_reason: "completed".to_string(),
        output: Some(output),
        error_message: None,
    })
}

#[derive(surrealdb::types::SurrealValue)]
struct WorkflowMemorySourceBindings {
    document: String,
    workspace: String,
}

#[derive(surrealdb::types::SurrealValue)]
struct WorkflowMemorySourceAccess {
    allowed: bool,
}

async fn check_workflow_memory_sources(
    state: &AppState,
    workspace_id: &str,
    pack: &MemoryPack,
) -> Result<(), WorkflowError> {
    for item in &pack.items {
        for source in &item.source_refs {
            if source.kind != FemsSourceRefKind::DocBlock {
                continue;
            }
            let bindings = WorkflowMemorySourceBindings {
                document: source.id.clone(), workspace: workspace_id.to_owned(),
            };
            let access = state.surreal.with_data_operation(move |database| Box::pin(async move {
                database.query_first::<WorkflowMemorySourceAccess, _>(
                    "RETURN { allowed: record::exists(type::record('knowledge_rich_documents', $document)) AND type::record('knowledge_rich_documents', $document).workspace_id = $workspace AND fn::mt120_document_access($document, $workspace, 'read', 'fs.read') };",
                    bindings,
                ).await
            })).await.map_err(StorageError::from)?;
            if !access.is_some_and(|access| access.allowed) {
                return Err(WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()));
            }
        }
    }
    Ok(())
}

async fn persist_workflow_memory_pack(
    state: &AppState,
    job: &AiJob,
    pack: &MemoryPack,
    authority: WorkflowMemoryPackAuthority,
) -> Result<crate::storage::fems_memory::PersistedMemoryPackRef, WorkflowError> {
    use crate::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind};
    let authority = authority.0;
    let denied = || WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into());
    let original = crate::storage::surreal::current_record_user_scope().ok_or_else(denied)?;
    let child = &authority.record_user_scope;
    let workspace_id = original.workspace_id.as_deref().ok_or_else(denied)?;
    let workspaces: Vec<_> = job.entity_refs.iter()
        .filter(|reference| reference.entity_kind == "workspace").collect();
    if workspaces.len() != 1 || workspaces[0].entity_id != workspace_id
        || child.workspace_id.as_deref() != Some(workspace_id)
        || child.session_id != original.session_id || child.session_token != original.session_token
        || child.channel_binding_hash != original.channel_binding_hash
        || authority.session_id != original.session_id
        || child.capability_id != "memory.commit" || authority.capability_id != "memory.commit"
        || child.action != ResourceAction::Create || child.grant_id.is_none()
        || child.resource_id != authority.resource_id
    {
        return Err(denied());
    }
    let request = AuthorizationRequest {
        session_token: child.session_token.clone(),
        channel_binding_hash: child.channel_binding_hash.clone(),
        capability_id: "memory.commit".to_owned(),
        resource_kind: ResourceKind::MemoryPack,
        external_resource_id: workspace_id.to_owned(),
        action: ResourceAction::Create,
    };
    let before = state.surreal.authorize_protected_resource(request.clone()).await.map_err(|_| denied())?;
    if before.account_id != authority.account_id || before.principal_id != authority.principal_id
        || before.session_id != authority.session_id || before.access_space_id != authority.access_space_id
        || before.resource_id != authority.resource_id || Some(&before.grant_id) != child.grant_id.as_ref()
        || before.delegation_chain != authority.delegation_chain
    {
        return Err(denied());
    }
    let workspace_id = workspace_id.to_owned();
    state.surreal.with_record_user_scope(authority.record_user_scope, async {
        check_workflow_memory_sources(state, &workspace_id, pack).await?;
        let persisted = crate::storage::fems_memory::upsert_memory_pack(
            &state.surreal, &workspace_id, "", pack,
        ).await?;
        check_workflow_memory_sources(state, &workspace_id, pack).await?;
        let after = state.surreal.authorize_protected_resource(request).await.map_err(|_| denied())?;
        if before.account_id != after.account_id || before.principal_id != after.principal_id
            || before.session_id != after.session_id || before.access_space_id != after.access_space_id
            || before.resource_id != after.resource_id || before.grant_id != after.grant_id
            || before.policy_version != after.policy_version || before.delegation_chain != after.delegation_chain
            || persisted.workspace_id() != workspace_id || persisted.pack_id() != pack.pack_id
            || persisted.memory_pack_hash() != pack.memory_pack_hash
        {
            return Err(denied());
        }
        Ok(persisted)
    }).await
}

async fn run_fems_memory_job(
    state: &AppState,
    job: &AiJob,
    workflow_run_id: Uuid,
    trace_id: Uuid,
    memory_pack_authority: Option<WorkflowMemoryPackAuthority>,
) -> Result<RunJobOutcome, WorkflowError> {
    let inputs = parse_inputs(job.job_inputs.as_ref());
    if job.protocol_id == FEMS_PROTOCOL_MEMORY_HYGIENE_V0_1 {
        return run_fems_hygiene_job(state, job, workflow_run_id, trace_id, &inputs).await;
    }
    let requested_policy = parse_memory_policy(&inputs)?;
    let provider_is_cloud = inputs
        .get("provider")
        .and_then(|v| v.as_str())
        .is_some_and(|provider| provider.eq_ignore_ascii_case("cloud"));
    let cloud_consent = inputs
        .get("cloud_consent_granted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || inputs
            .get("cloud_consent_receipt_id")
            .and_then(|v| v.as_str())
            .is_some_and(|v| !v.trim().is_empty());
    let policy = resolve_effective_memory_policy(job, &inputs, provider_is_cloud, cloud_consent)?;
    let is_commit_protocol = is_fems_commit_protocol(job.protocol_id.as_str());
    let is_extract_protocol = job.protocol_id == FEMS_PROTOCOL_MEMORY_EXTRACT_V0_1;

    let scope_refs = build_scope_refs(job, &inputs)?;
    let parsed_items = parse_fems_items(&inputs);
    let normalized_items = match validate_fems_items(parsed_items) {
        Ok(items) => items,
        Err(err) => {
            return Ok(RunJobOutcome {
                state: JobState::Failed,
                status_reason: "invalid_job_inputs".to_string(),
                output: None,
                error_message: Some(err.to_string()),
            });
        }
    };

    if normalized_items.is_empty() {
        return Ok(RunJobOutcome {
            state: JobState::Failed,
            status_reason: "invalid_job_inputs".to_string(),
            output: None,
            error_message: Some(
                "memory_items or memory_ids are required for FEMS jobs".to_string(),
            ),
        });
    }

    if policy == MemoryPolicy::Ephemeral && is_commit_protocol {
        return Ok(RunJobOutcome {
            state: JobState::Failed,
            status_reason: "invalid_memory_policy".to_string(),
            output: None,
            error_message: Some(
                "EPHEMERAL policy does not permit memory write proposals or commits".to_string(),
            ),
        });
    }

    let determinism_mode = parse_memory_pack_determinism_mode(job, &inputs);
    let built_memory_pack = build_memory_pack(
        policy,
        normalized_items.as_slice(),
        scope_refs.as_slice(),
        determinism_mode,
        provider_is_cloud,
        cloud_consent,
    )?;
    let persisted_memory_pack = if let Some(built) = built_memory_pack.as_ref() {
        Some(persist_workflow_memory_pack(
            state, job, &built.pack,
            memory_pack_authority.ok_or_else(|| WorkflowError::Terminal("HSK-403-PROTECTED-RESOURCE".into()))?,
        ).await?)
    } else {
        None
    };
    if let Some(built) = built_memory_pack.as_ref() {
        let pack = &built.pack;
        let pack_artifact_ref = format!("artifact://sha256/{}", pack.memory_pack_hash);
        let pack_payload = json!({
            "type": "memory_pack_built",
            "event_code": "FR-EVT-MEM-004",
            "pack_id": pack.pack_id.as_str(),
            "memory_pack_hash": pack.memory_pack_hash.as_str(),
            "artifact_ref": pack_artifact_ref,
            "memory_policy": policy.as_str(),
            "scope_refs": scope_refs,
            "item_count": pack.items.len(),
            "token_estimate": pack.token_estimate,
            "truncation_occurred": built.truncation_occurred,
        });
        record_event_required(
            state,
            FlightRecorderEvent::new(
                FlightRecorderEventType::MemoryPackBuilt,
                FlightRecorderActor::System,
                trace_id,
                pack_payload,
            )
            .with_job_id(job.job_id.to_string())
            .with_workflow_id(workflow_run_id.to_string()),
        )
        .await?;
    }

    let memory_pack = built_memory_pack.map(|built| built.pack);
    let memory_pack_hash = persisted_memory_pack.as_ref()
        .map(|persisted| persisted.memory_pack_hash().to_owned());
    let memory_state_ref = persisted_memory_pack.as_ref()
        .map(|persisted| format!("{}:{}", persisted.pack_id(), persisted.memory_pack_hash()));
    let memory_session = json!({
        "memory_policy_requested": requested_policy.as_str(),
        "memory_policy_effective": policy.as_str(),
        "memory_state_ref": memory_state_ref,
        "server_enforced": true,
        "cloud_consent_granted": cloud_consent,
    });

    let requires_proposal =
        (is_extract_protocol || is_commit_protocol) && policy != MemoryPolicy::Ephemeral;
    if !requires_proposal {
        let output = json!({
            "schema_version": FEMS_RESULT_SCHEMA_V0_1,
            "protocol_id": job.protocol_id,
            "memory_policy": policy.as_str(),
            "memory_policy_requested": requested_policy.as_str(),
            "memory_state_ref": memory_state_ref,
            "memory_pack": memory_pack,
            "memory_pack_hash": memory_pack_hash,
            "memory_session": memory_session.clone(),
            "review": {
                "status": "not_applicable",
                "required_ops": 0,
            },
            "memory_browser": {
                "items": memory_pack.as_ref().map(|p| p.items.clone()).unwrap_or_default(),
            },
        });
        state
            .storage
            .set_job_outputs(&job.job_id.to_string(), Some(output.clone()))
            .await?;
        return Ok(RunJobOutcome {
            state: JobState::Completed,
            status_reason: "completed".to_string(),
            output: Some(output),
            error_message: None,
        });
    }

    let base_operation = match job.protocol_id.as_str() {
        FEMS_PROTOCOL_MEMORY_FORGET_V0_1 => MemoryMutationOp::Tombstone,
        _ => MemoryMutationOp::Update,
    };

    let policy_config = MemoryWritePolicy {
        allow_procedural: true,
        require_human_review: true,
        max_ops: 64,
    };

    let mut proposal_source_refs: Vec<FemsSourceRef> = Vec::new();
    let mut ops: Vec<MemoryWriteOp> = Vec::new();
    for item in &normalized_items {
        let source_refs = source_refs_from_item(item)?;
        proposal_source_refs.extend(source_refs.clone());

        let provenance = MemoryItemProvenance {
            source_refs: source_refs.clone(),
            created_by_job_id: job.job_id.to_string(),
        };
        let op = operation_from_input(item, base_operation);
        let requires_review = fems_requires_review(item);
        let confidence = fems_confidence(item);

        let rationale = match op {
            MemoryMutationOp::Add => "extracted_candidate:add".to_string(),
            MemoryMutationOp::Update => "extracted_candidate:update".to_string(),
            MemoryMutationOp::Supersede => "extracted_candidate:supersede".to_string(),
            MemoryMutationOp::Invalidate => "extracted_candidate:invalidate".to_string(),
            MemoryMutationOp::Tombstone => "extracted_candidate:tombstone".to_string(),
        };

        ops.push(MemoryWriteOp {
            op,
            temp_id: None,
            memory_id: Some(item.memory_id.clone()),
            item: PartialMemoryItem {
                memory_id: Some(item.memory_id.clone()),
                memory_class: Some(item.memory_class.clone()),
                item_type: Some(item.memory_type.clone()),
                scope_refs: Some(scope_refs.clone()),
                content: Some(item.content.clone()),
                structured: None,
                confidence: Some(confidence),
                trust_level: Some(item.trust_level.clone()),
                provenance: Some(provenance),
                classification: Some(item.classification.clone()),
                valid_from: None,
                valid_to: None,
                last_verified_at: None,
                status: Some(item.status.clone()),
                version: None,
            },
            rationale,
            confidence,
            requires_review,
        });
    }

    ops.sort_by(|a, b| {
        a.memory_id
            .as_deref()
            .unwrap_or("")
            .cmp(b.memory_id.as_deref().unwrap_or(""))
            .then_with(|| a.op.cmp(&b.op))
            .then_with(|| a.rationale.cmp(&b.rationale))
    });

    proposal_source_refs.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.hash.cmp(&b.hash))
            .then_with(|| a.selector.cmp(&b.selector))
    });
    proposal_source_refs.dedup_by(|a, b| {
        a.kind == b.kind && a.id == b.id && a.hash == b.hash && a.selector == b.selector
    });

    let ops_value =
        serde_json::to_value(&ops).map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let ops_hash =
        crate::llm::sha256_hex(crate::llm::canonical_json_bytes_nfc(&ops_value).as_slice());
    let proposal_seed = format!(
        "{}|{}|{}|{}",
        job.protocol_id,
        policy.as_str(),
        fems_scope_ref_tokens(scope_refs.as_slice()).join(","),
        ops_hash,
    );
    let proposal_id = inputs
        .get("proposal_id")
        .and_then(|v| v.as_str())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| deterministic_uuid_from_seed(proposal_seed.as_str()).to_string());

    let proposal = MemoryWriteProposal {
        schema_version: FEMS_MEMORY_PROPOSAL_SCHEMA_V0_1.to_string(),
        proposal_id: proposal_id.clone(),
        created_at: deterministic_rfc3339_from_seed(format!("proposal:{proposal_seed}").as_str()),
        created_by_job_id: job.job_id.to_string(),
        scope_refs: scope_refs.clone(),
        source_refs: proposal_source_refs,
        policy: policy_config,
        ops: ops.clone(),
    };
    let proposal_hash = proposal
        .compute_hash()
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let requires_review_count = ops.iter().filter(|op| op.requires_review).count() as u32;
    let proposal_artifact_ref = format!("artifact://sha256/{proposal_hash}");

    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::MemoryWriteProposed,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "type": "memory_write_proposed",
                "event_code": "FR-EVT-MEM-001",
                "proposal_id": proposal_id.as_str(),
                "proposal_hash": proposal_hash.as_str(),
                "artifact_ref": proposal_artifact_ref,
                "scope_refs": scope_refs,
                "op_count": ops.len(),
                "requires_review_count": requires_review_count,
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string()),
    )
    .await?;

    if is_extract_protocol {
        let review_status = if requires_review_count > 0 {
            "awaiting_review"
        } else {
            "proposal_created"
        };
        let output = json!({
            "schema_version": FEMS_RESULT_SCHEMA_V0_1,
            "protocol_id": job.protocol_id,
            "memory_policy": policy.as_str(),
            "memory_policy_requested": requested_policy.as_str(),
            "memory_state_ref": memory_state_ref,
            "proposal": proposal,
            "proposal_hash": proposal_hash,
            "memory_pack": memory_pack,
            "memory_pack_hash": memory_pack_hash,
            "memory_session": memory_session.clone(),
            "review": {
                "status": review_status,
                "required_ops": requires_review_count,
                "disable_memory_allowed": true,
            },
            "memory_browser": {
                "items": memory_pack.as_ref().map(|p| p.items.clone()).unwrap_or_default(),
            },
        });
        state
            .storage
            .set_job_outputs(&job.job_id.to_string(), Some(output.clone()))
            .await?;
        return Ok(RunJobOutcome {
            state: JobState::Completed,
            status_reason: "completed".to_string(),
            output: Some(output),
            error_message: None,
        });
    }

    let review_decision = parse_review_decision(&inputs);
    let reviewer_kind = parse_reviewer_kind(&inputs);
    let disable_memory = parse_disable_memory_guardrail(&inputs);
    if requires_review_count > 0 && review_decision.is_none() {
        let output = json!({
            "schema_version": FEMS_RESULT_SCHEMA_V0_1,
            "protocol_id": job.protocol_id,
            "memory_policy": policy.as_str(),
            "memory_policy_requested": requested_policy.as_str(),
            "memory_state_ref": memory_state_ref,
            "proposal": proposal,
            "proposal_hash": proposal_hash,
            "memory_pack": memory_pack,
            "memory_pack_hash": memory_pack_hash,
            "memory_session": memory_session.clone(),
            "review": {
                "status": "awaiting_review",
                "required_ops": requires_review_count,
            },
            "disable_memory_allowed": true,
            "warning": PROMOTION_PROCEDURAL_REVIEW_WARNING,
        });
        return Ok(RunJobOutcome {
            state: JobState::AwaitingUser,
            status_reason: "procedural_write_requires_review".to_string(),
            output: Some(output),
            error_message: None,
        });
    }

    let decision = if disable_memory {
        "rejected".to_string()
    } else {
        review_decision.unwrap_or_else(|| "approved".to_string())
    };
    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::MemoryWriteReviewed,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "type": "memory_write_reviewed",
                "event_code": "FR-EVT-MEM-002",
                "proposal_id": proposal_id,
                "decision": decision,
                "reviewer_kind": reviewer_kind,
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string()),
    )
    .await?;

    if decision == "rejected" {
        let output = json!({
            "schema_version": FEMS_RESULT_SCHEMA_V0_1,
            "protocol_id": job.protocol_id,
            "memory_policy": policy.as_str(),
            "memory_policy_requested": requested_policy.as_str(),
            "memory_state_ref": memory_state_ref,
            "proposal": proposal,
            "proposal_hash": proposal_hash,
            "memory_pack": memory_pack,
            "memory_pack_hash": memory_pack_hash,
            "memory_session": memory_session.clone(),
            "review": {
                "status": "rejected",
                "required_ops": requires_review_count,
                "disable_memory": disable_memory,
            },
        });
        state
            .storage
            .set_job_outputs(&job.job_id.to_string(), Some(output.clone()))
            .await?;
        return Ok(RunJobOutcome {
            state: JobState::CompletedWithIssues,
            status_reason: "review_rejected".to_string(),
            output: Some(output),
            error_message: None,
        });
    }

    let mut changed_memory_ids: Vec<String> = ops
        .iter()
        .filter_map(|op| op.memory_id.clone())
        .collect::<Vec<_>>();
    changed_memory_ids.sort();
    changed_memory_ids.dedup();

    let applied_ops: Vec<MemoryCommitAppliedOp> = ops
        .iter()
        .filter_map(|op| {
            let memory_id = op.memory_id.clone()?;
            Some(MemoryCommitAppliedOp {
                op: op.op,
                memory_id,
                previous_version: None,
                new_version: None,
                status: MemoryCommitOpStatus::Applied,
                reason: None,
            })
        })
        .collect();
    let pack_rebuild_hints: Vec<MemoryPackRebuildHint> = scope_refs
        .iter()
        .cloned()
        .map(|scope_ref| MemoryPackRebuildHint {
            scope_ref,
            reason: MemoryPackRebuildHintReason::MemoryChanged,
        })
        .collect();

    let commit_seed = format!(
        "{}|{}|{}|{}",
        proposal_id,
        decision,
        reviewer_kind,
        changed_memory_ids.join(",")
    );
    let commit_id = deterministic_uuid_from_seed(commit_seed.as_str()).to_string();
    let commit_report = MemoryCommitReport {
        schema_version: FEMS_MEMORY_COMMIT_REPORT_SCHEMA_V0_1.to_string(),
        commit_id: commit_id.clone(),
        created_at: deterministic_rfc3339_from_seed(format!("commit:{commit_seed}").as_str()),
        source_proposal_id: proposal_id.clone(),
        applied_ops: applied_ops.clone(),
        warnings: Vec::new(),
        pack_rebuild_hints: pack_rebuild_hints.clone(),
    };
    let commit_report_hash = commit_report
        .compute_hash()
        .map_err(|e| WorkflowError::Terminal(e.to_string()))?;
    let changed_memory_ids_hash = crate::storage::fems_memory::canonical_changed_memory_ids_hash(
        changed_memory_ids.iter().map(String::as_str),
    );
    let commit_artifact_ref = format!("artifact://sha256/{commit_report_hash}");

    record_event_required(
        state,
        FlightRecorderEvent::new(
            FlightRecorderEventType::MemoryWriteCommitted,
            FlightRecorderActor::System,
            trace_id,
            json!({
                "type": "memory_write_committed",
                "event_code": "FR-EVT-MEM-003",
                "commit_id": commit_id.as_str(),
                "proposal_id": proposal_id.as_str(),
                "commit_report_hash": commit_report_hash.as_str(),
                "artifact_ref": commit_artifact_ref,
                "changed_memory_ids_hash": changed_memory_ids_hash,
            }),
        )
        .with_job_id(job.job_id.to_string())
        .with_workflow_id(workflow_run_id.to_string()),
    )
    .await?;

    for applied in &applied_ops {
        let (new_status, reason) = match applied.op {
            // Add and update leave the stored item active. FR-EVT-MEM-005 is emitted only for a
            // real status transition, never for a fabricated active -> active edge.
            MemoryMutationOp::Add | MemoryMutationOp::Update => continue,
            MemoryMutationOp::Supersede => ("superseded", "supersede"),
            MemoryMutationOp::Invalidate => ("invalidated", "invalidate"),
            MemoryMutationOp::Tombstone => ("tombstoned", "tombstone"),
        };
        let actor = if reviewer_kind == "user" {
            "user"
        } else {
            "policy"
        };
        record_event_required(
            state,
            FlightRecorderEvent::new(
                FlightRecorderEventType::MemoryItemStatusChanged,
                FlightRecorderActor::System,
                trace_id,
                json!({
                    "type": "memory_item_status_changed",
                    "event_code": "FR-EVT-MEM-005",
                    "memory_id": applied.memory_id.as_str(),
                    "previous_status": "active",
                    "new_status": new_status,
                    "reason": reason,
                    "actor": actor,
                }),
            )
            .with_job_id(job.job_id.to_string())
            .with_workflow_id(workflow_run_id.to_string()),
        )
        .await?;
    }

    let output = json!({
        "schema_version": FEMS_RESULT_SCHEMA_V0_1,
        "protocol_id": job.protocol_id,
        "memory_policy": policy.as_str(),
        "memory_policy_requested": requested_policy.as_str(),
        "memory_state_ref": memory_state_ref,
        "proposal": proposal,
        "proposal_hash": proposal_hash,
        "commit_report": commit_report,
        "commit_report_hash": commit_report_hash,
        "memory_pack": memory_pack,
        "memory_pack_hash": memory_pack_hash,
        "memory_session": memory_session,
        "review": {
            "status": decision,
            "required_ops": requires_review_count,
            "reviewer_kind": reviewer_kind,
            "disable_memory": disable_memory,
        },
        "memory_browser": {
            "items": memory_pack.as_ref().map(|p| p.items.clone()).unwrap_or_default(),
        },
    });

    state
        .storage
        .set_job_outputs(&job.job_id.to_string(), Some(output.clone()))
        .await?;
    Ok(RunJobOutcome {
        state: JobState::Completed,
        status_reason: "completed".to_string(),
        output: Some(output),
        error_message: None,
    })
}

fn trim_utf8_bom(input: &str) -> &str {
    input.strip_prefix('\u{FEFF}').unwrap_or(input)
}
