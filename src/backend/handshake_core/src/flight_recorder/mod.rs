use std::{
    fmt,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

#[cfg(feature = "test-utils")]
pub mod shutdown_proof {
    use super::*;
    use crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution;
    use std::io::{Read, Write};
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::Notify;

    const MAX_FRAME: usize = 65536;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct AllocationPending {
        pub pending_id: Uuid,
        pub instance_id: String,
        pub parent_session_id: String,
        pub scope: ExactResourceScopeAttribution,
        pub swarm_id: Option<String>,
        pub worktree_id: Option<String>,
        pub run_id: String,
        pub lane_id: String,
        pub trace_id: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    pub enum ProofAction {
        ObserveAllocation { scope: ExactResourceScopeAttribution, deadline_unix_ms: u64 },
        AwaitAllocation,
        SelectAllocation { pending_id: Uuid, allocation: AllocationPending },
        AwaitEvent,
        Arm { event_id: Uuid },
        ReleaseEvent { event_id: Uuid },
        AwaitFailure,
        ConfirmRestored,
        AwaitHealthy,
        Shutdown,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ProofCommand {
        pub version: u8,
        pub request_id: u64,
        pub operation_id: Uuid,
        pub causation_id: Option<u64>,
        pub command: ProofAction,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    pub enum ProofObservation {
        Watching,
        AllocationPending { allocation: AllocationPending },
        Selected,
        PendingEvent { event_id: Uuid, process_uuid: Uuid },
        Armed,
        Released,
        StickyFailure { event_id: Uuid, failure_class: ProofFailureClass, error: String, restore_error: Option<String> },
        Restored,
        HealthyEvent { event_id: Uuid },
        ShutdownRequested,
        Incomplete { reason: String },
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ProofFailureClass {
        InjectedWriteFailure,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ProofReceipt {
        pub version: u8,
        pub request_id: u64,
        pub operation_id: Uuid,
        pub causation_id: Option<u64>,
        pub receipt: ProofObservation,
    }

    pub fn read_command(reader: &mut impl Read) -> Result<Option<ProofCommand>, String> {
        let mut length = [0; 4];
        let read = reader.read(&mut length[..1]).map_err(|e| e.to_string())?;
        if read == 0 { return Ok(None); }
        reader.read_exact(&mut length[1..]).map_err(|e| e.to_string())?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > MAX_FRAME { return Err("invalid proof frame length".into()); }
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).map_err(|e| e.to_string())?;
        serde_json::from_slice(&bytes).map(Some).map_err(|e| e.to_string())
    }

    pub fn write_receipt(writer: &mut impl Write, receipt: &ProofReceipt) -> Result<(), String> {
        let bytes = serde_json::to_vec(receipt).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_FRAME { return Err("oversize proof receipt".into()); }
        writer.write_all(&(bytes.len() as u32).to_be_bytes()).map_err(|e| e.to_string())?;
        writer.write_all(&bytes).map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())
    }

    #[derive(Default)]
    struct State {
        operation: Option<Uuid>,
        request: u64,
        scope: Option<ExactResourceScopeAttribution>,
        allocation: Option<AllocationPending>,
        allocation_observed: bool,
        selected: bool,
        event: Option<(Uuid, Uuid)>,
        event_observed: bool,
        armed: bool,
        fault_started: bool,
        selected_finished: bool,
        released: bool,
        insert_error: Option<(Uuid, String, Option<String>, ProofFailureClass)>,
        sticky: bool,
        failure_observed: bool,
        restored_confirmed: bool,
        healthy: Option<Uuid>,
        healthy_observed: bool,
        shutdown_requested: bool,
        incomplete: Option<String>,
        deadline: Option<tokio::time::Instant>,
    }

    #[derive(Default)]
    pub struct RecorderProofControl {
        state: Mutex<State>,
        changed: Notify,
    }

    impl RecorderProofControl {
        pub fn operation_deadline(&self) -> Option<tokio::time::Instant> {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).deadline
        }

        pub fn allocation_requested(&self) -> bool {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.scope.is_some() && state.incomplete.is_none()
        }

        pub fn disconnect(&self, reason: &str) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.incomplete.get_or_insert_with(|| reason.into());
            self.changed.notify_waiters();
        }

        async fn wait<T>(&self, read: impl Fn(&State) -> Option<T>) -> Result<T, String> {
            let waiting = async {
                loop {
                    let changed = self.changed.notified();
                    {
                        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(reason) = &state.incomplete { return Err(reason.clone()); }
                        if let Some(value) = read(&state) { return Ok(value); }
                    }
                    changed.await;
                }
            };
            let deadline = self.state.lock().unwrap_or_else(|e| e.into_inner()).deadline
                .ok_or_else(|| "proof deadline unavailable".to_string())?;
            match tokio::time::timeout_at(deadline, waiting).await {
                Ok(result) => result,
                Err(_) => { self.disconnect("proof phase deadline exceeded"); Err("proof phase deadline exceeded".into()) }
            }
        }

        pub async fn execute(&self, command: ProofCommand) -> ProofReceipt {
            let result = self.execute_action(&command).await;
            let receipt = match result {
                Ok(receipt) => receipt,
                Err(reason) => { self.disconnect(&reason); ProofObservation::Incomplete { reason } }
            };
            ProofReceipt { version: 1, request_id: command.request_id, operation_id: command.operation_id,
                causation_id: Some(command.request_id), receipt }
        }

        async fn execute_action(&self, command: &ProofCommand) -> Result<ProofObservation, String> {
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if command.version != 1 || Some(command.request_id) != state.request.checked_add(1)
                    || command.causation_id != (state.request != 0).then_some(state.request)
                    || state.incomplete.is_some() { return Err("invalid proof command sequence".into()); }
                if state.deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                    return Err("proof operation deadline exceeded".into());
                }
                if state.operation.is_none() {
                    if !matches!(&command.command, ProofAction::ObserveAllocation { .. }) {
                        return Err("proof operation not attached".into());
                    }
                    state.operation = Some(command.operation_id);
                }
                if state.operation != Some(command.operation_id) { return Err("proof operation mismatch".into()); }
                let permitted = match &command.command {
                    ProofAction::ObserveAllocation { .. } => state.scope.is_none(),
                    ProofAction::AwaitAllocation => state.scope.is_some() && !state.allocation_observed,
                    ProofAction::SelectAllocation { .. } => state.allocation_observed && !state.selected,
                    ProofAction::AwaitEvent => state.selected && !state.event_observed,
                    ProofAction::Arm { .. } => state.event_observed && !state.armed && !state.released,
                    ProofAction::ReleaseEvent { .. } => state.event_observed && !state.released,
                    ProofAction::AwaitFailure => state.armed && state.released && !state.failure_observed,
                    ProofAction::ConfirmRestored => state.failure_observed && !state.restored_confirmed,
                    ProofAction::AwaitHealthy => state.released && (!state.armed || state.restored_confirmed) && !state.healthy_observed,
                    ProofAction::Shutdown => state.healthy_observed && !state.shutdown_requested,
                };
                if !permitted { return Err("proof command out of phase".into()); }
                state.request = command.request_id;
            }
            match &command.command {
                ProofAction::ObserveAllocation { scope, deadline_unix_ms } => {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.scope.is_some() { return Err("allocation watch already attached".into()); }
                    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_millis();
                    let remaining = (*deadline_unix_ms as u128).checked_sub(now)
                        .filter(|remaining| *remaining != 0).ok_or("proof deadline expired")?;
                    state.deadline = tokio::time::Instant::now().checked_add(Duration::from_millis(
                        u64::try_from(remaining).map_err(|_| "proof deadline overflow")?,
                    ));
                    if state.deadline.is_none() { return Err("proof deadline overflow".into()); }
                    state.scope = Some(scope.clone());
                    Ok(ProofObservation::Watching)
                }
                ProofAction::AwaitAllocation => {
                    let allocation = self.wait(|s| s.allocation.clone()).await?;
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).allocation_observed = true;
                    Ok(ProofObservation::AllocationPending { allocation })
                }
                ProofAction::SelectAllocation { pending_id, allocation } => {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.selected || state.allocation.as_ref().map(|a| a.pending_id) != Some(*pending_id)
                        || state.allocation.as_ref() != Some(allocation) {
                        return Err("allocation selector mismatch".into());
                    }
                    state.selected = true;
                    self.changed.notify_waiters();
                    Ok(ProofObservation::Selected)
                }
                ProofAction::AwaitEvent => {
                    let (event_id, process_uuid) = self.wait(|s| s.event).await?;
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).event_observed = true;
                    Ok(ProofObservation::PendingEvent { event_id, process_uuid })
                }
                ProofAction::Arm { event_id } => {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.event.map(|e| e.0) != Some(*event_id) || state.armed || state.released {
                        return Err("event arm phase mismatch".into());
                    }
                    state.armed = true;
                    Ok(ProofObservation::Armed)
                }
                ProofAction::ReleaseEvent { event_id } => {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.event.map(|e| e.0) != Some(*event_id) || state.released {
                        return Err("event release mismatch".into());
                    }
                    state.released = true;
                    self.changed.notify_waiters();
                    Ok(ProofObservation::Released)
                }
                ProofAction::AwaitFailure => {
                    let (event_id, error, restore_error, failure_class) = self.wait(|s| if s.sticky { s.insert_error.clone() } else { None }).await?;
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).failure_observed = true;
                    Ok(ProofObservation::StickyFailure { event_id, failure_class, error, restore_error })
                }
                ProofAction::ConfirmRestored => {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !state.sticky || state.restored_confirmed
                        || !matches!(&state.insert_error, Some((_, _, None, _))) {
                        return Err("physical restoration not confirmed".into());
                    }
                    state.restored_confirmed = true;
                    Ok(ProofObservation::Restored)
                }
                ProofAction::AwaitHealthy => {
                    let event_id = self.wait(|s| s.healthy).await?;
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).healthy_observed = true;
                    Ok(ProofObservation::HealthyEvent { event_id })
                }
                ProofAction::Shutdown => {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if state.armed && (!state.restored_confirmed || state.healthy.is_none()) {
                        return Err("shutdown before restoration and healthy write".into());
                    }
                    state.shutdown_requested = true;
                    Ok(ProofObservation::ShutdownRequested)
                }
            }
        }

        pub async fn before_session_spawn(&self, allocation: AllocationPending) {
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.incomplete.is_some() || state.scope.as_ref() != Some(&allocation.scope)
                    || state.allocation.is_some() { return; }
                state.allocation = Some(allocation);
                self.changed.notify_waiters();
            }
            let _ = self.wait(|s| s.selected.then_some(())).await;
        }

        fn matches_allocation(state: &State, event: &FlightRecorderEvent) -> bool {
            let Some(allocation) = &state.allocation else { return false; };
            let mut scope = serde_json::json!({});
            if allocation.scope.stamp_json_object(&mut scope).is_err() { return false; }
            state.selected && event.payload["instance_id"] == allocation.instance_id
                && scope.as_object().is_some_and(|values| values.iter().all(|(key, value)| &event.payload[key] == value))
        }

        pub async fn before_insert(&self, event: &FlightRecorderEvent) -> bool {
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(allocation) = state.allocation.as_ref() else { return false; };
                if state.incomplete.is_some() || state.event.is_some() || !Self::matches_allocation(&state, event)
                    || event.payload["fr_event_id"] != crate::swarm_orchestration::events::SwarmFrEventId::SessionSpawned.as_str()
                    || event.payload["parent_session_id"] != allocation.parent_session_id
                    || event.payload["swarm_id"] != serde_json::json!(allocation.swarm_id)
                    || event.payload["worktree_id"] != serde_json::json!(allocation.worktree_id) { return false; }
                let Some(process_uuid) = event.payload["process_uuid"].as_str().and_then(|v| Uuid::parse_str(v).ok()) else { return false; };
                state.event = Some((event.event_id, process_uuid));
                self.changed.notify_waiters();
            }
            if self.wait(|s| s.released.then_some(s.armed)).await.unwrap_or(false) {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                return state.incomplete.is_none();
            }
            false
        }

        pub fn insert_failed(&self, event_id: Uuid, error: String, restore_error: Option<String>, failure_class: ProofFailureClass) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.insert_error = Some((event_id, error, restore_error, failure_class));
            state.selected_finished = true;
        }

        pub fn selected_fault(&self, event_id: Uuid) -> bool {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let selected = state.incomplete.is_none() && state.armed && state.released && !state.fault_started
                && state.event.map(|event| event.0) == Some(event_id) && state.insert_error.is_none()
                && state.deadline.is_some_and(|deadline| tokio::time::Instant::now() < deadline);
            if selected { state.fault_started = true; }
            selected
        }

        pub fn swarm_failure_observed(&self, event_id: Uuid) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.insert_error.as_ref().map(|e| e.0) == Some(event_id) {
                state.sticky = true;
                self.changed.notify_waiters();
            }
        }

        pub fn insert_succeeded(&self, event: &FlightRecorderEvent) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.event.map(|e| e.0) == Some(event.event_id) {
                state.selected_finished = true;
                return;
            }
            if state.incomplete.is_none() && state.selected_finished && (!state.armed || state.sticky)
                && Self::matches_allocation(&state, event) {
                state.healthy = Some(event.event_id);
                self.changed.notify_waiters();
            }
        }
    }
}
pub mod event_ledger;
pub mod events_agent_activity;
pub mod events_llm_infer;
pub mod fr_emitter;
pub mod fr_event_registry;
#[cfg(test)]
mod route_corpus_tests;
pub mod span_repo;
pub mod spans;
pub mod surreal;
pub mod workflow_event_kinds;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlightRecorderActor {
    Human,
    Agent,
    System,
}

impl fmt::Display for FlightRecorderActor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlightRecorderActor::Human => write!(f, "human"),
            FlightRecorderActor::Agent => write!(f, "agent"),
            FlightRecorderActor::System => write!(f, "system"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlightRecorderEventType {
    System,
    LlmInference,
    /// FR-EVT-LLM-INFER-SPEC-ACCEPT: speculative inference accepted tokens.
    LlmInferenceSpecAccept,
    /// FR-EVT-LLM-INFER-SPEC-REJECT: speculative inference rejected tokens.
    LlmInferenceSpecReject,
    TerminalCommand,
    EditorEdit,
    Diagnostic,
    CapabilityAction,
    /// FR-EVT-007: Tool invocation (Unified Tool Surface Contract) [11.5.2]
    ToolCall,
    /// FR-EVT-008: Security violation detected by ACE validators [A2.6.6.7.11]
    SecurityViolation,
    /// FR-EVT-WF-RECOVERY: Workflow recovery initiated [A2.6.1]
    WorkflowRecovery,
    /// FR-EVT-MT-001..017: Micro-Task Executor events [§2.6.6.8.12]
    MicroTaskLoopStarted,
    MicroTaskIterationStarted,
    MicroTaskIterationComplete,
    MicroTaskComplete,
    MicroTaskEscalated,
    MicroTaskHardGate,
    MicroTaskPauseRequested,
    MicroTaskResumed,
    MicroTaskLoopCompleted,
    MicroTaskLoopFailed,
    MicroTaskLoopCancelled,
    MicroTaskValidation,
    MicroTaskLoraSelection,
    MicroTaskDropBack,
    MicroTaskDistillationCandidate,
    MicroTaskSkipped,
    MicroTaskBlocked,
    /// FR-EVT-WP-001..005: Locus Work Packet events [§2.3.15.6]
    LocusWorkPacketCreated,
    LocusWorkPacketUpdated,
    LocusWorkPacketGated,
    LocusWorkPacketCompleted,
    LocusWorkPacketDeleted,
    /// FR-EVT-MT-001..006: Locus Micro-Task events [§2.3.15.6]
    LocusMicroTasksRegistered,
    LocusMtIterationCompleted,
    LocusMtStarted,
    LocusMtCompleted,
    LocusMtEscalated,
    LocusMtFailed,
    /// FR-EVT-DEP-001..002: Locus dependency events [§2.3.15.6]
    LocusDependencyAdded,
    LocusDependencyRemoved,
    /// FR-EVT-TB-001..003: Locus Task Board events [§2.3.15.6]
    LocusTaskBoardEntryAdded,
    LocusTaskBoardSynced,
    LocusTaskBoardStatusChanged,
    /// FR-EVT-SYNC-001..003: Locus sync lifecycle [§2.3.15.6]
    LocusSyncStarted,
    LocusSyncCompleted,
    LocusSyncFailed,
    /// FR-EVT-QUERY-001: Locus query executed [§2.3.15.6]
    LocusWorkQueryExecuted,
    /// FR-EVT-GOV-MAILBOX-001: Role mailbox message created [11.5.3]
    GovMailboxMessageCreated,
    /// FR-EVT-GOV-MAILBOX-002: Role mailbox export updated [11.5.3]
    GovMailboxExported,
    /// FR-EVT-GOV-MAILBOX-003: Role mailbox transcription link created [11.5.3]
    GovMailboxTranscribed,
    /// FR-EVT-GOV-GATES-001 / FR-EVT-GOV-WP-001: Governance workflow mirror events [11.5.4]
    GovGateTransition,
    GovWorkPacketActivated,
    /// FR-EVT-GOV-001..005: Governance automation events [11.5.7]
    GovDecisionCreated,
    GovDecisionApplied,
    GovAutoSignatureCreated,
    GovHumanInterventionRequested,
    GovHumanInterventionReceived,
    /// FR-EVT-GOV-CHECK-001..003: Governance check runner lifecycle events
    GovernanceCheckStarted,
    GovernanceCheckCompleted,
    GovernanceCheckBlocked,
    /// FR-EVT-CLOUD-001..004: Cloud escalation events [11.5.8]
    CloudEscalationRequested,
    CloudEscalationApproved,
    CloudEscalationDenied,
    CloudEscalationExecuted,
    /// FR-EVT-005: Debug Bundle export lifecycle event [11.5]
    DebugBundleExport,
    /// Governance Pack export lifecycle event [Spec 2.3.10]
    GovernancePackExport,
    /// FR-EVT-MEM-001..005: Front End Memory System events [11.5.13]
    MemoryWriteProposed,
    MemoryWriteReviewed,
    MemoryWriteCommitted,
    MemoryPackBuilt,
    MemoryItemStatusChanged,
    /// FR-EVT-RUNTIME-CHAT-101..103: Frontend conversation telemetry [11.5.10]
    RuntimeChatMessageAppended,
    RuntimeChatAns001Validation,
    RuntimeChatSessionClosed,
    /// FR-EVT-MODEL-001..005: Model swap events [11.5.6]
    ModelSwapRequested,
    ModelSwapCompleted,
    ModelSwapFailed,
    ModelSwapTimeout,
    ModelSwapRollback,
    /// FR-EVT-DATA-001..015: AI-Ready Data Architecture events [Â§11.5.5]
    DataBronzeCreated,
    DataSilverCreated,
    DataSilverUpdated,
    DataEmbeddingComputed,
    DataEmbeddingModelChanged,
    DataIndexUpdated,
    DataIndexRebuilt,
    DataValidationFailed,
    DataRetrievalExecuted,
    DataContextAssembled,
    DataPollutionAlert,
    DataQualityDegradation,
    DataReembeddingTriggered,
    DataRelationshipExtracted,
    DataGoldenQueryFailed,
    /// FR-EVT-LOOM-001..012: Loom surface events [§11.5.12]
    LoomBlockCreated,
    LoomBlockUpdated,
    LoomBlockDeleted,
    LoomEdgeCreated,
    LoomEdgeDeleted,
    LoomDedupHit,
    LoomPreviewGenerated,
    LoomAiTagSuggested,
    LoomAiTagAccepted,
    LoomAiTagRejected,
    LoomViewQueried,
    LoomSearchExecuted,
    /// MT-190: a wiki/topic-page projection was compiled or regenerated.
    LoomProjectionRebuilt,
    /// WP-KERNEL-012 E3 (MT-022): a Loom folder-tree mutation (create/update/
    /// delete/add_member/remove_member) committed with an atomic EventLedger
    /// receipt. Tier-1 Flight Recorder mirror of the durable PostgreSQL receipt.
    /// (Tag-edge mutations reuse the existing LoomEdgeCreated/LoomEdgeDeleted
    /// events, so no separate tag variant is needed.)
    LoomFolderMutated,
    /// FR-EVT-SESS-SCHED-001..004: Session Scheduler events [4.3.9.13]
    SessionSchedulerEnqueue,
    SessionSchedulerDispatch,
    SessionSchedulerRateLimited,
    SessionSchedulerCancelled,
    /// FR-EVT-SESS-001..005: Model session lifecycle and budget telemetry.
    SessionCreated,
    SessionStateChange,
    SessionMessage,
    SessionCompleted,
    SessionBudgetWarning,
    /// FR-EVT-SESS-SPAWN-001..005: Session Spawn events [4.3.9.14]
    SessionSpawnRequested,
    SessionSpawnAccepted,
    SessionSpawnRejected,
    SessionSpawnAnnounceBack,
    SessionCascadeCancel,
    /// FR-EVT-MT-002: Model-session checkpoint lifecycle
    SessionCheckpointCreated,
    SessionRecoveryAttempted,
    /// FR-EVT-WS-ISO-001..003: Workspace isolation events [4.3.9.17]
    WorkspaceIsolationDenied,
    WorkspaceCrossSessionDenied,
    WorkspaceCrossSessionApproved,
    /// FR-EVT-DISTILL-001..007: Distillation pipeline events [§5.3.6]
    DistillDatasetAssembled,
    DistillTeacherRun,
    DistillStudentRun,
    DistillScoreComputed,
    DistillCheckpointCreated,
    DistillEvalCompleted,
    DistillPromotionDecided,
    /// FR-EVT-DISTILL-PII-DETECT: privacy-preserving content review PII gate.
    DistillPiiDetected,
}

impl fmt::Display for FlightRecorderEventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlightRecorderEventType::System => write!(f, "system"),
            FlightRecorderEventType::LlmInference => write!(f, "llm_inference"),
            FlightRecorderEventType::LlmInferenceSpecAccept => {
                write!(f, "llm_infer.spec_accept")
            }
            FlightRecorderEventType::LlmInferenceSpecReject => {
                write!(f, "llm_infer.spec_reject")
            }
            FlightRecorderEventType::TerminalCommand => write!(f, "terminal_command"),
            FlightRecorderEventType::EditorEdit => write!(f, "editor_edit"),
            FlightRecorderEventType::Diagnostic => write!(f, "diagnostic"),
            FlightRecorderEventType::CapabilityAction => write!(f, "capability_action"),
            FlightRecorderEventType::ToolCall => write!(f, "tool_call"),
            FlightRecorderEventType::SecurityViolation => write!(f, "security_violation"),
            FlightRecorderEventType::WorkflowRecovery => write!(f, "workflow_recovery"),
            FlightRecorderEventType::MicroTaskLoopStarted => write!(f, "micro_task_loop_started"),
            FlightRecorderEventType::MicroTaskIterationStarted => {
                write!(f, "micro_task_iteration_started")
            }
            FlightRecorderEventType::MicroTaskIterationComplete => {
                write!(f, "micro_task_iteration_complete")
            }
            FlightRecorderEventType::MicroTaskComplete => write!(f, "micro_task_complete"),
            FlightRecorderEventType::MicroTaskEscalated => write!(f, "micro_task_escalated"),
            FlightRecorderEventType::MicroTaskHardGate => write!(f, "micro_task_hard_gate"),
            FlightRecorderEventType::MicroTaskPauseRequested => {
                write!(f, "micro_task_pause_requested")
            }
            FlightRecorderEventType::MicroTaskResumed => write!(f, "micro_task_resumed"),
            FlightRecorderEventType::MicroTaskLoopCompleted => {
                write!(f, "micro_task_loop_completed")
            }
            FlightRecorderEventType::MicroTaskLoopFailed => write!(f, "micro_task_loop_failed"),
            FlightRecorderEventType::MicroTaskLoopCancelled => {
                write!(f, "micro_task_loop_cancelled")
            }
            FlightRecorderEventType::MicroTaskValidation => write!(f, "micro_task_validation"),
            FlightRecorderEventType::MicroTaskLoraSelection => {
                write!(f, "micro_task_lora_selection")
            }
            FlightRecorderEventType::MicroTaskDropBack => write!(f, "micro_task_drop_back"),
            FlightRecorderEventType::MicroTaskDistillationCandidate => {
                write!(f, "micro_task_distillation_candidate")
            }
            FlightRecorderEventType::MicroTaskSkipped => write!(f, "micro_task_skipped"),
            FlightRecorderEventType::MicroTaskBlocked => write!(f, "micro_task_blocked"),
            FlightRecorderEventType::LocusWorkPacketCreated => write!(f, "work_packet_created"),
            FlightRecorderEventType::LocusWorkPacketUpdated => write!(f, "work_packet_updated"),
            FlightRecorderEventType::LocusWorkPacketGated => write!(f, "work_packet_gated"),
            FlightRecorderEventType::LocusWorkPacketCompleted => write!(f, "work_packet_completed"),
            FlightRecorderEventType::LocusWorkPacketDeleted => write!(f, "work_packet_deleted"),
            FlightRecorderEventType::LocusMicroTasksRegistered => {
                write!(f, "micro_tasks_registered")
            }
            FlightRecorderEventType::LocusMtIterationCompleted => {
                write!(f, "mt_iteration_completed")
            }
            FlightRecorderEventType::LocusMtStarted => write!(f, "mt_started"),
            FlightRecorderEventType::LocusMtCompleted => write!(f, "mt_completed"),
            FlightRecorderEventType::LocusMtEscalated => write!(f, "mt_escalated"),
            FlightRecorderEventType::LocusMtFailed => write!(f, "mt_failed"),
            FlightRecorderEventType::LocusDependencyAdded => write!(f, "dependency_added"),
            FlightRecorderEventType::LocusDependencyRemoved => write!(f, "dependency_removed"),
            FlightRecorderEventType::LocusTaskBoardEntryAdded => {
                write!(f, "task_board_entry_added")
            }
            FlightRecorderEventType::LocusTaskBoardSynced => write!(f, "task_board_synced"),
            FlightRecorderEventType::LocusTaskBoardStatusChanged => {
                write!(f, "task_board_status_changed")
            }
            FlightRecorderEventType::LocusSyncStarted => write!(f, "sync_started"),
            FlightRecorderEventType::LocusSyncCompleted => write!(f, "sync_completed"),
            FlightRecorderEventType::LocusSyncFailed => write!(f, "sync_failed"),
            FlightRecorderEventType::LocusWorkQueryExecuted => write!(f, "work_query_executed"),
            FlightRecorderEventType::GovMailboxMessageCreated => {
                write!(f, "gov_mailbox_message_created")
            }
            FlightRecorderEventType::GovMailboxExported => write!(f, "gov_mailbox_exported"),
            FlightRecorderEventType::GovMailboxTranscribed => write!(f, "gov_mailbox_transcribed"),
            FlightRecorderEventType::GovGateTransition => write!(f, "gov_gate_transition"),
            FlightRecorderEventType::GovWorkPacketActivated => {
                write!(f, "gov_work_packet_activated")
            }
            FlightRecorderEventType::GovDecisionCreated => write!(f, "gov_decision_created"),
            FlightRecorderEventType::GovDecisionApplied => write!(f, "gov_decision_applied"),
            FlightRecorderEventType::GovAutoSignatureCreated => {
                write!(f, "gov_auto_signature_created")
            }
            FlightRecorderEventType::GovHumanInterventionRequested => {
                write!(f, "gov_human_intervention_requested")
            }
            FlightRecorderEventType::GovHumanInterventionReceived => {
                write!(f, "gov_human_intervention_received")
            }
            FlightRecorderEventType::GovernanceCheckStarted => {
                write!(f, "governance.check.started")
            }
            FlightRecorderEventType::GovernanceCheckCompleted => {
                write!(f, "governance.check.completed")
            }
            FlightRecorderEventType::GovernanceCheckBlocked => {
                write!(f, "governance.check.blocked")
            }
            FlightRecorderEventType::CloudEscalationRequested => {
                write!(f, "cloud_escalation_requested")
            }
            FlightRecorderEventType::CloudEscalationApproved => {
                write!(f, "cloud_escalation_approved")
            }
            FlightRecorderEventType::CloudEscalationDenied => write!(f, "cloud_escalation_denied"),
            FlightRecorderEventType::CloudEscalationExecuted => {
                write!(f, "cloud_escalation_executed")
            }
            FlightRecorderEventType::DebugBundleExport => write!(f, "debug_bundle_export"),
            FlightRecorderEventType::GovernancePackExport => write!(f, "governance_pack_export"),
            FlightRecorderEventType::MemoryWriteProposed => write!(f, "memory_write_proposed"),
            FlightRecorderEventType::MemoryWriteReviewed => write!(f, "memory_write_reviewed"),
            FlightRecorderEventType::MemoryWriteCommitted => write!(f, "memory_write_committed"),
            FlightRecorderEventType::MemoryPackBuilt => write!(f, "memory_pack_built"),
            FlightRecorderEventType::MemoryItemStatusChanged => {
                write!(f, "memory_item_status_changed")
            }
            FlightRecorderEventType::RuntimeChatMessageAppended => {
                write!(f, "runtime_chat_message_appended")
            }
            FlightRecorderEventType::RuntimeChatAns001Validation => {
                write!(f, "runtime_chat_ans001_validation")
            }
            FlightRecorderEventType::RuntimeChatSessionClosed => {
                write!(f, "runtime_chat_session_closed")
            }
            FlightRecorderEventType::ModelSwapRequested => write!(f, "model_swap_requested"),
            FlightRecorderEventType::ModelSwapCompleted => write!(f, "model_swap_completed"),
            FlightRecorderEventType::ModelSwapFailed => write!(f, "model_swap_failed"),
            FlightRecorderEventType::ModelSwapTimeout => write!(f, "model_swap_timeout"),
            FlightRecorderEventType::ModelSwapRollback => write!(f, "model_swap_rollback"),
            FlightRecorderEventType::DataBronzeCreated => write!(f, "data_bronze_created"),
            FlightRecorderEventType::DataSilverCreated => write!(f, "data_silver_created"),
            FlightRecorderEventType::DataSilverUpdated => write!(f, "data_silver_updated"),
            FlightRecorderEventType::DataEmbeddingComputed => write!(f, "data_embedding_computed"),
            FlightRecorderEventType::DataEmbeddingModelChanged => {
                write!(f, "data_embedding_model_changed")
            }
            FlightRecorderEventType::DataIndexUpdated => write!(f, "data_index_updated"),
            FlightRecorderEventType::DataIndexRebuilt => write!(f, "data_index_rebuilt"),
            FlightRecorderEventType::DataValidationFailed => write!(f, "data_validation_failed"),
            FlightRecorderEventType::DataRetrievalExecuted => write!(f, "data_retrieval_executed"),
            FlightRecorderEventType::DataContextAssembled => write!(f, "data_context_assembled"),
            FlightRecorderEventType::DataPollutionAlert => write!(f, "data_pollution_alert"),
            FlightRecorderEventType::DataQualityDegradation => {
                write!(f, "data_quality_degradation")
            }
            FlightRecorderEventType::DataReembeddingTriggered => {
                write!(f, "data_reembedding_triggered")
            }
            FlightRecorderEventType::DataRelationshipExtracted => {
                write!(f, "data_relationship_extracted")
            }
            FlightRecorderEventType::DataGoldenQueryFailed => write!(f, "data_golden_query_failed"),
            FlightRecorderEventType::LoomBlockCreated => write!(f, "loom_block_created"),
            FlightRecorderEventType::LoomBlockUpdated => write!(f, "loom_block_updated"),
            FlightRecorderEventType::LoomBlockDeleted => write!(f, "loom_block_deleted"),
            FlightRecorderEventType::LoomEdgeCreated => write!(f, "loom_edge_created"),
            FlightRecorderEventType::LoomEdgeDeleted => write!(f, "loom_edge_deleted"),
            FlightRecorderEventType::LoomDedupHit => write!(f, "loom_dedup_hit"),
            FlightRecorderEventType::LoomPreviewGenerated => write!(f, "loom_preview_generated"),
            FlightRecorderEventType::LoomAiTagSuggested => write!(f, "loom_ai_tag_suggested"),
            FlightRecorderEventType::LoomAiTagAccepted => write!(f, "loom_ai_tag_accepted"),
            FlightRecorderEventType::LoomAiTagRejected => write!(f, "loom_ai_tag_rejected"),
            FlightRecorderEventType::LoomViewQueried => write!(f, "loom_view_queried"),
            FlightRecorderEventType::LoomSearchExecuted => write!(f, "loom_search_executed"),
            FlightRecorderEventType::LoomProjectionRebuilt => {
                write!(f, "loom_projection_rebuilt")
            }
            FlightRecorderEventType::LoomFolderMutated => {
                write!(f, "loom_folder_mutated")
            }
            FlightRecorderEventType::SessionSchedulerEnqueue => {
                write!(f, "session_scheduler.enqueue")
            }
            FlightRecorderEventType::SessionSchedulerDispatch => {
                write!(f, "session_scheduler.dispatch")
            }
            FlightRecorderEventType::SessionSchedulerRateLimited => {
                write!(f, "session_scheduler.rate_limited")
            }
            FlightRecorderEventType::SessionSchedulerCancelled => {
                write!(f, "session_scheduler.cancelled")
            }
            FlightRecorderEventType::SessionCreated => write!(f, "session.created"),
            FlightRecorderEventType::SessionStateChange => write!(f, "session.state_change"),
            FlightRecorderEventType::SessionMessage => write!(f, "session.message"),
            FlightRecorderEventType::SessionCompleted => write!(f, "session.completed"),
            FlightRecorderEventType::SessionBudgetWarning => write!(f, "session.budget_warning"),
            FlightRecorderEventType::SessionSpawnRequested => {
                write!(f, "session.spawn_requested")
            }
            FlightRecorderEventType::SessionSpawnAccepted => {
                write!(f, "session.spawn_accepted")
            }
            FlightRecorderEventType::SessionSpawnRejected => {
                write!(f, "session.spawn_rejected")
            }
            FlightRecorderEventType::SessionSpawnAnnounceBack => {
                write!(f, "session.announce_back")
            }
            FlightRecorderEventType::SessionCascadeCancel => {
                write!(f, "session.cascade_cancel")
            }
            FlightRecorderEventType::SessionCheckpointCreated => {
                write!(f, "session_checkpoint_created")
            }
            FlightRecorderEventType::SessionRecoveryAttempted => {
                write!(f, "session_recovery_attempted")
            }
            FlightRecorderEventType::WorkspaceIsolationDenied => {
                write!(f, "workspace_isolation.denied")
            }
            FlightRecorderEventType::WorkspaceCrossSessionDenied => {
                write!(f, "workspace_cross_session.denied")
            }
            FlightRecorderEventType::WorkspaceCrossSessionApproved => {
                write!(f, "workspace_cross_session.approved")
            }
            FlightRecorderEventType::DistillDatasetAssembled => {
                write!(f, "distill.dataset_assembled")
            }
            FlightRecorderEventType::DistillTeacherRun => write!(f, "distill.teacher_run"),
            FlightRecorderEventType::DistillStudentRun => write!(f, "distill.student_run"),
            FlightRecorderEventType::DistillScoreComputed => write!(f, "distill.score_computed"),
            FlightRecorderEventType::DistillCheckpointCreated => {
                write!(f, "distill.checkpoint_created")
            }
            FlightRecorderEventType::DistillEvalCompleted => write!(f, "distill.eval_completed"),
            FlightRecorderEventType::DistillPromotionDecided => {
                write!(f, "distill.promotion_decided")
            }
            FlightRecorderEventType::DistillPiiDetected => write!(f, "distill.pii_detected"),
        }
    }
}

/// Canonical event envelope for Flight Recorder ingestion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlightRecorderEvent {
    pub event_id: Uuid,
    pub trace_id: Uuid,
    pub timestamp: DateTime<Utc>,
    pub actor: FlightRecorderActor,
    pub actor_id: String,
    pub event_type: FlightRecorderEventType,
    pub job_id: Option<String>,
    pub workflow_id: Option<String>,
    pub model_id: Option<String>,
    pub model_session_id: Option<String>,
    pub wsids: Vec<String>,
    pub activity_span_id: Option<String>,
    pub session_span_id: Option<String>,
    pub capability_id: Option<String>,
    pub policy_decision_id: Option<String>,
    pub payload: Value,
}

impl FlightRecorderEvent {
    pub fn new(
        event_type: FlightRecorderEventType,
        actor: FlightRecorderActor,
        trace_id: Uuid,
        payload: Value,
    ) -> Self {
        let actor_id = actor.to_string();
        Self {
            event_id: Uuid::now_v7(),
            trace_id,
            timestamp: Utc::now(),
            actor,
            actor_id,
            event_type,
            job_id: None,
            workflow_id: None,
            model_id: None,
            model_session_id: None,
            wsids: Vec::new(),
            activity_span_id: None,
            session_span_id: None,
            capability_id: None,
            policy_decision_id: None,
            payload,
        }
    }

    pub fn with_job_id(mut self, job_id: impl Into<String>) -> Self {
        self.job_id = Some(job_id.into());
        self
    }

    pub fn with_actor_id(mut self, actor_id: impl Into<String>) -> Self {
        self.actor_id = actor_id.into();
        self
    }

    pub fn with_workflow_id(mut self, workflow_id: impl Into<String>) -> Self {
        self.workflow_id = Some(workflow_id.into());
        self
    }

    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = Some(model_id.into());
        self
    }

    pub fn with_model_session_id(mut self, model_session_id: impl Into<String>) -> Self {
        self.model_session_id = Some(model_session_id.into());
        self
    }

    pub fn with_activity_span(mut self, span: impl Into<String>) -> Self {
        self.activity_span_id = Some(span.into());
        self
    }

    pub fn with_activity_span_id(self, span: impl Into<String>) -> Self {
        self.with_activity_span(span)
    }

    pub fn with_session_span(mut self, span: impl Into<String>) -> Self {
        self.session_span_id = Some(span.into());
        self
    }

    pub fn with_session_span_id(self, span: impl Into<String>) -> Self {
        self.with_session_span(span)
    }

    pub fn with_capability(mut self, capability_id: impl Into<String>) -> Self {
        self.capability_id = Some(capability_id.into());
        self
    }

    pub fn with_capability_id(self, capability_id: impl Into<String>) -> Self {
        self.with_capability(capability_id)
    }

    pub fn with_policy_decision(mut self, policy_decision_id: impl Into<String>) -> Self {
        self.policy_decision_id = Some(policy_decision_id.into());
        self
    }

    pub fn with_policy_decision_id(self, policy_decision_id: impl Into<String>) -> Self {
        self.with_policy_decision(policy_decision_id)
    }

    pub fn with_wsids(mut self, wsids: Vec<String>) -> Self {
        self.wsids = wsids;
        self
    }

    pub fn validate(&self) -> Result<(), RecorderError> {
        if self.event_id == Uuid::nil() {
            return Err(RecorderError::InvalidEvent(
                "event_id must be a non-nil UUID".to_string(),
            ));
        }
        if self.trace_id == Uuid::nil() {
            return Err(RecorderError::InvalidEvent(
                "trace_id must be a non-nil UUID".to_string(),
            ));
        }
        if self.actor_id.trim().is_empty() {
            return Err(RecorderError::InvalidEvent(
                "actor_id must be present".to_string(),
            ));
        }
        self.validate_payload()?;
        Ok(())
    }

    fn validate_payload(&self) -> Result<(), RecorderError> {
        match self.event_type {
            FlightRecorderEventType::TerminalCommand => {
                validate_terminal_command_payload(&self.payload)
            }
            FlightRecorderEventType::EditorEdit => validate_editor_edit_payload(&self.payload),
            FlightRecorderEventType::Diagnostic => validate_diagnostic_payload(&self.payload),
            FlightRecorderEventType::MicroTaskLoopStarted => {
                validate_micro_task_loop_started_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskIterationStarted => {
                validate_micro_task_iteration_started_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskIterationComplete => {
                validate_micro_task_iteration_complete_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskComplete => {
                validate_micro_task_complete_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskEscalated => {
                validate_micro_task_escalated_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskHardGate => {
                validate_micro_task_hard_gate_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskPauseRequested => {
                validate_micro_task_pause_requested_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskResumed => {
                validate_micro_task_resumed_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskLoopCompleted => {
                validate_micro_task_loop_completed_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskLoopFailed => {
                validate_micro_task_loop_failed_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskLoopCancelled => {
                validate_micro_task_loop_cancelled_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskValidation => {
                validate_micro_task_validation_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskLoraSelection => {
                validate_micro_task_lora_selection_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskDropBack => {
                validate_micro_task_drop_back_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskDistillationCandidate => {
                validate_micro_task_distillation_candidate_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskSkipped => {
                validate_micro_task_skipped_payload(&self.payload)
            }
            FlightRecorderEventType::MicroTaskBlocked => {
                validate_micro_task_blocked_payload(&self.payload)
            }
            FlightRecorderEventType::LocusWorkPacketCreated => {
                validate_locus_work_packet_created_payload(&self.payload)
            }
            FlightRecorderEventType::LocusWorkPacketUpdated => {
                validate_locus_work_packet_updated_payload(&self.payload)
            }
            FlightRecorderEventType::LocusWorkPacketGated => {
                validate_locus_work_packet_gated_payload(&self.payload)
            }
            FlightRecorderEventType::LocusWorkPacketCompleted => {
                validate_locus_work_packet_completed_payload(&self.payload)
            }
            FlightRecorderEventType::LocusWorkPacketDeleted => {
                validate_locus_work_packet_deleted_payload(&self.payload)
            }
            FlightRecorderEventType::LocusMicroTasksRegistered => {
                validate_locus_micro_tasks_registered_payload(&self.payload)
            }
            FlightRecorderEventType::LocusMtIterationCompleted => {
                validate_locus_mt_iteration_completed_payload(&self.payload)
            }
            FlightRecorderEventType::LocusMtStarted => {
                validate_locus_mt_started_payload(&self.payload)
            }
            FlightRecorderEventType::LocusMtCompleted => {
                validate_locus_mt_completed_payload(&self.payload)
            }
            FlightRecorderEventType::LocusMtEscalated => {
                validate_locus_mt_escalated_payload(&self.payload)
            }
            FlightRecorderEventType::LocusMtFailed => {
                validate_locus_mt_failed_payload(&self.payload)
            }
            FlightRecorderEventType::LocusDependencyAdded => {
                validate_locus_dependency_added_payload(&self.payload)
            }
            FlightRecorderEventType::LocusDependencyRemoved => {
                validate_locus_dependency_removed_payload(&self.payload)
            }
            FlightRecorderEventType::LocusTaskBoardEntryAdded => {
                validate_locus_task_board_entry_added_payload(&self.payload)
            }
            FlightRecorderEventType::LocusTaskBoardSynced => {
                validate_locus_task_board_synced_payload(&self.payload)
            }
            FlightRecorderEventType::LocusTaskBoardStatusChanged => {
                validate_locus_task_board_status_changed_payload(&self.payload)
            }
            FlightRecorderEventType::LocusSyncStarted => {
                validate_locus_sync_started_payload(&self.payload)
            }
            FlightRecorderEventType::LocusSyncCompleted => {
                validate_locus_sync_completed_payload(&self.payload)
            }
            FlightRecorderEventType::LocusSyncFailed => {
                validate_locus_sync_failed_payload(&self.payload)
            }
            FlightRecorderEventType::LocusWorkQueryExecuted => {
                validate_locus_work_query_executed_payload(&self.payload)
            }
            FlightRecorderEventType::DebugBundleExport => {
                validate_debug_bundle_payload(&self.payload)
            }
            FlightRecorderEventType::GovernancePackExport => {
                validate_governance_pack_export_payload(&self.payload)
            }
            FlightRecorderEventType::MemoryWriteProposed => {
                validate_memory_write_proposed_payload(&self.payload)
            }
            FlightRecorderEventType::MemoryWriteReviewed => {
                validate_memory_write_reviewed_payload(&self.payload)
            }
            FlightRecorderEventType::MemoryWriteCommitted => {
                validate_memory_write_committed_payload(&self.payload)
            }
            FlightRecorderEventType::MemoryPackBuilt => {
                validate_memory_pack_built_payload(&self.payload)
            }
            FlightRecorderEventType::MemoryItemStatusChanged => {
                validate_memory_item_status_changed_payload(&self.payload)
            }
            FlightRecorderEventType::RuntimeChatMessageAppended => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "runtime_chat_message_appended actor must be system".to_string(),
                    ));
                }
                validate_runtime_chat_message_appended_payload(&self.payload)
            }
            FlightRecorderEventType::RuntimeChatAns001Validation => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "runtime_chat_ans001_validation actor must be system".to_string(),
                    ));
                }
                validate_runtime_chat_ans001_validation_payload(&self.payload)
            }
            FlightRecorderEventType::RuntimeChatSessionClosed => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "runtime_chat_session_closed actor must be system".to_string(),
                    ));
                }
                validate_runtime_chat_session_closed_payload(&self.payload)
            }
            FlightRecorderEventType::ModelSwapRequested => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "model_swap_requested actor must be system".to_string(),
                    ));
                }
                validate_model_swap_event_payload(&self.payload, "model_swap_requested")
            }
            FlightRecorderEventType::ModelSwapCompleted => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "model_swap_completed actor must be system".to_string(),
                    ));
                }
                validate_model_swap_event_payload(&self.payload, "model_swap_completed")
            }
            FlightRecorderEventType::ModelSwapFailed => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "model_swap_failed actor must be system".to_string(),
                    ));
                }
                validate_model_swap_event_payload(&self.payload, "model_swap_failed")
            }
            FlightRecorderEventType::ModelSwapTimeout => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "model_swap_timeout actor must be system".to_string(),
                    ));
                }
                validate_model_swap_event_payload(&self.payload, "model_swap_timeout")
            }
            FlightRecorderEventType::ModelSwapRollback => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "model_swap_rollback actor must be system".to_string(),
                    ));
                }
                validate_model_swap_event_payload(&self.payload, "model_swap_rollback")
            }
            FlightRecorderEventType::WorkflowRecovery => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "workflow_recovery actor must be system".to_string(),
                    ));
                }
                validate_workflow_recovery_payload(&self.payload)
            }
            FlightRecorderEventType::GovMailboxMessageCreated => {
                validate_gov_mailbox_message_created_payload(&self.payload)
            }
            FlightRecorderEventType::GovMailboxExported => {
                validate_gov_mailbox_exported_payload(&self.payload)
            }
            FlightRecorderEventType::GovMailboxTranscribed => {
                validate_gov_mailbox_transcribed_payload(&self.payload)
            }
            FlightRecorderEventType::GovGateTransition => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "gov_gate_transition actor must be system".to_string(),
                    ));
                }
                validate_gov_gate_transition_payload(&self.payload)
            }
            FlightRecorderEventType::GovWorkPacketActivated => {
                validate_gov_work_packet_activated_payload(&self.payload)
            }
            FlightRecorderEventType::GovDecisionCreated => {
                validate_gov_automation_event_payload(&self.payload, "gov_decision_created", false)
            }
            FlightRecorderEventType::GovDecisionApplied => {
                validate_gov_automation_event_payload(&self.payload, "gov_decision_applied", false)
            }
            FlightRecorderEventType::GovAutoSignatureCreated => {
                validate_gov_automation_event_payload(
                    &self.payload,
                    "gov_auto_signature_created",
                    false,
                )
            }
            FlightRecorderEventType::GovHumanInterventionRequested => {
                validate_gov_automation_event_payload(
                    &self.payload,
                    "gov_human_intervention_requested",
                    true,
                )
            }
            FlightRecorderEventType::GovHumanInterventionReceived => {
                validate_gov_automation_event_payload(
                    &self.payload,
                    "gov_human_intervention_received",
                    true,
                )
            }
            FlightRecorderEventType::GovernanceCheckStarted => {
                validate_gov_check_started_payload(&self.payload)
            }
            FlightRecorderEventType::GovernanceCheckCompleted => {
                validate_gov_check_completed_payload(&self.payload)
            }
            FlightRecorderEventType::GovernanceCheckBlocked => {
                validate_gov_check_blocked_payload(&self.payload)
            }
            FlightRecorderEventType::CloudEscalationRequested => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "cloud_escalation_requested actor must be system".to_string(),
                    ));
                }
                validate_cloud_escalation_event_payload(&self.payload, "cloud_escalation_requested")
            }
            FlightRecorderEventType::CloudEscalationApproved => {
                if self.actor != FlightRecorderActor::Human {
                    return Err(RecorderError::InvalidEvent(
                        "cloud_escalation_approved actor must be human".to_string(),
                    ));
                }
                validate_cloud_escalation_event_payload(&self.payload, "cloud_escalation_approved")
            }
            FlightRecorderEventType::CloudEscalationDenied => {
                validate_cloud_escalation_event_payload(&self.payload, "cloud_escalation_denied")
            }
            FlightRecorderEventType::CloudEscalationExecuted => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "cloud_escalation_executed actor must be system".to_string(),
                    ));
                }
                validate_cloud_escalation_event_payload(&self.payload, "cloud_escalation_executed")
            }
            FlightRecorderEventType::LlmInference => {
                let model_id = self.model_id.as_deref().map(str::trim).unwrap_or("");
                if model_id.is_empty() {
                    return Err(RecorderError::InvalidEvent(
                        "model_id must be present for llm_inference".to_string(),
                    ));
                }
                validate_llm_inference_payload(&self.payload)
            }
            FlightRecorderEventType::LlmInferenceSpecAccept => {
                let model_id = self.model_id.as_deref().map(str::trim).unwrap_or("");
                if model_id.is_empty() {
                    return Err(RecorderError::InvalidEvent(
                        "model_id must be present for llm_infer.spec_accept".to_string(),
                    ));
                }
                validate_llm_infer_spec_payload(
                    &self.payload,
                    "FR-EVT-LLM-INFER-SPEC-ACCEPT",
                    "llm_infer.spec_accept",
                )
            }
            FlightRecorderEventType::LlmInferenceSpecReject => {
                let model_id = self.model_id.as_deref().map(str::trim).unwrap_or("");
                if model_id.is_empty() {
                    return Err(RecorderError::InvalidEvent(
                        "model_id must be present for llm_infer.spec_reject".to_string(),
                    ));
                }
                validate_llm_infer_spec_payload(
                    &self.payload,
                    "FR-EVT-LLM-INFER-SPEC-REJECT",
                    "llm_infer.spec_reject",
                )
            }
            FlightRecorderEventType::CapabilityAction => {
                validate_capability_action_payload(&self.payload)
            }
            FlightRecorderEventType::ToolCall => validate_tool_call_payload(&self.payload),
            FlightRecorderEventType::DataBronzeCreated => {
                validate_data_bronze_created_payload(&self.payload)
            }
            FlightRecorderEventType::DataSilverCreated => {
                validate_data_silver_created_payload(&self.payload)
            }
            FlightRecorderEventType::DataSilverUpdated => {
                validate_data_silver_updated_payload(&self.payload)
            }
            FlightRecorderEventType::DataEmbeddingComputed => {
                validate_data_embedding_computed_payload(&self.payload)
            }
            FlightRecorderEventType::DataEmbeddingModelChanged => {
                validate_data_embedding_model_changed_payload(&self.payload)
            }
            FlightRecorderEventType::DataIndexUpdated => {
                validate_data_index_updated_payload(&self.payload)
            }
            FlightRecorderEventType::DataIndexRebuilt => {
                validate_data_index_rebuilt_payload(&self.payload)
            }
            FlightRecorderEventType::DataValidationFailed => {
                validate_data_validation_failed_payload(&self.payload)
            }
            FlightRecorderEventType::DataRetrievalExecuted => {
                validate_data_retrieval_executed_payload(&self.payload)
            }
            FlightRecorderEventType::DataContextAssembled => {
                validate_data_context_assembled_payload(&self.payload)
            }
            FlightRecorderEventType::DataPollutionAlert => {
                validate_data_pollution_alert_payload(&self.payload)
            }
            FlightRecorderEventType::DataQualityDegradation => {
                validate_data_quality_degradation_payload(&self.payload)
            }
            FlightRecorderEventType::DataReembeddingTriggered => {
                validate_data_reembedding_triggered_payload(&self.payload)
            }
            FlightRecorderEventType::DataRelationshipExtracted => {
                validate_data_relationship_extracted_payload(&self.payload)
            }
            FlightRecorderEventType::DataGoldenQueryFailed => {
                validate_data_golden_query_failed_payload(&self.payload)
            }
            FlightRecorderEventType::LoomBlockCreated => validate_loom_block_created_payload(self),
            FlightRecorderEventType::LoomBlockUpdated => validate_loom_block_updated_payload(self),
            FlightRecorderEventType::LoomBlockDeleted => {
                validate_loom_block_deleted_payload(&self.payload)
            }
            FlightRecorderEventType::LoomEdgeCreated => {
                validate_loom_edge_created_payload(&self.payload)
            }
            FlightRecorderEventType::LoomEdgeDeleted => {
                validate_loom_edge_deleted_payload(&self.payload)
            }
            FlightRecorderEventType::LoomDedupHit => validate_loom_dedup_hit_payload(&self.payload),
            FlightRecorderEventType::LoomPreviewGenerated => {
                validate_loom_preview_generated_payload(&self.payload)
            }
            FlightRecorderEventType::LoomAiTagSuggested => {
                validate_loom_ai_tag_suggested_payload(&self.payload)
            }
            FlightRecorderEventType::LoomAiTagAccepted => {
                validate_loom_ai_tag_accepted_payload(&self.payload)
            }
            FlightRecorderEventType::LoomAiTagRejected => {
                validate_loom_ai_tag_rejected_payload(&self.payload)
            }
            FlightRecorderEventType::LoomViewQueried => {
                validate_loom_view_queried_payload(&self.payload)
            }
            FlightRecorderEventType::LoomSearchExecuted => {
                validate_loom_search_executed_payload(&self.payload)
            }
            FlightRecorderEventType::LoomProjectionRebuilt => {
                validate_loom_projection_rebuilt_payload(&self.payload)
            }
            FlightRecorderEventType::LoomFolderMutated => {
                validate_loom_folder_mutated_payload(&self.payload)
            }
            FlightRecorderEventType::SessionSchedulerEnqueue => {
                validate_session_scheduler_enqueue_payload(&self.payload)
            }
            FlightRecorderEventType::SessionSchedulerDispatch => {
                validate_session_scheduler_dispatch_payload(&self.payload)
            }
            FlightRecorderEventType::SessionSchedulerRateLimited => {
                validate_session_scheduler_rate_limited_payload(&self.payload)
            }
            FlightRecorderEventType::SessionSchedulerCancelled => {
                validate_session_scheduler_cancelled_payload(&self.payload)
            }
            FlightRecorderEventType::SessionSpawnRequested => {
                validate_session_spawn_requested_payload(&self.payload)
            }
            FlightRecorderEventType::SessionSpawnAccepted => {
                validate_session_spawn_accepted_payload(&self.payload)
            }
            FlightRecorderEventType::SessionSpawnRejected => {
                validate_session_spawn_rejected_payload(&self.payload)
            }
            FlightRecorderEventType::SessionSpawnAnnounceBack => {
                validate_session_spawn_announce_back_payload(&self.payload)
            }
            FlightRecorderEventType::SessionCascadeCancel => {
                validate_session_cascade_cancel_payload(&self.payload)
            }
            FlightRecorderEventType::SessionCheckpointCreated => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "session_checkpoint_created actor must be system".to_string(),
                    ));
                }
                validate_session_checkpoint_created_payload(&self.payload)
            }
            FlightRecorderEventType::SessionRecoveryAttempted => {
                if self.actor != FlightRecorderActor::System {
                    return Err(RecorderError::InvalidEvent(
                        "session_recovery_attempted actor must be system".to_string(),
                    ));
                }
                validate_session_recovery_attempted_payload(&self.payload)
            }
            FlightRecorderEventType::DistillDatasetAssembled => {
                validate_distill_dataset_assembled_payload(&self.payload)
            }
            FlightRecorderEventType::DistillTeacherRun => {
                validate_distill_teacher_run_payload(&self.payload)
            }
            FlightRecorderEventType::DistillStudentRun => {
                validate_distill_student_run_payload(&self.payload)
            }
            FlightRecorderEventType::DistillScoreComputed => {
                validate_distill_score_computed_payload(&self.payload)
            }
            FlightRecorderEventType::DistillCheckpointCreated => {
                validate_distill_checkpoint_created_payload(&self.payload)
            }
            FlightRecorderEventType::DistillEvalCompleted => {
                validate_distill_eval_completed_payload(&self.payload)
            }
            FlightRecorderEventType::DistillPromotionDecided => {
                validate_distill_promotion_decided_payload(&self.payload)
            }
            FlightRecorderEventType::DistillPiiDetected => {
                validate_distill_pii_detected_payload(&self.payload)
            }
            _ => Ok(()),
        }
    }

    /// Normalize all string content in payload to NFC form.
    /// Required by HARDENED_INVARIANTS: Content-Awareness [§11.5].
    /// Prevents Unicode bypass attacks by ensuring consistent text representation.
    pub fn normalize_payload(&mut self) {
        self.payload = normalize_json_value(&self.payload);
        normalize_automation_level_fields(&mut self.payload);
        // Also normalize string fields that could contain user-provided content
        self.actor_id = self.actor_id.nfc().collect();
        if let Some(ref job_id) = self.job_id {
            self.job_id = Some(job_id.nfc().collect());
        }
        if let Some(ref workflow_id) = self.workflow_id {
            self.workflow_id = Some(workflow_id.nfc().collect());
        }
        if let Some(ref model_id) = self.model_id {
            self.model_id = Some(model_id.nfc().collect());
        }
        self.wsids = self.wsids.iter().map(|s| s.nfc().collect()).collect();
    }
}

fn stable_span_token(prefix: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && is_safe_token(trimmed, 224) {
        return format!("{prefix}:{trimmed}");
    }

    let mut hasher = Sha256::new();
    hasher.update(trimmed.as_bytes());
    let digest = hasher.finalize();
    let hex = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{prefix}:{hex}")
}

pub fn model_session_span_id(session_id: &str) -> String {
    stable_span_token("span.session", session_id)
}

pub fn model_run_activity_span_id(job_id: &str) -> String {
    stable_span_token("span.activity.model_run", job_id)
}

pub fn tool_call_activity_span_id(tool_call_id: &str) -> String {
    stable_span_token("span.activity.tool_call", tool_call_id)
}

/// Recursively normalize all string values in a JSON Value to NFC form.
fn normalize_json_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(s.nfc().collect()),
        Value::Array(arr) => Value::Array(arr.iter().map(normalize_json_value).collect()),
        Value::Object(obj) => Value::Object(
            obj.iter()
                .map(|(k, v)| (k.nfc().collect(), normalize_json_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn normalize_automation_level_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if key == "automation_level" {
                    let Value::String(raw) = value else {
                        continue;
                    };
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    let upper = trimmed.to_ascii_uppercase();
                    let normalized = match upper.as_str() {
                        "ASSISTED" | "SUPERVISED" => "HYBRID",
                        "FULL_HUMAN" | "HYBRID" | "AUTONOMOUS" | "LOCKED" => upper.as_str(),
                        _ => trimmed,
                    };
                    if normalized == upper.as_str() {
                        *raw = upper;
                    } else {
                        *raw = normalized.to_string();
                    }
                } else {
                    normalize_automation_level_fields(value);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                normalize_automation_level_fields(item);
            }
        }
        _ => {}
    }
}

fn payload_object(payload: &Value) -> Result<&Map<String, Value>, RecorderError> {
    payload
        .as_object()
        .ok_or_else(|| RecorderError::InvalidEvent("payload must be a JSON object".to_string()))
}

fn require_key<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a Value, RecorderError> {
    map.get(key)
        .ok_or_else(|| RecorderError::InvalidEvent(format!("missing payload field: {key}")))
}

fn require_exact_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), RecorderError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(RecorderError::InvalidEvent(format!(
                "unexpected payload field: {key}"
            )));
        }
    }

    for key in allowed {
        require_key(map, key)?;
    }

    Ok(())
}

fn require_allowed_keys(
    map: &Map<String, Value>,
    required: &[&str],
    optional: &[&str],
) -> Result<(), RecorderError> {
    for key in map.keys() {
        if !required.contains(&key.as_str()) && !optional.contains(&key.as_str()) {
            return Err(RecorderError::InvalidEvent(format!(
                "unexpected payload field: {key}"
            )));
        }
    }

    for key in required {
        require_key(map, key)?;
    }

    Ok(())
}

fn require_string(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::String(value) if !value.trim().is_empty() => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a non-empty string"
        ))),
    }
}

fn require_string_or_null(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::String(_) | Value::Null => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a string or null"
        ))),
    }
}

fn require_string_or_null_nonempty(
    map: &Map<String, Value>,
    key: &str,
) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::Null => Ok(()),
        Value::String(value) if !value.trim().is_empty() => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a non-empty string or null"
        ))),
    }
}

fn require_rfc3339(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    let value = match require_key(map, key)? {
        Value::String(value) if !value.trim().is_empty() => value.trim(),
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key} must be a non-empty string"
            )));
        }
    };

    chrono::DateTime::parse_from_rfc3339(value).map_err(|e| {
        RecorderError::InvalidEvent(format!("payload field {key} must be RFC3339: {e}"))
    })?;

    Ok(())
}

fn require_uuid_string_non_nil(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    let value = match require_key(map, key)? {
        Value::String(value) if !value.trim().is_empty() => value.trim(),
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key} must be a non-empty UUID string"
            )));
        }
    };

    let id = Uuid::parse_str(value).map_err(|e| {
        RecorderError::InvalidEvent(format!("payload field {key} must be a UUID string: {e}"))
    })?;
    if id == Uuid::nil() {
        return Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a non-nil UUID"
        )));
    }

    Ok(())
}

fn require_bool(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::Bool(_) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a boolean"
        ))),
    }
}

fn require_number(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::Number(_) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a number"
        ))),
    }
}

fn require_number_or_null(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::Number(_) | Value::Null => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a number or null"
        ))),
    }
}

fn require_array(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::Array(_) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be an array"
        ))),
    }
}

fn require_string_array<'a>(
    map: &'a Map<String, Value>,
    key: &str,
) -> Result<Vec<&'a str>, RecorderError> {
    match require_key(map, key)? {
        Value::Array(items) => {
            if items.is_empty() {
                return Err(RecorderError::InvalidEvent(format!(
                    "payload field {key} must be a non-empty array"
                )));
            }
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                match item {
                    Value::String(value) if !value.trim().is_empty() => out.push(value.as_str()),
                    _ => {
                        return Err(RecorderError::InvalidEvent(format!(
                            "payload field {key}[{idx}] must be a non-empty string"
                        )));
                    }
                }
            }
            Ok(out)
        }
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be an array of strings"
        ))),
    }
}

fn require_string_array_allow_empty<'a>(
    map: &'a Map<String, Value>,
    key: &str,
) -> Result<Vec<&'a str>, RecorderError> {
    match require_key(map, key)? {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                match item {
                    Value::String(value) if !value.trim().is_empty() => out.push(value.as_str()),
                    _ => {
                        return Err(RecorderError::InvalidEvent(format!(
                            "payload field {key}[{idx}] must be a non-empty string"
                        )));
                    }
                }
            }
            Ok(out)
        }
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be an array of strings"
        ))),
    }
}

fn validate_terminal_command_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_string(map, "command")?;
    require_string(map, "session_id")?;
    require_string_or_null(map, "cwd")?;
    require_number_or_null(map, "exit_code")?;
    require_number_or_null(map, "duration_ms")?;
    require_bool(map, "timed_out")?;
    require_bool(map, "cancelled")?;
    require_number(map, "truncated_bytes")?;
    if map.contains_key("stdout_ref") {
        require_string_or_null(map, "stdout_ref")?;
    }
    if map.contains_key("stderr_ref") {
        require_string_or_null(map, "stderr_ref")?;
    }
    Ok(())
}

fn validate_capability_action_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;

    require_exact_keys(
        map,
        &["capability_id", "actor_id", "job_id", "decision_outcome"],
    )?;
    require_string(map, "capability_id")?;
    require_string(map, "actor_id")?;
    require_string_or_null_nonempty(map, "job_id")?;
    require_string(map, "decision_outcome")?;

    Ok(())
}

fn validate_diagnostic_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_string(map, "diagnostic_id")?;
    Ok(())
}

// =============================================================================
// FR-EVT-007 (ToolCallEvent) payload validator [11.5.2]
// =============================================================================

fn validate_tool_call_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "trace_id",
            "tool_call_id",
            "tool_id",
            "tool_version",
            "transport",
            "side_effect",
            "idempotency",
            "actor",
            "ok",
            "timing",
        ],
        &[
            "idempotency_key",
            "args_ref",
            "args_hash",
            "result_ref",
            "result_hash",
            "error",
            "resources_touched",
            "capability_ids",
            "parent_span_id",
        ],
    )?;

    require_fixed_string(map, "type", "tool_call")?;
    require_uuid_string_non_nil(map, "trace_id")?;
    require_uuid_string_non_nil(map, "tool_call_id")?;

    match require_key(map, "tool_id")? {
        Value::String(value) if is_tool_id(value) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field tool_id must match ^[a-z0-9_]+(\\.[a-z0-9_]+)+$".to_string(),
            ));
        }
    }

    match require_key(map, "tool_version")? {
        Value::String(value) if is_semver(value) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field tool_version must match MAJOR.MINOR.PATCH".to_string(),
            ));
        }
    }

    match require_key(map, "transport")? {
        Value::String(value)
            if matches!(
                value.as_str(),
                "local" | "mcp" | "mex" | "stage_bridge" | "other"
            ) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field transport must be one of: local, mcp, mex, stage_bridge, other"
                    .to_string(),
            ));
        }
    }

    match require_key(map, "side_effect")? {
        Value::String(value) if matches!(value.as_str(), "READ" | "WRITE" | "EXECUTE") => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field side_effect must be one of: READ, WRITE, EXECUTE".to_string(),
            ));
        }
    }

    match require_key(map, "idempotency")? {
        Value::String(value)
            if matches!(
                value.as_str(),
                "IDEMPOTENT" | "IDEMPOTENT_WITH_KEY" | "NON_IDEMPOTENT"
            ) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field idempotency must be one of: IDEMPOTENT, IDEMPOTENT_WITH_KEY, NON_IDEMPOTENT".to_string(),
            ))
        }
    }

    if map.contains_key("idempotency_key") {
        match require_key(map, "idempotency_key")? {
            Value::Null => {}
            Value::String(value) if is_safe_token(value, 256) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field idempotency_key must be a bounded string token or null"
                        .to_string(),
                ));
            }
        }
    }

    match require_key(map, "actor")? {
        Value::Object(actor) => {
            require_allowed_keys(actor, &["kind"], &["agent_id", "model_id"])?;
            match require_key(actor, "kind")? {
                Value::String(value) if matches!(value.as_str(), "human" | "agent" | "system") => {}
                _ => {
                    return Err(RecorderError::InvalidEvent(
                        "payload field actor.kind must be one of: human, agent, system".to_string(),
                    ));
                }
            }
            for key in ["agent_id", "model_id"] {
                if actor.contains_key(key) {
                    match require_key(actor, key)? {
                        Value::Null => {}
                        Value::String(value) if is_safe_id(value, 256) => {}
                        _ => {
                            return Err(RecorderError::InvalidEvent(format!(
                                "payload field actor.{key} must be a safe id string or null"
                            )));
                        }
                    }
                }
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field actor must be an object".to_string(),
            ));
        }
    }

    require_bool(map, "ok")?;

    for (ref_key, hash_key) in [("args_ref", "args_hash"), ("result_ref", "result_hash")] {
        if map.contains_key(ref_key) {
            match require_key(map, ref_key)? {
                Value::Null => {}
                Value::String(value) if is_tool_payload_artifact_ref(value) => {}
                _ => {
                    return Err(RecorderError::InvalidEvent(format!(
                        "payload field {ref_key} must be an artifact handle string or null"
                    )));
                }
            }
        }
        if map.contains_key(hash_key) {
            match require_key(map, hash_key)? {
                Value::Null => {}
                Value::String(_) => require_sha256_hex(map, hash_key)?,
                _ => {
                    return Err(RecorderError::InvalidEvent(format!(
                        "payload field {hash_key} must be a 64-char hex sha256 or null"
                    )));
                }
            }
        }
    }

    if map.contains_key("error") {
        match require_key(map, "error")? {
            Value::Null => {}
            Value::Object(err) => {
                require_allowed_keys(err, &["code", "kind"], &["message", "retryable"])?;
                match require_key(err, "code")? {
                    Value::String(value) if is_safe_token(value, 64) => {}
                    _ => {
                        return Err(RecorderError::InvalidEvent(
                            "payload field error.code must be a bounded string token".to_string(),
                        ));
                    }
                }
                match require_key(err, "kind")? {
                    Value::String(value) if is_safe_token(value, 64) => {}
                    _ => {
                        return Err(RecorderError::InvalidEvent(
                            "payload field error.kind must be a bounded string token".to_string(),
                        ));
                    }
                }
                if err.contains_key("message") {
                    match require_key(err, "message")? {
                        Value::String(_) | Value::Null => {}
                        _ => {
                            return Err(RecorderError::InvalidEvent(
                                "payload field error.message must be a string or null".to_string(),
                            ));
                        }
                    }
                }
                if err.contains_key("retryable") {
                    match require_key(err, "retryable")? {
                        Value::Bool(_) | Value::Null => {}
                        _ => {
                            return Err(RecorderError::InvalidEvent(
                                "payload field error.retryable must be a boolean or null"
                                    .to_string(),
                            ));
                        }
                    }
                }
            }
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field error must be an object or null".to_string(),
                ));
            }
        }
    }

    match require_key(map, "timing")? {
        Value::Object(timing) => {
            require_exact_keys(timing, &["started_at", "ended_at", "duration_ms"])?;
            require_rfc3339(timing, "started_at")?;
            require_rfc3339(timing, "ended_at")?;
            require_number(timing, "duration_ms")?;
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field timing must be an object".to_string(),
            ));
        }
    }

    if map.contains_key("resources_touched") {
        match require_key(map, "resources_touched")? {
            Value::Null => {}
            Value::Object(resources) => {
                require_allowed_keys(
                    resources,
                    &[],
                    &["workspace_ids", "artifacts", "files", "urls"],
                )?;
                for key in ["workspace_ids", "artifacts", "files", "urls"] {
                    if resources.contains_key(key) {
                        match require_key(resources, key)? {
                            Value::Array(items) => {
                                for (idx, item) in items.iter().enumerate() {
                                    match item {
                                        Value::String(value) if is_safe_token(value, 2048) => {}
                                        _ => {
                                            return Err(RecorderError::InvalidEvent(format!(
                                                "payload field resources_touched.{key}[{idx}] must be a bounded string token"
                                            )));
                                        }
                                    }
                                }
                            }
                            _ => {
                                return Err(RecorderError::InvalidEvent(format!(
                                    "payload field resources_touched.{key} must be an array"
                                )));
                            }
                        }
                    }
                }
            }
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field resources_touched must be an object or null".to_string(),
                ));
            }
        }
    }

    if map.contains_key("capability_ids") {
        match require_key(map, "capability_ids")? {
            Value::Null => {}
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    match item {
                        Value::String(value) if is_safe_token(value, 256) => {}
                        _ => {
                            return Err(RecorderError::InvalidEvent(format!(
                                "payload field capability_ids[{idx}] must be a bounded string token"
                            )));
                        }
                    }
                }
            }
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field capability_ids must be an array or null".to_string(),
                ));
            }
        }
    }

    if map.contains_key("parent_span_id") {
        match require_key(map, "parent_span_id")? {
            Value::Null => {}
            Value::String(value) if is_safe_token(value, 256) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field parent_span_id must be a bounded string token or null"
                        .to_string(),
                ));
            }
        }
    }

    Ok(())
}

fn is_tool_id(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > 256 {
        return false;
    }

    let segments: Vec<&str> = value.split('.').collect();
    if segments.len() < 2 {
        return false;
    }

    segments.into_iter().all(|segment| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    })
}

fn is_semver(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > 64 {
        return false;
    }

    let segments: Vec<&str> = value.split('.').collect();
    if segments.len() != 3 {
        return false;
    }

    segments
        .into_iter()
        .all(|segment| !segment.is_empty() && segment.chars().all(|c| c.is_ascii_digit()))
}

fn is_tool_payload_artifact_ref(value: &str) -> bool {
    let value = value.trim();
    if value.len() > 2048 {
        return false;
    }

    if value.starts_with("artifact://") {
        return is_safe_token(value, 2048);
    }

    let Some(rest) = value.strip_prefix("artifact:") else {
        return false;
    };
    let Some((uuid_part, path_part)) = rest.split_once(':') else {
        return false;
    };
    if Uuid::parse_str(uuid_part).is_err() {
        return false;
    }

    let path_part = path_part.trim();
    if !is_safe_token(path_part, 2048) {
        return false;
    }

    // Canonical tool payload storage location for Phase 1.
    path_part.starts_with("data/flight_recorder/tool_payloads/")
}

// =============================================================================
// FR-EVT-DATA-* (AI-Ready Data Architecture) payload validators [Â§11.5.5]
// =============================================================================

fn validate_data_bronze_created_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "bronze_id",
            "content_type",
            "content_hash",
            "size_bytes",
            "ingestion_source",
            "ingestion_method",
        ],
    )?;

    require_fixed_string(map, "type", "data_bronze_created")?;
    match require_key(map, "bronze_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field bronze_id must be a safe id".to_string(),
            ));
        }
    }
    require_string(map, "content_type")?;
    require_sha256_hex(map, "content_hash")?;
    require_number(map, "size_bytes")?;
    match require_key(map, "ingestion_source")? {
        Value::String(value) => match value.as_str() {
            "user" | "connector" | "system" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field ingestion_source must be one of user|connector|system"
                        .to_string(),
                ));
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field ingestion_source must be a string".to_string(),
            ));
        }
    }
    match require_key(map, "ingestion_method")? {
        Value::String(value) => match value.as_str() {
            "user_create" | "file_import" | "api_ingest" | "connector_sync" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field ingestion_method must be one of user_create|file_import|api_ingest|connector_sync".to_string(),
                ))
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field ingestion_method must be a string".to_string(),
            ))
        }
    }

    Ok(())
}

fn validate_data_silver_created_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "silver_id",
            "bronze_ref",
            "chunk_index",
            "total_chunks",
            "token_count",
            "chunking_strategy",
            "processing_duration_ms",
        ],
    )?;

    require_fixed_string(map, "type", "data_silver_created")?;
    match require_key(map, "silver_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field silver_id must be a safe id".to_string(),
            ));
        }
    }
    match require_key(map, "bronze_ref")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field bronze_ref must be a safe id".to_string(),
            ));
        }
    }
    require_number(map, "chunk_index")?;
    require_number(map, "total_chunks")?;
    require_number(map, "token_count")?;
    require_string(map, "chunking_strategy")?;
    require_number(map, "processing_duration_ms")?;
    Ok(())
}

fn validate_data_silver_updated_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "superseded_silver_id",
            "new_silver_id",
            "bronze_ref",
            "chunking_strategy",
            "processing_duration_ms",
        ],
    )?;

    require_fixed_string(map, "type", "data_silver_updated")?;
    match require_key(map, "superseded_silver_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field superseded_silver_id must be a safe id".to_string(),
            ));
        }
    }
    match require_key(map, "new_silver_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field new_silver_id must be a safe id".to_string(),
            ));
        }
    }
    match require_key(map, "bronze_ref")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field bronze_ref must be a safe id".to_string(),
            ));
        }
    }
    require_string(map, "chunking_strategy")?;
    require_number(map, "processing_duration_ms")?;
    Ok(())
}

fn validate_data_embedding_computed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "silver_id",
            "model_id",
            "model_version",
            "dimensions",
            "compute_latency_ms",
            "was_truncated",
        ],
    )?;

    require_fixed_string(map, "type", "data_embedding_computed")?;
    match require_key(map, "silver_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field silver_id must be a safe id".to_string(),
            ));
        }
    }
    require_string(map, "model_id")?;
    require_string(map, "model_version")?;
    require_number(map, "dimensions")?;
    require_number(map, "compute_latency_ms")?;
    require_bool(map, "was_truncated")?;
    Ok(())
}

fn validate_data_embedding_model_changed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "from_model_id",
            "from_model_version",
            "to_model_id",
            "to_model_version",
            "affected_silver_records",
        ],
    )?;

    require_fixed_string(map, "type", "data_embedding_model_changed")?;
    require_string(map, "from_model_id")?;
    require_string(map, "from_model_version")?;
    require_string(map, "to_model_id")?;
    require_string(map, "to_model_version")?;
    require_number(map, "affected_silver_records")?;
    Ok(())
}

fn validate_data_index_updated_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "index_kind",
            "update_kind",
            "records_affected",
            "duration_ms",
        ],
    )?;

    require_fixed_string(map, "type", "data_index_updated")?;
    match require_key(map, "index_kind")? {
        Value::String(value) => match value.as_str() {
            "vector" | "keyword" | "graph" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field index_kind must be one of vector|keyword|graph".to_string(),
                ));
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field index_kind must be a string".to_string(),
            ));
        }
    }
    match require_key(map, "update_kind")? {
        Value::String(value) => match value.as_str() {
            "insert" | "delete" | "update" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field update_kind must be one of insert|delete|update".to_string(),
                ));
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field update_kind must be a string".to_string(),
            ));
        }
    }
    require_number(map, "records_affected")?;
    require_number(map, "duration_ms")?;
    Ok(())
}

fn validate_data_index_rebuilt_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &["type", "index_kind", "records_indexed", "duration_ms"],
    )?;

    require_fixed_string(map, "type", "data_index_rebuilt")?;
    match require_key(map, "index_kind")? {
        Value::String(value) => match value.as_str() {
            "vector" | "keyword" | "graph" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field index_kind must be one of vector|keyword|graph".to_string(),
                ));
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field index_kind must be a string".to_string(),
            ));
        }
    }
    require_number(map, "records_indexed")?;
    require_number(map, "duration_ms")?;
    Ok(())
}

fn validate_data_validation_failed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &["type", "silver_id", "failed_checks", "validator_version"],
    )?;

    require_fixed_string(map, "type", "data_validation_failed")?;
    match require_key(map, "silver_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field silver_id must be a safe id".to_string(),
            ));
        }
    }
    require_string_array(map, "failed_checks")?;
    require_string(map, "validator_version")?;
    Ok(())
}

fn validate_data_retrieval_executed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "request_id",
            "query_hash",
            "query_intent",
            "weights",
            "results",
            "latency",
            "reranking_used",
        ],
        &[],
    )?;

    require_fixed_string(map, "type", "data_retrieval_executed")?;
    match require_key(map, "request_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field request_id must be a safe id".to_string(),
            ));
        }
    }
    require_sha256_hex(map, "query_hash")?;
    match require_key(map, "query_intent")? {
        Value::String(value) => match value.as_str() {
            "factual_lookup"
            | "code_search"
            | "similarity_search"
            | "relationship_query"
            | "temporal_query" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field query_intent must be one of factual_lookup|code_search|similarity_search|relationship_query|temporal_query".to_string(),
                ))
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field query_intent must be a string".to_string(),
            ))
        }
    }

    let weights = payload_object(require_key(map, "weights")?)?;
    require_exact_keys(weights, &["vector", "keyword", "graph"])?;
    require_number(weights, "vector")?;
    require_number(weights, "keyword")?;
    require_number(weights, "graph")?;

    let results = payload_object(require_key(map, "results")?)?;
    require_exact_keys(
        results,
        &[
            "vector_candidates",
            "keyword_candidates",
            "after_fusion",
            "final_count",
        ],
    )?;
    require_number(results, "vector_candidates")?;
    require_number(results, "keyword_candidates")?;
    require_number(results, "after_fusion")?;
    require_number(results, "final_count")?;

    let latency = payload_object(require_key(map, "latency")?)?;
    require_allowed_keys(
        latency,
        &[
            "embedding_ms",
            "vector_search_ms",
            "keyword_search_ms",
            "total_ms",
        ],
        &["rerank_ms"],
    )?;
    require_number(latency, "embedding_ms")?;
    require_number(latency, "vector_search_ms")?;
    require_number(latency, "keyword_search_ms")?;
    if latency.contains_key("rerank_ms") {
        require_number(latency, "rerank_ms")?;
    }
    require_number(latency, "total_ms")?;
    require_bool(map, "reranking_used")?;
    Ok(())
}

fn validate_data_context_assembled_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "request_id",
            "selected_chunks",
            "context_size_tokens",
        ],
    )?;

    require_fixed_string(map, "type", "data_context_assembled")?;
    match require_key(map, "request_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field request_id must be a safe id".to_string(),
            ));
        }
    }
    require_number(map, "selected_chunks")?;
    require_number(map, "context_size_tokens")?;
    Ok(())
}

fn validate_data_pollution_alert_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "request_id",
            "pollution_score",
            "threshold",
            "metrics",
            "context_size_tokens",
        ],
    )?;

    require_fixed_string(map, "type", "data_pollution_alert")?;
    match require_key(map, "request_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field request_id must be a safe id".to_string(),
            ));
        }
    }
    require_number(map, "pollution_score")?;
    require_number(map, "threshold")?;
    let metrics = payload_object(require_key(map, "metrics")?)?;
    require_exact_keys(
        metrics,
        &[
            "task_relevance_score",
            "drift_score",
            "redundancy_score",
            "stale_content_ratio",
        ],
    )?;
    require_number(metrics, "task_relevance_score")?;
    require_number(metrics, "drift_score")?;
    require_number(metrics, "redundancy_score")?;
    require_number(metrics, "stale_content_ratio")?;
    require_number(map, "context_size_tokens")?;
    Ok(())
}

fn validate_data_quality_degradation_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "metric_name",
            "current_value",
            "threshold",
            "slo_target",
        ],
    )?;

    require_fixed_string(map, "type", "data_quality_degradation")?;
    match require_key(map, "metric_name")? {
        Value::String(value) => match value.as_str() {
            "mrr"
            | "recall_at_10"
            | "ndcg_at_5"
            | "validation_pass_rate"
            | "metadata_completeness"
            | "p95_latency" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field metric_name must be one of mrr|recall_at_10|ndcg_at_5|validation_pass_rate|metadata_completeness|p95_latency".to_string(),
                ))
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field metric_name must be a string".to_string(),
            ))
        }
    }
    require_number(map, "current_value")?;
    require_number(map, "threshold")?;
    require_number(map, "slo_target")?;
    Ok(())
}

fn validate_data_reembedding_triggered_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "model_id",
            "model_version",
            "affected_silver_records",
        ],
    )?;

    require_fixed_string(map, "type", "data_reembedding_triggered")?;
    require_string(map, "model_id")?;
    require_string(map, "model_version")?;
    require_number(map, "affected_silver_records")?;
    Ok(())
}

fn validate_data_relationship_extracted_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &["type", "relationship_type", "source_id", "target_id"],
        &["confidence"],
    )?;

    require_fixed_string(map, "type", "data_relationship_extracted")?;
    require_string(map, "relationship_type")?;
    match require_key(map, "source_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field source_id must be a safe id".to_string(),
            ));
        }
    }
    match require_key(map, "target_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field target_id must be a safe id".to_string(),
            ));
        }
    }
    if map.contains_key("confidence") {
        require_number(map, "confidence")?;
    }
    Ok(())
}

fn validate_data_golden_query_failed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "query_hash",
            "expected_ids",
            "retrieved_ids",
            "expected_mrr",
            "actual_mrr",
            "regression_from_baseline",
        ],
    )?;

    require_fixed_string(map, "type", "data_golden_query_failed")?;
    require_sha256_hex(map, "query_hash")?;
    require_string_array_allow_empty(map, "expected_ids")?;
    require_string_array_allow_empty(map, "retrieved_ids")?;
    require_number(map, "expected_mrr")?;
    require_number(map, "actual_mrr")?;
    require_bool(map, "regression_from_baseline")?;
    Ok(())
}

// =============================================================================
// FR-EVT-LOOM-* (Loom Surface) payload validators [§11.5.12]
// =============================================================================

fn require_safe_id_string(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::String(value) if is_safe_id(value, 128) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a safe id"
        ))),
    }
}

fn require_limited_choice(
    map: &Map<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::String(value) if allowed.iter().any(|v| *v == value) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be one of: {}",
            allowed.join("|")
        ))),
    }
}

fn require_sha256_hex_or_null(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::Null => Ok(()),
        Value::String(_) => require_sha256_hex(map, key),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a sha256 hex string or null"
        ))),
    }
}

/// Legacy creates already include a workspace. Any account field requires the full
/// scope bound to this event's single workspace and authenticated principal.
fn loom_block_payload<'a>(
    event: &'a FlightRecorderEvent,
    required: &[&str],
    optional: &[&str],
) -> Result<&'a Map<String, Value>, RecorderError> {
    const IDS: [&str; 4] = [
        "owner_account_id",
        "actor_principal_id",
        "authenticated_session_id",
        "access_space_id",
    ];
    let map = payload_object(&event.payload)?;
    if !IDS.iter().any(|key| map.contains_key(*key)) {
        require_allowed_keys(map, required, optional)?;
        return Ok(map);
    }

    let mut scoped = required.to_vec();
    scoped.extend(IDS);
    if !required.contains(&"workspace_id") {
        scoped.push("workspace_id");
    }
    require_allowed_keys(map, &scoped, optional)?;
    for key in IDS {
        let valid = map[key].as_str().is_some_and(|raw| {
            Uuid::parse_str(raw).is_ok_and(|id| !id.is_nil() && id.to_string() == raw)
        });
        if !valid {
            return Err(RecorderError::InvalidEvent(format!(
                "invalid Loom scope field {key}"
            )));
        }
    }
    require_safe_id_string(map, "workspace_id")?;
    let workspace_matches = matches!(event.wsids.as_slice(), [ws]
        if ws.trim() == ws.as_str() && map["workspace_id"].as_str() == Some(ws.as_str()));
    if !workspace_matches || map["actor_principal_id"].as_str() != Some(event.actor_id.as_str()) {
        return Err(RecorderError::InvalidEvent(
            "Loom scope does not match the event envelope".to_owned(),
        ));
    }
    Ok(map)
}

fn validate_loom_block_created_payload(event: &FlightRecorderEvent) -> Result<(), RecorderError> {
    let map = loom_block_payload(
        event,
        &[
            "type",
            "block_id",
            "workspace_id",
            "content_type",
            "asset_id",
            "content_hash",
        ],
        &[],
    )?;

    require_fixed_string(map, "type", "loom_block_created")?;
    require_safe_id_string(map, "block_id")?;
    require_safe_id_string(map, "workspace_id")?;
    require_string(map, "content_type")?;

    match require_key(map, "asset_id")? {
        Value::Null => {}
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field asset_id must be a safe id string or null".to_string(),
            ));
        }
    }
    require_sha256_hex_or_null(map, "content_hash")?;
    Ok(())
}

fn validate_loom_block_updated_payload(event: &FlightRecorderEvent) -> Result<(), RecorderError> {
    // MT-258 properties-panel tag editing adds optional `tags_added`/`tags_removed`
    // arrays carrying the TagHub block ids mutated by the patch. They are
    // optional so pin/title/favorite patches keep emitting the minimal payload,
    // and array-allow-empty so a tag-only patch records both arrays even when one
    // side is empty.
    let map = loom_block_payload(
        event,
        &["type", "block_id", "fields_changed", "updated_by"],
        &["tags_added", "tags_removed"],
    )?;
    require_fixed_string(map, "type", "loom_block_updated")?;
    require_safe_id_string(map, "block_id")?;
    require_string_array_allow_empty(map, "fields_changed")?;
    require_limited_choice(map, "updated_by", &["user", "ai"])?;
    if map.contains_key("tags_added") {
        require_string_array_allow_empty(map, "tags_added")?;
    }
    if map.contains_key("tags_removed") {
        require_string_array_allow_empty(map, "tags_removed")?;
    }
    Ok(())
}

fn validate_loom_block_deleted_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "block_id",
            "workspace_id",
            "content_type",
            "had_asset",
        ],
    )?;
    require_fixed_string(map, "type", "loom_block_deleted")?;
    require_safe_id_string(map, "block_id")?;
    require_safe_id_string(map, "workspace_id")?;
    require_string(map, "content_type")?;
    require_bool(map, "had_asset")?;
    Ok(())
}

fn validate_loom_edge_created_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "edge_id",
            "source_block_id",
            "target_block_id",
            "edge_type",
            "created_by",
        ],
    )?;
    require_fixed_string(map, "type", "loom_edge_created")?;
    require_safe_id_string(map, "edge_id")?;
    require_safe_id_string(map, "source_block_id")?;
    require_safe_id_string(map, "target_block_id")?;
    require_limited_choice(
        map,
        "edge_type",
        &["mention", "tag", "sub_tag", "parent", "ai_suggested"],
    )?;
    require_limited_choice(map, "created_by", &["user", "ai"])?;
    Ok(())
}

fn validate_loom_edge_deleted_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(map, &["type", "edge_id", "edge_type", "deleted_by"])?;
    require_fixed_string(map, "type", "loom_edge_deleted")?;
    require_safe_id_string(map, "edge_id")?;
    require_limited_choice(
        map,
        "edge_type",
        &["mention", "tag", "sub_tag", "parent", "ai_suggested"],
    )?;
    require_limited_choice(map, "deleted_by", &["user", "ai"])?;
    Ok(())
}

fn validate_loom_dedup_hit_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "workspace_id",
            "content_hash",
            "existing_block_id",
            "attempted_filename",
        ],
    )?;
    require_fixed_string(map, "type", "loom_dedup_hit")?;
    require_safe_id_string(map, "workspace_id")?;
    require_sha256_hex(map, "content_hash")?;
    require_safe_id_string(map, "existing_block_id")?;
    require_string(map, "attempted_filename")?;
    Ok(())
}

fn validate_loom_preview_generated_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "block_id",
            "asset_id",
            "preview_tier",
            "format",
            "duration_ms",
        ],
    )?;
    require_fixed_string(map, "type", "loom_preview_generated")?;
    require_safe_id_string(map, "block_id")?;
    require_safe_id_string(map, "asset_id")?;
    match require_key(map, "preview_tier")? {
        Value::Number(num) if num.as_i64().is_some_and(|v| matches!(v, 0 | 1 | 2)) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field preview_tier must be 0|1|2".to_string(),
            ));
        }
    }
    require_string(map, "format")?;
    require_number(map, "duration_ms")?;
    Ok(())
}

fn validate_loom_ai_tag_suggested_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &["type", "block_id", "job_id", "suggested_tags", "model_id"],
    )?;
    require_fixed_string(map, "type", "loom_ai_tag_suggested")?;
    require_safe_id_string(map, "block_id")?;
    require_safe_id_string(map, "job_id")?;
    require_string_array_allow_empty(map, "suggested_tags")?;
    require_string(map, "model_id")?;
    Ok(())
}

fn validate_loom_ai_tag_accepted_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "block_id",
            "edge_id",
            "tag_name",
            "was_ai_suggested",
        ],
    )?;
    require_fixed_string(map, "type", "loom_ai_tag_accepted")?;
    require_safe_id_string(map, "block_id")?;
    require_safe_id_string(map, "edge_id")?;
    require_string(map, "tag_name")?;
    require_bool(map, "was_ai_suggested")?;
    Ok(())
}

fn validate_loom_ai_tag_rejected_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(map, &["type", "block_id", "tag_name", "was_ai_suggested"])?;
    require_fixed_string(map, "type", "loom_ai_tag_rejected")?;
    require_safe_id_string(map, "block_id")?;
    require_string(map, "tag_name")?;
    require_bool(map, "was_ai_suggested")?;
    Ok(())
}

fn validate_loom_view_queried_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "workspace_id",
            "view_type",
            "filter_count",
            "result_count",
            "duration_ms",
        ],
    )?;
    require_fixed_string(map, "type", "loom_view_queried")?;
    require_safe_id_string(map, "workspace_id")?;
    require_limited_choice(
        map,
        "view_type",
        &["all", "unlinked", "sorted", "pins", "favorites"],
    )?;
    require_number(map, "filter_count")?;
    require_number(map, "result_count")?;
    require_number(map, "duration_ms")?;
    Ok(())
}

fn validate_loom_search_executed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "workspace_id",
            "query_length",
            "tier_used",
            "result_count",
            "duration_ms",
        ],
    )?;
    require_fixed_string(map, "type", "loom_search_executed")?;
    require_safe_id_string(map, "workspace_id")?;
    require_number(map, "query_length")?;
    match require_key(map, "tier_used")? {
        Value::Number(num) if num.as_i64().is_some_and(|v| matches!(v, 1 | 2 | 3)) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field tier_used must be 1|2|3".to_string(),
            ));
        }
    }
    require_number(map, "result_count")?;
    require_number(map, "duration_ms")?;
    Ok(())
}

/// MT-190: a wiki/topic-page projection compile or regenerate.
fn validate_loom_projection_rebuilt_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "workspace_id",
            "projection_id",
            "operation",
            "source_block_count",
        ],
    )?;
    require_fixed_string(map, "type", "loom_projection_rebuilt")?;
    require_safe_id_string(map, "workspace_id")?;
    require_safe_id_string(map, "projection_id")?;
    require_limited_choice(map, "operation", &["compile", "regenerate"])?;
    require_number(map, "source_block_count")?;
    Ok(())
}

fn validate_loom_folder_mutated_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(map, &["type", "workspace_id", "folder_id", "operation"])?;
    require_fixed_string(map, "type", "loom_folder_mutated")?;
    require_safe_id_string(map, "workspace_id")?;
    require_string(map, "folder_id")?;
    require_limited_choice(
        map,
        "operation",
        &["create", "update", "delete", "add_member", "remove_member"],
    )?;
    // The durable receipt is the atomic KNOWLEDGE_LOOM_FOLDER_MUTATED EventLedger
    // row (aggregate_type='loom_folder', aggregate_id=folder_id) appended in the
    // same PostgreSQL transaction as the folder mutation; this Flight Recorder
    // event is the best-effort Tier-1 mirror only.
    Ok(())
}

fn validate_debug_bundle_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_string(map, "bundle_id")?;
    require_string(map, "scope")?;
    require_string(map, "redaction_mode")?;
    Ok(())
}

const RUNTIME_CHAT_SCHEMA_VERSION_V0_1: &str = "hsk.fr.runtime_chat@0.1";

fn validate_runtime_chat_role(map: &Map<String, Value>) -> Result<&str, RecorderError> {
    match require_key(map, "role")? {
        Value::String(value) if matches!(value.as_str(), "user" | "assistant") => {
            Ok(value.as_str())
        }
        _ => Err(RecorderError::InvalidEvent(
            "payload field role must be one of: user, assistant".to_string(),
        )),
    }
}

fn validate_runtime_chat_model_role(map: &Map<String, Value>) -> Result<(), RecorderError> {
    match require_key(map, "model_role")? {
        Value::String(value)
            if matches!(
                value.as_str(),
                "frontend" | "orchestrator" | "worker" | "validator"
            ) =>
        {
            Ok(())
        }
        _ => Err(RecorderError::InvalidEvent(
            "payload field model_role must be one of: frontend, orchestrator, worker, validator"
                .to_string(),
        )),
    }
}

fn validate_runtime_chat_message_appended_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "schema_version",
            "event_id",
            "ts_utc",
            "session_id",
            "type",
            "message_id",
            "role",
            "body_sha256",
        ],
        &[
            "job_id",
            "work_packet_id",
            "spec_id",
            "wsid",
            "model_role",
            "ans001_sha256",
            "owner_account_id",
            "actor_principal_id",
            "authenticated_session_id",
            "access_space_id",
            "workspace_id",
        ],
    )?;

    require_fixed_string(map, "schema_version", RUNTIME_CHAT_SCHEMA_VERSION_V0_1)?;
    require_fixed_string(map, "event_id", "FR-EVT-RUNTIME-CHAT-101")?;
    require_rfc3339(map, "ts_utc")?;
    require_uuid_string_non_nil(map, "session_id")?;
    require_fixed_string(map, "type", "runtime_chat_message_appended")?;

    require_uuid_string_non_nil(map, "message_id")?;
    let role = validate_runtime_chat_role(map)?;
    if role == "assistant" {
        validate_runtime_chat_model_role(map)?;
    }
    require_sha256_hex(map, "body_sha256")?;
    if map.contains_key("ans001_sha256") {
        require_sha256_hex(map, "ans001_sha256")?;
    }

    for key in ["job_id", "work_packet_id", "spec_id", "wsid"] {
        if map.contains_key(key) {
            require_string(map, key)?;
        }
    }

    Ok(())
}

fn validate_runtime_chat_ans001_validation_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "schema_version",
            "event_id",
            "ts_utc",
            "session_id",
            "type",
            "message_id",
            "role",
            "model_role",
            "ans001_compliant",
            "violation_clauses",
            "body_sha256",
            "ans001_sha256",
        ],
        &[
            "job_id",
            "work_packet_id",
            "spec_id",
            "wsid",
            "owner_account_id",
            "actor_principal_id",
            "authenticated_session_id",
            "access_space_id",
            "workspace_id",
        ],
    )?;

    require_fixed_string(map, "schema_version", RUNTIME_CHAT_SCHEMA_VERSION_V0_1)?;
    require_fixed_string(map, "event_id", "FR-EVT-RUNTIME-CHAT-102")?;
    require_rfc3339(map, "ts_utc")?;
    require_uuid_string_non_nil(map, "session_id")?;
    require_fixed_string(map, "type", "runtime_chat_ans001_validation")?;

    require_uuid_string_non_nil(map, "message_id")?;
    match validate_runtime_chat_role(map)? {
        "assistant" => {}
        other => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field role must be \"assistant\" for runtime_chat_ans001_validation (got {other})"
            )));
        }
    }
    validate_runtime_chat_model_role(map)?;
    require_bool(map, "ans001_compliant")?;
    require_string_array_allow_empty(map, "violation_clauses")?;
    require_sha256_hex(map, "body_sha256")?;
    require_sha256_hex(map, "ans001_sha256")?;

    for key in ["job_id", "work_packet_id", "spec_id", "wsid"] {
        if map.contains_key(key) {
            require_string(map, key)?;
        }
    }

    Ok(())
}

fn validate_runtime_chat_session_closed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &["schema_version", "event_id", "ts_utc", "session_id", "type"],
        &[
            "job_id",
            "work_packet_id",
            "spec_id",
            "wsid",
            "owner_account_id",
            "actor_principal_id",
            "authenticated_session_id",
            "access_space_id",
            "workspace_id",
        ],
    )?;

    require_fixed_string(map, "schema_version", RUNTIME_CHAT_SCHEMA_VERSION_V0_1)?;
    require_fixed_string(map, "event_id", "FR-EVT-RUNTIME-CHAT-103")?;
    require_rfc3339(map, "ts_utc")?;
    require_uuid_string_non_nil(map, "session_id")?;
    require_fixed_string(map, "type", "runtime_chat_session_closed")?;

    for key in ["job_id", "work_packet_id", "spec_id", "wsid"] {
        if map.contains_key(key) {
            require_string(map, key)?;
        }
    }

    Ok(())
}

// =============================================================================
// FR-EVT-MODEL-001..005 (Model Swap) payload validators [11.5.6]
// =============================================================================

fn validate_model_swap_role(map: &Map<String, Value>) -> Result<(), RecorderError> {
    match require_key(map, "role")? {
        Value::String(value)
            if matches!(
                value.as_str(),
                "frontend" | "orchestrator" | "worker" | "validator"
            ) =>
        {
            Ok(())
        }
        _ => Err(RecorderError::InvalidEvent(
            "payload field role must be one of: frontend, orchestrator, worker, validator"
                .to_string(),
        )),
    }
}

fn require_sha256_hex_lowercase(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    let value = match require_key(map, key)? {
        Value::String(value) if !value.trim().is_empty() => value.trim(),
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key} must be a non-empty string"
            )));
        }
    };

    if value.len() != 64
        || !value
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'a'..='f'))
    {
        return Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a 64-char lowercase hex sha256"
        )));
    }

    Ok(())
}

fn validate_model_swap_event_payload(
    payload: &Value,
    expected_type: &str,
) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "request_id",
            "current_model_id",
            "target_model_id",
            "role",
            "reason",
        ],
        &[
            "swap_strategy",
            "max_vram_mb",
            "max_ram_mb",
            "timeout_ms",
            "state_persist_refs",
            "state_hash",
            "context_compile_ref",
            "wp_id",
            "mt_id",
            "outcome",
            "error_summary",
        ],
    )?;

    require_fixed_string(map, "type", expected_type)?;

    match require_key(map, "request_id")? {
        Value::String(value) if is_safe_token(value, 256) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field request_id must be a bounded string token".to_string(),
            ));
        }
    }

    for key in ["current_model_id", "target_model_id"] {
        match require_key(map, key)? {
            Value::String(value) if is_safe_token(value, 256) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(format!(
                    "payload field {key} must be a bounded string token"
                )));
            }
        }
    }

    validate_model_swap_role(map)?;
    require_string(map, "reason")?;

    if map.contains_key("swap_strategy") {
        match require_key(map, "swap_strategy")? {
            Value::String(value)
                if matches!(
                    value.as_str(),
                    "unload_reload" | "keep_hot_swap" | "disk_offload"
                ) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field swap_strategy must be one of: unload_reload, keep_hot_swap, disk_offload"
                        .to_string(),
                ))
            }
        }
    }

    for key in ["max_vram_mb", "max_ram_mb", "timeout_ms"] {
        if map.contains_key(key) {
            require_number(map, key)?;
        }
    }

    if map.contains_key("state_persist_refs") {
        let refs = require_string_array(map, "state_persist_refs")?;
        for (idx, value) in refs.iter().enumerate() {
            if !is_safe_token(value, 512) {
                return Err(RecorderError::InvalidEvent(format!(
                    "payload field state_persist_refs[{idx}] must be a bounded string token"
                )));
            }
        }
    }
    if map.contains_key("state_hash") {
        require_sha256_hex_lowercase(map, "state_hash")?;
    }
    if map.contains_key("context_compile_ref") {
        match require_key(map, "context_compile_ref")? {
            Value::String(value) if is_safe_token(value, 512) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field context_compile_ref must be a bounded string token".to_string(),
                ));
            }
        }
    }

    for key in ["wp_id", "mt_id"] {
        if map.contains_key(key) {
            match require_key(map, key)? {
                Value::String(value) if is_safe_id(value, 128) => {}
                _ => {
                    return Err(RecorderError::InvalidEvent(format!(
                        "payload field {key} must be a safe id"
                    )));
                }
            }
        }
    }

    if map.contains_key("outcome") {
        match require_key(map, "outcome")? {
            Value::String(value)
                if matches!(
                    value.as_str(),
                    "success" | "failure" | "timeout" | "rollback"
                ) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field outcome must be one of: success, failure, timeout, rollback"
                        .to_string(),
                ));
            }
        }
    }
    if map.contains_key("error_summary") {
        require_string(map, "error_summary")?;
    }

    Ok(())
}

fn validate_governance_pack_export_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_string(map, "export_id")?;
    require_string(map, "created_at")?;

    match require_key(map, "actor")? {
        Value::String(value) => match value.as_str() {
            "HUMAN_DEV" | "AI_JOB" | "PLUGIN_TOOL" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field actor must be one of HUMAN_DEV|AI_JOB|PLUGIN_TOOL".to_string(),
                ));
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field actor must be a string".to_string(),
            ));
        }
    }

    require_string_or_null(map, "job_id")?;
    require_array(map, "source_entity_refs")?;
    require_array(map, "source_hashes")?;
    require_string(map, "export_format")?;
    require_bool(map, "redactions_applied")?;
    require_string(map, "policy_id")?;
    require_array(map, "output_artifact_handles")?;
    require_array(map, "materialized_paths")?;
    require_array(map, "warnings")?;
    require_array(map, "errors")?;

    // determinism_level must be a strict enum.
    match require_key(map, "determinism_level")? {
        Value::String(value) => {
            match value.as_str() {
                "bitwise" | "structural" | "best_effort" => {}
                _ => return Err(RecorderError::InvalidEvent(
                    "payload field determinism_level must be one of bitwise|structural|best_effort"
                        .to_string(),
                )),
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field determinism_level must be a string".to_string(),
            ));
        }
    }

    // exporter object (engine_id, engine_version, config_hash)
    let exporter = require_key(map, "exporter")?;
    let exporter = payload_object(exporter)?;
    require_string(exporter, "engine_id")?;
    require_string(exporter, "engine_version")?;
    require_sha256_hex(exporter, "config_hash")?;

    // export_target must match ExportTarget::LocalFile { path: PathBuf }
    let target = require_key(map, "export_target")?;
    let target = payload_object(target)?;
    require_fixed_string(target, "type", "local_file")?;
    require_string(target, "path")?;

    // source_entity_refs[] objects
    match require_key(map, "source_entity_refs")? {
        Value::Array(items) if !items.is_empty() => {
            for (idx, item) in items.iter().enumerate() {
                let obj = payload_object(item).map_err(|_| {
                    RecorderError::InvalidEvent(format!(
                        "payload field source_entity_refs[{idx}] must be an object"
                    ))
                })?;
                require_string(obj, "entity_id")?;
                require_string(obj, "entity_kind")?;
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field source_entity_refs must be a non-empty array".to_string(),
            ));
        }
    }

    // source_hashes[] must be sha256 hex strings.
    match require_key(map, "source_hashes")? {
        Value::Array(items) if !items.is_empty() => {
            for (idx, item) in items.iter().enumerate() {
                let value = match item {
                    Value::String(value) => value.trim(),
                    _ => {
                        return Err(RecorderError::InvalidEvent(format!(
                            "payload field source_hashes[{idx}] must be a string"
                        )));
                    }
                };
                if value.len() != 64 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(RecorderError::InvalidEvent(format!(
                        "payload field source_hashes[{idx}] must be a 64-char hex sha256"
                    )));
                }
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field source_hashes must be a non-empty array".to_string(),
            ));
        }
    }

    // output_artifact_handles[] must be non-empty and have (artifact_id, path).
    match require_key(map, "output_artifact_handles")? {
        Value::Array(items) if !items.is_empty() => {
            for (idx, item) in items.iter().enumerate() {
                let obj = payload_object(item).map_err(|_| {
                    RecorderError::InvalidEvent(format!(
                        "payload field output_artifact_handles[{idx}] must be an object"
                    ))
                })?;
                require_string(obj, "artifact_id")?;
                require_string(obj, "path")?;
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field output_artifact_handles must be a non-empty array".to_string(),
            ));
        }
    }

    // materialized_paths[] must be root-relative, normalized, and sorted.
    let mut last: Option<&str> = None;
    match require_key(map, "materialized_paths")? {
        Value::Array(items) if !items.is_empty() => {
            for (idx, item) in items.iter().enumerate() {
                let path = match item {
                    Value::String(value) if !value.trim().is_empty() => value.as_str(),
                    _ => {
                        return Err(RecorderError::InvalidEvent(format!(
                            "payload field materialized_paths[{idx}] must be a non-empty string"
                        )));
                    }
                };

                if path.contains('\\') {
                    return Err(RecorderError::InvalidEvent(format!(
                        "payload field materialized_paths[{idx}] must use '/' separators"
                    )));
                }
                if path.starts_with('/') || path.contains(':') {
                    return Err(RecorderError::InvalidEvent(format!(
                        "payload field materialized_paths[{idx}] must be root-relative"
                    )));
                }
                if path.split('/').any(|c| c == "..") {
                    return Err(RecorderError::InvalidEvent(format!(
                        "payload field materialized_paths[{idx}] must not contain '..'"
                    )));
                }
                if let Some(prev) = last {
                    if path < prev {
                        return Err(RecorderError::InvalidEvent(
                            "payload field materialized_paths must be sorted".to_string(),
                        ));
                    }
                }
                last = Some(path);
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field materialized_paths must be a non-empty array".to_string(),
            ));
        }
    }

    // display_projection_ref is optional (null or object).
    if let Some(value) = map.get("display_projection_ref") {
        if !value.is_null() && !value.is_object() {
            return Err(RecorderError::InvalidEvent(
                "payload field display_projection_ref must be an object or null".to_string(),
            ));
        }
    }

    Ok(())
}

fn validate_workflow_recovery_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_string(map, "workflow_run_id")?;
    require_string(map, "from_state")?;
    require_string(map, "to_state")?;
    require_string(map, "reason")?;
    require_string(map, "last_heartbeat_ts")?;
    require_number(map, "threshold_secs")?;
    Ok(())
}

fn validate_micro_task_event_base<'a>(
    payload: &'a Value,
    expected_event_type: &str,
    expected_event_name: &str,
) -> Result<&'a Map<String, Value>, RecorderError> {
    let map = payload_object(payload)?;
    require_fixed_string(map, "event_type", expected_event_type)?;
    require_fixed_string(map, "event_name", expected_event_name)?;
    require_string(map, "timestamp")?;
    require_string(map, "trace_id")?;
    require_string(map, "job_id")?;
    require_string(map, "workflow_run_id")?;
    let inner = require_key(map, "payload")?;
    payload_object(inner)
}

fn validate_micro_task_loop_started_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner =
        validate_micro_task_event_base(payload, "FR-EVT-MT-001", "micro_task_loop_started")?;
    require_string(inner, "wp_id")?;
    require_number(inner, "total_mts")?;
    require_array(inner, "mt_ids")?;
    require_array(inner, "execution_waves")?;
    let policy = require_key(inner, "execution_policy")?;
    if !policy.is_object() {
        return Err(RecorderError::InvalidEvent(
            "payload field execution_policy must be an object".to_string(),
        ));
    }
    Ok(())
}

fn validate_micro_task_iteration_started_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner =
        validate_micro_task_event_base(payload, "FR-EVT-MT-002", "micro_task_iteration_started")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    require_number(inner, "iteration")?;
    Ok(())
}

fn validate_micro_task_iteration_complete_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner =
        validate_micro_task_event_base(payload, "FR-EVT-MT-003", "micro_task_iteration_complete")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    require_number(inner, "iteration")?;

    let model = payload_object(require_key(inner, "model")?)?;
    require_string(model, "base")?;
    if let Some(value) = model.get("lora") {
        if !value.is_null() {
            require_string(model, "lora")?;
        }
    }
    if let Some(value) = model.get("lora_version") {
        if !value.is_null() {
            require_string(model, "lora_version")?;
        }
    }
    if let Some(value) = model.get("quantization") {
        if !value.is_null() {
            require_string(model, "quantization")?;
        }
    }
    require_number(model, "context_window")?;

    let execution = payload_object(require_key(inner, "execution")?)?;
    require_number(execution, "tokens_prompt")?;
    require_number(execution, "tokens_completion")?;
    require_number(execution, "duration_ms")?;
    require_number(execution, "escalation_level")?;

    let outcome = payload_object(require_key(inner, "outcome")?)?;
    require_bool(outcome, "claimed_complete")?;
    if let Some(value) = outcome.get("validation_passed") {
        if !value.is_boolean() && !value.is_null() {
            return Err(RecorderError::InvalidEvent(
                "payload field outcome.validation_passed must be a boolean or null".to_string(),
            ));
        }
    }
    match require_key(outcome, "status")? {
        Value::String(value) => match value.as_str() {
            "SUCCESS" | "RETRY" | "ESCALATE" | "BLOCKED" | "SKIPPED" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field outcome.status must be one of SUCCESS|RETRY|ESCALATE|BLOCKED|SKIPPED"
                        .to_string(),
                ))
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field outcome.status must be a string".to_string(),
            ))
        }
    }
    if let Some(value) = outcome.get("failure_category") {
        if !value.is_null() && !value.is_string() {
            return Err(RecorderError::InvalidEvent(
                "payload field outcome.failure_category must be a string or null".to_string(),
            ));
        }
    }
    if let Some(value) = outcome.get("error_summary") {
        if !value.is_null() && !value.is_string() {
            return Err(RecorderError::InvalidEvent(
                "payload field outcome.error_summary must be a string or null".to_string(),
            ));
        }
    }

    require_string(inner, "context_snapshot_id")?;
    if let Some(value) = inner.get("evidence_artifact_ref") {
        if !value.is_null() && !value.is_object() {
            return Err(RecorderError::InvalidEvent(
                "payload field evidence_artifact_ref must be an object or null".to_string(),
            ));
        }
    }

    Ok(())
}

fn validate_micro_task_complete_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(payload, "FR-EVT-MT-004", "micro_task_complete")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    Ok(())
}

fn validate_micro_task_escalated_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(payload, "FR-EVT-MT-005", "micro_task_escalated")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    require_string(inner, "from_model")?;
    if let Some(value) = inner.get("from_lora") {
        if !value.is_null() {
            require_string(inner, "from_lora")?;
        }
    }
    require_number(inner, "from_level")?;
    require_string(inner, "to_model")?;
    if let Some(value) = inner.get("to_lora") {
        if !value.is_null() {
            require_string(inner, "to_lora")?;
        }
    }
    require_number(inner, "to_level")?;
    require_string(inner, "reason")?;
    require_string(inner, "failure_category")?;
    require_number(inner, "iterations_at_previous_level")?;
    let record_ref = require_key(inner, "escalation_record_ref")?;
    if !record_ref.is_object() {
        return Err(RecorderError::InvalidEvent(
            "payload field escalation_record_ref must be an object".to_string(),
        ));
    }
    Ok(())
}

fn validate_micro_task_hard_gate_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(payload, "FR-EVT-MT-006", "micro_task_hard_gate")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "reason")?;
    Ok(())
}

fn validate_micro_task_pause_requested_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner =
        validate_micro_task_event_base(payload, "FR-EVT-MT-007", "micro_task_pause_requested")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    Ok(())
}

fn validate_micro_task_resumed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(payload, "FR-EVT-MT-008", "micro_task_resumed")?;
    require_string(inner, "wp_id")?;
    Ok(())
}

fn validate_micro_task_loop_completed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner =
        validate_micro_task_event_base(payload, "FR-EVT-MT-009", "micro_task_loop_completed")?;
    require_string(inner, "wp_id")?;
    Ok(())
}

fn validate_micro_task_loop_failed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(payload, "FR-EVT-MT-010", "micro_task_loop_failed")?;
    require_string(inner, "wp_id")?;
    Ok(())
}

fn validate_micro_task_loop_cancelled_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner =
        validate_micro_task_event_base(payload, "FR-EVT-MT-011", "micro_task_loop_cancelled")?;
    require_string(inner, "wp_id")?;
    Ok(())
}

fn validate_micro_task_validation_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(payload, "FR-EVT-MT-012", "micro_task_validation")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    require_number(inner, "iteration")?;
    require_bool(inner, "passed")?;
    Ok(())
}

fn validate_micro_task_lora_selection_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner =
        validate_micro_task_event_base(payload, "FR-EVT-MT-013", "micro_task_lora_selection")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    require_number(inner, "iteration")?;
    require_string(inner, "model_id")?;
    Ok(())
}

fn validate_micro_task_drop_back_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(payload, "FR-EVT-MT-014", "micro_task_drop_back")?;
    require_string(inner, "wp_id")?;
    require_number(inner, "from_level")?;
    require_number(inner, "to_level")?;
    Ok(())
}

fn validate_micro_task_distillation_candidate_payload(
    payload: &Value,
) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(
        payload,
        "FR-EVT-MT-015",
        "micro_task_distillation_candidate",
    )?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    let candidate_ref = require_key(inner, "candidate_ref")?;
    if !candidate_ref.is_object() {
        return Err(RecorderError::InvalidEvent(
            "payload field candidate_ref must be an object".to_string(),
        ));
    }
    Ok(())
}

fn validate_micro_task_skipped_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(payload, "FR-EVT-MT-016", "micro_task_skipped")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    Ok(())
}

fn validate_micro_task_blocked_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_micro_task_event_base(payload, "FR-EVT-MT-017", "micro_task_blocked")?;
    require_string(inner, "wp_id")?;
    require_string(inner, "mt_id")?;
    require_string(inner, "reason")?;
    Ok(())
}

fn validate_locus_event_base<'a>(
    payload: &'a Value,
    expected_event_id: &str,
    expected_event_name: &str,
) -> Result<&'a Map<String, Value>, RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &["event_id", "event_name", "timestamp", "trace_id", "payload"],
        &["job_id", "workflow_run_id", "protocol_id"],
    )?;
    require_fixed_string(map, "event_id", expected_event_id)?;
    require_fixed_string(map, "event_name", expected_event_name)?;
    require_rfc3339(map, "timestamp")?;
    require_uuid_string_non_nil(map, "trace_id")?;
    if map.contains_key("job_id") {
        require_string(map, "job_id")?;
    }
    if map.contains_key("workflow_run_id") {
        require_uuid_string_non_nil(map, "workflow_run_id")?;
    }
    if map.contains_key("protocol_id") {
        require_string(map, "protocol_id")?;
    }
    let inner = require_key(map, "payload")?;
    payload_object(inner)
}

fn validate_locus_wp_id(value: &Value) -> Result<(), RecorderError> {
    match value {
        Value::String(value) if value.starts_with("WP-") && is_safe_id(value, 128) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(
            "payload field wp_id must be a valid WP id".to_string(),
        )),
    }
}

fn validate_locus_mt_id(value: &Value) -> Result<(), RecorderError> {
    match value {
        Value::String(value) if is_safe_id(value, 128) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(
            "payload field mt_id must be a valid MT id".to_string(),
        )),
    }
}

fn validate_locus_work_packet_created_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-WP-001", "work_packet_created")?;
    require_allowed_keys(
        inner,
        &["wp_id", "version"],
        &["status", "task_board_status", "title"],
    )?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    require_number(inner, "version")?;
    if inner.contains_key("status") {
        require_string(inner, "status")?;
    }
    if inner.contains_key("task_board_status") {
        require_string(inner, "task_board_status")?;
    }
    if inner.contains_key("title") {
        require_string(inner, "title")?;
    }
    Ok(())
}

fn validate_locus_work_packet_updated_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-WP-002", "work_packet_updated")?;
    require_allowed_keys(
        inner,
        &["wp_id", "updated_fields"],
        &["version", "updated_at", "source"],
    )?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    match require_key(inner, "updated_fields")? {
        Value::Array(values) => {
            for value in values {
                match value {
                    Value::String(s) if !s.trim().is_empty() => {}
                    _ => {
                        return Err(RecorderError::InvalidEvent(
                            "payload field updated_fields must be an array of strings".to_string(),
                        ));
                    }
                }
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field updated_fields must be an array".to_string(),
            ));
        }
    }
    if inner.contains_key("version") {
        require_number(inner, "version")?;
    }
    if inner.contains_key("updated_at") {
        require_rfc3339(inner, "updated_at")?;
    }
    if inner.contains_key("source") {
        require_string(inner, "source")?;
    }
    Ok(())
}

fn validate_locus_work_packet_gated_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-WP-003", "work_packet_gated")?;
    require_allowed_keys(inner, &["wp_id", "gate", "gate_status"], &["notes"])?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    match require_key(inner, "gate")? {
        Value::String(value) => match value.as_str() {
            "pre_work" | "post_work" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field gate must be one of pre_work|post_work".to_string(),
                ));
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field gate must be a string".to_string(),
            ));
        }
    }
    match require_key(inner, "gate_status")? {
        Value::String(value) => match value.as_str() {
            "pending" | "pass" | "fail" | "skip" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field gate_status must be one of pending|pass|fail|skip".to_string(),
                ));
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field gate_status must be a string".to_string(),
            ));
        }
    }
    if inner.contains_key("notes") {
        require_string(inner, "notes")?;
    }
    Ok(())
}

fn validate_locus_work_packet_completed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-WP-004", "work_packet_completed")?;
    require_allowed_keys(inner, &["wp_id"], &["status"])?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    if inner.contains_key("status") {
        require_string(inner, "status")?;
    }
    Ok(())
}

fn validate_locus_work_packet_deleted_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-WP-005", "work_packet_deleted")?;
    require_allowed_keys(inner, &["wp_id"], &["status"])?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    if inner.contains_key("status") {
        require_string(inner, "status")?;
    }
    Ok(())
}

fn validate_locus_micro_tasks_registered_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-MT-001", "micro_tasks_registered")?;
    require_allowed_keys(inner, &["wp_id", "mt_ids"], &["count"])?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    match require_key(inner, "mt_ids")? {
        Value::Array(values) => {
            for value in values {
                validate_locus_mt_id(value)?;
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field mt_ids must be an array".to_string(),
            ));
        }
    }
    if inner.contains_key("count") {
        require_number(inner, "count")?;
    }
    Ok(())
}

fn validate_locus_mt_iteration_completed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-MT-002", "mt_iteration_completed")?;
    require_allowed_keys(
        inner,
        &[
            "wp_id",
            "mt_id",
            "iteration",
            "model_id",
            "escalation_level",
            "tokens_prompt",
            "tokens_completion",
            "outcome",
            "duration_ms",
            "output_artifact_ref",
        ],
        &[
            "lora_id",
            "validation_passed",
            "validation_artifact_ref",
            "error_summary",
            "failure_category",
        ],
    )?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    validate_locus_mt_id(require_key(inner, "mt_id")?)?;
    require_number(inner, "iteration")?;
    require_string(inner, "model_id")?;
    if inner.contains_key("lora_id") {
        require_string(inner, "lora_id")?;
    }
    require_number(inner, "escalation_level")?;
    require_number(inner, "tokens_prompt")?;
    require_number(inner, "tokens_completion")?;
    match require_key(inner, "outcome")? {
        Value::String(value) => {
            match value.as_str() {
                "SUCCESS" | "RETRY" | "ESCALATE" | "BLOCKED" | "SKIPPED" => {}
                _ => return Err(RecorderError::InvalidEvent(
                    "payload field outcome must be one of SUCCESS|RETRY|ESCALATE|BLOCKED|SKIPPED"
                        .to_string(),
                )),
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field outcome must be a string".to_string(),
            ));
        }
    }
    if inner.contains_key("validation_passed") {
        require_bool(inner, "validation_passed")?;
    }
    require_number(inner, "duration_ms")?;
    let output = require_key(inner, "output_artifact_ref")?;
    if !output.is_object() {
        return Err(RecorderError::InvalidEvent(
            "payload field output_artifact_ref must be an object".to_string(),
        ));
    }
    if inner.contains_key("validation_artifact_ref") {
        let value = require_key(inner, "validation_artifact_ref")?;
        if !value.is_object() && !value.is_null() {
            return Err(RecorderError::InvalidEvent(
                "payload field validation_artifact_ref must be an object or null".to_string(),
            ));
        }
    }
    if inner.contains_key("error_summary") {
        require_string(inner, "error_summary")?;
    }
    if inner.contains_key("failure_category") {
        require_string(inner, "failure_category")?;
    }
    Ok(())
}

fn validate_locus_mt_started_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-MT-003", "mt_started")?;
    require_allowed_keys(
        inner,
        &["wp_id", "mt_id"],
        &["model_id", "lora_id", "escalation_level"],
    )?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    validate_locus_mt_id(require_key(inner, "mt_id")?)?;
    if inner.contains_key("model_id") {
        require_string(inner, "model_id")?;
    }
    if inner.contains_key("lora_id") {
        require_string(inner, "lora_id")?;
    }
    if inner.contains_key("escalation_level") {
        require_number(inner, "escalation_level")?;
    }
    Ok(())
}

fn validate_locus_mt_completed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-MT-004", "mt_completed")?;
    require_allowed_keys(inner, &["wp_id", "mt_id"], &["final_iteration"])?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    validate_locus_mt_id(require_key(inner, "mt_id")?)?;
    if inner.contains_key("final_iteration") {
        require_number(inner, "final_iteration")?;
    }
    Ok(())
}

fn validate_locus_mt_escalated_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-MT-005", "mt_escalated")?;
    require_allowed_keys(
        inner,
        &["wp_id", "mt_id", "from_model", "to_model"],
        &["from_lora", "to_lora", "from_level", "to_level", "reason"],
    )?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    validate_locus_mt_id(require_key(inner, "mt_id")?)?;
    require_string(inner, "from_model")?;
    require_string(inner, "to_model")?;
    if inner.contains_key("from_lora") {
        require_string(inner, "from_lora")?;
    }
    if inner.contains_key("to_lora") {
        require_string(inner, "to_lora")?;
    }
    if inner.contains_key("from_level") {
        require_number(inner, "from_level")?;
    }
    if inner.contains_key("to_level") {
        require_number(inner, "to_level")?;
    }
    if inner.contains_key("reason") {
        require_string(inner, "reason")?;
    }
    Ok(())
}

fn validate_locus_mt_failed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-MT-006", "mt_failed")?;
    require_allowed_keys(
        inner,
        &["wp_id", "mt_id", "failure_category", "error_summary"],
        &[],
    )?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    validate_locus_mt_id(require_key(inner, "mt_id")?)?;
    require_string(inner, "failure_category")?;
    require_string(inner, "error_summary")?;
    Ok(())
}

fn validate_locus_dependency_added_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-DEP-001", "dependency_added")?;
    require_allowed_keys(
        inner,
        &["dependency_id", "from_wp_id", "to_wp_id", "type"],
        &[],
    )?;
    match require_key(inner, "dependency_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field dependency_id must be a safe id".to_string(),
            ));
        }
    }
    validate_locus_wp_id(require_key(inner, "from_wp_id")?)?;
    validate_locus_wp_id(require_key(inner, "to_wp_id")?)?;
    match require_key(inner, "type")? {
        Value::String(value) => match value.as_str() {
            "blocks" | "blocked_by" | "related" | "parent-child" | "discovered-from"
            | "duplicate-of" | "depends-on" | "implements" | "tests" | "documents" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field type must be a valid dependency type".to_string(),
                ));
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field type must be a string".to_string(),
            ));
        }
    }
    Ok(())
}

fn validate_locus_dependency_removed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-DEP-002", "dependency_removed")?;
    require_allowed_keys(inner, &["dependency_id"], &[])?;
    match require_key(inner, "dependency_id")? {
        Value::String(value) if is_safe_id(value, 128) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(
            "payload field dependency_id must be a safe id".to_string(),
        )),
    }
}

fn validate_locus_task_board_status(value: &Value) -> Result<(), RecorderError> {
    match value {
        Value::String(value) => match value.as_str() {
            "STUB" | "READY" | "IN_PROGRESS" | "BLOCKED" | "GATED" | "DONE" | "CANCELLED" => Ok(()),
            _ => Err(RecorderError::InvalidEvent(
                "payload field task_board_status must be a valid TaskBoardStatus".to_string(),
            )),
        },
        _ => Err(RecorderError::InvalidEvent(
            "payload field task_board_status must be a string".to_string(),
        )),
    }
}

fn validate_locus_task_board_entry_added_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-TB-001", "task_board_entry_added")?;
    require_allowed_keys(inner, &["wp_id", "task_board_status", "token"], &[])?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    validate_locus_task_board_status(require_key(inner, "task_board_status")?)?;
    require_string(inner, "token")?;
    Ok(())
}

fn validate_locus_task_board_synced_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-TB-002", "task_board_synced")?;
    require_allowed_keys(
        inner,
        &[
            "dry_run",
            "applied_updates",
            "unknown_wp_ids",
            "task_board_written",
            "entries_added",
            "entries_removed",
            "status_changes",
        ],
        &[],
    )?;
    require_bool(inner, "dry_run")?;
    require_number(inner, "applied_updates")?;
    match require_key(inner, "unknown_wp_ids")? {
        Value::Array(values) => {
            for value in values {
                validate_locus_wp_id(value)?;
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field unknown_wp_ids must be an array".to_string(),
            ));
        }
    }
    require_bool(inner, "task_board_written")?;
    require_number(inner, "entries_added")?;
    require_number(inner, "entries_removed")?;
    require_number(inner, "status_changes")?;
    Ok(())
}

fn validate_locus_task_board_status_changed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-TB-003", "task_board_status_changed")?;
    require_allowed_keys(inner, &["wp_id", "from_status", "to_status", "token"], &[])?;
    validate_locus_wp_id(require_key(inner, "wp_id")?)?;
    validate_locus_task_board_status(require_key(inner, "from_status")?)?;
    validate_locus_task_board_status(require_key(inner, "to_status")?)?;
    require_string(inner, "token")?;
    Ok(())
}

fn validate_locus_sync_started_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-SYNC-001", "sync_started")?;
    require_allowed_keys(inner, &["sync_target"], &["dry_run"])?;
    require_string(inner, "sync_target")?;
    if inner.contains_key("dry_run") {
        require_bool(inner, "dry_run")?;
    }
    Ok(())
}

fn validate_locus_sync_completed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-SYNC-002", "sync_completed")?;
    require_allowed_keys(inner, &["sync_target"], &["duration_ms"])?;
    require_string(inner, "sync_target")?;
    if inner.contains_key("duration_ms") {
        require_number(inner, "duration_ms")?;
    }
    Ok(())
}

fn validate_locus_sync_failed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-SYNC-003", "sync_failed")?;
    require_allowed_keys(inner, &["sync_target", "error"], &[])?;
    require_string(inner, "sync_target")?;
    require_string(inner, "error")?;
    Ok(())
}

fn validate_locus_work_query_executed_payload(payload: &Value) -> Result<(), RecorderError> {
    let inner = validate_locus_event_base(payload, "FR-EVT-QUERY-001", "work_query_executed")?;
    require_allowed_keys(inner, &["query_op", "result_count"], &["filters", "limit"])?;
    require_string(inner, "query_op")?;
    require_number(inner, "result_count")?;
    if inner.contains_key("filters") {
        let value = require_key(inner, "filters")?;
        if !value.is_object() && !value.is_null() {
            return Err(RecorderError::InvalidEvent(
                "payload field filters must be an object or null".to_string(),
            ));
        }
    }
    if inner.contains_key("limit") {
        require_number(inner, "limit")?;
    }
    Ok(())
}

fn require_safe_token_string(
    map: &Map<String, Value>,
    key: &str,
    max_len: usize,
) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::String(value) if is_safe_token(value, max_len) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a safe token string"
        ))),
    }
}

fn validate_artifact_handle_value(value: &Value, key: &str) -> Result<(), RecorderError> {
    let obj = value.as_object().ok_or_else(|| {
        RecorderError::InvalidEvent(format!("payload field {key} must be an object"))
    })?;
    require_allowed_keys(obj, &["artifact_id", "path"], &[])?;
    let artifact_id = match require_key(obj, "artifact_id")? {
        Value::String(value) => value,
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key}.artifact_id must be a string"
            )));
        }
    };
    let parsed = Uuid::parse_str(artifact_id).map_err(|_| {
        RecorderError::InvalidEvent(format!(
            "payload field {key}.artifact_id must be a non-nil UUID"
        ))
    })?;
    if parsed.is_nil() {
        return Err(RecorderError::InvalidEvent(format!(
            "payload field {key}.artifact_id must be a non-nil UUID"
        )));
    }
    let path = match require_key(obj, "path")? {
        Value::String(value) => value,
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key}.path must be a string"
            )));
        }
    };
    if path.trim().is_empty() || !is_safe_token(path, 512) {
        return Err(RecorderError::InvalidEvent(format!(
            "payload field {key}.path must be a safe token string"
        )));
    }
    Ok(())
}

fn require_content_addressed_artifact_handle(
    map: &Map<String, Value>,
    key: &str,
) -> Result<(), RecorderError> {
    let value = require_key(map, key)?.as_str().ok_or_else(|| {
        RecorderError::InvalidEvent(format!(
            "payload field {key} must be an artifact://sha256 handle"
        ))
    })?;
    let digest = value.strip_prefix("artifact://sha256/").ok_or_else(|| {
        RecorderError::InvalidEvent(format!("payload field {key} must use artifact://sha256/"))
    })?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must carry a lowercase SHA-256 digest"
        )));
    }
    Ok(())
}

fn require_entity_ref_array(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    let refs = match require_key(map, key)? {
        Value::Array(refs) => refs,
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key} must be an array of EntityRef objects"
            )))
        }
    };
    for (index, value) in refs.iter().enumerate() {
        let entity_ref = value.as_object().ok_or_else(|| {
            RecorderError::InvalidEvent(format!(
                "payload field {key}[{index}] must be an EntityRef object"
            ))
        })?;
        require_allowed_keys(
            entity_ref,
            &["artefact_type", "artefact_id", "selector"],
            &[],
        )?;
        require_safe_token_string(entity_ref, "artefact_type", 128)?;
        require_safe_token_string(entity_ref, "selector", 512)?;
        let artefact_id = match require_key(entity_ref, "artefact_id")? {
            Value::String(value) => value,
            _ => {
                return Err(RecorderError::InvalidEvent(format!(
                    "payload field {key}[{index}].artefact_id must be a UUID string"
                )))
            }
        };
        let parsed = Uuid::parse_str(artefact_id).map_err(|_| {
            RecorderError::InvalidEvent(format!(
                "payload field {key}[{index}].artefact_id must be a non-nil UUID"
            ))
        })?;
        if parsed.is_nil() {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key}[{index}].artefact_id must be a non-nil UUID"
            )));
        }
    }
    Ok(())
}

fn validate_memory_write_proposed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "event_code",
            "proposal_id",
            "proposal_hash",
            "artifact_ref",
            "scope_refs",
            "op_count",
            "requires_review_count",
        ],
        &[],
    )?;

    require_fixed_string(map, "type", "memory_write_proposed")?;
    require_fixed_string(map, "event_code", "FR-EVT-MEM-001")?;
    // MT-118: align `proposal_id` with the REST of its own event family rather than keeping a
    // stricter rule only here. `FR-EVT-MEM-002` (:4228) and `FR-EVT-MEM-003` (:4270) already
    // accept `require_safe_token_string(.., "proposal_id", 256)` for the SAME logical field, so
    // before this change a proposal could be REVIEWED with a non-UUID id but could never be
    // PROPOSED with one - the family contradicted itself, and that contradiction is what made a
    // pre-hardening row's retry unrecoverable: the heal rebuilt a correct canonical artifact and
    // then this validator rejected the event anyway.
    //
    // This is ALIGNMENT, not a relaxation of the real guarantee:
    //   * `is_safe_token` (:4903) still enforces non-empty, <=256 bytes, and an ASCII charset of
    //     alphanumerics plus `-_:./` - no whitespace, quotes, or control characters.
    //   * UUID discipline for NEWLY MINTED proposals is enforced UPSTREAM, in
    //     `build_memory_proposal_flight_recorder_event` (storage/fems_memory.rs), which rejects a
    //     non-UUID `proposal_id` on every path except a pre-existing row whose artifact had to be
    //     healed from durable columns. That upstream rule is pinned by the permanent tripwire
    //     `non_uuid_proposal_id_is_admitted_only_on_the_legacy_heal_path`.
    //   * The event's own identity does not depend on this field: both `event_id` and the
    //     aggregate id are `stable_uuid(..)` derivations, so a non-UUID payload id cannot produce
    //     a non-UUID durable key.
    require_safe_token_string(map, "proposal_id", 256)?;
    require_sha256_hex(map, "proposal_hash")?;
    require_content_addressed_artifact_handle(map, "artifact_ref")?;
    let proposal_hash = require_key(map, "proposal_hash")?
        .as_str()
        .ok_or_else(|| RecorderError::InvalidEvent("proposal_hash must be a string".to_owned()))?;
    let expected_artifact_ref = format!("artifact://sha256/{proposal_hash}");
    if require_key(map, "artifact_ref")?.as_str() != Some(expected_artifact_ref.as_str()) {
        return Err(RecorderError::InvalidEvent(
            "artifact_ref digest must equal proposal_hash".to_owned(),
        ));
    }
    require_entity_ref_array(map, "scope_refs")?;
    require_non_negative_integer(map, "op_count")?;
    require_non_negative_integer(map, "requires_review_count")?;
    let op_count = require_key(map, "op_count")?
        .as_u64()
        .ok_or_else(|| RecorderError::InvalidEvent("op_count must be an integer".to_owned()))?;
    let requires_review_count = require_key(map, "requires_review_count")?
        .as_u64()
        .ok_or_else(|| {
            RecorderError::InvalidEvent("requires_review_count must be an integer".to_owned())
        })?;
    if requires_review_count > op_count {
        return Err(RecorderError::InvalidEvent(
            "requires_review_count cannot exceed op_count".to_owned(),
        ));
    }
    Ok(())
}

fn validate_memory_write_reviewed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "event_code",
            "proposal_id",
            "decision",
            "reviewer_kind",
        ],
        &["commit_report_ref"],
    )?;

    require_fixed_string(map, "type", "memory_write_reviewed")?;
    require_fixed_string(map, "event_code", "FR-EVT-MEM-002")?;
    require_safe_token_string(map, "proposal_id", 256)?;
    match require_key(map, "decision")? {
        Value::String(value) if matches!(value.as_str(), "approved" | "rejected" | "partial") => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field decision must be one of: approved, rejected, partial".to_string(),
            ));
        }
    }
    match require_key(map, "reviewer_kind")? {
        Value::String(value) if matches!(value.as_str(), "user" | "policy") => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field reviewer_kind must be one of: user, policy".to_string(),
            ));
        }
    }
    if map.contains_key("commit_report_ref") {
        require_content_addressed_artifact_handle(map, "commit_report_ref")?;
    }
    Ok(())
}

fn validate_memory_write_committed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "event_code",
            "commit_id",
            "proposal_id",
            "commit_report_hash",
            "artifact_ref",
            "changed_memory_ids_hash",
        ],
        &[],
    )?;

    require_fixed_string(map, "type", "memory_write_committed")?;
    require_fixed_string(map, "event_code", "FR-EVT-MEM-003")?;
    require_safe_token_string(map, "commit_id", 256)?;
    require_safe_token_string(map, "proposal_id", 256)?;
    require_sha256_hex(map, "commit_report_hash")?;
    require_content_addressed_artifact_handle(map, "artifact_ref")?;
    let report_hash = require_key(map, "commit_report_hash")?
        .as_str()
        .ok_or_else(|| {
            RecorderError::InvalidEvent("commit_report_hash must be a string".to_owned())
        })?;
    let expected_artifact_ref = format!("artifact://sha256/{report_hash}");
    if require_key(map, "artifact_ref")?.as_str() != Some(expected_artifact_ref.as_str()) {
        return Err(RecorderError::InvalidEvent(
            "artifact_ref digest must equal commit_report_hash".to_owned(),
        ));
    }
    require_sha256_hex(map, "changed_memory_ids_hash")?;
    Ok(())
}

fn validate_memory_pack_built_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "event_code",
            "pack_id",
            "memory_pack_hash",
            "artifact_ref",
            "memory_policy",
            "scope_refs",
            "item_count",
            "token_estimate",
            "truncation_occurred",
        ],
        &[],
    )?;

    require_fixed_string(map, "type", "memory_pack_built")?;
    require_fixed_string(map, "event_code", "FR-EVT-MEM-004")?;
    require_safe_token_string(map, "pack_id", 256)?;
    require_sha256_hex(map, "memory_pack_hash")?;
    require_content_addressed_artifact_handle(map, "artifact_ref")?;
    let pack_hash = require_key(map, "memory_pack_hash")?
        .as_str()
        .ok_or_else(|| {
            RecorderError::InvalidEvent("memory_pack_hash must be a string".to_owned())
        })?;
    let expected_artifact_ref = format!("artifact://sha256/{pack_hash}");
    if require_key(map, "artifact_ref")?.as_str() != Some(expected_artifact_ref.as_str()) {
        return Err(RecorderError::InvalidEvent(
            "artifact_ref digest must equal memory_pack_hash".to_owned(),
        ));
    }
    match require_key(map, "memory_policy")? {
        Value::String(value)
            if matches!(
                value.as_str(),
                "EPHEMERAL" | "SESSION_SCOPED" | "WORKSPACE_SCOPED"
            ) => {}
        _ => return Err(RecorderError::InvalidEvent(
            "payload field memory_policy must be EPHEMERAL, SESSION_SCOPED, or WORKSPACE_SCOPED"
                .to_string(),
        )),
    }
    require_entity_ref_array(map, "scope_refs")?;
    require_non_negative_integer(map, "item_count")?;
    require_non_negative_integer(map, "token_estimate")?;
    require_bool(map, "truncation_occurred")?;
    Ok(())
}

fn validate_memory_item_status_changed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "event_code",
            "memory_id",
            "previous_status",
            "new_status",
            "reason",
            "actor",
        ],
        &[],
    )?;

    require_fixed_string(map, "type", "memory_item_status_changed")?;
    require_fixed_string(map, "event_code", "FR-EVT-MEM-005")?;
    require_safe_token_string(map, "memory_id", 256)?;
    require_safe_token_string(map, "previous_status", 64)?;
    require_safe_token_string(map, "new_status", 64)?;
    match require_key(map, "reason")? {
        Value::String(value)
            if matches!(
                value.as_str(),
                "pin" | "unpin" | "invalidate" | "tombstone" | "supersede" | "merge"
            ) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field reason must be one of: pin, unpin, invalidate, tombstone, supersede, merge"
                    .to_string(),
            ))
        }
    }
    match require_key(map, "actor")? {
        Value::String(value) if matches!(value.as_str(), "user" | "job" | "policy") => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field actor must be one of: user, job, policy".to_string(),
            ))
        }
    }
    Ok(())
}

fn ensure_no_inline_content_fields(map: &Map<String, Value>) -> Result<(), RecorderError> {
    for forbidden in ["content", "text", "prompt", "response", "message"] {
        if map.contains_key(forbidden) {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {forbidden} is forbidden for artifact-first events"
            )));
        }
    }
    Ok(())
}

fn require_integer(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::Number(value) if value.is_i64() || value.is_u64() => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be an integer"
        ))),
    }
}

fn require_non_negative_integer(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::Number(value)
            if (value.is_i64() && value.as_i64().unwrap_or_default() >= 0) || value.is_u64() =>
        {
            Ok(())
        }
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a non-negative integer"
        ))),
    }
}

fn require_scheduler_lane(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    let lane = match require_key(map, key)? {
        Value::String(value) if !value.trim().is_empty() => value.trim(),
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key} must be a non-empty string"
            )));
        }
    };
    if !matches!(lane, "PRIMARY" | "SUBAGENT" | "BACKGROUND" | "VALIDATION") {
        return Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be one of PRIMARY|SUBAGENT|BACKGROUND|VALIDATION"
        )));
    }
    Ok(())
}

fn require_scheduler_retry_backoff(
    map: &Map<String, Value>,
    key: &str,
) -> Result<(), RecorderError> {
    let raw = match require_key(map, key)? {
        Value::String(value) if !value.trim().is_empty() => value.trim().to_ascii_lowercase(),
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key} must be a non-empty string"
            )));
        }
    };
    if !matches!(raw.as_str(), "fixed" | "exponential") {
        return Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be fixed|exponential"
        )));
    }
    Ok(())
}

fn validate_session_scheduler_common_payload(
    map: &Map<String, Value>,
    expected_type: &str,
    expected_event_id: &str,
    required: &[&str],
) -> Result<(), RecorderError> {
    require_allowed_keys(map, required, &[])?;
    require_fixed_string(map, "type", expected_type)?;
    require_fixed_string(map, "event_id", expected_event_id)?;
    require_string(map, "session_id")?;
    require_string(map, "job_id")?;
    require_fixed_string(map, "job_kind", "model_run")?;
    require_scheduler_lane(map, "lane")?;
    require_integer(map, "priority")?;
    require_string_or_null_nonempty(map, "concurrency_group")?;
    require_non_negative_integer(map, "attempt")?;
    ensure_no_inline_content_fields(map)?;
    Ok(())
}

fn validate_session_scheduler_enqueue_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    validate_session_scheduler_common_payload(
        map,
        "session_scheduler.enqueue",
        "FR-EVT-SESS-SCHED-001",
        &[
            "type",
            "event_id",
            "session_id",
            "job_id",
            "job_kind",
            "lane",
            "priority",
            "concurrency_group",
            "queue_depth",
            "attempt",
            "max_retries",
            "retry_backoff",
            "cancellation_token",
        ],
    )?;
    require_non_negative_integer(map, "queue_depth")?;
    require_non_negative_integer(map, "max_retries")?;
    require_scheduler_retry_backoff(map, "retry_backoff")?;
    require_string_or_null_nonempty(map, "cancellation_token")?;
    Ok(())
}

fn validate_session_scheduler_dispatch_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    validate_session_scheduler_common_payload(
        map,
        "session_scheduler.dispatch",
        "FR-EVT-SESS-SCHED-002",
        &[
            "type",
            "event_id",
            "session_id",
            "job_id",
            "job_kind",
            "lane",
            "priority",
            "concurrency_group",
            "queue_wait_ms",
            "attempt",
        ],
    )?;
    require_non_negative_integer(map, "queue_wait_ms")?;
    Ok(())
}

fn validate_session_scheduler_rate_limited_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    validate_session_scheduler_common_payload(
        map,
        "session_scheduler.rate_limited",
        "FR-EVT-SESS-SCHED-003",
        &[
            "type",
            "event_id",
            "session_id",
            "job_id",
            "provider",
            "job_kind",
            "lane",
            "priority",
            "concurrency_group",
            "queue_wait_ms",
            "attempt",
            "backoff_ms",
            "reason",
        ],
    )?;
    require_string(map, "provider")?;
    require_non_negative_integer(map, "queue_wait_ms")?;
    require_non_negative_integer(map, "backoff_ms")?;
    require_string(map, "reason")?;
    Ok(())
}

fn validate_session_scheduler_cancelled_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    validate_session_scheduler_common_payload(
        map,
        "session_scheduler.cancelled",
        "FR-EVT-SESS-SCHED-004",
        &[
            "type",
            "event_id",
            "session_id",
            "job_id",
            "job_kind",
            "lane",
            "priority",
            "concurrency_group",
            "attempt",
            "cancelled_by",
            "reason",
        ],
    )?;
    require_string(map, "cancelled_by")?;
    require_string(map, "reason")?;
    Ok(())
}

fn validate_session_spawn_common_payload(
    map: &Map<String, Value>,
    expected_type: &str,
    expected_event_id: &str,
    required: &[&str],
) -> Result<(), RecorderError> {
    require_allowed_keys(map, required, &[])?;
    require_fixed_string(map, "type", expected_type)?;
    require_fixed_string(map, "event_id", expected_event_id)?;
    Ok(())
}

fn validate_session_spawn_requested_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    validate_session_spawn_common_payload(
        map,
        "session.spawn_requested",
        "FR-EVT-SESS-SPAWN-001",
        &[
            "type",
            "event_id",
            "requester_session_id",
            "child_role",
            "spawn_depth",
            "spawn_mode",
        ],
    )?;
    require_safe_token_string(map, "requester_session_id", 256)?;
    require_safe_token_string(map, "child_role", 128)?;
    require_non_negative_integer(map, "spawn_depth")?;
    require_safe_token_string(map, "spawn_mode", 128)?;
    Ok(())
}

fn validate_session_spawn_accepted_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    validate_session_spawn_common_payload(
        map,
        "session.spawn_accepted",
        "FR-EVT-SESS-SPAWN-002",
        &[
            "type",
            "event_id",
            "requester_session_id",
            "child_session_id",
            "child_role",
            "spawn_depth",
        ],
    )?;
    require_safe_token_string(map, "requester_session_id", 256)?;
    require_safe_token_string(map, "child_session_id", 256)?;
    require_safe_token_string(map, "child_role", 128)?;
    require_non_negative_integer(map, "spawn_depth")?;
    Ok(())
}

fn validate_session_spawn_rejected_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    validate_session_spawn_common_payload(
        map,
        "session.spawn_rejected",
        "FR-EVT-SESS-SPAWN-003",
        &[
            "type",
            "event_id",
            "requester_session_id",
            "rejection_reason",
            "spawn_depth",
            "active_children_count",
        ],
    )?;
    require_safe_token_string(map, "requester_session_id", 256)?;
    require_string(map, "rejection_reason")?;
    require_non_negative_integer(map, "spawn_depth")?;
    require_non_negative_integer(map, "active_children_count")?;
    Ok(())
}

fn validate_session_spawn_announce_back_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    validate_session_spawn_common_payload(
        map,
        "session.announce_back",
        "FR-EVT-SESS-SPAWN-004",
        &[
            "type",
            "event_id",
            "child_session_id",
            "requester_session_id",
            "status",
            "summary_artifact_id",
            "mailbox_message_id",
        ],
    )?;
    require_safe_token_string(map, "child_session_id", 256)?;
    require_safe_token_string(map, "requester_session_id", 256)?;
    match require_key(map, "status")? {
        Value::String(status)
            if status == "completed" || status == "failed" || status == "cancelled" => {}
        Value::String(_) => {
            return Err(RecorderError::InvalidEvent(
                "payload field status must be one of completed|failed|cancelled".to_string(),
            ));
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field status must be a string".to_string(),
            ));
        }
    }
    require_safe_token_string_or_null(map, "summary_artifact_id", 256)?;
    require_safe_token_string(map, "mailbox_message_id", 256)?;
    Ok(())
}

fn validate_session_cascade_cancel_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    validate_session_spawn_common_payload(
        map,
        "session.cascade_cancel",
        "FR-EVT-SESS-SPAWN-005",
        &[
            "type",
            "event_id",
            "root_session_id",
            "cancelled_session_ids",
            "reason",
        ],
    )?;
    require_safe_token_string(map, "root_session_id", 256)?;
    require_string_array_allow_empty(map, "cancelled_session_ids")?;
    Ok(())
}

fn validate_session_checkpoint_created_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "event_id",
            "session_id",
            "checkpoint_id",
            "checkpoint_artifact_id",
            "message_thread_tail_id",
            "reason",
            "checkpointed_at",
            "pending_tool_call_count",
            "thread_message_count",
        ],
        &[],
    )?;
    require_fixed_string(map, "type", "session_checkpoint_created")?;
    require_fixed_string(map, "event_id", "FR-EVT-MT-002-001")?;
    require_string(map, "session_id")?;
    require_uuid_string_non_nil(map, "checkpoint_id")?;
    require_string(map, "checkpoint_artifact_id")?;
    require_string(map, "message_thread_tail_id")?;
    require_string(map, "reason")?;
    require_string(map, "checkpointed_at")?;
    require_non_negative_integer(map, "pending_tool_call_count")?;
    require_non_negative_integer(map, "thread_message_count")?;
    Ok(())
}

fn validate_session_recovery_attempted_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "event_id",
            "session_id",
            "checkpoint_id",
            "checkpoint_artifact_id",
            "checkpointed_at",
            "previous_state",
            "reason",
        ],
        &[],
    )?;
    require_fixed_string(map, "type", "session_recovery_attempted")?;
    require_fixed_string(map, "event_id", "FR-EVT-MT-002-002")?;
    require_string(map, "session_id")?;
    require_uuid_string_non_nil(map, "checkpoint_id")?;
    require_string(map, "checkpoint_artifact_id")?;
    require_string(map, "checkpointed_at")?;
    require_string(map, "previous_state")?;
    require_string(map, "reason")?;
    Ok(())
}

fn validate_editor_edit_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_string(map, "editor_surface")?;
    require_array(map, "ops")?;
    Ok(())
}

fn require_sha256_hex(map: &Map<String, Value>, key: &str) -> Result<(), RecorderError> {
    let value = match require_key(map, key)? {
        Value::String(value) if !value.trim().is_empty() => value,
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key} must be a non-empty string"
            )));
        }
    };

    let value = value.trim();
    if value.len() != 64 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a 64-char hex sha256"
        )));
    }

    Ok(())
}

pub(crate) fn canonical_json_sha256_hex(value: &Value) -> String {
    sha256_hex(&canonical_json_bytes(value))
}

use crate::storage::artifacts::sha256_hex;

fn canonical_json_bytes(value: &Value) -> Vec<u8> {
    let mut out = String::new();
    write_canonical_json_value(&mut out, value);
    out.push('\n');
    out.into_bytes()
}

fn write_canonical_json_value(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
        Value::Number(num) => out.push_str(&num.to_string()),
        Value::String(s) => write_canonical_json_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json_value(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json_string(out, key);
                out.push(':');
                if let Some(v) = map.get(*key) {
                    write_canonical_json_value(out, v);
                } else {
                    out.push_str("null");
                }
            }
            out.push('}');
        }
    }
}

fn write_canonical_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c if (c as u32) <= 0x7F => out.push(c),
            c if (c as u32) <= 0xFFFF => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => {
                let code = (c as u32) - 0x1_0000;
                let high = 0xD800 + ((code >> 10) & 0x3FF);
                let low = 0xDC00 + (code & 0x3FF);
                out.push_str(&format!("\\u{:04X}\\u{:04X}", high, low));
            }
        }
    }
    out.push('"');
}

fn require_fixed_string(
    map: &Map<String, Value>,
    key: &str,
    expected: &str,
) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::String(value) if value == expected => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must equal \"{expected}\""
        ))),
    }
}

fn is_safe_id(value: &str, max_len: usize) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > max_len {
        return false;
    }
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_safe_token(value: &str, max_len: usize) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > max_len {
        return false;
    }
    value.chars().all(|c| {
        c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ':' || c == '.' || c == '/'
    })
}

fn path_contains_repo_governance_segment(value: &str) -> bool {
    value.replace('\\', "/").split('/').any(|segment| {
        let segment = segment.trim();
        segment.eq_ignore_ascii_case(".GOV") || segment.eq_ignore_ascii_case("docs")
    })
}

fn validate_role_id_string(value: &str) -> Result<(), RecorderError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(RecorderError::InvalidEvent(
            "role id must be a non-empty string".to_string(),
        ));
    }

    match value {
        "operator" | "orchestrator" | "coder" | "validator" => Ok(()),
        _ => {
            let suffix = value
                .strip_prefix("advisory:")
                .ok_or_else(|| RecorderError::InvalidEvent("invalid role id".to_string()))?;
            if is_safe_id(suffix, 64) {
                Ok(())
            } else {
                Err(RecorderError::InvalidEvent(
                    "invalid advisory role id suffix".to_string(),
                ))
            }
        }
    }
}

fn validate_mailbox_message_type(value: &str) -> Result<(), RecorderError> {
    match value {
        "announce_back"
        | "clarification_request"
        | "clarification_response"
        | "scope_risk"
        | "scope_change_proposal"
        | "scope_change_approval"
        | "waiver_proposal"
        | "waiver_approval"
        | "validation_finding"
        | "handoff"
        | "blocker"
        | "tooling_request"
        | "tooling_result"
        | "fyi" => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field message_type has invalid value: {value}"
        ))),
    }
}

fn require_safe_token_string_or_null(
    map: &Map<String, Value>,
    key: &str,
    max_len: usize,
) -> Result<(), RecorderError> {
    match require_key(map, key)? {
        Value::Null => Ok(()),
        Value::String(value) if is_safe_token(value, max_len) => Ok(()),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a safe token string or null"
        ))),
    }
}

fn validate_gov_mailbox_message_created_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    let allowed = [
        "type",
        "spec_id",
        "work_packet_id",
        "governance_mode",
        "thread_id",
        "message_id",
        "from_role",
        "to_roles",
        "message_type",
        "body_ref",
        "body_sha256",
        "idempotency_key",
    ];
    require_exact_keys(map, &allowed)?;

    if map.contains_key("body") || map.contains_key("body_text") || map.contains_key("raw_body") {
        return Err(RecorderError::InvalidEvent(
            "forbidden inline body field in mailbox payload".to_string(),
        ));
    }

    require_fixed_string(map, "type", "gov_mailbox_message_created")?;
    require_string_or_null_nonempty(map, "spec_id")?;
    require_string_or_null_nonempty(map, "work_packet_id")?;

    match require_key(map, "governance_mode")? {
        Value::String(value)
            if matches!(value.as_str(), "gov_strict" | "gov_standard" | "gov_light") => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field governance_mode must be one of: gov_strict, gov_standard, gov_light"
                    .to_string(),
            ));
        }
    }

    match require_key(map, "thread_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field thread_id must be a safe id".to_string(),
            ));
        }
    }
    match require_key(map, "message_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field message_id must be a safe id".to_string(),
            ));
        }
    }

    let from_role = match require_key(map, "from_role")? {
        Value::String(value) => value,
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field from_role must be a string".to_string(),
            ));
        }
    };
    validate_role_id_string(from_role)?;

    let to_roles = require_string_array(map, "to_roles")?;
    for role in to_roles {
        validate_role_id_string(role)?;
    }

    let message_type = match require_key(map, "message_type")? {
        Value::String(value) if !value.trim().is_empty() => value.as_str(),
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field message_type must be a non-empty string".to_string(),
            ));
        }
    };
    validate_mailbox_message_type(message_type)?;

    match require_key(map, "body_ref")? {
        Value::String(value) if is_safe_token(value, 512) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field body_ref must be a bounded artifact handle string".to_string(),
            ));
        }
    }
    require_sha256_hex(map, "body_sha256")?;

    match require_key(map, "idempotency_key")? {
        Value::String(value) if is_safe_token(value, 256) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field idempotency_key must be a bounded string token".to_string(),
            ));
        }
    }

    Ok(())
}

fn require_runtime_governance_path_suffix(
    map: &Map<String, Value>,
    key: &str,
    suffix: &str,
) -> Result<(), RecorderError> {
    let value = match require_key(map, key)? {
        Value::String(value) if !value.trim().is_empty() => value.trim().replace('\\', "/"),
        _ => {
            return Err(RecorderError::InvalidEvent(format!(
                "payload field {key} must be a non-empty string"
            )));
        }
    };

    if !value.contains(".handshake/gov/") || !value.ends_with(suffix) {
        return Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must reference .handshake/gov/{suffix}"
        )));
    }

    Ok(())
}

fn validate_gov_gate_transition_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &[
            "type",
            "event_id",
            "spec_id",
            "work_packet_id",
            "role",
            "gate_kind",
            "gate",
            "gate_state_ref",
            "idempotency_key",
        ],
        &["verdict"],
    )?;
    require_fixed_string(map, "type", "gov_gate_transition")?;
    require_fixed_string(map, "event_id", "FR-EVT-GOV-GATES-001")?;
    require_string_or_null(map, "spec_id")?;
    require_string_or_null(map, "work_packet_id")?;

    match require_key(map, "role")? {
        Value::String(value)
            if matches!(
                value.as_str(),
                "operator" | "orchestrator" | "coder" | "validator" | "system"
            ) => {}
        _ => return Err(RecorderError::InvalidEvent(
            "payload field role must be one of: operator, orchestrator, coder, validator, system"
                .to_string(),
        )),
    }
    match require_key(map, "gate_kind")? {
        Value::String(value) if matches!(value.as_str(), "orchestrator" | "validator") => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field gate_kind must be one of: orchestrator, validator".to_string(),
            ));
        }
    }
    require_safe_token_string(map, "gate", 128)?;
    require_runtime_governance_path_suffix(map, "gate_state_ref", ".json")?;
    require_string(map, "idempotency_key")?;
    if map.contains_key("verdict") {
        match require_key(map, "verdict")? {
            Value::Null => {}
            Value::String(value) if matches!(value.as_str(), "PASS" | "FAIL") => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field verdict must be PASS, FAIL, or null".to_string(),
                ));
            }
        }
    }

    Ok(())
}

fn validate_gov_work_packet_activated_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "event_id",
            "spec_id",
            "base_wp_id",
            "work_packet_id",
            "stub_packet_ref",
            "active_packet_ref",
            "traceability_registry_ref",
            "task_board_ref",
            "idempotency_key",
        ],
    )?;
    require_fixed_string(map, "type", "gov_work_packet_activated")?;
    require_fixed_string(map, "event_id", "FR-EVT-GOV-WP-001")?;
    require_string_or_null(map, "spec_id")?;
    require_safe_token_string(map, "base_wp_id", 128)?;
    require_safe_token_string(map, "work_packet_id", 128)?;
    require_string(map, "stub_packet_ref")?;
    require_string(map, "active_packet_ref")?;
    require_runtime_governance_path_suffix(
        map,
        "traceability_registry_ref",
        "WP_TRACEABILITY_REGISTRY.md",
    )?;
    require_runtime_governance_path_suffix(map, "task_board_ref", "TASK_BOARD.md")?;
    require_string(map, "idempotency_key")?;
    Ok(())
}

fn validate_gov_mailbox_exported_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    let allowed = [
        "type",
        "export_root",
        "export_manifest_sha256",
        "thread_count",
        "message_count",
    ];
    require_exact_keys(map, &allowed)?;

    if map.contains_key("body") || map.contains_key("body_text") || map.contains_key("raw_body") {
        return Err(RecorderError::InvalidEvent(
            "forbidden inline body field in mailbox payload".to_string(),
        ));
    }

    require_fixed_string(map, "type", "gov_mailbox_exported")?;
    let export_root = match require_key(map, "export_root")? {
        Value::String(value) if !value.trim().is_empty() => value.trim(),
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field export_root must be a non-empty string".to_string(),
            ));
        }
    };
    if !is_safe_token(export_root, 512) {
        return Err(RecorderError::InvalidEvent(
            "payload field export_root must be a bounded path token".to_string(),
        ));
    }
    if export_root.contains('\\') {
        return Err(RecorderError::InvalidEvent(
            "payload field export_root must use '/' separators".to_string(),
        ));
    }
    if export_root.starts_with('/') || export_root.contains(':') {
        return Err(RecorderError::InvalidEvent(
            "payload field export_root must be root-relative".to_string(),
        ));
    }
    if export_root.split('/').any(|c| c == "..") {
        return Err(RecorderError::InvalidEvent(
            "payload field export_root must not contain '..'".to_string(),
        ));
    }
    if path_contains_repo_governance_segment(export_root) {
        return Err(RecorderError::InvalidEvent(
            "payload field export_root must not reference docs or .GOV directories".to_string(),
        ));
    }
    if !export_root.ends_with('/') {
        return Err(RecorderError::InvalidEvent(
            "payload field export_root must end with '/'".to_string(),
        ));
    }
    let last_segment = export_root
        .trim_end_matches('/')
        .split('/')
        .last()
        .unwrap_or("");
    if last_segment != "ROLE_MAILBOX" {
        return Err(RecorderError::InvalidEvent(
            "payload field export_root must end with ROLE_MAILBOX/".to_string(),
        ));
    }
    require_sha256_hex(map, "export_manifest_sha256")?;

    match require_key(map, "thread_count")? {
        Value::Number(value) if value.as_u64().is_some() => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field thread_count must be an integer".to_string(),
            ));
        }
    }
    match require_key(map, "message_count")? {
        Value::Number(value) if value.as_u64().is_some() => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field message_count must be an integer".to_string(),
            ));
        }
    }

    Ok(())
}

fn validate_gov_mailbox_transcribed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    let allowed = [
        "type",
        "thread_id",
        "message_id",
        "transcription_target_kind",
        "target_ref",
        "target_sha256",
    ];
    require_exact_keys(map, &allowed)?;

    if map.contains_key("body") || map.contains_key("body_text") || map.contains_key("raw_body") {
        return Err(RecorderError::InvalidEvent(
            "forbidden inline body field in mailbox payload".to_string(),
        ));
    }

    require_fixed_string(map, "type", "gov_mailbox_transcribed")?;

    match require_key(map, "thread_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field thread_id must be a safe id".to_string(),
            ));
        }
    }
    match require_key(map, "message_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field message_id must be a safe id".to_string(),
            ));
        }
    }

    match require_key(map, "transcription_target_kind")? {
        Value::String(value) if is_safe_token(value, 64) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field transcription_target_kind must be a bounded string".to_string(),
            ));
        }
    }
    match require_key(map, "target_ref")? {
        Value::String(value) if is_safe_token(value, 512) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field target_ref must be a bounded artifact handle string".to_string(),
            ));
        }
    }
    require_sha256_hex(map, "target_sha256")?;

    Ok(())
}

fn validate_gov_check_started_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &["type", "check_id", "session_id", "check_descriptor_hash"],
    )?;
    require_fixed_string(map, "type", "governance.check.started")?;
    require_uuid_string_non_nil(map, "check_id")?;
    require_uuid_string_non_nil(map, "session_id")?;
    require_string(map, "check_descriptor_hash")?;
    Ok(())
}

fn validate_gov_check_completed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "check_id",
            "session_id",
            "result_status",
            "duration_ms",
            "evidence_artifact_id",
        ],
    )?;
    require_fixed_string(map, "type", "governance.check.completed")?;
    require_uuid_string_non_nil(map, "check_id")?;
    require_uuid_string_non_nil(map, "session_id")?;
    require_string(map, "result_status")?;
    match require_key(map, "duration_ms")? {
        Value::Number(value)
            if value.is_u64() || (value.is_i64() && value.as_i64().unwrap_or_default() >= 0) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field duration_ms must be a non-negative integer".to_string(),
            ));
        }
    }
    require_string_or_null_nonempty(map, "evidence_artifact_id")?;
    Ok(())
}

fn validate_gov_check_blocked_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(map, &["type", "check_id", "session_id", "blocked_reason"])?;
    require_fixed_string(map, "type", "governance.check.blocked")?;
    require_uuid_string_non_nil(map, "check_id")?;
    require_uuid_string_non_nil(map, "session_id")?;
    require_string(map, "blocked_reason")?;
    Ok(())
}

fn validate_gov_automation_event_payload(
    payload: &Value,
    expected_type: &str,
    allow_user_id: bool,
) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    let required = [
        "type",
        "decision_id",
        "gate_type",
        "target_ref",
        "automation_level",
    ];
    let mut optional = vec![
        "decision",
        "confidence",
        "rationale",
        "evidence_refs",
        "wp_id",
        "mt_id",
    ];
    if allow_user_id {
        optional.push("user_id");
    }

    require_allowed_keys(map, &required, &optional)?;
    require_fixed_string(map, "type", expected_type)?;

    match require_key(map, "decision_id")? {
        Value::String(value) if is_safe_id(value, 128) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field decision_id must be a safe id".to_string(),
            ));
        }
    }
    match require_key(map, "gate_type")? {
        Value::String(value) if is_safe_id(value, 64) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field gate_type must be a safe id".to_string(),
            ));
        }
    }
    match require_key(map, "target_ref")? {
        Value::String(value) if is_safe_token(value, 512) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field target_ref must be a bounded string token".to_string(),
            ));
        }
    }
    match require_key(map, "automation_level")? {
        Value::String(value) => match value.as_str() {
            "FULL_HUMAN" | "HYBRID" | "AUTONOMOUS" | "LOCKED" | "ASSISTED" | "SUPERVISED" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field automation_level must be one of: FULL_HUMAN, HYBRID, AUTONOMOUS, LOCKED"
                        .to_string(),
                ))
            }
        },
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field automation_level must be a string".to_string(),
            ))
        }
    }

    if map.contains_key("decision") {
        match require_key(map, "decision")? {
            Value::String(value) => match value.as_str() {
                "approve" | "reject" | "defer" => {}
                _ => {
                    return Err(RecorderError::InvalidEvent(
                        "payload field decision must be one of: approve, reject, defer".to_string(),
                    ));
                }
            },
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field decision must be a string".to_string(),
                ));
            }
        }
    }

    if map.contains_key("confidence") {
        match require_key(map, "confidence")? {
            Value::Number(value) => match value.as_f64() {
                Some(n) if (0.0..=1.0).contains(&n) => {}
                _ => {
                    return Err(RecorderError::InvalidEvent(
                        "payload field confidence must be between 0.0 and 1.0".to_string(),
                    ));
                }
            },
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field confidence must be a number".to_string(),
                ));
            }
        }
    }

    if map.contains_key("rationale") {
        match require_key(map, "rationale")? {
            Value::String(value) if is_safe_token(value, 512) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field rationale must be a bounded string token".to_string(),
                ));
            }
        }
    }

    if map.contains_key("evidence_refs") {
        match require_key(map, "evidence_refs")? {
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    match item {
                        Value::String(value) if is_safe_token(value, 512) => {}
                        _ => {
                            return Err(RecorderError::InvalidEvent(format!(
                                "payload field evidence_refs[{idx}] must be a bounded string token"
                            )));
                        }
                    }
                }
            }
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field evidence_refs must be an array".to_string(),
                ));
            }
        }
    }

    if map.contains_key("wp_id") {
        match require_key(map, "wp_id")? {
            Value::String(value) if is_safe_token(value, 128) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field wp_id must be a bounded string token".to_string(),
                ));
            }
        }
    }

    if map.contains_key("mt_id") {
        match require_key(map, "mt_id")? {
            Value::String(value) if is_safe_token(value, 128) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field mt_id must be a bounded string token".to_string(),
                ));
            }
        }
    }

    if allow_user_id && map.contains_key("user_id") {
        match require_key(map, "user_id")? {
            Value::String(value) if is_safe_token(value, 128) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field user_id must be a bounded string token".to_string(),
                ));
            }
        }
    }

    Ok(())
}

// =============================================================================
// FR-EVT-CLOUD-001..004 (Cloud Escalation) payload validators [11.5.8]
// =============================================================================

fn validate_cloud_escalation_event_payload(
    payload: &Value,
    expected_type: &str,
) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_allowed_keys(
        map,
        &["type", "request_id", "reason", "requested_model_id"],
        &[
            "projection_plan_id",
            "consent_receipt_id",
            "consent_scope",
            "session_id",
            "session_ids",
            "wp_id",
            "mt_id",
            "local_attempts",
            "last_error_summary",
            "outcome",
        ],
    )?;

    require_fixed_string(map, "type", expected_type)?;

    match require_key(map, "request_id")? {
        Value::String(value) if is_safe_token(value, 256) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field request_id must be a bounded string token".to_string(),
            ));
        }
    }

    require_string(map, "reason")?;

    match require_key(map, "requested_model_id")? {
        Value::String(value) if is_safe_token(value, 256) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field requested_model_id must be a bounded string token".to_string(),
            ));
        }
    }

    for key in ["projection_plan_id", "consent_receipt_id"] {
        if map.contains_key(key) {
            match require_key(map, key)? {
                Value::String(value) if is_safe_token(value, 256) => {}
                _ => {
                    return Err(RecorderError::InvalidEvent(format!(
                        "payload field {key} must be a bounded string token"
                    )));
                }
            }
        }
    }

    if map.contains_key("consent_scope") {
        match require_key(map, "consent_scope")? {
            Value::String(value)
                if matches!(
                    value.as_str(),
                    "SINGLE_CALL" | "SESSION_SCOPED" | "WP_SCOPED" | "BROADCAST_SCOPED"
                ) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field consent_scope must be one of: SINGLE_CALL, SESSION_SCOPED, WP_SCOPED, BROADCAST_SCOPED"
                        .to_string(),
                ))
            }
        }
    }

    if map.contains_key("session_id") {
        match require_key(map, "session_id")? {
            Value::String(value) if is_safe_token(value, 256) => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field session_id must be a bounded string token".to_string(),
                ));
            }
        }
    }

    if map.contains_key("session_ids") {
        match require_key(map, "session_ids")? {
            Value::Array(values) => {
                if values.is_empty() {
                    return Err(RecorderError::InvalidEvent(
                        "payload field session_ids must be a non-empty array".to_string(),
                    ));
                }
                for value in values {
                    match value {
                        Value::String(s) if is_safe_token(s, 256) => {}
                        _ => {
                            return Err(RecorderError::InvalidEvent(
                                "payload field session_ids entries must be bounded string tokens"
                                    .to_string(),
                            ));
                        }
                    }
                }
            }
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field session_ids must be an array of strings".to_string(),
                ));
            }
        }
    }

    for key in ["wp_id", "mt_id"] {
        if map.contains_key(key) {
            match require_key(map, key)? {
                Value::String(value) if is_safe_token(value, 128) => {}
                _ => {
                    return Err(RecorderError::InvalidEvent(format!(
                        "payload field {key} must be a bounded string token"
                    )));
                }
            }
        }
    }

    if map.contains_key("local_attempts") {
        match require_key(map, "local_attempts")? {
            Value::Number(value) if value.as_u64().is_some() => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field local_attempts must be an integer".to_string(),
                ));
            }
        }
    }

    if map.contains_key("last_error_summary") {
        require_string(map, "last_error_summary")?;
    }

    if map.contains_key("outcome") {
        match require_key(map, "outcome")? {
            Value::String(value)
                if matches!(value.as_str(), "approved" | "denied" | "executed") => {}
            _ => {
                return Err(RecorderError::InvalidEvent(
                    "payload field outcome must be one of: approved, denied, executed".to_string(),
                ));
            }
        }
    }

    Ok(())
}

fn validate_llm_inference_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;

    match require_key(map, "type")? {
        Value::String(value) if value == "llm_inference" => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field type must equal \"llm_inference\"".to_string(),
            ));
        }
    }

    match require_key(map, "trace_id")? {
        Value::String(value) => {
            let trace_id = Uuid::parse_str(value).map_err(|_| {
                RecorderError::InvalidEvent(
                    "payload field trace_id must be a UUID string".to_string(),
                )
            })?;
            if trace_id == Uuid::nil() {
                return Err(RecorderError::InvalidEvent(
                    "payload field trace_id must be a non-nil UUID".to_string(),
                ));
            }
        }
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field trace_id must be a UUID string".to_string(),
            ));
        }
    }

    require_string(map, "model_id")?;

    let token_usage = require_key(map, "token_usage")?;
    let token_usage_map = payload_object(token_usage)?;
    require_number(token_usage_map, "prompt_tokens")?;
    require_number(token_usage_map, "completion_tokens")?;
    require_number(token_usage_map, "total_tokens")?;

    if map.contains_key("latency_ms") {
        require_number_or_null(map, "latency_ms")?;
    }
    if map.contains_key("prompt_hash") {
        require_string_or_null(map, "prompt_hash")?;
    }
    if map.contains_key("response_hash") {
        require_string_or_null(map, "response_hash")?;
    }

    // [§2.6.6.7.12] Optional ACE validation sub-object
    // Present for DocSummarize/DocEdit jobs that run through ValidatorPipeline
    if let Some(ace_val) = map.get("ace_validation") {
        validate_ace_validation_payload(ace_val)?;
    }

    Ok(())
}

fn validate_llm_infer_spec_payload(
    payload: &Value,
    expected_event_id: &str,
    expected_type: &str,
) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "schema_version",
            "event_id",
            "type",
            "trace_id",
            "model_id",
            "draft_model_id",
            "adapter",
            "mode",
            "round_index",
            "accepted_tokens",
            "rejected_tokens",
            "generated_tokens",
            "draft_calls",
        ],
    )?;
    require_fixed_string(map, "schema_version", "hsk.fr.llm_infer_spec@0.1")?;
    require_fixed_string(map, "event_id", expected_event_id)?;
    require_fixed_string(map, "type", expected_type)?;
    require_uuid_string_non_nil(map, "trace_id")?;
    require_string(map, "model_id")?;
    require_string_or_null_nonempty(map, "draft_model_id")?;
    require_fixed_string(map, "adapter", "llama_cpp")?;

    match require_key(map, "mode")? {
        Value::String(value) if matches!(value.as_str(), "ngram" | "draft_model") => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field mode must be one of: ngram, draft_model".to_string(),
            ));
        }
    }

    let round_index = require_non_negative_integer_value(map, "round_index")?;
    if round_index == 0 {
        return Err(RecorderError::InvalidEvent(
            "payload field round_index must be greater than zero".to_string(),
        ));
    }
    let accepted_tokens = require_non_negative_integer_value(map, "accepted_tokens")?;
    let rejected_tokens = require_non_negative_integer_value(map, "rejected_tokens")?;
    let generated_tokens = require_non_negative_integer_value(map, "generated_tokens")?;
    let draft_calls = require_non_negative_integer_value(map, "draft_calls")?;
    if draft_calls == 0 {
        return Err(RecorderError::InvalidEvent(
            "payload field draft_calls must be greater than zero".to_string(),
        ));
    }
    if generated_tokens != accepted_tokens.saturating_add(rejected_tokens) {
        return Err(RecorderError::InvalidEvent(
            "payload field generated_tokens must equal accepted_tokens + rejected_tokens"
                .to_string(),
        ));
    }

    match expected_type {
        "llm_infer.spec_accept" if accepted_tokens == 0 => {
            return Err(RecorderError::InvalidEvent(
                "payload field accepted_tokens must be greater than zero for SPEC-ACCEPT"
                    .to_string(),
            ));
        }
        "llm_infer.spec_reject" if rejected_tokens == 0 => {
            return Err(RecorderError::InvalidEvent(
                "payload field rejected_tokens must be greater than zero for SPEC-REJECT"
                    .to_string(),
            ));
        }
        _ => {}
    }

    Ok(())
}

fn require_non_negative_integer_value(
    map: &Map<String, Value>,
    key: &str,
) -> Result<u64, RecorderError> {
    match require_key(map, key)? {
        Value::Number(value) => value.as_u64().ok_or_else(|| {
            RecorderError::InvalidEvent(format!(
                "payload field {key} must be a non-negative integer"
            ))
        }),
        _ => Err(RecorderError::InvalidEvent(format!(
            "payload field {key} must be a non-negative integer"
        ))),
    }
}

/// Validate the ace_validation sub-object per §2.6.6.7.12
fn validate_ace_validation_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;

    // Required fields for ACE validation
    require_string(map, "scope_document_id")?;
    require_string(map, "scope_inputs_hash")?;
    require_string(map, "determinism_mode")?;

    // Candidate/selected arrays
    require_array(map, "candidate_ids")?;
    require_array(map, "candidate_hashes")?;
    require_array(map, "selected_ids")?;
    require_array(map, "selected_hashes")?;

    // Truncation/compaction
    require_bool(map, "truncation_applied")?;
    require_array(map, "truncation_flags")?;
    require_bool(map, "compaction_applied")?;

    // QueryPlan fields
    require_string(map, "query_plan_id")?;
    require_string(map, "query_plan_hash")?;
    require_string(map, "normalized_query_hash")?;

    // RetrievalTrace fields
    require_string(map, "retrieval_trace_id")?;
    require_string(map, "retrieval_trace_hash")?;

    // Rerank metadata (optional, can be null)
    // These are validated as string_or_null since they may be None
    if map.contains_key("rerank_method") {
        require_string_or_null(map, "rerank_method")?;
    }
    if map.contains_key("rerank_inputs_hash") {
        require_string_or_null(map, "rerank_inputs_hash")?;
    }
    if map.contains_key("rerank_outputs_hash") {
        require_string_or_null(map, "rerank_outputs_hash")?;
    }

    // Diversity metadata (optional)
    if map.contains_key("diversity_method") {
        require_string_or_null(map, "diversity_method")?;
    }
    if map.contains_key("diversity_lambda") {
        require_number_or_null(map, "diversity_lambda")?;
    }

    // Cache markers
    require_array(map, "cache_markers")?;

    // Drift flags and degraded mode
    require_array(map, "drift_flags")?;
    require_bool(map, "degraded_mode")?;

    // Phase 2 fields (null for now)
    // context_snapshot_id, context_snapshot_hash can be null
    // artifact_handles is an array (empty for Phase 1)
    require_array(map, "artifact_handles")?;

    // Validation results
    require_array(map, "guards_passed")?;
    require_array(map, "guards_failed")?;
    require_array(map, "violation_codes")?;
    require_string(map, "outcome")?;

    // Model tier and timing
    require_string(map, "model_tier")?;
    require_number(map, "validation_duration_ms")?;

    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvt001System {
    pub component: String,
    pub message: String,
    pub level: String,
    pub details: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmInferenceTokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmInferenceEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub trace_id: Uuid,
    pub model_id: String,
    pub token_usage: LlmInferenceTokenUsage,
    pub prompt_hash: Option<String>,
    pub response_hash: Option<String>,
    pub latency_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvt003Diagnostic {
    pub diagnostic_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wsid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvt004CapabilityAction {
    pub capability_id: String,
    pub actor_id: String,
    pub job_id: Option<String>,
    pub decision_outcome: String,
}

/// FR-EVT-008: Security violation event payload [§2.6.6.7.11]
///
/// Emitted when ACE validators detect a security violation such as:
/// - Prompt injection [HSK-ACE-VAL-101]
/// - Cloud leakage [§2.6.6.7.11.5]
/// - Sensitivity violation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvt008SecurityViolation {
    /// Type of security violation (prompt_injection, cloud_leakage, etc.)
    pub violation_type: String,
    /// Human-readable description of the violation
    pub description: String,
    /// Source reference where violation was detected (if applicable)
    pub source_id: Option<String>,
    /// The pattern or content that triggered the violation
    pub trigger: String,
    /// Guard/validator that detected the violation
    pub guard_name: String,
    /// Character offset of the detected trigger (if available)
    pub offset: Option<usize>,
    /// Context snippet around the trigger (if available)
    pub context: Option<String>,
    /// Action taken (blocked, poisoned, etc.)
    pub action_taken: String,
    /// Job state transition triggered (e.g., "poisoned")
    pub job_state_transition: Option<String>,
}

/// FR-EVT-WF-RECOVERY: Workflow recovery event payload [§2.6.1]
///
/// Emitted when the system recovers an interrupted workflow at startup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvtWorkflowRecovery {
    pub workflow_run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub from_state: String,
    pub to_state: String,
    pub reason: String,
    pub last_heartbeat_ts: String,
    pub threshold_secs: u64,
}

/// FR-EVT-MT-002: Session checkpoint creation event payload
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvtSessionCheckpointCreated {
    pub event_id: String,
    pub session_id: String,
    pub checkpoint_id: String,
    pub checkpoint_artifact_id: String,
    pub message_thread_tail_id: String,
    pub reason: String,
    pub checkpointed_at: String,
    pub pending_tool_call_count: usize,
    pub thread_message_count: usize,
}

/// FR-EVT-MT-002: Session recovery attempt event payload
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvtSessionRecoveryAttempted {
    pub event_id: String,
    pub session_id: String,
    pub checkpoint_id: String,
    pub checkpoint_artifact_id: String,
    pub checkpointed_at: String,
    pub previous_state: String,
    pub reason: String,
}

/// FR-EVT-001: Terminal command event payload [A10.1.1]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalCommandEvent {
    pub job_id: Option<String>,
    pub model_id: Option<String>,
    pub session_id: Option<String>,
    pub wsids: Vec<String>,
    pub capability_set: Vec<String>,
    pub session_type: String,
    pub human_consent_obtained: bool,
    pub command: String,
    pub cwd: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub cancelled: bool,
    pub truncated_bytes: u64,
    pub stdout_ref: Option<String>,
    pub stderr_ref: Option<String>,
    pub capability_id: Option<String>,
    pub redaction_applied: bool,
    pub redacted_output: Option<String>,
}

/// FR-EVT-005: Debug Bundle export payload [11.5]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvt005DebugBundleExport {
    pub bundle_id: String,
    pub scope: String,
    pub redaction_mode: String,
    pub included_job_ids: Vec<String>,
    pub included_diagnostic_ids: Vec<String>,
    pub included_wsids: Vec<String>,
    pub event_count: usize,
    pub missing_evidence: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvtGovCheckStarted {
    pub check_id: String,
    pub session_id: String,
    pub check_descriptor_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvtGovCheckCompleted {
    pub check_id: String,
    pub session_id: String,
    pub result_status: String,
    pub duration_ms: u64,
    pub evidence_artifact_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvtGovCheckBlocked {
    pub check_id: String,
    pub session_id: String,
    pub blocked_reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrEvtGovWorkPacketActivated {
    #[serde(rename = "type")]
    pub event_type: String,
    pub event_id: String,
    pub spec_id: Option<String>,
    pub base_wp_id: String,
    pub work_packet_id: String,
    pub stub_packet_ref: String,
    pub active_packet_ref: String,
    pub traceability_registry_ref: String,
    pub task_board_ref: String,
    pub idempotency_key: String,
}

#[derive(Error, Debug)]
pub enum RecorderError {
    #[error("HSK-400-INVALID-EVENT: Event shape violation: {0}")]
    InvalidEvent(String),
    #[error("HSK-500-DB: Sink error: {0}")]
    SinkError(String),
    #[error("HSK-500-DB: Lock error")]
    LockError,
}

#[derive(Debug, Clone, Default)]
pub struct EventFilter {
    pub event_id: Option<Uuid>,
    pub job_id: Option<String>,
    pub model_session_id: Option<String>,
    pub trace_id: Option<Uuid>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    /// Storage-level filters. These must be applied before the recorder's bounded result window;
    /// filtering a globally truncated page in an API adapter can hide matching authoritative rows.
    pub actor: Option<String>,
    pub actor_id: Option<String>,
    pub surface: Option<String>,
    pub event_type: Option<String>,
    pub wsid: Option<String>,
    /// Required for account-facing reads. `None` is the explicit system-only
    /// raw path used by retention, reclaim, and internal diagnostics.
    pub resource_scope: Option<crate::swarm_orchestration::resource_scope::ResourceScopeQuery>,
}

impl EventFilter {
    pub fn for_resource_scope(
        query: crate::swarm_orchestration::resource_scope::ResourceScopeQuery,
    ) -> Self {
        Self {
            resource_scope: Some(query),
            ..Self::default()
        }
    }

    pub fn system_raw() -> Self {
        Self::default()
    }
}

#[async_trait]
pub trait FlightRecorder: Send + Sync {
    #[cfg(feature = "test-utils")]
    fn recorder_proof_control(&self) -> Option<std::sync::Arc<shutdown_proof::RecorderProofControl>> {
        None
    }

    /// Records a canonical event. MUST validate shape against FR-EVT schemas.
    async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError>;

    /// Remove every recorder row attributed to a deleted workspace. Recorders without durable
    /// workspace-scoped storage may retain the default no-op; durable implementations override it.
    async fn delete_workspace_events(&self, _workspace_id: &str) -> Result<u64, RecorderError> {
        Ok(0)
    }

    /// The store behind this recorder, for the callers that need more than the common operations:
    /// tool breadcrumbs, tool payloads, terminal output, the account reads and the confirmation of a
    /// write. A wrapper passes on the one of the recorder it wraps.
    fn recorder_store(&self) -> Option<surreal::SurrealFlightRecorder> {
        None
    }

    /// Fails unless the store holds `event_id`, recorded before, now. Recording is queued; a caller
    /// that is about to state durably that an event was recorded asks this first.
    async fn confirm_recorded(&self, event_id: Uuid) -> Result<(), RecorderError> {
        match self.recorder_store() {
            Some(store) => store.confirm(event_id).await,
            None => Ok(()),
        }
    }

    /// Enforces the retention window of the recorder (purge old rows).
    /// Returns the number of events purged.
    async fn enforce_retention(&self) -> Result<u64, RecorderError>;

    /// Lists events based on filter.
    async fn list_events(
        &self,
        filter: EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError>;

    /// Lists ALL events for a session keyed by the swarm composite `instance_id`
    /// (`<model_id>#<instance>`), matching `session_span_id = id` OR
    /// `payload.instance_id = id`. This is the "raw seam" the unified
    /// per-session transcript needs: `EventFilter` exposes only
    /// `model_session_id` (which swarm/terminal/inference events do NOT set), and
    /// `list_events` hard-caps at 200 rows — neither is sufficient to join the
    /// three id-spaces or to replay a long session.
    ///
    /// Ordering is ascending by timestamp; there is NO row cap (the caller may
    /// time-window via `from`/`to`). The default implementation returns an empty
    /// vec so a recorder without a store degrades honestly (the transcript reports the
    /// FR lane as `unavailable` rather than fabricating rows). The stored
    /// recorder overrides this with a scoped `SELECT`.
    async fn list_session_scoped_events(
        &self,
        _session_id: &str,
        _from: Option<DateTime<Utc>>,
        _to: Option<DateTime<Utc>>,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Ok(Vec::new())
    }

    /// Account-facing no-cap session replay. Implementations must apply the
    /// supplied scope before returning rows and must reject malformed or
    /// unattributed payloads after decoding.
    async fn list_session_events_for_scope(
        &self,
        session_id: &str,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
        scope: crate::swarm_orchestration::resource_scope::ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        let events = self
            .list_events(EventFilter {
                from,
                to,
                resource_scope: Some(scope),
                ..EventFilter::default()
            })
            .await?;
        Ok(events
            .into_iter()
            .filter(|event| {
                event.session_span_id.as_deref() == Some(session_id)
                    || event.payload.get("instance_id").and_then(Value::as_str) == Some(session_id)
                    || event.model_session_id.as_deref() == Some(session_id)
            })
            .collect())
    }

    /// Account-facing no-cap discovery seam. Unlike `list_events`, this is not
    /// capped at 200 rows because a session index must not silently omit older
    /// authorized sessions. Storage implementations must filter before decode
    /// and reauthorize decoded attribution.
    async fn list_resource_scoped_events(
        &self,
        scope: crate::swarm_orchestration::resource_scope::ResourceScopeQuery,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        self.list_events(EventFilter::for_resource_scope(scope))
            .await
    }
}

// ---------------------------------------------------------------------------
// FR-EVT-DISTILL-001..007: Distillation pipeline event validators [§5.3.6]
// ---------------------------------------------------------------------------

fn validate_distill_dataset_assembled_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "job_id",
            "example_count",
            "new_count",
            "replay_count",
            "min_trust_score",
        ],
    )?;
    require_fixed_string(map, "type", "distill.dataset_assembled")?;
    require_string(map, "job_id")?;
    require_number(map, "example_count")?;
    require_number(map, "new_count")?;
    require_number(map, "replay_count")?;
    require_number(map, "min_trust_score")?;
    Ok(())
}

fn validate_distill_teacher_run_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "job_id",
            "model_name",
            "tokenizer_id",
            "example_count",
        ],
    )?;
    require_fixed_string(map, "type", "distill.teacher_run")?;
    require_string(map, "job_id")?;
    require_string(map, "model_name")?;
    require_string(map, "tokenizer_id")?;
    require_number(map, "example_count")?;
    Ok(())
}

fn validate_distill_student_run_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "job_id",
            "model_name",
            "tokenizer_id",
            "example_count",
            "checkpoint_id",
        ],
    )?;
    require_fixed_string(map, "type", "distill.student_run")?;
    require_string(map, "job_id")?;
    require_string(map, "model_name")?;
    require_string(map, "tokenizer_id")?;
    require_number(map, "example_count")?;
    require_string(map, "checkpoint_id")?;
    Ok(())
}

fn validate_distill_score_computed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(map, &["type", "job_id", "example_count", "mean_score"])?;
    require_fixed_string(map, "type", "distill.score_computed")?;
    require_string(map, "job_id")?;
    require_number(map, "example_count")?;
    require_number(map, "mean_score")?;
    Ok(())
}

fn validate_distill_checkpoint_created_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "job_id",
            "checkpoint_id",
            "parent_checkpoint_id",
            "adapter_type",
            "data_signature",
        ],
    )?;
    require_fixed_string(map, "type", "distill.checkpoint_created")?;
    require_string(map, "job_id")?;
    require_string(map, "checkpoint_id")?;
    require_string_or_null(map, "parent_checkpoint_id")?;
    require_string(map, "adapter_type")?;
    require_string(map, "data_signature")?;
    Ok(())
}

fn validate_distill_eval_completed_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &[
            "type",
            "job_id",
            "checkpoint_id",
            "suite_name",
            "pass_at_1",
            "compile_success_rate",
        ],
    )?;
    require_fixed_string(map, "type", "distill.eval_completed")?;
    require_string(map, "job_id")?;
    require_string(map, "checkpoint_id")?;
    require_string(map, "suite_name")?;
    require_number(map, "pass_at_1")?;
    require_number(map, "compile_success_rate")?;
    Ok(())
}

fn validate_distill_promotion_decided_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &["type", "job_id", "checkpoint_id", "approved", "reason"],
    )?;
    require_fixed_string(map, "type", "distill.promotion_decided")?;
    require_string(map, "job_id")?;
    require_string(map, "checkpoint_id")?;
    match require_key(map, "approved")? {
        Value::Bool(_) => {}
        _ => {
            return Err(RecorderError::InvalidEvent(
                "payload field approved must be a boolean".to_string(),
            ));
        }
    }
    require_string(map, "reason")?;
    Ok(())
}

fn validate_distill_pii_detected_payload(payload: &Value) -> Result<(), RecorderError> {
    let map = payload_object(payload)?;
    require_exact_keys(
        map,
        &["type", "fr_event_id", "turn_id", "pii_kinds", "severity"],
    )?;
    require_fixed_string(map, "type", "distill.pii_detected")?;
    require_fixed_string(map, "fr_event_id", "FR-EVT-DISTILL-PII-DETECT")?;
    require_string(map, "turn_id")?;

    for kind in require_string_array(map, "pii_kinds")? {
        match kind {
            "email" | "phone" | "credit_card" | "api_key" | "windows_user_path" | "mac_address"
            | "ipv4" => {}
            _ => {
                return Err(RecorderError::InvalidEvent(format!(
                    "payload field pii_kinds contains unknown PII kind: {kind}"
                )));
            }
        }
    }

    match require_key(map, "severity")? {
        Value::String(severity) if matches!(severity.as_str(), "Low" | "Medium" | "High") => Ok(()),
        _ => Err(RecorderError::InvalidEvent(
            "payload field severity must be Low, Medium, or High".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ace::ArtifactHandle;
    use crate::governance_pack::{
        DeterminismLevel, ExportActor, ExportRecord, ExportTarget, ExporterInfo,
    };
    use crate::storage::EntityRef;
    use serde_json::json;
    use std::path::PathBuf;

    const DUMMY_SHA256: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn test_governance_pack_export_event_accepts_export_record_payload(
    ) -> Result<(), serde_json::Error> {
        let export_id = Uuid::now_v7();
        let record = ExportRecord {
            export_id,
            created_at: Utc::now(),
            actor: ExportActor::AiJob,
            job_id: None,
            source_entity_refs: vec![EntityRef {
                entity_id: "Handshake_Master_Spec_v02.112.md".to_string(),
                entity_kind: "master_spec".to_string(),
            }],
            source_hashes: vec![DUMMY_SHA256.to_string()],
            display_projection_ref: None,
            export_format: "governance_pack_template_volume".to_string(),
            exporter: ExporterInfo {
                engine_id: "handshake.governance_pack_export".to_string(),
                engine_version: "0.1.0".to_string(),
                config_hash: DUMMY_SHA256.to_string(),
            },
            determinism_level: DeterminismLevel::Bitwise,
            export_target: ExportTarget::LocalFile {
                path: PathBuf::from("C:\\\\export"),
            },
            policy_id: "SAFE_DEFAULT".to_string(),
            redactions_applied: false,
            output_artifact_handles: vec![ArtifactHandle::new(
                Uuid::now_v7(),
                "gov_pack_template_volume".to_string(),
            )],
            materialized_paths: vec!["START_HERE.md".to_string()],
            warnings: Vec::new(),
            errors: Vec::new(),
        };

        let payload = serde_json::to_value(&record)?;
        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::GovernancePackExport,
            FlightRecorderActor::Agent,
            Uuid::now_v7(),
            payload,
        );
        assert!(event.validate().is_ok());
        Ok(())
    }

    fn valid_llm_inference_payload() -> Value {
        json!({
            "type": "llm_inference",
            "trace_id": Uuid::now_v7().to_string(),
            "model_id": "llama3.2",
            "token_usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            },
            "latency_ms": null,
            "prompt_hash": null,
            "response_hash": null
        })
    }

    #[test]
    fn test_llm_inference_payload_validation_requires_trace_id_and_model_id() {
        let mut payload = valid_llm_inference_payload();
        assert!(validate_llm_inference_payload(&payload).is_ok());

        let removed = match payload.as_object_mut() {
            Some(map) => map.remove("trace_id"),
            None => {
                unreachable!("payload must be object");
            }
        };
        assert!(removed.is_some());
        assert!(matches!(
            validate_llm_inference_payload(&payload),
            Err(RecorderError::InvalidEvent(_))
        ));

        {
            match payload.as_object_mut() {
                Some(map) => {
                    map.insert("trace_id".to_string(), json!(Uuid::now_v7().to_string()));
                }
                None => {
                    unreachable!("payload must be object");
                }
            }
        }

        let removed = match payload.as_object_mut() {
            Some(map) => map.remove("model_id"),
            None => {
                unreachable!("payload must be object");
            }
        };
        assert!(removed.is_some());
        assert!(matches!(
            validate_llm_inference_payload(&payload),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    #[test]
    fn test_llm_inference_payload_validation_requires_token_usage_object() {
        let mut payload = valid_llm_inference_payload();
        assert!(validate_llm_inference_payload(&payload).is_ok());

        let removed = match payload.as_object_mut() {
            Some(map) => map.remove("token_usage"),
            None => {
                unreachable!("payload must be object");
            }
        };
        assert!(removed.is_some());
        assert!(matches!(
            validate_llm_inference_payload(&payload),
            Err(RecorderError::InvalidEvent(_))
        ));

        {
            match payload.as_object_mut() {
                Some(map) => {
                    map.insert("token_usage".to_string(), json!({"prompt_tokens": 10}));
                }
                None => {
                    unreachable!("payload must be object");
                }
            }
        }
        assert!(matches!(
            validate_llm_inference_payload(&payload),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    fn valid_mailbox_message_created_payload() -> Value {
        json!({
            "type": "gov_mailbox_message_created",
            "spec_id": "spec-1",
            "work_packet_id": "WP-1-Role-Mailbox-v1",
            "governance_mode": "gov_strict",
            "thread_id": "550e8400-e29b-41d4-a716-446655440000",
            "message_id": "550e8400-e29b-41d4-a716-446655440001",
            "from_role": "coder",
            "to_roles": ["validator"],
            "message_type": "handoff",
            "body_ref": "artifact:550e8400-e29b-41d4-a716-446655440002:/data/role_mailbox/bodies/abc",
            "body_sha256": DUMMY_SHA256,
            "idempotency_key": "550e8400-e29b-41d4-a716-446655440003",
        })
    }

    #[test]
    fn test_role_mailbox_message_created_payload_strict_validation() {
        let payload = valid_mailbox_message_created_payload();
        assert!(validate_gov_mailbox_message_created_payload(&payload).is_ok());

        // Missing key
        let mut missing = payload.clone();
        if let Some(obj) = missing.as_object_mut() {
            obj.remove("thread_id");
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_mailbox_message_created_payload(&missing),
            Err(RecorderError::InvalidEvent(_))
        ));

        // Extra key
        let mut extra = payload.clone();
        if let Some(obj) = extra.as_object_mut() {
            obj.insert("extra".to_string(), json!(1));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_mailbox_message_created_payload(&extra),
            Err(RecorderError::InvalidEvent(_))
        ));

        // Invalid governance_mode enum
        let mut invalid_enum = payload.clone();
        if let Some(obj) = invalid_enum.as_object_mut() {
            obj.insert("governance_mode".to_string(), json!("invalid"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_mailbox_message_created_payload(&invalid_enum),
            Err(RecorderError::InvalidEvent(_))
        ));

        // Forbidden body field
        let mut forbidden = payload.clone();
        if let Some(obj) = forbidden.as_object_mut() {
            obj.insert("body".to_string(), json!("leak"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_mailbox_message_created_payload(&forbidden),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    fn valid_mailbox_exported_payload() -> Value {
        json!({
            "type": "gov_mailbox_exported",
            "export_root": ".handshake/gov/ROLE_MAILBOX/",
            "export_manifest_sha256": DUMMY_SHA256,
            "thread_count": 0,
            "message_count": 0,
        })
    }

    #[test]
    fn test_role_mailbox_exported_payload_validation() {
        let payload = valid_mailbox_exported_payload();
        assert!(validate_gov_mailbox_exported_payload(&payload).is_ok());

        let mut bad_root = payload.clone();
        if let Some(obj) = bad_root.as_object_mut() {
            obj.insert(
                "export_root".to_string(),
                json!(".handshake/gov/ROLE_MAILBOX"),
            );
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_mailbox_exported_payload(&bad_root),
            Err(RecorderError::InvalidEvent(_))
        ));

        let mut gov_segment = payload.clone();
        if let Some(obj) = gov_segment.as_object_mut() {
            obj.insert("export_root".to_string(), json!(".GOV"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_mailbox_exported_payload(&gov_segment),
            Err(RecorderError::InvalidEvent(_))
        ));

        let mut docs_segment = payload.clone();
        if let Some(obj) = docs_segment.as_object_mut() {
            obj.insert("export_root".to_string(), json!("docs"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_mailbox_exported_payload(&docs_segment),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    fn valid_mailbox_transcribed_payload() -> Value {
        json!({
            "type": "gov_mailbox_transcribed",
            "thread_id": "550e8400-e29b-41d4-a716-446655440000",
            "message_id": "550e8400-e29b-41d4-a716-446655440001",
            "transcription_target_kind": "task_packet",
            "target_ref": "artifact:550e8400-e29b-41d4-a716-446655440004:/task_packets/WP-1-Role-Mailbox-v1.md",
            "target_sha256": DUMMY_SHA256,
        })
    }

    #[test]
    fn test_role_mailbox_transcribed_payload_validation() {
        let payload = valid_mailbox_transcribed_payload();
        assert!(validate_gov_mailbox_transcribed_payload(&payload).is_ok());

        let mut bad_sha = payload.clone();
        if let Some(obj) = bad_sha.as_object_mut() {
            obj.insert("target_sha256".to_string(), json!("not-a-sha"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_mailbox_transcribed_payload(&bad_sha),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    fn valid_gov_check_started_payload() -> Value {
        json!({
            "type": "governance.check.started",
            "check_id": Uuid::now_v7().to_string(),
            "session_id": Uuid::now_v7().to_string(),
            "check_descriptor_hash": "0000000000000000000000000000000000000000000000000000000000000000"
        })
    }

    #[test]
    fn test_governance_check_started_payload_validation() {
        let payload = valid_gov_check_started_payload();
        assert!(validate_gov_check_started_payload(&payload).is_ok());

        let mut missing = payload.clone();
        if let Some(obj) = missing.as_object_mut() {
            obj.remove("session_id");
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_check_started_payload(&missing),
            Err(RecorderError::InvalidEvent(_))
        ));

        let mut extra = payload.clone();
        if let Some(obj) = extra.as_object_mut() {
            obj.insert("extra".to_string(), json!(1));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_check_started_payload(&extra),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    fn valid_gov_check_completed_payload() -> Value {
        json!({
            "type": "governance.check.completed",
            "check_id": Uuid::now_v7().to_string(),
            "session_id": Uuid::now_v7().to_string(),
            "result_status": "pass",
            "duration_ms": 1200,
            "evidence_artifact_id": "artifact-123",
        })
    }

    #[test]
    fn test_governance_check_completed_payload_validation() {
        let payload = valid_gov_check_completed_payload();
        assert!(validate_gov_check_completed_payload(&payload).is_ok());

        let mut null_artifact = payload.clone();
        if let Some(obj) = null_artifact.as_object_mut() {
            obj.insert("evidence_artifact_id".to_string(), Value::Null);
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(validate_gov_check_completed_payload(&null_artifact).is_ok());

        let mut negative = payload.clone();
        if let Some(obj) = negative.as_object_mut() {
            obj.insert("duration_ms".to_string(), json!(-1));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_check_completed_payload(&negative),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    fn valid_gov_check_blocked_payload() -> Value {
        json!({
            "type": "governance.check.blocked",
            "check_id": Uuid::now_v7().to_string(),
            "session_id": Uuid::now_v7().to_string(),
            "blocked_reason": "insufficient permissions",
        })
    }

    #[test]
    fn test_governance_check_blocked_payload_validation() {
        let payload = valid_gov_check_blocked_payload();
        assert!(validate_gov_check_blocked_payload(&payload).is_ok());

        let mut missing = payload.clone();
        if let Some(obj) = missing.as_object_mut() {
            obj.remove("blocked_reason");
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_check_blocked_payload(&missing),
            Err(RecorderError::InvalidEvent(_))
        ));

        let mut extra = payload.clone();
        if let Some(obj) = extra.as_object_mut() {
            obj.insert("trace_id".to_string(), json!(Uuid::now_v7().to_string()));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_check_blocked_payload(&extra),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    fn valid_gov_decision_created_payload() -> Value {
        json!({
            "type": "gov_decision_created",
            "decision_id": "550e8400-e29b-41d4-a716-446655440000",
            "gate_type": "MicroTaskValidation",
            "target_ref": "wp/WP-1/mt/MT-1",
            "automation_level": "AUTONOMOUS",
            "decision": "approve",
            "confidence": 1.0,
            "evidence_refs": ["artifact:550e8400-e29b-41d4-a716-446655440001:.handshake/gov/governance_decisions/550e8400-e29b-41d4-a716-446655440000.json"],
            "wp_id": "WP-1",
            "mt_id": "MT-1"
        })
    }

    #[test]
    fn test_gov_automation_event_payload_validation() {
        let payload = valid_gov_decision_created_payload();
        assert!(
            validate_gov_automation_event_payload(&payload, "gov_decision_created", false).is_ok()
        );

        let mut bad_automation = payload.clone();
        if let Some(obj) = bad_automation.as_object_mut() {
            obj.insert("automation_level".to_string(), json!("BAD"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_automation_event_payload(&bad_automation, "gov_decision_created", false),
            Err(RecorderError::InvalidEvent(_))
        ));

        let mut legacy = payload.clone();
        if let Some(obj) = legacy.as_object_mut() {
            obj.insert("automation_level".to_string(), json!("ASSISTED"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(
            validate_gov_automation_event_payload(&legacy, "gov_decision_created", false).is_ok()
        );

        let mut extra = payload.clone();
        if let Some(obj) = extra.as_object_mut() {
            obj.insert("extra".to_string(), json!(true));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_automation_event_payload(&extra, "gov_decision_created", false),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    fn valid_gov_gate_transition_payload() -> Value {
        json!({
            "type": "gov_gate_transition",
            "event_id": "FR-EVT-GOV-GATES-001",
            "spec_id": "SPEC-WP-1",
            "work_packet_id": "WP-1-Governance-Workflow-Mirror-v2",
            "role": "validator",
            "gate_kind": "validator",
            "gate": "PRE_WORK",
            "verdict": "PASS",
            "gate_state_ref": ".handshake/gov/validator_gates/WP-1-Governance-Workflow-Mirror-v2.json",
            "idempotency_key": "gov_gate_transition:WP-1-Governance-Workflow-Mirror-v2:abcd1234",
        })
    }

    #[test]
    fn test_gov_gate_transition_payload_validation() {
        let payload = valid_gov_gate_transition_payload();
        assert!(validate_gov_gate_transition_payload(&payload).is_ok());

        let mut bad_role = payload.clone();
        if let Some(obj) = bad_role.as_object_mut() {
            obj.insert("role".to_string(), json!("reviewer"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_gate_transition_payload(&bad_role),
            Err(RecorderError::InvalidEvent(_))
        ));

        let mut bad_event_id = payload.clone();
        if let Some(obj) = bad_event_id.as_object_mut() {
            obj.insert("event_id".to_string(), json!("FR-EVT-GOV-WP-001"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_gate_transition_payload(&bad_event_id),
            Err(RecorderError::InvalidEvent(_))
        ));

        let mut bad_ref = payload.clone();
        if let Some(obj) = bad_ref.as_object_mut() {
            obj.insert(
                "gate_state_ref".to_string(),
                json!(".GOV/validator_gates/WP-1.json"),
            );
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_gate_transition_payload(&bad_ref),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    fn valid_gov_work_packet_activated_payload() -> Value {
        json!({
            "type": "gov_work_packet_activated",
            "event_id": "FR-EVT-GOV-WP-001",
            "spec_id": null,
            "base_wp_id": "WP-1",
            "work_packet_id": "WP-1",
            "stub_packet_ref": ".GOV/task_packets/stubs/WP-1/packet.md",
            "active_packet_ref": ".GOV/task_packets/WP-1/packet.md",
            "traceability_registry_ref": ".handshake/gov/WP_TRACEABILITY_REGISTRY.md",
            "task_board_ref": ".handshake/gov/TASK_BOARD.md",
            "idempotency_key": "gov_work_packet_activated:WP-1"
        })
    }

    #[test]
    fn test_gov_work_packet_activated_payload_validation() {
        let payload = valid_gov_work_packet_activated_payload();
        assert!(validate_gov_work_packet_activated_payload(&payload).is_ok());

        let mut wrong_registry = payload.clone();
        if let Some(obj) = wrong_registry.as_object_mut() {
            obj.insert(
                "traceability_registry_ref".to_string(),
                json!(".handshake/gov/work_packets/WP-1/traceability.json"),
            );
        } else {
            assert!(false, "expected payload to be a JSON object");
        }
        assert!(matches!(
            validate_gov_work_packet_activated_payload(&wrong_registry),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    #[test]
    fn test_memory_event_payload_validation_accepts_hash_only_shapes() {
        let proposed = json!({
            "type": "memory_write_proposed",
            "event_code": "FR-EVT-MEM-001",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "proposal_hash": DUMMY_SHA256,
            "artifact_ref": format!("artifact://sha256/{DUMMY_SHA256}"),
            "scope_refs": [{
                "artefact_type": "workspace",
                "artefact_id": "550e8400-e29b-41d4-a716-446655440001",
                "selector": "self"
            }],
            "op_count": 2,
            "requires_review_count": 1
        });
        assert!(validate_memory_write_proposed_payload(&proposed).is_ok());

        let reviewed = json!({
            "type": "memory_write_reviewed",
            "event_code": "FR-EVT-MEM-002",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "decision": "approved",
            "reviewer_kind": "user",
            "commit_report_ref": format!("artifact://sha256/{DUMMY_SHA256}")
        });
        assert!(validate_memory_write_reviewed_payload(&reviewed).is_ok());

        let committed = json!({
            "type": "memory_write_committed",
            "event_code": "FR-EVT-MEM-003",
            "commit_id": "550e8400-e29b-41d4-a716-446655440002",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "commit_report_hash": DUMMY_SHA256,
            "artifact_ref": format!("artifact://sha256/{DUMMY_SHA256}"),
            "changed_memory_ids_hash": DUMMY_SHA256
        });
        assert!(validate_memory_write_committed_payload(&committed).is_ok());

        let pack_built = json!({
            "type": "memory_pack_built",
            "event_code": "FR-EVT-MEM-004",
            "pack_id": "550e8400-e29b-41d4-a716-446655440003",
            "memory_pack_hash": DUMMY_SHA256,
            "artifact_ref": format!("artifact://sha256/{DUMMY_SHA256}"),
            "memory_policy": "WORKSPACE_SCOPED",
            "scope_refs": [{
                "artefact_type": "workspace",
                "artefact_id": "550e8400-e29b-41d4-a716-446655440001",
                "selector": "self"
            }],
            "item_count": 4,
            "token_estimate": 128,
            "truncation_occurred": false
        });
        assert!(validate_memory_pack_built_payload(&pack_built).is_ok());

        let status_changed = json!({
            "type": "memory_item_status_changed",
            "event_code": "FR-EVT-MEM-005",
            "memory_id": "mem_001",
            "previous_status": "active",
            "new_status": "superseded",
            "reason": "supersede",
            "actor": "policy"
        });
        assert!(validate_memory_item_status_changed_payload(&status_changed).is_ok());
    }

    #[test]
    fn test_memory_event_payload_validation_rejects_unexpected_content_fields() {
        let mut payload = json!({
            "type": "memory_write_proposed",
            "event_code": "FR-EVT-MEM-001",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "proposal_hash": DUMMY_SHA256,
            "artifact_ref": format!("artifact://sha256/{DUMMY_SHA256}"),
            "scope_refs": [],
            "op_count": 1,
            "requires_review_count": 0
        });
        if let Some(map) = payload.as_object_mut() {
            map.insert("raw_memory_text".to_string(), json!("forbidden"));
        } else {
            assert!(false, "expected payload to be a JSON object");
        }

        assert!(matches!(
            validate_memory_write_proposed_payload(&payload),
            Err(RecorderError::InvalidEvent(_))
        ));
    }

    #[test]
    fn test_memory_event_payload_validation_rejects_legacy_keys_and_invalid_enums() {
        let legacy_event_id = json!({
            "type": "memory_write_proposed",
            "event_id": "FR-EVT-MEM-001",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "proposal_hash": DUMMY_SHA256,
            "artifact_ref": {
                "artifact_id": "550e8400-e29b-41d4-a716-44665544000e",
                "path": "/workspaces/550e8400-e29b-41d4-a716-446655440001/memory/proposals/550e8400-e29b-41d4-a716-446655440000/artifact"
            },
            "scope_refs": [],
            "op_count": 1,
            "requires_review_count": 1
        });
        assert!(validate_memory_write_proposed_payload(&legacy_event_id).is_err());

        let mismatched_artifact_digest = json!({
            "type": "memory_write_proposed",
            "event_code": "FR-EVT-MEM-001",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "proposal_hash": DUMMY_SHA256,
            "artifact_ref": format!("artifact://sha256/{}", "b".repeat(64)),
            "scope_refs": [],
            "op_count": 1,
            "requires_review_count": 1
        });
        assert!(validate_memory_write_proposed_payload(&mismatched_artifact_digest).is_err());

        let impossible_counts = json!({
            "type": "memory_write_proposed",
            "event_code": "FR-EVT-MEM-001",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "proposal_hash": DUMMY_SHA256,
            "artifact_ref": format!("artifact://sha256/{DUMMY_SHA256}"),
            "scope_refs": [],
            "op_count": 1,
            "requires_review_count": 2
        });
        assert!(validate_memory_write_proposed_payload(&impossible_counts).is_err());

        let invalid_review = json!({
            "type": "memory_write_reviewed",
            "event_code": "FR-EVT-MEM-002",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "decision": "accepted",
            "reviewer_kind": "operator"
        });
        assert!(validate_memory_write_reviewed_payload(&invalid_review).is_err());

        let review_with_unknown_field = json!({
            "type": "memory_write_reviewed",
            "event_code": "FR-EVT-MEM-002",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "decision": "approved",
            "reviewer_kind": "user",
            "unexpected": true
        });
        assert!(validate_memory_write_reviewed_payload(&review_with_unknown_field).is_err());

        let legacy_commit_artifact = json!({
            "type": "memory_write_committed",
            "event_code": "FR-EVT-MEM-003",
            "commit_id": "550e8400-e29b-41d4-a716-446655440002",
            "proposal_id": "550e8400-e29b-41d4-a716-446655440000",
            "commit_report_hash": DUMMY_SHA256,
            "artifact_ref": {
                "artifact_id": "550e8400-e29b-41d4-a716-44665544000c",
                "path": ".handshake/fems/commits/550e8400-e29b-41d4-a716-446655440002.json"
            },
            "changed_memory_ids_hash": DUMMY_SHA256
        });
        assert!(validate_memory_write_committed_payload(&legacy_commit_artifact).is_err());

        let legacy_pack_artifact = json!({
            "type": "memory_pack_built",
            "event_code": "FR-EVT-MEM-004",
            "pack_id": "550e8400-e29b-41d4-a716-446655440003",
            "memory_pack_hash": DUMMY_SHA256,
            "artifact_ref": {
                "artifact_id": "550e8400-e29b-41d4-a716-44665544000d",
                "path": ".handshake/fems/packs/550e8400-e29b-41d4-a716-446655440003.json"
            },
            "memory_policy": "WORKSPACE_SCOPED",
            "scope_refs": [],
            "item_count": 1,
            "token_estimate": 32,
            "truncation_occurred": false
        });
        assert!(validate_memory_pack_built_payload(&legacy_pack_artifact).is_err());

        let invalid_status = json!({
            "type": "memory_item_status_changed",
            "event_code": "FR-EVT-MEM-005",
            "memory_id": "mem_001",
            "previous_status": "active",
            "new_status": "deleted",
            "reason": "delete",
            "actor": "assistant"
        });
        assert!(validate_memory_item_status_changed_payload(&invalid_status).is_err());
    }

    // -----------------------------------------------------------------------
    // FR-EVT-DISTILL: Distillation pipeline events [§5.3.6]
    // -----------------------------------------------------------------------

    fn distill_event(event_type: FlightRecorderEventType, payload: Value) -> FlightRecorderEvent {
        FlightRecorderEvent::new(
            event_type,
            FlightRecorderActor::System,
            Uuid::now_v7(),
            payload,
        )
    }

    #[test]
    fn flight_recorder_distill_dataset_assembled_valid() {
        let event = distill_event(
            FlightRecorderEventType::DistillDatasetAssembled,
            json!({
                "type": "distill.dataset_assembled",
                "job_id": Uuid::now_v7().to_string(),
                "example_count": 100,
                "new_count": 70,
                "replay_count": 30,
                "min_trust_score": 0.1
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_distill_dataset_assembled_rejects_missing_field() {
        let event = distill_event(
            FlightRecorderEventType::DistillDatasetAssembled,
            json!({
                "type": "distill.dataset_assembled",
                "job_id": Uuid::now_v7().to_string(),
                "example_count": 100
            }),
        );
        assert!(event.validate().is_err());
    }

    #[test]
    fn flight_recorder_distill_teacher_run_valid() {
        let event = distill_event(
            FlightRecorderEventType::DistillTeacherRun,
            json!({
                "type": "distill.teacher_run",
                "job_id": Uuid::now_v7().to_string(),
                "model_name": "gpt-4o",
                "tokenizer_id": "cl100k_base",
                "example_count": 50
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_distill_student_run_valid() {
        let event = distill_event(
            FlightRecorderEventType::DistillStudentRun,
            json!({
                "type": "distill.student_run",
                "job_id": Uuid::now_v7().to_string(),
                "model_name": "codellama-7b",
                "tokenizer_id": "llama_tokenizer",
                "example_count": 50,
                "checkpoint_id": Uuid::now_v7().to_string()
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_distill_score_computed_valid() {
        let event = distill_event(
            FlightRecorderEventType::DistillScoreComputed,
            json!({
                "type": "distill.score_computed",
                "job_id": Uuid::now_v7().to_string(),
                "example_count": 100,
                "mean_score": 0.82
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_loom_projection_rebuilt_valid() {
        // MT-190: compile + regenerate both validate.
        for op in ["compile", "regenerate"] {
            let event = distill_event(
                FlightRecorderEventType::LoomProjectionRebuilt,
                json!({
                    "type": "loom_projection_rebuilt",
                    "workspace_id": "WS-1",
                    "projection_id": "LWP-abc",
                    "operation": op,
                    "source_block_count": 3,
                }),
            );
            assert!(event.validate().is_ok(), "{op}: {:?}", event.validate());
        }
        assert_eq!(
            FlightRecorderEventType::LoomProjectionRebuilt.to_string(),
            "loom_projection_rebuilt"
        );
    }

    #[test]
    fn flight_recorder_loom_view_queried_accepts_favorites() {
        let event = distill_event(
            FlightRecorderEventType::LoomViewQueried,
            json!({
                "type": "loom_view_queried",
                "workspace_id": "WS-1",
                "view_type": "favorites",
                "filter_count": 0,
                "result_count": 1,
                "duration_ms": 12
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_loom_projection_rebuilt_rejects_bad_payload() {
        // Wrong operation value.
        let bad_op = distill_event(
            FlightRecorderEventType::LoomProjectionRebuilt,
            json!({
                "type": "loom_projection_rebuilt",
                "workspace_id": "WS-1",
                "projection_id": "LWP-abc",
                "operation": "frobnicate",
                "source_block_count": 1,
            }),
        );
        assert!(bad_op.validate().is_err(), "bad operation must be rejected");

        // Missing a required key.
        let missing = distill_event(
            FlightRecorderEventType::LoomProjectionRebuilt,
            json!({
                "type": "loom_projection_rebuilt",
                "workspace_id": "WS-1",
                "operation": "compile",
                "source_block_count": 1,
            }),
        );
        assert!(
            missing.validate().is_err(),
            "missing projection_id must be rejected"
        );

        // Wrong fixed type string.
        let wrong_type = distill_event(
            FlightRecorderEventType::LoomProjectionRebuilt,
            json!({
                "type": "loom_view_queried",
                "workspace_id": "WS-1",
                "projection_id": "LWP-abc",
                "operation": "compile",
                "source_block_count": 1,
            }),
        );
        assert!(
            wrong_type.validate().is_err(),
            "wrong type string must be rejected"
        );
    }

    #[test]
    fn flight_recorder_distill_checkpoint_created_valid() {
        let event = distill_event(
            FlightRecorderEventType::DistillCheckpointCreated,
            json!({
                "type": "distill.checkpoint_created",
                "job_id": Uuid::now_v7().to_string(),
                "checkpoint_id": Uuid::now_v7().to_string(),
                "parent_checkpoint_id": null,
                "adapter_type": "dora",
                "data_signature": "sha256:abcdef0123456789"
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_distill_checkpoint_created_with_parent() {
        let event = distill_event(
            FlightRecorderEventType::DistillCheckpointCreated,
            json!({
                "type": "distill.checkpoint_created",
                "job_id": Uuid::now_v7().to_string(),
                "checkpoint_id": Uuid::now_v7().to_string(),
                "parent_checkpoint_id": Uuid::now_v7().to_string(),
                "adapter_type": "lora",
                "data_signature": "sha256:abcdef0123456789"
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_distill_eval_completed_valid() {
        let event = distill_event(
            FlightRecorderEventType::DistillEvalCompleted,
            json!({
                "type": "distill.eval_completed",
                "job_id": Uuid::now_v7().to_string(),
                "checkpoint_id": Uuid::now_v7().to_string(),
                "suite_name": "core_code_eval_v1",
                "pass_at_1": 0.85,
                "compile_success_rate": 0.98
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_distill_promotion_decided_approved() {
        let event = distill_event(
            FlightRecorderEventType::DistillPromotionDecided,
            json!({
                "type": "distill.promotion_decided",
                "job_id": Uuid::now_v7().to_string(),
                "checkpoint_id": Uuid::now_v7().to_string(),
                "approved": true,
                "reason": "all gates passed"
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_distill_promotion_decided_rejected() {
        let event = distill_event(
            FlightRecorderEventType::DistillPromotionDecided,
            json!({
                "type": "distill.promotion_decided",
                "job_id": Uuid::now_v7().to_string(),
                "checkpoint_id": Uuid::now_v7().to_string(),
                "approved": false,
                "reason": "pass@1 regressed vs previous"
            }),
        );
        assert!(event.validate().is_ok(), "{:?}", event.validate());
    }

    #[test]
    fn flight_recorder_distill_promotion_rejects_non_bool_approved() {
        let event = distill_event(
            FlightRecorderEventType::DistillPromotionDecided,
            json!({
                "type": "distill.promotion_decided",
                "job_id": Uuid::now_v7().to_string(),
                "checkpoint_id": Uuid::now_v7().to_string(),
                "approved": "yes",
                "reason": "all gates passed"
            }),
        );
        assert!(event.validate().is_err());
    }

    #[test]
    fn flight_recorder_distill_display_strings() {
        assert_eq!(
            FlightRecorderEventType::DistillDatasetAssembled.to_string(),
            "distill.dataset_assembled"
        );
        assert_eq!(
            FlightRecorderEventType::DistillTeacherRun.to_string(),
            "distill.teacher_run"
        );
        assert_eq!(
            FlightRecorderEventType::DistillStudentRun.to_string(),
            "distill.student_run"
        );
        assert_eq!(
            FlightRecorderEventType::DistillScoreComputed.to_string(),
            "distill.score_computed"
        );
        assert_eq!(
            FlightRecorderEventType::DistillCheckpointCreated.to_string(),
            "distill.checkpoint_created"
        );
        assert_eq!(
            FlightRecorderEventType::DistillEvalCompleted.to_string(),
            "distill.eval_completed"
        );
        assert_eq!(
            FlightRecorderEventType::DistillPromotionDecided.to_string(),
            "distill.promotion_decided"
        );
        assert_eq!(
            FlightRecorderEventType::DistillPiiDetected.to_string(),
            "distill.pii_detected"
        );
    }
}
