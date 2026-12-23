//! Dexterity model-lane persistence.
//!
//! Dexterity is the operator-facing name for the internal kernel that launches,
//! switches, and records local, cloud, CLI, human, subagent, and validator
//! lanes. The stable wire/schema names remain `ModelLaneRun`, `ModelLane`, and
//! `ModelLaneMessage`.

use std::sync::atomic::{AtomicI64, Ordering as AtomicOrdering};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    ops::Deref,
    sync::Arc,
};

use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::OnceCell;
use uuid::Uuid;
use yrs::{
    updates::{decoder::Decode, encoder::Encode},
    Doc, ReadTxn, StateVector, Transact, Update, Text, Map, GetString, Out, Any,
};

use crate::kernel::{
    context_bundle::{canonical_json_bytes, ContextBundle},
    crdt::{
        actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1},
        persistence::{
            validate_crdt_update_record, CrdtReplayMetadataV1, CrdtStorageAuthorityPosture,
            CrdtUpdateRecordV1, CRDT_UPDATE_RECORD_SCHEMA_ID,
        },
        snapshot::{
            validate_crdt_snapshot_record, CrdtSnapshotRecordV1, CRDT_SNAPSHOT_RECORD_SCHEMA_ID,
        },
        state_vector::KnowledgeStateVectorV1,
    },
    KernelActor, KernelEvent, KernelEventType, NewKernelEvent,
};
use crate::model_runtime::ProviderKind;
use crate::storage::surreal::{
    bootstrap_cloud_model_lane_schema, CloudModelLaneRecordKind, CloudModelLaneScope,
    CloudModelLaneStore, CloudModelLaneStoredRow, ModelLaneRecordKind as SurrealRecordKind,
    ModelLaneScope as SurrealModelLaneScope, RecoveryBodyStep, SurrealCrdtLeaseClaimOutcome,
    SurrealCrdtUpdateAppendOutcome, SurrealModelLaneCrdtEventWrite, SurrealModelLaneCrdtGuard,
    SurrealModelLaneCrdtLeaseHistory, SurrealModelLaneCrdtLeaseWrite,
    SurrealModelLaneCrdtProposalRecord, SurrealModelLaneCrdtProposalWrite,
    SurrealModelLaneCrdtSnapshot, SurrealModelLaneCrdtUpdate, SurrealModelLaneMessageGuard,
    SurrealModelLaneRecord, SurrealModelLaneRoutingAttemptWrite, SurrealModelLaneRoutingClaim,
    SurrealModelLaneRoutingCommit, SurrealModelLaneRoutingEventWrite,
    SurrealModelLaneRoutingExecutionRow, SurrealModelLaneRoutingExecutionWrite,
    SurrealModelLaneRoutingOutboxRow, SurrealModelLaneRoutingOutboxWrite, SurrealModelLaneStore,
    SurrealModelLaneWrite, SurrealStorage, SurrealStorageError,
};
use crate::storage::StorageError;

use handshake_model_lane_navigation::{
    assemble_navigation_projection, one_navigation_run_id, ModelLaneNavigationError,
};

use super::error::SwarmError;
use super::factory::LiveSession;
use super::ids::{ByokCloudProvider, SpawnRequest};
use super::resource_scope::{
    AccessSpaceRef, AccountBoundAuthority, ActorPrincipalId, AuthenticatedSessionRef,
    ExactResourceScopeAttribution, OwnerAccountId, ResourceAccessContext,
    ResourceAccessLifecycleRegistry, ResourceScope, ResourceScopeQuery, ScopeDenied,
    WorkspaceScopeRef,
};

const SOURCE_COMPONENT: &str = "dexterity_model_lane";
const MAX_CONTEXT_BUNDLE_LOOM_REFS: usize = 64;
const MAX_CONTEXT_BUNDLE_MEMORY_PACK_REFS: usize = 16;
static CLOUD_EVENT_SEQUENCE: AtomicI64 = AtomicI64::new(0);

macro_rules! promotion_query {
    ($transaction:expr, $provider:expr, $ordinary:ident, $provided:ident $(, $argument:expr)* $(,)?) => {
        async {
            match $transaction {
                Some(transaction) => $provider.$provided(transaction $(, $argument)*).await,
                None => $provider.$ordinary($($argument),*).await,
            }
        }
    };
}

#[derive(Debug, Error)]
pub enum ModelLaneError {
    #[error("invalid model lane input: {0}")]
    InvalidInput(String),
    #[error("model lane authority denied: {0}")]
    AuthorityDenied(String),
    /// HBR-PRIV-002 default-deny. Carries only the stable denial reason code and
    /// no identifiers or row contents, so surfacing it can never become a
    /// metadata side channel for the resource that was withheld.
    #[error("model lane resource scope denied: {0}")]
    ScopeDenied(#[from] ScopeDenied),
    #[error("model lane idempotency conflict: {0}")]
    IdempotencyConflict(String),
    #[error("model lane ambiguous lookup: {0}")]
    AmbiguousLookup(String),
    #[error("model lane not found: {0}")]
    NotFound(String),
    #[error("model lane recovery provenance unverifiable")]
    RecoveryProvenanceUnverifiable,
    #[error("model lane integrity violation: {0}")]
    IntegrityViolation(String),
    #[error("model lane storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("model lane embedded SurrealDB error: {0}")]
    Surreal(#[from] SurrealStorageError),
    #[error("model lane json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl ModelLaneError {
    /// The refusal of a lane restart whose first launch grant does not hold any more.
    pub(crate) fn launch_grant_refused() -> Self {
        Self::AuthorityDenied(LANE_LAUNCH_GRANT_REFUSED.to_owned())
    }

    /// Whether a lane restart was refused because the grant of its first launch does not hold any more.
    pub(crate) fn is_launch_grant_refusal(&self) -> bool {
        matches!(self, Self::AuthorityDenied(reason) if reason == LANE_LAUNCH_GRANT_REFUSED)
    }

    /// A launch on a stored run found the run or its lane gone, or its lane write returned no row. The
    /// database hides both once the grant of the launch ends, so this settles nothing. Its text counts as
    /// inconclusive for a routing stage.
    pub(crate) fn launch_records_hidden() -> Self {
        Self::AuthorityDenied(LAUNCH_RECORDS_HIDDEN.to_owned())
    }

    /// Whether the failed save of a lane restart stored nothing for certain, or found its records hidden.
    /// A delayed save can still have been stored.
    fn launch_save_was_refused(&self) -> bool {
        match self {
            Self::Surreal(error) => {
                matches!(error, SurrealStorageError::InvalidModelLaneRecord { .. })
            }
            Self::Storage(_) => false,
            _ => true,
        }
    }
}

#[cfg(feature = "test-utils")]
use crate::storage::surreal::resource_authority::diagnostics_projection_probe;

pub type ModelLaneResult<T> = Result<T, ModelLaneError>;

impl From<crate::storage::surreal::resource_authority::ResourceAuthorityError> for ModelLaneError {
    fn from(error: crate::storage::surreal::resource_authority::ResourceAuthorityError) -> Self {
        use crate::storage::surreal::resource_authority::ResourceAuthorityError;
        match error {
            ResourceAuthorityError::Storage(error) => Self::Surreal(error),
            ResourceAuthorityError::Denied { .. } => Self::AuthorityDenied("resource authority denied".into()),
            ResourceAuthorityError::InvalidInput(message) => Self::InvalidInput(message.into()),
            error @ ResourceAuthorityError::Entropy(_) => Self::Surreal(error.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactOperatorApprovalRequest {
    pub operation_id: Uuid,
    pub approval: handshake_role_authority::domain::ApproveOperatorArtifact,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatorRunnerRegistrationBinding {
    pub producer_registration_ref: String,
    pub producer_instance_ref: String,
    pub producer_spawn_generation: u64,
    pub producer_registered_principal: ActorPrincipalId,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidatorRunnerRuntimeSelection {
    pub instance_ref: String,
    pub spawn_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceValidatorRunnerDesignationInput {
    pub operation_id: uuid::Uuid,
    pub action: handshake_role_authority::domain::ActionKey,
    pub scope: ExactResourceScopeAttribution,
    pub run: handshake_role_authority::domain::RunBinding,
    pub subject: handshake_role_authority::domain::ArtifactSubject,
    pub expected: handshake_role_authority::domain::ExpectedBase,
    pub retention: handshake_role_authority::domain::RetentionBinding,
    pub runner: ValidatorRunnerRuntimeSelection,
    // Actual caller-supplied data. No default, generated ID or inferred revision.
    pub requested_task_snapshot: serde_json::Value,
}

impl WorkspaceValidatorRunnerDesignationInput {
    pub fn requested_task_snapshot(&self) -> &serde_json::Value {
        &self.requested_task_snapshot
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceValidatorRunnerDesignationRequest {
    pub operation_id: Uuid,
    pub action: handshake_role_authority::domain::ActionKey,
    pub scope: ExactResourceScopeAttribution,
    pub run: handshake_role_authority::domain::RunBinding,
    pub subject: handshake_role_authority::domain::ArtifactSubject,
    pub expected: handshake_role_authority::domain::ExpectedBase,
    pub retention: handshake_role_authority::domain::RetentionBinding,
    pub runner: ValidatorRunnerRegistrationBinding,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ArtifactOperatorApprovalRecord {
    receipt: handshake_role_authority::domain::RoleReceipt,
}

impl ArtifactOperatorApprovalRecord {
    pub fn receipt(&self) -> &handshake_role_authority::domain::RoleReceipt { &self.receipt }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkspaceValidatorRunnerDesignationRecord {
    request: WorkspaceValidatorRunnerDesignationRequest,
    event: handshake_role_authority::domain::CanonicalEventKey,
    content_hash: handshake_role_authority::domain::ContentSha256,
}

impl WorkspaceValidatorRunnerDesignationRecord {
    pub fn request(&self) -> &WorkspaceValidatorRunnerDesignationRequest { &self.request }
    pub fn event(&self) -> &handshake_role_authority::domain::CanonicalEventKey { &self.event }
    pub fn content_hash(&self) -> &handshake_role_authority::domain::ContentSha256 { &self.content_hash }
}

#[derive(Clone, Debug)]
pub(crate) enum WorkspaceOwnerActionCommand {
    IssueArtifactApproval(ArtifactOperatorApprovalRequest),
    IssueRunnerDesignation(WorkspaceValidatorRunnerDesignationRequest),
}

impl WorkspaceOwnerActionCommand {
    pub(crate) fn operation_id(&self) -> Uuid {
        match self {
            Self::IssueArtifactApproval(request) => request.operation_id,
            Self::IssueRunnerDesignation(request) => request.operation_id,
        }
    }

    pub(crate) fn claimed_scope(&self) -> &ExactResourceScopeAttribution {
        match self {
            Self::IssueArtifactApproval(request) => &request.approval.scope,
            Self::IssueRunnerDesignation(request) => &request.scope,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum WorkspaceOwnerActionResult {
    ArtifactApproval(handshake_role_authority::domain::RoleReceipt),
    RunnerDesignation {
        request: WorkspaceValidatorRunnerDesignationRequest,
        event: handshake_role_authority::domain::CanonicalEventKey,
        content_hash: handshake_role_authority::domain::ContentSha256,
    },
}

#[derive(Clone, Debug)]
pub struct RoleEvidenceConsumeSelector {
    pub evidence_ref: handshake_role_authority::domain::RoleEvidenceRef,
    pub expectation: handshake_role_authority::domain::ResolutionExpectation,
    pub designation_ref: Option<handshake_role_authority::domain::DesignationRef>,
    pub producer: Option<ValidatorRunnerRegistrationBinding>,
}

#[derive(Clone, Debug)]
pub struct FinalPromotionAuthoritySelectors {
    pub operator: RoleEvidenceConsumeSelector,
    pub validator: RoleEvidenceConsumeSelector,
}

fn validate_final_promotion_authority_selectors(
    selectors: &FinalPromotionAuthoritySelectors,
    input: &NewModelLanePromotionDecision,
) -> ModelLaneResult<()> {
    use handshake_role_authority::domain::{Purpose, Role};
    let operator = &selectors.operator.expectation;
    let validator = &selectors.validator.expectation;
    if operator.role != Role::Operator || validator.role != Role::Validator
        || operator.purpose != Purpose::PriorSelection || validator.purpose != Purpose::PriorSelection
        || operator.run != validator.run || operator.subject != validator.subject
        || operator.expected != validator.expected
        || input.run_id != operator.run.run_id || input.trace_id != operator.run.trace_id
        || input.coordinator_session_id != operator.run.coordinator_session_id
        || input.owner_session != operator.run.owner_session
        || input.work_packet_id.as_deref() != Some(operator.run.work_packet_id.as_str())
        || input.micro_task_id.as_deref() != Some(operator.run.micro_task_id.as_str())
        || input.task_board_id.as_deref() != Some(operator.run.task_board_id.as_str())
        || selectors.validator.designation_ref.is_none() || selectors.validator.producer.is_none()
    {
        return Err(ModelLaneError::AuthorityDenied("final promotion does not bind both canonical role expectations".into()));
    }
    Ok(())
}

fn final_promotion_positive_binding_matches(
    selectors: &FinalPromotionAuthoritySelectors,
    input: &NewModelLanePromotionDecision,
) -> bool {
    let expected = &selectors.operator.expectation;
    input.operator_authority_ref.as_deref() == Some(selectors.operator.evidence_ref.as_str())
        && input.validator_authority_ref.as_deref() == Some(selectors.validator.evidence_ref.as_str())
        && input.promoted_artifact_ref.as_deref() == Some(expected.subject.artifact_ref.as_str())
        && input.promoted_artifact_sha256.as_deref() == Some(expected.subject.sha256.to_hex().as_str())
        && input.promoted_artifact_version.as_deref() == Some(expected.subject.version.as_str())
        && input.expected_event_ledger_aggregate_id == expected.expected.aggregate_id
        && u64::try_from(input.expected_event_ledger_version).ok() == Some(expected.expected.aggregate_version)
        && input.schema_id == expected.expected.schema_id
        && input.base_snapshot_ref == expected.expected.base_ref.as_deref().unwrap_or("not-applicable")
        && input.state_vector == expected.expected.base_vector_ref.as_deref().unwrap_or("not-applicable")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RoutingStageAcknowledgementIntent {
    Operator(handshake_role_authority::domain::AcknowledgeOperatorStage),
    Validator(handshake_role_authority::domain::AcknowledgeValidatorStage),
}

impl RoutingStageAcknowledgementIntent {
    pub(crate) fn claimed_scope(&self) -> &ExactResourceScopeAttribution {
        match self {
            Self::Operator(intent) => &intent.scope,
            Self::Validator(intent) => &intent.scope,
        }
    }

    pub(crate) fn stage(&self) -> &handshake_role_authority::domain::StageAckKey {
        match self {
            Self::Operator(intent) => &intent.stage,
            Self::Validator(intent) => &intent.stage,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum RoleConsumptionCommand {
    IssueInitialValidatorVerdict {
        operation_id: Uuid,
        operator: RoleEvidenceConsumeSelector,
        issuance: Arc<crate::storage::surreal::resource_authority::InitialValidatorIssuance>,
    },
    ReviewInvocation { operation_id: Uuid, selector: RoleEvidenceConsumeSelector },
    AcknowledgeRoutingStage {
        operation_id: Uuid,
        selector: RoleEvidenceConsumeSelector,
        execution_id: String,
        stage_id: String,
        message_id: String,
        acknowledgement: RoutingStageAcknowledgementIntent,
    },
    RecordReviewCompletion {
        operation_id: Uuid,
        selector: RoleEvidenceConsumeSelector,
        verdict: handshake_role_authority::domain::RecordValidatorVerdict,
    },
    ResolvePromotion {
        operation_id: Uuid,
        selectors: FinalPromotionAuthoritySelectors,
        input: NewModelLanePromotionDecision,
    },
}

impl RoleConsumptionCommand {
    pub(crate) fn operation_id(&self) -> Uuid {
        match self {
            Self::IssueInitialValidatorVerdict { operation_id, .. } => *operation_id,
            Self::ReviewInvocation { operation_id, .. }
            | Self::AcknowledgeRoutingStage { operation_id, .. }
            | Self::RecordReviewCompletion { operation_id, .. }
            | Self::ResolvePromotion { operation_id, .. } => *operation_id,
        }
    }

    pub(crate) fn evidence_selectors(&self) -> Vec<&RoleEvidenceConsumeSelector> {
        match self {
            Self::IssueInitialValidatorVerdict { operator, .. } => vec![operator],
            Self::ReviewInvocation { selector, .. }
            | Self::AcknowledgeRoutingStage { selector, .. }
            | Self::RecordReviewCompletion { selector, .. } => vec![selector],
            Self::ResolvePromotion { selectors, .. } => vec![&selectors.operator, &selectors.validator],
        }
    }
}

pub(crate) enum RoleConsumptionResult {
    ReviewInvocation(handshake_role_authority::domain::RoleReceipt),
    ReviewCompletion(handshake_role_authority::domain::RoleReceipt),
    Promotion(ModelLanePromotionDecisionRecord),
    RoutingStageAcknowledgement(super::routing_execution::ModelLaneRoutingExecutionState),
}

// Owned comparison data only; successful publication requires a fresh guarded reread.
pub(crate) struct RoutingAuthorityCommitReadback {
    operation_id: Uuid,
    current_scope: ExactResourceScopeAttribution,
    scope: SurrealModelLaneScope,
    execution: SurrealModelLaneRoutingExecutionRow,
    attempts: Vec<crate::storage::surreal::SurrealModelLaneRoutingAttemptRow>,
    outbox: Vec<SurrealModelLaneRoutingOutboxRow>,
}

pub(crate) struct RoutingAuthorityCaptureInputs {
    execution: super::routing_execution::ModelLaneRoutingExecutionState,
    run: ModelLaneRunRecord,
    stage_id: String,
    request: ModelLaneMessageRecord,
    response: ModelLaneMessageRecord,
    artifact: ModelLaneContextBundleArtifactBindingRecord,
}

impl RoutingAuthorityCaptureInputs {
    pub(crate) fn execution(&self) -> &super::routing_execution::ModelLaneRoutingExecutionState { &self.execution }
    pub(crate) fn run(&self) -> &ModelLaneRunRecord { &self.run }
    pub(crate) fn request(&self) -> &ModelLaneMessageRecord { &self.request }
    pub(crate) fn response(&self) -> &ModelLaneMessageRecord { &self.response }
    pub(crate) fn artifact(&self) -> &ModelLaneContextBundleArtifactBindingRecord { &self.artifact }

    pub(crate) fn stage_ack_key(&self) -> ModelLaneResult<handshake_role_authority::domain::StageAckKey> {
        let stage = self.execution.stages.get(&self.stage_id)
            .ok_or_else(|| ModelLaneError::IntegrityViolation("canonical capture stage is unavailable".into()))?;
        let reference = stage.authority_ref.as_deref()
            .ok_or_else(|| ModelLaneError::AuthorityDenied("canonical stage has no prior authority reference".into()))?;
        let prior_receipt_ref = handshake_role_authority::domain::RoleEvidenceRef::parse(reference)
            .map_err(|error| ModelLaneError::InvalidInput(error.to_string()))?;
        Ok(handshake_role_authority::domain::StageAckKey {
            execution_id: self.execution.execution_id.clone(), stage_id: self.stage_id.clone(),
            lane_id: self.response.from_lane_id.clone(),
            authority_request_message_ref: self.request.message_id.clone(), prior_receipt_ref,
            selecting_decision_id: Some(self.execution.selecting_decision_id.clone()),
        })
    }

    pub(crate) fn subject(&self) -> ModelLaneResult<handshake_role_authority::domain::ArtifactSubject> {
        let version = self.artifact.payload_json.get("artifact_version").and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ModelLaneError::IntegrityViolation("canonical authority artifact has no version".into()))?;
        Ok(handshake_role_authority::domain::ArtifactSubject {
            artifact_ref: self.artifact.artifact_ref.clone(), manifest_ref: self.artifact.artifact_manifest_ref.clone(),
            version: version.to_owned(),
            sha256: handshake_role_authority::domain::ContentSha256::from_hex(&self.artifact.artifact_sha256)
                .map_err(|error| ModelLaneError::IntegrityViolation(error.to_string()))?,
        })
    }
}

impl From<ModelLaneNavigationError> for ModelLaneError {
    fn from(error: ModelLaneNavigationError) -> Self {
        match error {
            ModelLaneNavigationError::InvalidInput(message) => Self::InvalidInput(message),
            ModelLaneNavigationError::AmbiguousLookup(message) => Self::AmbiguousLookup(message),
            ModelLaneNavigationError::NotFound(message) => Self::NotFound(message),
        }
    }
}

#[derive(Clone)]
pub struct ModelLaneStore {
    storage: SurrealStorage,
    provider: Arc<OnceCell<SurrealModelLaneStore>>,
    model_catalog: Option<Arc<crate::model_runtime::ModelCatalog>>,
    cloud_authority: CloudModelLaneStore,
    /// HBR-PRIV-001/002. Every write stamps this context onto the five scope
    /// fields and every scoped read binds all five fields in SurrealQL.
    access: ResourceAccessContext,
    #[cfg(feature = "surreal-test-support")]
    terminal_commit_test_control: ModelLaneTerminalCommitTestControl,
}

impl std::fmt::Debug for ModelLaneStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("ModelLaneStore");
        debug
            .field("storage", &self.storage)
            .field("provider", &self.provider)
            .field("cloud_authority", &self.cloud_authority)
            .field("access", &self.access)
            .field("model_catalog_bound", &self.model_catalog.is_some());
        #[cfg(feature = "surreal-test-support")]
        debug.field(
            "terminal_commit_test_control",
            &self.terminal_commit_test_control,
        );
        debug.finish()
    }
}

/// Provider-neutral, per-store terminal-commit fault controller. The hooks are
/// feature-gated and expose no storage client or query capability.
#[cfg(feature = "surreal-test-support")]
#[derive(Clone, Debug)]
pub struct ModelLaneTerminalCommitTestControl {
    pause_once: Arc<std::sync::atomic::AtomicBool>,
    fail_once: Arc<std::sync::atomic::AtomicBool>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(feature = "surreal-test-support")]
impl Default for ModelLaneTerminalCommitTestControl {
    fn default() -> Self {
        Self {
            pause_once: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_once: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

#[cfg(feature = "surreal-test-support")]
impl ModelLaneTerminalCommitTestControl {
    pub fn pause_next(&self) {
        self.pause_once
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub fn fail_next(&self) {
        self.fail_once
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub async fn wait_until_paused(&self) {
        self.entered.notified().await;
    }

    pub fn release_paused(&self) {
        self.release.notify_one();
    }

    async fn before_commit(&self) -> ModelLaneResult<()> {
        if self
            .fail_once
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(ModelLaneError::IntegrityViolation(
                "injected terminal commit failure before durable mutation".into(),
            ));
        }
        if self
            .pause_once
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

#[cfg(feature = "surreal-test-support")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelLaneRoutingTestCorruption {
    AttemptEventAggregateType,
    AttemptEventAggregateId,
    ExecutionEventSequence,
    AttemptEventSequence,
    OutboxEventSequence,
}

#[cfg(feature = "surreal-test-support")]
impl ModelLaneRoutingTestCorruption {
    const fn as_str(self) -> &'static str {
        match self {
            Self::AttemptEventAggregateType => "attempt_event_aggregate_type",
            Self::AttemptEventAggregateId => "attempt_event_aggregate_id",
            Self::ExecutionEventSequence => "execution_event_sequence",
            Self::AttemptEventSequence => "attempt_event_sequence",
            Self::OutboxEventSequence => "outbox_event_sequence",
        }
    }
}

/// One fixed statement of [`ModelLaneStore::test_routing_write`].
#[cfg(feature = "surreal-test-support")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelLaneRoutingTestStep {
    /// The three receipts of the bound events.
    Receipts,
    /// The whole row, with the receipt of its bound event.
    Execution,
    Attempt,
    Outbox,
    /// One change that keeps the stored receipt.
    ExecutionContextHash,
    OutboxLease,
    /// An update that changes nothing.
    SameExecution,
    SameAttempt,
    SameOutbox,
}

/// What a routing writer binds. A genuine commit has `expected_revision` and `claimed_revision` as its
/// execution says, and no `context_hash`.
#[cfg(feature = "surreal-test-support")]
#[derive(Clone, Debug)]
pub struct ModelLaneRoutingTestWrite {
    /// `None` leaves the parameter unset.
    pub expected_revision: Option<u64>,
    pub claimed_revision: u64,
    pub execution: super::routing_execution::ModelLaneRoutingExecutionState,
    pub attempt: super::routing_execution::ModelLaneRoutingStageState,
    pub outbox_status: String,
    /// One event for each of the execution, the attempt and the outbox.
    pub events: Vec<NewKernelEvent>,
    /// Replaces the hash of the execution's own context.
    pub context_hash: Option<String>,
}

#[cfg(feature = "surreal-test-support")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelLaneCrdtTestCorruption {
    RecordedReceiptAggregate,
    AppliedReceiptPayloadHash,
    ProposalDiffHash,
    UpdateContentHash,
    ProposalIncompleteAttribution,
    AppliedReceiptMixedScope,
    ProposalActorIdentity,
    ProposalSessionIdentity,
    ProposalTraceIdentity,
    ProposalDocumentIdentity,
    PromotionAcceptedCausation,
}

#[cfg(all(feature = "surreal-test-support", feature = "runtime-full"))]
pub struct ModelLaneProjectionScopeObservationToken<'owner> {
    inner: crate::storage::surreal::SurrealRecoveryProjectionScopeObservationToken<'owner>,
}
#[cfg(feature = "surreal-test-support")]
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ModelLaneRecoveryAuthorityTestSnapshot {
    pub record_json: String,
    pub event_id: String,
    pub event_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
    pub receipt_event_id: String,
    pub receipt_event_seq: i64,
    pub receipt_event_stream_version: i64,
    pub receipt_session_run_id: String,
    pub receipt_payload_json: String,
    pub receipt_payload_hash: String,
}

#[cfg(feature = "surreal-test-support")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelLaneAuthorityTestCorruption {
    ProjectionEventSequence,
    ProjectionScope,
    ReceiptPayloadHash,
    ReceiptScope,
    /// Seeds one deliberately incomplete-attribution authority row in the
    /// exact namespace/database: the row keeps owner, Principal, and
    /// workspace attribution but loses its authenticated session and
    /// AccessSpace attribution, like a row that predates five-field scope.
    IncompleteAttribution,
    /// Attempts to blank a scope field; the SCHEMAFULL authority table must
    /// refuse it, so the seam is expected to fail without mutating the row.
    BlankAttribution,
    RecoveryReplayOrderGap,
    RecoveryCheckpointProjectionDrift,
    RecoveryCheckpointReceiptIdentity,
    RecoveryCheckpointStream,
}

#[cfg(feature = "surreal-test-support")]
impl ModelLaneAuthorityTestCorruption {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ProjectionEventSequence => "projection_event_sequence",
            Self::ProjectionScope => "projection_scope",
            Self::ReceiptPayloadHash => "receipt_payload_hash",
            Self::ReceiptScope => "receipt_scope",
            Self::IncompleteAttribution => "incomplete_attribution",
            Self::BlankAttribution => "blank_attribution",
            Self::RecoveryReplayOrderGap => "recovery_replay_order_gap",
            Self::RecoveryCheckpointProjectionDrift => "recovery_checkpoint_projection_drift",
            Self::RecoveryCheckpointReceiptIdentity => "recovery_checkpoint_receipt_identity",
            Self::RecoveryCheckpointStream => "recovery_checkpoint_stream",
        }
    }
}

#[cfg(feature = "surreal-test-support")]
impl ModelLaneCrdtTestCorruption {
    const fn as_str(self) -> &'static str {
        match self {
            Self::RecordedReceiptAggregate => "recorded_receipt_aggregate",
            Self::AppliedReceiptPayloadHash => "applied_receipt_payload_hash",
            Self::ProposalDiffHash => "proposal_diff_hash",
            Self::UpdateContentHash => "update_content_hash",
            Self::ProposalIncompleteAttribution => "proposal_incomplete_attribution",
            Self::AppliedReceiptMixedScope => "applied_receipt_mixed_scope",
            Self::ProposalActorIdentity => "proposal_actor_identity",
            Self::ProposalSessionIdentity => "proposal_session_identity",
            Self::ProposalTraceIdentity => "proposal_trace_identity",
            Self::ProposalDocumentIdentity => "proposal_document_identity",
            Self::PromotionAcceptedCausation => "promotion_accepted_causation",
        }
    }
}

#[cfg(feature = "surreal-test-support")]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelLaneCrdtAuthorityCounts {
    pub proposal_rows: i64,
    pub update_rows: i64,
    pub snapshot_rows: i64,
    pub lease_rows: i64,
    pub event_rows: i64,
}

struct SurrealResolvedMessageAuthority {
    crdt_binding: Option<ModelLaneCrdtAuthorityBinding>,
    guard: SurrealModelLaneMessageGuard,
}

const MODEL_LANE_NAVIGATION_RECORD_KINDS: &[SurrealRecordKind] = &[
    SurrealRecordKind::Run,
    SurrealRecordKind::Lane,
    SurrealRecordKind::Message,
    SurrealRecordKind::PromotionDecision,
    SurrealRecordKind::ContextArtifact,
    SurrealRecordKind::ContextHandoff,
    SurrealRecordKind::RecoveryCheckpoint,
    SurrealRecordKind::RecoveryEvent,
    SurrealRecordKind::Lease,
    SurrealRecordKind::DiagnosticTier,
    SurrealRecordKind::MtRuntimeStatus,
    SurrealRecordKind::SessionCleanupReceipt,
    SurrealRecordKind::SelectionAudit,
    SurrealRecordKind::RoutingExecution,
    SurrealRecordKind::CloudProjectionPlan,
    SurrealRecordKind::CloudConsentReceipt,
    SurrealRecordKind::CloudConsentDenial,
];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct DurableSessionCleanupReceipt {
    pub instance_id: String,
    pub lane_id: Option<String>,
    pub process_uuid: Uuid,
    pub terminal_event_id: Uuid,
    pub resource_evicted_event_id: Uuid,
    pub status: String,
    pub terminal_state: String,
    pub reason: String,
    pub exit_code: i32,
    pub last_error: Option<String>,
}

#[derive(Clone)]
pub(crate) struct CloudRevocationCleanupIdentity {
    pub(crate) instance_id: super::ids::ModelInstanceId,
    pub(crate) process_uuid: Uuid,
    pub(crate) run_id: String,
    pub(crate) lane_id: String,
    pub(crate) projection_plan_id: String,
    pub(crate) consent_receipt_id: String,
    pub(crate) reason: String,
}

impl CloudRevocationCleanupIdentity {
    pub(crate) fn aggregate_id(&self) -> String {
        cleanup_receipt_aggregate_id(&self.instance_id.to_string(), self.process_uuid)
    }

    pub(crate) fn matches_receipt(&self, receipt: &DurableSessionCleanupReceipt) -> bool {
        receipt.instance_id == self.instance_id.to_string()
            && receipt.lane_id.as_deref() == Some(self.lane_id.as_str())
            && receipt.process_uuid == self.process_uuid
            && receipt.terminal_state == "Cancelled" && receipt.exit_code == -1
            && receipt.reason == self.reason
    }
}

pub(crate) struct CloudRevocationCleanupTarget {
    pub(crate) identity: CloudRevocationCleanupIdentity,
    pub(crate) start: crate::process_ledger::ProcessStart,
}

pub(crate) enum CloudRevocationCleanupPhase {
    Pending(Option<String>),
    TeardownSucceeded(Option<String>),
    ExactProcessReclaimSucceeded(String),
}

pub(crate) struct CloudRevocationCleanupProgress {
    pub(crate) target: CloudRevocationCleanupTarget,
    pub(crate) terminal_event_id: Uuid,
    pub(crate) resource_evicted_event_id: Uuid,
    pub(crate) phase: CloudRevocationCleanupPhase,
}

pub(crate) struct CloudRevocationCleanupCompletion {
    identity: CloudRevocationCleanupIdentity,
    terminal_event_id: Uuid,
    resource_evicted_event_id: Uuid,
}

impl CloudRevocationCleanupCompletion {
    pub(crate) fn into_parts(self) -> (CloudRevocationCleanupIdentity, Uuid, Uuid) {
        (
            self.identity,
            self.terminal_event_id,
            self.resource_evicted_event_id,
        )
    }
}

pub(crate) struct VerifiedCloudRevocationCleanup {
    pub(crate) record: SurrealModelLaneRecord,
    pub(crate) receipt: DurableSessionCleanupReceipt,
}

impl CloudRevocationCleanupProgress {
    pub(crate) fn receipt(&self) -> DurableSessionCleanupReceipt {
        let (status, last_error) = match &self.phase {
            CloudRevocationCleanupPhase::Pending(error) => ("cleanup_pending", error.clone()),
            CloudRevocationCleanupPhase::TeardownSucceeded(error) => ("teardown_succeeded", error.clone()),
            CloudRevocationCleanupPhase::ExactProcessReclaimSucceeded(error) => ("exact_process_reclaim_succeeded", Some(error.clone())),
        };
        DurableSessionCleanupReceipt {
            instance_id: self.target.identity.instance_id.to_string(),
            lane_id: Some(self.target.identity.lane_id.clone()),
            process_uuid: self.target.identity.process_uuid,
            terminal_event_id: self.terminal_event_id,
            resource_evicted_event_id: self.resource_evicted_event_id,
            status: status.to_owned(),
            terminal_state: "Cancelled".to_owned(),
            reason: self.target.identity.reason.clone(),
            exit_code: -1,
            last_error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneSelectionAudit {
    pub audit_id: String,
    pub run_id: String,
    pub selected_model_id: String,
    pub actor_ref: String,
    pub reason: String,
    pub selection_context: Value,
    pub event_ledger_stream_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneSelectionAuditRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneSelectionAudit,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneSelectionAuditRecord {
    type Target = NewModelLaneSelectionAudit;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(feature = "surreal-test-support")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelLaneScopedAuthorityReceipt {
    pub record_kind: String,
    pub aggregate_id: String,
    pub run_id: String,
    pub event_id: String,
    pub event_ledger_seq: i64,
    pub event_type: String,
    pub payload_hash: String,
    pub owner_account_id: String,
    pub actor_principal_id: String,
    pub authenticated_session_id: String,
    pub access_space_id: String,
    pub workspace_id: String,
}

#[cfg(feature = "surreal-test-support")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelLaneCleanupReceiptInspection {
    pub instance_id: String,
    pub lane_id: Option<String>,
    pub process_uuid: Uuid,
    pub terminal_event_id: Uuid,
    pub resource_evicted_event_id: Uuid,
    pub status: String,
    pub terminal_state: String,
    pub reason: String,
    pub exit_code: i32,
    pub last_error: Option<String>,
}

#[cfg(feature = "test-utils")]
#[derive(Clone, Copy, Debug)]
pub enum CloudAdmissionCounterfactual { CallerSequence, CallerFinalMetadata, FalseTargetBindingsHash }

/// Test-only (test-utils) recovery_event receipt counterfactuals (MT-172 batch-14): each must be
/// denied by the deployed kernel_event_ledger create permission.
#[cfg(feature = "test-utils")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryReceiptCounterfactual {
    /// The caller's ordinary operation with the GuardedMessage purpose instead of recovery_execute.
    OrdinaryPurpose,
    /// RecoveryExecute purpose without the supervised, held run fence.
    NoRunFence,
    /// Held RecoveryExecute fence, recovery_event aggregate with MODEL_LANE_AUTHORITY_RECORDED.
    AuthorityEventType,
    /// Held RecoveryExecute fence, recovery_event receipt naming a foreign schema_id.
    WrongSchema,
    /// Held RecoveryExecute fence with the exact receipt shape; used against a foreign
    /// five-field scope, where it must still be denied.
    Held,
}
#[cfg(feature = "test-utils")]
impl CloudAdmissionCounterfactual {
    fn as_str(self) -> &'static str { match self {
        Self::CallerSequence => "sequence", Self::CallerFinalMetadata => "metadata",
        Self::FalseTargetBindingsHash => "target_hash",
    } }
}

impl ModelLaneStore {
    pub fn new(storage: SurrealStorage, access: ResourceAccessContext) -> Self {
        Self {
            provider: Arc::new(OnceCell::new()),
            model_catalog: None,
            cloud_authority: CloudModelLaneStore::new(storage.clone()),
            storage,
            access,
            #[cfg(feature = "surreal-test-support")]
            terminal_commit_test_control: ModelLaneTerminalCommitTestControl::default(),
        }
    }

    #[cfg(feature = "surreal-test-support")]
    pub fn test_terminal_commit_control(&self) -> ModelLaneTerminalCommitTestControl {
        self.terminal_commit_test_control.clone()
    }

    /// Binds a facade to the shared embedded store after provisioning the
    /// cloud-lane authority schema on it, so cloud policy proofs run against
    /// exactly the namespace/database the caller injected.
    pub async fn new_surreal_cloud_authority_only(
        access: ResourceAccessContext,
        storage: SurrealStorage,
    ) -> ModelLaneResult<Self> {
        bootstrap_cloud_model_lane_schema(&storage).await?;
        Ok(Self::new(storage, access))
    }

    pub fn with_model_catalog(mut self, catalog: Arc<crate::model_runtime::ModelCatalog>) -> Self {
        self.model_catalog = Some(catalog);
        self
    }

    fn original_lane_anchor(&self, input: &NewModelLane) -> Option<String> {
        if input.provider_kind != ModelLaneProviderKind::LocalRuntime {
            return None;
        }
        self.model_catalog.as_ref().and_then(|catalog| {
            input
                .model_id
                .as_deref()
                .and_then(|id| catalog.stable_anchor(id))
        })
    }

    pub fn new_scoped(storage: SurrealStorage, scope: ResourceScope) -> Self {
        Self::new(storage, ResourceAccessContext::for_account(scope))
    }

    /// Production account construction. The supplied registry must be the
    /// shared authentication/session authority for the composition root, and
    /// the exact tuple must already be registered active. Unlike
    /// [`Self::new_scoped`], this path can authorize work; the legacy constructor
    /// intentionally remains fail-closed until its caller is migrated.
    pub fn new_scoped_with_lifecycle(
        storage: SurrealStorage,
        scope: ResourceScope,
        lifecycle: ResourceAccessLifecycleRegistry,
    ) -> Self {
        Self::new(
            storage,
            ResourceAccessContext::for_account_with_lifecycle(scope, lifecycle),
        )
    }

    #[cfg(feature = "surreal-test-support")]
    pub fn new_test_stale_access(storage: SurrealStorage, scope: ResourceScope) -> Self {
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
            .expect("stale-access proof requires an exact resource scope");
        lifecycle
            .register_active(exact.clone())
            .expect("register stale-access proof context");
        lifecycle
            .mark_stale(&exact)
            .expect("mark stale-access proof context stale");
        Self::new_scoped_with_lifecycle(storage, scope, lifecycle)
    }

    #[cfg(feature = "surreal-test-support")]
    pub fn new_test_revoked_access(storage: SurrealStorage, scope: ResourceScope) -> Self {
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
            .expect("revoked-access proof requires an exact resource scope");
        lifecycle
            .register_active(exact.clone())
            .expect("register revoked-access proof context");
        lifecycle
            .revoke(&exact)
            .expect("revoke revoked-access proof context");
        Self::new_scoped_with_lifecycle(storage, scope, lifecycle)
    }

    /// Installs (or clears with `None`) one admission defect for the next writes of
    /// `message_id`; the DB must deny the write (sec-review-01 N1).
    /// Installs (or clears with `None`) one fence-proof defect for the next write of the recovery
    /// checkpoint `checkpoint_id`: `drop_run_proof`, `drop_lane_proofs`, `wrong_token` or
    /// `stale_revision`. The deployed checkpoint write permission must deny it (MT-172 batch-14).
    #[cfg(feature = "test-utils")]
    pub async fn test_install_checkpoint_fence_tamper(&self, checkpoint_id: &str, tamper: Option<&str>) -> ModelLaneResult<()> {
        self.provider().await?.test_install_checkpoint_fence_tamper(checkpoint_id, tamper);
        Ok(())
    }

    /// Test seam (test-utils only): installs (or clears) one defect for the recovery membership
    /// reads of `run_id`: `drop_run_proof`, `foreign_account` or `other_run` (MT-172 batch-14 row 3,
    /// membership_fence_relocation). Recovery must deny each fail-closed, with no recovery write.
    #[cfg(feature = "test-utils")]
    pub async fn test_install_membership_read_tamper(&self, run_id: &str, tamper: Option<&str>) -> ModelLaneResult<()> {
        self.provider().await?.test_install_membership_read_tamper(run_id, tamper);
        Ok(())
    }

    /// Test seam (test-utils only): arms one stop of the next recovery of `run_id`, directly after its
    /// replay is validated. The receiver resolves when the body is there; sending to, or dropping, the
    /// sender lets it continue. The stop only waits: no read, check or write is skipped or changed.
    #[cfg(feature = "test-utils")]
    pub async fn test_arm_recovery_body_pause(
        &self, run_id: &str,
    ) -> ModelLaneResult<(tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>)> {
        Ok(self.provider().await?.test_arm_recovery_body_pause(run_id))
    }

    #[cfg(feature = "test-utils")]
    pub fn test_install_message_admission_tamper(
        &self, message_id: &str, tamper: Option<crate::storage::surreal::MessageAdmissionTamper>,
    ) {
        crate::storage::surreal::install_message_admission_tamper(message_id, tamper);
    }

    #[cfg(feature = "test-utils")]
    pub async fn context_admission_test_control(&self) -> ModelLaneResult<crate::storage::surreal::ContextAdmissionTestControl> {
        self.access.require_lifecycle_active()?;
        Ok(self.provider().await?.admission_test_control())
    }

    #[cfg(feature = "test-utils")]
    pub async fn context_completion_test_control(&self) -> ModelLaneResult<crate::storage::surreal::ContextCompletionTestControl> {
        self.access.require_lifecycle_active()?;
        Ok(self.provider().await?.completion_test_control())
    }

    /// Holds the actual committed production fence, not a local test barrier.
    #[cfg(feature = "test-utils")]
    pub async fn hold_context_bundle_fence_for_test(
        &self, run_id: &str, lane_id: Option<&str>,
    ) -> ModelLaneResult<crate::storage::surreal::ContextCoordinationTestHolder> {
        self.access.require_lifecycle_active()?;
        self.access.exact_read_scope().ok_or_else(|| ModelLaneError::AuthorityDenied(
            "ContextBundle test holder requires exact Read authority".into()))?;
        let scope = self.surreal_read_scope("hold ContextBundle production fence")?;
        self.provider().await?.hold_context_coordination_for_test(
            if lane_id.is_some() { "lane" } else { "run" }, lane_id.unwrap_or(run_id), run_id, &scope,
        ).await.map_err(Into::into)
    }

    async fn provider(&self) -> ModelLaneResult<&SurrealModelLaneStore> {
        self.provider
            .get_or_try_init(|| SurrealModelLaneStore::initialize(self.storage.clone()))
            .await
            .map_err(Into::into)
    }

    async fn promotion_provider(
        &self,
        transaction: Option<&crate::storage::surreal::SurrealTransactionContext<'_>>,
    ) -> ModelLaneResult<&SurrealModelLaneStore> {
        if transaction.is_some() {
            self.provider.get().ok_or_else(|| ModelLaneError::IntegrityViolation(
                "provided-transaction promotion requires the configured provider to be initialized".into()))
        } else {
            self.provider().await
        }
    }

    async fn cloud_authority(&self) -> ModelLaneResult<&CloudModelLaneStore> {
        let state = self.cloud_authority.schema_state().await?.ok_or_else(||
            ModelLaneError::AuthorityDenied("cloud schema metadata was not administratively prepared".into()))?;
        if state.schema_version != "mt006-cloud-authority-v1" || state.schema_revision != 1 || state.apply_state != "complete" {
            return Err(ModelLaneError::AuthorityDenied("cloud schema metadata is not canonical".into()));
        }
        Ok(&self.cloud_authority)
    }

    pub fn access(&self) -> &ResourceAccessContext {
        &self.access
    }

    pub(crate) fn surreal_storage(&self) -> &SurrealStorage {
        &self.storage
    }

    /// The scope stamped onto rows written through this store, if any.
    /// Trusted write scope bound at store construction. Production hosts use
    /// this to derive projection attribution from the durable authority rather
    /// than accepting account identifiers from request or renderer payloads.
    pub fn write_scope(&self) -> Option<&ResourceScope> {
        self.access.write_scope()
    }

    async fn with_routing_read_operation<T, F, Fut>(
        &self, capability: &'static str, purpose: crate::storage::surreal::ContextCoordinationPurpose,
        run_id: String, execution_id: String, operation: F,
    ) -> ModelLaneResult<T>
    where T: Send + 'static, F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ModelLaneResult<T>> + Send + 'static,
    {
        use crate::storage::surreal::resource_authority::{ResourceAction, with_routing_original_sources};
        self.surreal_read_scope("routing selected read")?;
        let authority_error = move |_phase: &'static str, error: crate::storage::surreal::resource_authority::ResourceAuthorityError| {
            use crate::storage::surreal::resource_authority::ResourceAuthorityError;
            use crate::storage::surreal::ContextCoordinationPurpose::RoutingDiagnosticsRead;

            #[cfg(feature = "test-utils")]
            if purpose == RoutingDiagnosticsRead {
                let class = match &error {
                    ResourceAuthorityError::InvalidInput(reason) => match *reason {
                        "routing captured scope differs" => "scope",
                        "routing original operation differs" => "operation",
                        "routing configured profile changed" => "profile",
                        "routing original authority changed" => "original",
                        "producer source session changed" => "session",
                        "producer source authority changed" => "authority",
                        "navigation publication authority expired" => "expiry",
                        _ => "invalid",
                    },
                    ResourceAuthorityError::Denied { .. } => "denied",
                    ResourceAuthorityError::Storage(_) => "storage",
                    ResourceAuthorityError::Entropy(_) => "entropy",
                };
                diagnostics_projection_probe(_phase, class);
            }
            match error {
                ResourceAuthorityError::InvalidInput("routing captured scope differs")
                    if purpose == RoutingDiagnosticsRead =>
                {
                    ModelLaneError::NotFound("model lane run not found".into())
                }
                ResourceAuthorityError::InvalidInput(_) if purpose == RoutingDiagnosticsRead => {
                    ModelLaneError::ScopeDenied(ScopeDenied::LifecycleUnknown)
                }
                other => other.into(),
            }
        };
        let sources = self
            .storage
            .capture_routing_original_sources(
                self,
                ResourceAction::Read,
                capability,
                run_id,
                execution_id,
                None,
                None,
                false,
            )
            .await
            .map_err(|e| authority_error("projection_capture", e))?;
        let worker = sources.clone();
        let read = self
            .storage
            .with_authenticated_transaction(sources.operation_id(), move |_| {
                Box::pin(async move {
                    let sources = worker.clone();
                    let work = async move {
                        worker.revalidate().await.map_err(|e| authority_error("projection_before", e))?;
                        let value = operation().await?;
                        worker.revalidate().await.map_err(|e| authority_error("projection_after", e))?;
                        Ok::<_, ModelLaneError>((value, worker))
                    };
                    crate::storage::surreal::with_configured_capability_registry(
                        sources.registry(),
                        with_routing_original_sources(sources, work),
                    )
                    .await
                })
            });
        let (value, owner) = crate::storage::surreal::with_model_lane_operation(purpose, read).await?;
        owner.revalidate().await.map_err(|e| authority_error("projection_final", e))?;
        Ok(value)
    }

    async fn with_routing_write_operation<T, F, Fut>(
        &self, action: crate::storage::surreal::resource_authority::ResourceAction,
        run_id: String, execution_id: String, decision_id: Option<String>, input_ref: Option<String>,
        create_source: bool, operation: F,
    ) -> ModelLaneResult<T>
    where T: Send + 'static, F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ModelLaneResult<T>> + Send + 'static,
    {
        use crate::storage::surreal::resource_authority::{ResourceAction, current_routing_original_sources, with_routing_original_sources};
        let scope = self.surreal_write_scope("routing original write")?;
        let provider = self.provider().await?.clone();
        let sources = match current_routing_original_sources() {
            Some(sources) if sources.action() == action && sources.run_id() == run_id
                && sources.execution_id() == execution_id => sources,
            _ => self.storage.capture_routing_original_sources(
                self, action, "fs.write", run_id.clone(), execution_id, decision_id, input_ref, create_source,
            ).await?,
        };
        sources.revalidate().await?;
        if create_source { sources.authorize_source_creation().await?; }
        if provider.routing_operation_is_guarded(&sources) {
            return operation().await;
        }
        let purpose = match action {
            ResourceAction::Create => crate::storage::surreal::ContextCoordinationPurpose::RoutingCreate,
            ResourceAction::Update => crate::storage::surreal::ContextCoordinationPurpose::RoutingTransition,
            _ => return Err(ModelLaneError::AuthorityDenied("routing write action is not admitted".into())),
        };
        let sources = sources.for_owned_operation();
        let worker = sources.clone();
        with_routing_original_sources(sources, provider.with_context_bundle_transaction(
            purpose, run_id, Vec::new(), scope, move || async move {
                worker.revalidate().await?;
                let value = operation().await?;
                worker.revalidate().await?;
                Ok::<_, ModelLaneError>(value)
            },
        )).await
    }

    pub(crate) async fn with_routing_creation<T, F, Fut>(
        &self, run_id: String, execution_id: String, decision_id: String, input_ref: String, operation: F,
    ) -> ModelLaneResult<T>
    where T: Send + 'static, F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ModelLaneResult<T>> + Send + 'static,
    {
        self.with_routing_write_operation(crate::storage::surreal::resource_authority::ResourceAction::Create,
            run_id, execution_id, Some(decision_id), Some(input_ref), false, operation).await
    }

    pub(crate) async fn with_routing_transition<T, F, Fut>(
        &self, execution_id: String, create_source: bool, operation: F,
    ) -> ModelLaneResult<T>
    where T: Send + 'static, F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ModelLaneResult<T>> + Send + 'static,
    {
        use crate::storage::surreal::resource_authority::{ResourceAction, current_routing_original_sources, with_routing_original_sources};
        let scope = self.surreal_write_scope("routing transition discovery")?;
        let provider = self.provider().await?.clone();
        if let Some(sources) = current_routing_original_sources() {
            if sources.action() == ResourceAction::Update && sources.execution_id() == execution_id
                && provider.routing_operation_is_guarded(&sources) {
                if create_source { sources.authorize_source_creation().await?; }
                return operation().await;
            }
        }
        let sources = match current_routing_original_sources() {
            Some(sources) if sources.action() == ResourceAction::Update && sources.execution_id() == execution_id => {
                sources.revalidate().await?;
                if create_source { sources.authorize_source_creation().await?; }
                sources
            },
            _ => self.storage.capture_routing_original_sources(
                self, ResourceAction::Update, "fs.write", String::new(), execution_id.clone(), None, None, create_source,
            ).await?,
        };
        let worker = sources.clone();
        let lookup = self.storage.with_authenticated_transaction(uuid::Uuid::now_v7(), move |transaction| Box::pin(async move {
            let owner = worker.clone();
            let work = async move {
                worker.revalidate().await?;
                let row = provider.routing_execution_snapshot_in_transaction(&transaction, &execution_id, &scope).await?
                    .ok_or_else(|| ModelLaneError::NotFound("routing transition execution".into()))?;
                let decision = row.record_json.get("selecting_decision_id").and_then(Value::as_str)
                    .ok_or_else(|| ModelLaneError::IntegrityViolation("routing canonical decision is missing".into()))?.to_owned();
                let input = row.record_json.get("initial_input_ref").and_then(Value::as_str).map(str::to_owned);
                worker.revalidate().await?;
                let selected = worker.with_execution_origin(row.run_id, decision, input)?;
                Ok::<_, ModelLaneError>((selected, worker))
            };
            crate::storage::surreal::with_configured_capability_registry(owner.registry(),
                with_routing_original_sources(owner, work)).await
        }));
        let (selected, _lookup_owner) = crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::RoutingTransition, lookup,
        ).await?;
        let run_id = selected.run_id().to_owned(); let execution_id = selected.execution_id().to_owned();
        with_routing_original_sources(selected, self.with_routing_write_operation(
            ResourceAction::Update, run_id, execution_id, None, None, create_source, operation,
        )).await
    }

    pub async fn routing_execution_snapshot(
        &self,
        execution_id: &str,
    ) -> ModelLaneResult<Option<super::routing_execution::ModelLaneRoutingExecutionState>> {
        use crate::storage::surreal::resource_authority::current_routing_original_sources;
        if let Some(sources) = current_routing_original_sources() {
            if sources.execution_id() == execution_id && self.provider().await?.routing_operation_is_guarded(&sources) {
                return self.routing_execution_snapshot_with_transaction(execution_id, None).await;
            }
        }
        let store = self.clone(); let execution_id = execution_id.to_owned();
        self.with_routing_read_operation("fs.read", crate::storage::surreal::ContextCoordinationPurpose::SourceRead,
            String::new(), execution_id.clone(), move || async move {
                store.routing_execution_snapshot_with_transaction(&execution_id, None).await
            }).await
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_routing_execution_receipts(&self, execution_id: &str, aggregate_type: &str, aggregate_id: &str)
        -> ModelLaneResult<Vec<crate::kernel::KernelEvent>> {
        if !matches!(aggregate_type, "model_lane_routing_execution" | "model_lane_routing_stage_attempt" | "model_lane_routing_outbox") {
            return Err(ModelLaneError::InvalidInput("routing receipt aggregate kind differs".into()));
        }
        let kind = aggregate_type.to_owned(); let aggregate = aggregate_id.to_owned();
        let caller = crate::storage::surreal::current_record_user_scope()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        let storage = self.storage.clone(); let selected = execution_id.to_owned();
        self.with_routing_read_operation("fs.read", crate::storage::surreal::ContextCoordinationPurpose::SourceRead,
            String::new(), selected.clone(), move || async move {
                Ok(storage.list_account_kernel_events_for_aggregate(&caller.session_token,
                    caller.channel_binding_hash.as_deref().ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?,
                    &kind, &aggregate).await?)
            }).await
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_routing_authority_ack_receipt(&self, execution_id: &str, stage_id: &str)
        -> ModelLaneResult<(handshake_role_authority::domain::RoleReceipt, Uuid)> {
        let store = self.clone(); let selected = execution_id.to_owned(); let selected_stage = stage_id.to_owned();
        self.with_routing_read_operation("fs.read", crate::storage::surreal::ContextCoordinationPurpose::SourceRead,
            String::new(), selected.clone(), move || async move {
                let execution = store.routing_execution_snapshot_with_transaction(&selected, None).await?
                    .ok_or_else(|| ModelLaneError::NotFound("routing ACK execution".into()))?;
                let stage = execution.stages.get(&selected_stage).ok_or_else(|| ModelLaneError::NotFound("routing ACK stage".into()))?;
                if stage.state != super::routing_execution::ModelLaneRoutingStageStateKind::Succeeded
                    || stage.dispatch_target != super::routing::ModelLaneRoutingDispatchTarget::Operator {
                    return Err(ModelLaneError::AuthorityDenied("selected Operator stage has no canonical observed ACK".into()));
                }
                let sources = crate::storage::surreal::resource_authority::current_routing_original_sources()
                    .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
                let origin = sources.with_execution_origin(execution.run_id.clone(), execution.selecting_decision_id.clone(), execution.initial_input_ref.clone())?;
                crate::storage::surreal::resource_authority::with_routing_original_sources(origin, async {
                    let scope = store.surreal_read_scope("selected routing ACK receipt")?;
                    let provider = store.provider().await?;
                    let (receipt, operation) = provider.routing_ack_receipt(&selected, &selected_stage, &scope).await?;
                    let handshake_role_authority::domain::Purpose::StageAcknowledgement(key) = &receipt.body.purpose else {
                        return Err(ModelLaneError::IntegrityViolation("selected routing ACK purpose differs".into()));
                    };
                    let message_id = stage.output_message_ref.as_deref().ok_or_else(|| ModelLaneError::IntegrityViolation("ACK stage response pointer absent".into()))?;
                    let message = provider.get(SurrealRecordKind::Message, message_id, &scope).await?
                        .ok_or_else(|| ModelLaneError::NotFound("canonical ACK response".into()))?;
                    provider.validate_event_link(SurrealRecordKind::Message, &message, &scope).await?;
                    let message = surreal_message_record(message)?;
                    let artifact = store.context_bundle_artifact_by_ref_surreal(provider, &scope, &execution.run_id, &message.payload_ref).await?
                        .ok_or_else(|| ModelLaneError::NotFound("canonical ACK response artifact".into()))?;
                    if receipt.body.role != handshake_role_authority::domain::Role::Operator
                        || key.lane_id != stage.lane_id.clone().unwrap_or_default()
                        || Some(key.authority_request_message_ref.as_str()) != stage.authority_request_message_ref.as_deref()
                        || Some(key.prior_receipt_ref.as_str()) != stage.authority_ref.as_deref()
                        || key.selecting_decision_id.as_deref() != Some(execution.selecting_decision_id.as_str())
                        || receipt.body.run.run_id != execution.run_id || receipt.body.run.trace_id != execution.trace_id
                        || receipt.body.run.coordinator_session_id != execution.coordinator_session_id
                        || receipt.body.run.owner_session != execution.owner_session
                        || receipt.body.run.work_packet_id != execution.work_packet_id
                        || execution.micro_task_id.as_deref() != Some(receipt.body.run.micro_task_id.as_str())
                        || receipt.body.run.task_board_id != execution.task_board_id
                        || message.routing.as_ref().and_then(|routing| routing.ack_for.as_deref()) != stage.authority_request_message_ref.as_deref()
                        || receipt.body.subject.artifact_ref != artifact.artifact_ref
                        || receipt.body.subject.manifest_ref != artifact.artifact_manifest_ref
                        || receipt.body.subject.sha256.to_hex() != artifact.artifact_sha256
                        || artifact.artifact_sha256 != message.payload_sha256
                        || artifact.payload_json.get("artifact_version").and_then(Value::as_str) != Some(receipt.body.subject.version.as_str()) {
                        return Err(ModelLaneError::IntegrityViolation("canonical routing ACK receipt differs from selected stage/response/run/artifact".into()));
                    }
                    Ok((receipt, operation))
                }).await
            }).await
    }

    async fn routing_execution_snapshot_with_transaction(
        &self,
        execution_id: &str,
        transaction: Option<&crate::storage::surreal::SurrealTransactionContext<'_>>,
    ) -> ModelLaneResult<Option<super::routing_execution::ModelLaneRoutingExecutionState>> {
        let scope = self.surreal_read_scope("routing execution snapshot")?;
        let provider = self.promotion_provider(transaction).await?;
        let Some(row) = promotion_query!(transaction, provider, routing_execution_snapshot, routing_execution_snapshot_in_transaction, execution_id, &scope)
            .await?
        else {
            return Ok(None);
        };
        let attempts = promotion_query!(transaction, provider, routing_attempts_for_execution, routing_attempts_for_execution_in_transaction, execution_id, &scope)
            .await?;
        let outbox = promotion_query!(transaction, provider, routing_outbox_for_execution, routing_outbox_for_execution_in_transaction, execution_id, &scope)
            .await?;
        let execution = routing_execution_from_surreal(row, attempts, &outbox)?;
        self.validate_routing_execution_origin(provider, transaction, &execution, &scope).await?;
        Ok(Some(execution))
    }

    async fn validate_routing_execution_origin(
        &self, provider: &SurrealModelLaneStore,
        transaction: Option<&crate::storage::surreal::SurrealTransactionContext<'_>>,
        execution: &super::routing_execution::ModelLaneRoutingExecutionState, scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<()> {
        use crate::storage::surreal::resource_authority::{current_routing_original_sources, with_routing_original_sources};
        let sources = current_routing_original_sources()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        let selected = sources.with_execution_origin(execution.run_id.clone(), execution.selecting_decision_id.clone(),
            execution.initial_input_ref.clone())?;
        with_routing_original_sources(selected, async {
            let row = promotion_query!(transaction, provider, get, get_in_transaction,
                SurrealRecordKind::PromotionDecision, &execution.selecting_decision_id, scope).await?
                .ok_or_else(|| ModelLaneError::AuthorityDenied("routing selecting decision is unavailable".into()))?;
            if let Some(transaction) = transaction {
                provider.validate_event_link_in_transaction(transaction, SurrealRecordKind::PromotionDecision, &row, scope).await?;
            } else { provider.validate_event_link(SurrealRecordKind::PromotionDecision, &row, scope).await?; }
            let decision = surreal_promotion_record(row)?;
            let exact = self.access.exact_read_scope()
                .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
            validate_surreal_promotion_record_authority(&decision, exact)?;
            let graph = super::routing::ModelLaneRoutingGraph::for_policy(decision.routing_policy);
            let graph_json = serde_json::to_value(&graph)?;
            super::routing_execution::validate_launch_plan(&graph, &decision.routing_launch_plan)
                .map_err(ModelLaneError::InvalidInput)?;
            if decision.outcome != ModelLanePromotionOutcome::Approved
                || decision.run_id != execution.run_id || decision.trace_id != execution.trace_id
                || decision.coordinator_session_id != execution.coordinator_session_id
                || decision.owner_session != execution.owner_session
                || decision.work_packet_id.as_deref() != Some(execution.work_packet_id.as_str())
                || decision.micro_task_id != execution.micro_task_id
                || decision.task_board_id.as_deref() != Some(execution.task_board_id.as_str())
                || decision.event_ledger_event_id != execution.selecting_decision_event_id
                || decision.event_ledger_seq != execution.selecting_decision_event_seq
                || decision.diagnostic_payload.get("routing_graph") != Some(&graph_json)
                || execution.canonical_graph != graph_json
                || decision.routing_launch_plan != execution.canonical_launch_plan
                || execution.initial_input_ref.as_ref().is_none_or(|input| !decision.selected_input_refs.contains(input))
            { return Err(ModelLaneError::AuthorityDenied("routing canonical selecting authority differs".into())); }
            Ok(())
        }).await
    }

    pub async fn routing_execution_diagnostics_for_run(
        &self, run_id: &str,
    ) -> ModelLaneResult<Vec<super::routing_execution::ModelLaneRoutingExecutionDiagnostics>> {
        let store = self.clone(); let run_id = run_id.to_owned();
        self.with_routing_read_operation("fs.read", crate::storage::surreal::ContextCoordinationPurpose::SourceRead,
            run_id.clone(), String::new(), move || async move {
                store.routing_execution_diagnostics_source(&run_id).await
            }).await
    }

    async fn routing_execution_diagnostics_source(
        &self, run_id: &str,
    ) -> ModelLaneResult<Vec<super::routing_execution::ModelLaneRoutingExecutionDiagnostics>> {
        let scope = self.surreal_read_scope("routing execution diagnostics")?;
        let provider = self.provider().await?;
        let rows = provider.routing_executions_for_run(run_id, &scope).await?;
        if rows.len() > 4096 {
            return Err(ModelLaneError::IntegrityViolation(
                "routing diagnostics exceeded the bounded execution row cap".into(),
            ));
        }
        let mut diagnostics = Vec::with_capacity(rows.len());
        for row in rows {
            let execution_id = row.execution_id.clone();
            let attempts = provider
                .routing_attempts_for_execution(&execution_id, &scope)
                .await?;
            let outbox = provider
                .routing_outbox_for_execution(&execution_id, &scope)
                .await?;
            let execution = routing_execution_from_surreal(row, attempts, &outbox)?;
            self.validate_routing_execution_origin(provider, None, &execution, &scope).await?;
            if execution.run_id != run_id {
                return Err(ModelLaneError::IntegrityViolation(
                    "routing diagnostics escaped the requested run scope".into(),
                ));
            }
            diagnostics.push(routing_diagnostics_from_surreal(execution, outbox)?);
        }
        Ok(diagnostics)
    }

    /// Feature-gated, exact-scope corruption seam for routing authorization
    /// counterfactuals. It exposes no client or arbitrary query capability.
    #[cfg(feature = "surreal-test-support")]
    pub async fn test_corrupt_routing_authority(
        &self,
        execution_id: &str,
        stage_id: &str,
        attempt: u32,
        corruption: ModelLaneRoutingTestCorruption,
    ) -> ModelLaneResult<()> {
        let scope = self.surreal_write_scope("routing authorization corruption proof")?;
        let provider = self.provider().await?;
        provider
            .test_corrupt_routing_authority(
                execution_id,
                stage_id,
                i64::from(attempt),
                corruption.as_str(),
                &scope,
            )
            .await?;
        Ok(())
    }

    /// Feature-gated writes of fixed statements against the routing permissions, inside a routing transition
    /// of `execution_id` under this login. `target` only names the scope of the rows that are written, which
    /// the login need not own. Returns how many rows each step stored.
    #[cfg(feature = "surreal-test-support")]
    pub async fn test_routing_write(
        &self,
        execution_id: &str,
        target: &Self,
        write: ModelLaneRoutingTestWrite,
        steps: &[ModelLaneRoutingTestStep],
    ) -> ModelLaneResult<Vec<usize>> {
        let scope = target.surreal_write_scope("routing write proof")?;
        let ModelLaneRoutingTestWrite {
            expected_revision, claimed_revision, execution, attempt, outbox_status, events, context_hash,
        } = write;
        let integer = |value: u64| i64::try_from(value)
            .map_err(|_| ModelLaneError::InvalidInput("routing write proof exceeds the durable range".into()));
        let expected_revision = expected_revision.map(integer).transpose()?;
        let lease_expires_at_unix_ms = attempt.lease_expires_at_unix_ms.map(integer).transpose()?;
        let updated_at_unix_ms = integer(attempt.updated_at_unix_ms)?;
        let attempt_id = format!("{}:{}:{}", execution.execution_id, attempt.stage_id, attempt.attempt);
        let commit = SurrealModelLaneRoutingCommit {
            // Replaced by the binding of `expected_revision`.
            expected_revision: 0,
            expected_claim: None,
            execution: SurrealModelLaneRoutingExecutionWrite {
                execution_id: execution.execution_id.clone(),
                run_id: execution.run_id.clone(),
                revision: integer(claimed_revision)?,
                context_hash: match context_hash {
                    Some(context_hash) => context_hash,
                    None => routing_execution_context_hash(&execution)?,
                },
                record_json: routing_execution_projection_json(&execution)?,
            },
            outbox: SurrealModelLaneRoutingOutboxWrite {
                command_id: format!("routing-command:{attempt_id}"),
                execution_id: execution.execution_id.clone(),
                run_id: execution.run_id.clone(),
                stage_id: attempt.stage_id.clone(),
                attempt: i64::from(attempt.attempt),
                status: outbox_status,
                lease_owner: attempt.lease_owner.clone(),
                fencing_token: attempt.fencing_token.clone(),
                lease_expires_at_unix_ms,
                created_at_unix_ms: updated_at_unix_ms,
                updated_at_unix_ms,
            },
            attempt: SurrealModelLaneRoutingAttemptWrite {
                attempt_id,
                execution_id: execution.execution_id,
                run_id: execution.run_id,
                stage_id: attempt.stage_id.clone(),
                attempt: i64::from(attempt.attempt),
                state: routing_stage_state_name(attempt.state)?,
                lease_owner: attempt.lease_owner.clone(),
                fencing_token: attempt.fencing_token.clone(),
                lease_expires_at_unix_ms,
                record_json: routing_attempt_projection_json(&attempt)?,
            },
            events: routing_events_to_surreal(events)?,
            message: None,
            binding: None,
            message_guard: None,
        };
        let provider = self.provider().await?.clone();
        let steps = steps.to_vec();
        self.with_routing_transition(execution_id.to_owned(), false, move || async move {
            provider.test_routing_write(commit, expected_revision, &steps, &scope).await.map_err(ModelLaneError::from)
        }).await
    }

    /// Feature-gated exact-scope projection for non-mutation assertions. It
    /// exposes counts only, never the Surreal client or arbitrary query text.
    #[cfg(feature = "surreal-test-support")]
    pub async fn test_crdt_authority_counts(
        &self,
    ) -> ModelLaneResult<ModelLaneCrdtAuthorityCounts> {
        let scope = self.surreal_read_scope("inspect CRDT authority counts")?;
        let counts = self
            .provider()
            .await?
            .test_crdt_authority_counts(&scope)
            .await?;
        Ok(ModelLaneCrdtAuthorityCounts {
            proposal_rows: counts.proposal_rows,
            update_rows: counts.update_rows,
            snapshot_rows: counts.snapshot_rows,
            lease_rows: counts.lease_rows,
            event_rows: counts.event_rows,
        })
    }

    /// Feature-gated enumerated corruption seam for fail-closed CRDT proofs.
    /// Positive posture must be created through the production APIs above.
    #[cfg(feature = "surreal-test-support")]
    pub async fn test_corrupt_crdt_proposal_authority(
        &self,
        proposal_id: &str,
        update_id: &str,
        corruption: ModelLaneCrdtTestCorruption,
    ) -> ModelLaneResult<()> {
        let scope = self.surreal_write_scope("corrupt CRDT authority for denial proof")?;
        self.provider()
            .await?
            .test_corrupt_crdt_proposal_authority(
                proposal_id,
                update_id,
                corruption.as_str(),
                &scope,
            )
            .await?;
        Ok(())
    }

    /// `events` contains exactly one execution, attempt, and outbox event plus
    /// any correlated scheduling/context-handoff events. Every extra event is
    /// durably linked to this revision in the same Surreal transaction; callers
    /// must never append those EventLedger receipts separately.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_routing_execution_atomic(
        &self,
        expected_revision: u64,
        expected_claim: Option<&super::routing_execution::ModelLaneRoutingStageClaim>,
        next_execution: super::routing_execution::ModelLaneRoutingExecutionState,
        changed_attempt: super::routing_execution::ModelLaneRoutingStageState,
        outbox_status: &str,
        events: Vec<NewKernelEvent>,
    ) -> ModelLaneResult<super::routing_execution::ModelLaneRoutingExecutionState> {
        let (execution, message, binding) = self
            .commit_routing_atomic(
                expected_revision,
                expected_claim,
                next_execution,
                changed_attempt,
                outbox_status,
                None,
                None,
                events,
            )
            .await?;
        if message.is_some() || binding.is_some() {
            return Err(ModelLaneError::IntegrityViolation(
                "plain routing commit returned unexpected message authority".into(),
            ));
        }
        Ok(execution)
    }

    /// Uses the same atomic required-plus-extra event contract as
    /// [`Self::commit_routing_execution_atomic`].
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_routing_authority_request_atomic(
        &self,
        expected_revision: u64,
        claim: &super::routing_execution::ModelLaneRoutingStageClaim,
        next_execution: super::routing_execution::ModelLaneRoutingExecutionState,
        changed_attempt: super::routing_execution::ModelLaneRoutingStageState,
        outbox_status: &str,
        message: NewModelLaneMessage,
        events: Vec<NewKernelEvent>,
    ) -> ModelLaneResult<(
        super::routing_execution::ModelLaneRoutingExecutionState,
        ModelLaneMessageRecord,
    )> {
        let (execution, message, binding) = self
            .commit_routing_atomic(
                expected_revision,
                Some(claim),
                next_execution,
                changed_attempt,
                outbox_status,
                Some(message),
                None,
                events,
            )
            .await?;
        if binding.is_some() {
            return Err(ModelLaneError::IntegrityViolation(
                "routing authority request returned unexpected artifact binding".into(),
            ));
        }
        Ok((
            execution,
            message.ok_or_else(|| {
                ModelLaneError::IntegrityViolation(
                    "routing authority request returned no durable message".into(),
                )
            })?,
        ))
    }

    /// Uses the same atomic required-plus-extra event contract as
    /// [`Self::commit_routing_execution_atomic`].
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_routing_generated_output_atomic(
        &self,
        expected_revision: u64,
        claim: &super::routing_execution::ModelLaneRoutingStageClaim,
        next_execution: super::routing_execution::ModelLaneRoutingExecutionState,
        changed_attempt: super::routing_execution::ModelLaneRoutingStageState,
        outbox_status: &str,
        message: Option<NewModelLaneMessage>,
        binding: NewModelLaneContextBundleArtifactBinding,
        events: Vec<NewKernelEvent>,
    ) -> ModelLaneResult<(
        super::routing_execution::ModelLaneRoutingExecutionState,
        Option<ModelLaneMessageRecord>,
        ModelLaneContextBundleArtifactBindingRecord,
    )> {
        let (execution, message, binding) = self
            .commit_routing_atomic(
                expected_revision,
                Some(claim),
                next_execution,
                changed_attempt,
                outbox_status,
                message,
                Some(binding),
                events,
            )
            .await?;
        Ok((
            execution,
            message,
            binding.ok_or_else(|| {
                ModelLaneError::IntegrityViolation(
                    "routing generated output returned no durable artifact binding".into(),
                )
            })?,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_routing_atomic(
        &self,
        expected_revision: u64,
        expected_claim: Option<&super::routing_execution::ModelLaneRoutingStageClaim>,
        next_execution: super::routing_execution::ModelLaneRoutingExecutionState,
        changed_attempt: super::routing_execution::ModelLaneRoutingStageState,
        outbox_status: &str,
        message: Option<NewModelLaneMessage>,
        binding: Option<NewModelLaneContextBundleArtifactBinding>,
        events: Vec<NewKernelEvent>,
    ) -> ModelLaneResult<(
        super::routing_execution::ModelLaneRoutingExecutionState,
        Option<ModelLaneMessageRecord>,
        Option<ModelLaneContextBundleArtifactBindingRecord>,
    )> {
        let store = self.clone();
        let claim = expected_claim.cloned();
        let outbox_status = outbox_status.to_owned();
        let run_id = next_execution.run_id.clone();
        let execution_id = next_execution.execution_id.clone();
        let decision_id = next_execution.selecting_decision_id.clone();
        let input_ref = next_execution.initial_input_ref.clone();
        let creates_source = message.is_some() || binding.is_some();
        let operation = move || async move {
            let (execution, message, binding, _) = store.commit_routing_atomic_with_transaction(
                expected_revision, claim.as_ref(), next_execution, changed_attempt, &outbox_status,
                message, binding, events, None).await?;
            Ok((execution, message, binding))
        };
        if expected_revision == 0 {
            self.with_routing_creation(run_id, execution_id, decision_id,
                input_ref.ok_or_else(|| ModelLaneError::AuthorityDenied("routing initial input authority absent".into()))?, operation).await
        } else {
            self.with_routing_transition(execution_id, creates_source, operation).await
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_routing_atomic_with_transaction(
        &self,
        expected_revision: u64,
        expected_claim: Option<&super::routing_execution::ModelLaneRoutingStageClaim>,
        next_execution: super::routing_execution::ModelLaneRoutingExecutionState,
        changed_attempt: super::routing_execution::ModelLaneRoutingStageState,
        outbox_status: &str,
        message: Option<NewModelLaneMessage>,
        binding: Option<NewModelLaneContextBundleArtifactBinding>,
        events: Vec<NewKernelEvent>,
        transaction: Option<&crate::storage::surreal::SurrealTransactionContext<'_>>,
    ) -> ModelLaneResult<(
        super::routing_execution::ModelLaneRoutingExecutionState,
        Option<ModelLaneMessageRecord>,
        Option<ModelLaneContextBundleArtifactBindingRecord>,
        SurrealModelLaneRoutingExecutionRow,
    )> {
        if transaction.is_some() && (message.is_some() || binding.is_some()) {
            return Err(ModelLaneError::InvalidInput("provided authority completion only commits existing canonical authority".into()));
        }
        let expected_revision = i64::try_from(expected_revision).map_err(|_| {
            ModelLaneError::InvalidInput("routing revision exceeds durable integer range".into())
        })?;
        let scope = self.surreal_write_scope("atomic routing execution commit")?;
        validate_routing_commit_projection(
            expected_revision,
            &next_execution,
            &changed_attempt,
            expected_claim,
        )?;
        if let Some(message) = message.as_ref() {
            validate_message(message)?;
        }
        if let Some(binding) = binding.as_ref() {
            validate_context_bundle_artifact_binding(binding)?;
        }
        if let (Some(message), Some(binding)) = (message.as_ref(), binding.as_ref()) {
            validate_message_payload_binding_pair(message, binding)?;
        }
        let provider = self.promotion_provider(transaction).await?;
        let existing_outbox = promotion_query!(transaction, provider, routing_outbox_for_execution, routing_outbox_for_execution_in_transaction, &next_execution.execution_id, &scope)
            .await?;
        let command_id = format!(
            "routing-command:{}:{}:{}",
            next_execution.execution_id, changed_attempt.stage_id, changed_attempt.attempt
        );
        let created_at_unix_ms = match existing_outbox
            .iter()
            .find(|row| row.command_id == command_id)
        {
            Some(row) => u64::try_from(row.created_at_unix_ms).map_err(|_| {
                ModelLaneError::IntegrityViolation(
                    "routing outbox has negative durable creation time".into(),
                )
            })?,
            None => changed_attempt.updated_at_unix_ms,
        };
        let (message_write, message_guard) = if let Some(message) = message.as_ref() {
            let authority = self
                .validate_surreal_message_authority(message, &scope)
                .await?;
            // Routing never admits CRDT authority; the routing write permission
            // rejects a CRDT-bound message as well (sec-review-01 Part 1 b).
            if authority.crdt_binding.is_some() {
                return Err(ModelLaneError::AuthorityDenied(
                    "routing message must not carry a CRDT authority binding".into(),
                ));
            }
            (
                Some(surreal_message_write(
                    message,
                    authority.crdt_binding,
                    &scope,
                )?),
                Some(authority.guard),
            )
        } else {
            (None, None)
        };
        let binding_write = binding
            .as_ref()
            .map(|binding| surreal_binding_write(binding, &scope))
            .transpose()?;
        let attempt_id = format!(
            "{}:{}:{}",
            next_execution.execution_id, changed_attempt.stage_id, changed_attempt.attempt
        );
        let commit = SurrealModelLaneRoutingCommit {
            expected_revision,
            expected_claim: expected_claim.map(routing_claim_to_surreal),
            execution: SurrealModelLaneRoutingExecutionWrite {
                execution_id: next_execution.execution_id.clone(),
                run_id: next_execution.run_id.clone(),
                revision: i64::try_from(next_execution.revision).map_err(|_| {
                    ModelLaneError::InvalidInput(
                        "routing next revision exceeds durable integer range".into(),
                    )
                })?,
                context_hash: routing_execution_context_hash(&next_execution)?,
                record_json: routing_execution_projection_json(&next_execution)?,
            },
            attempt: SurrealModelLaneRoutingAttemptWrite {
                attempt_id,
                execution_id: next_execution.execution_id.clone(),
                run_id: next_execution.run_id.clone(),
                stage_id: changed_attempt.stage_id.clone(),
                attempt: i64::from(changed_attempt.attempt),
                state: routing_stage_state_name(changed_attempt.state)?,
                lease_owner: changed_attempt.lease_owner.clone(),
                fencing_token: changed_attempt.fencing_token.clone(),
                lease_expires_at_unix_ms: changed_attempt
                    .lease_expires_at_unix_ms
                    .map(|value| i64::try_from(value))
                    .transpose()
                    .map_err(|_| {
                        ModelLaneError::InvalidInput(
                            "routing lease expiry exceeds durable integer range".into(),
                        )
                    })?,
                record_json: routing_attempt_projection_json(&changed_attempt)?,
            },
            outbox: SurrealModelLaneRoutingOutboxWrite {
                command_id,
                execution_id: next_execution.execution_id.clone(),
                run_id: next_execution.run_id.clone(),
                stage_id: changed_attempt.stage_id.clone(),
                attempt: i64::from(changed_attempt.attempt),
                status: outbox_status.to_owned(),
                lease_owner: changed_attempt.lease_owner.clone(),
                fencing_token: changed_attempt.fencing_token.clone(),
                lease_expires_at_unix_ms: changed_attempt
                    .lease_expires_at_unix_ms
                    .map(i64::try_from)
                    .transpose()
                    .map_err(|_| {
                        ModelLaneError::InvalidInput(
                            "routing lease expiry exceeds durable integer range".into(),
                        )
                    })?,
                created_at_unix_ms: i64::try_from(created_at_unix_ms).map_err(|_| {
                    ModelLaneError::InvalidInput(
                        "routing outbox creation time exceeds durable integer range".into(),
                    )
                })?,
                updated_at_unix_ms: i64::try_from(changed_attempt.updated_at_unix_ms).map_err(
                    |_| {
                        ModelLaneError::InvalidInput(
                            "routing outbox update time exceeds durable integer range".into(),
                        )
                    },
                )?,
            },
            events: routing_events_to_surreal(events)?,
            message: message_write,
            binding: binding_write,
            message_guard,
        };
        let committed = promotion_query!(transaction, provider, commit_routing_atomic, commit_routing_atomic_in_transaction, commit, &scope).await?;
        let execution = self
            .routing_execution_snapshot_with_transaction(&next_execution.execution_id, transaction)
            .await?
            .ok_or_else(|| {
                ModelLaneError::IntegrityViolation(
                    "atomic routing commit readback omitted execution authority".into(),
                )
            })?;
        let stored_message = if let Some(message) = message.as_ref() {
            let stored = provider
                .get(SurrealRecordKind::Message, &message.message_id, &scope)
                .await?
                .ok_or_else(|| {
                    ModelLaneError::IntegrityViolation(
                        "atomic routing commit readback omitted message authority".into(),
                    )
                })?;
            provider
                .validate_event_link(SurrealRecordKind::Message, &stored, &scope)
                .await?;
            let stored = surreal_message_record(stored)?;
            self.validate_surreal_stored_message_authority(&stored, &scope)
                .await?;
            Some(stored)
        } else {
            None
        };
        let stored_binding = if let Some(binding) = binding.as_ref() {
            let stored = provider
                .get(
                    SurrealRecordKind::ContextArtifact,
                    &binding.artifact_binding_id,
                    &scope,
                )
                .await?
                .ok_or_else(|| {
                    ModelLaneError::IntegrityViolation(
                        "atomic routing commit readback omitted artifact binding authority".into(),
                    )
                })?;
            provider
                .validate_event_link(SurrealRecordKind::ContextArtifact, &stored, &scope)
                .await?;
            Some(surreal_context_bundle_artifact_record(stored)?)
        } else {
            None
        };
        Ok((execution, stored_message, stored_binding, committed))
    }

    fn surreal_write_scope(&self, operation: &str) -> ModelLaneResult<SurrealModelLaneScope> {
        // Shape and lifecycle first (see surreal_read_scope), then write authority. All three
        // remain mandatory and all three fail closed; ordering only decides which cause is
        // reported, and a malformed five-field scope must not be reported as a write-authority
        // or authentication problem.
        let scope = self.surreal_read_scope(operation)?;
        if self.write_scope().is_none() {
            // The lifecycle may have changed since the check above.
            self.access.require_lifecycle_active()?;
            return Err(ModelLaneError::AuthorityDenied(format!(
                "{operation} requires scoped write authority"
            )));
        }
        Ok(scope)
    }

    fn surreal_read_scope(&self, operation: &str) -> ModelLaneResult<SurrealModelLaneScope> {
        // Shape before lifecycle. A scope missing any of the five fields can never be registered
        // active, so reporting it as an unknown authenticated context describes the wrong defect
        // and sends the caller looking at authentication instead of the malformed scope. Both
        // checks remain mandatory and both fail closed; only the reported cause changes.
        let exact = require_active_exact_scope(&self.access, || {
            ModelLaneError::AuthorityDenied(format!(
                "{operation} requires exact owner, Principal, authenticated session, AccessSpace, and workspace authority"
            ))
        })?;
        Ok(SurrealModelLaneScope {
            owner_account_id: exact.owner_account_id.as_uuid().to_string(),
            actor_principal_id: exact.actor_principal_id.as_uuid().to_string(),
            authenticated_session_id: exact.authenticated_session_id.as_uuid().to_string(),
            access_space_id: exact.access_space_id.as_uuid().to_string(),
            workspace_id: exact.workspace_id.as_str().to_owned(),
        })
    }

    pub async fn claim_crdt_lease(
        &self,
        input: NewModelLaneCrdtLease,
    ) -> ModelLaneResult<ModelLaneCrdtLeaseClaimOutcome> {
        let scope_id = input.crdt_document_id.clone();
        self.claim_crdt_lease_for_scope(
            input, crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind::Document, scope_id,
        ).await
    }

    pub async fn claim_crdt_lease_for_scope(
        &self,
        input: NewModelLaneCrdtLease,
        kind: crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind,
        scope_id: String,
    ) -> ModelLaneResult<ModelLaneCrdtLeaseClaimOutcome> {
        use crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind;
        use crate::storage::surreal::ContextCoordinationPurpose;
        let scope = self.surreal_write_scope("claim CRDT lane lease")?;
        require_token("scope_id", &scope_id)?;
        let purpose = match kind {
            KnowledgeLeaseScopeKind::Document => {
                if scope_id != input.crdt_document_id {
                    return Err(crdt_authority_denied("document lease scope does not match its CRDT document"));
                }
                ContextCoordinationPurpose::DocumentClaim
            }
            KnowledgeLeaseScopeKind::Workspace => {
                if scope_id != scope.workspace_id {
                    return Err(crdt_authority_denied("workspace lease scope does not match its authorized workspace"));
                }
                ContextCoordinationPurpose::WorkspaceClaim
            }
            KnowledgeLeaseScopeKind::SourceRoot => return Err(crdt_authority_denied("source-root claim is not an established ContextBundle operation")),
            KnowledgeLeaseScopeKind::IndexRun => ContextCoordinationPurpose::IndexRunClaim,
        };
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: if matches!(kind, KnowledgeLeaseScopeKind::Document) {
                crate::storage::surreal::resource_authority::ResourceKind::RichDocument
            } else { crate::storage::surreal::resource_authority::ResourceKind::Workspace },
            external_id: if matches!(kind, KnowledgeLeaseScopeKind::Document) {
                input.document_id.clone()
            } else { scope.workspace_id.clone() },
        };
        let store = self.clone();
        crate::storage::surreal::with_model_lane_subject(subject,
            self.provider().await?.with_crdt_covering_transaction(
                purpose, scope,
                move || async move { store.claim_crdt_lease_in_transaction(input, kind, scope_id).await },
            ),
        ).await
    }

    async fn claim_crdt_lease_in_transaction(
        &self,
        input: NewModelLaneCrdtLease,
        kind: crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind,
        scope_id: String,
    ) -> ModelLaneResult<ModelLaneCrdtLeaseClaimOutcome> {
        let scope = self.surreal_write_scope("claim CRDT lane lease")?;
        validate_new_crdt_lease(&input)?;
        let actor = validated_crdt_actor(&input.actor_id, &input.actor_kind)?;
        let lane = self
            .provider()
            .await?
            .get(SurrealRecordKind::Lane, &input.lane_id, &scope)
            .await?
            .ok_or_else(|| crdt_authority_denied("CRDT lease source lane is unavailable"))?;
        let lane = surreal_lane_record(lane)?;
        if lane.run_id != input.kernel_task_run_id || lane.session_id != input.session_id {
            return Err(crdt_authority_denied(
                "CRDT lease source lane does not own the requested run and session",
            ));
        }
        let event = new_surreal_crdt_event(
            &scope,
            &input.kernel_task_run_id,
            &input.session_id,
            "knowledge_crdt_lease",
            &input.lease_id,
            &input.idempotency_key,
            KernelEventType::KnowledgeCrdtLeaseClaimed,
            actor,
            Some(input.correlation_id.clone()),
            json!({
                "lease_id": input.lease_id,
                "lane_id": input.lane_id,
                "document_id": input.document_id,
                "crdt_document_id": input.crdt_document_id,
                "actor_id": input.actor_id,
                "session_id": input.session_id,
                "scope_kind": kind.as_str(),
                "scope_id": scope_id,
                "ttl_seconds": input.ttl_seconds,
            }),
        )?;
        let row = SurrealModelLaneCrdtLeaseWrite {
            lease_id: input.lease_id,
            owner_account_id: scope.owner_account_id.clone(),
            actor_principal_id: scope.actor_principal_id.clone(),
            authenticated_session_id: scope.authenticated_session_id.clone(),
            access_space_id: scope.access_space_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            document_id: matches!(kind, crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind::Document).then_some(input.document_id),
            crdt_document_id: matches!(kind, crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind::Document).then_some(input.crdt_document_id.clone()),
            lane_id: input.lane_id,
            actor_id: input.actor_id,
            actor_kind: input.actor_kind,
            session_id: input.session_id,
            correlation_id: input.correlation_id,
            scope_kind: kind.as_str().to_owned(),
            scope_id,
            takeover_of: None,
        };
        let outcome = self
            .provider()
            .await?
            .claim_crdt_lease_atomic_fenced(row, input.ttl_seconds, event, &scope)
            .await?;
        Ok(match outcome {
            SurrealCrdtLeaseClaimOutcome::Claimed(row) => {
                ModelLaneCrdtLeaseClaimOutcome::Claimed(crdt_lease_record(row))
            }
            SurrealCrdtLeaseClaimOutcome::AlreadyClaimed(row) => {
                ModelLaneCrdtLeaseClaimOutcome::AlreadyClaimed(crdt_lease_record(row))
            }
            SurrealCrdtLeaseClaimOutcome::ScopeHeld(row) => {
                ModelLaneCrdtLeaseClaimOutcome::ScopeHeld(crdt_lease_record(row))
            }
        })
    }

    pub async fn renew_crdt_lease(
        &self, lease_id: &str, kind: crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind,
        document_id: &str, ttl_seconds: i64, idempotency_key: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtLeaseRecord>> {
        self.transition_crdt_lease(lease_id, kind, document_id, ttl_seconds, idempotency_key,
            crate::storage::surreal::ContextCoordinationPurpose::LeaseRenew).await
    }

    pub async fn release_crdt_lease(
        &self, lease_id: &str, kind: crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind,
        document_id: &str, idempotency_key: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtLeaseRecord>> {
        self.transition_crdt_lease(lease_id, kind, document_id, 1, idempotency_key,
            crate::storage::surreal::ContextCoordinationPurpose::LeaseRelease).await
    }

    pub async fn expire_crdt_lease(
        &self, lease_id: &str, kind: crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind,
        document_id: &str, idempotency_key: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtLeaseRecord>> {
        self.transition_crdt_lease(lease_id, kind, document_id, 1, idempotency_key,
            crate::storage::surreal::ContextCoordinationPurpose::LeaseExpiry).await
    }

    async fn transition_crdt_lease(
        &self, lease_id: &str, kind: crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind,
        document_id: &str, ttl_seconds: i64, idempotency_key: &str,
        purpose: crate::storage::surreal::ContextCoordinationPurpose,
    ) -> ModelLaneResult<Option<ModelLaneCrdtLeaseRecord>> {
        use crate::kernel::crdt::agent_lease::KnowledgeLeaseScopeKind;
        use crate::storage::surreal::{ContextCoordinationPurpose, ModelLaneOperationSubject};
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        require_token("lease_id", lease_id)?;
        require_token("idempotency_key", idempotency_key)?;
        if ttl_seconds <= 0 { return Err(crdt_authority_denied("lease transition TTL must be positive")); }
        let scope = self.surreal_write_scope("transition CRDT lease")?;
        if crate::storage::surreal::current_record_user_scope()
            .is_none_or(|scope| scope.action != ResourceAction::Update) {
            return Err(crdt_authority_denied("lease transition requires its original authenticated Update operation"));
        }
        let subject = match kind {
            KnowledgeLeaseScopeKind::Document => {
                require_token("document_id", document_id)?;
                ModelLaneOperationSubject { kind: ResourceKind::RichDocument, external_id: document_id.to_owned() }
            }
            KnowledgeLeaseScopeKind::Workspace | KnowledgeLeaseScopeKind::IndexRun => ModelLaneOperationSubject {
                kind: ResourceKind::Workspace, external_id: scope.workspace_id.clone(),
            },
            KnowledgeLeaseScopeKind::SourceRoot => return Err(crdt_authority_denied("lease transition has no established original resource subject")),
        };
        let provider = self.provider().await?;
        let owned_provider = provider.clone();
        let lease_id = lease_id.to_owned();
        let document_id = document_id.to_owned();
        let idempotency_key = idempotency_key.to_owned();
        crate::storage::surreal::with_model_lane_subject(subject,
            provider.with_crdt_covering_transaction(purpose, scope.clone(), move || async move {
                let record = owned_provider.crdt_lease_by_id(&lease_id, &scope).await?
                    .ok_or_else(|| crdt_authority_denied("lease transition source is unavailable in exact scope"))?;
                if record.scope_kind != kind.as_str()
                    || (matches!(kind, KnowledgeLeaseScopeKind::Document) && record.document_id.as_deref() != Some(document_id.as_str()))
                    || (matches!(kind, KnowledgeLeaseScopeKind::Workspace) && record.scope_id != scope.workspace_id) {
                    return Err(crdt_authority_denied("lease transition canonical subject differs from original authorization"));
                }
                let lane = owned_provider.get(SurrealRecordKind::Lane, &record.lane_id, &scope).await?
                    .ok_or_else(|| crdt_authority_denied("lease transition source lane is unavailable"))?;
                let lane = surreal_lane_record(lane)?;
                if lane.session_id != record.session_id {
                    return Err(crdt_authority_denied("lease transition source lane/session identity differs"));
                }
                let actor = validated_crdt_actor(&record.actor_id, &record.actor_kind)?;
                let event_kind = match purpose {
                    ContextCoordinationPurpose::LeaseRenew => KernelEventType::KnowledgeCrdtLeaseRenewed,
                    ContextCoordinationPurpose::LeaseRelease => KernelEventType::KnowledgeCrdtLeaseReleased,
                    ContextCoordinationPurpose::LeaseExpiry => KernelEventType::KnowledgeCrdtLeaseExpired,
                    _ => return Err(crdt_authority_denied("lease transition purpose is invalid")),
                };
                let event = new_surreal_crdt_event(&scope, &lane.run_id, &record.session_id,
                    "knowledge_crdt_lease", &record.lease_id, &idempotency_key, event_kind, actor,
                    Some(record.correlation_id.clone()), json!({
                        "lease_id": record.lease_id, "lane_id": record.lane_id,
                        "actor_id": record.actor_id, "session_id": record.session_id,
                        "document_id": record.document_id, "crdt_document_id": record.crdt_document_id,
                        "scope_kind": record.scope_kind, "scope_id": record.scope_id, "ttl_seconds": ttl_seconds,
                    }))?;
                let result = match purpose {
                    ContextCoordinationPurpose::LeaseRenew => owned_provider.renew_crdt_lease_atomic(&record.lease_id, &record.actor_id, ttl_seconds, event, &scope).await?,
                    ContextCoordinationPurpose::LeaseRelease => owned_provider.release_crdt_lease_atomic(&record.lease_id, &record.actor_id, event, &scope).await?,
                    ContextCoordinationPurpose::LeaseExpiry => owned_provider.expire_crdt_lease_atomic(&record.lease_id, &record.actor_id, event, &scope).await?,
                    _ => unreachable!("transition purpose checked above"),
                };
                Ok(result.map(crdt_lease_record))
            }),
        ).await
    }

    pub async fn append_crdt_update(
        &self,
        input: NewModelLaneCrdtUpdate,
    ) -> ModelLaneResult<ModelLaneCrdtUpdateAppendOutcome> {
        if crate::storage::surreal::current_record_user_scope()
            .is_none_or(|scope| scope.action != crate::storage::surreal::resource_authority::ResourceAction::Update) {
            return Err(crdt_authority_denied("CRDT immutable publication requires its original authenticated Document Update operation"));
        }
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: crate::storage::surreal::resource_authority::ResourceKind::RichDocument,
            external_id: input.document_id.clone(),
        };
        crate::storage::surreal::with_model_lane_subject(subject,
            crate::storage::surreal::with_model_lane_operation(
                crate::storage::surreal::ContextCoordinationPurpose::CrdtUpdate,
                self.append_crdt_update_authorized(input),
            ),
        ).await
    }

    async fn append_crdt_update_authorized(
        &self,
        input: NewModelLaneCrdtUpdate,
    ) -> ModelLaneResult<ModelLaneCrdtUpdateAppendOutcome> {
        let scope = self.surreal_write_scope("append CRDT Yjs update")?;
        validate_new_crdt_update(&input, &scope)?;
        let actor = validated_crdt_actor(&input.actor_id, &input.actor_kind)?;
        let update_sha256 = dexterity_sha256_hex(&input.update_bytes);
        let event_payload = json!({
            "document_id": input.document_id,
            "crdt_document_id": input.crdt_document_id,
            "update_id": input.update_id,
            "update_seq": input.update_seq,
            "actor_id": input.actor_id,
            "update_sha256": update_sha256,
            "state_vector_before": input.state_vector_before,
            "state_vector_after": input.state_vector_after,
            "site_id": input.site_id,
        });
        let event = new_surreal_crdt_event(
            &scope,
            &input.kernel_task_run_id,
            &input.session_id,
            "knowledge_crdt_document",
            &input.crdt_document_id,
            &input.idempotency_key,
            KernelEventType::KnowledgeCrdtUpdateRecorded,
            actor,
            Some(input.trace_id.clone()),
            event_payload,
        )?;
        let update_bytes_ref = scoped_crdt_ref("kernel_crdt_updates", &input.update_id, &scope);
        let row = SurrealModelLaneCrdtUpdate {
            schema_id: input.schema_id,
            owner_account_id: scope.owner_account_id.clone(),
            actor_principal_id: scope.actor_principal_id.clone(),
            authenticated_session_id: scope.authenticated_session_id.clone(),
            access_space_id: scope.access_space_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            document_id: input.document_id,
            crdt_document_id: input.crdt_document_id.clone(),
            update_id: input.update_id.clone(),
            update_seq: input.update_seq,
            update_sha256: update_sha256.clone(),
            update_bytes_ref,
            update_bytes_b64: base64::engine::general_purpose::STANDARD.encode(&input.update_bytes),
            actor_id: input.actor_id.clone(),
            actor_kind: input.actor_kind,
            session_id: input.session_id,
            trace_id: input.trace_id,
            state_vector_before: input.state_vector_before.clone(),
            state_vector_after: input.state_vector_after.clone(),
            replay_order_key: input.replay_order_key,
            dependency_update_ids: input.dependency_update_ids,
            replay_encoding: "yjs-update-v1".to_owned(),
            replay_schema_version: "kernel-crdt-update-v1".to_owned(),
            event_ledger_stream_id: format!("knowledge-crdt:{}", input.crdt_document_id),
            event_ledger_event_id: event.event_id.clone(),
            storage_authority: "embedded_surrealdb".to_owned(),
            ledger_session_run_id: event.session_run_id.clone(),
            ledger_event_type: event.event_type.clone(),
            ledger_aggregate_type: event.aggregate_type.clone(),
            ledger_aggregate_id: event.aggregate_id.clone(),
            ledger_actor_kind: event.actor_kind.clone(),
            ledger_actor_id: event.actor_id.clone(),
            ledger_correlation_id: event.correlation_id.clone(),
            ledger_payload_hash: event.payload_hash.clone(),
            ledger_update_id: input.update_id,
            ledger_update_seq: input.update_seq,
            ledger_actor_payload_id: input.actor_id,
            ledger_update_sha256: update_sha256,
            ledger_state_vector_before: input.state_vector_before,
            ledger_state_vector_after: input.state_vector_after,
            ledger_site_id: input.site_id,
        };
        let expected_head_update_seq = input.update_seq - 1;
        let expected_head_state_vector = row.state_vector_before.clone();
        let outcome = self
            .provider()
            .await?
            .append_crdt_update_atomic(
                expected_head_update_seq,
                &expected_head_state_vector,
                row,
                event,
                &scope,
            )
            .await?;
        Ok(crdt_update_append_outcome(outcome))
    }

    pub async fn append_crdt_snapshot(
        &self,
        input: NewModelLaneCrdtSnapshot,
    ) -> ModelLaneResult<ModelLaneCrdtSnapshotRecord> {
        if crate::storage::surreal::current_record_user_scope()
            .is_none_or(|scope| scope.action != crate::storage::surreal::resource_authority::ResourceAction::Update) {
            return Err(crdt_authority_denied("CRDT immutable publication requires its original authenticated Document Update operation"));
        }
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: crate::storage::surreal::resource_authority::ResourceKind::RichDocument,
            external_id: input.document_id.clone(),
        };
        crate::storage::surreal::with_model_lane_subject(subject,
            crate::storage::surreal::with_model_lane_operation(
                crate::storage::surreal::ContextCoordinationPurpose::CrdtSnapshot,
                self.append_crdt_snapshot_authorized(input),
            ),
        ).await
    }

    async fn append_crdt_snapshot_authorized(
        &self,
        input: NewModelLaneCrdtSnapshot,
    ) -> ModelLaneResult<ModelLaneCrdtSnapshotRecord> {
        let scope = self.surreal_write_scope("append CRDT Yjs snapshot")?;
        validate_new_crdt_snapshot(&input)?;
        let actor = validated_crdt_actor(&input.actor_id, &input.actor_kind)?;
        let snapshot_sha256 = dexterity_sha256_hex(&input.snapshot_bytes);
        let event = new_surreal_crdt_event(
            &scope,
            &input.kernel_task_run_id,
            &input.session_id,
            "knowledge_crdt_document",
            &input.crdt_document_id,
            &input.idempotency_key,
            KernelEventType::KnowledgeCrdtSnapshotRecorded,
            actor,
            None,
            json!({
                "snapshot_id": &input.snapshot_id,
                "document_id": &input.document_id,
                "crdt_document_id": &input.crdt_document_id,
                "covered_update_seq": input.covered_update_seq,
                "state_vector": &input.state_vector,
                "snapshot_sha256": &snapshot_sha256,
            }),
        )?;
        let row = SurrealModelLaneCrdtSnapshot {
            schema_id: input.schema_id,
            snapshot_id: input.snapshot_id.clone(),
            owner_account_id: scope.owner_account_id.clone(),
            actor_principal_id: scope.actor_principal_id.clone(),
            authenticated_session_id: scope.authenticated_session_id.clone(),
            access_space_id: scope.access_space_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            document_id: input.document_id.clone(),
            crdt_document_id: input.crdt_document_id.clone(),
            covered_update_seq: input.covered_update_seq,
            state_vector: input.state_vector.clone(),
            snapshot_sha256: snapshot_sha256.clone(),
            snapshot_bytes_ref: scoped_crdt_ref(
                "kernel_crdt_snapshots",
                &input.snapshot_id,
                &scope,
            ),
            snapshot_bytes_b64: base64::engine::general_purpose::STANDARD
                .encode(input.snapshot_bytes),
            actor_id: input.actor_id.clone(),
            actor_kind: input.actor_kind,
            event_ledger_stream_id: format!("knowledge-crdt:{}", input.crdt_document_id),
            event_ledger_event_id: event.event_id.clone(),
            promotion_evidence_update_ids: input.promotion_evidence_update_ids,
            storage_authority: "embedded_surrealdb".to_owned(),
            ledger_event_type: event.event_type.clone(),
            ledger_aggregate_type: event.aggregate_type.clone(),
            ledger_aggregate_id: event.aggregate_id.clone(),
            ledger_actor_kind: event.actor_kind.clone(),
            ledger_actor_id: event.actor_id.clone(),
            ledger_payload_hash: event.payload_hash.clone(),
            ledger_document_id: input.document_id,
            ledger_state_vector: input.state_vector,
            ledger_covered_update_seq: input.covered_update_seq,
        };
        let stored = self
            .provider()
            .await?
            .append_crdt_snapshot_atomic(row, event, &scope)
            .await?;
        Ok(crdt_snapshot_record(stored))
    }

    async fn authorize_proposal_operation(
        &self,
    ) -> ModelLaneResult<crate::storage::surreal::resource_authority::AuthorizationDecision> {
        use crate::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind};
        let scope = self.surreal_write_scope("authorize CRDT proposal document operation")?;
        let original = crate::storage::surreal::current_record_user_scope()
            .ok_or_else(|| crdt_authority_denied("proposal operation lacks original authenticated authority"))?;
        let subject = crate::storage::surreal::current_model_lane_subject()
            .ok_or_else(|| crdt_authority_denied("proposal operation lacks its canonical document subject"))?;
        if subject.kind != ResourceKind::RichDocument || original.action != ResourceAction::Update
            || original.capability_id != "fs.write" || subject.external_id.trim().is_empty() {
            return Err(crdt_authority_denied("proposal requires its original document-edit Update authorization"));
        }
        let decision = self.storage.authorize_protected_resource(AuthorizationRequest {
            session_token: original.session_token.clone(), channel_binding_hash: original.channel_binding_hash.clone(),
            capability_id: original.capability_id.clone(), resource_kind: subject.kind,
            external_resource_id: subject.external_id, action: original.action,
        }).await.map_err(SurrealStorageError::from)?;
        if decision.resource_id != original.resource_id || Some(&decision.grant_id) != original.grant_id.as_ref()
            || decision.account_id != scope.owner_account_id || decision.principal_id != scope.actor_principal_id
            || decision.session_id != scope.authenticated_session_id || decision.access_space_id != scope.access_space_id {
            return Err(crdt_authority_denied("proposal original authority differs from its exact canonical scope"));
        }
        Ok(decision)
    }

    #[cfg(feature = "test-utils")]
    pub async fn authenticated_crdt_proposal_reviewer(&self) -> ModelLaneResult<(String, String)> {
        let decision = self.authorize_proposal_operation().await?;
        if decision.actor_kind != "operator" {
            return Err(crdt_authority_denied("current authenticated principal is not an eligible proposal reviewer"));
        }
        Ok((decision.actor_id, decision.session_id))
    }

    pub async fn record_crdt_proposal(
        &self, input: NewModelLaneCrdtProposal,
    ) -> ModelLaneResult<ModelLaneCrdtProposalRecord> {
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: crate::storage::surreal::resource_authority::ResourceKind::RichDocument,
            external_id: input.document_id.clone(),
        };
        crate::storage::surreal::with_model_lane_subject(subject, async move {
            self.authorize_proposal_operation().await?;
            let provider = self.provider().await?;
            let scope = self.surreal_write_scope("record CRDT proposal")?;
            let store = self.clone();
            provider.with_crdt_covering_transaction(
                crate::storage::surreal::ContextCoordinationPurpose::ProposalRecord, scope,
                move || async move { store.record_crdt_proposal_authorized(input).await },
            ).await
        }).await
    }

    async fn record_crdt_proposal_authorized(
        &self,
        input: NewModelLaneCrdtProposal,
    ) -> ModelLaneResult<ModelLaneCrdtProposalRecord> {
        let scope = self.surreal_write_scope("record CRDT AI edit proposal")?;
        validate_new_crdt_proposal(&input)?;
        let actor = validated_crdt_actor(&input.actor_id, &input.actor_kind)?;
        let diff_sha256 = dexterity_sha256_hex(&canonical_json_bytes(&input.proposed_diff));
        let event = new_surreal_crdt_event(
            &scope,
            &input.kernel_task_run_id,
            &input.session_id,
            "knowledge_crdt_ai_edit_proposal",
            &input.proposal_id,
            &input.idempotency_key,
            KernelEventType::AiEditProposalRecorded,
            actor,
            Some(input.correlation_id.clone()),
            json!({
                "proposal_id": &input.proposal_id,
                "document_id": &input.document_id,
                "crdt_document_id": &input.crdt_document_id,
                "base_update_seq": input.base_update_seq,
                "base_state_vector": &input.base_state_vector,
                "diff_sha256": &diff_sha256,
                "proposed_diff": &input.proposed_diff,
                "source_span_citations": &input.source_span_citations,
                "base_state_vector": &input.base_state_vector,
                "actor_id": &input.actor_id,
                "actor_kind": &input.actor_kind,
                "session_id": &input.session_id,
                "lease_id": &input.lease_id,
            }),
        )?;
        let row = SurrealModelLaneCrdtProposalWrite {
            proposal_id: input.proposal_id,
            owner_account_id: scope.owner_account_id.clone(),
            actor_principal_id: scope.actor_principal_id.clone(),
            authenticated_session_id: scope.authenticated_session_id.clone(),
            access_space_id: scope.access_space_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            document_id: input.document_id,
            crdt_document_id: input.crdt_document_id,
            base_update_seq: input.base_update_seq,
            base_state_vector: input.base_state_vector,
            proposed_diff: input.proposed_diff,
            diff_sha256,
            source_span_citations: input.source_span_citations,
            actor_id: input.actor_id,
            actor_kind: input.actor_kind,
            session_id: input.session_id,
            correlation_id: input.correlation_id,
            lease_id: input.lease_id,
        };
        let stored = self
            .provider()
            .await?
            .record_crdt_proposal_atomic(row, event, &scope)
            .await?;
        Ok(crdt_proposal_record(stored))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn decide_crdt_proposal(
        &self, proposal_id: &str, decision: ModelLaneCrdtProposalDecision, decided_by: &str,
        decision_reason: Option<String>, kernel_task_run_id: &str, session_run_id: &str, idempotency_key: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtProposalRecord>> {
        let authorized = self.authorize_proposal_operation().await?;
        if authorized.actor_kind != "operator" || authorized.actor_id != decided_by
            || authorized.session_id != session_run_id {
            return Err(crdt_authority_denied("proposal review requires the current canonical eligible reviewer and authenticated session"));
        }
        let provider = self.provider().await?;
        let scope = self.surreal_write_scope("review CRDT proposal")?;
        let store = self.clone();
        let (proposal_id, decided_by, kernel_task_run_id, session_run_id, idempotency_key) =
            (proposal_id.to_owned(), authorized.actor_id, kernel_task_run_id.to_owned(), authorized.session_id, idempotency_key.to_owned());
        provider.with_crdt_covering_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::ProposalDecide, scope,
            move || async move { store.decide_crdt_proposal_authorized(
                &proposal_id, decision, &decided_by, decision_reason, &kernel_task_run_id, &session_run_id, &idempotency_key,
            ).await },
        ).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn decide_crdt_proposal_authorized(
        &self,
        proposal_id: &str,
        decision: ModelLaneCrdtProposalDecision,
        decided_by: &str,
        decision_reason: Option<String>,
        kernel_task_run_id: &str,
        session_run_id: &str,
        idempotency_key: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtProposalRecord>> {
        let scope = self.surreal_write_scope("decide CRDT AI edit proposal")?;
        for (field, value) in [
            ("proposal_id", proposal_id),
            ("decided_by", decided_by),
            ("kernel_task_run_id", kernel_task_run_id),
            ("session_run_id", session_run_id),
            ("idempotency_key", idempotency_key),
        ] {
            require_token(field, value)?;
        }
        let Some(current) = self
            .provider()
            .await?
            .crdt_proposal_record(proposal_id, &scope)
            .await?
        else {
            return Ok(None);
        };
        if decision == ModelLaneCrdtProposalDecision::Promoted
            && (!matches!(current.review_state.as_str(), "approved" | "promoted")
                || current.applied_update_id.is_none()
                || current.applied_update_sha256.as_deref() != Some(current.diff_sha256.as_str()))
        {
            return Err(crdt_authority_denied(
                "CRDT proposal promotion requires an approved applied proposal",
            ));
        }
        if decision == ModelLaneCrdtProposalDecision::Promoted {
            let provider = self.provider().await?;
            let update = provider.crdt_update_by_id(current.applied_update_id.as_deref().ok_or_else(||
                crdt_authority_denied("promotion requires the canonical applied update"))?, &scope).await?
                .ok_or_else(|| crdt_authority_denied("promotion applied update is unavailable"))?;
            self.canonical_proposal_realization(&provider, &current, &update, &scope).await?;
        }
        let reviewer = self.authorize_proposal_operation().await?;
        let reviewer_scope = crate::storage::surreal::current_record_user_scope()
            .ok_or_else(|| crdt_authority_denied("review receipt lacks original authority"))?;
        let (event, promotion_accepted_event) =
            if decision == ModelLaneCrdtProposalDecision::Promoted {
                let requested_idempotency_key = format!("{idempotency_key}:requested");
                let accepted_idempotency_key = format!("{idempotency_key}:accepted");
                let requested = new_surreal_crdt_promotion_event(
                    &scope,
                    kernel_task_run_id,
                    session_run_id,
                    proposal_id,
                    &requested_idempotency_key,
                    KernelEventType::PromotionRequested,
                    decided_by,
                    &current.correlation_id,
                    None,
                    json!({
                        "proposal_id": proposal_id,
                        "diff_sha256": &current.diff_sha256,
                        "base_update_seq": current.base_update_seq,
                        "base_state_vector": &current.base_state_vector,
                        "decided_by": decided_by,
                        "promotion_reason": &decision_reason,
                        "document_id": &current.document_id,
                        "crdt_document_id": &current.crdt_document_id,
                        "recorded_event_id": &current.recorded_event_id,
                        "decided_event_id": &current.decided_event_id,
                        "applied_event_id": &current.applied_event_id,
                        "application_update_id": &current.applied_update_id,
                        "reviewer_principal_id": &reviewer.principal_id,
                        "reviewer_authenticated_session_id": &reviewer.session_id,
                        "reviewer_resource_id": &reviewer.resource_id,
                        "reviewer_grant_id": &reviewer.grant_id,
                        "reviewer_action": reviewer_scope.action.as_str(),
                        "reviewer_capability_id": &reviewer_scope.capability_id,
                                            }),
                )?;
                let accepted = new_surreal_crdt_promotion_event(
                    &scope,
                    kernel_task_run_id,
                    session_run_id,
                    proposal_id,
                    &accepted_idempotency_key,
                    KernelEventType::PromotionAccepted,
                    decided_by,
                    &current.correlation_id,
                    Some(requested.event_id.clone()),
                    json!({
                        "proposal_id": proposal_id,
                        "review_state": decision.as_str(),
                        "decided_by": decided_by,
                        "promotion_reason": &decision_reason,
                        "source_span_citations": &current.source_span_citations,
                        "diff_sha256": &current.diff_sha256,
                        "applied_update_id": &current.applied_update_id,
                        "applied_update_sha256": &current.applied_update_sha256,
                        "document_id": &current.document_id,
                        "crdt_document_id": &current.crdt_document_id,
                        "recorded_event_id": &current.recorded_event_id,
                        "decided_event_id": &current.decided_event_id,
                        "applied_event_id": &current.applied_event_id,
                        "application_update_id": &current.applied_update_id,
                        "reviewer_principal_id": &reviewer.principal_id,
                        "reviewer_authenticated_session_id": &reviewer.session_id,
                        "reviewer_resource_id": &reviewer.resource_id,
                        "reviewer_grant_id": &reviewer.grant_id,
                        "reviewer_action": reviewer_scope.action.as_str(),
                        "reviewer_capability_id": &reviewer_scope.capability_id,
                                            }),
                )?;
                (requested, Some(accepted))
            } else {
                (
                    new_surreal_crdt_event(
                        &scope,
                        kernel_task_run_id,
                        session_run_id,
                        "knowledge_crdt_ai_edit_proposal",
                        proposal_id,
                        idempotency_key,
                        KernelEventType::AiEditProposalDecided,
                        KernelActor::Operator(decided_by.to_owned()),
                        Some(current.correlation_id.clone()),
                        json!({
                            "proposal_id": proposal_id,
                            "review_state": decision.as_str(),
                            "decided_by": decided_by,
                            "decision_reason": decision_reason,
                            "document_id": &current.document_id,
                            "crdt_document_id": &current.crdt_document_id,
                            "recorded_event_id": &current.recorded_event_id,
                            "reviewer_principal_id": &reviewer.principal_id,
                            "reviewer_authenticated_session_id": &reviewer.session_id,
                            "reviewer_resource_id": &reviewer.resource_id,
                            "reviewer_grant_id": &reviewer.grant_id,
                            "reviewer_action": reviewer_scope.action.as_str(),
                            "reviewer_capability_id": &reviewer_scope.capability_id,
                            "diff_sha256": &current.diff_sha256,
                            "applied_update_id": &current.applied_update_id,
                            "applied_update_sha256": &current.applied_update_sha256,
                        }),
                    )?,
                    None,
                )
            };
        let stored = self
            .provider()
            .await?
            .decide_crdt_proposal_atomic(
                proposal_id,
                decision.as_str(),
                decided_by,
                decision_reason,
                event,
                promotion_accepted_event,
                &scope,
            )
            .await?;
        Ok(stored.map(crdt_proposal_record))
    }

    pub async fn bind_crdt_proposal_update(
        &self, proposal_id: &str, applied_update_id: &str, kernel_task_run_id: &str, idempotency_key: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtProposalRecord>> {
        self.authorize_proposal_operation().await?;
        let provider = self.provider().await?;
        let scope = self.surreal_write_scope("apply CRDT proposal")?;
        let store = self.clone();
        let (proposal_id, applied_update_id, kernel_task_run_id, idempotency_key) =
            (proposal_id.to_owned(), applied_update_id.to_owned(), kernel_task_run_id.to_owned(), idempotency_key.to_owned());
        provider.with_crdt_covering_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::ProposalApply, scope,
            move || async move { store.bind_crdt_proposal_update_authorized(
                &proposal_id, &applied_update_id, &kernel_task_run_id, &idempotency_key,
            ).await },
        ).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn bind_crdt_proposal_update_authorized(
        &self,
        proposal_id: &str,
        applied_update_id: &str,
        kernel_task_run_id: &str,
        idempotency_key: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtProposalRecord>> {
        let scope = self.surreal_write_scope("bind CRDT proposal to Yjs update")?;
        for (field, value) in [
            ("proposal_id", proposal_id),
            ("applied_update_id", applied_update_id),
            ("kernel_task_run_id", kernel_task_run_id),
            ("idempotency_key", idempotency_key),
        ] {
            require_token(field, value)?;
        }
        let provider = self.provider().await?;
        let Some(proposal) = provider.crdt_proposal_record(proposal_id, &scope).await? else {
            return Ok(None);
        };
        let Some(update) = provider
            .crdt_update_by_id(applied_update_id, &scope)
            .await?
        else {
            return Err(crdt_authority_denied(
                "applied CRDT update authority is unavailable",
            ));
        };
        validate_surreal_crdt_update_row(&update, &scope)?;
        if proposal.document_id != update.document_id
            || proposal.crdt_document_id != update.crdt_document_id
            || proposal.actor_id != update.actor_id
            || proposal.actor_kind != update.actor_kind
            || proposal.session_id != update.session_id
            || proposal.correlation_id != update.trace_id
            || update.update_seq != proposal.base_update_seq + 1
            || update.state_vector_before != proposal.base_state_vector
        {
            return Err(crdt_authority_denied(
                "proposal and applied Yjs update authority do not share terminal identity",
            ));
        }
        if proposal.review_state == "promoted" && proposal.applied_update_id.as_deref() == Some(applied_update_id) {
            self.canonical_proposal_realization(&provider, &proposal, &update, &scope).await?;
            return Ok(Some(crdt_proposal_record(proposal)));
        }
        if proposal.review_state != "approved" {
            return Err(crdt_authority_denied("initial proposal application requires canonical approval"));
        }
        let application_evidence = self.canonical_proposal_realization(&provider, &proposal, &update, &scope).await?;
        let actor = validated_crdt_actor(&proposal.actor_id, &proposal.actor_kind)?;
        let event = new_surreal_crdt_event(
            &scope,
            kernel_task_run_id,
            &proposal.session_id,
            "knowledge_crdt_ai_edit_proposal",
            proposal_id,
            idempotency_key,
            KernelEventType::AiEditProposalDecided,
            actor,
            Some(proposal.correlation_id.clone()),
            json!({
                "proposal_id": proposal_id,
                "applied_update_id": applied_update_id,
                "applied_update_sha256": proposal.diff_sha256,
                "approved_diff_sha256": proposal.diff_sha256,
                "yjs_update_sha256": update.update_sha256,
                "document_id": &proposal.document_id,
                "crdt_document_id": &proposal.crdt_document_id,
                "recorded_event_id": &proposal.recorded_event_id,
                "decided_event_id": &proposal.decided_event_id,
                "base_update_seq": proposal.base_update_seq,
                "base_state_vector": &proposal.base_state_vector,
                "update_seq": update.update_seq,
                "update_state_vector_before": &update.state_vector_before,
                "update_event_ledger_event_id": &update.event_ledger_event_id,
                "update_ledger_payload_hash": &update.ledger_payload_hash,
                "application_evidence": application_evidence,
            }),
        )?;
        let stored = provider
            .bind_crdt_proposal_update_atomic(
                proposal_id,
                applied_update_id,
                &proposal.diff_sha256,
                &proposal.actor_id,
                event,
                &scope,
            )
            .await?;
        Ok(stored.map(crdt_proposal_record))
    }

    async fn canonical_proposal_realization(
        &self, provider: &SurrealModelLaneStore, proposal: &SurrealModelLaneCrdtProposalRecord,
        update: &SurrealModelLaneCrdtUpdate, scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<Value> {
        self.canonical_proposal_realization_with_transaction(provider, proposal, update, scope, None).await
    }

    async fn canonical_proposal_realization_with_transaction(
        &self, provider: &SurrealModelLaneStore, proposal: &SurrealModelLaneCrdtProposalRecord,
        update: &SurrealModelLaneCrdtUpdate, scope: &SurrealModelLaneScope,
        transaction: Option<&crate::storage::surreal::SurrealTransactionContext<'_>>,
    ) -> ModelLaneResult<Value> {
        if !matches!(proposal.review_state.as_str(), "approved" | "promoted") || proposal.decided_event_id.is_none() {
            return Err(crdt_authority_denied("proposal application requires canonical approval"));
        }
        let (approval_sequence, update_sequence, persisted_evidence) = promotion_query!(transaction, provider,
            crdt_proposal_application_links, crdt_proposal_application_links_in_transaction, proposal, update, scope).await?;
        let snapshot = promotion_query!(transaction, provider, crdt_proposal_base_snapshot, crdt_proposal_base_snapshot_in_transaction,
            &proposal.document_id, &proposal.crdt_document_id, proposal.base_update_seq, scope,
        ).await?;
        let base_rows = promotion_query!(transaction, provider, crdt_update_chain, crdt_update_chain_in_transaction,
            &proposal.document_id, &proposal.crdt_document_id, 0,
            proposal.base_update_seq, scope,
        ).await?;
        if base_rows.last().is_none_or(|base| base.state_vector_after != proposal.base_state_vector)
            || snapshot.state_vector != proposal.base_state_vector {
            return Err(crdt_authority_denied("proposal canonical base sequence/vector is unavailable"));
        }
        validate_surreal_crdt_update_row(&base_rows[0], scope)?;
        let seen: BTreeSet<String> = promotion_query!(transaction, provider, crdt_seen_update_ids, crdt_seen_update_ids_in_transaction,
            &proposal.document_id, &proposal.crdt_document_id, proposal.base_update_seq, scope,
        ).await?.into_iter().collect();
        let evidence = derive_crdt_proposal_application_evidence(
            proposal, update, &snapshot, &base_rows, scope, seen, approval_sequence, update_sequence,
        )?;
        if persisted_evidence.as_ref().is_some_and(|persisted| persisted != &evidence) {
            return Err(crdt_authority_denied("application receipt evidence differs from fresh canonical Yjs realization"));
        }
        Ok(evidence)
    }

    pub async fn crdt_proposal(
        &self,
        proposal_id: &str,
    ) -> ModelLaneResult<Option<ModelLaneCrdtProposalRecord>> {
        require_token("proposal_id", proposal_id)?;
        let scope = self.surreal_read_scope("read CRDT proposal")?;
        self.provider()
            .await?
            .crdt_proposal_record(proposal_id, &scope)
            .await
            .map(|row| row.map(crdt_proposal_record))
            .map_err(Into::into)
    }

    /// Persist the model-selection projection and its canonical EventLedger
    /// receipt in one scoped Surreal transaction.
    pub async fn record_selection_audit_atomic(
        &self,
        input: NewModelLaneSelectionAudit,
    ) -> ModelLaneResult<ModelLaneSelectionAuditRecord> {
        for (field, value) in [
            ("audit_id", input.audit_id.as_str()),
            ("run_id", input.run_id.as_str()),
            ("selected_model_id", input.selected_model_id.as_str()),
            ("actor_ref", input.actor_ref.as_str()),
            ("reason", input.reason.as_str()),
            (
                "event_ledger_stream_id",
                input.event_ledger_stream_id.as_str(),
            ),
            ("work_packet_id", input.work_packet_id.as_str()),
            ("micro_task_id", input.micro_task_id.as_str()),
            ("task_board_id", input.task_board_id.as_str()),
            ("owner_session", input.owner_session.as_str()),
            ("idempotency_key", input.idempotency_key.as_str()),
            ("created_at_utc", input.created_at_utc.as_str()),
        ] {
            require_token(field, value)?;
        }
        parse_utc("created_at_utc", &input.created_at_utc)?;
        if !input.selection_context.is_object() {
            return Err(ModelLaneError::InvalidInput(
                "selection_context must be a JSON object".into(),
            ));
        }
        let scope = self.surreal_write_scope("record model selection audit")?;
        let provider = self.provider().await?;
        let run_row = provider
            .get(SurrealRecordKind::Run, &input.run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {}", input.run_id)))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        let run = surreal_run_record(run_row)?;
        require_equal(
            "selection_audit.event_ledger_stream_id",
            &input.event_ledger_stream_id,
            "run.event_ledger_stream_id",
            &run.event_ledger_stream_id,
        )?;
        for (field, requested, canonical) in [
            (
                "work_packet_id",
                input.work_packet_id.as_str(),
                run.work_packet_id.as_deref(),
            ),
            (
                "micro_task_id",
                input.micro_task_id.as_str(),
                run.micro_task_id.as_deref(),
            ),
            (
                "task_board_id",
                input.task_board_id.as_str(),
                run.task_board_id.as_deref(),
            ),
            (
                "owner_session",
                input.owner_session.as_str(),
                Some(run.owner_session.as_str()),
            ),
        ] {
            let canonical = canonical.ok_or_else(|| {
                ModelLaneError::AuthorityDenied(
                    "selection audit requires complete canonical run Locus authority".into(),
                )
            })?;
            require_equal(
                &format!("selection_audit.{field}"),
                requested,
                &format!("run.{field}"),
                canonical,
            )?;
        }
        let prepared = ModelLaneSelectionAuditRecord {
            inner: input,
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
        };
        self.access.require_lifecycle_active()?;
        let stored = provider
            .put_immutable(
                SurrealRecordKind::SelectionAudit,
                &prepared.audit_id,
                &prepared.run_id,
                &prepared.idempotency_key,
                serde_json::to_string(&prepared)?,
                vec![
                    format!("selected_model_id={}", prepared.selected_model_id),
                    format!("actor_ref={}", prepared.actor_ref),
                    format!("micro_task_id={}", prepared.micro_task_id),
                ],
                scoped_surreal_event_payload(
                    "hsk.model_lane_selection_audit@1",
                    &prepared,
                    &scope,
                )?,
                &scope,
            )
            .await?;
        provider
            .validate_event_link(SurrealRecordKind::SelectionAudit, &stored, &scope)
            .await?;
        surreal_selection_audit_record(stored)
    }

    pub async fn selection_audits_for_run(
        &self,
        run_id: &str,
    ) -> ModelLaneResult<Vec<ModelLaneSelectionAuditRecord>> {
        // Same read binding as `replay_run`: a canonical Read record-user scope reads the run's
        // durable authority rows under the SourceRead model-lane purpose.
        if crate::storage::surreal::current_record_user_scope()
            .is_some_and(|scope| scope.action == crate::storage::surreal::resource_authority::ResourceAction::Read) {
            crate::storage::surreal::with_model_lane_operation(
                crate::storage::surreal::ContextCoordinationPurpose::SourceRead, self.selection_audits_for_run_source(run_id),
            ).await
        } else {
            self.selection_audits_for_run_source(run_id).await
        }
    }

    async fn selection_audits_for_run_source(
        &self,
        run_id: &str,
    ) -> ModelLaneResult<Vec<ModelLaneSelectionAuditRecord>> {
        require_token("run_id", run_id)?;
        let scope = self.surreal_read_scope("read model selection audits")?;
        let provider = self.provider().await?;
        let rows = provider
            .list_run(SurrealRecordKind::SelectionAudit, run_id, &scope)
            .await?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            provider
                .validate_event_link(SurrealRecordKind::SelectionAudit, &row, &scope)
                .await?;
            records.push(surreal_selection_audit_record(row)?);
        }
        Ok(records)
    }

    #[cfg(feature = "surreal-test-support")]
    pub async fn test_cleanup_receipts_bounded(
        &self,
        max_rows: usize,
    ) -> ModelLaneResult<Vec<ModelLaneCleanupReceiptInspection>> {
        let scope = self.surreal_read_scope("inspect bounded cleanup receipts")?;
        let provider = self.provider().await?;
        let rows = provider
            .test_list_kind_bounded(SurrealRecordKind::SessionCleanupReceipt, max_rows, &scope)
            .await?;
        let mut receipts = Vec::with_capacity(rows.len());
        for row in rows {
            provider
                .validate_event_link(SurrealRecordKind::SessionCleanupReceipt, &row, &scope)
                .await?;
            let receipt = cleanup_receipt_from_surreal(&row)?;
            receipts.push(ModelLaneCleanupReceiptInspection {
                instance_id: receipt.instance_id,
                lane_id: receipt.lane_id,
                process_uuid: receipt.process_uuid,
                terminal_event_id: receipt.terminal_event_id,
                resource_evicted_event_id: receipt.resource_evicted_event_id,
                status: receipt.status,
                terminal_state: receipt.terminal_state,
                reason: receipt.reason,
                exit_code: receipt.exit_code,
                last_error: receipt.last_error,
            });
        }
        Ok(receipts)
    }

    #[cfg(feature = "surreal-test-support")]
    pub async fn test_recovery_run_high_watermark(&self, run_id: &str) -> ModelLaneResult<i64> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let scope = self.surreal_write_scope("inspect checkpoint producer run high watermark")?;
        let original = crate::storage::surreal::current_record_user_scope()
            .ok_or_else(|| ModelLaneError::AuthorityDenied(
                "checkpoint watermark inspection requires original Workspace/Create fs.write authority".into(),
            ))?;
        if original.action != ResourceAction::Create || original.capability_id != "fs.write"
            || original.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
            || original.session_id != scope.authenticated_session_id
            || !matches!(crate::storage::surreal::current_model_lane_subject(), Some(subject)
                if subject.kind == ResourceKind::Workspace && subject.external_id == scope.workspace_id)
        {
            return Err(ModelLaneError::AuthorityDenied(
                "checkpoint watermark inspection requires exact original Workspace/Create fs.write authority".into(),
            ));
        }
        require_token("run_id", run_id)?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        let run_id = run_id.to_owned();
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::RecoveryCheckpointRecord,
            provider.clone().with_context_bundle_transaction(
                crate::storage::surreal::ContextCoordinationPurpose::RecoveryCheckpointRecord,
                run_id.clone(), Vec::new(), scope.clone(),
                move || async move {
                    let run_id = run_id.as_str();
                    let row = provider.get(SurrealRecordKind::Run, run_id, &scope).await?
                        .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {run_id}")))?;
                    provider.validate_event_link(SurrealRecordKind::Run, &row, &scope).await?;
                    let run = surreal_run_record(row)?;
                    let head = provider.run_event_high_watermark(run_id, &run.event_ledger_stream_id, &scope)
                        .await?.ok_or_else(|| ModelLaneError::IntegrityViolation(
                            "recovery run has no exact-scope EventLedger high watermark".into(),
                        ))?;
                    store.surreal_write_scope("finish checkpoint producer run high watermark inspection")?;
                    Ok(head)
                    },
            ),
        ).await
    }

    #[cfg(all(feature = "surreal-test-support", feature = "test-utils"))]
    pub async fn test_recovery_discovery_read_proof(&self) -> ModelLaneResult<serde_json::Value> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let scope = self.surreal_write_scope("prove fixed recovery discovery field restrictions")?;
        let original = crate::storage::surreal::current_record_user_scope()
            .ok_or_else(|| ModelLaneError::AuthorityDenied(
                "recovery discovery proof requires original Workspace/Update authority".into(),
            ))?;
        if original.action != ResourceAction::Update
            || original.capability_id != "model_lane.recovery.execute"
            || original.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
            || original.session_id != scope.authenticated_session_id
            || !matches!(crate::storage::surreal::current_model_lane_subject(), Some(subject)
                if subject.kind == ResourceKind::Workspace && subject.external_id == scope.workspace_id)
        {
            return Err(ModelLaneError::AuthorityDenied(
                "recovery discovery proof requires exact original Workspace/Update authority".into(),
            ));
        }
        let result = crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::RecoveryExecute,
            self.provider().await?.recovery_discovery_read_proof_for_test(&scope),
        ).await?;
        self.surreal_write_scope("finish fixed recovery discovery field proof")?;
        Ok(result)
    }

    #[cfg(all(feature = "surreal-test-support", feature = "runtime-full"))]
    pub async fn test_capture_projection_scope_observation<'owner>(
        &self,
        owner: &'owner crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore,
        run_id: &str,
        checkpoint_id: &str,
    ) -> ModelLaneResult<(ModelLaneProjectionScopeObservationToken<'owner>, serde_json::Value)> {
        let scope = self.surreal_write_scope("capture finite owned checkpoint observation")?;
        let (inner, baseline) = self.provider().await?
            .test_capture_projection_scope_observation(owner, run_id, checkpoint_id, &scope).await?;
        Ok((ModelLaneProjectionScopeObservationToken { inner }, baseline))
    }

    #[cfg(all(feature = "surreal-test-support", feature = "runtime-full"))]
    pub async fn test_observe_projection_scope_corruption(
        &self,
        owner: &crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore,
        token: &ModelLaneProjectionScopeObservationToken<'_>,
    ) -> ModelLaneResult<serde_json::Value> {
        Ok(self.provider().await?
            .test_observe_projection_scope_corruption(owner, &token.inner).await?)
    }
    /// Fixture-owned observation; native access is tested separately.
    #[cfg(all(feature = "surreal-test-support", feature = "runtime-full"))]
    pub async fn test_recovery_authority_snapshot(
        &self,
        owner: &crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore,
        record_kind: &str,
        run_id: &str,
        aggregate_id: &str,
    ) -> ModelLaneResult<ModelLaneRecoveryAuthorityTestSnapshot> {
        let kind = match record_kind {
            "recovery_checkpoint" => SurrealRecordKind::RecoveryCheckpoint,
            "recovery_event" => SurrealRecordKind::RecoveryEvent,
            _ => return Err(ModelLaneError::InvalidInput(
                "finite recovery observation requires checkpoint or recovery-event kind".into(),
            )),
        };
        let scope = self.surreal_write_scope("observe finite recovery authority fixture")?;
        if crate::storage::surreal::current_record_user_scope().is_some() {
            return Err(ModelLaneError::AuthorityDenied(
                "finite recovery observation requires the original fixture-owned context".into(),
            ));
        }
        let row = self.provider().await?
            .test_recovery_authority_snapshot(owner, kind, run_id, aggregate_id, &scope).await?;
        self.surreal_write_scope("finish finite recovery authority fixture observation")?;
        Ok(ModelLaneRecoveryAuthorityTestSnapshot {
            record_json: row.record_json,
            event_id: row.event_id,
            event_seq: row.event_seq,
            event_stream_version: row.event_stream_version,
            transaction_seq: row.transaction_seq,
            receipt_event_id: row.receipt_event_id,
            receipt_event_seq: row.receipt_event_seq,
            receipt_event_stream_version: row.receipt_event_stream_version,
            receipt_session_run_id: row.receipt_session_run_id,
            receipt_payload_json: row.receipt_payload_json,
            receipt_payload_hash: row.receipt_payload_hash,
        })
    }

    #[cfg(feature = "surreal-test-support")]
    pub async fn test_scoped_authority_receipts(
        &self,
        run_id: &str,
        max_rows: usize,
    ) -> ModelLaneResult<Vec<ModelLaneScopedAuthorityReceipt>> {
        let scope = self.surreal_read_scope("inspect scoped canonical authority receipts")?;
        let provider = self.provider().await?;
        let original = crate::storage::surreal::current_record_user_scope();
        let rows = if original.as_ref().is_some_and(|scope| {
            scope.action == crate::storage::surreal::resource_authority::ResourceAction::Read
                && scope.capability_id == "diagnostics.read"
        }) {
            let provider = provider.clone();
            let run_id = run_id.to_owned();
            self.with_routing_read_operation(
                "diagnostics.read",
                crate::storage::surreal::ContextCoordinationPurpose::RoutingDiagnosticsRead,
                run_id.clone(),
                String::new(),
                move || async move {
                    Ok(provider
                        .test_scoped_authority_receipts(&run_id, max_rows, &scope)
                        .await?)
                },
            )
            .await?
        } else {
            let inspect = provider.test_scoped_authority_receipts(run_id, max_rows, &scope);
            if original.is_some() {
                crate::storage::surreal::with_model_lane_operation(
                    crate::storage::surreal::ContextCoordinationPurpose::SourceRead,
                    inspect,
                )
                .await?
            } else {
                inspect.await?
            }
        };
        Ok(rows
            .into_iter()
            .map(|row| ModelLaneScopedAuthorityReceipt {
                record_kind: row.record_kind,
                aggregate_id: row.aggregate_id,
                run_id: row.run_id,
                event_id: row.event_id,
                event_ledger_seq: row.event_ledger_seq,
                event_type: row.event_type,
                payload_hash: row.payload_hash,
                owner_account_id: row.owner_account_id,
                actor_principal_id: row.actor_principal_id,
                authenticated_session_id: row.authenticated_session_id,
                access_space_id: row.access_space_id,
                workspace_id: row.workspace_id,
            })
            .collect())
    }

    #[cfg(feature = "surreal-test-support")]
    pub async fn test_corrupt_scoped_authority(
        &self,
        record_kind: &str,
        aggregate_id: &str,
        corruption: ModelLaneAuthorityTestCorruption,
    ) -> ModelLaneResult<()> {
        if matches!(corruption,
            ModelLaneAuthorityTestCorruption::RecoveryReplayOrderGap
                | ModelLaneAuthorityTestCorruption::RecoveryCheckpointProjectionDrift
                | ModelLaneAuthorityTestCorruption::RecoveryCheckpointReceiptIdentity
                | ModelLaneAuthorityTestCorruption::RecoveryCheckpointStream)
        {
            return Err(ModelLaneError::InvalidInput(
                "finite recovery corruption requires its isolated test-store owner".into(),
            ));
        }
        let kind = surreal_record_kind(record_kind).ok_or_else(|| {
            ModelLaneError::InvalidInput(format!(
                "unsupported ModelLane authority record kind {record_kind}"
            ))
        })?;
        let scope = self.surreal_write_scope("corrupt scoped authority for denial proof")?;
        self.provider()
            .await?
            .test_corrupt_scoped_authority(kind, aggregate_id, corruption.as_str(), &scope)
            .await?;
        Ok(())
    }

    #[cfg(all(feature = "surreal-test-support", feature = "runtime-full"))]
    pub async fn test_corrupt_owned_recovery_authority(
        &self,
        owner: &crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore,
        record_kind: &str,
        aggregate_id: &str,
        corruption: ModelLaneAuthorityTestCorruption,
    ) -> ModelLaneResult<()> {
        let kind = match (record_kind, corruption) {
            ("recovery_event", ModelLaneAuthorityTestCorruption::RecoveryReplayOrderGap) =>
                SurrealRecordKind::RecoveryEvent,
            ("recovery_checkpoint", ModelLaneAuthorityTestCorruption::RecoveryCheckpointProjectionDrift
                | ModelLaneAuthorityTestCorruption::RecoveryCheckpointReceiptIdentity
                | ModelLaneAuthorityTestCorruption::RecoveryCheckpointStream) =>
                SurrealRecordKind::RecoveryCheckpoint,
            _ => return Err(ModelLaneError::InvalidInput(
                "finite recovery corruption selector and record kind differ".into(),
            )),
        };
        let scope = self.surreal_write_scope("corrupt owned recovery fixture for proof")?;
        self.provider().await?
            .test_corrupt_owned_recovery_authority(owner, kind, aggregate_id, corruption.as_str(), &scope)
            .await?;
        Ok(())
    }

    pub(crate) async fn record_session_cleanup_receipt(
        &self,
        instance_id: &str,
        lane_id: Option<&str>,
        process_uuid: Uuid,
        terminal_event_id: Uuid,
        resource_evicted_event_id: Uuid,
        status: &str,
        terminal_state: &str,
        reason: &str,
        exit_code: i32,
        last_error: Option<&str>,
    ) -> ModelLaneResult<()> {
        let scope = self.surreal_write_scope("record swarm-session cleanup receipt")?;
        let provider = self.provider().await?;
        let run_id = if let Some(lane_id) = lane_id {
            let lane = provider
                .get(SurrealRecordKind::Lane, lane_id, &scope)
                .await?
                .ok_or_else(|| ModelLaneError::NotFound(format!("lane_id {lane_id}")))?;
            provider
                .validate_event_link(SurrealRecordKind::Lane, &lane, &scope)
                .await?;
            lane.run_id
        } else {
            process_uuid.to_string()
        };
        let record = serde_json::json!({
            "schema_id": "hsk.swarm_session_cleanup_receipt@1",
            "instance_id": instance_id,
            "lane_id": lane_id,
            "process_uuid": process_uuid,
            "terminal_event_id": terminal_event_id,
            "resource_evicted_event_id": resource_evicted_event_id,
            "status": status,
            "terminal_state": terminal_state,
            "reason": reason,
            "exit_code": exit_code,
            "last_error": last_error,
        });
        let record_json = serde_json::to_string(&record)?;
        let search_terms = vec![
            format!("instance_id={instance_id}"),
            format!("process_uuid={process_uuid}"),
            format!("status={status}"),
        ];
        let canonical_key = cleanup_receipt_aggregate_id(instance_id, process_uuid);
        let mut selected_key = canonical_key.clone();
        let mut existing = provider.get(SurrealRecordKind::SessionCleanupReceipt, &canonical_key, &scope).await?;
        if existing.is_none() {
            if let Some(legacy) = provider.get(SurrealRecordKind::SessionCleanupReceipt, instance_id, &scope).await? {
                provider.validate_event_link(SurrealRecordKind::SessionCleanupReceipt, &legacy, &scope).await?;
                let prior = cleanup_receipt_from_surreal(&legacy)?;
                if prior.instance_id == instance_id && prior.lane_id.as_deref() == lane_id
                    && prior.process_uuid == process_uuid && prior.terminal_event_id == terminal_event_id
                    && prior.resource_evicted_event_id == resource_evicted_event_id {
                    selected_key = legacy.aggregate_id.clone();
                    existing = Some(legacy);
                }
            }
        }
        let stored = if let Some(existing) = existing {
            provider
                .validate_event_link(SurrealRecordKind::SessionCleanupReceipt, &existing, &scope)
                .await?;
            let prior = cleanup_receipt_from_surreal(&existing)?;
            if prior.instance_id != instance_id
                || prior.lane_id.as_deref() != lane_id
                || prior.process_uuid != process_uuid
                || prior.terminal_event_id != terminal_event_id
                || prior.resource_evicted_event_id != resource_evicted_event_id
            {
                return Err(ModelLaneError::IdempotencyConflict(format!(
                    "cleanup receipt {instance_id} immutable authority changed"
                )));
            }
            provider
                .replace(
                    SurrealRecordKind::SessionCleanupReceipt,
                    &selected_key,
                    record_json,
                    search_terms,
                    serde_json::to_string(&record)?,
                    &scope,
                )
                .await?
                .ok_or_else(|| {
                    ModelLaneError::IntegrityViolation(format!(
                        "cleanup receipt {instance_id} disappeared during replacement"
                    ))
                })?
        } else {
            provider
                .put_immutable(
                    SurrealRecordKind::SessionCleanupReceipt,
                    &selected_key,
                    &run_id,
                    &format!("session-cleanup:{selected_key}"),
                    record_json,
                    search_terms,
                    serde_json::to_string(&record)?,
                    &scope,
                )
                .await?
        };
        provider
            .validate_event_link(SurrealRecordKind::SessionCleanupReceipt, &stored, &scope)
            .await?;
        Ok(())
    }

    /// Durable cleanup intents that survived a coordinator/runtime restart.
    /// Boot reconciliation reads only exact-scope receipts whose linked event
    /// carries no original request authority.
    pub(crate) async fn pending_session_cleanup_receipts(
        &self,
    ) -> ModelLaneResult<Vec<DurableSessionCleanupReceipt>> {
        let scope = self.surreal_read_scope("read pending swarm-session cleanup receipts")?;
        let provider = self.provider().await?;
        let rows = provider
            .list_uncredentialed_session_cleanup_receipts(&scope)
            .await?;
        let mut receipts = Vec::new();
        for row in rows {
            provider
                .validate_event_link(SurrealRecordKind::SessionCleanupReceipt, &row, &scope)
                .await?;
            let receipt = cleanup_receipt_from_surreal(&row)?;
            if receipt.status != "completed" {
                receipts.push(receipt);
            }
        }
        Ok(receipts)
    }

    pub(crate) async fn cleanup_process_is_durably_closed(
        &self,
        process_uuid: Uuid,
    ) -> ModelLaneResult<bool> {
        let scope = self.surreal_read_scope("verify swarm-session cleanup process closure")?;
        self.provider()
            .await?
            .process_is_durably_closed(process_uuid, &scope)
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn session_cleanup_completed(
        &self,
        instance_id: &str,
        expected_process_uuid: Uuid,
        expected_lane_id: Option<&str>,
        terminal_state: &str,
        reason: &str,
    ) -> ModelLaneResult<bool> {
        let scope = self.surreal_read_scope("verify swarm-session cleanup completion")?;
        let provider = self.provider().await?;
        let canonical_key = cleanup_receipt_aggregate_id(instance_id, expected_process_uuid);
        let row = match provider.get(SurrealRecordKind::SessionCleanupReceipt, &canonical_key, &scope).await? {
            Some(row) => Some(row),
            None => provider.get(SurrealRecordKind::SessionCleanupReceipt, instance_id, &scope).await?,
        };
        let Some(row) = row else { return Ok(false); };
        provider
            .validate_event_link(SurrealRecordKind::SessionCleanupReceipt, &row, &scope)
            .await?;
        let receipt = cleanup_receipt_from_surreal(&row)?;
        Ok(receipt.instance_id == instance_id && receipt.process_uuid == expected_process_uuid
            && receipt.lane_id.as_deref() == expected_lane_id
            && receipt.status == "completed"
            && receipt.terminal_state == terminal_state
            && receipt.reason == reason)
    }

    pub(crate) async fn record_cloud_revocation_cleanup_progress(
        &self,
        progress: CloudRevocationCleanupProgress,
    ) -> ModelLaneResult<VerifiedCloudRevocationCleanup> {
        let scope = self.surreal_write_scope("record cloud revocation cleanup progress")?;
        let provider = self.provider().await?.clone();
        let writer = provider.clone();
        let store = self.clone();
        let write_scope = scope.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudConsentRevocation,
            scope,
            move || async move {
                store.verify_cloud_revocation_cleanup_identity(&progress.target.identity).await?;
                Ok(writer.record_cloud_revocation_cleanup_progress(&progress, &write_scope).await?)
            },
        ).await
    }

    pub(super) async fn record_cloud_revocation_cleanup_completion(
        &self,
        proof: super::coordinator::CloudRevocationCleanupCompletionProof,
    ) -> ModelLaneResult<VerifiedCloudRevocationCleanup> {
        let (target, generation, terminal_event_id, resource_evicted_event_id) = proof.into_parts();
        if generation == 0
            || target.start.process_uuid != target.identity.process_uuid
            || terminal_event_id == resource_evicted_event_id
            || terminal_event_id == target.identity.process_uuid
            || resource_evicted_event_id == target.identity.process_uuid
        {
            return Err(ModelLaneError::AuthorityDenied(
                "CX-MM-007 cleanup completion proof does not match its START or stable event identities".into(),
            ));
        }

        let scope = self.surreal_write_scope("record cloud revocation cleanup completion")?;
        let provider = self.provider().await?.clone();
        let writer = provider.clone();
        let store = self.clone();
        let write_scope = scope.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudConsentRevocation,
            scope,
            move || async move {
                store.verify_cloud_revocation_cleanup_identity(&target.identity).await?;
                let completion = CloudRevocationCleanupCompletion {
                    identity: target.identity,
                    terminal_event_id,
                    resource_evicted_event_id,
                };
                Ok(writer
                    .record_cloud_revocation_cleanup_completion(completion, &write_scope)
                    .await?)
            },
        ).await
    }

    pub(crate) async fn cloud_revocation_cleanup_completion(
        &self,
        identity: CloudRevocationCleanupIdentity,
    ) -> ModelLaneResult<Option<VerifiedCloudRevocationCleanup>> {
        let scope = self.surreal_write_scope("verify cloud revocation cleanup completion")?;
        let provider = self.provider().await?.clone();
        let reader = provider.clone();
        let store = self.clone();
        let write_scope = scope.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudConsentRevocation,
            scope,
            move || async move {
                store.verify_cloud_revocation_cleanup_identity(&identity).await?;
                let receipt = reader.cloud_revocation_cleanup_readback(&identity, &write_scope).await?;
                Ok(receipt.filter(|verified| verified.receipt.status == "completed"))
            },
        ).await
    }

    async fn verify_cloud_revocation_cleanup_identity(&self, identity: &CloudRevocationCleanupIdentity) -> ModelLaneResult<()> {
        let exact = require_exact_lifecycle_write_scope(self)?;
        let scope = cloud_model_lane_scope(&exact);
        let cloud = self.cloud_authority().await?;
        let denied = || ModelLaneError::AuthorityDenied("CX-MM-007 cleanup target lacks a matching cloud lane and committed consent revocation".into());
        let lane = cloud.get(CloudModelLaneRecordKind::CloudLane, &identity.lane_id, &scope).await?.ok_or_else(denied)?;
        let lane: ModelLaneRecord = serde_json::from_str(&lane.record_json)?;
        let consent = cloud.get(CloudModelLaneRecordKind::ConsentReceipt, &identity.consent_receipt_id, &scope).await?.ok_or_else(denied)?;
        let revoked: ModelLaneCloudConsentReceiptRecord = serde_json::from_str(&consent.record_json)?;
        validate_cloud_consent_authority_surreal(&revoked, &consent)?;
        let revocation_reason = revoked.diagnostic_payload["revocation_reason"].as_str().ok_or_else(denied)?;
        if revoked.status != ModelLaneCloudConsentReceiptStatus::Revoked || revoked.approved
            || revoked.run_id != identity.run_id || revoked.projection_plan_id != identity.projection_plan_id
            || revoked.consent_receipt_id != identity.consent_receipt_id
            || lane.run_id != identity.run_id || lane.lane_id != identity.lane_id
            || lane.model_session_id != format!("swarm-session:{}", identity.instance_id)
            || lane.process_ownership_ref.as_deref() != Some(format!("process-ledger://{}", identity.process_uuid).as_str())
            || lane.projection_plan_ref.as_deref() != Some(identity.projection_plan_id.as_str())
            || lane.consent_receipt_ref.as_deref() != Some(identity.consent_receipt_id.as_str())
            || identity.reason != format!("CX-MM-007 cloud consent revoked: {revocation_reason}")
        {
            return Err(denied());
        }
        Ok(())
    }

    pub async fn record_successful_launch(
        &self,
        request: &SpawnRequest,
        live: &LiveSession,
    ) -> ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord)> {
        let records = build_successful_launch_records(request, live)?;
        self.record_prepared_launch(records).await
    }

    pub async fn record_prepared_launch(
        &self,
        records: (NewModelLaneRun, NewModelLane),
    ) -> ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord)> {
        validate_run(&records.0)?;
        validate_lane(&records.1)?;
        validate_prepared_launch_pair(&records.0, &records.1)?;
        let scope = self.surreal_write_scope("prepared runtime launch")?;
        let provider = self.provider().await?.clone();
        let existing = crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::RunCreate,
            provider.get(SurrealRecordKind::Run, &records.0.run_id, &scope)).await?;
        let requires_attachment = if let Some(existing) = existing {
            let existing = surreal_run_record(existing)?;
            merge_run_for_lane(&existing, records.0.clone(), &records.1)?.is_some()
        } else { false };
        if !requires_attachment { return self.record_prepared_launch_source(records).await; }
        // A cloud lane that joins a run needs three commits in this order: the revocable cloud run row, the run
        // attachment, the lane. The attachment sources cover the second one only. An outer transaction over all
        // three would block the cloud writes, and its rollback would leave their rows behind.
        let attaches_run_only = is_cloud_lane(&records.1);
        if attaches_run_only { self.publish_cloud_run_of_launch(&records).await?; }
        let sources = self.storage.capture_run_attachment_sources(self, records.0.run_id.clone()).await?;
        let worker = sources.clone(); let run_id = records.0.run_id.clone(); let store = self.clone();
        if attaches_run_only {
            let (run, lane) = records;
            let attached = lane.clone();
            let stored_run = crate::storage::surreal::resource_authority::with_routing_original_sources(sources,
                provider.with_context_bundle_transaction(crate::storage::surreal::ContextCoordinationPurpose::RunAttachment,
                    run_id, Vec::new(), scope, move || async move {
                        worker.revalidate().await?;
                        let stored_run = store.record_or_extend_run_surreal(run, &attached).await?;
                        worker.revalidate().await?;
                        Ok::<_, ModelLaneError>(stored_run)
                    })).await?;
            // The sources ended with the attachment. The lane is saved under the Create authority alone and
            // checks its consent again.
            let stored_lane = self.record_lane(lane).await?;
            return Ok((stored_run, stored_lane));
        }
        crate::storage::surreal::resource_authority::with_routing_original_sources(sources,
            provider.with_context_bundle_transaction(crate::storage::surreal::ContextCoordinationPurpose::RunAttachment,
                run_id, Vec::new(), scope, move || async move {
                    worker.revalidate().await?;
                    let result = store.record_prepared_launch_source(records).await?;
                    worker.revalidate().await?;
                    Ok::<_, ModelLaneError>(result)
                })).await
    }

    /// Checks the consent of a cloud launch and publishes the cloud run row that its revocation reads.
    async fn publish_cloud_run_of_launch(&self, records: &(NewModelLaneRun, NewModelLane)) -> ModelLaneResult<()> {
        let check = cloud_launch_check_from_records(&records.0, &records.1);
        require_exact_cloud_launch_scope(&self.access)?;
        if let Err(error) = self.ensure_cloud_launch_authority_surreal(&check).await {
            return self
                .deny_cloud_launch(
                    check,
                    &format!("final cloud launch insertion fence denied: {error}"),
                )
                .await;
        }
        self.record_cloud_run_surreal(records.0.clone(), check).await?;
        Ok(())
    }

    async fn record_prepared_launch_source(
        &self, records: (NewModelLaneRun, NewModelLane),
    ) -> ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord)> {
        validate_run(&records.0)?;
        validate_lane(&records.1)?;
        validate_prepared_launch_pair(&records.0, &records.1)?;
        if is_cloud_lane(&records.1) {
            // Consent revocation derives its covered lanes from model_lane_cloud_authority via
            // list_consent_lanes (storage/surreal/cloud_model_lane.rs). Until now the only writer
            // of those rows was a #[cfg(feature = "test-utils")] helper, so in production the
            // fence always matched zero lanes and revoking a LIVE cloud launch was structurally
            // impossible — the HBR-PRIV-006 revocation guarantee could never hold. The binding
            // itself already existed on the main lane row (consent_receipt_ref); it was simply
            // absent from the store the fence reads.
            //
            // Written BEFORE the main lane is published so a cloud lane is never visible live
            // without its revocable binding; publishing first would leave a window in which a
            // running lane cannot be revoked. The cloud_lane binding itself has one writer:
            // record_lane (first insert), which runs below before the live Lane row.
            self.publish_cloud_run_of_launch(&records).await?;
        }
        let stored_run = self
            .record_or_extend_run_surreal(records.0, &records.1)
            .await?;
        let stored_lane = self.record_lane(records.1).await?;
        Ok((stored_run, stored_lane))
    }

    /// Enrolls a runtime lane on an existing canonical run.
    ///
    /// Under Update (a routing stage launch) the separate Create authority of the same session is captured
    /// and checked first; there is no fallback when that fails. The capture ends before the write, and no
    /// outer transaction or routing source covers it: the lane write opens its own run and lane domain, which
    /// an outer one would block. Nothing is checked after the write, because a failure there would report a
    /// stored lane as failed. A restarted cloud stage stays refused by `replace_lane_generation`.
    ///
    /// A `launch_grant` that is already set is the grant of the lane's first launch: the restart is saved
    /// under it or refused, also when that grant ends after the first check. Otherwise the captured grant
    /// goes there before anything is written.
    pub(crate) async fn record_existing_run_launch(
        &self, expected: &ModelLaneRunRecord, records: (NewModelLaneRun, NewModelLane),
        launch_grant: Option<&std::sync::OnceLock<String>>,
    ) -> ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord)> {
        use crate::storage::surreal::resource_authority::{ResourceAction, with_captured_routing_original_sources};
        let original = crate::storage::surreal::current_record_user_scope()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        if original.action == ResourceAction::Create {
            return self.record_existing_run_launch_source(expected, records, false).await;
        }
        let first_grant = launch_grant.and_then(std::sync::OnceLock::get).cloned();
        if let Some(first_grant) = &first_grant {
            self.require_lane_launch_grant(&records.1.lane_id, first_grant).await?;
        }
        let sources = self.storage.capture_routing_original_sources(self, ResourceAction::Update,
            "fs.write", expected.run_id.clone(), String::new(), None, None, true).await?;
        sources.revalidate().await?;
        let mut create = sources.create_scope()?;
        if first_grant.is_some() {
            create.grant_id = first_grant.clone();
        }
        if let (Some(launch_grant), Some(grant_id)) = (launch_grant, create.grant_id.clone()) {
            let _ = launch_grant.set(grant_id);
        }
        drop(sources);
        let lane_id = records.1.lane_id.clone();
        let saved = self.storage.with_record_user_scope(create, with_captured_routing_original_sources(None,
            self.record_existing_run_launch_source(expected, records, first_grant.is_some()))).await;
        if let (Err(error), Some(first_grant)) = (&saved, &first_grant) {
            if error.launch_save_was_refused() {
                match self.require_lane_launch_grant(&lane_id, first_grant).await {
                    Err(refusal) if refusal.is_launch_grant_refusal() => return Err(refusal),
                    _ => {}
                }
            }
        }
        saved
    }

    /// `restarts_lane`: the lane was read before the launch, so its first insert is not an option.
    async fn record_existing_run_launch_source(
        &self, expected: &ModelLaneRunRecord, records: (NewModelLaneRun, NewModelLane), restarts_lane: bool,
    ) -> ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord)> {
        validate_run(&records.0)?;
        validate_lane(&records.1)?;
        validate_prepared_launch_pair(&records.0, &records.1)?;
        #[cfg(any(test, feature = "test-utils"))]
        pause_run_launch_for_test(RunLaunchPauseForTest::BeforeRunRead).await;
        let scope = self.surreal_read_scope("runtime enrollment canonical run")?;
        let provider = self.provider().await?;
        let row = crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::LaneCreate,
            provider.get(SurrealRecordKind::Run, &expected.run_id, &scope)).await?
            .ok_or_else(ModelLaneError::launch_records_hidden)?;
        let current = surreal_run_record(row)?;
        if current != *expected || records.0.run_id != current.run_id
            || records.0.engine_profile != current.engine_profile
            || records.1.engine_profile != current.engine_profile
            || records.0.trace_id != current.trace_id
            || records.0.coordinator_session_id != current.coordinator_session_id
            || records.0.owner_session != current.owner_session
            || records.0.work_packet_id != current.work_packet_id
            || records.0.micro_task_id != current.micro_task_id
            || records.0.task_board_id != current.task_board_id
            || records.0.event_ledger_stream_id != current.event_ledger_stream_id
            || records.0.locus_binding.as_ref().map(|locus| &locus.locus_binding_ref)
                != current.locus_binding.as_ref().map(|locus| &locus.locus_binding_ref)
        { return Err(ModelLaneError::AuthorityDenied("existing-run runtime enrollment identity differs".into())); }
        if is_cloud_lane(&records.1) {
            let check = cloud_launch_check_from_records(&records.0, &records.1);
            require_exact_cloud_launch_scope(&self.access)?;
            self.ensure_cloud_launch_authority_surreal(&check).await?;
        }
        #[cfg(any(test, feature = "test-utils"))]
        pause_run_launch_for_test(RunLaunchPauseForTest::BeforeLaneRead).await;
        // record_lane writes the revocable cloud_lane binding (single writer) before the live row.
        let lane = self
            .record_lane_of_launch(records.1, restarts_lane)
            .await
            .map_err(|error| match error {
                ModelLaneError::Surreal(error) if error.is_unwritten_authority_row() => {
                    ModelLaneError::launch_records_hidden()
                }
                error => error,
            })?;
        Ok((current, lane))
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_record_prepared_launch_holding_receipt_fence(
        &self,
        records: (NewModelLaneRun, NewModelLane),
        entered: std::sync::Arc<tokio::sync::Notify>,
        release: std::sync::Arc<tokio::sync::Notify>,
    ) -> ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord)> {
        validate_run(&records.0)?;
        validate_lane(&records.1)?;
        validate_prepared_launch_pair(&records.0, &records.1)?;
        require_exact_cloud_launch_scope(&self.access)?;
        let check = cloud_launch_check_from_records(&records.0, &records.1);
        self.ensure_cloud_launch_authority_surreal(&check).await?;
        entered.notify_one();
        release.notified().await;
        // Recheck after the pause: a concurrent revocation that won during the
        // test fence must prevent the cloud lane write.
        self.ensure_cloud_launch_authority_surreal(&check).await?;
        let stored_run = self.record_cloud_run_surreal(records.0, check).await?;
        let stored_lane = self.record_cloud_lane_surreal(records.1).await?;
        Ok((stored_run, stored_lane))
    }

    pub async fn record_normalized_launch(
        &self,
        launch: DexterityNormalizedLaunch,
    ) -> ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord)> {
        self.record_prepared_launch(launch.to_records()?).await
    }

    pub async fn approve_artifact(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authorization: crate::storage::surreal::resource_authority::AuthorizationRequest,
        request: ArtifactOperatorApprovalRequest,
    ) -> ModelLaneResult<ArtifactOperatorApprovalRecord> {
        match self.execute_owner_action(bootstrap, authorization,
            WorkspaceOwnerActionCommand::IssueArtifactApproval(request)).await? {
            WorkspaceOwnerActionResult::ArtifactApproval(receipt) => Ok(ArtifactOperatorApprovalRecord { receipt }),
            _ => Err(ModelLaneError::IntegrityViolation("Owner action returned a different command result".into())),
        }
    }

    pub async fn designate_validator_runner(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authorization: crate::storage::surreal::resource_authority::AuthorizationRequest,
        request: WorkspaceValidatorRunnerDesignationRequest,
    ) -> ModelLaneResult<WorkspaceValidatorRunnerDesignationRecord> {
        match self.execute_owner_action(bootstrap, authorization,
            WorkspaceOwnerActionCommand::IssueRunnerDesignation(request)).await? {
            WorkspaceOwnerActionResult::RunnerDesignation { request, event, content_hash } =>
                Ok(WorkspaceValidatorRunnerDesignationRecord { request, event, content_hash }),
            _ => Err(ModelLaneError::IntegrityViolation("Owner action returned a different command result".into())),
        }
    }

    async fn execute_owner_action(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authorization: crate::storage::surreal::resource_authority::AuthorizationRequest,
        command: WorkspaceOwnerActionCommand,
    ) -> ModelLaneResult<WorkspaceOwnerActionResult> {
        use crate::storage::surreal::resource_authority::{RoleAuthorityAuthInput, ResourceAuthorityError};
        if bootstrap.surreal.resource_access_lifecycle() != self.storage.resource_access_lifecycle() {
            return Err(ModelLaneError::AuthorityDenied("Owner action storage association differs".into()));
        }
        self.surreal_write_scope("explicit workspace Owner action")?;
        if self.access.exact_read_scope() != Some(command.claimed_scope()) {
            return Err(ModelLaneError::AuthorityDenied("Owner action scope differs from configured store".into()));
        }
        let channel = authorization.channel_binding_hash.clone()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ModelLaneError::AuthorityDenied("Owner action requires its authenticated channel".into()))?;
        let credentials = RoleAuthorityAuthInput::new(authorization.session_token.clone(), channel);
        let map_error = |error| match error {
            ResourceAuthorityError::Storage(error) => ModelLaneError::Surreal(error),
            ResourceAuthorityError::Denied { .. } => ModelLaneError::AuthorityDenied("workspace Owner action denied".into()),
            ResourceAuthorityError::InvalidInput(message) => ModelLaneError::InvalidInput(message.into()),
            error @ ResourceAuthorityError::Entropy(_) => ModelLaneError::Surreal(error.into()),
        };
        let permit = bootstrap.surreal.capture_workspace_owner_action(
            bootstrap, credentials, authorization, command).await.map_err(map_error)?;
        self.storage.execute_workspace_owner_action(permit).await.map_err(map_error)
    }

    async fn execute_role_consumption(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authorization: crate::storage::surreal::resource_authority::AuthorizationRequest,
        command: RoleConsumptionCommand,
    ) -> ModelLaneResult<RoleConsumptionResult> {
        use crate::storage::surreal::resource_authority::{RoleAuthorityAuthInput, ResourceAuthorityError};
        if bootstrap.surreal.resource_access_lifecycle() != self.storage.resource_access_lifecycle() {
            return Err(ModelLaneError::AuthorityDenied("role consumption storage association differs".into()));
        }
        let current_scope = self.access.exact_read_scope().ok_or_else(||
            ModelLaneError::AuthorityDenied("role consumption requires complete configured scope".into()))?;
        let channel = authorization.channel_binding_hash.clone()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ModelLaneError::AuthorityDenied("role consumption requires its authenticated channel".into()))?;
        let credentials = RoleAuthorityAuthInput::new(authorization.session_token.clone(), channel);
        let map_error = |error| match error {
            ResourceAuthorityError::Storage(error) => ModelLaneError::Surreal(error),
            ResourceAuthorityError::Denied { .. } => ModelLaneError::AuthorityDenied("role consumption denied".into()),
            ResourceAuthorityError::InvalidInput(message) => ModelLaneError::InvalidInput(message.into()),
            error @ ResourceAuthorityError::Entropy(_) => ModelLaneError::Surreal(error.into()),
        };
        let permit = bootstrap.surreal.capture_role_authority_consumption(
            bootstrap, credentials, authorization, command).await.map_err(map_error)?;
        if permit.current_scope() != current_scope {
            return Err(ModelLaneError::AuthorityDenied("role consumer differs from configured store".into()));
        }
        self.provider().await?;
        self.storage.execute_role_consumption(permit, self.clone()).await
    }

    pub(crate) async fn complete_routing_authority_atomic(
        &self,
        permit: crate::storage::surreal::resource_authority::RoleAuthorityConsumptionPermit,
        execution_id: String,
        stage_id: String,
        message_id: String,
    ) -> ModelLaneResult<super::routing_execution::ModelLaneRoutingExecutionState> {
        if !permit.matches_routing_stage(&execution_id, &stage_id, &message_id)
            || self.access.exact_read_scope() != Some(permit.current_scope())
        {
            return Err(ModelLaneError::AuthorityDenied("routing acknowledgement differs from its captured command or consumer".into()));
        }
        self.surreal_write_scope("current routing authority completion")?;
        self.provider().await?;
        let result = self.storage.execute_role_consumption(permit, self.clone()).await?;
        match result {
            RoleConsumptionResult::RoutingStageAcknowledgement(execution)
                if execution.execution_id == execution_id => Ok(execution),
            _ => Err(ModelLaneError::IntegrityViolation("routing acknowledgement returned a different execution or command result".into())),
        }
    }

    pub(crate) async fn read_routing_authority_capture_inputs_in_transaction(
        &self,
        provider: &SurrealModelLaneStore,
        transaction: &crate::storage::surreal::SurrealTransactionContext<'_>,
        seal: &crate::storage::surreal::resource_authority::RoutingAuthorityCaptureReadSeal<'_>,
        execution_id: &str,
        stage_id: &str,
        response_message_id: &str,
    ) -> ModelLaneResult<RoutingAuthorityCaptureInputs> {
        if !seal.matches_transaction(transaction) || self.access.exact_read_scope() != Some(seal.current_scope()) {
            return Err(ModelLaneError::AuthorityDenied("routing capture transaction or authenticated consumer differs".into()));
        }
        let scope = self.surreal_write_scope("authenticated routing authority capture")?;
        let row = provider.routing_execution_snapshot_in_transaction(transaction, execution_id, &scope).await?
            .ok_or_else(|| ModelLaneError::NotFound("canonical routing capture execution".into()))?;
        let attempts = provider.routing_attempts_for_execution_in_transaction(transaction, execution_id, &scope).await?;
        let outbox = provider.routing_outbox_for_execution_in_transaction(transaction, execution_id, &scope).await?;
        let execution = routing_execution_from_surreal(row, attempts, &outbox)?;
        let sources = crate::storage::surreal::resource_authority::current_routing_original_sources()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        let selected = sources.with_execution_origin(execution.run_id.clone(),
            execution.selecting_decision_id.clone(), execution.initial_input_ref.clone())?;
        crate::storage::surreal::resource_authority::with_routing_original_sources(selected, async {

        let run = provider.get_in_transaction(transaction, SurrealRecordKind::Run, &execution.run_id, &scope).await?
            .ok_or_else(|| ModelLaneError::NotFound("canonical routing capture run".into()))?;
        provider.validate_event_link_in_transaction(transaction, SurrealRecordKind::Run, &run, &scope).await?;
        let run = surreal_run_record(run)?;
        if run.run_id != execution.run_id || run.trace_id != execution.trace_id
            || run.coordinator_session_id != execution.coordinator_session_id
            || run.owner_session != execution.owner_session
            || run.work_packet_id.as_deref() != Some(execution.work_packet_id.as_str())
            || run.micro_task_id != execution.micro_task_id
            || run.task_board_id.as_deref() != Some(execution.task_board_id.as_str())
        {
            return Err(ModelLaneError::AuthorityDenied("canonical routing capture run differs from its execution".into()));
        }
        let stage = execution.stages.get(stage_id)
            .ok_or_else(|| ModelLaneError::NotFound("canonical routing capture stage".into()))?;
        if stage.state != super::routing_execution::ModelLaneRoutingStageStateKind::AwaitingAuthority {
            return Err(ModelLaneError::AuthorityDenied("routing capture stage is not awaiting authority".into()));
        }
        let request_id = stage.authority_request_message_ref.as_deref()
            .ok_or_else(|| ModelLaneError::AuthorityDenied("routing capture stage has no causal request".into()))?;
        if request_id == response_message_id {
            return Err(ModelLaneError::AuthorityDenied("routing response cannot alias its causal request".into()));
        }
        let request = provider.get_in_transaction(transaction, SurrealRecordKind::Message, request_id, &scope).await?
            .ok_or_else(|| ModelLaneError::NotFound("canonical routing authority request".into()))?;
        provider.validate_event_link_in_transaction(transaction, SurrealRecordKind::Message, &request, &scope).await?;
        let request = surreal_message_record(request)?;
        let response = provider.get_in_transaction(transaction, SurrealRecordKind::Message, response_message_id, &scope).await?
            .ok_or_else(|| ModelLaneError::NotFound("canonical routing authority response".into()))?;
        provider.validate_event_link_in_transaction(transaction, SurrealRecordKind::Message, &response, &scope).await?;
        let response = surreal_message_record(response)?;
        if request.run_id != execution.run_id || request.trace_id != execution.trace_id
            || response.run_id != execution.run_id || response.trace_id != execution.trace_id
            || response.coordinator_session_id != execution.coordinator_session_id
            || response.owner_session != execution.owner_session
            || response.work_packet_id.as_deref() != Some(execution.work_packet_id.as_str())
            || response.micro_task_id != execution.micro_task_id
            || response.task_board_id.as_deref() != Some(execution.task_board_id.as_str())
            || stage.lane_id.as_deref() != Some(response.from_lane_id.as_str())
            || response.routing.as_ref().and_then(|routing| routing.ack_for.as_deref()) != Some(request_id)
        {
            return Err(ModelLaneError::AuthorityDenied("canonical routing response differs from its causal stage or run".into()));
        }
        let mut artifacts = provider.find_by_term_in_transaction(transaction, SurrealRecordKind::ContextArtifact,
            &format!("artifact_ref={}", response.payload_ref), &scope).await?;
        if artifacts.len() != 1 {
            return Err(ModelLaneError::IntegrityViolation("routing capture artifact must resolve exactly once".into()));
        }
        let artifact = artifacts.pop().expect("one canonical routing capture artifact");
        provider.validate_event_link_in_transaction(transaction, SurrealRecordKind::ContextArtifact, &artifact, &scope).await?;
        let artifact = surreal_context_bundle_artifact_record(artifact)?;
        validate_context_bundle_artifact_binding(&artifact.inner)?;
        if artifact.run_id != execution.run_id || artifact.trace_id != execution.trace_id
            || artifact.artifact_ref != response.payload_ref
            || artifact.artifact_sha256 != response.payload_sha256 || artifact.content_hash != response.payload_sha256
        {
            return Err(ModelLaneError::IntegrityViolation("routing capture artifact differs from its canonical response".into()));
        }
        Ok(RoutingAuthorityCaptureInputs { execution, run, stage_id: stage_id.to_owned(), request, response, artifact })
        }).await
    }

    pub(crate) async fn complete_routing_authority_in_transaction(
        &self,
        transaction: &crate::storage::surreal::SurrealTransactionContext<'_>,
        seal: &crate::storage::surreal::resource_authority::CurrentConsumerSeal<'_>,
        prior: &crate::storage::surreal::TxCheckedRoleEvidence<'_>,
        acknowledgement: &crate::storage::surreal::TxCheckedRoleEvidence<'_>,
    ) -> ModelLaneResult<RoutingAuthorityCommitReadback> {
        use handshake_role_authority::domain::{Purpose, Role};
        let RoleConsumptionCommand::AcknowledgeRoutingStage {
            selector, execution_id, stage_id, message_id, acknowledgement: intent, ..
        } = seal.command() else {
            return Err(ModelLaneError::AuthorityDenied("routing completion requires its captured acknowledgement".into()));
        };
        if !seal.matches_transaction(transaction)
            || self.access.exact_read_scope() != Some(seal.current_scope())
            || prior.consumer_scope() != seal.current_scope()
            || acknowledgement.consumer_scope() != seal.current_scope()
            || intent.claimed_scope() != seal.current_scope()
        {
            return Err(ModelLaneError::AuthorityDenied("routing acknowledgement transaction or current consumer differs".into()));
        }
        prior.require_matches(transaction, seal.operation_id(), selector)?;
        acknowledgement.require_stage_ack(transaction, seal.operation_id(), selector, intent)?;
        let scope = self.surreal_write_scope("protected routing authority completion")?;
        let provider = self.promotion_provider(Some(transaction)).await?;
        let execution = self.routing_execution_snapshot_with_transaction(execution_id, Some(transaction)).await?
            .ok_or_else(|| ModelLaneError::NotFound("canonical routing execution".into()))?;
        let sources = crate::storage::surreal::resource_authority::current_routing_original_sources()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        let selected = sources.with_execution_origin(execution.run_id.clone(),
            execution.selecting_decision_id.clone(), execution.initial_input_ref.clone())?;
        crate::storage::surreal::resource_authority::with_routing_original_sources(selected, async {

        let stored_message = provider.get_in_transaction(transaction, SurrealRecordKind::Message, message_id, &scope).await?
            .ok_or_else(|| ModelLaneError::NotFound("canonical routing authority message".into()))?;
        provider.validate_event_link_in_transaction(transaction, SurrealRecordKind::Message, &stored_message, &scope).await?;
        let message = surreal_message_record(stored_message)?;
        self.validate_surreal_stored_crdt_binding_with_transaction(&message, &scope, Some(transaction)).await?;
        let mut artifacts = provider.find_by_term_in_transaction(transaction, SurrealRecordKind::ContextArtifact,
            &format!("artifact_ref={}", message.payload_ref), &scope).await?;
        if artifacts.len() != 1 {
            return Err(ModelLaneError::IntegrityViolation("routing authority artifact must resolve exactly once".into()));
        }
        let artifact = artifacts.pop().expect("one canonical routing authority artifact");
        provider.validate_event_link_in_transaction(transaction, SurrealRecordKind::ContextArtifact, &artifact, &scope).await?;
        let artifact = surreal_context_bundle_artifact_record(artifact)?;
        let body = &acknowledgement.receipt().body;
        let Purpose::StageAcknowledgement(stage_ack) = &body.purpose else {
            return Err(ModelLaneError::AuthorityDenied("routing authority evidence is not a stage acknowledgement".into()));
        };
        let stage = execution.stages.get(stage_id)
            .ok_or_else(|| ModelLaneError::NotFound("canonical routing authority stage".into()))?;
        let role_matches = match message.authority {
            ModelLaneAuthority::OperatorDecision => body.role == Role::Operator,
            ModelLaneAuthority::ValidatorVerdict => body.role == Role::Validator,
            _ => false,
        };
        if !role_matches || stage_ack.execution_id != *execution_id || stage_ack.stage_id != *stage_id
            || stage_ack.lane_id != message.from_lane_id
            || stage.authority_request_message_ref.as_deref() != Some(stage_ack.authority_request_message_ref.as_str())
            || stage.authority_ref.as_deref() != Some(stage_ack.prior_receipt_ref.as_str())
            || body.run.run_id != execution.run_id || body.run.trace_id != execution.trace_id
            || body.run.coordinator_session_id != execution.coordinator_session_id
            || body.run.owner_session != execution.owner_session
            || body.run.work_packet_id != execution.work_packet_id
            || execution.micro_task_id.as_deref() != Some(body.run.micro_task_id.as_str())
            || body.run.task_board_id != execution.task_board_id
            || body.expected.aggregate_id != prior.receipt().body.expected.aggregate_id
            || body.expected.schema_id != prior.receipt().body.expected.schema_id
            || body.expected.base_ref != prior.receipt().body.expected.base_ref
            || body.expected.base_vector_ref != prior.receipt().body.expected.base_vector_ref
            || body.subject.artifact_ref != artifact.artifact_ref
            || body.subject.manifest_ref != artifact.artifact_manifest_ref
            || body.subject.sha256.to_hex() != artifact.artifact_sha256
            || artifact.payload_json.get("artifact_version").and_then(Value::as_str)
                .filter(|version| !version.is_empty()) != Some(body.subject.version.as_str())
        {
            return Err(ModelLaneError::AuthorityDenied("routing acknowledgement evidence differs from its canonical stage, run or subject".into()));
        }
        seal.require_routing_execution_fence(&execution, stage_id, message_id)?;
        let projection = super::routing_execution::ModelLaneRoutingExecutionStore::project_authority_completion(
            &execution, stage_id, message_id, &message, &artifact)?;
        let (_, _, _, committed) = seal.with_routing_ack(prior, acknowledgement,
            &projection.claim, projection.expected_revision, message_id,
            &execution.event_ledger_event_id, &stage.event_ledger_event_id,
            self.commit_routing_atomic_with_transaction(
                projection.expected_revision, Some(&projection.claim), projection.next_execution,
                projection.changed_attempt, "acked", None, None, projection.events, Some(transaction))).await?;
        let attempts = provider.routing_attempts_for_execution_in_transaction(transaction, execution_id, &scope).await?;
        let outbox = provider.routing_outbox_for_execution_in_transaction(transaction, execution_id, &scope).await?;
        Ok(RoutingAuthorityCommitReadback {
            operation_id: seal.operation_id(), current_scope: seal.current_scope().clone(),
            scope, execution: committed, attempts, outbox,
        })
        }).await
    }

    pub(crate) async fn readback_routing_authority_commit(
        &self,
        publication: &crate::storage::surreal::resource_authority::RolePublicationGuard<'_>,
        expected: &RoutingAuthorityCommitReadback,
    ) -> ModelLaneResult<super::routing_execution::ModelLaneRoutingExecutionState> {
        if publication.operation_id() != expected.operation_id
            || publication.current_scope() != &expected.current_scope
            || self.access.exact_read_scope() != Some(&expected.current_scope)
        {
            return Err(ModelLaneError::AuthorityDenied("routing readback differs from its protected current consumer".into()));
        }
        let provider = self.provider.get().ok_or_else(|| ModelLaneError::IntegrityViolation(
            "routing readback requires its initialized configured provider".into()))?;
        let (execution, attempts, outbox) = provider.readback_routing_commit(
            publication, expected.operation_id, &expected.scope, &expected.execution,
            &expected.attempts, &expected.outbox).await?;
        routing_execution_from_surreal(execution, attempts, &outbox)
    }

    pub(crate) async fn record_authenticated_creation(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authorization: crate::storage::surreal::resource_authority::AuthorizationRequest,
        records: (
            NewModelLaneRun,
            NewModelLane,
            NewModelLaneContextBundleArtifactBinding,
            Vec<NewModelLaneMessage>,
        ),
    ) -> ModelLaneResult<(
        ModelLaneRunRecord,
        ModelLaneRecord,
        ModelLaneContextBundleArtifactBindingRecord,
        Vec<ModelLaneMessageRecord>,
    )> {
        use crate::storage::surreal::resource_authority::{
            RecordUserScope, ResourceAction, ResourceAuthorityError, ResourceKind,
        };
        let denied = || ModelLaneError::AuthorityDenied("authenticated ModelLane creation denied".into());
        if bootstrap.surreal.resource_access_lifecycle() != self.storage.resource_access_lifecycle() {
            return Err(denied());
        }
        let scope = self.surreal_write_scope("authenticated ModelLane creation").map_err(|error| match error {
            ModelLaneError::ScopeDenied(ScopeDenied::LifecycleAuthorityUnavailable) =>
                ModelLaneError::Surreal(SurrealStorageError::ResourceAuthorityUnavailable),
            ModelLaneError::ScopeDenied(_) | ModelLaneError::AuthorityDenied(_) => denied(),
            error => error,
        })?;
        if authorization.resource_kind != ResourceKind::Workspace
            || authorization.capability_id != "fs.write"
            || authorization.action != ResourceAction::Create
            || authorization.external_resource_id != scope.workspace_id
            || authorization.session_token.trim().is_empty()
            || authorization.channel_binding_hash.as_deref().map_or(true, |hash| hash.trim().is_empty())
        {
            return Err(denied());
        }

        let (run, lane, artifact, messages) = records;
        validate_run(&run)?;
        validate_lane(&lane)?;
        validate_prepared_launch_pair(&run, &lane)?;
        let lane_locus = validate_locus(lane.locus_binding.as_ref(), "lane")?;
        require_equal("lane coordinator", &lane_locus.coordinator_session_id, "run coordinator", &run.coordinator_session_id)?;
        validate_context_bundle_artifact_binding(&artifact)?;
        for (field, actual, expected) in [
            ("artifact.run_id", artifact.run_id.as_str(), run.run_id.as_str()),
            ("artifact.trace_id", artifact.trace_id.as_str(), run.trace_id.as_str()),
            ("artifact.event_ledger_stream_id", artifact.event_ledger_stream_id.as_str(), run.event_ledger_stream_id.as_str()),
            ("artifact.owner_session", artifact.owner_session.as_str(), run.owner_session.as_str()),
            ("artifact.work_packet_id", artifact.work_packet_id.as_str(), run.work_packet_id.as_deref().unwrap_or("")),
            ("artifact.micro_task_id", artifact.micro_task_id.as_str(), run.micro_task_id.as_deref().unwrap_or("")),
            ("artifact.task_board_id", artifact.task_board_id.as_str(), run.task_board_id.as_deref().unwrap_or("")),
        ] {
            require_equal(field, actual, "creation run", expected)?;
        }
        let mut message_ids = BTreeSet::new();
        let mut message_keys = BTreeSet::new();
        for message in &messages {
            validate_message(message)?;
            if !message_ids.insert(message.message_id.clone()) {
                return Err(ModelLaneError::InvalidInput("creation messages contain duplicate message IDs".into()));
            }
            if !message_keys.insert(message.idempotency_key.clone()) {
                return Err(ModelLaneError::InvalidInput("creation messages contain duplicate idempotency keys".into()));
            }
            let locus = validate_locus(message.locus_binding.as_ref(), "message")?;
            require_equal("message locus session", &locus.session_id, "source lane session", &lane.session_id)?;
            require_equal("message locus model session", &locus.model_session_id, "source lane model session", &lane.model_session_id)?;
            for (field, actual, expected) in [
                ("message.run_id", message.run_id.as_str(), run.run_id.as_str()),
                ("message.trace_id", message.trace_id.as_str(), run.trace_id.as_str()),
                ("message.from_lane_id", message.from_lane_id.as_str(), lane.lane_id.as_str()),
                ("message.event_ledger_stream_id", message.event_ledger_stream_id.as_str(), run.event_ledger_stream_id.as_str()),
                ("message.coordinator_session_id", message.coordinator_session_id.as_str(), run.coordinator_session_id.as_str()),
                ("message.owner_session", message.owner_session.as_str(), run.owner_session.as_str()),
                ("message.work_packet_id", message.work_packet_id.as_deref().unwrap_or(""), run.work_packet_id.as_deref().unwrap_or("")),
                ("message.micro_task_id", message.micro_task_id.as_deref().unwrap_or(""), run.micro_task_id.as_deref().unwrap_or("")),
                ("message.task_board_id", message.task_board_id.as_deref().unwrap_or(""), run.task_board_id.as_deref().unwrap_or("")),
                ("message.payload_ref", message.payload_ref.as_str(), artifact.artifact_ref.as_str()),
                ("message.payload_sha256", message.payload_sha256.as_str(), artifact.artifact_sha256.as_str()),
            ] {
                require_equal(field, actual, "creation batch", expected)?;
            }
            if let ModelLaneTarget::Lane(target) = &message.to_lane {
                if !run.lane_ids.contains(target) {
                    return Err(ModelLaneError::InvalidInput("creation message target is outside its run".into()));
                }
            }
        }

        let session_token = authorization.session_token.clone();
        let channel_binding_hash = authorization.channel_binding_hash.clone();
        let decision = bootstrap.surreal.authorize_protected_resource(authorization).await
            .map_err(|error| match error {
                ResourceAuthorityError::Storage(error) => ModelLaneError::Surreal(error),
                ResourceAuthorityError::Denied { .. } | ResourceAuthorityError::InvalidInput(_) => denied(),
                error @ ResourceAuthorityError::Entropy(_) => ModelLaneError::Surreal(error.into()),
            })?;
        if !bootstrap.capability_registry.profile_can(&decision.capability_profile_id, "fs.write")
            .map_err(|_| denied())?
            || decision.account_id != scope.owner_account_id
            || decision.principal_id != scope.actor_principal_id
            || decision.session_id != scope.authenticated_session_id
            || decision.access_space_id != scope.access_space_id
            || decision.resource_id.is_empty()
            || decision.grant_id.is_empty()
        {
            return Err(denied());
        }
        let original = RecordUserScope {
            grant_id: Some(decision.grant_id),
            workspace_id: Some(scope.workspace_id.clone()),
            session_token,
            channel_binding_hash,
            resource_id: decision.resource_id,
            session_id: decision.session_id,
            capability_id: "fs.write".into(),
            action: ResourceAction::Create,
        };
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: ResourceKind::Workspace,
            external_id: scope.workspace_id,
        };
        let creation = async move {
            let run = self.record_run(run).await?;
            let lane = self.record_lane(lane).await?;
            let artifact = self.record_context_bundle_artifact_binding(artifact).await?;
            let mut stored_messages = Vec::with_capacity(messages.len());
            for message in messages {
                stored_messages.push(self.record_message(message).await?);
            }
            Ok((run, lane, artifact, stored_messages))
        };
        crate::storage::surreal::with_model_lane_subject(
            subject,
            self.storage.with_record_user_scope(original, creation),
        ).await
    }

    pub async fn record_run(&self, input: NewModelLaneRun) -> ModelLaneResult<ModelLaneRunRecord> {
        if !matches!(crate::storage::surreal::current_record_user_scope().map(|scope| scope.action),
            Some(crate::storage::surreal::resource_authority::ResourceAction::Create)) {
            return Err(ModelLaneError::AuthorityDenied("ModelLane source creation requires its original authenticated Create operation".into()));
        }
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::RunCreate,
            self.record_run_authorized(input),
        ).await
    }

    async fn record_run_authorized(&self, input: NewModelLaneRun) -> ModelLaneResult<ModelLaneRunRecord> {
        validate_run(&input)?;
        let scope = self.surreal_write_scope("ModelLaneRun write")?;
        let event_payload_json =
            scoped_surreal_event_payload("hsk.model_lane_run@1", &input, &scope)?;
        let stored = self
            .provider()
            .await?
            .put_immutable(
                SurrealRecordKind::Run,
                &input.run_id,
                &input.run_id,
                &input.idempotency_key,
                serde_json::to_string(&input)?,
                run_search_terms(&input),
                event_payload_json,
                &scope,
            )
            .await?;
        surreal_run_record(stored)
    }

    async fn record_or_extend_run_surreal(
        &self,
        input: NewModelLaneRun,
        lane: &NewModelLane,
    ) -> ModelLaneResult<ModelLaneRunRecord> {
        let original = crate::storage::surreal::current_record_user_scope()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        if original.action != crate::storage::surreal::resource_authority::ResourceAction::Create
            || original.capability_id != "fs.write" {
            return Err(ModelLaneError::AuthorityDenied("runtime run attachment requires original Create".into()));
        }
        if let Some(sources) = crate::storage::surreal::resource_authority::current_routing_original_sources() {
            if sources.run_id() == input.run_id && self.provider().await?.run_attachment_is_guarded(&sources) {
                return self.record_or_extend_run_source(input, lane).await;
            }
        }
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::RunCreate,
            self.record_or_extend_run_source(input, lane)).await
    }

    async fn record_or_extend_run_source(
        &self, input: NewModelLaneRun, lane: &NewModelLane,
    ) -> ModelLaneResult<ModelLaneRunRecord> {
        let scope = self.surreal_write_scope("ModelLaneRun lane attachment")?;
        let provider = self.provider().await?;
        let Some(existing) = provider
            .get(SurrealRecordKind::Run, &input.run_id, &scope)
            .await?
        else {
            return self.record_run(input).await;
        };
        let existing_version = existing.event_stream_version;
        let existing = surreal_run_record(existing)?;
        let input_run_record_json = serde_json::to_string(&input)?;
        let Some(merged) = merge_run_for_lane(&existing, input, lane)? else {
            return Ok(existing);
        };
        let mut extension_payload: Value = serde_json::from_str(
            &scoped_surreal_event_payload("hsk.model_lane_run_extension@1", &merged, &scope)?)?;
        extension_payload["run_attachment_lane"] = serde_json::to_value(lane)?;
        extension_payload["run_attachment_run"] = serde_json::from_str(&input_run_record_json)?;
        extension_payload["predecessor_event_stream_version"] = Value::from(existing_version);
        let event_payload_json = serde_json::to_string(&extension_payload)?;
        let sources = crate::storage::surreal::resource_authority::current_routing_original_sources()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        if sources.run_id() != merged.run_id || !provider.run_attachment_is_guarded(&sources) {
            return Err(ModelLaneError::AuthorityDenied("run extension requires independent Update and owned attachment controller".into()));
        }
        let stored = provider
            .replace_run_for_attachment(
                &merged.run_id, &lane.lane_id, serde_json::to_string(&existing.inner)?,
                existing_version, serde_json::to_string(&merged)?, input_run_record_json, serde_json::to_string(lane)?,
                run_search_terms(&merged), event_payload_json, &scope,
            )
            .await?
            .ok_or_else(|| {
                ModelLaneError::AuthorityDenied(
                    "ModelLaneRun authority disappeared during lane attachment".into(),
                )
            })?;
        surreal_run_record(stored)
    }

    pub async fn record_lane(&self, input: NewModelLane) -> ModelLaneResult<ModelLaneRecord> {
        self.record_lane_of_launch(input, false).await
    }

    async fn record_lane_of_launch(
        &self,
        input: NewModelLane,
        restarts_lane: bool,
    ) -> ModelLaneResult<ModelLaneRecord> {
        use crate::storage::surreal::{ContextCoordinationPurpose, resource_authority::ResourceAction};
        let purpose = match crate::storage::surreal::current_record_user_scope().map(|scope| scope.action) {
            Some(ResourceAction::Create) => ContextCoordinationPurpose::LaneCreate,
            _ => return Err(ModelLaneError::AuthorityDenied("ModelLane initial write requires its original Create authority".into())),
        };
        crate::storage::surreal::with_model_lane_operation(purpose, self.record_lane_authorized(input, restarts_lane)).await
    }

    async fn record_lane_authorized(
        &self,
        input: NewModelLane,
        restarts_lane: bool,
    ) -> ModelLaneResult<ModelLaneRecord> {
        validate_lane(&input)?;
        let cloud_check = is_cloud_lane(&input).then(|| cloud_launch_check_from_lane(&input));
        if let Some(check) = cloud_check {
            require_exact_cloud_launch_scope(&self.access)?;
            if let Err(error) = self.ensure_cloud_launch_authority_surreal(&check).await {
                return self
                    .deny_cloud_launch(
                        check,
                        &format!("final cloud lane insertion fence denied: {error}"),
                    )
                    .await;
            }
        }
        let scope = self.surreal_write_scope("ModelLane write")?;
        let provider = self.provider().await?;
        if let Some(existing) = provider
            .get(SurrealRecordKind::Lane, &input.lane_id, &scope)
            .await?
        {
            let expected_version = existing.event_stream_version;
            let original: SurrealStoredModelLane = serde_json::from_str(&existing.record_json)?;
            let restarts = input.restart_generation != original.inner.restart_generation;
            if (original.inner.model_id != input.model_id
                && !(restarts && lane_restart_keeps_model(&original.inner, &input)))
                || original
                    .model_stable_anchor
                    .as_ref()
                    .zip(self.original_lane_anchor(&input).as_ref())
                    .is_some_and(|(original, current)| original != current)
            {
                return Err(ModelLaneError::IdempotencyConflict(
                    "ModelLane original model or catalog anchor drift".into(),
                ));
            }
            let stored_input = SurrealStoredModelLane {
                inner: input.clone(),
                model_stable_anchor: original.model_stable_anchor,
            };
            let existing = surreal_lane_record(existing)?;
            if existing.inner == input {
                return Ok(existing);
            }
            validate_lane_restart(&existing, &input)?;
            let event_payload_json =
                scoped_surreal_event_payload("hsk.model_lane@1", &stored_input, &scope)?;
            return self.replace_lane_generation(
                stored_input, expected_version, event_payload_json, format!("evt-model-lane-{}", Uuid::now_v7()), scope,
            ).await;
        }
        if restarts_lane {
            return Err(ModelLaneError::launch_records_hidden());
        }
        if is_cloud_lane(&input) {
            // HBR-PRIV-006: revocation finds covered lanes only in model_lane_cloud_authority.
            // This is the single writer of the revocable binding (the launch paths reach it via
            // record_lane), before the live lane row. First insert only: a restart keeps the
            // generation-0 binding, and an immutable re-put of a changed body conflicts.
            self.record_cloud_lane_surreal(input.clone()).await?;
        }
        let stored_input = SurrealStoredModelLane {
            model_stable_anchor: self.original_lane_anchor(&input),
            inner: input.clone(),
        };
        let event_idempotency_key = lane_event_idempotency_key(&input);
        let event_payload_json =
            scoped_surreal_event_payload("hsk.model_lane@1", &stored_input, &scope)?;
        let stored = provider
            .put_immutable(
                SurrealRecordKind::Lane,
                &input.lane_id,
                &input.run_id,
                &event_idempotency_key,
                serde_json::to_string(&stored_input)?,
                lane_search_terms(&input),
                event_payload_json,
                &scope,
            )
            .await?;
        surreal_lane_record(stored)
    }

    pub async fn record_message(
        &self,
        input: NewModelLaneMessage,
    ) -> ModelLaneResult<ModelLaneMessageRecord> {
        if !matches!(crate::storage::surreal::current_record_user_scope().map(|scope| scope.action),
            Some(crate::storage::surreal::resource_authority::ResourceAction::Create)) {
            return Err(ModelLaneError::AuthorityDenied("ModelLane source creation requires its original authenticated Create operation".into()));
        }
        if model_lane_message_has_crdt_authority(&input) {
            let scope = self.surreal_write_scope("ModelLaneMessage CRDT admission")?;
            let store = self.clone();
            return self.provider().await?.with_crdt_covering_transaction(
                crate::storage::surreal::ContextCoordinationPurpose::GuardedMessage,
                scope,
                move || async move { store.record_message_authorized(input).await },
            ).await;
        }
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::GuardedMessage,
            self.record_message_authorized(input),
        ).await
    }

    async fn record_message_authorized(
        &self,
        input: NewModelLaneMessage,
    ) -> ModelLaneResult<ModelLaneMessageRecord> {
        validate_message(&input)?;
        let scope = self.surreal_write_scope("ModelLaneMessage write")?;
        let provider = self.provider().await?;
        let idempotency_term = format!("idempotency_key={}", input.idempotency_key);
        let existing = provider
            .find_by_term(SurrealRecordKind::Message, &idempotency_term, &scope)
            .await?;
        if existing.len() > 1 {
            return Err(ModelLaneError::IntegrityViolation(format!(
                "ModelLaneMessage idempotency_key {} resolves to multiple scoped records",
                input.idempotency_key
            )));
        }
        if let Some(existing) = existing.into_iter().next() {
            let existing =
                validate_surreal_message_retry(surreal_message_record(existing)?, &input)?;
            self.validate_surreal_stored_message_authority(&existing, &scope)
                .await?;
            return Ok(existing);
        }
        #[allow(unused_mut)]
        let mut authority = self
            .validate_surreal_message_authority(&input, &scope)
            .await?;
        #[cfg(feature = "test-utils")]
        let tamper = crate::storage::surreal::message_admission_tamper(&input.message_id);
        #[cfg(feature = "test-utils")]
        if let Some(binding) = authority.crdt_binding.as_mut() {
            use crate::storage::surreal::MessageAdmissionTamper as Tamper;
            match tamper {
                Some(Tamper::AdmittedAtPlusOneMs) => binding.lease_admitted_at_utc += chrono::Duration::milliseconds(1),
                Some(Tamper::BindingLane) => binding.lane_id = format!("{}-foreign", binding.lane_id),
                Some(Tamper::BindingRun) => binding.run_id = format!("{}-foreign", binding.run_id),
                _ => {}
            }
        }
        let message_write = surreal_message_write(&input, authority.crdt_binding, &scope)?;
        let put = provider.put_message_immutable_guarded(message_write, None, authority.guard, &scope);
        #[cfg(feature = "test-utils")]
        let put_result = if tamper == Some(crate::storage::surreal::MessageAdmissionTamper::WrongPurpose) {
            crate::storage::surreal::with_model_lane_operation(
                crate::storage::surreal::ContextCoordinationPurpose::ArtifactBinding, put).await
        } else { put.await };
        #[cfg(not(feature = "test-utils"))]
        let put_result = put.await;
        let (stored, payload_binding) = match put_result {
            Ok(written) => written,
            // Same idempotency key raced to commit: the engine aborts the loser with a
            // retryable commit conflict and writes nothing. The idempotency key path is the
            // answer, not a retry: re-read the key once; exactly one committed row whose input
            // matches is the idempotent replay (validate_surreal_message_retry), anything else
            // surfaces the original conflict unchanged.
            Err(error) if crate::storage::surreal::retry::message_marks_transaction_conflict(&error.to_string()) => {
                let mut committed = provider
                    .find_by_term(SurrealRecordKind::Message, &idempotency_term, &scope)
                    .await?;
                if committed.len() != 1 {
                    return Err(error.into());
                }
                let existing = validate_surreal_message_retry(
                    surreal_message_record(committed.remove(0))?,
                    &input,
                )?;
                self.validate_surreal_stored_message_authority(&existing, &scope)
                    .await?;
                return Ok(existing);
            }
            Err(error) => return Err(error.into()),
        };
        if payload_binding.is_some() {
            return Err(ModelLaneError::IntegrityViolation(
                "single ModelLaneMessage write returned an unexpected payload binding".into(),
            ));
        }
        let stored = surreal_message_record(stored)?;
        self.validate_surreal_stored_message_authority(&stored, &scope)
            .await?;
        Ok(stored)
    }

    async fn validate_surreal_message_authority(
        &self,
        input: &NewModelLaneMessage,
        scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<SurrealResolvedMessageAuthority> {
        let provider = self.provider().await?;
        let source_lane_row = provider
            .get(SurrealRecordKind::Lane, &input.from_lane_id, scope)
            .await?
            .ok_or_else(|| {
                ModelLaneError::AuthorityDenied("ModelLaneMessage source lane unavailable".into())
            })?;
        let source_lane_record_json = source_lane_row.record_json.clone();
        let source_lane = surreal_lane_record(source_lane_row)?;
        require_equal(
            "message.run_id",
            &input.run_id,
            "source_lane.run_id",
            &source_lane.run_id,
        )?;
        ensure_message_lane_is_live(&source_lane, "source")?;
        let source_run = provider
            .get(SurrealRecordKind::Run, &input.run_id, scope)
            .await?
            .ok_or_else(|| {
                ModelLaneError::AuthorityDenied("ModelLaneMessage source run unavailable".into())
            })?;
        let source_run = surreal_run_record(source_run)?;
        require_equal(
            "message.event_ledger_stream_id",
            &input.event_ledger_stream_id,
            "source_lane.event_ledger_stream_id",
            &source_lane.event_ledger_stream_id,
        )?;
        require_equal(
            "message.event_ledger_stream_id",
            &input.event_ledger_stream_id,
            "source_run.event_ledger_stream_id",
            &source_run.event_ledger_stream_id,
        )?;
        if let ModelLaneTarget::Lane(target_lane_id) = &input.to_lane {
            let target_lane = provider
                .get(SurrealRecordKind::Lane, target_lane_id, scope)
                .await?
                .ok_or_else(|| {
                    ModelLaneError::AuthorityDenied(
                        "ModelLaneMessage target lane unavailable".into(),
                    )
                })?;
            let target_lane = surreal_lane_record(target_lane)?;
            require_equal(
                "message.run_id",
                &input.run_id,
                "target_lane.run_id",
                &target_lane.run_id,
            )?;
            ensure_message_lane_is_live(&target_lane, "target")?;
            require_equal(
                "message.event_ledger_stream_id",
                &input.event_ledger_stream_id,
                "target_lane.event_ledger_stream_id",
                &target_lane.event_ledger_stream_id,
            )?;
        }
        if is_cloud_lane_record(&source_lane)
            && matches!(
                input.authority,
                ModelLaneAuthority::OperatorDecision | ModelLaneAuthority::ValidatorVerdict
            )
        {
            return Err(ModelLaneError::InvalidInput(
                "Cloud ModelLaneMessage authority must remain advisory or promotion_candidate until an approved PromotionGate writes promoted authority"
                    .into(),
            ));
        }
        let promotion = if input.authority == ModelLaneAuthority::Promoted {
            Some(
                self.resolve_surreal_promoted_message_guard(provider, input, scope)
                    .await?,
            )
        } else {
            None
        };
        let crdt_binding = self
            .resolve_surreal_crdt_message_authority(provider, input, &source_lane, scope)
            .await?;
        let crdt = crdt_binding.as_ref().map(|(_, guard)| guard.clone());
        Ok(SurrealResolvedMessageAuthority {
            crdt_binding: crdt_binding.map(|(binding, _)| binding),
            guard: SurrealModelLaneMessageGuard {
                source_lane_id: source_lane.lane_id.clone(),
                source_lane_record_json,
                source_session_id: source_lane.session_id.clone(),
                source_model_session_id: source_lane.model_session_id.clone(),
                promotion_decision_id: promotion.as_ref().map(|(id, _)| id.clone()),
                promotion_record_json: promotion.map(|(_, record_json)| record_json),
                crdt,
            },
        })
    }

    async fn resolve_surreal_promoted_message_guard(
        &self,
        provider: &SurrealModelLaneStore,
        input: &NewModelLaneMessage,
        scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<(String, String)> {
        let required = |field: &str, value: Option<&str>| {
            require_optional_token(field, value).map_err(|_| {
                ModelLaneError::InvalidInput(format!(
                    "Promoted ModelLaneMessage requires approved PromotionGate resolution: {field} is required"
                ))
            })
        };
        let promotion_decision_id = required(
            "promotion_decision_id",
            input.promotion_decision_id.as_deref(),
        )?;
        let promotion_gate_ref =
            required("promotion_gate_ref", input.promotion_gate_ref.as_deref())?;
        let promotion_receipt_ref = required(
            "promotion_receipt_ref",
            input.promotion_receipt_ref.as_deref(),
        )?;
        let promoted_artifact_ref = required(
            "promoted_artifact_ref",
            input.promoted_artifact_ref.as_deref(),
        )?;
        let promoted_artifact_sha256 = required(
            "promoted_artifact_sha256",
            input.promoted_artifact_sha256.as_deref(),
        )?;
        let promoted_artifact_version = required(
            "promoted_artifact_version",
            input.promoted_artifact_version.as_deref(),
        )?;
        let stored = provider
            .get(
                SurrealRecordKind::PromotionDecision,
                &promotion_decision_id,
                scope,
            )
            .await?
            .ok_or_else(|| {
                ModelLaneError::InvalidInput(format!(
                    "Promoted ModelLaneMessage requires approved PromotionGate resolution for promotion_decision_id {promotion_decision_id}"
                ))
            })?;
        let record_json = stored.record_json.clone();
        let decision = surreal_promotion_record(stored)?;
        let exact_scope = self.access.exact_read_scope().ok_or_else(|| {
            ModelLaneError::AuthorityDenied(
                "Promoted ModelLaneMessage requires complete five-field resource scope".into(),
            )
        })?;
        validate_surreal_promotion_record_authority(&decision, exact_scope)?;
        if decision.run_id != input.run_id
            || decision.outcome != ModelLanePromotionOutcome::Approved
            || decision.final_state != ModelLanePromotionState::Executed
            || decision.denial_reason.is_some()
            || decision.promotion_gate_ref != promotion_gate_ref
            || decision.promotion_receipt_ref.as_deref() != Some(promotion_receipt_ref.as_str())
            || decision.promoted_artifact_ref.as_deref() != Some(promoted_artifact_ref.as_str())
            || decision.promoted_artifact_sha256.as_deref()
                != Some(promoted_artifact_sha256.as_str())
            || decision.promoted_artifact_version.as_deref()
                != Some(promoted_artifact_version.as_str())
        {
            return Err(ModelLaneError::InvalidInput(format!(
                "Promoted ModelLaneMessage requires exact approved PromotionGate resolution and artifact binding for promotion_decision_id {promotion_decision_id}"
            )));
        }
        let bindings = provider
            .find_by_term(
                SurrealRecordKind::ContextArtifact,
                &format!("artifact_ref={promoted_artifact_ref}"),
                scope,
            )
            .await?;
        if bindings.len() != 1 || bindings[0].run_id != input.run_id {
            return Err(ModelLaneError::InvalidInput(format!(
                "Promoted ModelLaneMessage requires scoped artifact authority for promotion_decision_id {promotion_decision_id}"
            )));
        }
        let binding: NewModelLaneContextBundleArtifactBinding =
            serde_json::from_str(&bindings[0].record_json)?;
        validate_context_bundle_artifact_binding(&binding)?;
        if binding.artifact_sha256 != promoted_artifact_sha256
            || binding.content_hash != promoted_artifact_sha256
            || binding
                .payload_json
                .get("artifact_version")
                .and_then(Value::as_str)
                != Some(promoted_artifact_version.as_str())
        {
            return Err(ModelLaneError::InvalidInput(format!(
                "Promoted ModelLaneMessage requires exact scoped artifact binding for promotion_decision_id {promotion_decision_id}"
            )));
        }
        Ok((promotion_decision_id, record_json))
    }

    async fn resolve_surreal_crdt_message_authority(
        &self,
        provider: &SurrealModelLaneStore,
        message: &NewModelLaneMessage,
        lane: &ModelLaneRecord,
        scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<Option<(ModelLaneCrdtAuthorityBinding, SurrealModelLaneCrdtGuard)>> {
        let has_any = model_lane_message_has_crdt_authority(message);
        let Some(update_ref) = message.crdt_update_ref.as_deref() else {
            if has_any {
                return Err(crdt_authority_denied(
                    "partial CRDT metadata cannot be admitted without crdt_update_ref",
                ));
            }
            return Ok(None);
        };
        let snapshot_ref = message.crdt_base_snapshot_ref.as_deref().ok_or_else(|| {
            crdt_authority_denied(format!(
                "crdt_update_ref {update_ref} requires crdt_base_snapshot_ref"
            ))
        })?;
        let state_vector = message.crdt_state_vector.as_deref().ok_or_else(|| {
            crdt_authority_denied(format!(
                "crdt_update_ref {update_ref} requires crdt_state_vector"
            ))
        })?;
        if message.crdt_stale_base_ref.is_some() {
            return Err(crdt_authority_denied(format!(
                "crdt_update_ref {update_ref} cannot be admitted with crdt_stale_base_ref"
            )));
        }
        if message.kind == ModelLaneMessageKind::Proposal && message.crdt_proposal_ref.is_none() {
            return Err(crdt_authority_denied(format!(
                "Proposal message {} carrying crdt_update_ref requires a persisted crdt_proposal_ref",
                message.message_id
            )));
        }

        let update = provider
            .crdt_update_by_ref(update_ref, scope)
            .await?
            .ok_or_else(|| {
                crdt_authority_denied(format!(
                    "crdt_update_ref {update_ref} does not resolve to scoped embedded SurrealDB authority"
                ))
            })?;
        validate_surreal_crdt_update_row(&update, scope)?;
        if update.state_vector_after != state_vector {
            return Err(crdt_authority_denied(format!(
                "crdt_state_vector {state_vector} does not match persisted state_vector_after {}",
                update.state_vector_after
            )));
        }
        let snapshot = provider
            .crdt_snapshot_by_ref(snapshot_ref, scope)
            .await?
            .ok_or_else(|| {
                crdt_authority_denied(format!(
                    "crdt_base_snapshot_ref {snapshot_ref} does not resolve to scoped embedded SurrealDB authority"
                ))
            })?;
        let snapshot_bytes = validate_surreal_crdt_snapshot_row(&snapshot, scope)?;
        if snapshot.workspace_id != update.workspace_id
            || snapshot.document_id != update.document_id
            || snapshot.crdt_document_id != update.crdt_document_id
            || snapshot.covered_update_seq >= update.update_seq
        {
            return Err(crdt_authority_denied(format!(
                "crdt_base_snapshot_ref {snapshot_ref} is not causally before update {update_ref}"
            )));
        }
        let chain = provider
            .crdt_update_chain(
                &update.document_id,
                &update.crdt_document_id,
                snapshot.covered_update_seq,
                update.update_seq,
                scope,
            )
            .await?;
        let replay_count = update
            .update_seq
            .checked_sub(snapshot.covered_update_seq)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| crdt_authority_denied("invalid CRDT replay bounds"))?;
        if chain.len() != replay_count {
            return Err(crdt_authority_denied(format!(
                "CRDT replay chain is not contiguous from snapshot seq {} through update seq {}",
                snapshot.covered_update_seq, update.update_seq
            )));
        }
        let mut seen_update_ids: BTreeSet<String> = provider
            .crdt_seen_update_ids(
                &update.document_id,
                &update.crdt_document_id,
                snapshot.covered_update_seq,
                scope,
            )
            .await?
            .into_iter()
            .collect();
        let materialized = materialize_canonical_crdt_records(
            &snapshot, &chain, &update, scope, seen_update_ids, None,
        )?;
        let projection = materialized
            .transact()
            .encode_state_as_update_v1(&StateVector::default());
        let materialized_projection_hash = dexterity_sha256_hex(&projection);
        let yjs_state_vector_b64 = base64::engine::general_purpose::STANDARD
            .encode(materialized.transact().state_vector().encode_v1());
        let resolved = ResolvedModelLaneCrdtAuthority {
            workspace_id: update.workspace_id.clone(),
            document_id: update.document_id.clone(),
            crdt_document_id: update.crdt_document_id.clone(),
            update_id: update.update_id.clone(),
            update_seq: update.update_seq,
            update_sha256: update.update_sha256.clone(),
            update_bytes_ref: update.update_bytes_ref.clone(),
            actor_id: update.actor_id.clone(),
            actor_kind: update.actor_kind.clone(),
            session_id: update.session_id.clone(),
            trace_id: update.trace_id.clone(),
            state_vector_after: update.state_vector_after.clone(),
            yjs_state_vector_b64,
            replay_metadata: json!({
                "replay_order_key": update.replay_order_key,
                "dependency_update_ids": update.dependency_update_ids,
                "encoding": update.replay_encoding,
                "schema_version": update.replay_schema_version,
            }),
            snapshot_bytes_ref: snapshot.snapshot_bytes_ref.clone(),
            site_id: update.ledger_site_id.clone(),
            materialized_projection_hash,
            event_ledger_event_id: update.event_ledger_event_id.clone(),
        };
        self.finish_surreal_crdt_message_authority(
            provider, message, lane, scope, resolved, update, snapshot,
        )
        .await
        .map(Some)
    }

    async fn finish_surreal_crdt_message_authority(
        &self,
        provider: &SurrealModelLaneStore,
        message: &NewModelLaneMessage,
        lane: &ModelLaneRecord,
        scope: &SurrealModelLaneScope,
        resolved: ResolvedModelLaneCrdtAuthority,
        update: SurrealModelLaneCrdtUpdate,
        snapshot: SurrealModelLaneCrdtSnapshot,
    ) -> ModelLaneResult<(ModelLaneCrdtAuthorityBinding, SurrealModelLaneCrdtGuard)> {
        let matching_lanes = provider
            .list_kind(SurrealRecordKind::Lane, scope)
            .await?
            .into_iter()
            .map(surreal_lane_record)
            .collect::<ModelLaneResult<Vec<_>>>()?
            .into_iter()
            .filter(|candidate| {
                candidate.session_id == resolved.session_id
                    || candidate.model_session_id == resolved.session_id
            })
            .collect::<Vec<_>>();
        if matching_lanes.len() != 1
            || matching_lanes[0].lane_id != lane.lane_id
            || matching_lanes[0].run_id != lane.run_id
        {
            return Err(crdt_authority_denied(format!(
                "crdt session {} is not uniquely owned by source lane {}",
                resolved.session_id, lane.lane_id
            )));
        }

        let proposal = if let Some(proposal_ref) = message.crdt_proposal_ref.as_deref() {
            let proposal_id = proposal_ref
                .strip_prefix("crdt-proposal://")
                .filter(|value| !value.is_empty() && !value.contains('/'))
                .ok_or_else(|| {
                    crdt_authority_denied(format!(
                        "crdt_proposal_ref {proposal_ref} must use crdt-proposal://<proposal_id>"
                    ))
                })?;
            let proposal = provider
                .crdt_proposal_record(proposal_id, scope)
                .await?
                .ok_or_else(|| {
                    crdt_authority_denied(format!(
                        "crdt_proposal_ref {proposal_ref} does not resolve to scoped embedded SurrealDB authority"
                    ))
                })?;
            self.canonical_proposal_realization(provider, &proposal, &update, scope).await?;
            if proposal.workspace_id != resolved.workspace_id
                || proposal.owner_account_id != scope.owner_account_id
                || proposal.actor_principal_id != scope.actor_principal_id
                || proposal.authenticated_session_id != scope.authenticated_session_id
                || proposal.access_space_id != scope.access_space_id
                || proposal.document_id != resolved.document_id
                || proposal.crdt_document_id != resolved.crdt_document_id
                || proposal.actor_id != resolved.actor_id
                || proposal.actor_kind != resolved.actor_kind
                || proposal.session_id != resolved.session_id
                || proposal.correlation_id != resolved.trace_id
                || !matches!(proposal.review_state.as_str(), "approved" | "promoted")
                || proposal.applied_update_id.as_deref() != Some(resolved.update_id.as_str())
                || proposal.applied_update_sha256.as_deref() != Some(proposal.diff_sha256.as_str())
            {
                return Err(crdt_authority_denied(format!(
                    "crdt_proposal_ref {proposal_ref} is not an approved applied proposal for update {}",
                    resolved.update_id
                )));
            }
            Some(proposal)
        } else {
            None
        };

        let leases = provider
            .active_crdt_leases(
                &lane.lane_id,
                &resolved.actor_id,
                &resolved.actor_kind,
                &resolved.session_id,
                &resolved.trace_id,
                &resolved.document_id,
                &resolved.crdt_document_id,
                scope,
            )
            .await?;
        if leases.len() != 1 {
            return Err(crdt_authority_denied(format!(
                "crdt actor {} session {} requires exactly one active scoped lease for source lane {}",
                resolved.actor_id, resolved.session_id, lane.lane_id
            )));
        }
        let lease = &leases[0];
        if lease.lane_id != lane.lane_id || lease.actor_id != resolved.actor_id
            || lease.actor_kind != resolved.actor_kind || lease.session_id != resolved.session_id
            || lease.correlation_id != resolved.trace_id
            || lease.owner_account_id != scope.owner_account_id
            || lease.actor_principal_id != scope.actor_principal_id
            || lease.authenticated_session_id != scope.authenticated_session_id
            || lease.access_space_id != scope.access_space_id
            || lease.workspace_id != scope.workspace_id
            || (lease.scope_kind == "document"
                && (lease.document_id.as_deref() != Some(resolved.document_id.as_str())
                    || lease.crdt_document_id.as_deref()
                        != Some(resolved.crdt_document_id.as_str())))
            || !crdt_lease_scope_covers_resolved_authority(
                &lease.scope_kind,
                &lease.scope_id,
                &resolved,
            )
        {
            return Err(crdt_authority_denied(format!(
                "CRDT lease {} does not cover workspace/document authority",
                lease.lease_id
            )));
        }
        let resolved_lease = ResolvedModelLaneCrdtLeaseAuthority {
            lease_id: lease.lease_id.clone(),
            correlation_id: lease.correlation_id.clone(),
            scope_kind: lease.scope_kind.clone(),
            scope_id: lease.scope_id.clone(),
            claimed_at_utc: lease.claimed_at_utc.clone(),
            expires_at_utc: lease.expires_at_utc.clone(),
            admitted_at_utc: lease.admitted_at_utc.clone(),
        };
        let binding = bind_crdt_authority_to_lane(message, lane, &resolved, &resolved_lease)?;
        let guard = SurrealModelLaneCrdtGuard {
            update_ref: update.update_bytes_ref,
            update_id: update.update_id,
            update_sha256: update.update_sha256,
            state_vector: update.state_vector_after,
            snapshot_ref: snapshot.snapshot_bytes_ref,
            snapshot_id: snapshot.snapshot_id,
            snapshot_sha256: snapshot.snapshot_sha256,
            document_id: resolved.document_id,
            crdt_document_id: resolved.crdt_document_id,
            actor_id: resolved.actor_id,
            actor_kind: resolved.actor_kind,
            session_id: resolved.session_id,
            trace_id: resolved.trace_id,
            lease_id: lease.lease_id.clone(),
            lease_scope_kind: lease.scope_kind.clone(),
            lease_scope_id: lease.scope_id.clone(),
            lease_claimed_at_utc: lease.claimed_at_utc.clone(),
            lease_expires_at_utc: lease.expires_at_utc.clone(),
            lease_admitted_at_utc: lease.admitted_at_utc.clone(),
            proposal_id: proposal.as_ref().map(|value| value.proposal_id.clone()),
            proposal_diff_sha256: proposal.map(|value| value.diff_sha256),
        };
        Ok((binding, guard))
    }

    async fn validate_surreal_stored_crdt_binding(
        &self, message: &ModelLaneMessageRecord, scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<()> {
        self.validate_surreal_stored_crdt_binding_with_transaction(message, scope, None).await
    }

    async fn validate_surreal_stored_crdt_binding_with_transaction(
        &self, message: &ModelLaneMessageRecord, scope: &SurrealModelLaneScope,
        transaction: Option<&crate::storage::surreal::SurrealTransactionContext<'_>>,
    ) -> ModelLaneResult<()> {
        use crate::storage::surreal::{NavigationMessageInput, NavigationLaneInput};
        let input = NavigationMessageInput {
            source_kind: "message".into(), message_id: message.message_id.clone(), source_event_id: None, source_event_seq: None, run_id: message.run_id.clone(),
            from_lane_id: message.from_lane_id.clone(), to_lane: message.to_lane.clone(), source_lane: None, kind: message.kind.as_str().into(),
            crdt_update_ref: message.crdt_update_ref.clone(), crdt_base_snapshot_ref: message.crdt_base_snapshot_ref.clone(),
            crdt_state_vector: message.crdt_state_vector.clone(), crdt_proposal_ref: message.crdt_proposal_ref.clone(),
            crdt_stale_base_ref: message.crdt_stale_base_ref.clone(), binding: message.crdt_authority_binding.clone(),
        };
        if !model_lane_message_has_crdt_authority(&message.inner) && input.binding.is_none() { return Ok(()); }
        let provider = self.promotion_provider(transaction).await?;
        let lane = promotion_query!(transaction, provider, get, get_in_transaction, SurrealRecordKind::Lane, &message.from_lane_id, scope).await?
            .ok_or_else(|| crdt_authority_denied("stored CRDT source lane is unavailable"))
            .and_then(surreal_lane_record)?;
        let lane = NavigationLaneInput { source_kind: "lane".into(), lane_id: lane.lane_id.clone(),
            run_id: lane.run_id.clone(), session_id: lane.session_id.clone(), model_session_id: lane.model_session_id.clone(),
            trace_id: lane.trace_id.clone(), kind: lane.kind.as_str().into() };
        self.validate_stored_crdt_inputs_with_transaction(&input, &lane, scope, transaction).await
    }

    // Both ordinary canonical records and the restricted NavigationRead acquisition
    // feed this one owning validator. Neither caller manufactures a canonical record.
    async fn validate_stored_crdt_inputs(
        &self, message: &crate::storage::surreal::NavigationMessageInput,
        lane: &crate::storage::surreal::NavigationLaneInput, scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<()> {
        self.validate_stored_crdt_inputs_with_transaction(message, lane, scope, None).await
    }

    async fn validate_stored_crdt_inputs_with_transaction(
        &self, message: &crate::storage::surreal::NavigationMessageInput,
        lane: &crate::storage::surreal::NavigationLaneInput, scope: &SurrealModelLaneScope,
        transaction: Option<&crate::storage::surreal::SurrealTransactionContext<'_>>,
    ) -> ModelLaneResult<()> {
        let has_crdt = message.crdt_update_ref.is_some() || message.crdt_base_snapshot_ref.is_some()
            || message.crdt_state_vector.is_some() || message.crdt_proposal_ref.is_some() || message.crdt_stale_base_ref.is_some();
        let Some(binding) = message.binding.as_ref() else {
            return if has_crdt { Err(crdt_authority_denied("stored message has CRDT metadata without durable authority binding")) } else { Ok(()) };
        };
        if !has_crdt || message.source_kind != "message" || lane.source_kind != "lane"
            || message.run_id != lane.run_id || message.from_lane_id != lane.lane_id
            || binding.workspace_id != scope.workspace_id
            || message.crdt_update_ref.as_deref() != Some(binding.update_bytes_ref.as_str())
            || message.crdt_base_snapshot_ref.as_deref() != Some(binding.base_snapshot_ref.as_str())
            || message.crdt_state_vector.as_deref() != Some(binding.state_vector.as_str())
            || message.crdt_proposal_ref != binding.crdt_proposal_ref || message.crdt_stale_base_ref.is_some() {
            return Err(crdt_authority_denied("stored CRDT source metadata differs from its canonical binding"));
        }
        let provider = self.promotion_provider(transaction).await?;
        let step = RecoveryBodyStep::begin("body.crdt.update");
        let update = promotion_query!(transaction, provider, crdt_update_by_ref, crdt_update_by_ref_in_transaction, &binding.update_bytes_ref, scope)
            .await?
            .ok_or_else(|| crdt_authority_denied("stored CRDT update authority is unavailable"))?;
        validate_surreal_crdt_update_row(&update, scope)?;
        step.ok();
        let step = RecoveryBodyStep::begin("body.crdt.snapshot");
        let snapshot = promotion_query!(transaction, provider, crdt_snapshot_by_ref, crdt_snapshot_by_ref_in_transaction, &binding.base_snapshot_ref, scope)
            .await?
            .ok_or_else(|| {
                crdt_authority_denied("stored CRDT snapshot authority is unavailable")
            })?;
        validate_surreal_crdt_snapshot_row(&snapshot, scope)?;
        step.ok();
        let expected_actor_kind = expected_crdt_actor_kind_for_lane(&serde_json::from_value::<ModelLaneKind>(json!(lane.kind))?);
        if binding.run_id != message.run_id
            || binding.lane_id != lane.lane_id
            || binding.lane_session_id != lane.session_id
            || binding.model_session_id != lane.model_session_id
            || binding.lane_trace_id != lane.trace_id
            || binding.actor_kind != expected_actor_kind
            || binding.workspace_id != update.workspace_id
            || binding.document_id != update.document_id
            || binding.crdt_document_id != update.crdt_document_id
            || binding.actor_id != update.actor_id
            || binding.actor_kind != update.actor_kind
            || binding.crdt_session_id != update.session_id
            || binding.crdt_trace_id != update.trace_id
            || binding.update_id != update.update_id
            || binding.update_seq != update.update_seq
            || binding.update_bytes_ref != update.update_bytes_ref
            || binding.state_vector != update.state_vector_after
            || binding.crdt_site_id != update.ledger_site_id
            || binding.update_event_ledger_event_id != update.event_ledger_event_id
            || binding.base_snapshot_ref != snapshot.snapshot_bytes_ref
            || snapshot.workspace_id != update.workspace_id
            || snapshot.document_id != update.document_id
            || snapshot.crdt_document_id != update.crdt_document_id
        {
            return Err(crdt_authority_denied(format!(
                "stored message {} CRDT binding does not equal embedded SurrealDB authority",
                message.message_id
            )));
        }
        let step = RecoveryBodyStep::begin("body.crdt.chain");
        let chain = promotion_query!(transaction, provider, crdt_update_chain, crdt_update_chain_in_transaction, &update.document_id, &update.crdt_document_id,
            snapshot.covered_update_seq, update.update_seq, scope).await?;
        step.ok();
        let count = update.update_seq.checked_sub(snapshot.covered_update_seq)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| crdt_authority_denied("invalid stored CRDT replay bounds"))?;
        if snapshot.covered_update_seq >= update.update_seq || chain.len() != count {
            return Err(crdt_authority_denied("stored CRDT replay chain is not contiguous"));
        }
        let step = RecoveryBodyStep::begin("body.crdt.seen");
        let seen = promotion_query!(transaction, provider, crdt_seen_update_ids, crdt_seen_update_ids_in_transaction, &update.document_id, &update.crdt_document_id,
            snapshot.covered_update_seq, scope).await?.into_iter().collect();
        step.ok();
        let materialized = materialize_canonical_crdt_records(&snapshot, &chain, &update, scope, seen, None)?;
        let vector = base64::engine::general_purpose::STANDARD
            .encode(materialized.transact().state_vector().encode_v1());
        let projection = materialized.transact().encode_state_as_update_v1(&StateVector::default());
        if vector != binding.yjs_state_vector_b64
            || dexterity_sha256_hex(&projection) != binding.materialized_projection_hash {
            return Err(crdt_authority_denied("stored CRDT binding differs from fresh canonical Yjs realization"));
        }
        let step = RecoveryBodyStep::begin("body.crdt.lease");
        let lease = promotion_query!(transaction, provider, crdt_lease_history, crdt_lease_history_in_transaction,
                &binding.lease_id,
                &binding.document_id,
                &binding.crdt_document_id,
                scope,
            )
            .await?
            .ok_or_else(|| crdt_authority_denied("stored CRDT lease authority is unavailable"))?;
        step.ok();
        self.validate_surreal_historical_crdt_lease(binding, &lease, &update)?;
        if let Some(proposal_ref) = binding.crdt_proposal_ref.as_deref() {
            let proposal_id = proposal_ref
                .strip_prefix("crdt-proposal://")
                .ok_or_else(|| crdt_authority_denied("stored CRDT proposal ref is malformed"))?;
            let step = RecoveryBodyStep::begin("body.crdt.proposal");
            let proposal = promotion_query!(transaction, provider, crdt_proposal_record, crdt_proposal_record_in_transaction, proposal_id, scope)
                .await?
                .ok_or_else(|| crdt_authority_denied("stored CRDT proposal is unavailable"))?;
            step.ok();
            let step = RecoveryBodyStep::begin("body.crdt.realization");
            self.canonical_proposal_realization_with_transaction(provider, &proposal, &update, scope, transaction).await?;
            step.ok();
            if proposal.owner_account_id != scope.owner_account_id
                || proposal.actor_principal_id != scope.actor_principal_id
                || proposal.authenticated_session_id != scope.authenticated_session_id
                || proposal.access_space_id != scope.access_space_id
                || proposal.workspace_id != update.workspace_id
                || proposal.document_id != update.document_id
                || proposal.crdt_document_id != update.crdt_document_id
                || proposal.actor_id != update.actor_id
                || proposal.actor_kind != update.actor_kind
                || proposal.session_id != update.session_id
                || proposal.correlation_id != update.trace_id
                || proposal.applied_update_id.as_deref() != Some(update.update_id.as_str())
                || proposal.applied_update_sha256.as_deref() != Some(proposal.diff_sha256.as_str())
                || !matches!(proposal.review_state.as_str(), "approved" | "promoted")
            {
                return Err(crdt_authority_denied(
                    "stored CRDT proposal no longer proves approved update identity",
                ));
            }
        }
        Ok(())
    }

    async fn validate_surreal_stored_message_authority(
        &self,
        message: &ModelLaneMessageRecord,
        scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<()> {
        if message.authority == ModelLaneAuthority::Promoted {
            self.resolve_surreal_promoted_message_guard(
                self.provider().await?,
                &message.inner,
                scope,
            )
            .await?;
        }
        self.validate_surreal_stored_crdt_binding(message, scope)
            .await
    }

    fn validate_surreal_historical_crdt_lease(
        &self,
        binding: &ModelLaneCrdtAuthorityBinding,
        lease: &SurrealModelLaneCrdtLeaseHistory,
        update: &SurrealModelLaneCrdtUpdate,
    ) -> ModelLaneResult<()> {
        let scope_covers = match lease.scope_kind.as_str() {
            "workspace" => lease.scope_id == update.workspace_id,
            "document" => lease.scope_id == update.crdt_document_id,
            _ => false,
        };
        let historically_active = binding.lease_admitted_at_utc >= lease.claimed_at_utc
            && binding.lease_admitted_at_utc < binding.lease_expires_at_utc
            && lease.expires_at_utc >= binding.lease_expires_at_utc
            && lease
                .released_at_utc
                .as_ref()
                .map_or(true, |released| released > &binding.lease_admitted_at_utc)
            && lease
                .expired_at_utc
                .as_ref()
                .map_or(true, |expired| expired > &binding.lease_admitted_at_utc);
        if lease.lease_id != binding.lease_id
            || lease.owner_account_id != update.owner_account_id
            || lease.actor_principal_id != update.actor_principal_id
            || lease.authenticated_session_id != update.authenticated_session_id
            || lease.access_space_id != update.access_space_id
            || lease.workspace_id != update.workspace_id
            || (lease.scope_kind == "document"
                && (lease.document_id.as_deref() != Some(update.document_id.as_str())
                    || lease.crdt_document_id.as_deref() != Some(update.crdt_document_id.as_str())))
            || lease.lane_id != binding.lane_id
            || lease.actor_id != binding.actor_id
            || lease.actor_kind != binding.actor_kind
            || lease.session_id != binding.crdt_session_id
            || lease.correlation_id != binding.lease_correlation_id
            || lease.scope_kind != binding.lease_scope_kind
            || lease.scope_id != binding.lease_scope_id
            || lease.claimed_at_utc != binding.lease_claimed_at_utc
            || !scope_covers
            || !historically_active
        {
            return Err(crdt_authority_denied(format!(
                "stored CRDT lease {} does not prove exact historical admission authority",
                binding.lease_id
            )));
        }
        Ok(())
    }

    /// Commit a ModelLane payload binding and its message in one embedded
    /// SurrealDB transaction. Both immutable authorities are returned on retry;
    /// a partially present pair fails closed.
    pub async fn record_message_with_payload_binding(
        &self,
        message: NewModelLaneMessage,
        binding: NewModelLaneContextBundleArtifactBinding,
    ) -> ModelLaneResult<ModelLaneMessageRecord> {
        // DX-172-PAYLOAD-BINDING-PAIR-01 (SR2-01): same authority shape as record_message.
        // The pair is written under the original authenticated Create operation with the
        // GuardedMessage purpose; CRDT-bound messages also take the covering transaction.
        if !matches!(crate::storage::surreal::current_record_user_scope().map(|scope| scope.action),
            Some(crate::storage::surreal::resource_authority::ResourceAction::Create)) {
            return Err(ModelLaneError::AuthorityDenied("ModelLane source creation requires its original authenticated Create operation".into()));
        }
        if model_lane_message_has_crdt_authority(&message) {
            let scope = self.surreal_write_scope("ModelLaneMessage payload binding CRDT admission")?;
            let store = self.clone();
            return self.provider().await?.with_crdt_covering_transaction(
                crate::storage::surreal::ContextCoordinationPurpose::GuardedMessage,
                scope,
                move || async move { store.record_message_with_payload_binding_authorized(message, binding).await },
            ).await;
        }
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::GuardedMessage,
            self.record_message_with_payload_binding_authorized(message, binding),
        ).await
    }

    async fn record_message_with_payload_binding_authorized(
        &self,
        message: NewModelLaneMessage,
        binding: NewModelLaneContextBundleArtifactBinding,
    ) -> ModelLaneResult<ModelLaneMessageRecord> {
        validate_message(&message)?;
        validate_context_bundle_artifact_binding(&binding)?;
        validate_message_payload_binding_pair(&message, &binding)?;
        let scope = self.surreal_write_scope("ModelLaneMessage payload binding")?;
        let provider = self.provider().await?;
        let message_term = format!("idempotency_key={}", message.idempotency_key);
        let binding_term = format!("idempotency_key={}", binding.idempotency_key);
        let existing_messages = provider
            .find_by_term(SurrealRecordKind::Message, &message_term, &scope)
            .await?;
        let existing_bindings = provider
            .find_by_term(SurrealRecordKind::ContextArtifact, &binding_term, &scope)
            .await?;
        match (existing_messages.len(), existing_bindings.len()) {
            (1, 1) => {
                let stored_message = surreal_message_record(existing_messages[0].clone())?;
                let stored_message = validate_surreal_message_retry(stored_message, &message)?;
                self.validate_surreal_stored_message_authority(&stored_message, &scope)
                    .await?;
                validate_surreal_binding_retry(&existing_bindings[0], &binding)?;
                return Ok(stored_message);
            }
            (0, 0) => {}
            _ => {
                return Err(ModelLaneError::IntegrityViolation(
                    "ModelLaneMessage payload-binding immutable pair is partial or ambiguous"
                        .into(),
                ));
            }
        }
        let authority = self
            .validate_surreal_message_authority(&message, &scope)
            .await?;
        let message_write = surreal_message_write(&message, authority.crdt_binding, &scope)?;
        let binding_write = surreal_binding_write(&binding, &scope)?;
        let (stored_message, stored_binding) = provider
            .put_message_immutable_guarded(
                message_write,
                Some(binding_write),
                authority.guard,
                &scope,
            )
            .await?;
        let stored_binding = stored_binding.ok_or_else(|| {
            ModelLaneError::IntegrityViolation(
                "ModelLaneMessage payload-binding transaction returned no binding".into(),
            )
        })?;
        validate_surreal_binding_retry(&stored_binding, &binding)?;
        let stored_message = surreal_message_record(stored_message)?;
        self.validate_surreal_stored_message_authority(&stored_message, &scope)
            .await?;
        Ok(stored_message)
    }

    pub async fn record_cloud_projection_plan(
        &self,
        input: NewModelLaneCloudProjectionPlan,
    ) -> ModelLaneResult<ModelLaneCloudProjectionPlanRecord> {
        let scope = self.surreal_write_scope("record_cloud_projection_plan")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudProjectionPlan, scope,
            move || async move { store.record_cloud_projection_plan_surreal(input).await },
        ).await
    }

    pub async fn record_cloud_consent_receipt(
        &self,
        input: NewModelLaneCloudConsentReceipt,
    ) -> ModelLaneResult<ModelLaneCloudConsentReceiptRecord> {
        let scope = self.surreal_write_scope("record_cloud_consent_receipt")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudConsentReceipt, scope,
            move || async move { store.record_cloud_consent_receipt_surreal(input).await },
        ).await
    }

    pub async fn replay_cloud_consent_authority(
        &self,
        run_id: &str,
    ) -> ModelLaneResult<ModelLaneCloudConsentAuthorityReplay> {
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::SourceRead,
            self.replay_cloud_consent_authority_surreal(run_id),
        ).await
    }

    pub async fn preflight_cloud_spawn_request(
        &self,
        request: &SpawnRequest,
    ) -> ModelLaneResult<()> {
        if request.provider != Some(ProviderKind::ByokCloud) {
            return Ok(());
        }
        let contract = request.dexterity_launch.as_ref().ok_or_else(|| {
            ModelLaneError::InvalidInput(
                "CX-MM-007 cloud launch requires Dexterity launch contract before provider call"
                    .into(),
            )
        })?;
        let provider_kind = match request.byok_cloud_provider {
            Some(ByokCloudProvider::OpenAi) => "openai",
            Some(ByokCloudProvider::Anthropic) => "anthropic",
            None => {
                let mut check = CloudLaunchAuthorityCheck::from_contract(
                    contract,
                    "unknown",
                    "",
                    runtime_session_id(request),
                )?;
                check.work_packet_id = request
                    .wp_id
                    .clone()
                    .unwrap_or_else(|| contract.run_id.clone());
                check.micro_task_id = request.mt_id.clone();
                check.owner_session = request.owner_role.clone();
                return self
                    .deny_cloud_launch(check, "missing_byok_cloud_provider")
                    .await;
            }
        };
        let requested_model_id = dexterity_candidate_model_ids(request)
            .into_iter()
            .next()
            .unwrap_or_else(|| request.instance_id.model_id.to_string());
        let mut check = CloudLaunchAuthorityCheck::from_contract(
            contract,
            provider_kind,
            &requested_model_id,
            runtime_session_id(request),
        )?;
        check.work_packet_id = request
            .wp_id
            .clone()
            .unwrap_or_else(|| contract.run_id.clone());
        check.micro_task_id = request.mt_id.clone();
        check.owner_session = request.owner_role.clone();
        self.preflight_cloud_launch(check).await
    }

    pub(crate) async fn fence_cloud_consent_revocation(
        &self,
        consent_receipt_id: &str,
        revoked_by_ref: &str,
        reason: &str,
    ) -> ModelLaneResult<Vec<ModelLaneRecord>> {
        let scope = self.surreal_write_scope("fence_cloud_consent_revocation")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        let consent_receipt_id = consent_receipt_id.to_owned();
        let revoked_by_ref = revoked_by_ref.to_owned();
        let reason = reason.to_owned();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudConsentRevocation,
            scope,
            move || async move {
                store.fence_cloud_consent_revocation_surreal(&consent_receipt_id, &revoked_by_ref, &reason).await
            },
        ).await
    }

    pub(crate) async fn finalize_cloud_consent_revocation(
        &self,
        consent_receipt_id: &str,
        revoked_by_ref: &str,
        reason: &str,
        provider_cancelled_lane_ids: &std::collections::BTreeSet<String>,
    ) -> ModelLaneResult<Vec<ModelLaneRecord>> {
        let scope = self.surreal_write_scope("finalize_cloud_consent_revocation")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        let consent_receipt_id = consent_receipt_id.to_owned();
        let revoked_by_ref = revoked_by_ref.to_owned();
        let reason = reason.to_owned();
        let provider_cancelled_lane_ids = provider_cancelled_lane_ids.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudConsentRevocation,
            scope,
            move || async move {
                store.finalize_cloud_consent_revocation_surreal(
                    &consent_receipt_id,
                    &revoked_by_ref,
                    &reason,
                    &provider_cancelled_lane_ids,
                ).await
            },
        ).await
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_fence_cloud_consent_revocation(
        &self,
        consent_receipt_id: &str,
        revoked_by_ref: &str,
        reason: &str,
    ) -> ModelLaneResult<Vec<ModelLaneRecord>> {
        self.fence_cloud_consent_revocation(consent_receipt_id, revoked_by_ref, reason)
            .await
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_finalize_cloud_consent_revocation(
        &self,
        consent_receipt_id: &str,
        revoked_by_ref: &str,
        reason: &str,
        provider_cancelled_lane_ids: &std::collections::BTreeSet<String>,
    ) -> ModelLaneResult<Vec<ModelLaneRecord>> {
        self.finalize_cloud_consent_revocation(
            consent_receipt_id,
            revoked_by_ref,
            reason,
            provider_cancelled_lane_ids,
        )
        .await
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_commit_cloud_consent_revocation(
        &self,
        consent_receipt_id: &str,
        revoked_by_ref: &str,
        reason: &str,
    ) -> ModelLaneResult<Vec<ModelLaneRecord>> {
        self.fence_cloud_consent_revocation(consent_receipt_id, revoked_by_ref, reason)
            .await?;
        self.finalize_cloud_consent_revocation(
            consent_receipt_id,
            revoked_by_ref,
            reason,
            &std::collections::BTreeSet::new(),
        )
        .await
    }

    async fn prepare_promotion_decision_surreal(
        &self,
        provider: &SurrealModelLaneStore,
        scope: &SurrealModelLaneScope,
        exact_scope: &ExactResourceScopeAttribution,
        mut input: NewModelLanePromotionDecision,
        transaction: Option<&crate::storage::surreal::SurrealTransactionContext<'_>>,
        subject: &handshake_role_authority::domain::ArtifactSubject,
    ) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        promotion_query!(transaction, provider, get, get_in_transaction, SurrealRecordKind::Run, &input.run_id, scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound("PromotionGate run authority".into()))
            .and_then(surreal_run_record)?;
        let canonical_input_refs = canonicalize_refs("input_refs", &input.input_refs)?;
        let selected_input_refs =
            canonicalize_refs("selected_input_refs", &input.selected_input_refs)?;
        let rejected_input_refs =
            canonicalize_refs("rejected_input_refs", &input.rejected_input_refs)?;
        require_refs_subset(
            "selected_input_refs",
            &selected_input_refs,
            &canonical_input_refs,
        )?;
        require_refs_subset(
            "rejected_input_refs",
            &rejected_input_refs,
            &canonical_input_refs,
        )?;
        require_refs_disjoint(
            "selected_input_refs",
            &selected_input_refs,
            "rejected_input_refs",
            &rejected_input_refs,
        )?;

        let mut records_by_ref = BTreeMap::new();
        let mut denial_reason = None;
        for reference in &canonical_input_refs {
            let message_id = message_id_from_ref("input_refs[]", reference)?;
            let record = match promotion_query!(transaction, provider, get, get_in_transaction, SurrealRecordKind::Message, &message_id, scope)
                .await?
            {
                // Promotion may only admit an input whose durable row is linked to its
                // canonical kernel EventLedger event. replay_run already gates every stored
                // message this way; without the same gate here an orphaned or tampered row
                // could be promoted into authority, which is precisely the failure the
                // EventLedger atomicity requirement exists to prevent. Fail closed, as replay
                // does, rather than degrading to an input-ref mismatch.
                Some(stored) => {
                    promotion_query!(transaction, provider, validate_event_link, validate_event_link_in_transaction, SurrealRecordKind::Message, &stored, scope)
                        .await?;
                    Some(surreal_message_record(stored)?)
                }
                None => None,
            };
            match record {
                Some(record)
                    if record.run_id == input.run_id
                        && matches!(
                            record.authority,
                            ModelLaneAuthority::Advisory | ModelLaneAuthority::PromotionCandidate
                        ) =>
                {
                    self.validate_surreal_stored_crdt_binding_with_transaction(&record, scope, transaction)
                        .await?;
                    records_by_ref.insert(reference.clone(), record);
                }
                Some(_) | None => {
                    denial_reason =
                        denial_reason.or(Some(ModelLanePromotionDenialReason::InputRefMismatch));
                }
            }
        }
        let mut selected_records = Vec::new();
        for reference in &selected_input_refs {
            if let Some(record) = records_by_ref.get(reference) {
                selected_records.push(record.clone());
            } else {
                denial_reason =
                    denial_reason.or(Some(ModelLanePromotionDenialReason::InputRefMismatch));
            }
        }
        if selected_records.is_empty() {
            denial_reason =
                denial_reason.or(Some(ModelLanePromotionDenialReason::InputRefMismatch));
        }
        let mut current_base_snapshot_ref = None;
        let mut current_state_vector = None;
        for record in &selected_records {
            let Some(binding) = record.crdt_authority_binding.as_ref() else {
                continue;
            };
            if current_base_snapshot_ref
                .as_deref()
                .is_some_and(|value| value != binding.base_snapshot_ref)
                || current_state_vector
                    .as_deref()
                    .is_some_and(|value| value != binding.state_vector)
            {
                denial_reason =
                    denial_reason.or(Some(ModelLanePromotionDenialReason::InputRefMismatch));
            }
            current_base_snapshot_ref.get_or_insert(binding.base_snapshot_ref.clone());
            current_state_vector.get_or_insert(binding.state_vector.clone());
        }
        selected_records.sort_by(|left, right| {
            left.event_ledger_seq
                .cmp(&right.event_ledger_seq)
                .then_with(|| left.message_id.cmp(&right.message_id))
        });

        input.input_refs = canonical_input_refs.clone();
        input.selected_input_refs = selected_input_refs;
        input.rejected_input_refs = rejected_input_refs;
        input.current_base_snapshot_ref = current_base_snapshot_ref
            .clone()
            .unwrap_or_else(|| "not-applicable".into());
        input.current_state_vector = current_state_vector
            .clone()
            .unwrap_or_else(|| "not-applicable".into());
        let expected_record = selected_records
            .iter()
            .find(|record| record.message_id == input.expected_event_ledger_aggregate_id);
        let current_event_ledger_version =
            expected_record.map(|record| record.event_stream_version);
        let current_schema_id = (input.expected_event_ledger_aggregate_type
            == "model_lane_message")
            .then(|| "hsk.model_lane_message@1".to_string());
        let expected_aggregate_matches_selected = input.expected_event_ledger_aggregate_type
            == "model_lane_message"
            && expected_record.is_some();
        let artifact_matches = self
            .promotion_artifact_binding_matches_surreal(provider, scope, &input, transaction, subject)
            .await?;
        let denial_reason = if let Some(reason) = denial_reason {
            Some(reason)
        } else if current_base_snapshot_ref.is_none()
            && (input.base_snapshot_ref != "not-applicable"
                || input.state_vector != "not-applicable")
        {
            Some(ModelLanePromotionDenialReason::InputRefMismatch)
        } else if !expected_aggregate_matches_selected
            || current_event_ledger_version != Some(input.expected_event_ledger_version)
        {
            Some(ModelLanePromotionDenialReason::AggregateVersionMismatch)
        } else if current_schema_id.as_deref() != Some(input.schema_id.as_str()) {
            Some(ModelLanePromotionDenialReason::SchemaMismatch)
        } else if input.base_snapshot_ref != input.current_base_snapshot_ref {
            Some(ModelLanePromotionDenialReason::StaleBase)
        } else if input.state_vector != input.current_state_vector {
            Some(ModelLanePromotionDenialReason::StaleStateVector)
        } else if input.direct_authority_mutation_attempt_ref.is_some() {
            Some(ModelLanePromotionDenialReason::DirectAuthorityMutation)
        } else if input.validator_authority_ref.is_none() || input.operator_authority_ref.is_none()
        {
            Some(ModelLanePromotionDenialReason::MissingPromotionAuthority)
        } else if missing_promoted_artifact_binding(&input) || !artifact_matches {
            Some(ModelLanePromotionDenialReason::MissingPromotedArtifactBinding)
        } else {
            None
        };
        let outcome = if denial_reason.is_some() {
            ModelLanePromotionOutcome::Denied
        } else {
            ModelLanePromotionOutcome::Approved
        };
        let state_history = promotion_state_history(outcome);
        let final_state = *state_history
            .last()
            .ok_or_else(|| ModelLaneError::InvalidInput("empty promotion state history".into()))?;
        let canonical_hash_basis = promotion_canonical_hash_basis(
            &input,
            outcome,
            final_state,
            denial_reason,
            current_event_ledger_version,
            current_schema_id.as_deref(),
            exact_scope,
        );
        let canonical_decision_hash =
            dexterity_sha256_hex(serde_json::to_vec(&canonical_hash_basis)?);
        Ok(ModelLanePromotionDecisionRecord {
            inner: input,
            outcome,
            final_state,
            denial_reason,
            state_history,
            canonical_input_refs,
            canonical_hash_basis,
            canonical_decision_hash,
            current_event_ledger_version,
            current_schema_id,
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
        })
    }

    async fn promotion_artifact_binding_matches_surreal(
        &self,
        provider: &SurrealModelLaneStore,
        scope: &SurrealModelLaneScope,
        input: &NewModelLanePromotionDecision,
        transaction: Option<&crate::storage::surreal::SurrealTransactionContext<'_>>,
        subject: &handshake_role_authority::domain::ArtifactSubject,
    ) -> ModelLaneResult<bool> {
        let (Some(artifact_ref), Some(artifact_sha256), Some(artifact_version)) = (
            input.promoted_artifact_ref.as_deref(),
            input.promoted_artifact_sha256.as_deref(),
            input.promoted_artifact_version.as_deref(),
        ) else {
            return Ok(false);
        };
        let rows = promotion_query!(transaction, provider, find_by_term, find_by_term_in_transaction,
                SurrealRecordKind::ContextArtifact,
                &format!("artifact_ref={artifact_ref}"),
                scope,
            )
            .await?;
        if rows.len() != 1 || rows[0].run_id != input.run_id {
            return Ok(false);
        }
        promotion_query!(transaction, provider, validate_event_link, validate_event_link_in_transaction,
            SurrealRecordKind::ContextArtifact, &rows[0], scope).await?;
        let binding: NewModelLaneContextBundleArtifactBinding =
            serde_json::from_str(&rows[0].record_json)?;
        validate_context_bundle_artifact_binding(&binding)?;
        Ok(binding.artifact_manifest_ref == subject.manifest_ref
            && binding.artifact_sha256 == artifact_sha256
            && binding.content_hash == artifact_sha256
            && binding
                .payload_json
                .get("artifact_version")
                .and_then(Value::as_str)
                == Some(artifact_version))
    }

    #[cfg(feature = "test-utils")]
    pub(crate) async fn record_promotion_decision_with_wrong_current_operation(
        &self, bootstrap: &crate::AccountBootstrapState,
        authorization: crate::storage::surreal::resource_authority::AuthorizationRequest,
        operation_id: Uuid, selectors: FinalPromotionAuthoritySelectors, input: NewModelLanePromotionDecision,
        custody: std::sync::Arc<crate::storage::surreal::resource_authority::InitialValidatorIssuance>,
    ) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        crate::storage::surreal::resource_authority::with_wrong_current_promotion_operation(
            self.record_promotion_decision_with_read_custody(bootstrap, authorization, operation_id, selectors, input, custody)).await
    }

    pub(crate) async fn record_promotion_decision_with_read_custody(
        &self, bootstrap: &crate::AccountBootstrapState,
        authorization: crate::storage::surreal::resource_authority::AuthorizationRequest,
        operation_id: Uuid, selectors: FinalPromotionAuthoritySelectors, input: NewModelLanePromotionDecision,
        custody: std::sync::Arc<crate::storage::surreal::resource_authority::InitialValidatorIssuance>,
    ) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        crate::storage::surreal::resource_authority::with_promotion_read_custody(custody,
            self.record_promotion_decision(bootstrap, authorization, operation_id, selectors, input)).await
    }

    /// Retry only an already committed original command after its live producer
    /// has retired. Absence/conflict/corruption never falls back to consumption.
    pub async fn retry_committed_promotion_decision(
        &self, bootstrap: &crate::AccountBootstrapState,
        authorization: crate::storage::surreal::resource_authority::AuthorizationRequest,
        operation_id: Uuid, selectors: FinalPromotionAuthoritySelectors, input: NewModelLanePromotionDecision,
    ) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        use crate::storage::surreal::resource_authority::with_routing_original_sources;
        validate_final_promotion_authority_selectors(&selectors, &input)?;
        if self.storage.resource_access_lifecycle() != bootstrap.surreal.resource_access_lifecycle() {
            return Err(ModelLaneError::AuthorityDenied("committed promotion retry storage owner differs".into()));
        }
        let sources = self.storage.capture_committed_promotion_retry_sources(
            bootstrap, self, authorization, operation_id, input.run_id.clone()).await?;
        let original_read = sources.original_scope();
        let registry = sources.registry();
        let store = self.clone(); let worker = sources.clone();
        let read = self.storage.with_authenticated_transaction(operation_id, move |_| Box::pin(async move {
            let owner = worker.clone();
            let work = async move {
                worker.revalidate().await?;
                let scope = store.surreal_read_scope("exact committed promotion retry")?;
                let exact = store.access.exact_read_scope().ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
                let provider = store.provider().await?;
                let before = provider.committed_promotion_retry_records(operation_id, &input.decision_id, &scope).await?;
                let (decision, current, payload) = &before;
                let body: Value = serde_json::from_str(&current.record_json)?;
                let event: Value = serde_json::from_str(payload)?;
                let selectors_json = json!({
                    "operator": { "evidence_ref": selectors.operator.evidence_ref, "expectation": selectors.operator.expectation,
                        "designation_ref": selectors.operator.designation_ref, "producer": selectors.operator.producer },
                    "validator": { "evidence_ref": selectors.validator.evidence_ref, "expectation": selectors.validator.expectation,
                        "designation_ref": selectors.validator.designation_ref, "producer": selectors.validator.producer },
                });
                let stored_input: Value = serde_json::from_str(body.get("input_json").and_then(Value::as_str)
                    .ok_or_else(|| ModelLaneError::IntegrityViolation("committed promotion input unavailable".into()))?)?;
                let stored_selectors: Value = serde_json::from_str(body.get("selectors_json").and_then(Value::as_str)
                    .ok_or_else(|| ModelLaneError::IntegrityViolation("committed promotion selectors unavailable".into()))?)?;
                if stored_input != serde_json::to_value(&input)? || stored_selectors != selectors_json {
                    return Err(ModelLaneError::IdempotencyConflict("original committed promotion command differs".into()));
                }
                if body["schema_id"] != "handshake.role-promotion-consumption@1"
                    || body["operation_id"] != operation_id.to_string() || body["decision_id"] != input.decision_id
                    || body["exact_consumer_scope"] != serde_json::to_value(exact)?
                    || body["owner_read_scope"] != serde_json::to_value(exact)?
                    || body["creator"]["session_id"] != exact.authenticated_session_id.to_string()
                    || body["creator"]["resource_id"] != worker.original_scope().resource_id
                    || body["creator"]["capability_id"] != "fs.write" || body["creator"]["action"] != "create"
                    || current.run_id != input.run_id || decision.run_id != input.run_id
                    || decision.aggregate_id != input.decision_id || decision.idempotency_key != input.idempotency_key
                    || current.event_seq >= decision.event_seq
                    || event["promotion_consumption_event_id"] != current.event_id
                    || event["promotion_consumption_operation_id"] != operation_id.to_string() {
                    return Err(ModelLaneError::IntegrityViolation("committed promotion operation/settlement binding differs".into()));
                }
                if event["record"] != serde_json::from_str::<Value>(&decision.record_json)?
                    || body["run"] != serde_json::to_value(&selectors.operator.expectation.run)?
                    || body["run"] != serde_json::to_value(&selectors.validator.expectation.run)?
                    || body["subject"] != serde_json::to_value(&selectors.operator.expectation.subject)?
                    || body["subject"] != serde_json::to_value(&selectors.validator.expectation.subject)?
                    || body["targets"].as_array().map(Vec::len) != Some(2) {
                    return Err(ModelLaneError::IntegrityViolation("committed promotion immutable payload or role bindings differ".into()));
                }
                for (index, selector) in [&selectors.operator, &selectors.validator].into_iter().enumerate() {
                    let target = &body["targets"][index];
                    let digest = target["record_sha256"].as_str().ok_or_else(|| ModelLaneError::IntegrityViolation("committed role digest unavailable".into()))?;
                    if target["record_kind"] != "role_evidence"
                        || target["issuer_scope"] != serde_json::to_value(&selector.expectation.receipt_scope)?
                        || selector.evidence_ref.as_str() != format!("eventledger://role-authority/{}", target["event_id"].as_str().unwrap_or(""))
                        || target["record_id"].as_str().is_none_or(str::is_empty)
                        || digest.len() != 64 || hex::decode(digest).map_or(true, |bytes| bytes.len() != 32) {
                        return Err(ModelLaneError::IntegrityViolation("committed promotion immutable target differs".into()));
                    }
                }
                let record = surreal_promotion_record(decision.clone())?;
                validate_surreal_promotion_record_authority(&record, exact)?;
                if record.run_id != input.run_id || record.decision_id != input.decision_id
                    || record.idempotency_key != input.idempotency_key {
                    return Err(ModelLaneError::IntegrityViolation("committed promotion record identity differs".into()));
                }
                let after = provider.committed_promotion_retry_records(operation_id, &input.decision_id, &scope).await?;
                if after != before { return Err(ModelLaneError::IntegrityViolation("committed promotion changed during retry".into())); }
                worker.revalidate().await?;
                Ok::<_, ModelLaneError>((record, worker))
            };
            crate::storage::surreal::with_configured_capability_registry(owner.registry(),
                with_routing_original_sources(owner, work)).await
        }));
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: crate::storage::surreal::resource_authority::ResourceKind::Workspace,
            external_id: original_read.workspace_id.clone().ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?,
        };
        let (record, owner) = self.storage.with_record_user_scope(original_read,
            crate::storage::surreal::with_configured_capability_registry(registry,
                crate::storage::surreal::with_model_lane_subject(subject,
                    crate::storage::surreal::with_model_lane_operation(crate::storage::surreal::ContextCoordinationPurpose::PromotionDecisionRead, read)))).await?;
        owner.revalidate().await?;
        Ok(record)
    }

    pub async fn record_promotion_decision(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authorization: crate::storage::surreal::resource_authority::AuthorizationRequest,
        operation_id: Uuid,
        selectors: FinalPromotionAuthoritySelectors,
        input: NewModelLanePromotionDecision,
    ) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        validate_final_promotion_authority_selectors(&selectors, &input)?;
        match self.execute_role_consumption(bootstrap, authorization,
            RoleConsumptionCommand::ResolvePromotion { operation_id, selectors, input }).await? {
            RoleConsumptionResult::Promotion(record) => Ok(record),
            _ => Err(ModelLaneError::IntegrityViolation("final promotion returned a different command result".into())),
        }
    }

    pub(crate) async fn record_promotion_decision_in_transaction(
        &self,
        transaction: &crate::storage::surreal::SurrealTransactionContext<'_>,
        seal: &crate::storage::surreal::resource_authority::CurrentConsumerSeal<'_>,
        operator: &crate::storage::surreal::TxCheckedRoleEvidence<'_>,
        validator: &crate::storage::surreal::TxCheckedRoleEvidence<'_>,
        input: NewModelLanePromotionDecision,
    ) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        let RoleConsumptionCommand::ResolvePromotion { selectors, input: captured, .. } = seal.command() else {
            return Err(ModelLaneError::AuthorityDenied("final promotion requires its captured final command".into()));
        };
        if !seal.matches_transaction(transaction) || captured != &input
            || self.access.exact_read_scope() != Some(seal.current_scope())
            || operator.consumer_scope() != seal.current_scope()
            || validator.consumer_scope() != seal.current_scope()
        {
            return Err(ModelLaneError::AuthorityDenied("final promotion transaction or current consumer differs".into()));
        }
        validate_final_promotion_authority_selectors(selectors, &input)?;
        operator.require_matches(transaction, seal.operation_id(), &selectors.operator)?;
        validator.require_matches(transaction, seal.operation_id(), &selectors.validator)?;
        operator.require_promotion_input(&input)?;
        validator.require_promotion_input(&input)?;
        self.promotion_provider(Some(transaction)).await?
            .put_current_promotion_consumption(transaction, seal, operator, validator).await?;
        self.record_promotion_decision_in_authorized_transaction(input, transaction, selectors, seal, operator, validator).await
    }

    pub(crate) async fn readback_promotion_decision(
        &self,
        publication: &crate::storage::surreal::resource_authority::RolePublicationGuard<'_>,
        operation_id: Uuid,
        expected: &ModelLanePromotionDecisionRecord,
    ) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        publication.require_unexpired()?;
        let exact = self.access.exact_read_scope().ok_or_else(||
            ModelLaneError::AuthorityDenied("final promotion readback requires complete configured scope".into()))?;
        if publication.operation_id() != operation_id || publication.current_scope() != exact {
            return Err(ModelLaneError::AuthorityDenied("final promotion readback differs from its protected command or current consumer".into()));
        }
        let scope = self.surreal_read_scope("protected final promotion readback")?;
        let provider = self.provider.get().ok_or_else(|| ModelLaneError::IntegrityViolation(
            "final promotion readback requires its initialized configured provider".into()))?;
        let before = provider.get(SurrealRecordKind::PromotionDecision, &expected.decision_id, &scope).await?
            .ok_or_else(|| ModelLaneError::IntegrityViolation("canonical committed promotion decision is unavailable".into()))?;
        provider.validate_event_link(SurrealRecordKind::PromotionDecision, &before, &scope).await?;
        let observed = surreal_promotion_record(before)?;
        validate_surreal_promotion_record_authority(&observed, exact)?;
        let after = provider.get(SurrealRecordKind::PromotionDecision, &expected.decision_id, &scope).await?
            .ok_or_else(|| ModelLaneError::IntegrityViolation("canonical committed promotion decision disappeared during readback".into()))?;
        let after = surreal_promotion_record(after)?;
        if &observed != expected || observed != after {
            return Err(ModelLaneError::IntegrityViolation("canonical promotion readback differs from the actual committed result".into()));
        }
        publication.require_unexpired()?;
        Ok(observed)
    }

    async fn record_promotion_decision_in_authorized_transaction(
        &self,
        input: NewModelLanePromotionDecision,
        transaction: &crate::storage::surreal::SurrealTransactionContext<'_>,
        selectors: &FinalPromotionAuthoritySelectors,
        seal: &crate::storage::surreal::resource_authority::CurrentConsumerSeal<'_>,
        operator: &crate::storage::surreal::TxCheckedRoleEvidence<'_>,
        validator: &crate::storage::surreal::TxCheckedRoleEvidence<'_>,
    ) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        let transaction = Some(transaction);
        let scope = self.surreal_read_scope("PromotionGate protected decision preparation")?;
        let exact_scope = self.access.exact_read_scope().ok_or_else(|| {
            ModelLaneError::AuthorityDenied(
                "PromotionGate requires complete account/principal/session/AccessSpace/workspace authority"
                    .into(),
            )
        })?;
        let mut input = input;
        let routing_graph = super::routing::ModelLaneRoutingGraph::for_policy(input.routing_policy);
        routing_graph
            .validate()
            .map_err(|error| ModelLaneError::InvalidInput(error.to_string()))?;
        input.diagnostic_payload = merge_diagnostic_payload(
            input.diagnostic_payload,
            json!({
                "routing_graph": routing_graph,
                "routing_graph_schema_id": super::routing::ModelLaneRoutingGraph::SCHEMA_ID,
            }),
        );
        validate_promotion_decision(&input)?;
        let provider = self.promotion_provider(transaction).await?;
        let prepared = self
            .prepare_promotion_decision_surreal(provider, &scope, exact_scope, input, transaction,
                &selectors.operator.expectation.subject)
            .await?;
        let positive_bindings_match = prepared.outcome != ModelLanePromotionOutcome::Approved
            || final_promotion_positive_binding_matches(selectors, &prepared.inner);
        let idempotency_term = format!("idempotency_key={}", prepared.idempotency_key);
        let existing = promotion_query!(transaction, provider, find_by_term, find_by_term_in_transaction,
                SurrealRecordKind::PromotionDecision,
                &idempotency_term,
                &scope,
            )
            .await?;
        if existing.len() > 1 {
            return Err(ModelLaneError::IntegrityViolation(format!(
                "PromotionGate idempotency_key {} resolves to multiple scoped records",
                prepared.idempotency_key
            )));
        }
        if let Some(existing) = existing.into_iter().next() {
            let existing = surreal_promotion_record(existing)?;
            validate_surreal_promotion_record_authority(&existing, exact_scope)?;
            if existing.canonical_decision_hash == prepared.canonical_decision_hash {
                if !positive_bindings_match {
                    return Err(ModelLaneError::AuthorityDenied("approved final promotion differs from its canonical role bindings".into()));
                }
                return Ok(existing);
            }
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "idempotency_key {} already belongs to canonical_decision_hash {}",
                prepared.idempotency_key, existing.canonical_decision_hash
            )));
        }
        if let Some(existing) = promotion_query!(transaction, provider, get, get_in_transaction,
                SurrealRecordKind::PromotionDecision,
                &prepared.decision_id,
                &scope,
            )
            .await?
        {
            let existing = surreal_promotion_record(existing)?;
            validate_surreal_promotion_record_authority(&existing, exact_scope)?;
            if existing.canonical_decision_hash == prepared.canonical_decision_hash {
                if !positive_bindings_match {
                    return Err(ModelLaneError::AuthorityDenied("approved final promotion differs from its canonical role bindings".into()));
                }
                return Ok(existing);
            }
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "decision_id {} already belongs to idempotency_key {}",
                prepared.decision_id, existing.idempotency_key
            )));
        }
        if !positive_bindings_match {
            return Err(ModelLaneError::AuthorityDenied("approved final promotion differs from its canonical role bindings".into()));
        }
        let mut event_payload: Value = serde_json::from_str(&scoped_surreal_event_payload(
            "hsk.model_lane_promotion_decision@1", &prepared, &scope)?)?;
        let (consumption_event_id, consumption_operation_id) = seal.current_promotion_consumption_reference()?;
        let payload = event_payload.as_object_mut().ok_or_else(|| ModelLaneError::IntegrityViolation("promotion scoped event payload is not an object".into()))?;
        payload.insert("promotion_consumption_event_id".into(), json!(consumption_event_id));
        payload.insert("promotion_consumption_operation_id".into(), json!(consumption_operation_id));
        let event_payload_json = serde_json::to_string(&event_payload)?;
        let record_json = serde_json::to_string(&prepared)?;
        let stored = seal.with_promotion_creation(&prepared, operator, validator, async {
            Ok(promotion_query!(transaction, provider, put_immutable, put_immutable_in_transaction,
                SurrealRecordKind::PromotionDecision,
                &prepared.decision_id,
                &prepared.run_id,
                &prepared.idempotency_key,
                record_json,
                promotion_search_terms(&prepared),
                event_payload_json,
                &scope,
            ).await?)
        }).await?;
        let record = surreal_promotion_record(stored)?;
        validate_surreal_promotion_record_authority(&record, exact_scope)?;
        Ok(record)
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_promotion_receipts(&self, run_id: &str, aggregate_type: &str, aggregate_id: &str)
        -> ModelLaneResult<Vec<crate::kernel::KernelEvent>> {
        require_token("run_id", run_id)?; require_token("aggregate_id", aggregate_id)?;
        if !matches!(aggregate_type, "promotion_decision" | "role_evidence_consumption") {
            return Err(ModelLaneError::InvalidInput("promotion receipt aggregate kind differs".into()));
        }
        let caller = crate::storage::surreal::current_record_user_scope()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        let storage = self.storage.clone(); let selected_run = run_id.to_owned();
        let kind = aggregate_type.to_owned(); let aggregate = aggregate_id.to_owned();
        self.with_routing_read_operation("fs.read", crate::storage::surreal::ContextCoordinationPurpose::PromotionDecisionRead,
            selected_run, String::new(), move || async move {
                Ok(storage.list_account_kernel_events_for_aggregate(&caller.session_token,
                    caller.channel_binding_hash.as_deref().ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?,
                    &kind, &aggregate).await?)
            }).await
    }

    pub async fn replay_promotion_decisions(
        &self, run_id: &str,
    ) -> ModelLaneResult<Vec<ModelLanePromotionDecisionRecord>> {
        require_token("run_id", run_id)?;
        let store = self.clone(); let selected_run = run_id.to_owned();
        self.with_routing_read_operation("fs.read", crate::storage::surreal::ContextCoordinationPurpose::PromotionDecisionRead,
            selected_run.clone(), String::new(), move || async move {
                let scope = store.surreal_read_scope("selected canonical PromotionGate replay")?;
                let exact = store.access.exact_read_scope().ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
                let provider = store.provider().await?;
                let rows = provider.list_run(SurrealRecordKind::PromotionDecision, &selected_run, &scope).await?;
                let mut records = Vec::with_capacity(rows.len());
                for row in rows {
                    provider.validate_event_link(SurrealRecordKind::PromotionDecision, &row, &scope).await?;
                    let record = surreal_promotion_record(row)?;
                    validate_surreal_promotion_record_authority(&record, exact)?;
                    if record.run_id != selected_run { return Err(ModelLaneError::IntegrityViolation("selected promotion run differs".into())); }
                    records.push(record);
                }
                // The table permission hides a changed decision. Its consumption is written first, in the same
                // transaction, so it still shows that a decision was recorded.
                for receipt in provider.list_run_receipts(SurrealRecordKind::RoleEvidenceConsumption, &selected_run, &scope).await? {
                    let (decision_id, idempotency_key) = promotion_consumption_decision(&receipt.event_payload_json)?;
                    // A retry under another decision_id or key returns the first decision, so one match is enough.
                    if !records.iter().any(|record| record.decision_id == decision_id || record.idempotency_key == idempotency_key) {
                        return Err(ModelLaneError::IntegrityViolation(
                            "a recorded promotion decision of this run is missing or differs from its receipt".into()));
                    }
                }
                Ok(records)
            }).await
    }

    pub async fn record_context_bundle_artifact_binding(
        &self,
        input: NewModelLaneContextBundleArtifactBinding,
    ) -> ModelLaneResult<ModelLaneContextBundleArtifactBindingRecord> {
        validate_context_bundle_artifact_binding(&input)?;
        let scope = self.surreal_write_scope("record ContextBundle artifact binding")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        provider.with_context_bundle_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::ArtifactBinding,
            input.run_id.clone(), Vec::new(), scope,
            move || async move { store.record_context_bundle_artifact_binding_in_transaction(input).await },
        ).await
    }

    async fn record_context_bundle_artifact_binding_in_transaction(
        &self,
        input: NewModelLaneContextBundleArtifactBinding,
    ) -> ModelLaneResult<ModelLaneContextBundleArtifactBindingRecord> {
        validate_context_bundle_artifact_binding(&input)?;
        let scope = self.surreal_write_scope("record ContextBundle artifact binding")?;
        let provider = self.provider().await?;
        let run_row = provider
            .get(SurrealRecordKind::Run, &input.run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {}", input.run_id)))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        surreal_run_record(run_row)?;
        let artifact_binding_hash = context_bundle_artifact_binding_hash(&input)?;
        let prepared = ModelLaneContextBundleArtifactBindingRecord {
            inner: input,
            artifact_binding_hash,
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
        };
        let existing = provider
            .find_by_term(
                SurrealRecordKind::ContextArtifact,
                &format!("idempotency_key={}", prepared.idempotency_key),
                &scope,
            )
            .await?;
        if existing.len() > 1 {
            return Err(ModelLaneError::AmbiguousLookup(format!(
                "ContextBundle artifact idempotency_key {}",
                prepared.idempotency_key
            )));
        }
        if let Some(existing) = existing.into_iter().next() {
            provider
                .validate_event_link(SurrealRecordKind::ContextArtifact, &existing, &scope)
                .await?;
            let existing = surreal_context_bundle_artifact_record(existing)?;
            if existing.artifact_binding_hash == prepared.artifact_binding_hash {
                return Ok(existing);
            }
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "idempotency_key {} already belongs to artifact_binding_hash {}",
                prepared.idempotency_key, existing.artifact_binding_hash
            )));
        }
        let stored = provider
            .put_context_immutable(
                SurrealRecordKind::ContextArtifact,
                &prepared.artifact_binding_id,
                &prepared.run_id,
                &prepared.idempotency_key,
                serde_json::to_string(&prepared)?,
                context_bundle_artifact_search_terms(&prepared),
                scoped_surreal_event_payload(
                    "hsk.model_lane_context_bundle_artifact@1",
                    &prepared,
                    &scope,
                )?,
                &scope,
            )
            .await?;
        provider
            .validate_event_link(SurrealRecordKind::ContextArtifact, &stored, &scope)
            .await?;
        let stored = surreal_context_bundle_artifact_record(stored)?;
        if stored.artifact_binding_hash != prepared.artifact_binding_hash {
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "artifact_binding_id {} already belongs to another immutable binding",
                prepared.artifact_binding_id
            )));
        }
        Ok(stored)
    }

    pub async fn record_context_bundle_handoff(
        &self,
        input: NewModelLaneContextBundleHandoff,
    ) -> ModelLaneResult<ModelLaneContextBundleHandoffRecord> {
        validate_context_bundle_handoff(&input)?;
        let scope = self.surreal_write_scope("record ContextBundle handoff")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        provider.with_context_bundle_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::Handoff,
            input.run_id.clone(), vec![input.downstream_lane_id.clone(), input.source_lane_id.clone()], scope,
            move || async move { store.record_context_bundle_handoff_in_transaction(input).await },
        ).await
    }

    async fn record_context_bundle_handoff_in_transaction(
        &self,
        input: NewModelLaneContextBundleHandoff,
    ) -> ModelLaneResult<ModelLaneContextBundleHandoffRecord> {
        validate_context_bundle_handoff(&input)?;
        let scope = self.surreal_write_scope("record ContextBundle handoff")?;
        let provider = self.provider().await?;
        let prepared = self
            .prepare_context_bundle_handoff_surreal(provider, &scope, input)
            .await?;
        let existing = provider
            .find_by_term(
                SurrealRecordKind::ContextHandoff,
                &format!("idempotency_key={}", prepared.idempotency_key),
                &scope,
            )
            .await?;
        if existing.len() > 1 {
            return Err(ModelLaneError::AmbiguousLookup(format!(
                "ContextBundle handoff idempotency_key {}",
                prepared.idempotency_key
            )));
        }
        if let Some(existing) = existing.into_iter().next() {
            provider
                .validate_event_link(SurrealRecordKind::ContextHandoff, &existing, &scope)
                .await?;
            let existing = surreal_context_bundle_handoff_record(existing)?;
            if existing.context_bundle_hash == prepared.context_bundle_hash {
                return Ok(existing);
            }
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "idempotency_key {} already belongs to context_bundle_hash {}",
                prepared.idempotency_key, existing.context_bundle_hash
            )));
        }
        // An ended lane receives no new handoff. The repeat of a stored one was answered above.
        let downstream_lane_id = &prepared.downstream_lane_id;
        let downstream = provider.get(SurrealRecordKind::Lane, downstream_lane_id, &scope).await?
            .map(surreal_lane_record).transpose()?;
        if downstream.is_none_or(|lane| lane_has_ended(&lane)) {
            return Err(ModelLaneError::NotFound(format!("lane_id {downstream_lane_id}")));
        }
        let stored = provider
            .put_context_immutable(
                SurrealRecordKind::ContextHandoff,
                &prepared.handoff_id,
                &prepared.run_id,
                &prepared.idempotency_key,
                serde_json::to_string(&prepared)?,
                context_bundle_handoff_search_terms(&prepared),
                scoped_surreal_event_payload(
                    "hsk.model_lane_context_bundle_handoff@1",
                    &prepared,
                    &scope,
                )?,
                &scope,
            )
            .await?;
        provider
            .validate_event_link(SurrealRecordKind::ContextHandoff, &stored, &scope)
            .await?;
        let stored = surreal_context_bundle_handoff_record(stored)?;
        if stored.context_bundle_hash != prepared.context_bundle_hash {
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "handoff_id {} already belongs to another immutable handoff",
                prepared.handoff_id
            )));
        }
        Ok(stored)
    }

    pub async fn consume_context_bundle_for_downstream(
        &self,
        run_id: &str,
        context_bundle_id: &str,
        downstream_lane_id: &str,
    ) -> ModelLaneResult<ModelLaneDownstreamContextBundle> {
        require_token("run_id", run_id)?;
        require_token("context_bundle_id", context_bundle_id)?;
        require_token("downstream_lane_id", downstream_lane_id)?;
        require_exact_context_bundle_read_scope(&self.access)?;
        let scope = self.surreal_read_scope("consume ContextBundle for downstream")?;
        crate::storage::surreal::current_record_user_scope()
            .ok_or(SurrealStorageError::TransactionAuthorityRequired)?;
        let provider = self.provider().await?.clone();
        // An absent domain cannot acquire a guard. Reject it before the busy loop,
        // then reread both records and verify their event links under the guards.
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::Consume,
            async {
                provider
                    .get(SurrealRecordKind::Run, run_id, &scope)
                    .await?
                    .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {run_id}")))?;
                let lane =
                    Self::read_downstream_lane(&provider, &scope, downstream_lane_id).await?;
                require_equal("downstream.run_id", &lane.run_id, "run_id", run_id)
            },
        )
        .await?;
        let store = self.clone();
        let run = run_id.to_owned();
        let bundle = context_bundle_id.to_owned();
        let downstream = downstream_lane_id.to_owned();
        provider.with_context_bundle_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::Consume,
            run.clone(), vec![downstream.clone()], scope,
            move || async move { store.consume_context_bundle_for_downstream_in_transaction(&run, &bundle, &downstream).await },
        ).await
    }

    async fn read_downstream_lane(
        provider: &SurrealModelLaneStore,
        scope: &SurrealModelLaneScope,
        downstream_lane_id: &str,
    ) -> ModelLaneResult<SurrealModelLaneRecord> {
        if let Some(row) = provider.get(SurrealRecordKind::Lane, downstream_lane_id, scope).await? {
            // An ended lane consumes nothing any more.
            if !lane_has_ended(&surreal_lane_record(row.clone())?) {
                return Ok(row);
            }
        }
        Err(ModelLaneError::InvalidInput(format!(
            "downstream_lane_id {downstream_lane_id} is not replayable: lane_id {downstream_lane_id}"
        )))
    }

    async fn consume_context_bundle_for_downstream_in_transaction(
        &self,
        run_id: &str,
        context_bundle_id: &str,
        downstream_lane_id: &str,
    ) -> ModelLaneResult<ModelLaneDownstreamContextBundle> {
        require_token("run_id", run_id)?;
        require_token("context_bundle_id", context_bundle_id)?;
        require_token("downstream_lane_id", downstream_lane_id)?;
        require_exact_context_bundle_read_scope(&self.access)?;
        let scope = self.surreal_read_scope("consume ContextBundle for downstream")?;
        let provider = self.provider().await?;
        let run_row = provider
            .get(SurrealRecordKind::Run, run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {run_id}")))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        let run = surreal_run_record(run_row)?;
        require_equal("run.run_id", &run.run_id, "run_id", run_id)?;
        let lane_row = Self::read_downstream_lane(provider, &scope, downstream_lane_id).await?;
        provider
            .validate_event_link(SurrealRecordKind::Lane, &lane_row, &scope)
            .await?;
        let lane = surreal_lane_record(lane_row)?;
        require_equal("downstream.run_id", &lane.run_id, "run_id", run_id)?;
        let mut records =
            Self::read_context_handoffs(provider, &scope, run_id, context_bundle_id).await?;
        records.retain(|record| record.downstream_lane_id == downstream_lane_id);
        if records.is_empty() {
            return Err(ModelLaneError::InvalidInput(format!(
                "context_bundle_id {context_bundle_id} has no replayable handoffs for downstream_lane_id {downstream_lane_id}"
            )));
        }
        for record in &records {
            let validated = self
                .prepare_context_bundle_handoff_surreal(provider, &scope, record.inner.clone())
                .await?;
            if validated.context_bundle_hash != record.context_bundle_hash {
                return Err(ModelLaneError::IntegrityViolation(format!(
                    "ContextBundle handoff {} hash does not match durable authority",
                    record.handoff_id
                )));
            }
        }
        Ok(build_downstream_context_bundle(
            run_id,
            context_bundle_id,
            downstream_lane_id,
            records,
        )?)
    }

    pub async fn replay_context_bundle_handoffs(
        &self,
        run_id: &str,
        context_bundle_id: &str,
    ) -> ModelLaneResult<Vec<ModelLaneContextBundleHandoffRecord>> {
        require_token("run_id", run_id)?;
        require_token("context_bundle_id", context_bundle_id)?;
        require_exact_context_bundle_read_scope(&self.access)?;
        let scope = self.surreal_read_scope("replay ContextBundle handoffs")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        let run = run_id.to_owned();
        let bundle = context_bundle_id.to_owned();
        provider.with_context_bundle_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::Consume,
            run.clone(), Vec::new(), scope,
            move || async move { store.replay_context_bundle_handoffs_in_transaction(&run, &bundle).await },
        ).await
    }

    async fn replay_context_bundle_handoffs_in_transaction(
        &self,
        run_id: &str,
        context_bundle_id: &str,
    ) -> ModelLaneResult<Vec<ModelLaneContextBundleHandoffRecord>> {
        require_token("run_id", run_id)?;
        require_token("context_bundle_id", context_bundle_id)?;
        require_exact_context_bundle_read_scope(&self.access)?;
        let scope = self.surreal_read_scope("replay ContextBundle handoffs")?;
        let provider = self.provider().await?;
        let records =
            Self::read_context_handoffs(provider, &scope, run_id, context_bundle_id).await?;
        for record in &records {
            let validated = self
                .prepare_context_bundle_handoff_surreal(provider, &scope, record.inner.clone())
                .await?;
            if validated.context_bundle_hash != record.context_bundle_hash {
                return Err(ModelLaneError::IntegrityViolation(format!(
                    "ContextBundle handoff {} hash does not match durable authority",
                    record.handoff_id
                )));
            }
        }
        Ok(records)
    }

    async fn read_context_handoffs(
        provider: &SurrealModelLaneStore,
        scope: &SurrealModelLaneScope,
        run_id: &str,
        context_bundle_id: &str,
    ) -> ModelLaneResult<Vec<ModelLaneContextBundleHandoffRecord>> {
        let mut records = Vec::new();
        for stored in provider
            .list_run(SurrealRecordKind::ContextHandoff, run_id, scope)
            .await?
        {
            provider
                .validate_event_link(SurrealRecordKind::ContextHandoff, &stored, scope)
                .await?;
            let record = surreal_context_bundle_handoff_record(stored)?;
            if record.context_bundle_id == context_bundle_id {
                records.push(record);
            }
        }
        provider
            .validate_context_handoff_membership(run_id, context_bundle_id, scope, &records)
            .await?;
        Ok(records)
    }

    async fn prepare_context_bundle_handoff_surreal(
        &self,
        provider: &SurrealModelLaneStore,
        scope: &SurrealModelLaneScope,
        input: NewModelLaneContextBundleHandoff,
    ) -> ModelLaneResult<ModelLaneContextBundleHandoffRecord> {
        let run_row = provider
            .get(SurrealRecordKind::Run, &input.run_id, scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {}", input.run_id)))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, scope)
            .await?;
        surreal_run_record(run_row)?;

        let downstream_row = provider
            .get(SurrealRecordKind::Lane, &input.downstream_lane_id, scope)
            .await?
            .ok_or_else(|| {
                ModelLaneError::NotFound(format!("lane_id {}", input.downstream_lane_id))
            })?;
        provider
            .validate_event_link(SurrealRecordKind::Lane, &downstream_row, scope)
            .await?;
        let downstream_lane = surreal_lane_record(downstream_row)?;
        require_equal(
            "handoff.run_id",
            &input.run_id,
            "downstream.run_id",
            &downstream_lane.run_id,
        )?;

        let source_row = provider
            .get(SurrealRecordKind::Message, &input.source_message_id, scope)
            .await?
            .ok_or_else(|| {
                ModelLaneError::InvalidInput(format!(
                    "source_message_id {} is not replayable",
                    input.source_message_id
                ))
            })?;
        provider
            .validate_event_link(SurrealRecordKind::Message, &source_row, scope)
            .await?;
        let source = surreal_message_record(source_row)?;
        self.validate_surreal_stored_message_authority(&source, scope)
            .await?;

        let source_lane_row = provider
            .get(SurrealRecordKind::Lane, &source.from_lane_id, scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("lane_id {}", source.from_lane_id)))?;
        provider
            .validate_event_link(SurrealRecordKind::Lane, &source_lane_row, scope)
            .await?;
        let source_lane = surreal_lane_record(source_lane_row)?;
        for (left_name, left, right_name, right) in [
            (
                "handoff.run_id",
                input.run_id.as_str(),
                "source_lane.run_id",
                source_lane.run_id.as_str(),
            ),
            (
                "handoff.run_id",
                input.run_id.as_str(),
                "source.run_id",
                source.run_id.as_str(),
            ),
            (
                "handoff.source_lane_id",
                input.source_lane_id.as_str(),
                "source.from_lane_id",
                source.from_lane_id.as_str(),
            ),
            (
                "handoff.artifact_ref",
                input.artifact_ref.as_str(),
                "source.payload_ref",
                source.payload_ref.as_str(),
            ),
            (
                "handoff.artifact_sha256",
                input.artifact_sha256.as_str(),
                "source.payload_sha256",
                source.payload_sha256.as_str(),
            ),
            (
                "handoff.content_hash",
                input.content_hash.as_str(),
                "source.payload_sha256",
                source.payload_sha256.as_str(),
            ),
        ] {
            require_equal(left_name, left, right_name, right)?;
        }

        let artifact = self
            .context_bundle_artifact_by_ref_surreal(
                provider,
                scope,
                &input.run_id,
                &input.artifact_ref,
            )
            .await?
            .ok_or_else(|| {
                ModelLaneError::InvalidInput(format!(
                    "artifact_ref {} is not backed by exact-scope ArtifactStore/EventLedger authority",
                    input.artifact_ref
                ))
            })?;
        if context_bundle_artifact_binding_hash(&artifact.inner)? != artifact.artifact_binding_hash
        {
            return Err(ModelLaneError::IntegrityViolation(format!(
                "ContextBundle artifact {} hash does not match durable authority",
                artifact.artifact_binding_id
            )));
        }
        require_equal(
            "handoff.artifact_sha256",
            &input.artifact_sha256,
            "artifact_binding.artifact_sha256",
            &artifact.artifact_sha256,
        )?;
        require_equal(
            "handoff.content_hash",
            &input.content_hash,
            "artifact_binding.content_hash",
            &artifact.content_hash,
        )?;
        require_equal(
            "handoff.source_kind",
            input.source_kind.as_str(),
            "source.kind",
            ModelLaneHandoffSourceKind::from_message_kind(&source.kind).as_str(),
        )?;
        require_equal(
            "handoff.authority_state",
            input.authority_state.as_str(),
            "source.authority",
            source.authority.as_str(),
        )?;

        self.validate_context_bundle_crdt_metadata_surreal(provider, scope, &input, &source)
            .await?;
        let cloud_downstream = downstream_lane.runtime_binding == RuntimeBinding::Cloud
            || matches!(
                downstream_lane.provider_kind,
                ModelLaneProviderKind::OpenAi | ModelLaneProviderKind::Anthropic
            );
        if cloud_downstream && input.memory_pack_refs.is_empty() {
            return Err(ModelLaneError::InvalidInput(
                "cloud downstream handoff requires explicit cloud_safe MemoryPack refs".into(),
            ));
        }
        if cloud_downstream
            && input
                .memory_pack_refs
                .iter()
                .any(|memory_pack| !memory_pack.cloud_safe)
        {
            return Err(ModelLaneError::InvalidInput(
                "cloud downstream handoff requires every MemoryPack ref to be cloud_safe".into(),
            ));
        }
        if cloud_downstream
            && input
                .memory_pack_refs
                .iter()
                .any(|memory_pack| memory_pack.classification == "local_only_context")
        {
            return Err(ModelLaneError::InvalidInput(
                "cloud downstream handoff cannot use local_only_context MemoryPack refs".into(),
            ));
        }
        let context_bundle_hash = context_bundle_handoff_hash(&input)?;
        Ok(ModelLaneContextBundleHandoffRecord {
            inner: input,
            context_bundle_hash,
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
        })
    }

    async fn validate_context_bundle_crdt_metadata_surreal(
        &self,
        provider: &SurrealModelLaneStore,
        scope: &SurrealModelLaneScope,
        input: &NewModelLaneContextBundleHandoff,
        source: &ModelLaneMessageRecord,
    ) -> ModelLaneResult<()> {
        let source_has_crdt =
            source.crdt_proposal_ref.is_some() || source.crdt_update_ref.is_some();
        if !source_has_crdt {
            if input.crdt_payload.is_some() {
                return Err(crdt_authority_denied(
                    "non-CRDT ContextBundle source message cannot acquire CRDT authority in handoff metadata",
                ));
            }
            return Ok(());
        }
        let crdt = input.crdt_payload.as_ref().ok_or_else(|| {
            ModelLaneError::InvalidInput(
                "CRDT ModelLaneMessage handoff requires crdt_payload metadata".into(),
            )
        })?;
        let binding = source.crdt_authority_binding.as_ref().ok_or_else(|| {
            crdt_authority_denied(
                "CRDT ContextBundle source message is missing its durable lane authority binding",
            )
        })?;
        let update = provider
            .crdt_update_by_ref(&crdt.update_bytes_ref, scope)
            .await?
            .ok_or_else(|| {
                crdt_authority_denied(format!(
                    "CRDT update ref {} is not exact-scope durable authority",
                    crdt.update_bytes_ref
                ))
            })?;
        validate_surreal_crdt_update_row(&update, scope)?;
        for (field, actual, expected) in [
            (
                "crdt_payload.workspace_id",
                crdt.workspace_id.as_str(),
                binding.workspace_id.as_str(),
            ),
            (
                "crdt_payload.document_id",
                crdt.document_id.as_str(),
                binding.document_id.as_str(),
            ),
            (
                "crdt_payload.actor_id",
                crdt.actor_id.as_str(),
                binding.actor_id.as_str(),
            ),
            (
                "crdt_payload.actor_kind",
                crdt.actor_kind.as_str(),
                binding.actor_kind.as_str(),
            ),
            (
                "crdt_payload.lane_id",
                crdt.lane_id.as_str(),
                binding.lane_id.as_str(),
            ),
            (
                "crdt_payload.crdt_site_id",
                crdt.crdt_site_id.as_str(),
                binding.crdt_site_id.as_str(),
            ),
            (
                "crdt_payload.update_bytes_ref",
                crdt.update_bytes_ref.as_str(),
                binding.update_bytes_ref.as_str(),
            ),
            (
                "crdt_payload.base_snapshot_ref",
                crdt.base_snapshot_ref.as_str(),
                binding.base_snapshot_ref.as_str(),
            ),
            (
                "crdt_payload.state_vector",
                crdt.state_vector.as_str(),
                binding.state_vector.as_str(),
            ),
            (
                "crdt_payload.materialized_projection_hash",
                crdt.materialized_projection_hash.as_str(),
                binding.materialized_projection_hash.as_str(),
            ),
            (
                "crdt_payload.update_sha256",
                crdt.update_sha256.as_str(),
                update.update_sha256.as_str(),
            ),
        ] {
            require_equal(field, actual, "persisted CRDT authority", expected)?;
        }
        if crdt.update_seq != binding.update_seq || crdt.update_seq != update.update_seq {
            return Err(crdt_authority_denied(format!(
                "crdt_payload.update_seq={} does not match persisted update_seq",
                crdt.update_seq
            )));
        }
        let expected_promotion_gate_ref = format!(
            "promotion-gate://model-lane-message/{}",
            input.source_message_id
        );
        require_equal(
            "crdt_payload.promotion_gate_ref",
            &crdt.promotion_gate_ref,
            "source message promotion gate",
            &expected_promotion_gate_ref,
        )?;
        let expected_validation_runner_ref =
            format!("eventledger://{}", update.event_ledger_event_id);
        require_equal(
            "crdt_payload.validation_runner_ref",
            &crdt.validation_runner_ref,
            "persisted CRDT EventLedger evidence",
            &expected_validation_runner_ref,
        )?;
        let replay = &crdt.replay_metadata;
        if replay.get("format").and_then(Value::as_str) != Some("yjs_update_v1")
            || update.replay_encoding != "yjs-update-v1"
            || replay.get("replay_order_key").and_then(Value::as_str)
                != Some(update.replay_order_key.as_str())
            || replay.get("schema_version").and_then(Value::as_str)
                != Some(update.replay_schema_version.as_str())
        {
            return Err(crdt_authority_denied(
                "crdt_payload replay metadata disagrees with persisted Yjs authority",
            ));
        }
        let persisted_dependencies = update
            .dependency_update_ids
            .iter()
            .map(|value| Value::String(value.clone()))
            .collect::<Vec<_>>();
        if replay
            .get("dependency_update_ids")
            .and_then(Value::as_array)
            != Some(&persisted_dependencies)
        {
            return Err(crdt_authority_denied(
                "crdt_payload dependency_update_ids disagree with persisted Yjs authority",
            ));
        }
        Ok(())
    }

    fn require_routing_source_read(&self, run_id: &str) -> ModelLaneResult<SurrealModelLaneScope> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let scope = self.surreal_read_scope("routing canonical source read")?;
        let original = crate::storage::surreal::current_record_user_scope()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        let subject = crate::storage::surreal::current_model_lane_subject()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        let selected_write = crate::storage::surreal::resource_authority::current_routing_original_sources()
            .is_some_and(|sources| sources.run_id() == run_id && sources.action() == original.action
                && matches!(original.action, ResourceAction::Create | ResourceAction::Update)
                && original.capability_id == "fs.write");
        if !((original.action == ResourceAction::Read && original.capability_id == "fs.read")
            || selected_write)
            || original.grant_id.is_none() || original.session_id != scope.authenticated_session_id
            || original.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
            || subject.kind != ResourceKind::Workspace || subject.external_id != scope.workspace_id {
            return Err(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired.into());
        }
        Ok(scope)
    }

    pub(crate) async fn routing_selecting_decision(
        &self, run_id: &str, decision_id: &str,
    ) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        let scope = self.require_routing_source_read(run_id)?;
        let sources = crate::storage::surreal::resource_authority::current_routing_original_sources()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
        if sources.run_id() != run_id || sources.selecting_decision_id() != Some(decision_id)
            || !self.provider().await?.routing_operation_is_guarded(&sources) {
            return Err(ModelLaneError::AuthorityDenied("routing selecting decision is outside owned closure".into()));
        }
        let provider = self.provider().await?;
        let row = provider.get(SurrealRecordKind::PromotionDecision, decision_id, &scope).await?
            .ok_or_else(|| ModelLaneError::NotFound("routing selecting decision".into()))?;
        provider.validate_event_link(SurrealRecordKind::PromotionDecision, &row, &scope).await?;
        let record = surreal_promotion_record(row)?;
        if record.run_id != run_id {
            return Err(ModelLaneError::AuthorityDenied("routing selecting decision run differs".into()));
        }
        validate_surreal_promotion_record_authority(&record, self.access.exact_read_scope()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?)?;
        Ok(record)
    }

    pub(crate) async fn routing_launch_run(
        &self, run_id: &str, execution_id: &str, decision_id: &str, input_ref: &str,
    ) -> ModelLaneResult<(ModelLaneRunRecord, Vec<super::routing::ModelLaneRoutingStageLaunchPlan>)> {
        use crate::storage::surreal::resource_authority::{ResourceAction, current_routing_original_sources};
        let action = crate::storage::surreal::current_record_user_scope()
            .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?.action;
        let store = self.clone(); let selected_run = run_id.to_owned(); let selected_decision = decision_id.to_owned();
        let read = move || async move {
            let scope = store.require_routing_source_read(&selected_run)?;
            let sources = current_routing_original_sources()
                .ok_or(crate::storage::surreal::SurrealStorageError::TransactionAuthorityRequired)?;
            let provider = store.provider().await?;
            if !provider.routing_operation_is_guarded(&sources) {
                return Err(ModelLaneError::AuthorityDenied("routing launch preflight requires owned selected run".into()));
            }
            let row = provider.get(SurrealRecordKind::Run, &selected_run, &scope).await?
                .ok_or_else(|| ModelLaneError::NotFound("routing launch canonical run".into()))?;
            provider.validate_event_link(SurrealRecordKind::Run, &row, &scope).await?;
            let run = surreal_run_record(row)?;
            let decision = store.routing_selecting_decision(&selected_run, &selected_decision).await?;
            let graph = super::routing::ModelLaneRoutingGraph::for_policy(decision.routing_policy);
            super::routing_execution::validate_launch_plan(&graph, &decision.routing_launch_plan)
                .map_err(ModelLaneError::InvalidInput)?;
            if decision.outcome != ModelLanePromotionOutcome::Approved
                || decision.trace_id != run.trace_id
                || decision.coordinator_session_id != run.coordinator_session_id
                || decision.owner_session != run.owner_session {
                return Err(ModelLaneError::AuthorityDenied("routing launch decision differs from canonical run".into()));
            }
            Ok((run, decision.routing_launch_plan.clone()))
        };
        match action {
            ResourceAction::Create => self.with_routing_creation(run_id.to_owned(), execution_id.to_owned(),
                decision_id.to_owned(), input_ref.to_owned(), read).await,
            ResourceAction::Update => self.with_routing_transition(execution_id.to_owned(), false, read).await,
            _ => Err(ModelLaneError::AuthorityDenied("routing launch preflight requires original Create or Update".into())),
        }
    }

    /// A lane that changed between the read of its row and of its event: not definite, so the caller
    /// reads again.
    pub(crate) fn routing_stage_lane_changed(lane_id: &str) -> ModelLaneError {
        ModelLaneError::Storage(StorageError::Database(format!(
            "lane_id {lane_id} changed while it was read"
        )))
    }

    /// The stored lane of a routing stage that is about to launch, whichever Create grant it is bound to.
    ///
    /// It is read under the caller's Update: a Create sees a lane that has ended or restarted only when it
    /// is the one of its first launch, and the lookup can return another. `None` means that the lane was
    /// never stored. A row that only the login's Create sees is an error and never `None`.
    pub(crate) async fn routing_stage_lane(
        &self,
        run_id: &str,
        lane_id: &str,
    ) -> ModelLaneResult<Option<RoutingStageLane>> {
        use crate::storage::surreal::{
            resource_authority::{with_routing_original_sources, ResourceAction},
            with_model_lane_operation, ContextCoordinationPurpose,
        };
        let capture = |source_create| {
            self.storage.capture_routing_original_sources(
                self,
                ResourceAction::Update,
                "fs.write",
                run_id.to_owned(),
                String::new(),
                None,
                None,
                source_create,
            )
        };
        let sources = capture(false).await?;
        let worker = sources.clone();
        let purpose = ContextCoordinationPurpose::RoutingTransition;
        let read = with_model_lane_operation(purpose, async move {
            worker.revalidate().await?;
            let scope = self.surreal_read_scope("routing stage lane")?;
            let provider = self.provider().await?;
            let Some(row) = provider
                .get(SurrealRecordKind::Lane, lane_id, &scope)
                .await?
            else {
                return Ok(None);
            };
            if let Err(error) = provider
                .validate_event_link(SurrealRecordKind::Lane, &row, &scope)
                .await
            {
                // The row and its event are two reads, and the lane can end in between.
                let current = provider
                    .get(SurrealRecordKind::Lane, lane_id, &scope)
                    .await?;
                if current.is_none_or(|current| current.event_id != row.event_id) {
                    return Err(Self::routing_stage_lane_changed(lane_id));
                }
                return Err(error.into());
            }
            if row.run_id != run_id {
                return Err(ModelLaneError::IdempotencyConflict(format!(
                    "lane_id {lane_id} belongs to another run"
                )));
            }
            let launch_grant = provider.lane_event_grant(&row).await?;
            let lane = surreal_lane_record(row)?;
            let cloud = is_cloud_lane_record(&lane);
            worker.revalidate().await?;
            Ok::<_, ModelLaneError>(Some(RoutingStageLane {
                lane,
                cloud,
                launch_grant,
            }))
        });
        if let Some(stored) = with_routing_original_sources(sources, read).await? {
            return Ok(Some(stored));
        }
        let sources = capture(true).await?;
        let create = sources.create_scope()?;
        let worker = sources.clone();
        let read = with_model_lane_operation(ContextCoordinationPurpose::LaneCreate, async move {
            worker.revalidate().await?;
            let scope = self.surreal_read_scope("routing stage lane")?;
            let row = self
                .provider()
                .await?
                .get(SurrealRecordKind::Lane, lane_id, &scope)
                .await?;
            worker.revalidate().await?;
            match row {
                None => Ok(None),
                Some(row) if row.run_id != run_id => Err(ModelLaneError::IdempotencyConflict(
                    format!("lane_id {lane_id} belongs to another run"),
                )),
                Some(_) => Err(Self::routing_stage_lane_changed(lane_id)),
            }
        });
        self.storage
            .with_record_user_scope(create, with_routing_original_sources(sources, read))
            .await
    }

    /// Refuses the restart of an ended lane unless `grant_id`, the grant of its first launch, is still live
    /// for this principal and login session: the database shows such a lane only to a Create under exactly
    /// that grant. No other grant is tried.
    pub(crate) async fn require_lane_launch_grant(
        &self,
        lane_id: &str,
        grant_id: &str,
    ) -> ModelLaneResult<()> {
        use crate::storage::surreal::{
            current_record_user_scope,
            resource_authority::{
                with_captured_routing_original_sources, RecordUserScope, ResourceAction,
            },
            with_model_lane_operation, ContextCoordinationPurpose, SurrealStorageError,
        };
        let original =
            current_record_user_scope().ok_or(SurrealStorageError::TransactionAuthorityRequired)?;
        let create = RecordUserScope {
            grant_id: Some(grant_id.to_owned()),
            action: ResourceAction::Create,
            ..original
        };
        let read = with_model_lane_operation(ContextCoordinationPurpose::LaneCreate, async {
            let scope = self.surreal_read_scope("routing stage lane grant")?;
            let row = self
                .provider()
                .await?
                .get(SurrealRecordKind::Lane, lane_id, &scope)
                .await?;
            Ok::<_, ModelLaneError>(row.is_some())
        });
        let visible = self
            .storage
            .with_record_user_scope(create, with_captured_routing_original_sources(None, read))
            .await?;
        if visible {
            Ok(())
        } else {
            Err(ModelLaneError::launch_grant_refused())
        }
    }

    pub(crate) async fn routing_source_replay(&self, run_id: &str) -> ModelLaneResult<ModelLaneReplay> {
        require_token("run_id", run_id)?;
        self.require_routing_source_read(&run_id)?;
        if let Some(sources) = crate::storage::surreal::resource_authority::current_routing_original_sources() {
            if sources.run_id() == run_id && self.provider().await?.routing_operation_is_guarded(&sources) {
                return self.replay_run_source(run_id).await;
            }
        }
        let store = self.clone();
        let run_id = run_id.to_owned();
        let read = self.storage.with_authenticated_transaction(uuid::Uuid::now_v7(), move |_| Box::pin(async move {
            store.require_routing_source_read(&run_id)?;
            let replay = store.replay_run_source(&run_id).await?;
            store.require_routing_source_read(&run_id)?;
            Ok(replay)
        }));
        if crate::storage::surreal::current_record_user_scope()
            .is_some_and(|scope| scope.action == crate::storage::surreal::resource_authority::ResourceAction::Read) {
            crate::storage::surreal::with_model_lane_operation(
                crate::storage::surreal::ContextCoordinationPurpose::SourceRead, read).await
        } else {
            // Create retains its actual producer purpose and its closed dependency rules.
            read.await
        }
    }

    pub(crate) async fn routing_artifact_by_ref(
        &self, run_id: &str, artifact_ref: &str,
    ) -> ModelLaneResult<Option<ModelLaneContextBundleArtifactBindingRecord>> {
        require_token("run_id", run_id)?;
        require_token("artifact_ref", artifact_ref)?;
        let scope = self.require_routing_source_read(&run_id)?;
        let provider = self.provider().await?.clone();
        if let Some(sources) = crate::storage::surreal::resource_authority::current_routing_original_sources() {
            if sources.run_id() == run_id && provider.routing_operation_is_guarded(&sources) {
                return self.context_bundle_artifact_by_ref_surreal(&provider, &scope, run_id, artifact_ref).await;
            }
        }
        let store = self.clone();
        let run_id = run_id.to_owned();
        let artifact_ref = artifact_ref.to_owned();
        let read = self.storage.with_authenticated_transaction(uuid::Uuid::now_v7(), move |_| Box::pin(async move {
            store.require_routing_source_read(&run_id)?;
            let artifact = store.context_bundle_artifact_by_ref_surreal(
                &provider, &scope, &run_id, &artifact_ref).await?;
            store.require_routing_source_read(&run_id)?;
            Ok(artifact)
        }));
        if crate::storage::surreal::current_record_user_scope()
            .is_some_and(|scope| scope.action == crate::storage::surreal::resource_authority::ResourceAction::Read) {
            crate::storage::surreal::with_model_lane_operation(
                crate::storage::surreal::ContextCoordinationPurpose::SourceRead, read).await
        } else {
            read.await
        }
    }

    async fn context_bundle_artifact_by_ref_surreal(
        &self,
        provider: &SurrealModelLaneStore,
        scope: &SurrealModelLaneScope,
        run_id: &str,
        artifact_ref: &str,
    ) -> ModelLaneResult<Option<ModelLaneContextBundleArtifactBindingRecord>> {
        let mut matches = Vec::new();
        for stored in provider
            .find_by_term(
                SurrealRecordKind::ContextArtifact,
                &format!("artifact_ref={artifact_ref}"),
                scope,
            )
            .await?
        {
            if stored.run_id != run_id {
                continue;
            }
            provider
                .validate_event_link(SurrealRecordKind::ContextArtifact, &stored, scope)
                .await?;
            let record = surreal_context_bundle_artifact_record(stored)?;
            if record.artifact_ref == artifact_ref {
                matches.push(record);
            }
        }
        if matches.len() > 1 {
            return Err(ModelLaneError::AmbiguousLookup(format!(
                "ContextBundle artifact_ref {artifact_ref} in run {run_id}"
            )));
        }
        Ok(matches.pop())
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_end_cloud_lane_without_workspace_fence(
        &self,
        lane_id: &str,
        status: ModelLaneStatus,
        reason: &str,
    ) -> (bool, ModelLaneResult<ModelLaneRecord>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let hit = std::sync::Arc::new(AtomicBool::new(false));
        let result = CLOUD_COMPLETION_WITHOUT_WORKSPACE
            .scope(
                hit.clone(),
                self.record_lane_terminal_status(lane_id, status, reason),
            )
            .await;
        (hit.load(Ordering::Acquire), result)
    }

    /// Test seam: sends a raw ending of a cloud lane past the Rust terminal guard, so the database alone
    /// decides. It runs under the caller's signed-in Create operation and the production transaction and
    /// fences, and supplies no authority. The record is otherwise the one the schema demands.
    #[cfg(feature = "test-utils")]
    pub async fn test_end_cloud_lane_without_rust_check(
        &self,
        lane_id: &str,
        status: &str,
        reason: &str,
    ) -> ModelLaneResult<()> {
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::LaneCreate,
            async {
                let scope = self.surreal_write_scope("test_end_cloud_lane_without_rust_check")?;
                let provider = self.provider().await?.clone();
                let row = provider
                    .get(SurrealRecordKind::Lane, lane_id, &scope)
                    .await?
                    .ok_or_else(|| ModelLaneError::NotFound("cloud lane".into()))?;
                let mut record: Value = serde_json::from_str(&row.record_json)?;
                let version = row.event_stream_version;
                let lane = surreal_lane_record(row)?;
                let event_id = format!("evt-model-lane-{}", Uuid::now_v7());
                let failed = status == "failed";
                record["status"] = json!(status);
                record["recovery_state"] = json!(if failed { "reclaimable" } else { "terminal" });
                record["failstate_code"] = json!((status != "completed").then_some(status));
                if failed && record["startup_failure_ref"].is_null() {
                    record["startup_failure_ref"] = json!(format!("terminal-failure://dexterity/{lane_id}"));
                }
                record["reason_ref"] = json!(format!("terminal-reason://dexterity/{lane_id}/{status}"));
                record["recovery_hint_ref"] = json!("usermanual://model-lane-launch-adapters#recovery");
                record["last_runtime_status_ref"] = json!(format!("runtime-status://dexterity/{lane_id}/{status}"));
                record["last_recovery_event_ref"] = json!(&event_id);
                let payload = json!({
                    "schema_id": "hsk.model_lane_terminal@1",
                    "dexterity_kernel": "Dexterity",
                    "owner_account_id": &scope.owner_account_id,
                    "actor_principal_id": &scope.actor_principal_id,
                    "authenticated_session_id": &scope.authenticated_session_id,
                    "access_space_id": &scope.access_space_id,
                    "workspace_id": &scope.workspace_id,
                    "lane_id": lane_id,
                    "run_id": &lane.run_id,
                    "status": status,
                    "reason": reason,
                    "previous_event_ledger_event_id": &lane.event_ledger_event_id,
                    "previous_event_ledger_seq": lane.event_ledger_seq,
                    "record": &record,
                })
                .to_string();
                let (record, worker, held) = (record.to_string(), provider.clone(), scope.clone());
                provider
                    .with_lane_replacement_transaction(
                        lane.run_id.clone(),
                        lane.lane_id.clone(),
                        scope,
                        true,
                        move || async move {
                            worker
                                .replace_if_version_with_event_id(
                                    SurrealRecordKind::Lane,
                                    &lane.lane_id,
                                    version,
                                    record,
                                    lane_search_terms(&lane.inner),
                                    payload,
                                    event_id,
                                    &held,
                                )
                                .await?
                                .map(|_| ())
                                .ok_or_else(|| ModelLaneError::IdempotencyConflict("the raw ending was not stored".into()))
                        },
                    )
                    .await
            },
        )
        .await
    }

    pub async fn record_lane_terminal_status(
        &self,
        lane_id: &str,
        status: ModelLaneStatus,
        reason: &str,
    ) -> ModelLaneResult<ModelLaneRecord> {
        use crate::storage::surreal::{ContextCoordinationPurpose, resource_authority::ResourceAction};
        if !crate::storage::surreal::current_record_user_scope()
            .is_some_and(|scope| scope.action == ResourceAction::Create && scope.capability_id == "fs.write") {
            return Err(ModelLaneError::AuthorityDenied("lane terminal status requires original Create".into()));
        }
        crate::storage::surreal::with_model_lane_operation(ContextCoordinationPurpose::LaneCreate,
            self.record_lane_terminal_status_authorized(lane_id, status, reason)).await
    }

    async fn record_lane_terminal_status_authorized(
        &self, lane_id: &str, status: ModelLaneStatus, reason: &str,
    ) -> ModelLaneResult<ModelLaneRecord> {
        require_token("lane_id", lane_id)?;
        require_token("terminal_reason", reason)?;
        if !matches!(
            status,
            ModelLaneStatus::Completed | ModelLaneStatus::Failed | ModelLaneStatus::Cancelled
        ) {
            return Err(ModelLaneError::InvalidInput(format!(
                "terminal lane update requires completed, failed, or cancelled status; got {}",
                status.as_str()
            )));
        }

        let scope = self.surreal_write_scope("record ModelLane terminal status")?;
        let provider = self.provider().await?;
        let existing_row = provider
            .get(SurrealRecordKind::Lane, lane_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound("ModelLane lifecycle authority".into()))?;
        provider
            .validate_event_link(SurrealRecordKind::Lane, &existing_row, &scope)
            .await?;
        let existing_event_stream_version = existing_row.event_stream_version;
        let original: SurrealStoredModelLane = serde_json::from_str(&existing_row.record_json)?;
        let existing = surreal_lane_record(existing_row)?;
        let cloud = is_cloud_lane(&original.inner);
        if cloud
            && ((status == ModelLaneStatus::Completed && reason != "completed")
                || original.inner.restart_generation < 0
                || !matches!(
                    existing.status,
                    ModelLaneStatus::Ready
                        | ModelLaneStatus::Completed
                        | ModelLaneStatus::Failed
                        | ModelLaneStatus::Cancelled
                ))
        {
            return Err(ModelLaneError::AuthorityDenied(
                "Cloud terminal status requires a ready or ended lane, and completion its ordinary reason"
                    .into(),
            ));
        }
        if matches!(
            existing.status,
            ModelLaneStatus::Completed | ModelLaneStatus::Failed | ModelLaneStatus::Cancelled
        ) {
            if existing.status == status {
                return Ok(existing);
            }
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "lane_id {lane_id} is already terminal as {}",
                existing.status.as_str()
            )));
        }

        let mut lane = existing.inner.clone();
        lane.status = status.clone();
        lane.recovery_state = recovery_for_status(&status);
        lane.failstate_code = match status {
            ModelLaneStatus::Completed => None,
            ModelLaneStatus::Failed => Some("failed".into()),
            ModelLaneStatus::Cancelled => Some("cancelled".into()),
            _ => unreachable!("terminal status validated above"),
        };
        if status == ModelLaneStatus::Failed && lane.startup_failure_ref.is_none() {
            lane.startup_failure_ref = Some(format!("terminal-failure://dexterity/{lane_id}"));
        }
        lane.reason_ref = Some(format!(
            "terminal-reason://dexterity/{lane_id}/{}",
            status.as_str()
        ));
        lane.recovery_hint_ref = Some("usermanual://model-lane-launch-adapters#recovery".into());
        lane.last_runtime_status_ref = Some(format!(
            "runtime-status://dexterity/{lane_id}/{}",
            status.as_str()
        ));
        let event_id = format!("evt-model-lane-{}", Uuid::now_v7());
        lane.last_recovery_event_ref = Some(event_id.clone());
        validate_lane(&lane)?;
        let stored_lane = SurrealStoredModelLane {
            inner: lane.clone(),
            model_stable_anchor: original.model_stable_anchor,
        };
        let payload = json!({
            "schema_id": "hsk.model_lane_terminal@1",
            "dexterity_kernel": "Dexterity",
            "owner_account_id": &scope.owner_account_id,
            "actor_principal_id": &scope.actor_principal_id,
            "authenticated_session_id": &scope.authenticated_session_id,
            "access_space_id": &scope.access_space_id,
            "workspace_id": &scope.workspace_id,
            "lane_id": &lane.lane_id,
            "run_id": &lane.run_id,
            "status": status.as_str(),
            // A cloud reason can carry raw provider text, so the ledger keeps only the ending itself.
            "reason": if cloud { status.as_str() } else { reason },
            "previous_event_ledger_event_id": &existing.event_ledger_event_id,
            "previous_event_ledger_seq": existing.event_ledger_seq,
            "record": &stored_lane,
        });
        #[cfg(feature = "surreal-test-support")]
        self.terminal_commit_test_control.before_commit().await?;
        self.access.require_lifecycle_active()?;
        let stored = self.replace_lane_generation(
            stored_lane, existing_event_stream_version, serde_json::to_string(&payload)?, event_id, scope.clone(),
        ).await;
        let error = match stored {
            Err(error) if cloud => error,
            stored => return stored,
        };
        // The write may have been stored although an error came back, by this caller or by a concurrent
        // one. A write whose settlement can be unknown keeps its error.
        if matches!(
            &error,
            ModelLaneError::Surreal(
                crate::storage::surreal::SurrealStorageError::TransactionSettlementPending { .. }
                    | crate::storage::surreal::SurrealStorageError::TransactionCommit(_)
                    | crate::storage::surreal::SurrealStorageError::TransactionCancel(_)
                    | crate::storage::surreal::SurrealStorageError::TransactionWorker(_)
            )
        ) {
            return Err(error);
        }
        let head = async {
            let row = provider
                .get(SurrealRecordKind::Lane, lane_id, &scope)
                .await?
                .ok_or_else(|| ModelLaneError::NotFound("ModelLane lifecycle authority".into()))?;
            provider
                .validate_event_link(SurrealRecordKind::Lane, &row, &scope)
                .await?;
            Ok::<_, ModelLaneError>((row.event_stream_version, surreal_lane_record(row)?))
        }
        .await;
        let Ok((version, head)) = head else {
            return Err(error);
        };
        if head.status == status {
            // The same ending may carry another event when a concurrent caller stored it.
            lane.last_recovery_event_ref = head.last_recovery_event_ref.clone();
            return if version == 2 && head.inner == lane { Ok(head) } else { Err(error) };
        }
        if matches!(
            head.status,
            ModelLaneStatus::Completed | ModelLaneStatus::Failed | ModelLaneStatus::Cancelled
        ) {
            // A concurrent caller ended the lane differently: answer as for a later call.
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "lane_id {lane_id} is already terminal as {}",
                head.status.as_str()
            )));
        }
        if status == ModelLaneStatus::Completed && version == 1 && head == existing {
            // Nothing was stored. The database gives no cause, so name an expired consent exactly: the
            // caller can then end the lane as failed. Without that finding the original error stands.
            let expired = crate::storage::surreal::with_model_lane_operation(
                crate::storage::surreal::ContextCoordinationPurpose::CloudLane,
                async {
                    let exact_scope = require_exact_cloud_launch_scope(&self.access)?;
                    let consent_ref =
                        require_optional_token("consent_receipt_ref", lane.consent_receipt_ref.as_deref())?;
                    let authority = self.cloud_authority().await?;
                    let Some(row) = authority
                        .get(
                            CloudModelLaneRecordKind::ConsentReceipt,
                            &consent_ref,
                            &cloud_model_lane_scope(&exact_scope),
                        )
                        .await?
                    else {
                        return Ok(false);
                    };
                    let consent: ModelLaneCloudConsentReceiptRecord =
                        serde_json::from_str(&row.record_json)?;
                    validate_cloud_consent_authority_surreal(&consent, &row)?;
                    Ok::<_, ModelLaneError>(
                        consent.status == ModelLaneCloudConsentReceiptStatus::Approved
                            && parse_utc("ConsentReceipt.valid_until_utc", &consent.valid_until_utc)?
                                <= Utc::now(),
                    )
                },
            )
            .await;
            if matches!(expired, Ok(true)) {
                return Err(ModelLaneError::AuthorityDenied("HSK-CLOUD-CONSENT-EXPIRED".into()));
            }
        }
        Err(error)
    }

    async fn replace_lane_generation(
        &self, next: SurrealStoredModelLane, expected_version: i64, payload: String,
        event_id: String, scope: SurrealModelLaneScope,
    ) -> ModelLaneResult<ModelLaneRecord> {
        use crate::storage::surreal::{
            current_model_lane_subject, current_record_user_scope,
            resource_authority::{ResourceAction, ResourceKind},
        };
        if !current_record_user_scope().is_some_and(|original| original.action == ResourceAction::Create
            && original.capability_id == "fs.write" && original.grant_id.is_some())
            || !current_model_lane_subject().is_some_and(|subject|
                subject.kind == ResourceKind::Workspace && subject.external_id == scope.workspace_id) {
            return Err(ModelLaneError::AuthorityDenied("lane replacement requires original Workspace Create".into()));
        }
        let provider = self.provider().await?;
        let worker = provider.clone();
        let store = self.clone();
        let cloud = is_cloud_lane(&next.inner);
        if cloud
            && (expected_version != 1
                || !matches!(
                    next.inner.status,
                    ModelLaneStatus::Completed | ModelLaneStatus::Failed | ModelLaneStatus::Cancelled
                ))
        {
            return Err(ModelLaneError::AuthorityDenied(
                "Cloud replacement requires the first ending of a launched lane".into(),
            ));
        }
        #[cfg(feature = "test-utils")]
        let missing_workspace = CLOUD_COMPLETION_WITHOUT_WORKSPACE
            .try_with(Clone::clone)
            .ok();
        provider
            .with_lane_replacement_transaction(
                next.inner.run_id.clone(),
                next.inner.lane_id.clone(),
                scope.clone(),
                cloud,
                move || async move {
                    store.access.require_lifecycle_active()?;
                    let lane_id = &next.inner.lane_id;
                    let publication = worker.replace_if_version_with_event_id(
                        SurrealRecordKind::Lane,
                        lane_id,
                        expected_version,
                        serde_json::to_string(&next)?,
                        lane_search_terms(&next.inner),
                        payload,
                        event_id,
                        &scope,
                    );
                    #[cfg(feature = "test-utils")]
                    let publication = async {
                        match missing_workspace {
                            Some(hit) if cloud => {
                                worker.test_drop_workspace_proof(hit, publication).await
                            }
                            _ => publication.await,
                        }
                    };
                    let stored = publication.await?.ok_or_else(|| {
                        ModelLaneError::IdempotencyConflict(format!(
                            "lane_id {lane_id} changed while the lane transition was committing"
                        ))
                    })?;
                    worker
                        .validate_event_link(SurrealRecordKind::Lane, &stored, &scope)
                        .await?;
                    store.access.require_lifecycle_active()?;
                    surreal_lane_record(stored)
                },
            )
            .await
    }

    pub(crate) async fn original_run_create_canonical_set(
        &self,
        expected: &NewModelLaneRun,
    ) -> ModelLaneResult<ModelLaneRunCanonicalSet> {
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::SourceRead,
            async {
                require_token("run_id", &expected.run_id)?;
                let scope = self.surreal_read_scope("observe original ModelLane RunCreate canonical set")?;
                let provider = self.provider().await?;
                let (scope_records, ordered_ledger) = provider
                    .original_run_create_canonical_records(&scope)
                    .await?
                    .into_parts();
                let mut result = ModelLaneRunCanonicalSet {
                    run: None,
                    other_runs: Vec::new(),
                    lanes: Vec::new(),
                    messages: Vec::new(),
                    checkpoints: Vec::new(),
                    recovery_events: Vec::new(),
                    leases: Vec::new(),
                    ordered_ledger: ordered_ledger.into_iter().map(|event| ModelLaneRunCanonicalLedgerEntry {
                        event_id: event.event_id,
                        event_seq: event.event_seq,
                        event_stream_version: event.event_stream_version,
                        transaction_seq: event.transaction_seq,
                        aggregate_id: event.aggregate_id,
                        run_id: event.run_id,
                        session_run_id: event.session_run_id,
                        kernel_task_run_id: event.kernel_task_run_id,
                        payload_hash: event.payload_hash,
                        event_payload_json: event.event_payload_json,
                    }).collect(),
                    scope_records,
                };
                for (kind, stored) in &result.scope_records {
                    let target = stored.run_id == expected.run_id;
                    if target {
                        provider.validate_event_link(kind.clone(), stored, &scope).await?;
                    }
                    match kind {
                        SurrealRecordKind::Run => {
                            let run = surreal_run_record(stored.clone())?;
                            if run.run_id != stored.run_id || run.run_id != stored.aggregate_id {
                                return Err(ModelLaneError::IntegrityViolation(
                                    "canonical RunCreate run envelope differs from decoded identity".into(),
                                ));
                            }
                            if run.run_id == expected.run_id {
                                if run.inner != *expected {
                                    return Err(ModelLaneError::IntegrityViolation(
                                        "canonical RunCreate record differs from expected input".into(),
                                    ));
                                }
                                if result.run.replace(run).is_some() {
                                    return Err(ModelLaneError::IntegrityViolation(
                                        "canonical RunCreate run identity is ambiguous".into(),
                                    ));
                                }
                            } else {
                                result.other_runs.push(run);
                            }
                        }
                        SurrealRecordKind::Lane => result.lanes.push(surreal_lane_record(stored.clone())?),
                        SurrealRecordKind::Message => {
                            let message = surreal_message_record(stored.clone())?;
                            if target {
                                self.validate_surreal_stored_message_authority(&message, &scope).await?;
                            }
                            result.messages.push(message);
                        }
                        SurrealRecordKind::RecoveryCheckpoint => {
                            result.checkpoints.push(surreal_recovery_checkpoint_record(stored.clone())?);
                        }
                        SurrealRecordKind::RecoveryEvent => {
                            result.recovery_events.push(surreal_recovery_event_record(stored.clone())?);
                        }
                        SurrealRecordKind::Lease => result.leases.push(surreal_lease_record(stored.clone())?),
                        _ => return Err(ModelLaneError::IntegrityViolation(
                            "canonical RunCreate set contains an unexpected source family".into(),
                        )),
                    }
                }
                self.surreal_read_scope("finish original ModelLane RunCreate canonical set observation")?;
                Ok(result)
            },
        ).await
    }

    /// Test reader (lib tests only; DX-172 CG-27 contract: the kernel aggregate projection carries
    /// KernelEventTypes only, so model_lane receipts are read through the model-lane envelope reader).
    /// Validates the record's EventLedger envelope with `validated_event_payload`, then returns the
    /// validated envelope's ledger fields and payload JSON.
    #[cfg(test)]
    pub(crate) async fn test_validated_model_lane_envelope(&self, kind: &str, aggregate_id: &str)
        -> ModelLaneResult<ValidatedModelLaneEnvelope> {
        let kind = match kind {
            "run" => SurrealRecordKind::Run, "lane" => SurrealRecordKind::Lane,
            "context_artifact" => SurrealRecordKind::ContextArtifact, "message" => SurrealRecordKind::Message,
            other => return Err(ModelLaneError::InvalidInput(format!("unsupported envelope kind {other}"))),
        };
        let scope = self.surreal_read_scope("ModelLane envelope read")?;
        let provider = self.provider().await?;
        let record = provider.get(kind, aggregate_id, &scope).await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("{} {aggregate_id}", kind.as_str())))?;
        let event_payload_json = provider.validated_event_payload(kind, &record, &scope).await?;
        let fields = provider.test_ledger_envelope_fields(&record.event_id).await?;
        Ok(ValidatedModelLaneEnvelope { event_id: record.event_id, event_payload_json, source_component: fields.0,
            kernel_task_run_id: fields.1, session_run_id: fields.2, payload_hash: fields.3 })
    }

    /// Replay one run. This is the widest ModelLane read funnel — transcript,
    /// diagnostics, palmistry, and all eight navigation routes reach durable
    /// rows through here — so it is the primary HBR-PRIV-002 chokepoint.
    ///
    /// Exact five-field predicates are pushed into every provider query. Each
    /// returned row is additionally bound to its exact-scope EventLedger
    /// envelope before it is exposed to transcript or diagnostic callers.
    pub async fn replay_run(&self, run_id: &str) -> ModelLaneResult<ModelLaneReplay> {
        if crate::storage::surreal::current_record_user_scope()
            .is_some_and(|scope| scope.action == crate::storage::surreal::resource_authority::ResourceAction::Read) {
            crate::storage::surreal::with_model_lane_operation(
                crate::storage::surreal::ContextCoordinationPurpose::SourceRead, self.replay_complete_run(run_id),
            ).await
        } else {
            self.replay_run_source(run_id).await
        }
    }

    /// The table permission hides a message or lane that differs from its receipt. Refuse the replay instead of
    /// returning a transcript with a silent gap. This also refuses callers that mainly need the run and its
    /// lanes, which is intended: a run with damaged evidence is not used.
    /// Not covered: a message or lane whose receipt lost its scope or identity, `replay_run` under Create, and
    /// the routing and diagnostics reads, which call `replay_run_source` directly. Recovery does so too, but
    /// compares its lanes itself, and its run proof counts the messages.
    async fn replay_complete_run(&self, run_id: &str) -> ModelLaneResult<ModelLaneReplay> {
        require_token("run_id", run_id)?;
        let scope = self.surreal_read_scope("ModelLane replay")?;
        // Receipts first: a message or lane recorded between the two reads is then extra or newer, never missing.
        let provider = self.provider().await?;
        let receipts = provider.list_run_receipts(SurrealRecordKind::Message, run_id, &scope).await?;
        let recorded_lanes = provider.recorded_lanes(run_id, &scope).await?;
        let replay = self.replay_run_source(run_id).await?;
        Self::require_recorded_lanes(&recorded_lanes, &replay.lanes)?;
        let returned: std::collections::HashSet<&str> = replay.messages.iter()
            .map(|message| message.event_ledger_event_id.as_str()).collect();
        if receipts.iter().any(|receipt| !returned.contains(receipt.event_id.as_str())) {
            return Err(ModelLaneError::IntegrityViolation(
                "a recorded message of this run is missing or differs from its receipt".into(),
            ));
        }
        Ok(replay)
    }

    /// Every lane with a receipt must be readable in its newest version. A lane that was only planned has no receipt.
    fn require_recorded_lanes(
        recorded: &crate::storage::surreal::RecordedLanes, lanes: &[ModelLaneRecord],
    ) -> ModelLaneResult<()> {
        if !recorded.is_admitted() {
            return Err(ModelLaneError::AuthorityDenied(
                "the lanes of this run cannot be compared with their receipts".into(),
            ));
        }
        let readable = lanes.iter().map(|lane| (lane.lane_id.as_str(), lane.event_ledger_seq)).collect();
        if !recorded.are_all_in(&readable) {
            return Err(ModelLaneError::IntegrityViolation(
                "a recorded lane of this run is missing or differs from its receipt".into(),
            ));
        }
        Ok(())
    }

    async fn replay_run_source(&self, run_id: &str) -> ModelLaneResult<ModelLaneReplay> {
        require_token("run_id", run_id)?;
        let scope = self.surreal_read_scope("ModelLane replay")?;
        let provider = self.provider().await?;
        let step = RecoveryBodyStep::begin("body.replay_rows");
        let run_row = provider
            .get(SurrealRecordKind::Run, run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {run_id}")))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        let run = surreal_run_record(run_row)?;
        let mut lanes = Vec::new();
        for stored in provider
            .list_run(SurrealRecordKind::Lane, run_id, &scope)
            .await?
        {
            provider
                .validate_event_link(SurrealRecordKind::Lane, &stored, &scope)
                .await?;
            lanes.push(surreal_lane_record(stored)?);
        }
        let mut messages = Vec::new();
        for stored in provider
            .list_run(SurrealRecordKind::Message, run_id, &scope)
            .await?
        {
            provider
                .validate_event_link(SurrealRecordKind::Message, &stored, &scope)
                .await?;
            messages.push(surreal_message_record(stored)?);
        }
        step.ok();
        for message in &messages {
            let step = RecoveryBodyStep::begin("body.replay_message_authority");
            self.validate_surreal_stored_message_authority(message, &scope)
                .await?;
            step.ok();
        }
        Ok(ModelLaneReplay {
            run,
            lanes,
            messages,
        })
    }

    /// Second enforcement layer for a multi-row read: re-authorize every row's
    /// stored scope after the SQL predicate already filtered.

    /// "The newest run **this reader owns**", not "the newest run on the node".
    /// Before scoping, this handed whoever asked the globally newest run's full
    /// diagnostics projection.
    pub async fn latest_diagnostics_projection(
        &self,
    ) -> ModelLaneResult<ModelLaneDiagnosticsProjection> {
        self.read_diagnostics_projection(None)
            .await
            .map_err(Self::diagnostics_read_error)
    }

    pub async fn latest_diagnostics_projection_with_model_catalog(
        &self,
        model_catalog: Option<&crate::model_runtime::ModelCatalog>,
    ) -> ModelLaneResult<ModelLaneDiagnosticsProjection> {
        let mut projection = self.latest_diagnostics_projection().await?;
        apply_diagnostics_model_catalog_labels(&mut projection, model_catalog);
        Ok(projection)
    }

    pub async fn diagnostics_projection_with_model_catalog(
        &self,
        run_id: &str,
        model_catalog: Option<&crate::model_runtime::ModelCatalog>,
    ) -> ModelLaneResult<ModelLaneDiagnosticsProjection> {
        let mut projection = self.diagnostics_projection(run_id).await?;
        apply_diagnostics_model_catalog_labels(&mut projection, model_catalog);
        Ok(projection)
    }

    pub async fn diagnostics_projection(
        &self,
        run_id: &str,
    ) -> ModelLaneResult<ModelLaneDiagnosticsProjection> {
        require_token("run_id", run_id)?;
        self.read_diagnostics_projection(Some(run_id))
            .await
            .map_err(Self::diagnostics_read_error)
    }

    fn diagnostics_read_error(error: ModelLaneError) -> ModelLaneError {
        #[cfg(feature = "test-utils")]
        diagnostics_projection_probe("projection_error", match &error {
            ModelLaneError::AuthorityDenied(_) => "authority",
            ModelLaneError::Surreal(SurrealStorageError::TransactionAuthorityRequired) => "transaction",
            ModelLaneError::Surreal(SurrealStorageError::Database(_)) => "database",
            ModelLaneError::ScopeDenied(_) => "scope",
            ModelLaneError::NotFound(_) => "absent",
            _ => "other",
        });
        match error {
            ModelLaneError::AuthorityDenied(_)
            | ModelLaneError::Surreal(SurrealStorageError::TransactionAuthorityRequired) => {
                ModelLaneError::ScopeDenied(ScopeDenied::LifecycleUnknown)
            }
            ModelLaneError::Surreal(SurrealStorageError::Database(error))
                if error.not_allowed_details().is_some() =>
            {
                ModelLaneError::ScopeDenied(ScopeDenied::LifecycleUnknown)
            }
            ModelLaneError::Surreal(_)
            | ModelLaneError::Storage(_)
            | ModelLaneError::ScopeDenied(ScopeDenied::LifecycleAuthorityUnavailable) => {
                ModelLaneError::Surreal(SurrealStorageError::ResourceAuthorityUnavailable)
            }
            other => other,
        }
    }

    async fn read_diagnostics_projection(
        &self, requested_run: Option<&str>,
    ) -> ModelLaneResult<ModelLaneDiagnosticsProjection> {
        use crate::storage::surreal::{with_model_lane_operation, ContextCoordinationPurpose::RoutingDiagnosticsRead};
        let scope = self.surreal_read_scope("read ModelLane diagnostics")?;
        let provider = self.provider().await?;
        let (run_id, expected_seq) = match requested_run {
            Some(id) => (id.to_owned(), None),
            None => {
                let (id, seq) = with_model_lane_operation(RoutingDiagnosticsRead,
                    provider.latest_diagnostics_candidate(&scope)).await?
                    .ok_or_else(|| ModelLaneError::NotFound("no model lane runs recorded".into()))?;
                (id, Some(seq))
            }
        };
        let store = self.clone();
        self.with_routing_read_operation("diagnostics.read", RoutingDiagnosticsRead,
            run_id.clone(), String::new(), move || async move {
                store.diagnostics_projection_source(&run_id, expected_seq).await
            }).await
    }

    async fn diagnostics_projection_source(
        &self, run_id: &str, expected_seq: Option<i64>,
    ) -> ModelLaneResult<ModelLaneDiagnosticsProjection> {
        macro_rules! step {
            ($phase:literal, $result:expr) => {{
                let result = $result;
                #[cfg(feature = "test-utils")]
                if result.is_err() { diagnostics_projection_probe($phase, "error"); }
                result
            }};
        }
        let replay = step!("projection_replay", self.replay_run_source(run_id).await)?;
        if replay.run.run_id != run_id || expected_seq.is_some_and(|seq| replay.run.event_ledger_seq != seq) {
            return Err(ModelLaneError::IntegrityViolation("diagnostics run identity changed".into()));
        }
        let scope = self.surreal_read_scope("read ModelLane diagnostics")?;
        let provider = self.provider().await?;
        // This projection already owns the revalidated RoutingDiagnosticsRead transaction.
        let tier_posture = Self::validate_diagnostic_tiers(
            step!("projection_tiers", self.diagnostic_tier_posture_source(run_id, "HBR-INT-009").await)?,
        )?;
        let mut mt_runtime_statuses = Vec::new();
        for stored in step!("projection_status", provider
            .list_run(SurrealRecordKind::MtRuntimeStatus, run_id, &scope)
            .await)?
        {
            step!("projection_status_link", provider
                .validate_event_link(SurrealRecordKind::MtRuntimeStatus, &stored, &scope)
                .await)?;
            mt_runtime_statuses.push(surreal_mt_runtime_status_record(stored)?);
        }
        let mut leases = Vec::new();
        for stored in step!("projection_leases", provider
            .list_run(SurrealRecordKind::Lease, run_id, &scope)
            .await)?
        {
            step!("projection_leases_link", provider
                .validate_event_link(SurrealRecordKind::Lease, &stored, &scope)
                .await)?;
            leases.push(surreal_lease_record(stored)?);
        }
        let active_lease_count = leases
            .iter()
            .filter(|lease| lease.state == ModelLaneLeaseState::Active)
            .count();
        let reclaimable_leases = leases
            .iter()
            .filter(|lease| {
                lease.state == ModelLaneLeaseState::Active
                    && parse_utc("lease_expires_at_utc", &lease.lease_expires_at_utc)
                        .map(|expires| expires <= Utc::now())
                        .unwrap_or(false)
            })
            .collect::<Vec<_>>();
        let reclaimable_lane_ids = reclaimable_leases
            .iter()
            .filter_map(|lease| lease.lane_id.as_ref())
            .cloned()
            .collect::<BTreeSet<_>>();
        let reclaimable_lease_ids = reclaimable_leases
            .iter()
            .map(|lease| lease.lease_id.clone())
            .collect::<Vec<_>>();
        let routing_executions = step!("projection_routing", self.routing_execution_diagnostics_source(run_id).await)?;
        let messages_by_lane = replay.messages.iter().fold(
            BTreeMap::<String, Vec<&ModelLaneMessageRecord>>::new(),
            |mut acc, msg| {
                acc.entry(msg.from_lane_id.clone()).or_default().push(msg);
                acc
            },
        );
        let mut lane_anchors = BTreeMap::new();
        for stored in step!("projection_lanes", provider
            .list_run(SurrealRecordKind::Lane, run_id, &scope)
            .await)?
        {
            let value: Value = serde_json::from_str(&stored.record_json)?;
            let anchor = value
                .get("model_stable_anchor")
                .or_else(|| {
                    value
                        .get("inner")
                        .and_then(|inner| inner.get("model_stable_anchor"))
                })
                .and_then(Value::as_str)
                .map(str::to_owned);
            lane_anchors.insert(stored.aggregate_id, anchor);
        }
        let lanes = replay
            .lanes
            .iter()
            .map(|lane| {
                let lane_messages = messages_by_lane
                    .get(&lane.lane_id)
                    .cloned()
                    .unwrap_or_default();
                let payload_error_count = lane_messages
                    .iter()
                    .filter(|msg| {
                        msg.failstate_code.is_some()
                            || msg
                                .diagnostic_payload
                                .get("payload_error")
                                .and_then(Value::as_str)
                                .is_some()
                    })
                    .count();
                let last_activity_utc = lane_messages
                    .iter()
                    .map(|msg| msg.created_at_utc.clone())
                    .max()
                    .or_else(|| lane.heartbeat_at_utc.clone());
                let model_stable_anchor = lane_anchors
                    .get(&lane.lane_id)
                    .cloned()
                    .flatten();
                let model_anchor_unavailable_reason = if lane.kind == ModelLaneKind::LocalModel
                    && model_stable_anchor.is_none()
                {
                    Some(
                        "legacy ModelLane row predates persisted artifact SHA-256 anchor, or its boot UUID had no durable registry observation"
                            .to_owned(),
                    )
                } else {
                    None
                };
                ModelLaneDiagnosticsLane {
                    lane_id: lane.lane_id.clone(),
                    kind: lane.kind.as_str().to_owned(),
                    role: lane.role.clone(),
                    backend: lane.backend.clone(),
                    status: lane.status.as_str().to_owned(),
                    recovery_state: lane.recovery_state.as_str().to_owned(),
                    model_id: lane.model_id.clone(),
                    model_display_name: crate::model_runtime::UNKNOWN_MODEL_LABEL.to_owned(),
                    model_stable_anchor,
                    model_anchor_unavailable_reason,
                    session_id: lane.session_id.clone(),
                    model_session_id: lane.model_session_id.clone(),
                    adapter_id: lane.adapter_id.clone(),
                    provider_kind: lane.provider_kind.as_str().to_owned(),
                    runtime_binding: lane.runtime_binding.as_str().to_owned(),
                    launch_authority: lane.launch_authority.as_str().to_owned(),
                    capability_token_ids: lane.capability_token_ids.clone(),
                    effective_capability_snapshot_ref: lane
                        .effective_capability_snapshot_ref
                        .clone(),
                    capability_negotiation_ref: lane.capability_negotiation_ref.clone(),
                    provider_feature_profile_ref: lane.provider_feature_profile_ref.clone(),
                    requested_execution_policy_ref: lane.requested_execution_policy_ref.clone(),
                    effective_execution_policy_ref: lane.effective_execution_policy_ref.clone(),
                    projection_plan_ref: lane.projection_plan_ref.clone(),
                    consent_receipt_ref: lane.consent_receipt_ref.clone(),
                    tool_gate_decision_refs: lane.tool_gate_decision_refs.clone(),
                    trace_id: lane.trace_id.clone(),
                    lane_span_id: lane.lane_span_id.clone(),
                    event_ledger_event_id: lane.event_ledger_event_id.clone(),
                    event_ledger_seq: lane.event_ledger_seq,
                    flight_recorder_correlation_id: lane.event_ledger_event_id.clone(),
                    last_activity_utc,
                    message_count: lane_messages.len(),
                    payload_error_count,
                    orphan_state: if reclaimable_lane_ids.contains(&lane.lane_id) {
                        "reclaimable"
                    } else {
                        "none"
                    }
                    .to_owned(),
                    cancellation_ref: lane.cancellation_ref.clone(),
                    reclaim_policy_ref: lane.reclaim_policy_ref.clone(),
                    terminal_status_mapping_ref: lane.terminal_status_mapping_ref.clone(),
                    process_ownership_ref: lane.process_ownership_ref.clone(),
                    no_os_process_reason_ref: lane.no_os_process_reason_ref.clone(),
                    last_runtime_status_ref: lane.last_runtime_status_ref.clone(),
                    last_recovery_event_ref: lane.last_recovery_event_ref.clone(),
                    failstate_code: lane.failstate_code.clone(),
                    startup_failure_ref: lane.startup_failure_ref.clone(),
                    reason_ref: lane.reason_ref.clone(),
                    recovery_hint_ref: lane.recovery_hint_ref.clone(),
                    work_packet_id: lane.work_packet_id.clone(),
                    micro_task_id: lane.micro_task_id.clone(),
                    task_board_id: lane.task_board_id.clone(),
                    owner_session: lane.owner_session.clone(),
                    locus_ref: lane
                        .locus_binding
                        .as_ref()
                        .map(|binding| binding.locus_binding_ref.clone()),
                }
            })
            .collect::<Vec<_>>();
        let messages = replay
            .messages
            .iter()
            .map(|message| ModelLaneDiagnosticsMessage {
                message_id: message.message_id.clone(),
                from_lane_id: message.from_lane_id.clone(),
                to_lane: model_lane_target_label(&message.to_lane),
                routing_target_role: message
                    .routing
                    .as_ref()
                    .map(|routing| routing.target_role.clone()),
                routing_target_session: message
                    .routing
                    .as_ref()
                    .map(|routing| routing.target_session.clone()),
                routing_correlation_id: message
                    .routing
                    .as_ref()
                    .map(|routing| routing.correlation_id.clone()),
                routing_requires_ack: message
                    .routing
                    .as_ref()
                    .map(|routing| routing.requires_ack)
                    .unwrap_or(false),
                routing_ack_for: message
                    .routing
                    .as_ref()
                    .and_then(|routing| routing.ack_for.clone()),
                kind: message.kind.as_str().to_owned(),
                authority: message.authority.as_str().to_owned(),
                promotion_state: message
                    .promotion_decision_id
                    .as_ref()
                    .map(|_| "decision_recorded")
                    .unwrap_or_else(|| message.authority.as_str())
                    .to_owned(),
                payload_ref: message.payload_ref.clone(),
                payload_sha256: message.payload_sha256.clone(),
                artifact_ref: message
                    .promoted_artifact_ref
                    .clone()
                    .or_else(|| json_string(&message.diagnostic_payload, "artifact_ref")),
                promotion_decision_id: message.promotion_decision_id.clone(),
                promotion_gate_ref: message.promotion_gate_ref.clone(),
                promotion_receipt_ref: message.promotion_receipt_ref.clone(),
                validator_verdict_ref: message.validator_verdict_ref.clone(),
                operator_decision_ref: message.operator_decision_ref.clone(),
                promoted_artifact_sha256: message.promoted_artifact_sha256.clone(),
                promoted_artifact_version: message.promoted_artifact_version.clone(),
                tool_gate_decision_refs: message.tool_gate_decision_refs.clone(),
                coordinator_session_id: message.coordinator_session_id.clone(),
                work_packet_id: message.work_packet_id.clone(),
                micro_task_id: message.micro_task_id.clone(),
                task_board_id: message.task_board_id.clone(),
                owner_session: message.owner_session.clone(),
                trace_id: message.trace_id.clone(),
                message_span_id: message.message_span_id.clone(),
                parent_span_id: message.parent_span_id.clone(),
                linked_span_contexts: message.linked_span_contexts.clone(),
                event_ledger_event_id: message.event_ledger_event_id.clone(),
                event_ledger_seq: message.event_ledger_seq,
                flight_recorder_correlation_id: message.event_ledger_event_id.clone(),
                locus_ref: message
                    .locus_binding
                    .as_ref()
                    .map(|binding| binding.locus_binding_ref.clone())
                    .or_else(|| json_string(&message.diagnostic_payload, "locus_ref")),
                loom_ref: json_string(&message.diagnostic_payload, "loom_ref"),
                fems_ref: json_string(&message.diagnostic_payload, "fems_ref"),
                proposal_ref: message.proposal_ref.clone(),
                crdt_update_ref: message.crdt_update_ref.clone(),
                crdt_base_snapshot_ref: message.crdt_base_snapshot_ref.clone(),
                crdt_state_vector: message.crdt_state_vector.clone(),
                crdt_proposal_ref: message.crdt_proposal_ref.clone(),
                crdt_stale_base_ref: message.crdt_stale_base_ref.clone(),
                payload_error: message
                    .failstate_code
                    .clone()
                    .or_else(|| json_string(&message.diagnostic_payload, "payload_error")),
                reason_ref: message.reason_ref.clone(),
                recovery_hint_ref: message.recovery_hint_ref.clone(),
                created_at_utc: message.created_at_utc.clone(),
            })
            .collect::<Vec<_>>();

        Ok(ModelLaneDiagnosticsProjection {
            schema_id: MODEL_LANE_DIAGNOSTICS_PROJECTION_SCHEMA_ID.to_owned(),
            surface_contract_id: MODEL_LANE_DIAGNOSTICS_SURFACE_CONTRACT_ID.to_owned(),
            run: ModelLaneDiagnosticsRun {
                run_id: replay.run.run_id.clone(),
                trace_id: replay.run.trace_id.clone(),
                run_span_id: replay.run.run_span_id.clone(),
                coordinator_session_id: replay.run.coordinator_session_id.clone(),
                routing_policy: replay.run.routing_policy.clone(),
                artifact_namespace: replay.run.artifact_namespace.clone(),
                projection_plan_ref: replay.run.projection_plan_ref.clone(),
                consent_receipt_ref: replay.run.consent_receipt_ref.clone(),
                work_packet_id: replay.run.work_packet_id.clone(),
                micro_task_id: replay.run.micro_task_id.clone(),
                task_board_id: replay.run.task_board_id.clone(),
                owner_session: replay.run.owner_session.clone(),
                event_ledger_event_id: replay.run.event_ledger_event_id.clone(),
                event_ledger_seq: replay.run.event_ledger_seq,
                flight_recorder_correlation_id: replay.run.event_ledger_event_id.clone(),
                context_bundle_id: replay.run.context_bundle_id.clone(),
                memory_pack_ref: replay.run.memory_pack_ref.clone(),
                memory_pack_hash: replay.run.memory_pack_hash.clone(),
                locus_ref: replay
                    .run
                    .locus_binding
                    .as_ref()
                    .map(|binding| binding.locus_binding_ref.clone()),
                loom_ref: None,
                fems_ref: None,
                status: replay.run.recovery_state.as_str().to_owned(),
                recovery_hint_ref: replay.run.recovery_hint_ref.clone(),
                selected_model_id: replay.run.selected_model_id.clone(),
                candidate_model_ids: replay.run.candidate_model_ids.clone(),
                budget_summary_ref: replay.run.budget_summary_ref.clone(),
                determinism_mode: replay.run.determinism_mode.clone(),
            },
            lanes,
            messages,
            diagnostic_tiers: tier_posture
                .tiers
                .into_iter()
                .map(|tier| ModelLaneDiagnosticsTier {
                    tier: tier.tier.as_str().to_owned(),
                    state: tier.state.as_str().to_owned(),
                    reason: tier.reason.clone(),
                    evidence_ref: tier.evidence_ref.clone(),
                    follow_up_ref: tier.follow_up_ref.clone(),
                })
                .collect(),
            mt_runtime_statuses: mt_runtime_statuses
                .into_iter()
                .map(|status| ModelLaneDiagnosticsMtStatus {
                    micro_task_id: status.micro_task_id.clone(),
                    status: status.status.as_str().to_owned(),
                    proof_status_ref: status.proof_status_ref.clone(),
                    hbr_status_ref: status.hbr_status_ref.clone(),
                    event_ledger_event_id: status.event_ledger_event_id.clone(),
                    event_ledger_seq: status.event_ledger_seq,
                })
                .collect(),
            routing_executions,
            active_lease_count,
            orphan_state: if reclaimable_lease_ids.is_empty() {
                "none".to_owned()
            } else {
                "reclaimable".to_owned()
            },
            reclaimable_lease_ids,
        })
    }

    pub async fn navigation_by_run(&self, run_id: &str) -> ModelLaneResult<ModelLaneNavigationProjection> {
        self.navigation_selected("model_lane.navigation.run", navigation_selector("run_id", run_id)).await
    }

    /// Test seam (test-utils only): attempts a raw recovery_event kernel_event_ledger receipt in
    /// the shape of `case` under the caller's current authenticated operation and returns the
    /// number of rows the deployed permission admitted. It grants nothing: the original
    /// operation, its purpose and any fences are exactly what the case and caller hold.
    #[cfg(feature = "test-utils")]
    pub async fn test_recovery_receipt_counterfactual(
        &self, run_id: &str, event_ledger_stream_id: &str, case: RecoveryReceiptCounterfactual,
    ) -> ModelLaneResult<(usize, String)> {
        use crate::storage::surreal::resource_authority::ResourceKind;
        let scope = self.surreal_write_scope("recovery receipt counterfactual")?;
        let provider = self.provider().await?.clone();
        let recovery_event_id = format!("recovery-counterfactual-{}", Uuid::now_v7());
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: ResourceKind::Workspace, external_id: scope.workspace_id.clone(),
        };
        let (event_type, schema_id) = match case {
            RecoveryReceiptCounterfactual::AuthorityEventType => ("MODEL_LANE_AUTHORITY_RECORDED", "hsk.model_lane_recovery_event@2"),
            RecoveryReceiptCounterfactual::WrongSchema => ("MODEL_LANE_RECOVERY_EVENT_RECORDED", "hsk.model_lane_context_bundle_handoff@1"),
            _ => ("MODEL_LANE_RECOVERY_EVENT_RECORDED", "hsk.model_lane_recovery_event@2"),
        };
        let (run, stream) = (run_id.to_owned(), event_ledger_stream_id.to_owned());
        match case {
            RecoveryReceiptCounterfactual::OrdinaryPurpose | RecoveryReceiptCounterfactual::NoRunFence => {
                let purpose = if case == RecoveryReceiptCounterfactual::OrdinaryPurpose {
                    crate::storage::surreal::ContextCoordinationPurpose::GuardedMessage
                } else {
                    crate::storage::surreal::ContextCoordinationPurpose::RecoveryExecute
                };
                crate::storage::surreal::with_model_lane_operation(purpose,
                    crate::storage::surreal::with_model_lane_subject(subject,
                        provider.test_recovery_receipt_counterfactual(&run, &stream, &recovery_event_id, event_type, schema_id, &scope)),
                ).await.map_err(ModelLaneError::from)
            }
            _ => {
                let held = provider.clone();
                let held_scope = scope.clone();
                crate::storage::surreal::with_model_lane_subject(subject,
                    provider.with_context_bundle_transaction(
                        crate::storage::surreal::ContextCoordinationPurpose::RecoveryExecute,
                        run.clone(), Vec::new(), scope,
                        move || async move {
                            held.test_recovery_receipt_counterfactual(&run, &stream, &recovery_event_id, event_type, schema_id, &held_scope)
                                .await.map_err(ModelLaneError::from)
                        },
                    ),
                ).await
            }
        }
    }

    /// Test seam (test-utils only): how many rows with `event_id` the caller can SELECT from
    /// kernel_event_ledger while `$run_id` is bound to `query_run_id`; `held` runs the read inside a
    /// supervised RecoveryExecute operation holding the run (and lane) fences of `fence_run_id`,
    /// otherwise under the RecoveryExecute purpose without fences. Grants nothing.
    #[cfg(feature = "test-utils")]
    pub async fn test_recovery_receipt_visible(
        &self, event_id: &str, fence_run_id: &str, query_run_id: &str, held: bool,
    ) -> ModelLaneResult<usize> {
        self.test_receipt_visible_with(event_id, fence_run_id, query_run_id, held,
            crate::storage::surreal::ContextCoordinationPurpose::RecoveryExecute).await
    }

    /// As [`Self::test_recovery_receipt_visible`] under the RecoveryCheckpointRecord purpose (the
    /// recovery checkpoint receipt; caller holds the Workspace/Create fs.write operation).
    #[cfg(feature = "test-utils")]
    pub async fn test_checkpoint_receipt_visible(
        &self, event_id: &str, fence_run_id: &str, query_run_id: &str, held: bool,
    ) -> ModelLaneResult<usize> {
        self.test_receipt_visible_with(event_id, fence_run_id, query_run_id, held,
            crate::storage::surreal::ContextCoordinationPurpose::RecoveryCheckpointRecord).await
    }

    /// Test seam (test-utils only): `event_id`, `payload_hash`, `payload` and `event_payload_json` of the run's lane
    /// receipts as the signed-in caller selects them under SourceRead, with (`masked`) or without the flags of the
    /// lane comparison. Without a held fs.read operation it is refused. Grants nothing.
    #[cfg(feature = "test-utils")]
    pub async fn test_lane_receipt_bodies(&self, run_id: &str, masked: bool) -> ModelLaneResult<Vec<Value>> {
        let scope = self.surreal_read_scope("lane receipt bodies")?;
        let provider = self.provider().await?;
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::SourceRead,
            provider.test_lane_receipt_bodies(run_id, &scope, masked),
        ).await.map_err(ModelLaneError::from)
    }

    #[cfg(feature = "test-utils")]
    async fn test_receipt_visible_with(
        &self, event_id: &str, fence_run_id: &str, query_run_id: &str, held: bool,
        purpose: crate::storage::surreal::ContextCoordinationPurpose,
    ) -> ModelLaneResult<usize> {
        use crate::storage::surreal::resource_authority::ResourceKind;
        let scope = self.surreal_read_scope("recovery receipt visibility")?;
        let provider = self.provider().await?.clone();
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: ResourceKind::Workspace, external_id: scope.workspace_id.clone(),
        };
        let (event_id, query_run_id) = (event_id.to_owned(), query_run_id.to_owned());
        if !held {
            return crate::storage::surreal::with_model_lane_operation(
                purpose,
                crate::storage::surreal::with_model_lane_subject(subject,
                    provider.test_recovery_receipt_visible(&event_id, &query_run_id)),
            ).await.map_err(ModelLaneError::from);
        }
        let held_provider = provider.clone();
        crate::storage::surreal::with_model_lane_subject(subject,
            provider.with_context_bundle_transaction(
                purpose,
                fence_run_id.to_owned(), Vec::new(), scope,
                move || async move {
                    held_provider.test_recovery_receipt_visible(&event_id, &query_run_id).await.map_err(ModelLaneError::from)
                },
            ),
        ).await
    }

    /// Test seam (test-utils only): holds the committed RecoveryExecute fences of `run_id` and `lane_ids`
    /// and answers `rounds` from a second record-user connection carrying the operation's own bindings.
    /// See `SurrealStorage::test_serve_recovery_grant_probe`. Grants nothing.
    #[cfg(feature = "test-utils")]
    pub async fn test_serve_recovery_grant_probe(
        &self, run_id: &str, lane_ids: Vec<String>, event_ids: Vec<String>,
        rounds: tokio::sync::mpsc::Receiver<crate::storage::surreal::TestRecoveryGrantRound>,
    ) -> ModelLaneResult<()> {
        let scope = self.surreal_read_scope("recovery grant probe")?;
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: crate::storage::surreal::resource_authority::ResourceKind::Workspace,
            external_id: scope.workspace_id.clone(),
        };
        let provider = self.provider().await?;
        crate::storage::surreal::with_model_lane_subject(subject,
            provider.test_serve_recovery_grant_probe(run_id.to_owned(), lane_ids, event_ids, rounds, scope),
        ).await.map_err(ModelLaneError::from)
    }

    /// Test seam (test-utils only): the update sequences of the replay chain after `covered_update_seq`
    /// up to `update_seq`, and the seen update ids up to `update_seq`, as an authorized source read
    /// gets them from the production queries.
    #[cfg(feature = "test-utils")]
    pub async fn test_crdt_chain_and_seen_ids(
        &self, document_id: &str, crdt_document_id: &str, covered_update_seq: i64, update_seq: i64,
    ) -> ModelLaneResult<(Vec<i64>, Vec<String>)> {
        let scope = self.surreal_read_scope("CRDT chain projection")?;
        let provider = self.provider().await?;
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::SourceRead,
            async {
                let chain = provider.crdt_update_chain(document_id, crdt_document_id, covered_update_seq, update_seq, &scope).await?;
                let seen = provider.crdt_seen_update_ids(document_id, crdt_document_id, update_seq, &scope).await?;
                Ok::<_, ModelLaneError>((chain.into_iter().map(|update| update.update_seq).collect(), seen))
            },
        ).await
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_cloud_admission_counterfactual(
        &self, mut record: ModelLaneCloudProjectionPlanRecord, case: CloudAdmissionCounterfactual,
    ) -> ModelLaneResult<()> {
        let scope = self.surreal_write_scope("cloud admission counterfactual")?;
        let exact = require_exact_cloud_launch_scope(&self.access)?;
        ensure_authority_matches_write_scope("ProjectionPlan.export_delegation.source_scope", &record.export_delegation.source_scope, &self.access)?;
        record.inner.projection_plan_id = format!("cloud-counterfactual-{}", Uuid::now_v7());
        record.inner.idempotency_key = record.inner.projection_plan_id.clone();
        record.projection_plan_hash = cloud_projection_plan_hash(&record.inner)?;
        let payload = cloud_projection_plan_event_payload(&record);
        let json = serde_json::to_string(&record)?;
        let payload_json = serde_json::to_string(&payload)?;
        let cloud_scope = cloud_model_lane_scope(&exact);
        let provider = self.provider().await?.clone();
        // The cloud schema-state read is purpose-scoped (model_lane_cloud_schema_state select calls
        // fn::wp012_cloud_schema_access with the original purpose), so it runs inside the
        // CloudProjectionPlan operation exactly as record_cloud_projection_plan_surreal does.
        let store = self.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudProjectionPlan, scope,
            move || async move {
                let cloud = store.cloud_authority().await?;
                cloud.admission_counterfactual(case.as_str(), json, payload_json, &cloud_scope).await.map_err(ModelLaneError::from)
            },
        ).await
    }

    #[cfg(feature = "test-utils")]
    pub async fn test_cloud_schema_state(&self) -> ModelLaneResult<(String, i64, String)> {
        let state = self
            .cloud_authority()
            .await?
            .schema_state()
            .await?
            .ok_or_else(|| {
                ModelLaneError::IntegrityViolation(
                    "MT-006 cloud authority schema state is missing".into(),
                )
            })?;
        Ok((
            state.schema_version,
            state.schema_revision,
            state.apply_state,
        ))
    }

    pub async fn navigation_by_lane(&self, lane_id: &str) -> ModelLaneResult<ModelLaneNavigationProjection> {
        self.navigation_selected("model_lane.navigation.lane", navigation_selector("lane_id", lane_id)).await
    }
    pub async fn navigation_by_message(&self, message_id: &str) -> ModelLaneResult<ModelLaneNavigationProjection> {
        self.navigation_selected("model_lane.navigation.message", navigation_selector("message_id", message_id)).await
    }
    pub async fn navigation_by_artifact_or_context(&self, artifact_ref: Option<&str>, context_bundle_id: Option<&str>, run_id: Option<&str>) -> ModelLaneResult<ModelLaneNavigationProjection> {
        let (kind, value) = match (artifact_ref, context_bundle_id) {
            (Some(value), _) => ("artifact_ref", value), (None, Some(value)) => ("context_bundle_id", value),
            _ => return Err(ModelLaneError::InvalidInput("artifact_ref or context_bundle_id is required".into())),
        };
        let mut selector = navigation_selector(kind, value);
        selector.artifact_ref = artifact_ref.map(str::to_owned); selector.context_bundle_id = context_bundle_id.map(str::to_owned);
        selector.run_id = run_id.map(str::to_owned);
        self.navigation_selected("model_lane.navigation.artifact_context", selector).await
    }
    pub async fn navigation_by_trace(&self, trace_id: &str, span_id: Option<&str>) -> ModelLaneResult<ModelLaneNavigationProjection> {
        let mut selector = navigation_selector("trace_id", trace_id); selector.span_id = span_id.map(str::to_owned);
        self.navigation_selected("model_lane.navigation.trace_span", selector).await
    }
    pub async fn navigation_by_diagnostics(&self, run_id: &str, behavior_id: Option<&str>, tier: Option<&str>, mt_id: Option<&str>) -> ModelLaneResult<ModelLaneNavigationProjection> {
        let mut selector = navigation_selector("diagnostic_tier", run_id);
        selector.behavior_id = behavior_id.map(str::to_owned); selector.tier = tier.map(str::to_owned); selector.micro_task_id = mt_id.map(str::to_owned);
        self.navigation_selected("model_lane.navigation.diagnostic_tier", selector).await
    }
    pub async fn navigation_by_recovery(&self, run_id: &str) -> ModelLaneResult<ModelLaneNavigationProjection> {
        self.navigation_selected("model_lane.navigation.recovery", navigation_selector("recovery", run_id)).await
    }
    pub async fn navigation_by_lookup(&self, lookup: ModelLaneNavigationLookup) -> ModelLaneResult<ModelLaneNavigationProjection> {
        let (kind, value) = lookup.requested()?;
        self.navigation_selected("model_lane.navigation.lookup", navigation_selector(&kind, &value)).await
    }
    async fn navigation_selected(&self, route_id: &str, selector: crate::storage::surreal::NavigationReadSelector) -> ModelLaneResult<ModelLaneNavigationProjection> {
        let scope = self.surreal_read_scope("navigate ModelLane")?;
        let provider = self.provider().await?.clone();
        let store = self.clone(); let route_id = route_id.to_owned(); let selected = selector.clone();
        let result = provider.with_navigation_read_transaction(scope.clone(), selector, move |memory_packs| async move {
            let mut verified_memory_packs = BTreeMap::new();
            for witness in memory_packs {
                let pack = witness.memory_pack();
                if witness.run_id().trim().is_empty() || witness.source_event_id().trim().is_empty()
                    || witness.source_event_seq() < 1
                    || pack.pack_id != witness.memory_pack_ref()
                    || pack.memory_pack_hash != witness.memory_pack_hash()
                    || validate_run_memory_pack(witness.memory_pack_ref(), witness.memory_pack_hash()).is_err()
                {
                    return Err(crdt_authority_denied("navigation memory pack witness identity is invalid"));
                }
                let key = (witness.run_id().to_owned(), witness.source_event_id().to_owned(), witness.source_event_seq());
                if verified_memory_packs.insert(key, ModelLaneNavigationMemoryPack {
                    reference: pack.pack_id.clone(), hash: pack.memory_pack_hash.clone(),
                }).is_some() {
                    return Err(crdt_authority_denied("navigation memory pack source receipt is ambiguous"));
                }
            }
            store.navigation_selected_source(&route_id, &selected, &scope, verified_memory_packs).await
        }).await;
        // HBR-PRIV-005: a caller whose exact five-ID scope has no ModelLane registry row observes the
        // same constant absence as a nonexistent navigation target.
        match result {
            Err(ModelLaneError::Surreal(SurrealStorageError::NavigationScopeAbsent)) => Err(ModelLaneError::NotFound("navigation target".into())),
            other => other,
        }
    }
    async fn validate_navigation_message_input(&self, input: &crate::storage::surreal::NavigationMessageInput,
        scope: &SurrealModelLaneScope) -> ModelLaneResult<()> {
        if input.source_kind != "message" || input.source_event_id.as_ref().is_none_or(|id| id.trim().is_empty())
            || input.source_event_seq.is_none_or(|seq| seq < 1) {
            return Err(crdt_authority_denied("navigation source receipt identity is invalid"));
        }
        if input.carries_crdt() {
            let sender = input.source_lane.as_ref()
                .ok_or_else(|| crdt_authority_denied("navigation canonical sender lane input unavailable"))?;
            if sender.event_id.trim().is_empty() || sender.event_seq < 1 || sender.ordering_seq.is_some_and(|seq| seq < 1) {
                return Err(crdt_authority_denied("navigation sender receipt identity is invalid"));
            }
            self.validate_stored_crdt_inputs(input, &sender.lane, scope).await?;
        }
        Ok(())
    }
    /// The error code that a lane or recovery event stores. `None`: its input is not shown to the caller.
    async fn navigation_error_code(&self, row: &crate::storage::surreal::SurrealModelLaneNavigationRow, scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<Option<Option<String>>> {
        let Some(input) = self.provider().await?.navigation_error_input(scope, row).await? else { return Ok(None); };
        if input.source_kind != row.record_kind || input.run_id != row.run_id {
            return Err(crdt_authority_denied("navigation error input differs from canonical source identity"));
        }
        Ok(Some(if row.record_kind == "lane" { input.failstate_code } else { input.error_code }))
    }
    async fn navigation_selected_source(&self, route_id: &str, selector: &crate::storage::surreal::NavigationReadSelector, scope: &SurrealModelLaneScope,
        mut memory_packs: BTreeMap<(String, String, i64), ModelLaneNavigationMemoryPack>) -> ModelLaneResult<ModelLaneNavigationProjection> {
        let provider = self.provider().await?;
        let mut rows = Vec::new();
        for kind in MODEL_LANE_NAVIGATION_RECORD_KINDS {
            rows.extend(provider.navigation_scalar_rows(scope, *kind, selector.run_id.as_deref()).await?);
        }
        let mut micro_task_ids = BTreeMap::new();
        let mut authorized_run_memory_packs = BTreeMap::new();
        let mut validated_rows = Vec::with_capacity(rows.len());
        for row in rows {
            if row.record_kind == "run" {
                let Some(input) = provider.navigation_run_input(scope, &row).await? else {
                    continue;
                };
                if input.run_id != row.run_id || row.aggregate_id != row.run_id {
                    return Err(crdt_authority_denied("navigation memory pack run input differs from canonical identity"));
                }
                let key = (input.run_id, input.source_event_id, input.source_event_seq);
                if let Some(memory_pack) = memory_packs.remove(&key) {
                    if memory_pack.reference == input.memory_pack_ref && memory_pack.hash == input.memory_pack_hash {
                        authorized_run_memory_packs.insert(key, memory_pack);
                    }
                }
            }
            if row.record_kind == "mt_runtime_status" {
                let Some(input) = provider.navigation_mt_runtime_input(scope, &row).await? else {
                    continue;
                };
                if require_token("micro_task_id", &input.micro_task_id).is_err() {
                    continue;
                }
                micro_task_ids.insert(
                    (row.record_kind.clone(), row.aggregate_id.clone()), input.micro_task_id,
                );
            }
            validated_rows.push(row);
        }
        let mut rows = validated_rows;
        // The database selects a run by the pack name or hash that the run stores, whether or not the
        // caller may read that pack. Only a run with a verified pack stays, before its messages and context
        // are read and before several runs are ambiguous: neither may confirm a pack the caller cannot read.
        let memory_pack_lookup = matches!(selector.lookup_kind.as_str(), "memory_pack_ref" | "memory_pack_hash" | "fems_ref");
        if memory_pack_lookup {
            authorized_run_memory_packs.retain(|_, memory_pack| {
                let stored = if selector.lookup_kind == "memory_pack_hash" { &memory_pack.hash } else { &memory_pack.reference };
                *stored == selector.lookup_ref
            });
            let runs: BTreeSet<_> = authorized_run_memory_packs.keys().map(|(run_id, _, _)| run_id.as_str()).collect();
            rows.retain(|row| runs.contains(row.run_id.as_str()));
        }
        // The database selects a run by the block id that a handoff stores, whether or not the caller may read
        // that block. So the block is read as the caller once an own handoff names it, before messages and
        // context are read and before several runs are ambiguous. Without such a handoff nothing is read:
        // a request alone does not show, by its answer or its duration, that a block exists.
        let loom_lookup = selector.loom_block_id.is_some();
        if loom_lookup && rows.iter().any(|row| row.record_kind == "context_handoff")
            && !provider.navigation_loom_block_visible(scope).await? {
            return Err(ModelLaneError::NotFound("navigation target".into()));
        }
        let mut document_witnesses = BTreeSet::new();
        let mut omitted_messages = BTreeSet::new();
        for row in rows.iter().filter(|row| row.record_kind == "message") {
            let Some(input) = provider.navigation_message_input(scope, row).await? else {
                omitted_messages.insert(row.aggregate_id.clone()); continue;
            };
            if input.source_kind != "message" || input.message_id != row.aggregate_id || input.run_id != row.run_id {
                return Err(crdt_authority_denied("navigation source input differs from canonical message identity"));
            }
            if selector.lookup_kind == "lane_id" && input.from_lane_id != selector.lookup_ref
                && !matches!(&input.to_lane, ModelLaneTarget::Lane(id) if id == &selector.lookup_ref) {
                return Err(crdt_authority_denied("navigation message differs from selected sender/recipient lane"));
            }
            match self.validate_navigation_message_input(&input, scope).await {
                Ok(()) => {
                    if input.binding.as_ref().is_some_and(|binding| binding.document_id == selector.lookup_ref) {
                        document_witnesses.insert((row.record_kind.clone(), row.aggregate_id.clone()));
                    }
                },
                Err(ModelLaneError::AuthorityDenied(_)) => { omitted_messages.insert(row.aggregate_id.clone()); },
                Err(error) => return Err(error),
            }
        }
        let mut omitted_children = BTreeSet::new();
        let mut artifact_aliases = BTreeMap::new();
        for row in rows.iter().filter(|row| matches!(row.record_kind.as_str(), "context_handoff" | "context_artifact")) {
            let Some(context) = provider.navigation_context_inputs(scope, row).await? else {
                omitted_children.insert((row.record_kind.clone(), row.aggregate_id.clone())); continue;
            };
            if context.source_kind != "context_sources" || context.run_id != row.run_id || context.kind != row.record_kind
                || (context.inputs.is_empty() && row.record_kind != "context_artifact") {
                omitted_children.insert((row.record_kind.clone(), row.aggregate_id.clone())); continue;
            }
            let mut receipts = BTreeSet::new();
            let mut document_matched = false;
            let mut unresolved = false;
            for source in context.inputs {
                if source.context_event_id.trim().is_empty() || source.context_event_seq < 1
                    || !receipts.insert(source.context_event_id) {
                    unresolved = true; break;
                }
                let Some(input) = source.input else { unresolved = true; break; };
                if input.run_id != row.run_id || (input.binding.is_none() && input.carries_crdt()) || omitted_messages.contains(&input.message_id) {
                    unresolved = true; break;
                }
                match self.validate_navigation_message_input(&input, scope).await {
                    Ok(()) => {
                        document_matched |= input.binding.as_ref().is_some_and(|binding| binding.document_id == selector.lookup_ref);
                    },
                    Err(ModelLaneError::AuthorityDenied(_)) => { unresolved = true; break; },
                    Err(error) => return Err(error),
                }
            }
            if !unresolved && row.record_kind == "context_artifact" {
                let valid = context.artifact.as_ref().is_some_and(|artifact| {
                    let Ok(payload) = serde_json::from_str::<Value>(&artifact.payload_json) else {
                        return false;
                    };
                    if validate_context_artifact_content(
                        &artifact.artifact_ref, &artifact.artifact_sha256, &artifact.content_hash,
                        &artifact.artifact_manifest_ref, &artifact.artifact_payload_ref, &payload,
                    ).is_err() || (selector.lookup_kind == "artifact_ref" && ![
                        artifact.artifact_ref.as_str(), artifact.artifact_binding_id.as_str(),
                        artifact.artifact_manifest_ref.as_str(), artifact.artifact_payload_ref.as_str(),
                        artifact.artifact_sha256.as_str(), artifact.content_hash.as_str(),
                    ].contains(&selector.lookup_ref.as_str())) {
                        return false;
                    }
                    artifact_aliases.insert(
                        (row.record_kind.clone(), row.aggregate_id.clone()),
                        ModelLaneNavigationArtifactAliases {
                            artifact_ref: artifact.artifact_ref.clone(),
                            artifact_binding_id: artifact.artifact_binding_id.clone(),
                            artifact_manifest_ref: artifact.artifact_manifest_ref.clone(),
                            artifact_payload_ref: artifact.artifact_payload_ref.clone(),
                            artifact_sha256: artifact.artifact_sha256.clone(),
                            content_hash: artifact.content_hash.clone(),
                        },
                    );
                    true
                });
                unresolved = !valid;
            }
            if unresolved { omitted_children.insert((row.record_kind.clone(), row.aggregate_id.clone())); }
            else if document_matched { document_witnesses.insert((row.record_kind.clone(), row.aggregate_id.clone())); }
        }
        // A run found by its own bundle id has a run row only as witness. The row counts only while the database
        // selected no context row of the run: one that is omitted above may have been the one that names the bundle.
        let context_runs: BTreeSet<_> = rows.iter()
            .filter(|row| matches!(row.record_kind.as_str(), "context_handoff" | "context_artifact"))
            .map(|row| row.run_id.clone()).collect();
        // No unresolved message or child can supply references or derived evidence.
        rows.retain(|row| (row.record_kind != "message" || !omitted_messages.contains(&row.aggregate_id))
            && !omitted_children.contains(&(row.record_kind.clone(), row.aggregate_id.clone())));
        if selector.lookup_kind == "message_id" && !rows.iter().any(|row| row.record_kind == "message" && row.aggregate_id == selector.lookup_ref) {
            return Err(ModelLaneError::NotFound("navigation target".into()));
        }
        // An error code is found in a lane or recovery event, or else as the reason code of a handoff. The database
        // shows only the handoffs with that reason code when neither carries it. If one is not readable here, the
        // handoffs of its run do not count.
        let error_lookup = selector.lookup_kind == "error_code";
        let mut coded_rows = BTreeSet::new();
        let mut handoffs_excluded = BTreeSet::new();
        if error_lookup {
            for row in rows.iter().filter(|row| matches!(row.record_kind.as_str(), "lane" | "recovery_event")) {
                match self.navigation_error_code(row, scope).await? {
                    Some(code) if code.as_deref() != Some(selector.lookup_ref.as_str()) => {}
                    code => {
                        if code.is_some() { coded_rows.insert((row.record_kind.clone(), row.aggregate_id.clone())); }
                        handoffs_excluded.insert(row.run_id.clone());
                    }
                }
            }
        }
        let mut visible = Vec::new();
        for row in rows {
            if let Some(receipt) = provider.navigation_visible_receipt(scope, &row).await? {
                visible.push((row, receipt));
            }
        }
        // Exact-child success and ambiguity come only from surviving canonical
        // witnesses, after owning CRDT validation and actual receipt visibility.
        let exact_child = matches!(selector.lookup_kind.as_str(), "document_id" | "context_bundle_id" | "artifact_ref");
        let runs = visible.iter().filter(|(row, receipt)| {
            if memory_pack_lookup {
                row.record_kind == "run" && authorized_run_memory_packs.contains_key(
                    &(row.run_id.clone(), receipt.event_id.clone(), receipt.event_seq))
            } else if selector.lookup_kind == "document_id" {
                document_witnesses.contains(&(row.record_kind.clone(), row.aggregate_id.clone()))
            } else if loom_lookup {
                // An artifact stays in the answer, but only a handoff names the block.
                row.record_kind == "context_handoff"
            } else if error_lookup {
                coded_rows.contains(&(row.record_kind.clone(), row.aggregate_id.clone()))
                    || (row.record_kind == "context_handoff" && !handoffs_excluded.contains(&row.run_id))
            } else if exact_child {
                matches!(row.record_kind.as_str(), "context_handoff" | "context_artifact")
                    || (selector.lookup_kind == "context_bundle_id" && row.record_kind == "run" && !context_runs.contains(&row.run_id))
            } else { true }
        }).map(|(row, _)| row.run_id.clone()).collect();
        let run_id = one_navigation_run_id(&selector.lookup_ref, runs)?
            .ok_or_else(|| ModelLaneError::NotFound("navigation target".into()))?;
        let mut sources = Vec::new();
        for (row, receipt) in visible.into_iter().filter(|(row, _)| row.run_id == run_id) {
            let error_code = if matches!(row.record_kind.as_str(), "lane" | "recovery_event") {
                self.navigation_error_code(&row, scope).await?.flatten()
            } else { None };
            let memory_pack = if row.record_kind == "run" {
                authorized_run_memory_packs.remove(&(row.run_id.clone(), receipt.event_id.clone(), receipt.event_seq))
            } else { None };
            let scalar = ModelLaneNavigationScalar { aggregate_id: row.aggregate_id.clone(), run_id: row.run_id.clone(),
                event_ledger_event_id: receipt.event_id, event_ledger_seq: receipt.event_seq, ordering_seq: row.ordering_seq };
            let key = (row.record_kind.clone(), row.aggregate_id.clone());
            let mut source = ModelLaneNavigationSource::from((row.record_kind, scalar, error_code));
            source.memory_pack = memory_pack;
            source.artifact_aliases = artifact_aliases.remove(&key);
            source.micro_task_id = micro_task_ids.remove(&key);
            sources.push(source);
        }
        // The assembler expects a handoff or artifact for a bundle id. A run found by its own bundle id has none.
        let own_bundle_run = selector.lookup_kind == "context_bundle_id" && !context_runs.contains(&run_id);
        let (lookup_kind, lookup_ref) = if own_bundle_run { ("run_id", &run_id) } else { (selector.lookup_kind.as_str(), &selector.lookup_ref) };
        let mut projection = assemble_navigation_projection(
            route_id, lookup_kind, lookup_ref, selector.span_id.as_deref(),
            &run_id, sources,
        )?;
        if own_bundle_run {
            projection.lookup_kind = selector.lookup_kind.clone();
            projection.lookup_ref = selector.lookup_ref.clone();
        }
        // The host's own recovery entry points follow the two HTTP routes. A name grants nothing.
        projection.recovery_routes.extend([
            "ModelLaneStore::recover_run_after_restart".to_owned(),
            "ModelLaneStore::replay_run".to_owned(),
        ]);
        // The answer names the narrowest value of the request. The selector keeps the value that the
        // database permissions compare, so this happens only after the target is resolved.
        match route_id {
            "model_lane.navigation.trace_span" => {
                projection.lookup_kind = "trace_span".into();
                projection.lookup_ref = selector.span_id.as_ref().unwrap_or(&selector.lookup_ref).clone();
            },
            "model_lane.navigation.diagnostic_tier" => {
                projection.lookup_ref = selector.behavior_id.as_ref().or(selector.tier.as_ref())
                    .or(selector.micro_task_id.as_ref()).unwrap_or(&selector.lookup_ref).clone();
            },
            _ => {},
        }
        Ok(projection)
    }

    pub async fn record_recovery_checkpoint(
        &self,
        input: NewModelLaneRecoveryCheckpoint,
    ) -> ModelLaneResult<ModelLaneRecoveryCheckpointRecord> {
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::RecoveryCheckpointRecord,
            self.record_recovery_checkpoint_source(input),
        ).await
    }

    async fn record_recovery_checkpoint_source(&self, input: NewModelLaneRecoveryCheckpoint) -> ModelLaneResult<ModelLaneRecoveryCheckpointRecord> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let scope = self.surreal_write_scope("record ModelLane recovery checkpoint")?;
        let original = crate::storage::surreal::current_record_user_scope()
            .ok_or_else(|| ModelLaneError::AuthorityDenied("checkpoint capture requires original authenticated Workspace/Create authority".into()))?;
        if original.action != ResourceAction::Create
            || original.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
            || original.session_id != scope.authenticated_session_id
        {
            return Err(ModelLaneError::AuthorityDenied("checkpoint capture requires original authenticated Workspace/Create authority".into()));
        }
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: ResourceKind::Workspace,
            external_id: scope.workspace_id.clone(),
        };
        if crate::storage::surreal::current_model_lane_subject().is_some_and(|current| {
            current.kind != subject.kind || current.external_id != subject.external_id
        }) {
            return Err(ModelLaneError::AuthorityDenied("checkpoint capture subject differs from its original workspace".into()));
        }
        let provider = self.provider().await?.clone();
        let store = self.clone();
        let run_id = input.run_id.clone();
        crate::storage::surreal::with_model_lane_subject(subject,
            provider.with_context_bundle_transaction(
                crate::storage::surreal::ContextCoordinationPurpose::RecoveryCheckpointRecord,
                run_id, Vec::new(), scope,
                move || async move { store.record_recovery_checkpoint_in_transaction(input).await },
            ),
        ).await
    }

    async fn record_recovery_checkpoint_in_transaction(&self, input: NewModelLaneRecoveryCheckpoint) -> ModelLaneResult<ModelLaneRecoveryCheckpointRecord> {
        validate_recovery_checkpoint(&input)?;
        let scope = self.surreal_write_scope("record ModelLane recovery checkpoint")?;
        let provider = self.provider().await?;
        let existing = provider
            .find_by_term(
                SurrealRecordKind::RecoveryCheckpoint,
                &format!("idempotency_key={}", input.idempotency_key),
                &scope,
            )
            .await?;
        if existing.len() > 1 {
            return Err(ModelLaneError::AmbiguousLookup(format!(
                "recovery checkpoint idempotency_key {}",
                input.idempotency_key
            )));
        }
        if let Some(existing) = existing.into_iter().next() {
            provider
                .validate_event_link(SurrealRecordKind::RecoveryCheckpoint, &existing, &scope)
                .await?;
            let membership: RecoveryCheckpointCloudEnvelope = serde_json::from_str(&existing.record_json)?;
            let existing = surreal_recovery_checkpoint_record(existing)?;
            ensure_idempotent_input_matches(
                "model_lane_recovery_checkpoint",
                &input.idempotency_key,
                &existing.inner,
                &input,
            )?;
            self.validate_checkpoint_cloud_membership(&existing, membership.cloud_consent_denial_membership.as_ref(), &scope).await?;
            return Ok(existing);
        }
        let run_row = provider
            .get(SurrealRecordKind::Run, &input.run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {}", input.run_id)))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        let run = surreal_run_record(run_row)?;
        require_equal(
            "model_lane_recovery_checkpoint.event_ledger_stream_id",
            &input.event_ledger_stream_id,
            "run.event_ledger_stream_id",
            &run.event_ledger_stream_id,
        )?;
        if let Some(lane_id) = input.lane_id.as_deref() {
            let lane_row = provider
                .get(SurrealRecordKind::Lane, lane_id, &scope)
                .await?
                .ok_or_else(|| ModelLaneError::NotFound(format!("lane_id {lane_id}")))?;
            provider
                .validate_event_link(SurrealRecordKind::Lane, &lane_row, &scope)
                .await?;
            let lane = surreal_lane_record(lane_row)?;
            require_equal(
                "recovery checkpoint run_id",
                &input.run_id,
                "lane.run_id",
                &lane.run_id,
            )?;
        }
        let high_watermark = provider
            .run_event_high_watermark(&input.run_id, &run.event_ledger_stream_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::IntegrityViolation(
                "checkpoint run has no exact-scope EventLedger high watermark".into(),
            ))?;
        if input.last_event_ledger_seq != high_watermark {
            let failure = ModelLaneRecoveryFailureKind::CorruptCheckpoint;
            return Err(ModelLaneError::InvalidInput(format!(
                "{} {} checkpoint {} must use the exact pre-write stream high-watermark",
                failure.code(), failure.as_str(), input.checkpoint_id,
            )));
        }
        let prepared = ModelLaneRecoveryCheckpointRecord {
            inner: input,
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
        };
        let stored = provider
            .put_recovery_checkpoint_atomic(
                SurrealModelLaneWrite {
                    kind: SurrealRecordKind::RecoveryCheckpoint,
                    event_ledger_stream_id: Some(prepared.event_ledger_stream_id.clone()),
                    aggregate_id: prepared.checkpoint_id.clone(),
                    run_id: prepared.run_id.clone(),
                    idempotency_key: prepared.idempotency_key.clone(),
                    record_json: serde_json::to_string(&prepared)?,
                    search_terms: recovery_checkpoint_search_terms(&prepared),
                    event_payload_json: scoped_surreal_event_payload(
                        "hsk.model_lane_recovery_checkpoint@1",
                        &prepared,
                        &scope,
                    )?,
                },
                prepared.lane_id.as_deref(),
                prepared.last_event_ledger_seq,
                &scope,
            )
            .await.map_err(recovery_cloud_provenance_error)?;
        provider
            .validate_event_link(SurrealRecordKind::RecoveryCheckpoint, &stored, &scope)
            .await?;
        let membership: RecoveryCheckpointCloudEnvelope = serde_json::from_str(&stored.record_json)?;
        let checkpoint = surreal_recovery_checkpoint_record(stored)?;
        self.validate_checkpoint_cloud_membership(&checkpoint, membership.cloud_consent_denial_membership.as_ref(), &scope).await?;
        Ok(checkpoint)
    }

    async fn validate_checkpoint_cloud_membership(
        &self,
        checkpoint: &ModelLaneRecoveryCheckpointRecord,
        membership: Option<&RecoveryCheckpointCloudMembership>,
        scope: &SurrealModelLaneScope,
    ) -> ModelLaneResult<Vec<ModelLaneCloudConsentDenialRecord>> {
        let membership = membership.ok_or(ModelLaneError::RecoveryProvenanceUnverifiable)?;
        if membership.schema_version != 1 || membership.observation != "checkpoint_prewrite"
            || membership.checkpoint_id != checkpoint.checkpoint_id
            || membership.run_id != checkpoint.run_id
            || membership.event_ledger_stream_id != checkpoint.event_ledger_stream_id
            || membership.last_event_ledger_seq != checkpoint.last_event_ledger_seq
            || membership.owner_account_id != scope.owner_account_id
            || membership.actor_principal_id != scope.actor_principal_id
            || membership.authenticated_session_id != scope.authenticated_session_id
            || membership.access_space_id != scope.access_space_id
            || membership.workspace_id != scope.workspace_id
        {
            return Err(ModelLaneError::RecoveryProvenanceUnverifiable);
        }
        let cloud_scope = CloudModelLaneScope {
            owner_account_id: scope.owner_account_id.clone(),
            actor_principal_id: scope.actor_principal_id.clone(),
            authenticated_session_id: scope.authenticated_session_id.clone(),
            access_space_id: scope.access_space_id.clone(),
            workspace_id: scope.workspace_id.clone(),
        };
        let cloud = &self.cloud_authority;
        let mut event_ids = BTreeSet::new();
        let mut previous: Option<(i64, String)> = None;
        let mut denials = Vec::with_capacity(membership.receipts.len());
        for member in &membership.receipts {
            let order = (member.event_seq, member.event_id.clone());
            if member.event_id.trim().is_empty() || member.lane_id.trim().is_empty()
                || member.event_seq <= 0 || member.event_seq > checkpoint.last_event_ledger_seq
                || member.payload_hash.len() != 64
                || !member.payload_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                || member.run_id != checkpoint.run_id
                || member.event_ledger_stream_id != checkpoint.event_ledger_stream_id
                || member.owner_account_id != scope.owner_account_id
                || member.actor_principal_id != scope.actor_principal_id
                || member.authenticated_session_id != scope.authenticated_session_id
                || member.access_space_id != scope.access_space_id
                || member.workspace_id != scope.workspace_id
                || !event_ids.insert(member.event_id.clone())
                || previous.as_ref().is_some_and(|previous| previous >= &order)
            {
                return Err(ModelLaneError::RecoveryProvenanceUnverifiable);
            }
            let row = cloud.validate_checkpoint_denial_member(
                &member.event_id, member.event_seq, &member.payload_hash,
                &member.run_id, &member.lane_id, &member.event_ledger_stream_id, &cloud_scope,
            ).await.map_err(recovery_cloud_provenance_error)?;
            let record: Value = serde_json::from_str(&row.record_json)?;
            let reason_code = record.get("reason_code").and_then(Value::as_str)
                .filter(|value| !value.is_empty()).ok_or(ModelLaneError::RecoveryProvenanceUnverifiable)?;
            let failure_kind = record.get("failure_kind").and_then(Value::as_str)
                .filter(|value| !value.is_empty()).ok_or(ModelLaneError::RecoveryProvenanceUnverifiable)?;
            denials.push(ModelLaneCloudConsentDenialRecord {
                event_id: row.event_id,
                event_ledger_seq: row.event_seq,
                run_id: member.run_id.clone(),
                lane_id: member.lane_id.clone(),
                reason_code: reason_code.to_owned(),
                failure_kind: failure_kind.to_owned(),
            });
            previous = Some(order);
        }
        Ok(denials)
    }

    /// Explicit recovery execution: a recovery event is written only under the authenticated
    /// Workspace/Update `model_lane.recovery.execute` operation with
    /// ContextCoordinationPurpose::RecoveryExecute (Master Spec 11.1.6.1 [WP012-P2-AUTH-R2-002];
    /// the deployed model_lane_authority write permission admits `recovery_event` rows only for
    /// `recovery_execute` with a held run fence and, when the event names a lane, a held lane
    /// fence). The run (and lane) coordination fences are acquired here; inside an already
    /// fenced recovery execution use `record_recovery_event_in_recovery`.
    pub async fn record_recovery_event(
        &self,
        input: NewModelLaneRecoveryEvent,
    ) -> ModelLaneResult<ModelLaneRecoveryEventRecord> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        validate_recovery_event(&input)?;
        let scope = self.surreal_write_scope("record ModelLane recovery event")?;
        let denied = || ModelLaneError::AuthorityDenied(
            "recovery event requires the original authenticated Workspace/Update model_lane.recovery.execute operation".into(),
        );
        let original = crate::storage::surreal::current_record_user_scope().ok_or_else(denied)?;
        if original.action != ResourceAction::Update
            || original.capability_id != "model_lane.recovery.execute"
            || original.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
            || original.session_id != scope.authenticated_session_id
        {
            return Err(denied());
        }
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: ResourceKind::Workspace,
            external_id: scope.workspace_id.clone(),
        };
        if crate::storage::surreal::current_model_lane_subject().is_some_and(|current| {
            current.kind != subject.kind || current.external_id != subject.external_id
        }) {
            return Err(ModelLaneError::AuthorityDenied(
                "recovery event subject differs from its original workspace".into(),
            ));
        }
        let provider = self.provider().await?.clone();
        let store = self.clone();
        let run_id = input.run_id.clone();
        let lane_ids = input.lane_id.iter().cloned().collect::<Vec<_>>();
        crate::storage::surreal::with_model_lane_subject(subject,
            provider.with_context_bundle_transaction(
                crate::storage::surreal::ContextCoordinationPurpose::RecoveryExecute,
                run_id, lane_ids, scope,
                move || async move { store.record_recovery_event_in_recovery(input).await },
            ),
        ).await
    }

    /// Recovery-event write inside an already fenced RecoveryExecute operation
    /// (recover_run_after_restart orphan receipts).
    async fn record_recovery_event_in_recovery(
        &self,
        mut input: NewModelLaneRecoveryEvent,
    ) -> ModelLaneResult<ModelLaneRecoveryEventRecord> {
        validate_recovery_event(&input)?;
        let scope = self.surreal_write_scope("record ModelLane recovery event")?;
        let provider = self.provider().await?;
        let existing = provider
            .find_by_term(
                SurrealRecordKind::RecoveryEvent,
                &format!("idempotency_key={}", input.idempotency_key),
                &scope,
            )
            .await?;
        if existing.len() > 1 {
            return Err(ModelLaneError::AmbiguousLookup(format!(
                "recovery event idempotency_key {}",
                input.idempotency_key
            )));
        }
        if let Some(existing) = existing.into_iter().next() {
            provider
                .validate_event_link(SurrealRecordKind::RecoveryEvent, &existing, &scope)
                .await?;
            let existing = surreal_recovery_event_record(existing)?;
            input.replay_order_seq = existing.replay_order_seq;
            ensure_idempotent_input_matches(
                "model_lane_recovery_event",
                &input.idempotency_key,
                &existing.inner,
                &input,
            )?;
            return Ok(existing);
        }
        let run_row = provider
            .get(SurrealRecordKind::Run, &input.run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {}", input.run_id)))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        let run = surreal_run_record(run_row)?;
        require_equal(
            "model_lane_recovery_event.event_ledger_stream_id",
            &input.event_ledger_stream_id,
            "run.event_ledger_stream_id",
            &run.event_ledger_stream_id,
        )?;
        if let Some(lane_id) = input.lane_id.as_deref() {
            let lane_row = provider
                .get(SurrealRecordKind::Lane, lane_id, &scope)
                .await?
                .ok_or_else(|| ModelLaneError::NotFound(format!("lane_id {lane_id}")))?;
            provider
                .validate_event_link(SurrealRecordKind::Lane, &lane_row, &scope)
                .await?;
            let lane = surreal_lane_record(lane_row)?;
            require_equal(
                "recovery event run_id",
                &input.run_id,
                "lane.run_id",
                &lane.run_id,
            )?;
        }
        for _ in 0..8 {
            input.replay_order_seq = provider
                .next_recovery_order_seq(&input.run_id, &scope)
                .await?;
            let prepared = ModelLaneRecoveryEventRecord {
                inner: input.clone(),
                event_ledger_event_id: String::new(),
                event_ledger_seq: 0,
                event_stream_version: 0,
                transaction_seq: 0,
            };
            let stored = provider
                .put_recovery_event_atomic(
                    SurrealModelLaneWrite {
                        kind: SurrealRecordKind::RecoveryEvent,
                        event_ledger_stream_id: Some(prepared.event_ledger_stream_id.clone()),
                        aggregate_id: prepared.recovery_event_id.clone(),
                        run_id: prepared.run_id.clone(),
                        idempotency_key: prepared.idempotency_key.clone(),
                        record_json: serde_json::to_string(&prepared)?,
                        search_terms: recovery_event_search_terms(&prepared),
                        event_payload_json: scoped_surreal_event_payload(
                            "hsk.model_lane_recovery_event@2",
                            &prepared,
                            &scope,
                        )?,
                    },
                    prepared.lane_id.as_deref(),
                    prepared.source_event_ledger_seq,
                    prepared.replay_order_seq,
                    &scope,
                )
                .await?;
            if let Some(stored) = stored {
                provider
                    .validate_event_link(SurrealRecordKind::RecoveryEvent, &stored, &scope)
                    .await?;
                return surreal_recovery_event_record(stored);
            }
        }
        Err(ModelLaneError::IntegrityViolation(format!(
            "recovery event {} could not acquire the next scoped replay order",
            input.recovery_event_id
        )))
    }

    pub async fn record_lane_lease(
        &self,
        input: NewModelLaneLease,
    ) -> ModelLaneResult<ModelLaneLeaseRecord> {
        validate_lane_lease(&input)?;
        let scope = self.surreal_write_scope("record ModelLane lease")?;
        let provider = self.provider().await?;
        let store = self.clone();
        provider.with_context_bundle_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::LaneLeaseRecord,
            input.run_id.clone(), input.lane_id.iter().cloned().collect(), scope,
            move || async move { store.record_lane_lease_in_transaction(input).await },
        ).await
    }

    async fn record_lane_lease_in_transaction(
        &self,
        input: NewModelLaneLease,
    ) -> ModelLaneResult<ModelLaneLeaseRecord> {
        let scope = self.surreal_write_scope("record ModelLane lease")?;
        let provider = self.provider().await?;
        let run_row = provider
            .get(SurrealRecordKind::Run, &input.run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {}", input.run_id)))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        let run = surreal_run_record(run_row)?;
        require_equal(
            "model_lane_lease.event_ledger_stream_id",
            &input.event_ledger_stream_id,
            "run.event_ledger_stream_id",
            &run.event_ledger_stream_id,
        )?;
        if let Some(lane_id) = input.lane_id.as_deref() {
            let lane_row = provider
                .get(SurrealRecordKind::Lane, lane_id, &scope)
                .await?
                .ok_or_else(|| ModelLaneError::NotFound(format!("lane_id {lane_id}")))?;
            provider
                .validate_event_link(SurrealRecordKind::Lane, &lane_row, &scope)
                .await?;
            let lane = surreal_lane_record(lane_row)?;
            require_equal("lease.run_id", &input.run_id, "lane.run_id", &lane.run_id)?;
        }
        let existing = provider
            .find_by_term(
                SurrealRecordKind::Lease,
                &format!("idempotency_key={}", input.idempotency_key),
                &scope,
            )
            .await?;
        if existing.len() > 1 {
            return Err(ModelLaneError::AmbiguousLookup(format!(
                "lease idempotency_key {}",
                input.idempotency_key
            )));
        }
        if let Some(existing) = existing.into_iter().next() {
            provider
                .validate_event_link(SurrealRecordKind::Lease, &existing, &scope)
                .await?;
            let existing = surreal_lease_record(existing)?;
            ensure_idempotent_input_matches(
                "model_lane_lease",
                &input.idempotency_key,
                &existing.inner,
                &input,
            )?;
            return Ok(existing);
        }
        let prepared = ModelLaneLeaseRecord {
            inner: input,
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
        };
        let stored = provider
            .put_context_immutable(
                SurrealRecordKind::Lease,
                &prepared.lease_id,
                &prepared.run_id,
                &prepared.idempotency_key,
                serde_json::to_string(&prepared)?,
                lease_search_terms(&prepared),
                scoped_surreal_event_payload("hsk.model_lane_lease@1", &prepared, &scope)?,
                &scope,
            )
            .await?;
        provider
            .validate_event_link(SurrealRecordKind::Lease, &stored, &scope)
            .await?;
        surreal_lease_record(stored)
    }

    pub async fn record_diagnostic_tier_status(
        &self,
        input: NewModelLaneDiagnosticTierStatus,
    ) -> ModelLaneResult<ModelLaneDiagnosticTierStatusRecord> {
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::DiagnosticRecord,
            self.record_diagnostic_tier_status_source(input),
        ).await
    }

    async fn record_diagnostic_tier_status_source(&self, input: NewModelLaneDiagnosticTierStatus) -> ModelLaneResult<ModelLaneDiagnosticTierStatusRecord> {
        validate_diagnostic_tier_status(&input)?;
        let scope = self.surreal_write_scope("record ModelLane diagnostic tier")?;
        let provider = self.provider().await?;
        let run_row = provider
            .get(SurrealRecordKind::Run, &input.run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {}", input.run_id)))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        let run = surreal_run_record(run_row)?;
        require_equal(
            "diagnostic_tier.event_ledger_stream_id",
            &input.event_ledger_stream_id,
            "run.event_ledger_stream_id",
            &run.event_ledger_stream_id,
        )?;
        let existing = provider
            .find_by_term(
                SurrealRecordKind::DiagnosticTier,
                &format!("idempotency_key={}", input.idempotency_key),
                &scope,
            )
            .await?;
        if existing.len() > 1 {
            return Err(ModelLaneError::AmbiguousLookup(format!(
                "diagnostic tier idempotency_key {}",
                input.idempotency_key
            )));
        }
        if let Some(existing) = existing.into_iter().next() {
            provider
                .validate_event_link(SurrealRecordKind::DiagnosticTier, &existing, &scope)
                .await?;
            let existing = surreal_diagnostic_tier_record(existing)?;
            ensure_idempotent_input_matches(
                "model_lane_diagnostic_tier",
                &input.idempotency_key,
                &existing.inner,
                &input,
            )?;
            return Ok(existing);
        }
        let prepared = ModelLaneDiagnosticTierStatusRecord {
            inner: input,
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
        };
        let stored = provider
            .put_immutable(
                SurrealRecordKind::DiagnosticTier,
                &prepared.diagnostic_status_id,
                &prepared.run_id,
                &prepared.idempotency_key,
                serde_json::to_string(&prepared)?,
                diagnostic_tier_search_terms(&prepared),
                scoped_surreal_event_payload(
                    "hsk.model_lane_diagnostic_tier@1",
                    &prepared,
                    &scope,
                )?,
                &scope,
            )
            .await?;
        provider
            .validate_event_link(SurrealRecordKind::DiagnosticTier, &stored, &scope)
            .await?;
        surreal_diagnostic_tier_record(stored)
    }

    /// Navigation returns scalar receipts. A direct diagnostics read revalidates its own grant.
    pub async fn diagnostic_tier_posture(
        &self,
        run_id: &str,
        behavior_id: &str,
    ) -> ModelLaneResult<ModelLaneDiagnosticTierPosture> {
        require_token("run_id", run_id)?;
        require_token("behavior_id", behavior_id)?;
        use crate::storage::surreal::{
            current_record_user_scope, resource_authority::ResourceAction,
            ContextCoordinationPurpose::RoutingDiagnosticsRead,
        };

        if let Some(scope) = current_record_user_scope() {
            if scope.capability_id == "model_lane.navigation.read" {
                return Err(ModelLaneError::AuthorityDenied(
                    "navigation cannot read private diagnostic records".into(),
                ));
            }
            if scope.action == ResourceAction::Read && scope.capability_id == "diagnostics.read" {
                let store = self.clone();
                let run_id = run_id.to_owned();
                let behavior_id = behavior_id.to_owned();
                return self
                    .with_routing_read_operation(
                        "diagnostics.read",
                        RoutingDiagnosticsRead,
                        run_id.clone(),
                        String::new(),
                        move || async move {
                            store
                                .diagnostic_tier_posture_source(&run_id, &behavior_id)
                                .await
                        },
                    )
                    .await;
            }
        }
        self.diagnostic_tier_posture_source(run_id, behavior_id)
            .await
    }

    async fn diagnostic_tier_posture_source(
        &self,
        run_id: &str,
        behavior_id: &str,
    ) -> ModelLaneResult<ModelLaneDiagnosticTierPosture> {
        let scope = self.surreal_read_scope("read ModelLane diagnostic tier posture")?;
        let provider = self.provider().await?;
        let mut latest_by_tier = BTreeMap::new();
        let visible = provider
            .list_run(SurrealRecordKind::DiagnosticTier, run_id, &scope)
            .await?;
        for stored in visible {
            provider
                .validate_event_link(SurrealRecordKind::DiagnosticTier, &stored, &scope)
                .await?;
            let record = surreal_diagnostic_tier_record(stored)?;
            if record.behavior_id == behavior_id {
                latest_by_tier.insert(record.tier.as_str().to_owned(), record);
            }
        }
        Ok(ModelLaneDiagnosticTierPosture {
            run_id: run_id.to_string(),
            behavior_id: behavior_id.to_string(),
            tiers: latest_by_tier.into_values().collect(),
        })
    }

    pub async fn validate_diagnostic_tier_posture(
        &self,
        run_id: &str,
        behavior_id: &str,
    ) -> ModelLaneResult<ModelLaneDiagnosticTierPosture> {
        Self::validate_diagnostic_tiers(self.diagnostic_tier_posture(run_id, behavior_id).await?)
    }

    fn validate_diagnostic_tiers(
        posture: ModelLaneDiagnosticTierPosture,
    ) -> ModelLaneResult<ModelLaneDiagnosticTierPosture> {
        let behavior_id = &posture.behavior_id;
        let have_flight = posture
            .tiers
            .iter()
            .any(|tier| tier.tier == ModelLaneDiagnosticTier::FlightRecorder);
        let have_internal = posture
            .tiers
            .iter()
            .any(|tier| tier.tier == ModelLaneDiagnosticTier::InternalDiagnostics);
        let have_palmistry = posture
            .tiers
            .iter()
            .any(|tier| tier.tier == ModelLaneDiagnosticTier::Palmistry);
        if posture
            .tiers
            .iter()
            .any(|tier| tier.state == ModelLaneDiagnosticTierState::Missing)
        {
            return Err(ModelLaneError::InvalidInput(format!(
                "HBR-INT-009 diagnostic posture for {behavior_id} contains missing tier state"
            )));
        }
        if !have_flight {
            return Err(ModelLaneError::InvalidInput(format!(
                "HBR-INT-009 diagnostic posture for {behavior_id} requires FlightRecorder/EventLedger tier"
            )));
        }
        if have_flight && (!have_internal || !have_palmistry) {
            return Err(ModelLaneError::InvalidInput(format!(
                "HBR-INT-009 diagnostic posture for {behavior_id} is FlightRecorder-only; missing internal_diagnostics or palmistry tier"
            )));
        }
        if !have_internal || !have_palmistry {
            return Err(ModelLaneError::InvalidInput(format!(
                "HBR-INT-009 diagnostic posture for {behavior_id} requires internal_diagnostics and palmistry tier records"
            )));
        }
        for tier in &posture.tiers {
            if tier.state == ModelLaneDiagnosticTierState::DeferredWithReason
                && tier.follow_up_ref.is_none()
            {
                return Err(ModelLaneError::InvalidInput(format!(
                    "HBR-INT-009 deferred tier {} for {behavior_id} requires follow_up_ref",
                    tier.tier.as_str()
                )));
            }
        }
        Ok(posture)
    }

    pub async fn record_mt_runtime_status(
        &self,
        input: NewModelLaneMtRuntimeStatus,
    ) -> ModelLaneResult<ModelLaneMtRuntimeStatusRecord> {
        validate_mt_runtime_status(&input)?;
        let scope = self.surreal_write_scope("record ModelLane MT runtime status")?;
        let provider = self.provider().await?;
        let store = self.clone();
        provider.with_context_bundle_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::MtRuntimeStatusRecord,
            input.run_id.clone(), Vec::new(), scope,
            move || async move { store.record_mt_runtime_status_in_transaction(input).await },
        ).await
    }

    async fn record_mt_runtime_status_in_transaction(
        &self,
        input: NewModelLaneMtRuntimeStatus,
    ) -> ModelLaneResult<ModelLaneMtRuntimeStatusRecord> {
        let scope = self.surreal_write_scope("record ModelLane MT runtime status")?;
        let provider = self.provider().await?;
        let run_row = provider
            .get(SurrealRecordKind::Run, &input.run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {}", input.run_id)))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        let run = surreal_run_record(run_row)?;
        require_equal(
            "model_lane_mt_runtime_status.event_ledger_stream_id",
            &input.event_ledger_stream_id,
            "run.event_ledger_stream_id",
            &run.event_ledger_stream_id,
        )?;
        let existing = provider
            .find_by_term(
                SurrealRecordKind::MtRuntimeStatus,
                &format!("idempotency_key={}", input.idempotency_key),
                &scope,
            )
            .await?;
        if existing.len() > 1 {
            return Err(ModelLaneError::AmbiguousLookup(format!(
                "MT runtime status idempotency_key {}",
                input.idempotency_key
            )));
        }
        if let Some(existing) = existing.into_iter().next() {
            provider
                .validate_event_link(SurrealRecordKind::MtRuntimeStatus, &existing, &scope)
                .await?;
            let existing = surreal_mt_runtime_status_record(existing)?;
            ensure_idempotent_input_matches(
                "model_lane_mt_runtime_status",
                &input.idempotency_key,
                &existing.inner,
                &input,
            )?;
            return Ok(existing);
        }
        let prepared = ModelLaneMtRuntimeStatusRecord {
            inner: input,
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
        };
        let stored = provider
            .put_context_immutable(
                SurrealRecordKind::MtRuntimeStatus,
                &prepared.mt_status_id,
                &prepared.run_id,
                &prepared.idempotency_key,
                serde_json::to_string(&prepared)?,
                mt_runtime_status_search_terms(&prepared),
                scoped_surreal_event_payload(
                    "hsk.model_lane_mt_runtime_status@1",
                    &prepared,
                    &scope,
                )?,
                &scope,
            )
            .await?;
        provider
            .validate_event_link(SurrealRecordKind::MtRuntimeStatus, &stored, &scope)
            .await?;
        surreal_mt_runtime_status_record(stored)
    }

    /// Recover latest restartable/reclaimable checkpoints inside the store's
    /// exact five-field resource scope. Process-level cross-scope discovery is
    /// owned by the capability-gated ProcessLedger stale-session source.
    pub async fn recover_restartable_runs_at_boot(
        &self,
    ) -> ModelLaneResult<Vec<ModelLaneRecoveredRun>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let scope = self.surreal_write_scope("recover restartable ModelLane runs at boot")?;
        let original = crate::storage::surreal::current_record_user_scope()
            .ok_or_else(|| ModelLaneError::AuthorityDenied(
                "boot recovery requires original authenticated Workspace/Update authority".into(),
            ))?;
        if original.action != ResourceAction::Update
            || original.capability_id != "model_lane.recovery.execute"
            || original.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
            || original.session_id != scope.authenticated_session_id
            || !matches!(crate::storage::surreal::current_model_lane_subject(), Some(subject)
                if subject.kind == ResourceKind::Workspace && subject.external_id == scope.workspace_id)
        {
            return Err(ModelLaneError::AuthorityDenied(
                "boot recovery requires exact original Workspace/Update model_lane.recovery.execute authority".into(),
            ));
        }
        let provider = self.provider().await?;
        let discovered_runs = crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::RecoveryExecute,
            provider.discover_recovery_run_identity_candidates(&scope),
        ).await?;
        let mut latest = BTreeMap::<String, ModelLaneRecoveryCheckpointRecord>::new();
        for run_id in discovered_runs {
            let checkpoint_scope = self.surreal_write_scope("select canonical boot recovery checkpoint")?;
            let reader = provider.clone();
            let selected_run = run_id.clone();
            let checkpoints = provider.with_context_bundle_transaction(
                crate::storage::surreal::ContextCoordinationPurpose::RecoveryExecute,
                run_id, Vec::new(), checkpoint_scope.clone(),
                move || async move {
                    let row = reader.get(SurrealRecordKind::Run, &selected_run, &checkpoint_scope)
                        .await?.ok_or_else(|| ModelLaneError::AuthorityDenied(
                            "boot recovery authority is unavailable".into(),
                        ))?;
                    reader.validate_event_link(SurrealRecordKind::Run, &row, &checkpoint_scope).await?;
                    let run = surreal_run_record(row.clone())?;
                    reader.run_event_high_watermark(&selected_run, &run.event_ledger_stream_id, &checkpoint_scope)
                        .await?.ok_or_else(|| ModelLaneError::IntegrityViolation(
                            "boot recovery run has no exact-scope EventLedger high watermark".into(),
                        ))?;
                    let proof = reader.recovery_run_proof(
                        &row, &run.event_ledger_stream_id, &checkpoint_scope).await?;
                    let rows = reader.recovery_checkpoints_from_ledger(
                        &selected_run, &run.event_ledger_stream_id, &proof, &checkpoint_scope).await?;
                    let mut checkpoints = Vec::with_capacity(rows.len());
                    for row in rows {
                        let checkpoint = surreal_recovery_checkpoint_record(row)?;
                        if checkpoint.event_ledger_stream_id == run.event_ledger_stream_id {
                            checkpoints.push(checkpoint);
                        }
                    }
                    Ok::<_, ModelLaneError>(checkpoints)
                },
            ).await?;
            for checkpoint in checkpoints {
                let replace = latest.get(&checkpoint.run_id).map_or(true, |current| {
                    current.event_ledger_seq < checkpoint.event_ledger_seq
                });
                if replace {
                    latest.insert(checkpoint.run_id.clone(), checkpoint);
                }
            }
        }
        let run_ids: Vec<String> = latest
            .into_values()
            .filter(|checkpoint| {
                checkpoint.recovery_state == ModelLaneRecoveryState::Restartable
                    || checkpoint.recovery_state == ModelLaneRecoveryState::Reclaimable
            })
            .map(|checkpoint| checkpoint.run_id.clone())
            .collect();
        let mut recovered = Vec::with_capacity(run_ids.len());
        for run_id in run_ids {
            recovered.push(self.recover_run_after_restart(&run_id).await?);
        }
        Ok(recovered)
    }

    pub async fn recover_run_after_restart(
        &self,
        run_id: &str,
    ) -> ModelLaneResult<ModelLaneRecoveredRun> {
        require_token("run_id", run_id)?;
        self.recover_run_after_restart_fenced(run_id, Utc::now())
            .await
    }

    #[cfg(feature = "surreal-test-support")]
    pub async fn test_recover_run_after_restart_at(
        &self,
        run_id: &str,
        now: DateTime<Utc>,
    ) -> ModelLaneResult<ModelLaneRecoveredRun> {
        require_token("run_id", run_id)?;
        self.recover_run_after_restart_fenced(run_id, now).await
    }

    async fn recover_run_after_restart_fenced(
        &self,
        run_id: &str,
        now: DateTime<Utc>,
    ) -> ModelLaneResult<ModelLaneRecoveredRun> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let scope = self.surreal_write_scope("recover ModelLane run after restart")?;
        let original = crate::storage::surreal::current_record_user_scope()
            .ok_or_else(|| ModelLaneError::AuthorityDenied(
                "recovery execution requires original authenticated Workspace/Update authority".into(),
            ))?;
        if original.action != ResourceAction::Update
            || original.capability_id != "model_lane.recovery.execute"
            || original.workspace_id.as_deref() != Some(scope.workspace_id.as_str())
            || original.session_id != scope.authenticated_session_id
        {
            return Err(ModelLaneError::AuthorityDenied(
                "recovery execution requires exact original Workspace/Update model_lane.recovery.execute authority".into(),
            ));
        }
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: ResourceKind::Workspace,
            external_id: scope.workspace_id.clone(),
        };
        if crate::storage::surreal::current_model_lane_subject().is_some_and(|current| {
            current.kind != subject.kind || current.external_id != subject.external_id
        }) {
            return Err(ModelLaneError::AuthorityDenied(
                "recovery execution subject differs from its original workspace".into(),
            ));
        }
        let provider = self.provider().await?.clone();
        let store = self.clone();
        let run_id = run_id.to_owned();
        crate::storage::surreal::with_model_lane_subject(subject,
            provider.with_context_bundle_transaction(
                crate::storage::surreal::ContextCoordinationPurpose::RecoveryExecute,
                run_id.clone(), Vec::new(), scope,
                move || async move {
                    store.recover_run_after_restart_in_transaction(&run_id, now).await
                },
            ),
        ).await
    }

    async fn recover_run_after_restart_in_transaction(
        &self,
        run_id: &str,
        now: DateTime<Utc>,
    ) -> ModelLaneResult<ModelLaneRecoveredRun> {
        let scope = self.surreal_write_scope("recover ModelLane run after restart")?;
        let provider = self.provider().await?;
        let step = RecoveryBodyStep::begin("body.run");
        let run_row = provider
            .get(SurrealRecordKind::Run, run_id, &scope)
            .await?
            .ok_or_else(|| ModelLaneError::NotFound(format!("run_id {run_id}")))?;
        provider
            .validate_event_link(SurrealRecordKind::Run, &run_row, &scope)
            .await?;
        let canonical_run = surreal_run_record(run_row.clone())?;
        step.ok();
        let step = RecoveryBodyStep::begin("body.run_proof");
        let run_proof = provider
            .recovery_run_proof(&run_row, &canonical_run.event_ledger_stream_id, &scope)
            .await?;
        step.ok();
        let step = RecoveryBodyStep::begin("body.checkpoint_envelope");
        let checkpoint_rows = provider
            .recovery_checkpoints_from_ledger(run_id, &canonical_run.event_ledger_stream_id, &run_proof, &scope)
            .await?;
        step.ok();
        let mut checkpoints = Vec::with_capacity(checkpoint_rows.len());
        for row in checkpoint_rows {
            let membership: RecoveryCheckpointCloudEnvelope = serde_json::from_str(&row.record_json)?;
            checkpoints.push((surreal_recovery_checkpoint_record(row)?, membership.cloud_consent_denial_membership));
        }
        let (checkpoint, cloud_membership) = checkpoints
            .into_iter()
            .filter(|(checkpoint, _)| {
                checkpoint.event_ledger_stream_id == canonical_run.event_ledger_stream_id
            })
            .max_by_key(|(checkpoint, _)| checkpoint.event_ledger_seq)
            .ok_or_else(|| {
                let failure = ModelLaneRecoveryFailureKind::MissingCheckpoint;
                ModelLaneError::NotFound(format!(
                    "{} {} recovery checkpoint for run_id {run_id}",
                    failure.code(), failure.as_str(),
                ))
            })?;
        require_equal(
            "recovery_checkpoint.event_ledger_stream_id",
            &checkpoint.event_ledger_stream_id,
            "canonical_run.event_ledger_stream_id",
            &canonical_run.event_ledger_stream_id,
        )?;
        let checkpoint_bound_event_ledger_seq = checkpoint.last_event_ledger_seq;
        // The proof holds the receipt of the current version of every lane. A checkpoint may name an earlier one.
        let recorded_lanes = provider.recorded_lanes(run_id, &scope).await?;
        let run_contains_event = |event_seq: i64| {
            run_proof.contains_event_sequence(event_seq)
                || recorded_lanes.contains_event_sequence(&canonical_run.event_ledger_stream_id, event_seq)
        };
        if !run_contains_event(checkpoint_bound_event_ledger_seq) {
            let failure = ModelLaneRecoveryFailureKind::CorruptCheckpoint;
            return Err(ModelLaneError::IntegrityViolation(format!(
                "{} {} checkpoint {} references an event outside its exact scoped run stream",
                failure.code(), failure.as_str(), checkpoint.checkpoint_id,
            )));
        }
        let step = RecoveryBodyStep::begin("body.cloud_membership");
        let cloud_consent_denials = self.validate_checkpoint_cloud_membership(
            &checkpoint, cloud_membership.as_ref(), &scope,
        ).await?;
        step.ok();
        // Replay validates the stored CRDT binding of every message it returns, on this transaction.
        // Calling the source directly keeps those reads under this operation's recovery purpose.
        let mut replay = self.replay_run_source(run_id).await?;
        Self::require_recorded_lanes(&recorded_lanes, &replay.lanes)?;
        #[cfg(feature = "test-utils")]
        provider.test_recovery_body_pause(run_id).await;
        // The complete replayed membership, before the bound below narrows it: the closing authority
        // read must find exactly these rows.
        let replayed_message_count = replay.messages.len();
        let replayed_message_ids: BTreeSet<String> = replay
            .messages
            .iter()
            .map(|message| message.message_id.clone())
            .collect();
        // Nothing has been written in this transaction yet, so the proof still names the stream head.
        let high_watermark = run_proof
            .high_watermark()
            .ok_or_else(|| {
                ModelLaneError::IntegrityViolation(format!(
                    "run {run_id} has no exact-scope EventLedger high watermark"
                ))
            })?;
        let forward_bound_event_ledger_seq = if replay
            .messages
            .iter()
            .any(|message| message.event_ledger_seq > checkpoint_bound_event_ledger_seq)
        {
            high_watermark
        } else {
            checkpoint_bound_event_ledger_seq
        };
        // A lane that was stored by then stays, in its current state, also when it ended or restarted later.
        replay.lanes.retain(|lane| recorded_lanes.first_event_sequence(&lane.lane_id)
            .is_some_and(|first| first <= forward_bound_event_ledger_seq));
        replay.messages.retain(|message| message.event_ledger_seq <= forward_bound_event_ledger_seq);
        let step = RecoveryBodyStep::begin("body.recovery_events");
        let recovery_rows = provider
            .list_run(SurrealRecordKind::RecoveryEvent, run_id, &scope)
            .await?;
        let mut canonical_recovery_events = Vec::with_capacity(recovery_rows.len());
        for row in recovery_rows {
            provider
                .validate_event_link(SurrealRecordKind::RecoveryEvent, &row, &scope)
                .await?;
            let event = surreal_recovery_event_record(row)?;
            require_equal(
                "recovery_event.event_ledger_stream_id",
                &event.event_ledger_stream_id,
                "checkpoint.event_ledger_stream_id",
                &checkpoint.event_ledger_stream_id,
            )?;
            if let Some(source_seq) = event.source_event_ledger_seq {
                if !run_contains_event(source_seq) {
                    return Err(ModelLaneError::IntegrityViolation(format!(
                        "recovery event {} references an event outside its exact scoped run stream",
                        event.recovery_event_id
                    )));
                }
            }
            canonical_recovery_events.push(event);
        }
        step.ok();
        // Orphan writes below advance the stream; the pre-write proof must not be consulted after them.
        drop(run_proof);
        validate_contiguous_recovery_order(run_id, &canonical_recovery_events)?;
        let mut recovery_events: Vec<_> = canonical_recovery_events.iter()
            .filter(|event| event.event_ledger_seq <= forward_bound_event_ledger_seq
                || event.event_kind == ModelLaneRecoveryEventKind::OrphanDetected)
            .cloned()
            .collect();
        let step = RecoveryBodyStep::begin("body.payload_refs");
        validate_recovery_payload_refs_surreal(
            provider, &scope, &checkpoint, forward_bound_event_ledger_seq, &replay.messages,
        ).await?;
        validate_recovery_crdt_posture_surreal(
            provider,
            &scope,
            &recovery_events,
            &replay.messages,
        )
        .await?;
        step.ok();
        let step = RecoveryBodyStep::begin("body.leases");
        let lease_rows = provider
            .list_run(SurrealRecordKind::Lease, run_id, &scope)
            .await?;
        let mut leases = Vec::with_capacity(lease_rows.len());
        for row in lease_rows {
            provider
                .validate_event_link(SurrealRecordKind::Lease, &row, &scope)
                .await?;
            leases.push(surreal_lease_record(row)?);
        }
        step.ok();
        let mut active_leases = Vec::new();
        let mut reclaimable_lease_ids = Vec::new();
        for lease in leases {
            if lease.state != ModelLaneLeaseState::Active {
                continue;
            }
            let expires = parse_utc("lease_expires_at_utc", &lease.lease_expires_at_utc)?;
            if expires > now {
                active_leases.push(lease);
            } else {
                let authoritative_lane = if let Some(lane_id) = lease.lane_id.as_deref() {
                    let row = provider
                        .get(SurrealRecordKind::Lane, lane_id, &scope)
                        .await?
                        .ok_or_else(|| ModelLaneError::NotFound(format!("lane_id {lane_id}")))?;
                    provider
                        .validate_event_link(SurrealRecordKind::Lane, &row, &scope)
                        .await?;
                    let lane = surreal_lane_record(row)?;
                    require_equal("recovery lease run_id", run_id, "lane.run_id", &lane.run_id)?;
                    Some(lane)
                } else {
                    None
                };
                if !canonical_recovery_events.iter().any(|event| {
                    event.event_kind == ModelLaneRecoveryEventKind::OrphanDetected
                        && event.lease_id.as_deref() == Some(lease.lease_id.as_str())
                }) {
                    let step = RecoveryBodyStep::begin("body.orphan_write");
                    let orphan_event = self
                        .record_orphan_recovery_event(
                            &checkpoint,
                            &lease,
                            authoritative_lane.as_ref(),
                        )
                        .await?;
                    step.ok();
                    canonical_recovery_events.push(orphan_event.clone());
                    recovery_events.push(orphan_event);
                }
                reclaimable_lease_ids.push(lease.lease_id.clone());
            }
        }
        validate_contiguous_recovery_order(run_id, &canonical_recovery_events)?;
        let step = RecoveryBodyStep::begin("body.mt_status");
        let mt_rows = provider
            .list_run(SurrealRecordKind::MtRuntimeStatus, run_id, &scope)
            .await?;
        let mut mt_runtime_statuses = Vec::new();
        for row in mt_rows {
            provider
                .validate_event_link(SurrealRecordKind::MtRuntimeStatus, &row, &scope)
                .await?;
            if row.event_seq <= forward_bound_event_ledger_seq {
                mt_runtime_statuses.push(surreal_mt_runtime_status_record(row)?);
            }
        }
        step.ok();
        // Document grants can expire while this body runs, and the final fences do not evaluate
        // document access. The run and message row permissions do, so both are read again as the last
        // step: a row that is no longer readable denies the whole recovery.
        let step = RecoveryBodyStep::begin("body.final_authority");
        let final_run = provider.get(SurrealRecordKind::Run, run_id, &scope).await?;
        let final_messages = provider
            .list_run(SurrealRecordKind::Message, run_id, &scope)
            .await?;
        let final_message_count = final_messages.len();
        let final_message_ids: BTreeSet<String> = final_messages
            .into_iter()
            .map(|row| row.aggregate_id)
            .collect();
        if final_run.as_ref() != Some(&run_row)
            || final_message_count != replayed_message_count
            || final_message_ids != replayed_message_ids
        {
            return Err(crdt_authority_denied(
                "recovered run or message authority is no longer available",
            ));
        }
        step.ok();
        Ok(ModelLaneRecoveredRun {
            replay,
            checkpoint,
            recovery_events,
            active_leases,
            reclaimable_lease_ids,
            cloud_consent_denials,
            mt_runtime_statuses,
        })
    }

    async fn record_orphan_recovery_event(
        &self,
        checkpoint: &ModelLaneRecoveryCheckpointRecord,
        lease: &ModelLaneLeaseRecord,
        authoritative_lane: Option<&ModelLaneRecord>,
    ) -> ModelLaneResult<ModelLaneRecoveryEventRecord> {
        self.record_recovery_event_in_recovery(NewModelLaneRecoveryEvent {
            recovery_event_id: format!(
                "recovery-event-orphan-{}-{}",
                checkpoint.checkpoint_id, lease.lease_id
            ),
            run_id: checkpoint.run_id.clone(),
            lane_id: lease.lane_id.clone(),
            trace_id: authoritative_lane
                .map(|lane| lane.trace_id.clone())
                .unwrap_or_else(|| format!("trace-{}", checkpoint.run_id)),
            span_id: format!("span-orphan-{}", lease.lease_id),
            parent_span_id: authoritative_lane.map(|lane| lane.lane_span_id.clone()),
            linked_span_contexts: vec![format!(
                "eventledger://{}/{}",
                checkpoint.event_ledger_stream_id, lease.event_ledger_seq
            )],
            session_id: Some(
                authoritative_lane
                    .map(|lane| lane.session_id.clone())
                    .unwrap_or_else(|| checkpoint.session_id.clone()),
            ),
            model_session_id: Some(
                authoritative_lane
                    .map(|lane| lane.model_session_id.clone())
                    .unwrap_or_else(|| checkpoint.model_session_id.clone()),
            ),
            event_kind: ModelLaneRecoveryEventKind::OrphanDetected,
            recovery_status: ModelLaneRecoveryStatus::Observed,
            // The transaction-scoped tail allocator replaces this placeholder.
            replay_order_seq: 1,
            source_event_ledger_seq: Some(lease.event_ledger_seq),
            payload_refs: Vec::new(),
            artifact_refs: vec![lease.scope_ref.clone()],
            crdt_base_snapshot_ref: None,
            crdt_state_vector: None,
            crdt_stale_base_ref: None,
            lease_id: Some(lease.lease_id.clone()),
            failure_kind: Some(ModelLaneRecoveryFailureKind::OrphanedSubagent),
            error_code: Some(ModelLaneRecoveryFailureKind::OrphanedSubagent.code().into()),
            replay_hint: "Expired active lease detected during checkpoint recovery; lane is reclaimable before relaunch".into(),
            event_ledger_stream_id: checkpoint.event_ledger_stream_id.clone(),
            work_packet_id: lease.work_packet_id.clone(),
            micro_task_id: lease.micro_task_id.clone(),
            task_board_id: lease.task_board_id.clone(),
            owner_session: lease.owner_session.clone(),
            idempotency_key: format!(
                "model-lane-orphan-recovery:{}:{}:{}",
                checkpoint.run_id, checkpoint.checkpoint_id, lease.lease_id
            ),
            recovery_hint_ref: Some("usermanual://dexterity/recovery#orphan-reclaim".into()),
            diagnostic_payload: json!({
                "flight_recorder": "EventLedger",
                "reason_code": ModelLaneRecoveryFailureKind::OrphanedSubagent.code(),
                "lease_event_ledger_seq": lease.event_ledger_seq,
                "checkpoint_id": checkpoint.checkpoint_id,
                "reclaimable": true
            }),
        })
        .await
    }

    async fn preflight_cloud_launch_records(
        &self,
        run: &NewModelLaneRun,
        lane: &NewModelLane,
    ) -> ModelLaneResult<()> {
        self.preflight_cloud_launch(cloud_launch_check_from_records(run, lane))
            .await
    }

    async fn preflight_cloud_lane_record(&self, lane: &NewModelLane) -> ModelLaneResult<()> {
        self.preflight_cloud_launch(cloud_launch_check_from_lane(lane))
            .await
    }

    async fn preflight_cloud_launch(
        &self,
        check: CloudLaunchAuthorityCheck,
    ) -> ModelLaneResult<()> {
        require_exact_cloud_launch_scope(&self.access)?;
        match self.ensure_cloud_launch_authority_surreal(&check).await {
            Ok(_) => Ok(()),
            Err(reason) => self.deny_cloud_launch(check, &reason.to_string()).await,
        }
    }

    async fn deny_cloud_launch<T>(
        &self,
        check: CloudLaunchAuthorityCheck,
        reason: &str,
    ) -> ModelLaneResult<T> {
        if !matches!(crate::storage::surreal::current_record_user_scope().map(|scope| scope.action),
            Some(crate::storage::surreal::resource_authority::ResourceAction::Create)) {
            return Err(ModelLaneError::AuthorityDenied(format!("CX-MM-007 cloud launch denied without a separately authorized denial publication: {reason}")));
        }
        let exact_scope = require_exact_cloud_launch_scope(&self.access)?;
        let scope = cloud_model_lane_scope(&exact_scope);
        let failure_kind_hash = dexterity_sha256_hex(reason.as_bytes());
        let stable_basis = json!({
            "resource_scope": exact_scope,
            "run_id": &check.run_id,
            "lane_id": &check.lane_id,
        });
        let idempotency_key = format!(
            "model-lane-cloud-consent-denial:{}:{}:{}",
            check.run_id,
            check.lane_id,
            dexterity_sha256_hex(canonical_json_bytes(&stable_basis))
        );
        let mut payload = json!({
            "schema_id": "hsk.model_lane_cloud_consent_denial@1",
            "dexterity_kernel": "Dexterity",
            "reason_code": "CX-MM-007",
            "consent_status": "CX-MM-007",
            "failure_kind": reason,
            "failure_kind_hash": failure_kind_hash,
            "detail": "CX-MM-007 cloud lane launch denied before provider call",
            "run_id": &check.run_id,
            "lane_id": &check.lane_id,
            "model_session_id": &check.model_session_id,
            "provider_kind": &check.provider_kind,
            "requested_model_id": &check.requested_model_id,
            "projection_plan_ref": &check.projection_plan_ref,
            "consent_receipt_ref": &check.consent_receipt_ref,
            "provider_call_attempted": false,
            "partial_authority_state_created": false,
            "flight_recorder": "SurrealDB EventLedger",
            "user_manual_behavior_ref": &check.user_manual_behavior_ref,
            "micro_task_id": &check.micro_task_id,
            "owner_session": &check.owner_session,
        });
        exact_scope
            .stamp_json_object(&mut payload)
            .map_err(|error| {
                ModelLaneError::AuthorityDenied(format!(
                    "cloud denial audit requires exact resource-scope attribution: {error}"
                ))
            })?;
        let denied_run_id = check.run_id.clone();
        let denied_lane_id = check.lane_id.clone();
        let provider = self.provider().await?.clone();
        let store = self.clone();
        let operation_scope = self.surreal_write_scope("cloud consent denial publication")?;
        // Return the business denial only after the separately authorized audit
        // transaction has a real observed commit; Read never writes a denial.
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudConsentDenial, operation_scope,
            move || async move {
                let cloud = store.cloud_authority().await?;
                payload.as_object_mut().expect("denial payload object").insert("event_ledger_stream_id".into(), json!(check.event_ledger_stream_id));
                let mut record = payload.clone();
                record.as_object_mut().expect("denial record object").insert("idempotency_key".into(), json!(idempotency_key));
                cloud.put_immutable(CloudModelLaneRecordKind::ConsentDenial, &check.lane_id, &check.run_id,
                    check.projection_plan_ref.as_deref(), check.consent_receipt_ref.as_deref(), &idempotency_key,
                    serde_json::to_string(&record)?, String::new(), 0, serde_json::to_string(&payload)?, &scope).await?;
                Ok::<(), ModelLaneError>(())
            },
        ).await?;
        Err(ModelLaneError::InvalidInput(format!(
            "CX-MM-007 cloud lane launch denied for run_id {} lane_id {}: {reason}",
            denied_run_id, denied_lane_id
        )))
    }

    async fn record_cloud_projection_plan_surreal(
        &self,
        mut input: NewModelLaneCloudProjectionPlan,
    ) -> ModelLaneResult<ModelLaneCloudProjectionPlanRecord> {
        canonicalize_cloud_consent_targets(&mut input.target_bindings);
        validate_cloud_projection_plan(&input)?;
        require_cloud_consent_targets_for_write(input.consent_scope, &input.target_bindings)?;
        ensure_authority_matches_write_scope(
            "ProjectionPlan.export_delegation.source_scope",
            &input.export_delegation.source_scope,
            &self.access,
        )?;
        let exact_scope = require_exact_cloud_launch_scope(&self.access)?;
        let scope = cloud_model_lane_scope(&exact_scope);
        let target_bindings_hash =
            cloud_consent_target_bindings_hash(input.consent_scope, &input.target_bindings)?;
        let projection_plan_hash = cloud_projection_plan_hash(&input)?;
        let event_id = Uuid::now_v7().to_string();
        let event_seq = next_cloud_event_sequence();
        let record = ModelLaneCloudProjectionPlanRecord {
            inner: input,
            target_bindings_hash,
            projection_plan_hash,
            event_ledger_event_id: event_id.clone(),
            event_ledger_seq: event_seq,
            event_stream_version: event_seq,
            transaction_seq: event_seq,
        };
        let payload = cloud_projection_plan_event_payload(&record);
        let stored = self
            .cloud_authority()
            .await?
            .put_immutable(
                CloudModelLaneRecordKind::ProjectionPlan,
                &record.projection_plan_id,
                &record.run_id,
                Some(&record.projection_plan_id),
                None,
                &record.idempotency_key,
                serde_json::to_string(&record)?,
                event_id,
                event_seq,
                serde_json::to_string(&payload)?,
                &scope,
            )
            .await?;
        let stored_record: ModelLaneCloudProjectionPlanRecord =
            serde_json::from_str(&stored.record_json)?;
        validate_cloud_projection_authority_surreal(&stored_record, &stored)?;
        if stored_record.projection_plan_hash != record.projection_plan_hash {
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "idempotency_key {} already belongs to projection_plan_hash {}",
                record.idempotency_key, stored_record.projection_plan_hash
            )));
        }
        Ok(stored_record)
    }

    async fn record_cloud_consent_receipt_surreal(
        &self,
        mut input: NewModelLaneCloudConsentReceipt,
    ) -> ModelLaneResult<ModelLaneCloudConsentReceiptRecord> {
        canonicalize_cloud_consent_targets(&mut input.target_bindings);
        validate_cloud_consent_receipt(&input)?;
        require_cloud_consent_targets_for_write(input.consent_scope, &input.target_bindings)?;
        ensure_authority_matches_write_scope(
            "ConsentReceipt.approver",
            &input.approver,
            &self.access,
        )?;
        let exact_scope = require_exact_cloud_launch_scope(&self.access)?;
        let scope = cloud_model_lane_scope(&exact_scope);
        let projection_row = self
            .cloud_authority()
            .await?
            .get(
                CloudModelLaneRecordKind::ProjectionPlan,
                &input.projection_plan_id,
                &scope,
            )
            .await?
            .ok_or_else(|| {
                ModelLaneError::AuthorityDenied(format!(
                    "CX-MM-007 ProjectionPlan {} is not durable",
                    input.projection_plan_id
                ))
            })?;
        let projection: ModelLaneCloudProjectionPlanRecord =
            serde_json::from_str(&projection_row.record_json)?;
        validate_cloud_projection_authority_surreal(&projection, &projection_row)?;
        let target_bindings_hash =
            cloud_consent_target_bindings_hash(input.consent_scope, &input.target_bindings)?;
        let consent_receipt_hash = cloud_consent_receipt_hash(&input)?;
        let event_id = Uuid::now_v7().to_string();
        let event_seq = next_cloud_event_sequence();
        let record = ModelLaneCloudConsentReceiptRecord {
            inner: input,
            target_bindings_hash,
            consent_receipt_hash,
            event_ledger_event_id: event_id.clone(),
            event_ledger_seq: event_seq,
            event_stream_version: event_seq,
            transaction_seq: event_seq,
        };
        let payload = cloud_consent_receipt_event_payload(&record);
        let stored = self
            .cloud_authority()
            .await?
            .put_immutable(
                CloudModelLaneRecordKind::ConsentReceipt,
                &record.consent_receipt_id,
                &record.run_id,
                Some(&record.projection_plan_id),
                Some(&record.consent_receipt_id),
                &record.idempotency_key,
                serde_json::to_string(&record)?,
                event_id,
                event_seq,
                serde_json::to_string(&payload)?,
                &scope,
            )
            .await?;
        let stored_record: ModelLaneCloudConsentReceiptRecord =
            serde_json::from_str(&stored.record_json)?;
        validate_cloud_consent_authority_surreal(&stored_record, &stored)?;
        if stored_record.consent_receipt_hash != record.consent_receipt_hash {
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "idempotency_key {} already belongs to consent_receipt_hash {}",
                record.idempotency_key, stored_record.consent_receipt_hash
            )));
        }
        Ok(stored_record)
    }

    async fn replay_cloud_consent_authority_surreal(
        &self,
        run_id: &str,
    ) -> ModelLaneResult<ModelLaneCloudConsentAuthorityReplay> {
        require_token("run_id", run_id)?;
        let exact_scope = require_exact_cloud_launch_scope(&self.access)?;
        let scope = cloud_model_lane_scope(&exact_scope);
        let store = self.cloud_authority().await?;
        let projection_rows = store
            .list_run(CloudModelLaneRecordKind::ProjectionPlan, run_id, &scope)
            .await?;
        let consent_rows = store
            .list_run(CloudModelLaneRecordKind::ConsentReceipt, run_id, &scope)
            .await?;
        let mut projection_plans = Vec::with_capacity(projection_rows.len());
        for row in projection_rows {
            let record = serde_json::from_str(&row.record_json)?;
            validate_cloud_projection_authority_surreal(&record, &row)?;
            projection_plans.push(record);
        }
        let mut consent_receipts = Vec::with_capacity(consent_rows.len());
        for row in consent_rows {
            let record: ModelLaneCloudConsentReceiptRecord =
                serde_json::from_str(&row.record_json)?;
            validate_cloud_consent_authority_surreal(&record, &row)?;
            let plan = projection_plans
                .iter()
                .find(|plan| plan.projection_plan_id == record.projection_plan_id)
                .ok_or_else(|| {
                    ModelLaneError::AuthorityDenied(format!(
                        "CX-MM-007 consent receipt {} references projection plan {} outside the replay snapshot",
                        record.consent_receipt_id, record.projection_plan_id
                    ))
                })?;
            validate_cloud_authority_pair(plan, &record)?;
            consent_receipts.push(record);
        }
        Ok(ModelLaneCloudConsentAuthorityReplay {
            projection_plans,
            consent_receipts,
        })
    }

    /// Answers with the scope of the consent that admits exactly this lane.
    async fn ensure_cloud_launch_authority_surreal(
        &self, check: &CloudLaunchAuthorityCheck,
    ) -> ModelLaneResult<ModelLaneCloudConsentScope> {
        use crate::storage::surreal::{ContextCoordinationPurpose, resource_authority::ResourceAction};
        let purpose = match crate::storage::surreal::current_record_user_scope().map(|scope| scope.action) {
            Some(ResourceAction::Create) => ContextCoordinationPurpose::CloudLane,
            Some(ResourceAction::Read) => ContextCoordinationPurpose::SourceRead,
            _ => return Err(ModelLaneError::AuthorityDenied("cloud validation lacks its original authenticated operation".into())),
        };
        crate::storage::surreal::with_model_lane_operation(purpose,
            self.ensure_cloud_launch_authority_in_operation(check)).await
    }

    async fn ensure_cloud_launch_authority_in_operation(
        &self,
        check: &CloudLaunchAuthorityCheck,
    ) -> ModelLaneResult<ModelLaneCloudConsentScope> {
        require_token("cloud.run_id", &check.run_id)?;
        require_token("cloud.lane_id", &check.lane_id)?;
        require_token("cloud.model_session_id", &check.model_session_id)?;
        require_token("cloud.provider_kind", &check.provider_kind)?;
        require_token("cloud.requested_model_id", &check.requested_model_id)?;
        require_token(
            "cloud.capability_snapshot_ref",
            &check.capability_snapshot_ref,
        )?;
        require_token("cloud.provider_endpoint_ref", &check.provider_endpoint_ref)?;
        let projection_plan_id =
            require_optional_token("projection_plan_ref", check.projection_plan_ref.as_deref())?;
        let consent_receipt_id =
            require_optional_token("consent_receipt_ref", check.consent_receipt_ref.as_deref())?;
        let exact_scope = require_exact_cloud_launch_scope(&self.access)?;
        let scope = cloud_model_lane_scope(&exact_scope);
        let store = self.cloud_authority().await?;
        let projection_row = store
            .get(
                CloudModelLaneRecordKind::ProjectionPlan,
                &projection_plan_id,
                &scope,
            )
            .await?
            .ok_or_else(|| {
                ModelLaneError::InvalidInput(format!(
                    "ProjectionPlan {projection_plan_id} is not durable"
                ))
            })?;
        let consent_row = store
            .get(
                CloudModelLaneRecordKind::ConsentReceipt,
                &consent_receipt_id,
                &scope,
            )
            .await?
            .ok_or_else(|| {
                ModelLaneError::InvalidInput(format!(
                    "ConsentReceipt {consent_receipt_id} is not durable"
                ))
            })?;
        let projection: ModelLaneCloudProjectionPlanRecord =
            serde_json::from_str(&projection_row.record_json)?;
        let consent: ModelLaneCloudConsentReceiptRecord =
            serde_json::from_str(&consent_row.record_json)?;
        validate_cloud_projection_authority_surreal(&projection, &projection_row)?;
        validate_cloud_consent_authority_surreal(&consent, &consent_row)?;
        validate_cloud_authority_pair(&projection, &consent)?;
        validate_cloud_launch_pair(&self.access, &projection, &consent, check)?;
        Ok(consent.consent_scope)
    }

    /// The stored consent, or `None` when the current login has no such consent. A Create reads it as a launch
    /// does, an Update as a revocation does.
    pub(crate) async fn stored_cloud_consent(
        &self, consent_receipt_id: &str,
    ) -> ModelLaneResult<Option<ModelLaneCloudConsentReceiptRecord>> {
        use crate::storage::surreal::{ContextCoordinationPurpose, resource_authority::ResourceAction};
        let purpose = match crate::storage::surreal::current_record_user_scope().map(|scope| scope.action) {
            Some(ResourceAction::Create) => ContextCoordinationPurpose::CloudLane,
            Some(ResourceAction::Update) => ContextCoordinationPurpose::CloudConsentRevocation,
            _ => return Err(ModelLaneError::AuthorityDenied("cloud consent read lacks its original authenticated operation".into())),
        };
        let scope = cloud_model_lane_scope(&require_exact_cloud_launch_scope(&self.access)?);
        crate::storage::surreal::with_model_lane_operation(purpose, async {
            let store = self.cloud_authority().await?;
            let Some(row) = store.get(CloudModelLaneRecordKind::ConsentReceipt, consent_receipt_id, &scope).await? else {
                return Ok(None);
            };
            let consent: ModelLaneCloudConsentReceiptRecord = serde_json::from_str(&row.record_json)?;
            validate_cloud_consent_authority_surreal(&consent, &row)?;
            Ok(Some(consent))
        }).await
    }

    /// Reads the stored run of an approved batch, if there is one, and checks that every lane can join it.
    pub(crate) async fn preflight_cloud_batch_run(&self, requests: &[SpawnRequest]) -> ModelLaneResult<()> {
        use crate::storage::surreal::{with_model_lane_operation, ContextCoordinationPurpose};
        let planned = planned_cloud_batch_records(requests)?;
        let Some((first, _)) = planned.first() else { return Ok(()); };
        let scope = self.surreal_write_scope("cloud batch run preflight")?;
        let provider = self.provider().await?;
        let stored_run = with_model_lane_operation(ContextCoordinationPurpose::RunCreate,
            provider.get(SurrealRecordKind::Run, &first.run_id, &scope)).await?
            .map(surreal_run_record).transpose()?;
        let cloud_scope = cloud_model_lane_scope(&require_exact_cloud_launch_scope(&self.access)?);
        let cloud_run = with_model_lane_operation(ContextCoordinationPurpose::CloudRun, async {
            let cloud = self.cloud_authority().await?;
            Ok::<_, ModelLaneError>(cloud.get(CloudModelLaneRecordKind::CloudRun, &first.run_id, &cloud_scope).await?)
        }).await?
            .map(|row| serde_json::from_str::<ModelLaneRunRecord>(&row.record_json)).transpose()?;
        for (run, lane) in &planned {
            if let Some(stored) = &stored_run { require_same_run_for_lane(stored, run, &lane.lane_id)?; }
            if let Some(stored) = &cloud_run { require_joinable_cloud_run(stored, run)?; }
        }
        Ok(())
    }

    async fn record_cloud_lane_surreal(&self, input: NewModelLane) -> ModelLaneResult<ModelLaneRecord> {
        let scope = self.surreal_write_scope("record_cloud_lane_surreal")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudLane, scope,
            move || async move { store.record_cloud_lane_surreal_in_transaction(input).await },
        ).await
    }

    async fn record_cloud_lane_surreal_in_transaction(
        &self,
        input: NewModelLane,
    ) -> ModelLaneResult<ModelLaneRecord> {
        validate_lane(&input)?;
        self.ensure_cloud_launch_authority_surreal(&cloud_launch_check_from_lane(&input)).await?;
        self.write_cloud_lane_record(input).await
    }

    /// Test-only, for a faulty consent: stores a SingleRun plan and consent as they were before the consent named its
    /// lanes, without `target_bindings`, or with an empty list when `empty_list` is set. The product refuses to write
    /// either. It calls none of its checks, so what refuses a launch under this consent later is the check under test.
    #[cfg(feature = "test-utils")]
    pub async fn test_record_faulty_cloud_consent_without_bindings(
        &self,
        plan: NewModelLaneCloudProjectionPlan,
        mut consent: NewModelLaneCloudConsentReceipt,
        empty_list: bool,
    ) -> ModelLaneResult<()> {
        use crate::storage::surreal::ContextCoordinationPurpose;
        if !plan.target_bindings.is_empty() || !consent.target_bindings.is_empty() {
            return Err(ModelLaneError::InvalidInput(
                "a faulty consent without bindings must not name any".into(),
            ));
        }
        fn with_list(mut body: Value, empty_list: bool) -> Value {
            if empty_list {
                body["target_bindings"] = json!([]);
            }
            body
        }
        let hash = |body: Value| dexterity_sha256_hex(canonical_json_bytes(&with_list(body, empty_list)));
        let cloud_scope = cloud_model_lane_scope(&require_exact_cloud_launch_scope(&self.access)?);
        let provider = self.provider().await?.clone();
        let projection_plan_hash = hash(serde_json::to_value(&plan)?);
        consent.projection_plan_hash = projection_plan_hash.clone();
        let consent_receipt_hash = hash(serde_json::to_value(&consent)?);

        let event_seq = next_cloud_event_sequence();
        let plan = ModelLaneCloudProjectionPlanRecord {
            inner: plan,
            target_bindings_hash: None,
            projection_plan_hash,
            event_ledger_event_id: Uuid::now_v7().to_string(),
            event_ledger_seq: event_seq,
            event_stream_version: event_seq,
            transaction_seq: event_seq,
        };
        let mut payload = cloud_projection_plan_event_payload(&plan);
        payload["record"] = with_list(payload["record"].take(), empty_list);
        let record_json = serde_json::to_string(&payload["record"])?;
        let payload_json = serde_json::to_string(&payload)?;
        let (store, scope) = (self.clone(), cloud_scope.clone());
        provider.with_cloud_authority_transaction(ContextCoordinationPurpose::CloudProjectionPlan,
            self.surreal_write_scope("test faulty cloud plan")?, move || async move {
                store.cloud_authority().await?.put_immutable(CloudModelLaneRecordKind::ProjectionPlan,
                    &plan.projection_plan_id, &plan.run_id, Some(&plan.projection_plan_id), None,
                    &plan.idempotency_key, record_json, plan.event_ledger_event_id.clone(), event_seq,
                    payload_json, &scope).await?;
                Ok::<(), ModelLaneError>(())
            }).await?;

        let event_seq = next_cloud_event_sequence();
        let consent = ModelLaneCloudConsentReceiptRecord {
            inner: consent,
            target_bindings_hash: None,
            consent_receipt_hash,
            event_ledger_event_id: Uuid::now_v7().to_string(),
            event_ledger_seq: event_seq,
            event_stream_version: event_seq,
            transaction_seq: event_seq,
        };
        let mut payload = cloud_consent_receipt_event_payload(&consent);
        payload["record"] = with_list(payload["record"].take(), empty_list);
        let record_json = serde_json::to_string(&payload["record"])?;
        let payload_json = serde_json::to_string(&payload)?;
        let store = self.clone();
        provider.with_cloud_authority_transaction(ContextCoordinationPurpose::CloudConsentReceipt,
            self.surreal_write_scope("test faulty cloud consent")?, move || async move {
                store.cloud_authority().await?.put_immutable(CloudModelLaneRecordKind::ConsentReceipt,
                    &consent.consent_receipt_id, &consent.run_id, Some(&consent.projection_plan_id),
                    Some(&consent.consent_receipt_id), &consent.idempotency_key, record_json,
                    consent.event_ledger_event_id.clone(), event_seq, payload_json, &cloud_scope).await?;
                Ok::<(), ModelLaneError>(())
            }).await
    }

    /// Test-only: writes a cloud_lane authority without the Rust launch check so the
    /// database create identity alone must enforce consent currency (sec-review-01 N5).
    #[cfg(feature = "test-utils")]
    pub async fn test_record_cloud_lane_without_launch_check(&self, input: NewModelLane) -> ModelLaneResult<ModelLaneRecord> {
        let scope = self.surreal_write_scope("test_record_cloud_lane_without_launch_check")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudLane, scope,
            move || async move { validate_lane(&input)?; store.write_cloud_lane_record(input).await },
        ).await
    }

    async fn write_cloud_lane_record(&self, input: NewModelLane) -> ModelLaneResult<ModelLaneRecord> {
        let exact_scope = require_exact_cloud_launch_scope(&self.access)?;
        let scope = cloud_model_lane_scope(&exact_scope);
        let event_id = Uuid::now_v7().to_string();
        let event_seq = next_cloud_event_sequence();
        let record = ModelLaneRecord {
            event_ledger_event_id: event_id.clone(),
            event_ledger_seq: event_seq,
            inner: input,
        };
        let mut payload = json!({
            "schema_id": "hsk.model_lane@1",
            "dexterity_kernel": "Dexterity",
            "record": &record,
        });
        exact_scope.stamp_json_object(&mut payload).map_err(|_| {
            ModelLaneError::AuthorityDenied(
                "cloud ModelLane could not stamp exact resource attribution".into(),
            )
        })?;
        let consent_receipt_ref = record.consent_receipt_ref.as_deref().ok_or_else(|| {
            ModelLaneError::InvalidInput("cloud ModelLane requires consent_receipt_ref".into())
        })?;
        let stored = self
            .cloud_authority()
            .await?
            .put_immutable(
                CloudModelLaneRecordKind::CloudLane,
                &record.lane_id,
                &record.run_id,
                record.projection_plan_ref.as_deref(),
                Some(consent_receipt_ref),
                &format!("model-lane:{}:{}", record.run_id, record.lane_id),
                serde_json::to_string(&record)?,
                event_id,
                event_seq,
                serde_json::to_string(&payload)?,
                &scope,
            )
            .await?;
        let stored_record: ModelLaneRecord = serde_json::from_str(&stored.record_json)?;
        if stored_record.lane_id != record.lane_id || stored_record.run_id != record.run_id {
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "lane_id {} already belongs to a different cloud lane",
                record.lane_id
            )));
        }
        Ok(stored_record)
    }

    async fn record_cloud_run_surreal(
        &self, input: NewModelLaneRun, check: CloudLaunchAuthorityCheck,
    ) -> ModelLaneResult<ModelLaneRunRecord> {
        let scope = self.surreal_write_scope("record_cloud_run_surreal")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudRun, scope,
            move || async move { store.record_cloud_run_surreal_in_transaction(input, check).await },
        ).await
    }

    /// Consent currency is re-checked inside the cloud_run transaction, as the
    /// cloud_lane writer does (sec-review-01 76ae79a4).
    async fn record_cloud_run_surreal_in_transaction(
        &self,
        input: NewModelLaneRun,
        check: CloudLaunchAuthorityCheck,
    ) -> ModelLaneResult<ModelLaneRunRecord> {
        validate_run(&input)?;
        if check.run_id != input.run_id {
            return Err(ModelLaneError::AuthorityDenied(
                "cloud run launch check names a different run".into(),
            ));
        }
        let consent_scope = self.ensure_cloud_launch_authority_surreal(&check).await?;
        self.write_cloud_run_record(input, consent_scope).await
    }

    /// Test-only: writes a cloud_run authority without the Rust launch check so the
    /// database create identity alone must enforce consent currency (sec-review-01 N5).
    #[cfg(feature = "test-utils")]
    pub async fn test_record_cloud_run_without_launch_check(&self, input: NewModelLaneRun) -> ModelLaneResult<ModelLaneRunRecord> {
        let scope = self.surreal_write_scope("test_record_cloud_run_without_launch_check")?;
        let provider = self.provider().await?.clone();
        let store = self.clone();
        provider.with_cloud_authority_transaction(
            crate::storage::surreal::ContextCoordinationPurpose::CloudRun, scope,
            move || async move {
                validate_run(&input)?;
                store.write_cloud_run_record(input, ModelLaneCloudConsentScope::SingleLane).await
            },
        ).await
    }

    /// One cloud run row stands for a whole run. A SingleLane consent has exactly one input for it; the lanes of a
    /// SingleRun consent share the row of the first lane, and only under the same plan, consent and engine profile.
    async fn write_cloud_run_record(
        &self, input: NewModelLaneRun, consent_scope: ModelLaneCloudConsentScope,
    ) -> ModelLaneResult<ModelLaneRunRecord> {
        let exact_scope = require_exact_cloud_launch_scope(&self.access)?;
        let scope = cloud_model_lane_scope(&exact_scope);
        let store = self.cloud_authority().await?;
        if let Some(existing) = store
            .get(CloudModelLaneRecordKind::CloudRun, &input.run_id, &scope)
            .await?
        {
            let existing: ModelLaneRunRecord = serde_json::from_str(&existing.record_json)?;
            if existing.inner == input {
                return Ok(existing);
            }
            if consent_scope == ModelLaneCloudConsentScope::SingleRun {
                require_joinable_cloud_run(&existing, &input)?;
                return Ok(existing);
            }
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "run_id {} already belongs to idempotency_key {}",
                input.run_id, existing.idempotency_key
            )));
        }
        let event_id = Uuid::now_v7().to_string();
        let event_seq = next_cloud_event_sequence();
        let record = ModelLaneRunRecord {
            event_ledger_event_id: event_id.clone(),
            event_ledger_seq: event_seq,
            inner: input,
        };
        let mut payload = json!({
            "schema_id": "hsk.model_lane_run@1",
            "dexterity_kernel": "Dexterity",
            "record": &record.inner,
        });
        exact_scope.stamp_json_object(&mut payload).map_err(|_| {
            ModelLaneError::AuthorityDenied(
                "cloud ModelLaneRun could not stamp exact resource attribution".into(),
            )
        })?;
        let stored = store
            .put_immutable(
                CloudModelLaneRecordKind::CloudRun,
                &record.run_id,
                &record.run_id,
                record.projection_plan_ref.as_deref(),
                record.consent_receipt_ref.as_deref(),
                &record.idempotency_key,
                serde_json::to_string(&record)?,
                event_id,
                event_seq,
                serde_json::to_string(&payload)?,
                &scope,
            )
            .await?;
        let stored_record: ModelLaneRunRecord = serde_json::from_str(&stored.record_json)?;
        if stored_record.inner != record.inner {
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "run_id {} already belongs to a different cloud launch",
                record.run_id
            )));
        }
        Ok(stored_record)
    }

    async fn fence_cloud_consent_revocation_surreal(
        &self,
        consent_receipt_id: &str,
        revoked_by_ref: &str,
        reason: &str,
    ) -> ModelLaneResult<Vec<ModelLaneRecord>> {
        require_token("consent_receipt_id", consent_receipt_id)?;
        require_token("revoked_by_ref", revoked_by_ref)?;
        require_token("reason", reason)?;
        let exact_scope = require_exact_lifecycle_write_scope(self)?;
        let scope = cloud_model_lane_scope(&exact_scope);
        let store = self.cloud_authority().await?;
        let receipt_row = store
            .get(
                CloudModelLaneRecordKind::ConsentReceipt,
                consent_receipt_id,
                &scope,
            )
            .await?
            .ok_or_else(|| {
                ModelLaneError::AuthorityDenied(
                    "CX-MM-007 consent receipt authority unavailable".into(),
                )
            })?;
        let existing: ModelLaneCloudConsentReceiptRecord =
            serde_json::from_str(&receipt_row.record_json)?;
        validate_cloud_consent_authority_surreal(&existing, &receipt_row)?;
        let projection_row = store
            .get(
                CloudModelLaneRecordKind::ProjectionPlan,
                &existing.projection_plan_id,
                &scope,
            )
            .await?
            .ok_or_else(|| {
                ModelLaneError::AuthorityDenied(format!(
                    "CX-MM-007 ProjectionPlan {} is missing during revocation",
                    existing.projection_plan_id
                ))
            })?;
        let projection: ModelLaneCloudProjectionPlanRecord =
            serde_json::from_str(&projection_row.record_json)?;
        validate_cloud_projection_authority_surreal(&projection, &projection_row)?;
        validate_cloud_authority_pair(&projection, &existing)?;

        let revocation_input_hash =
            cloud_consent_revocation_input_hash(consent_receipt_id, revoked_by_ref, reason);
        if existing.status == ModelLaneCloudConsentReceiptStatus::Revoked {
            if existing.revocation_input_hash.as_deref() != Some(revocation_input_hash.as_str()) {
                return Err(ModelLaneError::IdempotencyConflict(format!(
                    "consent_receipt_id {consent_receipt_id} was already revoked with a different actor or reason"
                )));
            }
            return self
                .cloud_lanes_for_receipt_surreal(&existing, &scope)
                .await;
        }

        let covered_lanes = self
            .cloud_lanes_for_receipt_surreal(&existing, &scope)
            .await?;
        let mut receipt_inner = existing.inner.clone();
        receipt_inner.status = ModelLaneCloudConsentReceiptStatus::Revoked;
        receipt_inner.approved = false;
        receipt_inner.revoked_at_utc = Some(Utc::now().to_rfc3339());
        receipt_inner.revocation_ref = Some(revoked_by_ref.to_owned());
        receipt_inner.revocation_input_hash = Some(revocation_input_hash);
        receipt_inner.diagnostic_payload = merge_diagnostic_payload(
            receipt_inner.diagnostic_payload,
            json!({
                "consent_status": "CX-MM-007",
                "revocation_reason": reason,
                "revoked_by_ref": revoked_by_ref,
                "storage_authority": "embedded_surrealdb",
            }),
        );
        let revoked = ModelLaneCloudConsentReceiptRecord {
            consent_receipt_hash: cloud_consent_receipt_hash(&receipt_inner)?,
            target_bindings_hash: existing.target_bindings_hash.clone(),
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
            inner: receipt_inner,
        };
        let payload = cloud_consent_receipt_event_payload(&revoked);
        let stored = store
            .put_immutable(
                CloudModelLaneRecordKind::ConsentRevocation,
                consent_receipt_id,
                &revoked.run_id,
                Some(&revoked.projection_plan_id),
                Some(consent_receipt_id),
                &revoked.idempotency_key,
                serde_json::to_string(&revoked)?,
                String::new(),
                0,
                serde_json::to_string(&payload)?,
                &scope,
            )
            .await?;
        let stored_record: ModelLaneCloudConsentReceiptRecord = serde_json::from_str(&stored.record_json)?;
        validate_cloud_consent_authority_surreal(&stored_record, &stored)?;
        Ok(covered_lanes)
    }

    async fn cloud_lanes_for_receipt_surreal(
        &self,
        receipt: &ModelLaneCloudConsentReceiptRecord,
        scope: &CloudModelLaneScope,
    ) -> ModelLaneResult<Vec<ModelLaneRecord>> {
        let rows = self
            .cloud_authority()
            .await?
            .list_consent_lanes(&receipt.consent_receipt_id, scope)
            .await?;
        let mut lanes = Vec::with_capacity(rows.len());
        for row in rows {
            let lane: ModelLaneRecord = serde_json::from_str(&row.record_json)?;
            let core_matches = lane.run_id == receipt.run_id
                && lane.consent_receipt_ref.as_deref() == Some(receipt.consent_receipt_id.as_str())
                && lane.projection_plan_ref.as_deref() == Some(receipt.projection_plan_id.as_str());
            let single_lane_matches = receipt.consent_scope
                != ModelLaneCloudConsentScope::SingleLane
                || (receipt.lane_id.as_deref() == Some(lane.lane_id.as_str())
                    && receipt.model_session_id.as_deref() == Some(lane.model_session_id.as_str())
                    && receipt.provider_kind.as_deref() == Some(lane.provider_kind.as_str())
                    && receipt.requested_model_id.as_deref() == lane.model_id.as_deref());
            if !core_matches || !single_lane_matches {
                return Err(ModelLaneError::AuthorityDenied(format!(
                    "CX-MM-007 cloud lane {} differs from consent {}",
                    lane.lane_id, receipt.consent_receipt_id
                )));
            }
            lanes.push(lane);
        }
        Ok(lanes)
    }

    async fn finalize_cloud_consent_revocation_surreal(
        &self,
        consent_receipt_id: &str,
        revoked_by_ref: &str,
        reason: &str,
        provider_cancelled_lane_ids: &BTreeSet<String>,
    ) -> ModelLaneResult<Vec<ModelLaneRecord>> {
        let covered_lanes = self
            .fence_cloud_consent_revocation_surreal(consent_receipt_id, revoked_by_ref, reason)
            .await?;
        let exact_scope = require_exact_lifecycle_write_scope(self)?;
        let scope = cloud_model_lane_scope(&exact_scope);
        let store = self.cloud_authority().await?;
        let mut cancelled = Vec::with_capacity(covered_lanes.len());
        for existing in covered_lanes {
            if matches!(
                existing.status,
                ModelLaneStatus::Completed | ModelLaneStatus::Failed | ModelLaneStatus::Cancelled
            ) {
                if existing.status == ModelLaneStatus::Cancelled
                    && existing.failstate_code.as_deref() == Some("CX-MM-007")
                {
                    cancelled.push(existing);
                }
                continue;
            }
            let mut lane = existing.inner.clone();
            lane.status = ModelLaneStatus::Cancelled;
            lane.recovery_state = ModelLaneRecoveryState::Terminal;
            lane.failstate_code = Some("CX-MM-007".into());
            lane.reason_ref = Some(format!(
                "cloud-consent-revoked://dexterity/{}/{}",
                lane.run_id, lane.lane_id
            ));
            lane.recovery_hint_ref =
                Some("usermanual://model-lane-cloud-projection-consent#recovery".into());
            lane.last_runtime_status_ref = Some(format!(
                "runtime-status://dexterity/{}/cloud-consent-revoked",
                lane.lane_id
            ));
            validate_lane(&lane)?;
            let record = ModelLaneRecord {
                event_ledger_event_id: String::new(),
                event_ledger_seq: 0,
                inner: lane,
            };
            let mut payload = json!({
                "schema_id": "hsk.model_lane_terminal@1",
                "dexterity_kernel": "Dexterity",
                "lane_id": &record.lane_id,
                "run_id": &record.run_id,
                "status": "cancelled",
                "reason": reason,
                "reason_code": "CX-MM-007",
                "consent_receipt_id": consent_receipt_id,
                "provider_call_cancelled": provider_cancelled_lane_ids.contains(&record.lane_id),
                "flight_recorder": "SurrealDB EventLedger",
                "record": &record,
            });
            exact_scope.stamp_json_object(&mut payload).map_err(|_| {
                ModelLaneError::AuthorityDenied(
                    "cloud consent terminal EventLedger payload requires exact resource attribution".into(),
                )
            })?;
            let stored = store
                .put_immutable(
                    CloudModelLaneRecordKind::LaneTerminal,
                    &record.lane_id,
                    &record.run_id,
                    record.projection_plan_ref.as_deref(),
                    Some(consent_receipt_id),
                    &format!("model-lane:{}:{}", record.run_id, record.lane_id),
                    serde_json::to_string(&record)?,
                    String::new(),
                    0,
                    serde_json::to_string(&payload)?,
                    &scope,
                )
                .await?;
            let stored_record: ModelLaneRecord = serde_json::from_str(&stored.record_json)?;
            payload["record"] = serde_json::to_value(&stored_record)?;
            validate_surreal_event_envelope(
                &stored_record.event_ledger_event_id,
                stored_record.event_ledger_seq,
                &payload,
                &stored,
                "cloud lane",
                &stored_record.lane_id,
            )?;
            cancelled.push(stored_record);
        }
        Ok(cancelled)
    }

    pub async fn schema_registry_rows(&self) -> ModelLaneResult<Vec<ModelLaneSchemaRegistryRow>> {
        if crate::storage::surreal::current_record_user_scope()
            .is_some_and(|scope| scope.action == crate::storage::surreal::resource_authority::ResourceAction::Read) {
            crate::storage::surreal::with_model_lane_operation(
                crate::storage::surreal::ContextCoordinationPurpose::SourceRead, self.schema_registry_rows_source(),
            ).await
        } else {
            self.schema_registry_rows_source().await
        }
    }

    async fn schema_registry_rows_source(&self) -> ModelLaneResult<Vec<ModelLaneSchemaRegistryRow>> {
        let scope = self.surreal_read_scope("read ModelLane schema registry")?;
        Ok(self
            .provider()
            .await?
            .schema_registry(&scope)
            .await?
            .into_iter()
            .map(|row| ModelLaneSchemaRegistryRow {
                schema_id: row.schema_id,
                schema_version: i32::try_from(row.schema_version).unwrap_or(i32::MAX),
                record_kind: row.record_kind,
                table_name: row.table_name,
            })
            .collect())
    }
}

/// Keep the model-lane read futures used by Axum route handlers `Send`.
/// `yrs` values are thread-affine, so this compile-time proof catches any
/// future database suspension accidentally introduced while a Yjs value lives.
#[allow(dead_code)]
fn assert_model_lane_route_futures_are_send(store: &ModelLaneStore) {
    fn assert_send<T: Send>(_: T) {}

    assert_send(store.replay_run("send-proof"));
    assert_send(store.diagnostics_projection("send-proof"));
    assert_send(store.navigation_by_run("send-proof"));
    assert_send(store.navigation_by_lane("send-proof"));
    assert_send(store.navigation_by_message("send-proof"));
    assert_send(store.navigation_by_artifact_or_context(None, Some("send-proof"), None));
    assert_send(store.navigation_by_trace("send-proof", None));
    assert_send(store.navigation_by_diagnostics("send-proof", None, None, None));
    assert_send(store.navigation_by_recovery("send-proof"));
    assert_send(store.navigation_by_lookup(ModelLaneNavigationLookup {
        run_id: Some("send-proof".to_string()),
        ..ModelLaneNavigationLookup::default()
    }));
}

fn cloud_launch_check_from_records(
    run: &NewModelLaneRun,
    lane: &NewModelLane,
) -> CloudLaunchAuthorityCheck {
    CloudLaunchAuthorityCheck {
        run_id: run.run_id.clone(),
        lane_id: lane.lane_id.clone(),
        model_session_id: lane.model_session_id.clone(),
        provider_kind: lane.provider_kind.as_str().to_string(),
        requested_model_id: lane.model_id.clone().unwrap_or_default(),
        capability_snapshot_ref: lane
            .effective_capability_snapshot_ref
            .clone()
            .unwrap_or_default(),
        provider_endpoint_ref: lane.adapter_id.clone(),
        projection_plan_ref: lane.projection_plan_ref.clone(),
        consent_receipt_ref: lane.consent_receipt_ref.clone(),
        event_ledger_stream_id: lane.event_ledger_stream_id.clone(),
        work_packet_id: lane
            .work_packet_id
            .clone()
            .or_else(|| run.work_packet_id.clone())
            .unwrap_or_else(|| run.run_id.clone()),
        micro_task_id: lane
            .micro_task_id
            .clone()
            .or_else(|| run.micro_task_id.clone()),
        owner_session: lane.owner_session.clone(),
        user_manual_behavior_ref: "usermanual://model-lane-cloud-projection-consent#launch".into(),
    }
}

fn cloud_launch_check_from_lane(lane: &NewModelLane) -> CloudLaunchAuthorityCheck {
    CloudLaunchAuthorityCheck {
        run_id: lane.run_id.clone(),
        lane_id: lane.lane_id.clone(),
        model_session_id: lane.model_session_id.clone(),
        provider_kind: lane.provider_kind.as_str().to_string(),
        requested_model_id: lane.model_id.clone().unwrap_or_default(),
        capability_snapshot_ref: lane
            .effective_capability_snapshot_ref
            .clone()
            .unwrap_or_default(),
        provider_endpoint_ref: lane.adapter_id.clone(),
        projection_plan_ref: lane.projection_plan_ref.clone(),
        consent_receipt_ref: lane.consent_receipt_ref.clone(),
        event_ledger_stream_id: lane.event_ledger_stream_id.clone(),
        work_packet_id: lane
            .work_packet_id
            .clone()
            .unwrap_or_else(|| lane.run_id.clone()),
        micro_task_id: lane.micro_task_id.clone(),
        owner_session: lane.owner_session.clone(),
        user_manual_behavior_ref: "usermanual://model-lane-cloud-projection-consent#launch".into(),
    }
}

/// The `model_id` of a local or official CLI lane without an engine profile names one load of the model, so a
/// restart brings a new one. The planned model is then the one inside the session id. Every other lane keeps its `model_id`.
fn lane_restart_keeps_model(existing: &NewModelLane, restart: &NewModelLane) -> bool {
    fn planned_model(session_id: &str) -> Option<Uuid> {
        let (model_id, instance) = session_id.strip_prefix("swarm-session:")?.rsplit_once('#')?;
        instance.parse::<u32>().ok()?;
        Uuid::parse_str(model_id).ok()
    }
    let names_a_load = |lane: &NewModelLane| {
        lane.engine_profile.is_none()
            && matches!(
                (&lane.kind, &lane.runtime_binding, &lane.launch_authority, &lane.provider_kind),
                (
                    ModelLaneKind::LocalModel,
                    RuntimeBinding::Local,
                    LaunchAuthority::ModelRuntime,
                    ModelLaneProviderKind::LocalRuntime,
                ) | (
                    ModelLaneKind::CliModel,
                    RuntimeBinding::CliBridge,
                    LaunchAuthority::CliBridge,
                    ModelLaneProviderKind::OfficialCli,
                )
            )
    };
    if !names_a_load(existing) || !names_a_load(restart) || existing.kind != restart.kind {
        return existing.model_id == restart.model_id;
    }
    let planned = planned_model(&restart.session_id);
    planned.is_some()
        && planned == planned_model(&existing.session_id)
        && restart.model_session_id == restart.session_id
        && restart.model_id.as_deref().is_some_and(|id| Uuid::parse_str(id).is_ok())
}

fn validate_lane_restart(
    existing: &ModelLaneRecord,
    restart: &NewModelLane,
) -> ModelLaneResult<()> {
    let expected_generation = existing.restart_generation.checked_add(1).ok_or_else(|| {
        ModelLaneError::IdempotencyConflict(format!(
            "lane_id {} restart_generation overflowed",
            existing.lane_id
        ))
    })?;
    if restart.restart_generation != expected_generation {
        return Err(ModelLaneError::IdempotencyConflict(format!(
            "lane_id {} restart_generation {} must follow durable generation {}",
            existing.lane_id, restart.restart_generation, existing.restart_generation
        )));
    }
    if !matches!(
        existing.status,
        ModelLaneStatus::Failed | ModelLaneStatus::Cancelled
    ) {
        return Err(ModelLaneError::IdempotencyConflict(format!(
            "lane_id {} generation {} cannot restart from status {}",
            existing.lane_id,
            existing.restart_generation,
            existing.status.as_str()
        )));
    }
    let stable_identity_matches = existing.lane_id == restart.lane_id
        && existing.run_id == restart.run_id
        && existing.trace_id == restart.trace_id
        && existing.lane_span_id == restart.lane_span_id
        && existing.event_ledger_stream_id == restart.event_ledger_stream_id
        && existing.kind == restart.kind
        && existing.role == restart.role
        && existing.backend == restart.backend
        && lane_restart_keeps_model(&existing.inner, restart)
        && existing.adapter_id == restart.adapter_id
        && existing.runtime_binding == restart.runtime_binding
        && existing.launch_authority == restart.launch_authority
        && existing.provider_kind == restart.provider_kind
        && existing.projection_plan_ref == restart.projection_plan_ref
        && existing.consent_receipt_ref == restart.consent_receipt_ref
        && existing.work_packet_id == restart.work_packet_id
        && existing.micro_task_id == restart.micro_task_id
        && existing.task_board_id == restart.task_board_id
        && existing.owner_session == restart.owner_session;
    if !stable_identity_matches {
        return Err(ModelLaneError::IdempotencyConflict(format!(
            "lane_id {} restart changed stable lane authority",
            existing.lane_id
        )));
    }
    Ok(())
}

fn merge_run_for_lane(
    existing: &ModelLaneRunRecord,
    input: NewModelLaneRun,
    lane: &NewModelLane,
) -> ModelLaneResult<Option<NewModelLaneRun>> {
    require_same_run_for_lane(existing, &input, &lane.lane_id)?;
    if existing
        .lane_ids
        .iter()
        .any(|lane_id| lane_id == &lane.lane_id)
    {
        return Ok(None);
    }
    let mut merged = existing.inner.clone();
    let mut lane_ids: BTreeSet<String> = merged.lane_ids.into_iter().collect();
    lane_ids.extend(input.lane_ids);
    lane_ids.insert(lane.lane_id.clone());
    merged.lane_ids = lane_ids.into_iter().collect();
    let mut candidate_model_ids: BTreeSet<String> =
        merged.candidate_model_ids.into_iter().collect();
    candidate_model_ids.extend(input.candidate_model_ids);
    if let Some(model_id) = input.selected_model_id {
        candidate_model_ids.insert(model_id);
    }
    if let Some(model_id) = lane.model_id.as_ref() {
        candidate_model_ids.insert(model_id.clone());
    }
    merged.candidate_model_ids = candidate_model_ids.into_iter().collect();
    merged.projection_plan_ref = merged.projection_plan_ref.or(input.projection_plan_ref);
    merged.consent_receipt_ref = merged.consent_receipt_ref.or(input.consent_receipt_ref);
    Ok(Some(merged))
}

/// Every lane of one run names the same immutable run and never a second plan or consent.
fn require_same_run_for_lane(
    existing: &NewModelLaneRun,
    input: &NewModelLaneRun,
    lane_id: &str,
) -> ModelLaneResult<()> {
    let stable_match = existing.trace_id == input.trace_id
        && existing.run_span_id == input.run_span_id
        && existing.coordinator_session_id == input.coordinator_session_id
        && existing.routing_policy == input.routing_policy
        && existing.context_bundle_id == input.context_bundle_id
        && existing.event_ledger_stream_id == input.event_ledger_stream_id
        && existing.artifact_namespace == input.artifact_namespace
        && existing.work_packet_id == input.work_packet_id
        && existing.micro_task_id == input.micro_task_id
        && existing.task_board_id == input.task_board_id
        && existing.owner_session == input.owner_session
        && existing.memory_pack_ref == input.memory_pack_ref
        && existing.memory_pack_hash == input.memory_pack_hash
        && existing.determinism_mode == input.determinism_mode
        && existing.budget_summary_ref == input.budget_summary_ref;
    if !stable_match {
        return Err(ModelLaneError::IdempotencyConflict(format!(
            "run_id {} cannot be extended by a lane with different immutable run identity",
            input.run_id
        )));
    }
    for (name, existing_ref, incoming_ref) in [
        (
            "projection_plan_ref",
            existing.projection_plan_ref.as_ref(),
            input.projection_plan_ref.as_ref(),
        ),
        (
            "consent_receipt_ref",
            existing.consent_receipt_ref.as_ref(),
            input.consent_receipt_ref.as_ref(),
        ),
    ] {
        if existing_ref.is_some() && incoming_ref.is_some() && existing_ref != incoming_ref {
            return Err(ModelLaneError::IdempotencyConflict(format!(
                "run_id {} cannot change {name} while attaching lane {lane_id}",
                input.run_id
            )));
        }
    }
    Ok(())
}

/// Admits a further lane of a SingleRun consent to the cloud run row that the first lane published.
fn require_joinable_cloud_run(existing: &NewModelLaneRun, input: &NewModelLaneRun) -> ModelLaneResult<()> {
    let same_consent = existing.projection_plan_ref.is_some()
        && existing.projection_plan_ref == input.projection_plan_ref
        && existing.consent_receipt_ref.is_some()
        && existing.consent_receipt_ref == input.consent_receipt_ref;
    if !same_consent
        || existing.engine_profile != input.engine_profile
        || existing.failstate_code.is_some()
    {
        return Err(ModelLaneError::IdempotencyConflict(format!(
            "run_id {} already belongs to another plan, consent or engine profile, or its first lane failed",
            input.run_id
        )));
    }
    require_same_run_for_lane(existing, input, &input.lane_ids.join(","))
}

fn scoped_surreal_event_payload<T: Serialize>(
    schema_id: &str,
    record: &T,
    scope: &SurrealModelLaneScope,
) -> ModelLaneResult<String> {
    Ok(serde_json::to_string(&json!({
        "schema_id": schema_id,
        "dexterity_kernel": "Dexterity",
        "owner_account_id": scope.owner_account_id,
        "actor_principal_id": scope.actor_principal_id,
        "authenticated_session_id": scope.authenticated_session_id,
        "access_space_id": scope.access_space_id,
        "workspace_id": scope.workspace_id,
        "record": record,
    }))?)
}

fn surreal_run_record(stored: SurrealModelLaneRecord) -> ModelLaneResult<ModelLaneRunRecord> {
    Ok(ModelLaneRunRecord {
        inner: serde_json::from_str(&stored.record_json)?,
        event_ledger_event_id: stored.event_id,
        event_ledger_seq: stored.event_seq,
    })
}

fn surreal_lane_record(stored: SurrealModelLaneRecord) -> ModelLaneResult<ModelLaneRecord> {
    Ok(ModelLaneRecord {
        inner: serde_json::from_str(&stored.record_json)?,
        event_ledger_event_id: stored.event_id,
        event_ledger_seq: stored.event_seq,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SurrealStoredModelLane {
    #[serde(flatten)]
    inner: NewModelLane,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_stable_anchor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SurrealStoredModelLaneMessage {
    inner: NewModelLaneMessage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    crdt_authority_binding: Option<ModelLaneCrdtAuthorityBinding>,
}

fn validate_routing_commit_projection(
    expected_revision: i64,
    next_execution: &super::routing_execution::ModelLaneRoutingExecutionState,
    changed_attempt: &super::routing_execution::ModelLaneRoutingStageState,
    expected_claim: Option<&super::routing_execution::ModelLaneRoutingStageClaim>,
) -> ModelLaneResult<()> {
    let next_revision = i64::try_from(next_execution.revision).map_err(|_| {
        ModelLaneError::InvalidInput("routing next revision exceeds durable range".into())
    })?;
    let projected = next_execution
        .stages
        .get(&changed_attempt.stage_id)
        .ok_or_else(|| {
            ModelLaneError::InvalidInput(
                "routing changed attempt is absent from next execution".into(),
            )
        })?;
    if next_revision != expected_revision + 1
        || projected != changed_attempt
        || changed_attempt.expected_run_id != next_execution.run_id
        || changed_attempt.attempt == 0
    {
        return Err(ModelLaneError::InvalidInput(
            "routing commit does not bind revision, run, and changed attempt".into(),
        ));
    }
    if let Some(claim) = expected_claim {
        if claim.execution_id != next_execution.execution_id
            || claim.stage_id != changed_attempt.stage_id
            || claim.attempt != changed_attempt.attempt
            || claim.lease_owner.trim().is_empty()
            || claim.fencing_token.trim().is_empty()
        {
            return Err(ModelLaneError::AuthorityDenied(
                "routing expected claim does not bind the changed attempt".into(),
            ));
        }
    }
    Ok(())
}

fn routing_claim_to_surreal(
    claim: &super::routing_execution::ModelLaneRoutingStageClaim,
) -> SurrealModelLaneRoutingClaim {
    SurrealModelLaneRoutingClaim {
        stage_id: claim.stage_id.clone(),
        attempt: i64::from(claim.attempt),
        lease_owner: claim.lease_owner.clone(),
        fencing_token: claim.fencing_token.clone(),
        observed_at_unix_ms: Utc::now().timestamp_millis().max(1),
    }
}

fn routing_events_to_surreal(
    events: Vec<NewKernelEvent>,
) -> ModelLaneResult<Vec<SurrealModelLaneRoutingEventWrite>> {
    events
        .into_iter()
        .map(|event| {
            event.validate().map_err(|error| {
                ModelLaneError::InvalidInput(format!("invalid routing event: {error}"))
            })?;
            let canonical_payload_hash = super::routing_execution::canonical_sha256(&event.payload)
                .map_err(|error| {
                    ModelLaneError::InvalidInput(format!(
                        "routing event payload cannot be canonicalized: {error}"
                    ))
                })?;
            if event.payload_hash != canonical_payload_hash {
                return Err(ModelLaneError::InvalidInput(
                    "routing event payload_hash does not match its canonical payload".into(),
                ));
            }
            let event = KernelEvent::from_new(event);
            Ok(SurrealModelLaneRoutingEventWrite {
                event_id: event.event_id,
                event_version: event.event_version,
                kernel_task_run_id: event.kernel_task_run_id,
                session_run_id: event.session_run_id,
                aggregate_type: event.aggregate_type,
                aggregate_id: event.aggregate_id,
                idempotency_key: event.idempotency_key,
                event_type: event.event_type.as_str().to_owned(),
                actor_kind: event.actor.actor_kind().to_owned(),
                actor_id: event.actor.actor_id().to_owned(),
                causation_id: event.causation_id,
                correlation_id: event.correlation_id,
                // The rule for routing receipts computes this hash itself.
                payload_hash: crate::storage::surreal::database_json_sha256(&event.payload),
                source_component: event.source_component,
                payload: event.payload,
                created_at: event.created_at,
            })
        })
        .collect()
}

fn routing_execution_context_hash(
    execution: &super::routing_execution::ModelLaneRoutingExecutionState,
) -> ModelLaneResult<String> {
    let immutable_context = serde_json::json!({
        "schema_id": &execution.schema_id,
        "execution_id": &execution.execution_id,
        "run_id": &execution.run_id,
        "selecting_decision_id": &execution.selecting_decision_id,
        "selecting_decision_event_id": &execution.selecting_decision_event_id,
        "selecting_decision_event_seq": execution.selecting_decision_event_seq,
        "trace_id": &execution.trace_id,
        "run_span_id": &execution.run_span_id,
        "coordinator_session_id": &execution.coordinator_session_id,
        "locus_ref": &execution.locus_ref,
        "work_packet_id": &execution.work_packet_id,
        "micro_task_id": &execution.micro_task_id,
        "task_board_id": &execution.task_board_id,
        "owner_session": &execution.owner_session,
        "canonical_graph": &execution.canonical_graph,
        "canonical_graph_sha256": &execution.canonical_graph_sha256,
        "canonical_launch_plan": &execution.canonical_launch_plan,
        "canonical_launch_plan_sha256": &execution.canonical_launch_plan_sha256,
        "authority": &execution.authority,
        "initial_input_ref": &execution.initial_input_ref,
        "initial_input_sha256": &execution.initial_input_sha256,
    });
    super::routing_execution::canonical_sha256(&immutable_context).map_err(|error| {
        ModelLaneError::InvalidInput(format!(
            "routing immutable context cannot be canonicalized: {error}"
        ))
    })
}

fn routing_execution_projection_json(
    execution: &super::routing_execution::ModelLaneRoutingExecutionState,
) -> ModelLaneResult<Value> {
    let mut value = serde_json::to_value(execution)?;
    let object = value.as_object_mut().ok_or_else(|| {
        ModelLaneError::InvalidInput("routing execution projection must be an object".into())
    })?;
    object.insert("event_ledger_event_id".into(), Value::String(String::new()));
    object.insert("event_ledger_seq".into(), Value::from(0));
    if let Some(stages) = object.get_mut("stages").and_then(Value::as_object_mut) {
        for stage in stages.values_mut() {
            if let Some(stage) = stage.as_object_mut() {
                stage.insert("event_ledger_event_id".into(), Value::String(String::new()));
                stage.insert("event_ledger_seq".into(), Value::from(0));
            }
        }
    }
    Ok(value)
}

fn routing_attempt_projection_json(
    attempt: &super::routing_execution::ModelLaneRoutingStageState,
) -> ModelLaneResult<Value> {
    let mut value = serde_json::to_value(attempt)?;
    let object = value.as_object_mut().ok_or_else(|| {
        ModelLaneError::InvalidInput("routing attempt projection must be an object".into())
    })?;
    object.insert("event_ledger_event_id".into(), Value::String(String::new()));
    object.insert("event_ledger_seq".into(), Value::from(0));
    Ok(value)
}

fn routing_stage_state_name(
    state: super::routing_execution::ModelLaneRoutingStageStateKind,
) -> ModelLaneResult<String> {
    serde_json::to_value(state)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| {
            ModelLaneError::IntegrityViolation(
                "routing stage state did not serialize as a stable token".into(),
            )
        })
}

fn routing_execution_from_surreal(
    row: SurrealModelLaneRoutingExecutionRow,
    attempts: Vec<crate::storage::surreal::SurrealModelLaneRoutingAttemptRow>,
    outbox: &[SurrealModelLaneRoutingOutboxRow],
) -> ModelLaneResult<super::routing_execution::ModelLaneRoutingExecutionState> {
    if attempts.len() > 4096 || outbox.len() > 4096 {
        return Err(ModelLaneError::IntegrityViolation(
            "routing execution exceeded the bounded attempt/outbox row cap".into(),
        ));
    }
    let mut execution: super::routing_execution::ModelLaneRoutingExecutionState =
        serde_json::from_value(row.record_json.clone())?;
    let durable_revision = u64::try_from(row.revision).map_err(|_| {
        ModelLaneError::IntegrityViolation("routing execution has a negative revision".into())
    })?;
    let durable_context_hash = routing_execution_context_hash(&execution)?;
    if execution.execution_id != row.execution_id
        || execution.run_id != row.run_id
        || execution.revision != durable_revision
        || row.context_hash != durable_context_hash
        || row.event_ledger_event_id.trim().is_empty()
        || row.event_ledger_seq <= 0
    {
        return Err(ModelLaneError::IntegrityViolation(
            "routing execution projection does not bind its exact durable row".into(),
        ));
    }
    let mut attempts_by_key = BTreeMap::new();
    for attempt in attempts {
        let key = (attempt.stage_id.clone(), attempt.attempt);
        if attempts_by_key.insert(key, attempt).is_some() {
            return Err(ModelLaneError::IntegrityViolation(
                "routing attempt identity is ambiguous in exact scope".into(),
            ));
        }
    }
    let mut outbox_by_key = BTreeMap::new();
    for row in outbox {
        let key = (row.stage_id.clone(), row.attempt);
        if outbox_by_key.insert(key, row).is_some() {
            return Err(ModelLaneError::IntegrityViolation(
                "routing outbox identity is ambiguous in exact scope".into(),
            ));
        }
    }
    for stage in execution.stages.values_mut() {
        let key = (stage.stage_id.clone(), i64::from(stage.attempt));
        let attempt_row = attempts_by_key.get(&key).ok_or_else(|| {
            ModelLaneError::IntegrityViolation(
                "routing execution is missing its current attempt authority".into(),
            )
        })?;
        let mut durable_stage: super::routing_execution::ModelLaneRoutingStageState =
            serde_json::from_value(attempt_row.record_json.clone())?;
        if attempt_row.execution_id != execution.execution_id
            || attempt_row.run_id != execution.run_id
            || attempt_row.attempt_id
                != format!(
                    "{}:{}:{}",
                    execution.execution_id, stage.stage_id, stage.attempt
                )
            || attempt_row.state != routing_stage_state_name(durable_stage.state)?
            || routing_attempt_projection_json(stage)? != attempt_row.record_json
            || attempt_row.event_ledger_event_id.trim().is_empty()
            || attempt_row.event_ledger_seq <= 0
        {
            return Err(ModelLaneError::IntegrityViolation(
                "routing attempt projection/EventLedger identity mismatch".into(),
            ));
        }
        durable_stage.event_ledger_event_id = attempt_row.event_ledger_event_id.clone();
        durable_stage.event_ledger_seq = attempt_row.event_ledger_seq;
        let outbox_row = outbox_by_key.get(&key).ok_or_else(|| {
            ModelLaneError::IntegrityViolation(
                "routing execution is missing its current outbox authority".into(),
            )
        })?;
        if outbox_row.command_id
            != format!(
                "routing-command:{}:{}:{}",
                execution.execution_id, durable_stage.stage_id, durable_stage.attempt
            )
            || outbox_row.execution_id != execution.execution_id
            || outbox_row.run_id != execution.run_id
            || outbox_row.status != routing_expected_outbox_status(durable_stage.state)
            || outbox_row.lease_owner != durable_stage.lease_owner
            || outbox_row.fencing_token != durable_stage.fencing_token
            || outbox_row.lease_expires_at_unix_ms
                != durable_stage
                    .lease_expires_at_unix_ms
                    .map(i64::try_from)
                    .transpose()
                    .map_err(|_| {
                        ModelLaneError::IntegrityViolation(
                            "routing lease expiry exceeds durable integer range".into(),
                        )
                    })?
            || outbox_row.event_ledger_event_id.trim().is_empty()
            || outbox_row.event_ledger_seq <= 0
        {
            return Err(ModelLaneError::IntegrityViolation(
                "routing outbox projection/EventLedger identity mismatch".into(),
            ));
        }
        *stage = durable_stage;
    }
    execution.event_ledger_event_id = row.event_ledger_event_id;
    execution.event_ledger_seq = row.event_ledger_seq;
    Ok(execution)
}

/// The outbox status that is stored with a stage in this state. Every writer whose state varies takes it
/// from here, and the reader refuses a snapshot in which the two differ.
pub(super) fn routing_expected_outbox_status(
    state: super::routing_execution::ModelLaneRoutingStageStateKind,
) -> &'static str {
    use super::routing_execution::ModelLaneRoutingStageStateKind as State;
    match state {
        State::Scheduled => "pending",
        State::Claimed | State::InFlight | State::AwaitingAuthority => "claimed",
        State::Cancelled => "cancelled",
        State::Compensated => "compensated",
        State::Succeeded | State::Failed | State::Joined => "acked",
    }
}

fn routing_diagnostics_from_surreal(
    execution: super::routing_execution::ModelLaneRoutingExecutionState,
    outbox: Vec<SurrealModelLaneRoutingOutboxRow>,
) -> ModelLaneResult<super::routing_execution::ModelLaneRoutingExecutionDiagnostics> {
    let graph_stages = execution
        .canonical_graph
        .get("stages")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ModelLaneError::IntegrityViolation(
                "routing diagnostics canonical graph has no stages".into(),
            )
        })?;
    let mut dependencies = BTreeMap::new();
    for graph_stage in graph_stages {
        let stage_id = graph_stage
            .get("stage_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ModelLaneError::IntegrityViolation(
                    "routing diagnostics graph stage has no identity".into(),
                )
            })?;
        let depends_on = graph_stage
            .get("depends_on")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ModelLaneError::IntegrityViolation(
                    "routing diagnostics graph stage has no dependency set".into(),
                )
            })?
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).ok_or_else(|| {
                    ModelLaneError::IntegrityViolation(
                        "routing diagnostics dependency is not a stable stage id".into(),
                    )
                })
            })
            .collect::<ModelLaneResult<Vec<_>>>()?;
        if dependencies
            .insert(stage_id.to_owned(), depends_on)
            .is_some()
        {
            return Err(ModelLaneError::IntegrityViolation(
                "routing diagnostics graph contains duplicate stage identity".into(),
            ));
        }
    }
    let mut outbox_by_key = BTreeMap::new();
    for row in outbox {
        let key = (row.stage_id.clone(), row.attempt);
        if outbox_by_key.insert(key, row).is_some() {
            return Err(ModelLaneError::IntegrityViolation(
                "routing diagnostics outbox identity is ambiguous".into(),
            ));
        }
    }
    let observed_at_unix_ms = Utc::now().timestamp_millis().max(0) as u64;
    let mut stages = Vec::with_capacity(execution.stages.len());
    for stage in execution.stages.values() {
        let key = (stage.stage_id.clone(), i64::from(stage.attempt));
        let row = outbox_by_key.get(&key).ok_or_else(|| {
            ModelLaneError::IntegrityViolation(
                "routing diagnostics current stage has no outbox authority".into(),
            )
        })?;
        stages.push(super::routing_execution::ModelLaneRoutingStageDiagnostics {
            execution_id: execution.execution_id.clone(),
            stage_id: stage.stage_id.clone(),
            state: routing_stage_state_name(stage.state)?,
            attempt: stage.attempt,
            dispatch_target: routing_stable_token(&stage.dispatch_target)?,
            dependency_stage_ids: dependencies.get(&stage.stage_id).cloned().ok_or_else(|| {
                ModelLaneError::IntegrityViolation(
                    "routing diagnostics current stage is absent from canonical graph".into(),
                )
            })?,
            expected_run_id: stage.expected_run_id.clone(),
            expected_lane_id: stage.expected_lane_id.clone(),
            expected_model_id: stage.expected_model_id.clone(),
            expected_provider: stage
                .expected_provider
                .map(|provider| format!("{provider:?}").to_ascii_lowercase()),
            instance_id: stage.instance_id.clone(),
            lane_id: stage.lane_id.clone(),
            input_refs: stage.input_refs.clone(),
            output_ref: stage.output_ref.clone(),
            output_message_ref: stage.output_message_ref.clone(),
            authority_request_message_ref: stage.authority_request_message_ref.clone(),
            output_sha256: stage.output_sha256.clone(),
            authority_ref: stage.authority_ref.clone(),
            lease_owner: stage.lease_owner.clone(),
            fencing_token: stage.fencing_token.clone(),
            lease_expires_at_unix_ms: stage.lease_expires_at_unix_ms,
            lease_expired: stage
                .lease_expires_at_unix_ms
                .is_some_and(|expires| expires <= observed_at_unix_ms),
            detail: stage.detail.clone(),
            event_ledger_event_id: stage.event_ledger_event_id.clone(),
            event_ledger_seq: stage.event_ledger_seq,
            updated_at_unix_ms: stage.updated_at_unix_ms,
            outbox: super::routing_execution::ModelLaneRoutingOutboxDiagnostics {
                command_id: row.command_id.clone(),
                status: row.status.clone(),
                fencing_token: row.fencing_token.clone(),
                lease_owner: row.lease_owner.clone(),
                lease_expires_at_unix_ms: row
                    .lease_expires_at_unix_ms
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| {
                        ModelLaneError::IntegrityViolation(
                            "routing diagnostics outbox has negative lease expiry".into(),
                        )
                    })?,
                event_ledger_event_id: row.event_ledger_event_id.clone(),
                event_ledger_seq: row.event_ledger_seq,
                created_at_unix_ms: u64::try_from(row.created_at_unix_ms).map_err(|_| {
                    ModelLaneError::IntegrityViolation(
                        "routing diagnostics outbox has negative creation time".into(),
                    )
                })?,
                updated_at_unix_ms: u64::try_from(row.updated_at_unix_ms).map_err(|_| {
                    ModelLaneError::IntegrityViolation(
                        "routing diagnostics outbox has negative update time".into(),
                    )
                })?,
            },
        });
    }
    Ok(
        super::routing_execution::ModelLaneRoutingExecutionDiagnostics {
            execution_id: execution.execution_id,
            run_id: execution.run_id,
            selecting_decision_id: execution.selecting_decision_id,
            selecting_decision_event_id: execution.selecting_decision_event_id,
            selecting_decision_event_seq: execution.selecting_decision_event_seq,
            trace_id: execution.trace_id,
            run_span_id: execution.run_span_id,
            coordinator_session_id: execution.coordinator_session_id,
            locus_ref: execution.locus_ref,
            work_packet_id: execution.work_packet_id,
            micro_task_id: execution.micro_task_id,
            task_board_id: execution.task_board_id,
            owner_session: execution.owner_session,
            canonical_graph_sha256: execution.canonical_graph_sha256,
            canonical_launch_plan_sha256: execution.canonical_launch_plan_sha256,
            cloud_consent_receipt_ref: execution.authority.cloud_consent_receipt_ref,
            validator_authority_ref: execution.authority.validator_authority_ref,
            operator_authority_ref: execution.authority.operator_authority_ref,
            initial_input_ref: execution.initial_input_ref,
            initial_input_sha256: execution.initial_input_sha256,
            status: routing_stable_token(&execution.status)?,
            failure_reason: execution.failure_reason,
            cancel_reason: execution.cancel_reason,
            revision: execution.revision,
            stages,
            event_ledger_event_id: execution.event_ledger_event_id,
            event_ledger_seq: execution.event_ledger_seq,
        },
    )
}

fn routing_stable_token<T: Serialize>(value: &T) -> ModelLaneResult<String> {
    serde_json::to_value(value)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| {
            ModelLaneError::IntegrityViolation(
                "routing enum did not serialize as a stable token".into(),
            )
        })
}

pub(crate) fn surreal_message_record(
    stored: SurrealModelLaneRecord,
) -> ModelLaneResult<ModelLaneMessageRecord> {
    let value: Value = serde_json::from_str(&stored.record_json)?;
    let persisted = if value.get("inner").is_some() {
        serde_json::from_value::<SurrealStoredModelLaneMessage>(value)?
    } else {
        SurrealStoredModelLaneMessage {
            inner: serde_json::from_value(value)?,
            crdt_authority_binding: None,
        }
    };
    Ok(ModelLaneMessageRecord {
        inner: persisted.inner,
        crdt_authority_binding: persisted.crdt_authority_binding,
        event_ledger_event_id: stored.event_id,
        event_ledger_seq: stored.event_seq,
        event_stream_version: stored.event_stream_version,
        transaction_seq: stored.transaction_seq,
    })
}

fn surreal_context_bundle_artifact_record(
    stored: SurrealModelLaneRecord,
) -> ModelLaneResult<ModelLaneContextBundleArtifactBindingRecord> {
    let record: ModelLaneContextBundleArtifactBindingRecord =
        serde_json::from_str(&stored.record_json)?;
    if record.event_ledger_event_id != stored.event_id || record.event_ledger_seq != stored.event_seq
        || record.event_stream_version != stored.event_stream_version || record.transaction_seq != stored.transaction_seq {
        return Err(ModelLaneError::IntegrityViolation("ContextBundle record lacks matching finalized EventLedger metadata".into()));
    }
    Ok(record)
}

fn surreal_context_bundle_handoff_record(
    stored: SurrealModelLaneRecord,
) -> ModelLaneResult<ModelLaneContextBundleHandoffRecord> {
    let record: ModelLaneContextBundleHandoffRecord =
        serde_json::from_str(&stored.record_json)?;
    if record.event_ledger_event_id != stored.event_id || record.event_ledger_seq != stored.event_seq
        || record.event_stream_version != stored.event_stream_version || record.transaction_seq != stored.transaction_seq {
        return Err(ModelLaneError::IntegrityViolation("ContextBundle record lacks matching finalized EventLedger metadata".into()));
    }
    Ok(record)
}

fn recovery_cloud_provenance_error(error: SurrealStorageError) -> ModelLaneError {
    if matches!(&error, SurrealStorageError::InvalidCloudModelLaneRecord { .. })
        || error.to_string().contains("HSK-CLOUD-CHECKPOINT-PROVENANCE-UNVERIFIABLE")
    {
        ModelLaneError::RecoveryProvenanceUnverifiable
    } else {
        ModelLaneError::Surreal(error)
    }
}

fn surreal_recovery_checkpoint_record(
    stored: SurrealModelLaneRecord,
) -> ModelLaneResult<ModelLaneRecoveryCheckpointRecord> {
    let mut record: ModelLaneRecoveryCheckpointRecord = serde_json::from_str(&stored.record_json)?;
    record.event_ledger_event_id = stored.event_id;
    record.event_ledger_seq = stored.event_seq;
    record.event_stream_version = stored.event_stream_version;
    record.transaction_seq = stored.transaction_seq;
    Ok(record)
}

fn surreal_recovery_event_record(
    stored: SurrealModelLaneRecord,
) -> ModelLaneResult<ModelLaneRecoveryEventRecord> {
    let mut record: ModelLaneRecoveryEventRecord = serde_json::from_str(&stored.record_json)?;
    record.event_ledger_event_id = stored.event_id;
    record.event_ledger_seq = stored.event_seq;
    record.event_stream_version = stored.event_stream_version;
    record.transaction_seq = stored.transaction_seq;
    Ok(record)
}

fn surreal_lease_record(stored: SurrealModelLaneRecord) -> ModelLaneResult<ModelLaneLeaseRecord> {
    let mut record: ModelLaneLeaseRecord = serde_json::from_str(&stored.record_json)?;
    record.event_ledger_event_id = stored.event_id;
    record.event_ledger_seq = stored.event_seq;
    record.event_stream_version = stored.event_stream_version;
    record.transaction_seq = stored.transaction_seq;
    Ok(record)
}

fn surreal_diagnostic_tier_record(
    stored: SurrealModelLaneRecord,
) -> ModelLaneResult<ModelLaneDiagnosticTierStatusRecord> {
    let mut record: ModelLaneDiagnosticTierStatusRecord =
        serde_json::from_str(&stored.record_json)?;
    record.event_ledger_event_id = stored.event_id;
    record.event_ledger_seq = stored.event_seq;
    record.event_stream_version = stored.event_stream_version;
    record.transaction_seq = stored.transaction_seq;
    Ok(record)
}

/// The decision_id and idempotency_key that a promotion consumption was recorded for.
fn promotion_consumption_decision(body_json: &str) -> ModelLaneResult<(String, String)> {
    #[derive(Deserialize)]
    struct Consumption { decision_id: String, input_json: String }
    #[derive(Deserialize)]
    struct Input { idempotency_key: String }
    let body: Consumption = serde_json::from_str(body_json)?;
    let input: Input = serde_json::from_str(&body.input_json)?;
    Ok((body.decision_id, input.idempotency_key))
}

fn surreal_mt_runtime_status_record(
    stored: SurrealModelLaneRecord,
) -> ModelLaneResult<ModelLaneMtRuntimeStatusRecord> {
    let mut record: ModelLaneMtRuntimeStatusRecord = serde_json::from_str(&stored.record_json)?;
    record.event_ledger_event_id = stored.event_id;
    record.event_ledger_seq = stored.event_seq;
    record.event_stream_version = stored.event_stream_version;
    record.transaction_seq = stored.transaction_seq;
    Ok(record)
}

fn surreal_selection_audit_record(
    stored: SurrealModelLaneRecord,
) -> ModelLaneResult<ModelLaneSelectionAuditRecord> {
    let mut record: ModelLaneSelectionAuditRecord = serde_json::from_str(&stored.record_json)?;
    record.event_ledger_event_id = stored.event_id;
    record.event_ledger_seq = stored.event_seq;
    record.event_stream_version = stored.event_stream_version;
    record.transaction_seq = stored.transaction_seq;
    Ok(record)
}

#[cfg(feature = "surreal-test-support")]
fn surreal_record_kind(value: &str) -> Option<SurrealRecordKind> {
    Some(match value {
        "run" => SurrealRecordKind::Run,
        "lane" => SurrealRecordKind::Lane,
        "message" => SurrealRecordKind::Message,
        "promotion_decision" => SurrealRecordKind::PromotionDecision,
        "context_artifact" => SurrealRecordKind::ContextArtifact,
        "context_handoff" => SurrealRecordKind::ContextHandoff,
        "recovery_checkpoint" => SurrealRecordKind::RecoveryCheckpoint,
        "recovery_event" => SurrealRecordKind::RecoveryEvent,
        "lease" => SurrealRecordKind::Lease,
        "diagnostic_tier" => SurrealRecordKind::DiagnosticTier,
        "mt_runtime_status" => SurrealRecordKind::MtRuntimeStatus,
        "session_cleanup_receipt" => SurrealRecordKind::SessionCleanupReceipt,
        "selection_audit" => SurrealRecordKind::SelectionAudit,
        _ => return None,
    })
}

fn cleanup_receipt_aggregate_id(instance_id: &str, process_uuid: Uuid) -> String {
    format!("session-cleanup:{instance_id}:{process_uuid}")
}

fn cleanup_receipt_from_surreal(
    stored: &SurrealModelLaneRecord,
) -> ModelLaneResult<DurableSessionCleanupReceipt> {
    let value: Value = serde_json::from_str(&stored.record_json)?;
    if value.get("schema_id").and_then(Value::as_str) != Some("hsk.swarm_session_cleanup_receipt@1")
    {
        return Err(ModelLaneError::IntegrityViolation(
            "cleanup receipt has an unsupported or missing schema_id".into(),
        ));
    }
    let receipt: DurableSessionCleanupReceipt = serde_json::from_value(value)?;
    if stored.aggregate_id != cleanup_receipt_aggregate_id(&receipt.instance_id, receipt.process_uuid)
        && stored.aggregate_id != receipt.instance_id {
        return Err(ModelLaneError::IntegrityViolation(
            "cleanup receipt aggregate identity mismatch".into(),
        ));
    }
    Ok(receipt)
}

fn json_named_value_matches(value: &Value, fields: &[&str], expected: &str) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(name, value)| {
            (fields.iter().any(|field| *field == name) && json_value_contains(value, expected))
                || json_named_value_matches(value, fields, expected)
        }),
        Value::Array(values) => values
            .iter()
            .any(|value| json_named_value_matches(value, fields, expected)),
        _ => false,
    }
}

fn json_value_contains(value: &Value, expected: &str) -> bool {
    match value {
        Value::String(value) => value == expected,
        Value::Array(values) => values
            .iter()
            .any(|value| json_value_contains(value, expected)),
        Value::Object(values) => values
            .values()
            .any(|value| json_value_contains(value, expected)),
        _ => false,
    }
}

async fn validate_recovery_payload_refs_surreal(
    provider: &SurrealModelLaneStore,
    scope: &SurrealModelLaneScope,
    checkpoint: &ModelLaneRecoveryCheckpointRecord,
    forward_bound_event_ledger_seq: i64,
    messages: &[ModelLaneMessageRecord],
) -> ModelLaneResult<()> {
    if checkpoint.last_event_ledger_seq <= 0 {
        let failure = ModelLaneRecoveryFailureKind::CorruptCheckpoint;
        return Err(ModelLaneError::InvalidInput(format!(
            "{} {} checkpoint {} has non-positive last_event_ledger_seq",
            failure.code(),
            failure.as_str(),
            checkpoint.checkpoint_id
        )));
    }
    for message in messages {
        if message.authority == ModelLaneAuthority::Promoted
            || model_lane_message_has_crdt_authority(&message.inner)
            || message.crdt_authority_binding.is_some()
        {
            continue;
        }
        let payload_bound = if message.event_ledger_seq <= checkpoint.last_event_ledger_seq {
            checkpoint.last_event_ledger_seq
        } else {
            forward_bound_event_ledger_seq
        };
        let rows = provider.find_by_term(
            SurrealRecordKind::ContextArtifact,
            &format!("artifact_ref={}", message.payload_ref),
            scope,
        ).await?;
        let mut payload_authorized = false;
        for row in rows {
            provider.validate_event_link(SurrealRecordKind::ContextArtifact, &row, scope).await?;
            if row.run_id != checkpoint.run_id || row.event_seq > payload_bound {
                continue;
            }
            let artifact = surreal_context_bundle_artifact_record(row)?;
            payload_authorized |= artifact.run_id == message.run_id
                && artifact.event_ledger_stream_id == message.event_ledger_stream_id
                && artifact.artifact_ref == message.payload_ref
                && artifact.artifact_payload_ref == message.payload_ref
                && artifact.artifact_sha256 == message.payload_sha256
                && artifact.content_hash == message.payload_sha256;
        }
        if !payload_authorized {
            let failure = ModelLaneRecoveryFailureKind::MissingPayloadAuthority;
            return Err(ModelLaneError::IntegrityViolation(format!(
                "{} {} message {} has no recovery-bounded exact-scope payload authority",
                failure.code(), failure.as_str(), message.message_id,
            )));
        }
    }
    for payload_ref in &checkpoint.open_payload_refs {
        let message_match = messages.iter().any(|message| {
            message.payload_ref == payload_ref.as_str()
                && message.event_ledger_seq <= checkpoint.last_event_ledger_seq
        });
        let rows = provider
            .find_by_term(
                SurrealRecordKind::ContextArtifact,
                &format!("artifact_ref={payload_ref}"),
                scope,
            )
            .await?;
        let mut artifact_match = false;
        for row in rows {
            provider
                .validate_event_link(SurrealRecordKind::ContextArtifact, &row, scope)
                .await?;
            artifact_match |= row.run_id == checkpoint.run_id
                && row.event_seq <= checkpoint.last_event_ledger_seq;
        }
        if !message_match && !artifact_match {
            let failure = ModelLaneRecoveryFailureKind::MissingPayloadAuthority;
            return Err(ModelLaneError::IntegrityViolation(format!(
                "{} {} checkpoint {} open payload ref {} has no recovery-bounded exact-scope authority",
                failure.code(), failure.as_str(), checkpoint.checkpoint_id, payload_ref,
            )));
        }
    }
    Ok(())
}

async fn validate_recovery_crdt_posture_surreal(
    provider: &SurrealModelLaneStore,
    scope: &SurrealModelLaneScope,
    events: &[ModelLaneRecoveryEventRecord],
    messages: &[ModelLaneMessageRecord],
) -> ModelLaneResult<()> {
    for event in events {
        if event.crdt_stale_base_ref.is_some()
            || (event.event_kind == ModelLaneRecoveryEventKind::CrdtUpdateObserved
                && (event.crdt_base_snapshot_ref.is_none() || event.crdt_state_vector.is_none()))
        {
            let failure = ModelLaneRecoveryFailureKind::StaleCrdtBase;
            return Err(ModelLaneError::InvalidInput(format!(
                "{} {} recovery_event_id {} cannot be replayed against a stale or missing CRDT base",
                failure.code(),
                failure.as_str(),
                event.recovery_event_id
            )));
        }
        if event.event_kind != ModelLaneRecoveryEventKind::CrdtUpdateObserved {
            continue;
        }
        let base_ref = event.crdt_base_snapshot_ref.as_deref().unwrap_or_default();
        let state_vector = event.crdt_state_vector.as_deref().unwrap_or_default();
        let snapshot = provider
            .crdt_snapshot_by_ref(base_ref, scope)
            .await?
            .ok_or_else(|| {
                ModelLaneError::IntegrityViolation(format!(
                    "recovery event {} CRDT base is outside its exact resource scope",
                    event.recovery_event_id
                ))
            })?;
        validate_surreal_crdt_snapshot_row(&snapshot, scope)?;
        if snapshot.state_vector != state_vector
            || !messages.iter().any(|message| {
                message.crdt_base_snapshot_ref.as_deref() == Some(base_ref)
                    && message.crdt_state_vector.as_deref() == Some(state_vector)
                    && message.crdt_stale_base_ref.is_none()
                    && event
                        .lane_id
                        .as_deref()
                        .map_or(true, |lane_id| message.from_lane_id == lane_id)
            })
        {
            let failure = ModelLaneRecoveryFailureKind::StaleCrdtBase;
            return Err(ModelLaneError::InvalidInput(format!(
                "{} {} recovery_event_id {} has no exact-scope message CRDT base/state authority",
                failure.code(),
                failure.as_str(),
                event.recovery_event_id
            )));
        }
    }
    Ok(())
}

fn recovery_checkpoint_search_terms(record: &ModelLaneRecoveryCheckpointRecord) -> Vec<String> {
    let mut terms = vec![
        format!("idempotency_key={}", record.idempotency_key),
        format!("session_id={}", record.session_id),
        format!("model_session_id={}", record.model_session_id),
        format!("event_ledger_stream_id={}", record.event_ledger_stream_id),
        format!("checkpoint_status={}", record.checkpoint_status.as_str()),
    ];
    if let Some(lane_id) = record.lane_id.as_deref() {
        terms.push(format!("lane_id={lane_id}"));
    }
    terms
}

fn recovery_event_search_terms(record: &ModelLaneRecoveryEventRecord) -> Vec<String> {
    let mut terms = vec![
        format!("idempotency_key={}", record.idempotency_key),
        format!("event_ledger_stream_id={}", record.event_ledger_stream_id),
        format!("event_kind={}", record.event_kind.as_str()),
        format!("recovery_status={}", record.recovery_status.as_str()),
        format!("replay_order_seq={}", record.replay_order_seq),
    ];
    if let Some(lane_id) = record.lane_id.as_deref() {
        terms.push(format!("lane_id={lane_id}"));
    }
    if let Some(session_id) = record.session_id.as_deref() {
        terms.push(format!("session_id={session_id}"));
    }
    if let Some(model_session_id) = record.model_session_id.as_deref() {
        terms.push(format!("model_session_id={model_session_id}"));
    }
    terms
}

fn diagnostic_tier_search_terms(record: &ModelLaneDiagnosticTierStatusRecord) -> Vec<String> {
    vec![
        format!("idempotency_key={}", record.idempotency_key),
        format!("behavior_id={}", record.behavior_id),
        format!("tier={}", record.tier.as_str()),
        format!("micro_task_id={}", record.micro_task_id),
    ]
}

fn mt_runtime_status_search_terms(record: &ModelLaneMtRuntimeStatusRecord) -> Vec<String> {
    vec![
        format!("idempotency_key={}", record.idempotency_key),
        format!("work_packet_id={}", record.work_packet_id),
        format!("micro_task_id={}", record.micro_task_id),
        format!("task_board_id={}", record.task_board_id),
        format!("status={}", record.status.as_str()),
    ]
}

fn lease_search_terms(record: &ModelLaneLeaseRecord) -> Vec<String> {
    let mut terms = vec![
        format!("idempotency_key={}", record.idempotency_key),
        format!("scope_ref={}", record.scope_ref),
        format!("holder_actor_id={}", record.holder_actor_id),
        format!("holder_session_id={}", record.holder_session_id),
        format!("state={}", record.state.as_str()),
    ];
    if let Some(lane_id) = record.lane_id.as_deref() {
        terms.push(format!("lane_id={lane_id}"));
    }
    terms
}

fn context_bundle_artifact_search_terms(
    record: &ModelLaneContextBundleArtifactBindingRecord,
) -> Vec<String> {
    vec![
        format!("idempotency_key={}", record.idempotency_key),
        format!("artifact_ref={}", record.artifact_ref),
        format!("trace_id={}", record.trace_id),
    ]
}

fn context_bundle_handoff_search_terms(
    record: &ModelLaneContextBundleHandoffRecord,
) -> Vec<String> {
    vec![
        format!("idempotency_key={}", record.idempotency_key),
        format!("context_bundle_id={}", record.context_bundle_id),
        format!("downstream_lane_id={}", record.downstream_lane_id),
        format!("source_message_id={}", record.source_message_id),
        format!("artifact_ref={}", record.artifact_ref),
        format!("trace_id={}", record.trace_id),
    ]
}

fn validate_surreal_message_retry(
    existing: ModelLaneMessageRecord,
    input: &NewModelLaneMessage,
) -> ModelLaneResult<ModelLaneMessageRecord> {
    if existing.payload_sha256 != input.payload_sha256 {
        return Err(ModelLaneError::IdempotencyConflict(format!(
            "idempotency_key {} already belongs to payload_sha256 {}",
            input.idempotency_key, existing.payload_sha256
        )));
    }
    // Contract (MT-002): a duplicate retry carrying the same idempotency_key AND the same
    // payload hash MUST be idempotent; only a different payload hash may fail closed. The
    // payload hash is checked above, so what remains is to normalize the fields that are
    // per-attempt identity rather than meaning. message_id and its derived span, correlation
    // and artifact-ref values differ on every retry by construction, so comparing them would
    // reject exactly the replay the contract requires to succeed. Meaning-bearing fields
    // (run_id, lanes, kind, authority, summary, payload_sha256) stay under the equality guard
    // and still fail closed.
    let mut retry_identity = input.clone();
    retry_identity.message_id = existing.message_id.clone();
    retry_identity.message_span_id = existing.message_span_id.clone();
    retry_identity.payload_ref = existing.inner.payload_ref.clone();
    retry_identity.replay_order_key = existing.inner.replay_order_key.clone();
    if let (Some(retry_routing), Some(existing_routing)) = (
        retry_identity.routing.as_mut(),
        existing.inner.routing.as_ref(),
    ) {
        retry_routing.correlation_id = existing_routing.correlation_id.clone();
    }
    ensure_idempotent_input_matches(
        "model_lane_message",
        &input.idempotency_key,
        &existing.inner,
        &retry_identity,
    )?;
    Ok(existing)
}

fn surreal_promotion_record(
    stored: SurrealModelLaneRecord,
) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
    let mut record: ModelLanePromotionDecisionRecord = serde_json::from_str(&stored.record_json)?;
    record.event_ledger_event_id = stored.event_id;
    record.event_ledger_seq = stored.event_seq;
    record.event_stream_version = stored.event_stream_version;
    record.transaction_seq = stored.transaction_seq;
    Ok(record)
}

fn validate_surreal_promotion_record_authority(
    record: &ModelLanePromotionDecisionRecord,
    exact_scope: &ExactResourceScopeAttribution,
) -> ModelLaneResult<()> {
    let expected_basis = promotion_canonical_hash_basis(
        &record.inner,
        record.outcome,
        record.final_state,
        record.denial_reason,
        record.current_event_ledger_version,
        record.current_schema_id.as_deref(),
        exact_scope,
    );
    let expected_hash = dexterity_sha256_hex(serde_json::to_vec(&expected_basis)?);
    let expected_input_refs = canonicalize_refs("input_refs", &record.input_refs)?;
    if record.canonical_hash_basis != expected_basis
        || record.canonical_decision_hash != expected_hash
        || record.canonical_input_refs != expected_input_refs
        || record.state_history != promotion_state_history(record.outcome)
        || record.state_history.last().copied() != Some(record.final_state)
        || record.event_ledger_seq <= 0
        || record.event_stream_version <= 0
        || record.transaction_seq <= 0
    {
        return Err(ModelLaneError::AuthorityDenied(
            "PromotionGate decision projection does not equal its canonical scoped Surreal authority"
                .into(),
        ));
    }
    Ok(())
}

fn promotion_search_terms(input: &ModelLanePromotionDecisionRecord) -> Vec<String> {
    vec![
        format!("decision_id={}", input.decision_id),
        format!("run_id={}", input.run_id),
        format!("trace_id={}", input.trace_id),
        format!("idempotency_key={}", input.idempotency_key),
        format!("canonical_decision_hash={}", input.canonical_decision_hash),
    ]
}

fn run_search_terms(input: &NewModelLaneRun) -> Vec<String> {
    let mut terms = vec![
        format!("run_id={}", input.run_id),
        format!("trace_id={}", input.trace_id),
        format!("coordinator_session_id={}", input.coordinator_session_id),
        format!("idempotency_key={}", input.idempotency_key),
    ];
    terms.extend(
        input
            .lane_ids
            .iter()
            .map(|value| format!("lane_id={value}")),
    );
    terms
}

fn lane_search_terms(input: &NewModelLane) -> Vec<String> {
    vec![
        format!("lane_id={}", input.lane_id),
        format!("run_id={}", input.run_id),
        format!("trace_id={}", input.trace_id),
        format!("session_id={}", input.session_id),
        format!("model_session_id={}", input.model_session_id),
    ]
}

fn message_search_terms(input: &NewModelLaneMessage) -> Vec<String> {
    let mut terms = vec![
        format!("message_id={}", input.message_id),
        format!("run_id={}", input.run_id),
        format!("trace_id={}", input.trace_id),
        format!("from_lane_id={}", input.from_lane_id),
        format!("idempotency_key={}", input.idempotency_key),
        format!("payload_ref={}", input.payload_ref),
    ];
    if let ModelLaneTarget::Lane(target_lane_id) = &input.to_lane {
        terms.push(format!("to_lane_id={target_lane_id}"));
    }
    terms
}

fn surreal_message_write(
    input: &NewModelLaneMessage,
    crdt_authority_binding: Option<ModelLaneCrdtAuthorityBinding>,
    scope: &SurrealModelLaneScope,
) -> ModelLaneResult<SurrealModelLaneWrite> {
    let persisted = SurrealStoredModelLaneMessage {
        inner: input.clone(),
        crdt_authority_binding,
    };
    Ok(SurrealModelLaneWrite {
        kind: SurrealRecordKind::Message,
        event_ledger_stream_id: Some(input.event_ledger_stream_id.clone()),
        aggregate_id: input.message_id.clone(),
        run_id: input.run_id.clone(),
        idempotency_key: input.idempotency_key.clone(),
        record_json: serde_json::to_string(&persisted)?,
        search_terms: message_search_terms(input),
        event_payload_json: scoped_surreal_event_payload(
            "hsk.model_lane_message@1",
            &persisted,
            scope,
        )?,
    })
}

fn surreal_binding_write(
    input: &NewModelLaneContextBundleArtifactBinding,
    scope: &SurrealModelLaneScope,
) -> ModelLaneResult<SurrealModelLaneWrite> {
    let prepared = ModelLaneContextBundleArtifactBindingRecord {
        inner: input.clone(),
        artifact_binding_hash: context_bundle_artifact_binding_hash(input)?,
        event_ledger_event_id: String::new(),
        event_ledger_seq: 0,
        event_stream_version: 0,
        transaction_seq: 0,
    };
    Ok(SurrealModelLaneWrite {
        kind: SurrealRecordKind::ContextArtifact,
        event_ledger_stream_id: Some(input.event_ledger_stream_id.clone()),
        aggregate_id: input.artifact_binding_id.clone(),
        run_id: input.run_id.clone(),
        idempotency_key: input.idempotency_key.clone(),
        record_json: serde_json::to_string(&prepared)?,
        search_terms: vec![
            format!("artifact_binding_id={}", input.artifact_binding_id),
            format!("run_id={}", input.run_id),
            format!("trace_id={}", input.trace_id),
            format!("artifact_ref={}", input.artifact_ref),
            format!("idempotency_key={}", input.idempotency_key),
        ],
        event_payload_json: scoped_surreal_event_payload(
            "hsk.model_lane_context_bundle_artifact@1",
            &prepared,
            scope,
        )?,
    })
}

fn validate_surreal_binding_retry(
    stored: &SurrealModelLaneRecord,
    input: &NewModelLaneContextBundleArtifactBinding,
) -> ModelLaneResult<()> {
    let existing: NewModelLaneContextBundleArtifactBinding =
        serde_json::from_str(&stored.record_json)?;
    let expected_hash = context_bundle_artifact_binding_hash(input)?;
    if context_bundle_artifact_binding_hash(&existing)? != expected_hash {
        return Err(ModelLaneError::IdempotencyConflict(format!(
            "idempotency_key {} already belongs to a different artifact binding",
            input.idempotency_key
        )));
    }
    Ok(())
}

fn lane_event_idempotency_key(input: &NewModelLane) -> String {
    if input.restart_generation == 0 {
        format!("model-lane:{}:{}", input.run_id, input.lane_id)
    } else {
        format!(
            "model-lane:{}:{}:restart:{}",
            input.run_id, input.lane_id, input.restart_generation
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneKind {
    LocalModel,
    CloudModel,
    CliModel,
    HumanOperator,
    Subagent,
    Validator,
}

impl ModelLaneKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LocalModel => "local_model",
            Self::CloudModel => "cloud_model",
            Self::CliModel => "cli_model",
            Self::HumanOperator => "human_operator",
            Self::Subagent => "subagent",
            Self::Validator => "validator",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeBinding {
    Local,
    Cloud,
    CliBridge,
    Human,
    Subagent,
    Validator,
}

impl RuntimeBinding {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cloud => "cloud",
            Self::CliBridge => "cli_bridge",
            Self::Human => "human",
            Self::Subagent => "subagent",
            Self::Validator => "validator",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchAuthority {
    ModelRuntime,
    CloudLane,
    CliBridge,
    Operator,
    SubagentManager,
    ValidatorRunner,
}

impl LaunchAuthority {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ModelRuntime => "model_runtime",
            Self::CloudLane => "cloud_lane",
            Self::CliBridge => "cli_bridge",
            Self::Operator => "operator",
            Self::SubagentManager => "subagent_manager",
            Self::ValidatorRunner => "validator_runner",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneProviderKind {
    OpenAi,
    Anthropic,
    LocalRuntime,
    OfficialCli,
    Human,
    Subagent,
    Validator,
    Other,
}

impl ModelLaneProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::LocalRuntime => "local_runtime",
            Self::OfficialCli => "official_cli",
            Self::Human => "human",
            Self::Subagent => "subagent",
            Self::Validator => "validator",
            Self::Other => "other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DexterityLaunchAdapterKind {
    LocalModelRuntime,
    ByokCloudOpenAi,
    ByokCloudAnthropic,
    OfficialCliBridge,
    CliBridge,
    HumanOperator,
    Subagent,
    Validator,
    DirectEndpoint,
    FrontendAppSrc,
    AppSrcTauri,
    TerminalOnly,
    ExternalCompat,
}

impl DexterityLaunchAdapterKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LocalModelRuntime => "local_model_runtime",
            Self::ByokCloudOpenAi => "byok_cloud_openai",
            Self::ByokCloudAnthropic => "byok_cloud_anthropic",
            Self::OfficialCliBridge => "official_cli_bridge",
            Self::CliBridge => "cli_bridge",
            Self::HumanOperator => "human_operator",
            Self::Subagent => "subagent",
            Self::Validator => "validator",
            Self::DirectEndpoint => "direct_endpoint",
            Self::FrontendAppSrc => "frontend_app_src",
            Self::AppSrcTauri => "app_src_tauri",
            Self::TerminalOnly => "terminal_only",
            Self::ExternalCompat => "external_compat",
        }
    }

    fn is_bypass(&self) -> bool {
        matches!(
            self,
            Self::DirectEndpoint
                | Self::FrontendAppSrc
                | Self::AppSrcTauri
                | Self::TerminalOnly
                | Self::ExternalCompat
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DexterityLaunchAdapterDescriptor {
    pub adapter_kind: DexterityLaunchAdapterKind,
    pub kind: ModelLaneKind,
    pub runtime_binding: RuntimeBinding,
    pub launch_authority: LaunchAuthority,
    pub provider_kind: ModelLaneProviderKind,
    pub default_backend: String,
    pub default_adapter_id: String,
    pub required_capability_tokens: Vec<String>,
    pub supported_tool_capability_tokens: Vec<String>,
    pub provider_feature_profile_ref: String,
    pub requested_execution_policy_ref: String,
    pub effective_execution_policy_ref: String,
    pub requires_projection_plan: bool,
    pub requires_consent_receipt: bool,
    pub requires_process_ownership: bool,
    pub no_os_process_reason_ref: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DexterityLaunchAdapterRegistry {
    descriptors: BTreeMap<DexterityLaunchAdapterKind, DexterityLaunchAdapterDescriptor>,
}

impl DexterityLaunchAdapterRegistry {
    pub fn standard() -> Self {
        let descriptors = [
            descriptor(
                DexterityLaunchAdapterKind::LocalModelRuntime,
                ModelLaneKind::LocalModel,
                RuntimeBinding::Local,
                LaunchAuthority::ModelRuntime,
                ModelLaneProviderKind::LocalRuntime,
                "model_runtime",
                "model_runtime",
                ["capability://dexterity/local-generate"],
                ["tool-capability://read-context"],
                false,
                false,
                true,
                None,
            ),
            descriptor(
                DexterityLaunchAdapterKind::ByokCloudOpenAi,
                ModelLaneKind::CloudModel,
                RuntimeBinding::Cloud,
                LaunchAuthority::CloudLane,
                ModelLaneProviderKind::OpenAi,
                "cloud_lane_openai",
                "openai_byok",
                ["capability://dexterity/cloud-generate"],
                ["tool-capability://read-context"],
                true,
                true,
                true,
                None,
            ),
            descriptor(
                DexterityLaunchAdapterKind::ByokCloudAnthropic,
                ModelLaneKind::CloudModel,
                RuntimeBinding::Cloud,
                LaunchAuthority::CloudLane,
                ModelLaneProviderKind::Anthropic,
                "cloud_lane_anthropic",
                "anthropic_byok",
                ["capability://dexterity/cloud-generate"],
                ["tool-capability://read-context"],
                true,
                true,
                true,
                None,
            ),
            descriptor(
                DexterityLaunchAdapterKind::OfficialCliBridge,
                ModelLaneKind::CliModel,
                RuntimeBinding::CliBridge,
                LaunchAuthority::CliBridge,
                ModelLaneProviderKind::OfficialCli,
                "official_cli_bridge",
                "official_cli_bridge",
                ["capability://dexterity/cli-generate"],
                ["tool-capability://read-context"],
                false,
                false,
                true,
                None,
            ),
            descriptor(
                DexterityLaunchAdapterKind::CliBridge,
                ModelLaneKind::CliModel,
                RuntimeBinding::CliBridge,
                LaunchAuthority::CliBridge,
                ModelLaneProviderKind::OfficialCli,
                "cli_bridge",
                "cli_bridge",
                ["capability://dexterity/cli-bridge"],
                ["tool-capability://read-context"],
                false,
                false,
                true,
                None,
            ),
            descriptor(
                DexterityLaunchAdapterKind::HumanOperator,
                ModelLaneKind::HumanOperator,
                RuntimeBinding::Human,
                LaunchAuthority::Operator,
                ModelLaneProviderKind::Human,
                "operator_lane",
                "operator",
                ["capability://dexterity/operator-participant"],
                ["tool-capability://read-context"],
                false,
                false,
                false,
                Some("no-os-process://operator-lane".to_string()),
            ),
            descriptor(
                DexterityLaunchAdapterKind::Subagent,
                ModelLaneKind::Subagent,
                RuntimeBinding::Subagent,
                LaunchAuthority::SubagentManager,
                ModelLaneProviderKind::Subagent,
                "subagent_manager",
                "subagent_manager",
                ["capability://dexterity/subagent-participant"],
                ["tool-capability://read-context"],
                false,
                false,
                false,
                Some("no-os-process://subagent-manager-owned".to_string()),
            ),
            descriptor(
                DexterityLaunchAdapterKind::Validator,
                ModelLaneKind::Validator,
                RuntimeBinding::Validator,
                LaunchAuthority::ValidatorRunner,
                ModelLaneProviderKind::Validator,
                "validator_runner",
                "validator_runner",
                ["capability://dexterity/validator-participant"],
                ["tool-capability://read-context"],
                false,
                false,
                false,
                Some("no-os-process://validator-runner-owned".to_string()),
            ),
        ]
        .into_iter()
        .map(|entry| (entry.adapter_kind.clone(), entry))
        .collect();
        Self { descriptors }
    }

    pub fn descriptor(
        &self,
        kind: &DexterityLaunchAdapterKind,
    ) -> ModelLaneResult<&DexterityLaunchAdapterDescriptor> {
        if kind.is_bypass() {
            return Err(ModelLaneError::InvalidInput(format!(
                "Dexterity rejects {} launch bypass; launch authority must be Rust SwarmCoordinator, ModelRuntime, CloudLane, CLI bridge, operator, subagent, or validator runner",
                kind.as_str()
            )));
        }
        self.descriptors.get(kind).ok_or_else(|| {
            ModelLaneError::InvalidInput(format!(
                "Dexterity launch adapter {} is not registered",
                kind.as_str()
            ))
        })
    }

    pub fn adapter_kind_for_spawn_request(
        &self,
        request: &SpawnRequest,
    ) -> ModelLaneResult<DexterityLaunchAdapterKind> {
        match request.provider.unwrap_or(ProviderKind::Local) {
            ProviderKind::Local => Ok(DexterityLaunchAdapterKind::LocalModelRuntime),
            ProviderKind::ByokCloud => match request.byok_cloud_provider {
                Some(ByokCloudProvider::OpenAi) => Ok(DexterityLaunchAdapterKind::ByokCloudOpenAi),
                Some(ByokCloudProvider::Anthropic) => {
                    Ok(DexterityLaunchAdapterKind::ByokCloudAnthropic)
                }
                None => Err(ModelLaneError::InvalidInput(
                    "BYOK cloud Dexterity launch requires an explicit byok_cloud_provider".into(),
                )),
            },
            ProviderKind::OfficialCli => Ok(DexterityLaunchAdapterKind::OfficialCliBridge),
            ProviderKind::ExternalCompat => Err(ModelLaneError::InvalidInput(
                "Dexterity rejects external_compat launch bypass; use a registered Rust adapter"
                    .into(),
            )),
        }
    }

    pub fn preflight_spawn_request(
        &self,
        request: &SpawnRequest,
    ) -> ModelLaneResult<&DexterityLaunchAdapterDescriptor> {
        let contract = request.dexterity_launch.as_ref().ok_or_else(|| {
            ModelLaneError::InvalidInput(
                "Dexterity launch preflight requires SpawnRequest::dexterity_launch".into(),
            )
        })?;
        let adapter_kind = self.adapter_kind_for_spawn_request(request)?;
        let descriptor = self.descriptor(&adapter_kind)?;
        if adapter_kind == DexterityLaunchAdapterKind::OfficialCliBridge
            || request.requested_execution_policy_ref.is_some()
        {
            let requested_policy = request
                .requested_execution_policy_ref
                .as_deref()
                .ok_or_else(|| {
                    ModelLaneError::InvalidInput(
                        "Official-CLI Dexterity launch preflight requires requested_execution_policy_ref"
                            .into(),
                    )
                })?;
            let effective_policy = crate::sandbox::resolve_execution_policy_ref(requested_policy)
                .ok_or_else(|| {
                    ModelLaneError::InvalidInput(format!(
                        "Dexterity launch preflight rejected unknown or stale execution-policy reference {requested_policy}"
                    ))
                })?;
            if requested_policy != descriptor.requested_execution_policy_ref
                || effective_policy != descriptor.effective_execution_policy_ref
            {
                return Err(ModelLaneError::InvalidInput(format!(
                    "Dexterity execution-policy mismatch: requested {requested_policy}, resolved {effective_policy}, adapter requires {} -> {}",
                    descriptor.requested_execution_policy_ref,
                    descriptor.effective_execution_policy_ref
                )));
            }
        }
        if contract.capability_token_ids.is_empty() {
            return Err(ModelLaneError::InvalidInput(
                "Dexterity launch preflight requires capability_token_ids".into(),
            ));
        }
        contract.preflight_for_spawn_request(request, descriptor)?;
        require_token(
            "effective_capability_snapshot_ref",
            &contract.effective_capability_snapshot_ref,
        )?;
        if descriptor.requires_projection_plan {
            require_optional_token(
                "projection_plan_ref",
                contract.projection_plan_ref.as_deref(),
            )?;
        }
        if descriptor.requires_consent_receipt {
            require_optional_token(
                "consent_receipt_ref",
                contract.consent_receipt_ref.as_deref(),
            )?;
        }
        Ok(descriptor)
    }

    pub fn normalize(
        &self,
        mut request: DexterityLaunchAdapterRequest,
    ) -> ModelLaneResult<DexterityNormalizedLaunch> {
        let descriptor = self.descriptor(&request.adapter_kind)?.clone();
        for capability in &request.requested_tool_capability_tokens {
            if !descriptor
                .supported_tool_capability_tokens
                .contains(capability)
            {
                return Err(ModelLaneError::InvalidInput(format!(
                    "unsupported tool capability {capability} for Dexterity adapter {}",
                    request.adapter_kind.as_str()
                )));
            }
        }
        if descriptor.requires_projection_plan {
            require_optional_token(
                "projection_plan_ref",
                request.projection_plan_ref.as_deref(),
            )?;
        }
        if descriptor.requires_consent_receipt {
            require_optional_token(
                "consent_receipt_ref",
                request.consent_receipt_ref.as_deref(),
            )?;
        }
        let status = request.status.unwrap_or(ModelLaneStatus::Ready);
        request.heartbeat_at_utc = request
            .heartbeat_at_utc
            .or_else(|| Some(chrono::Utc::now().to_rfc3339()));
        request.cancellation_ref = request
            .cancellation_ref
            .or_else(|| Some(format!("cancel-token://{}", request.lane_id)));
        request.reclaim_policy_ref = request.reclaim_policy_ref.or_else(|| {
            Some(format!(
                "reclaim-policy://dexterity/{}",
                request.adapter_kind.as_str()
            ))
        });
        request.terminal_status_mapping_ref = request.terminal_status_mapping_ref.or_else(|| {
            Some(format!(
                "terminal-status://session-broker/{}",
                descriptor.runtime_binding.as_str()
            ))
        });
        request.capability_negotiation_ref = request.capability_negotiation_ref.or_else(|| {
            Some(format!(
                "capability-negotiation://dexterity/{}",
                request.lane_id
            ))
        });
        request.effective_capability_snapshot_ref =
            request.effective_capability_snapshot_ref.or_else(|| {
                Some(format!(
                    "capability-snapshot://dexterity/{}",
                    request.lane_id
                ))
            });
        if descriptor.requires_process_ownership {
            require_optional_token(
                "process_ownership_ref",
                request.process_ownership_ref.as_deref(),
            )?;
        } else {
            request.no_os_process_reason_ref =
                Some(descriptor.no_os_process_reason_ref.clone().ok_or_else(|| {
                    ModelLaneError::InvalidInput(format!(
                        "adapter {} requires no_os_process_reason_ref",
                        request.adapter_kind.as_str()
                    ))
                })?);
            request.process_ownership_ref = None;
        }
        let mut capability_token_ids = descriptor.required_capability_tokens.clone();
        capability_token_ids.extend(request.extra_capability_token_ids.iter().cloned());
        capability_token_ids.sort();
        capability_token_ids.dedup();
        if capability_token_ids.is_empty() {
            return Err(ModelLaneError::InvalidInput(
                "Dexterity launch requires at least one negotiated capability".into(),
            ));
        }
        let selected_model_id = request
            .selected_model_id
            .clone()
            .or_else(|| request.model_id.clone());
        let mut candidate_model_ids = request.candidate_model_ids.clone();
        if candidate_model_ids.is_empty() {
            if let Some(model_id) = selected_model_id.clone() {
                candidate_model_ids.push(model_id);
            } else {
                candidate_model_ids.push(format!(
                    "lane://{}:{}",
                    request.adapter_kind.as_str(),
                    request.lane_id
                ));
            }
        }
        Ok(DexterityNormalizedLaunch {
            adapter_kind: request.adapter_kind,
            run_id: request.run_id,
            lane_id: request.lane_id,
            trace_id: request.trace_id,
            run_span_id: request.run_span_id,
            lane_span_id: request.lane_span_id,
            coordinator_session_id: request.coordinator_session_id,
            routing_policy: request.routing_policy,
            context_bundle_id: request.context_bundle_id,
            event_ledger_stream_id: request.event_ledger_stream_id,
            artifact_namespace: request.artifact_namespace,
            work_packet_id: request.work_packet_id,
            micro_task_id: request.micro_task_id,
            task_board_id: request.task_board_id,
            owner_session: request.owner_session,
            locus_binding_ref: request.locus_binding_ref,
            role: request.role,
            backend: request.backend.unwrap_or(descriptor.default_backend),
            adapter_id: request.adapter_id.unwrap_or(descriptor.default_adapter_id),
            model_id: request.model_id,
            session_id: request.session_id,
            model_session_id: request.model_session_id,
            capability_token_ids,
            effective_capability_snapshot_ref: request.effective_capability_snapshot_ref,
            capability_negotiation_ref: request.capability_negotiation_ref,
            provider_feature_profile_ref: request
                .provider_feature_profile_ref
                .unwrap_or(descriptor.provider_feature_profile_ref),
            requested_execution_policy_ref: request
                .requested_execution_policy_ref
                .unwrap_or(descriptor.requested_execution_policy_ref),
            effective_execution_policy_ref: request
                .effective_execution_policy_ref
                .unwrap_or(descriptor.effective_execution_policy_ref),
            projection_plan_ref: request.projection_plan_ref,
            consent_receipt_ref: request.consent_receipt_ref,
            tool_gate_decision_refs: request.tool_gate_decision_refs,
            status,
            heartbeat_at_utc: request.heartbeat_at_utc,
            lease_expires_at_utc: request.lease_expires_at_utc,
            reclaim_after_utc: request.reclaim_after_utc,
            restart_generation: request.restart_generation,
            cancellation_ref: request.cancellation_ref,
            reclaim_policy_ref: request.reclaim_policy_ref,
            terminal_status_mapping_ref: request.terminal_status_mapping_ref,
            process_ownership_ref: request.process_ownership_ref,
            no_os_process_reason_ref: request.no_os_process_reason_ref,
            backpressure_ref: request.backpressure_ref,
            loop_counter_ref: request.loop_counter_ref,
            last_runtime_status_ref: request.last_runtime_status_ref,
            last_recovery_event_ref: request.last_recovery_event_ref,
            startup_failure_code: request.startup_failure_code,
            startup_failure_ref: request.startup_failure_ref,
            reason_ref: request.reason_ref,
            run_recovery_hint_ref: request.run_recovery_hint_ref,
            lane_recovery_hint_ref: request.lane_recovery_hint_ref,
            memory_pack_ref: request.memory_pack_ref,
            memory_pack_hash: request.memory_pack_hash,
            determinism_mode: request.determinism_mode,
            budget_summary_ref: request.budget_summary_ref,
            selected_model_id,
            candidate_model_ids,
            procedural_review_status: request.procedural_review_status,
            truncation_warning_ref: request.truncation_warning_ref,
            rejection_reason_refs: request.rejection_reason_refs,
        })
    }
}

fn descriptor(
    adapter_kind: DexterityLaunchAdapterKind,
    kind: ModelLaneKind,
    runtime_binding: RuntimeBinding,
    launch_authority: LaunchAuthority,
    provider_kind: ModelLaneProviderKind,
    default_backend: &str,
    default_adapter_id: &str,
    required_capability_tokens: impl IntoIterator<Item = &'static str>,
    supported_tool_capability_tokens: impl IntoIterator<Item = &'static str>,
    requires_projection_plan: bool,
    requires_consent_receipt: bool,
    requires_process_ownership: bool,
    no_os_process_reason_ref: Option<String>,
) -> DexterityLaunchAdapterDescriptor {
    DexterityLaunchAdapterDescriptor {
        provider_feature_profile_ref: format!(
            "provider-feature-profile://{}",
            provider_kind.as_str()
        ),
        requested_execution_policy_ref: format!(
            "execution-policy://requested/{}",
            runtime_binding.as_str()
        ),
        effective_execution_policy_ref: format!(
            "execution-policy://effective/{}",
            launch_authority.as_str()
        ),
        adapter_kind,
        kind,
        runtime_binding,
        launch_authority,
        provider_kind,
        default_backend: default_backend.to_string(),
        default_adapter_id: default_adapter_id.to_string(),
        required_capability_tokens: required_capability_tokens
            .into_iter()
            .map(str::to_string)
            .collect(),
        supported_tool_capability_tokens: supported_tool_capability_tokens
            .into_iter()
            .map(str::to_string)
            .collect(),
        requires_projection_plan,
        requires_consent_receipt,
        requires_process_ownership,
        no_os_process_reason_ref,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DexterityLaunchAdapterRequest {
    pub adapter_kind: DexterityLaunchAdapterKind,
    pub run_id: String,
    pub lane_id: String,
    pub trace_id: String,
    pub run_span_id: String,
    pub lane_span_id: String,
    pub coordinator_session_id: String,
    pub routing_policy: String,
    pub context_bundle_id: String,
    pub event_ledger_stream_id: String,
    pub artifact_namespace: String,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub task_board_id: Option<String>,
    pub owner_session: String,
    pub locus_binding_ref: String,
    pub role: String,
    pub backend: Option<String>,
    pub adapter_id: Option<String>,
    pub model_id: Option<String>,
    pub session_id: String,
    pub model_session_id: String,
    pub extra_capability_token_ids: Vec<String>,
    pub requested_tool_capability_tokens: Vec<String>,
    pub effective_capability_snapshot_ref: Option<String>,
    pub capability_negotiation_ref: Option<String>,
    pub provider_feature_profile_ref: Option<String>,
    pub requested_execution_policy_ref: Option<String>,
    pub effective_execution_policy_ref: Option<String>,
    pub projection_plan_ref: Option<String>,
    pub consent_receipt_ref: Option<String>,
    pub tool_gate_decision_refs: Vec<String>,
    pub status: Option<ModelLaneStatus>,
    pub heartbeat_at_utc: Option<String>,
    pub lease_expires_at_utc: Option<String>,
    pub reclaim_after_utc: Option<String>,
    pub restart_generation: i64,
    pub cancellation_ref: Option<String>,
    pub reclaim_policy_ref: Option<String>,
    pub terminal_status_mapping_ref: Option<String>,
    pub process_ownership_ref: Option<String>,
    pub no_os_process_reason_ref: Option<String>,
    pub backpressure_ref: Option<String>,
    pub loop_counter_ref: Option<String>,
    pub last_runtime_status_ref: Option<String>,
    pub last_recovery_event_ref: Option<String>,
    pub startup_failure_code: Option<String>,
    pub startup_failure_ref: Option<String>,
    pub reason_ref: Option<String>,
    pub run_recovery_hint_ref: Option<String>,
    pub lane_recovery_hint_ref: Option<String>,
    pub memory_pack_ref: String,
    pub memory_pack_hash: String,
    pub determinism_mode: String,
    pub budget_summary_ref: String,
    pub selected_model_id: Option<String>,
    pub candidate_model_ids: Vec<String>,
    pub procedural_review_status: String,
    pub truncation_warning_ref: Option<String>,
    pub rejection_reason_refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DexterityNormalizedLaunch {
    pub adapter_kind: DexterityLaunchAdapterKind,
    pub run_id: String,
    pub lane_id: String,
    pub trace_id: String,
    pub run_span_id: String,
    pub lane_span_id: String,
    pub coordinator_session_id: String,
    pub routing_policy: String,
    pub context_bundle_id: String,
    pub event_ledger_stream_id: String,
    pub artifact_namespace: String,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub task_board_id: Option<String>,
    pub owner_session: String,
    pub locus_binding_ref: String,
    pub role: String,
    pub backend: String,
    pub adapter_id: String,
    pub model_id: Option<String>,
    pub session_id: String,
    pub model_session_id: String,
    pub capability_token_ids: Vec<String>,
    pub effective_capability_snapshot_ref: Option<String>,
    pub capability_negotiation_ref: Option<String>,
    pub provider_feature_profile_ref: String,
    pub requested_execution_policy_ref: String,
    pub effective_execution_policy_ref: String,
    pub projection_plan_ref: Option<String>,
    pub consent_receipt_ref: Option<String>,
    pub tool_gate_decision_refs: Vec<String>,
    pub status: ModelLaneStatus,
    pub heartbeat_at_utc: Option<String>,
    pub lease_expires_at_utc: Option<String>,
    pub reclaim_after_utc: Option<String>,
    pub restart_generation: i64,
    pub cancellation_ref: Option<String>,
    pub reclaim_policy_ref: Option<String>,
    pub terminal_status_mapping_ref: Option<String>,
    pub process_ownership_ref: Option<String>,
    pub no_os_process_reason_ref: Option<String>,
    pub backpressure_ref: Option<String>,
    pub loop_counter_ref: Option<String>,
    pub last_runtime_status_ref: Option<String>,
    pub last_recovery_event_ref: Option<String>,
    pub startup_failure_code: Option<String>,
    pub startup_failure_ref: Option<String>,
    pub reason_ref: Option<String>,
    pub run_recovery_hint_ref: Option<String>,
    pub lane_recovery_hint_ref: Option<String>,
    pub memory_pack_ref: String,
    pub memory_pack_hash: String,
    pub determinism_mode: String,
    pub budget_summary_ref: String,
    pub selected_model_id: Option<String>,
    pub candidate_model_ids: Vec<String>,
    pub procedural_review_status: String,
    pub truncation_warning_ref: Option<String>,
    pub rejection_reason_refs: Vec<String>,
}

impl DexterityNormalizedLaunch {
    pub fn to_records(self) -> ModelLaneResult<(NewModelLaneRun, NewModelLane)> {
        let descriptor = DexterityLaunchAdapterRegistry::standard()
            .descriptor(&self.adapter_kind)?
            .clone();
        let locus = self.locus()?;
        let run = NewModelLaneRun {
            engine_profile: None,
            run_id: self.run_id.clone(),
            trace_id: self.trace_id.clone(),
            run_span_id: self.run_span_id.clone(),
            coordinator_session_id: self.coordinator_session_id.clone(),
            routing_policy: self.routing_policy.clone(),
            context_bundle_id: self.context_bundle_id.clone(),
            lane_ids: vec![self.lane_id.clone()],
            event_ledger_stream_id: self.event_ledger_stream_id.clone(),
            artifact_namespace: self.artifact_namespace.clone(),
            projection_plan_ref: self.projection_plan_ref.clone(),
            consent_receipt_ref: self.consent_receipt_ref.clone(),
            work_packet_id: self.work_packet_id.clone(),
            micro_task_id: self.micro_task_id.clone(),
            task_board_id: self.task_board_id.clone(),
            owner_session: self.owner_session.clone(),
            idempotency_key: format!("dexterity-normalized-launch-run:{}", self.run_id),
            replay_order_key: format!("{}:00000000:run", self.run_id),
            replay_after_event_ledger_seq: None,
            recovery_state: recovery_for_status(&self.status),
            failstate_code: self.startup_failure_code.clone(),
            reason_ref: self.reason_ref.clone(),
            recovery_hint_ref: self.run_recovery_hint_ref.clone(),
            locus_binding: Some(locus.clone()),
            memory_pack_ref: self.memory_pack_ref.clone(),
            memory_pack_hash: self.memory_pack_hash.clone(),
            determinism_mode: self.determinism_mode.clone(),
            budget_summary_ref: self.budget_summary_ref.clone(),
            selected_model_id: self.selected_model_id.clone(),
            candidate_model_ids: self.candidate_model_ids.clone(),
            procedural_review_status: self.procedural_review_status.clone(),
            truncation_warning_ref: self.truncation_warning_ref.clone(),
            rejection_reason_refs: self.rejection_reason_refs.clone(),
        };
        let lane = NewModelLane {
            engine_profile: None,
            lane_id: self.lane_id.clone(),
            run_id: self.run_id,
            trace_id: self.trace_id,
            lane_span_id: self.lane_span_id,
            event_ledger_stream_id: self.event_ledger_stream_id,
            kind: descriptor.kind,
            role: self.role,
            backend: self.backend,
            model_id: self.model_id,
            session_id: self.session_id,
            model_session_id: self.model_session_id,
            adapter_id: self.adapter_id,
            runtime_binding: descriptor.runtime_binding,
            launch_authority: descriptor.launch_authority,
            provider_kind: descriptor.provider_kind,
            capability_token_ids: self.capability_token_ids,
            effective_capability_snapshot_ref: self.effective_capability_snapshot_ref,
            capability_negotiation_ref: self.capability_negotiation_ref,
            provider_feature_profile_ref: Some(self.provider_feature_profile_ref),
            requested_execution_policy_ref: Some(self.requested_execution_policy_ref),
            effective_execution_policy_ref: Some(self.effective_execution_policy_ref),
            projection_plan_ref: self.projection_plan_ref,
            consent_receipt_ref: self.consent_receipt_ref,
            tool_gate_decision_refs: self.tool_gate_decision_refs,
            status: self.status.clone(),
            recovery_state: recovery_for_status(&self.status),
            heartbeat_at_utc: self.heartbeat_at_utc,
            lease_expires_at_utc: self.lease_expires_at_utc,
            reclaim_after_utc: self.reclaim_after_utc,
            restart_generation: self.restart_generation,
            cancellation_ref: self.cancellation_ref,
            reclaim_policy_ref: self.reclaim_policy_ref,
            terminal_status_mapping_ref: self.terminal_status_mapping_ref,
            process_ownership_ref: self.process_ownership_ref,
            no_os_process_reason_ref: self.no_os_process_reason_ref,
            backpressure_ref: self.backpressure_ref,
            loop_counter_ref: self.loop_counter_ref,
            last_runtime_status_ref: self.last_runtime_status_ref,
            last_recovery_event_ref: self.last_recovery_event_ref,
            failstate_code: self.startup_failure_code,
            startup_failure_ref: self.startup_failure_ref,
            reason_ref: self.reason_ref,
            recovery_hint_ref: self.lane_recovery_hint_ref,
            work_packet_id: self.work_packet_id,
            micro_task_id: self.micro_task_id,
            task_board_id: self.task_board_id,
            owner_session: self.owner_session,
            locus_binding: Some(locus),
        };
        Ok((run, lane))
    }

    fn locus(&self) -> ModelLaneResult<ModelLaneLocusBinding> {
        Ok(ModelLaneLocusBinding {
            work_packet_id: require_optional_token(
                "work_packet_id",
                self.work_packet_id.as_deref(),
            )?,
            micro_task_id: require_optional_token("micro_task_id", self.micro_task_id.as_deref())?,
            task_board_id: self.task_board_id.clone(),
            coordinator_session_id: self.coordinator_session_id.clone(),
            session_id: self.session_id.clone(),
            model_session_id: self.model_session_id.clone(),
            owner_session: self.owner_session.clone(),
            locus_binding_ref: self.locus_binding_ref.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneStatus {
    Planned,
    Ready,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
    Reclaimable,
}

impl ModelLaneStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Reclaimable => "reclaimable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneRecoveryState {
    Restartable,
    Reclaimable,
    Terminal,
    Blocked,
}

impl ModelLaneRecoveryState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Restartable => "restartable",
            Self::Reclaimable => "reclaimable",
            Self::Terminal => "terminal",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneRecoveryStatus {
    Observed,
    Checkpointed,
    Recovered,
    Failed,
}

impl ModelLaneRecoveryStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Checkpointed => "checkpointed",
            Self::Recovered => "recovered",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneRecoveryEventKind {
    RunCreated,
    RunCompleted,
    RunFailed,
    LanePlanned,
    LaneStarted,
    LaneStatusChanged,
    LaneCompleted,
    LaneFailed,
    LaneCancelled,
    OrphanDetected,
    MessageRecorded,
    PayloadRefRecorded,
    PayloadRefMissing,
    RecoveryRequested,
    ReplayReconstructed,
    RecoveryFailed,
    CheckpointRestored,
    CrdtUpdateObserved,
    PayloadRefObserved,
    LeaseObserved,
    CloudConsentDenied,
    MtStatusRestored,
}

impl ModelLaneRecoveryEventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::RunCreated => "run_created",
            Self::RunCompleted => "run_completed",
            Self::RunFailed => "run_failed",
            Self::LanePlanned => "lane_planned",
            Self::LaneStarted => "lane_started",
            Self::LaneStatusChanged => "lane_status_changed",
            Self::LaneCompleted => "lane_completed",
            Self::LaneFailed => "lane_failed",
            Self::LaneCancelled => "lane_cancelled",
            Self::OrphanDetected => "orphan_detected",
            Self::MessageRecorded => "message_recorded",
            Self::PayloadRefRecorded => "payload_ref_recorded",
            Self::PayloadRefMissing => "payload_ref_missing",
            Self::RecoveryRequested => "recovery_requested",
            Self::ReplayReconstructed => "replay_reconstructed",
            Self::RecoveryFailed => "recovery_failed",
            Self::CheckpointRestored => "checkpoint_restored",
            Self::CrdtUpdateObserved => "crdt_update_observed",
            Self::PayloadRefObserved => "payload_ref_observed",
            Self::LeaseObserved => "lease_observed",
            Self::CloudConsentDenied => "cloud_consent_denied",
            Self::MtStatusRestored => "mt_status_restored",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneRecoveryFailureKind {
    EventLedgerSequenceGap,
    MissingPayloadAuthority,
    StaleCrdtBase,
    CorruptCheckpoint,
    MissingCheckpoint,
    MissingEventLedgerRow,
    OrphanedSubagent,
    CancelledProcess,
    CrashedProcess,
    NeverStartedLane,
}

impl ModelLaneRecoveryFailureKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EventLedgerSequenceGap => "event_ledger_sequence_gap",
            Self::MissingPayloadAuthority => "missing_payload_authority",
            Self::StaleCrdtBase => "stale_crdt_base",
            Self::CorruptCheckpoint => "corrupt_checkpoint",
            Self::MissingCheckpoint => "missing_checkpoint",
            Self::MissingEventLedgerRow => "missing_event_ledger_row",
            Self::OrphanedSubagent => "orphaned_subagent",
            Self::CancelledProcess => "cancelled_process",
            Self::CrashedProcess => "crashed_process",
            Self::NeverStartedLane => "never_started_lane",
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::EventLedgerSequenceGap => "CX-MM-003",
            Self::MissingPayloadAuthority => "CX-MM-006",
            Self::StaleCrdtBase => "CX-MM-008",
            Self::CorruptCheckpoint => "CX-MM-009",
            Self::MissingCheckpoint => "CX-MM-010",
            Self::MissingEventLedgerRow => "CX-MM-011",
            Self::OrphanedSubagent => "CX-MM-009",
            Self::CancelledProcess => "CX-MM-012",
            Self::CrashedProcess => "CX-MM-013",
            Self::NeverStartedLane => "CX-MM-014",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneLeaseScope {
    Run,
    Lane,
}

impl ModelLaneLeaseScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Lane => "lane",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneLeaseState {
    Active,
    Released,
    Reclaimed,
    Cancelled,
}

impl ModelLaneLeaseState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Released => "released",
            Self::Reclaimed => "reclaimed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneDiagnosticTier {
    FlightRecorder,
    InternalDiagnostics,
    Palmistry,
}

impl ModelLaneDiagnosticTier {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FlightRecorder => "flight_recorder",
            Self::InternalDiagnostics => "internal_diagnostics",
            Self::Palmistry => "palmistry",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneDiagnosticTierState {
    Wired,
    NotApplicableWithReason,
    DeferredWithReason,
    Missing,
}

impl ModelLaneDiagnosticTierState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Wired => "wired",
            Self::NotApplicableWithReason => "not_applicable_with_reason",
            Self::DeferredWithReason => "deferred_with_reason",
            Self::Missing => "missing",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneMtRuntimeStatus {
    Pending,
    Claimed,
    Blocked,
    ProofRunning,
    ReadyForValidation,
    Completed,
}

impl ModelLaneMtRuntimeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Blocked => "blocked",
            Self::ProofRunning => "proof_running",
            Self::ReadyForValidation => "ready_for_validation",
            Self::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneMessageKind {
    Proposal,
    Critique,
    ToolRequest,
    ToolResult,
    Status,
    PromotionRequest,
    Recovery,
}

impl ModelLaneMessageKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Proposal => "proposal",
            Self::Critique => "critique",
            Self::ToolRequest => "tool_request",
            Self::ToolResult => "tool_result",
            Self::Status => "status",
            Self::PromotionRequest => "promotion_request",
            Self::Recovery => "recovery",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneAuthority {
    Advisory,
    PromotionCandidate,
    Promoted,
    OperatorDecision,
    ValidatorVerdict,
}

impl ModelLaneAuthority {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Advisory => "advisory",
            Self::PromotionCandidate => "promotion_candidate",
            Self::Promoted => "promoted",
            Self::OperatorDecision => "operator_decision",
            Self::ValidatorVerdict => "validator_verdict",
        }
    }
}

pub use handshake_model_lane_routing::ModelLaneRoutingPolicy;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLanePromotionState {
    Advisory,
    PromotionRequested,
    PendingPolicy,
    PendingApproval,
    Approved,
    Denied,
    Expired,
    Executing,
    Executed,
    Skipped,
    Unsupported,
}

impl ModelLanePromotionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Advisory => "advisory",
            Self::PromotionRequested => "promotion_requested",
            Self::PendingPolicy => "pending_policy",
            Self::PendingApproval => "pending_approval",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Executing => "executing",
            Self::Executed => "executed",
            Self::Skipped => "skipped",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLanePromotionOutcome {
    Approved,
    Denied,
}

impl ModelLanePromotionOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLanePromotionDenialReason {
    StaleBase,
    StaleStateVector,
    SchemaMismatch,
    AggregateVersionMismatch,
    InputRefMismatch,
    DirectAuthorityMutation,
    MissingPromotionAuthority,
    MissingPromotedArtifactBinding,
}

impl ModelLanePromotionDenialReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::StaleBase => "stale_base",
            Self::StaleStateVector => "stale_state_vector",
            Self::SchemaMismatch => "schema_mismatch",
            Self::AggregateVersionMismatch => "aggregate_version_mismatch",
            Self::InputRefMismatch => "input_ref_mismatch",
            Self::DirectAuthorityMutation => "direct_authority_mutation",
            Self::MissingPromotionAuthority => "missing_promotion_authority",
            Self::MissingPromotedArtifactBinding => "missing_promoted_artifact_binding",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneHandoffSelectionState {
    Selected,
    Rejected,
    Unresolved,
    Superseded,
}

impl ModelLaneHandoffSelectionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::Rejected => "rejected",
            Self::Unresolved => "unresolved",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneHandoffSourceKind {
    Proposal,
    Critique,
    ToolRequest,
    ToolResult,
    Status,
    PromotionRequest,
    Recovery,
}

impl ModelLaneHandoffSourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Proposal => "proposal",
            Self::Critique => "critique",
            Self::ToolRequest => "tool_request",
            Self::ToolResult => "tool_result",
            Self::Status => "status",
            Self::PromotionRequest => "promotion_request",
            Self::Recovery => "recovery",
        }
    }

    fn from_message_kind(kind: &ModelLaneMessageKind) -> Self {
        match kind {
            ModelLaneMessageKind::Proposal => Self::Proposal,
            ModelLaneMessageKind::Critique => Self::Critique,
            ModelLaneMessageKind::ToolRequest => Self::ToolRequest,
            ModelLaneMessageKind::ToolResult => Self::ToolResult,
            ModelLaneMessageKind::Status => Self::Status,
            ModelLaneMessageKind::PromotionRequest => Self::PromotionRequest,
            ModelLaneMessageKind::Recovery => Self::Recovery,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target_kind", content = "target_id", rename_all = "snake_case")]
pub enum ModelLaneTarget {
    Lane(String),
    Broadcast,
    Coordinator,
}

fn model_lane_target_label(target: &ModelLaneTarget) -> String {
    match target {
        ModelLaneTarget::Lane(lane_id) => format!("lane:{lane_id}"),
        ModelLaneTarget::Broadcast => "broadcast".to_owned(),
        ModelLaneTarget::Coordinator => "coordinator".to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneLocusBinding {
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: Option<String>,
    pub coordinator_session_id: String,
    pub session_id: String,
    pub model_session_id: String,
    pub owner_session: String,
    pub locus_binding_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneRoutingMetadata {
    pub target_role: String,
    pub target_session: String,
    pub correlation_id: String,
    pub requires_ack: bool,
    pub ack_for: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DexterityLaunchContract {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_profile_session: Option<crate::storage::EngineProfileSessionDeclarationV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_profile: Option<crate::model_runtime::EngineProfileSnapshotV1>,
    pub run_id: String,
    pub lane_id: String,
    #[serde(default)]
    pub restart_generation: i64,
    pub trace_id: String,
    pub run_span_id: String,
    pub lane_span_id: String,
    pub routing_policy: String,
    pub context_bundle_id: String,
    pub event_ledger_stream_id: String,
    pub artifact_namespace: String,
    pub task_board_id: String,
    pub locus_binding_ref: String,
    pub role: String,
    pub backend: String,
    pub adapter_id: String,
    pub capability_token_ids: Vec<String>,
    pub effective_capability_snapshot_ref: String,
    pub projection_plan_ref: Option<String>,
    pub consent_receipt_ref: Option<String>,
    pub tool_gate_decision_refs: Vec<String>,
    pub memory_pack_ref: String,
    pub memory_pack_hash: String,
    pub determinism_mode: String,
    pub budget_summary_ref: String,
    pub candidate_model_ids: Vec<String>,
    pub procedural_review_status: String,
    pub truncation_warning_ref: Option<String>,
    pub rejection_reason_refs: Vec<String>,
    pub run_recovery_hint_ref: Option<String>,
    pub lane_recovery_hint_ref: Option<String>,
}

impl DexterityLaunchContract {
    pub fn attach_to_spawn_request(
        mut request: SpawnRequest,
        work_packet_id: impl Into<String>,
        micro_task_id: impl Into<String>,
    ) -> ModelLaneResult<SpawnRequest> {
        request = request.with_wp(work_packet_id).with_mt(micro_task_id);
        let contract = Self::from_spawn_request(&request)?;
        Ok(request.with_dexterity_launch(contract))
    }

    pub fn from_spawn_request(request: &SpawnRequest) -> ModelLaneResult<Self> {
        required_request_field("wp_id", request.wp_id.as_deref())?;
        required_request_field("mt_id", request.mt_id.as_deref())?;
        let adapter_kind = dexterity_adapter_kind_for_spawn(request)?;
        let registry = DexterityLaunchAdapterRegistry::standard();
        let descriptor = registry.descriptor(&adapter_kind)?;
        let run_uuid = Uuid::now_v7();
        let lane_uuid = Uuid::now_v7();
        let run_id = format!("dexterity-run-{run_uuid}");
        let lane_id = format!(
            "dexterity-lane-{}-{lane_uuid}",
            descriptor.adapter_kind.as_str()
        );
        let trace_id = format!("trace-dexterity-{run_uuid}");
        let task_board_id = request
            .swarm_id
            .as_deref()
            .map(|swarm| format!("task-board://swarm-runtime/{swarm}"))
            .unwrap_or_else(|| "task-board://swarm-runtime/unassigned".to_string());
        let candidate_model_ids = dexterity_candidate_model_ids(request);
        let projection_plan_ref = descriptor
            .requires_projection_plan
            .then(|| format!("projection-plan://dexterity/{lane_id}"));
        let consent_receipt_ref = descriptor.requires_consent_receipt.then(|| {
            format!(
                "consent://dexterity/{}/{}",
                descriptor.provider_kind.as_str(),
                lane_id
            )
        });
        let memory_pack_ref = format!("memory-pack://dexterity/{run_id}");
        let memory_pack_hash = dexterity_sha256_hex(format!(
            "{}:{}:{}:{}",
            request.instance_id,
            request.parent_session_id,
            descriptor.adapter_kind.as_str(),
            request
                .model_artifact_sha256
                .as_deref()
                .or(request.cloud_model_name.as_deref())
                .unwrap_or("no-model-material")
        ));
        Ok(Self {
            engine_profile: None,
            engine_profile_session: None,
            run_id: run_id.clone(),
            lane_id: lane_id.clone(),
            restart_generation: 0,
            trace_id,
            run_span_id: format!("span-{run_id}-run"),
            lane_span_id: format!("span-{lane_id}-lane"),
            routing_policy: format!("dexterity_{}", descriptor.runtime_binding.as_str()),
            context_bundle_id: format!("context-bundle://dexterity/{}", request.parent_session_id),
            event_ledger_stream_id: format!("event-ledger://dexterity/{run_id}"),
            artifact_namespace: format!("artifact://dexterity/{run_id}"),
            task_board_id,
            locus_binding_ref: format!(
                "locus://dexterity/{}/{}/{}",
                request.wp_id.as_deref().unwrap_or("unknown-wp"),
                request.mt_id.as_deref().unwrap_or("unknown-mt"),
                lane_id
            ),
            role: request.owner_role.clone(),
            backend: descriptor.default_backend.clone(),
            adapter_id: descriptor.default_adapter_id.clone(),
            capability_token_ids: descriptor.required_capability_tokens.clone(),
            effective_capability_snapshot_ref: format!("capability-snapshot://dexterity/{lane_id}"),
            projection_plan_ref,
            consent_receipt_ref,
            tool_gate_decision_refs: vec![format!("toolgate://dexterity/{lane_id}/read-context")],
            memory_pack_ref,
            memory_pack_hash,
            determinism_mode: "deterministic_replay".into(),
            budget_summary_ref: format!("budget://dexterity/{run_id}"),
            candidate_model_ids,
            procedural_review_status: "runtime_preflight".into(),
            truncation_warning_ref: None,
            rejection_reason_refs: vec!["rejection://dexterity/no-bypass-authority".into()],
            run_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#recovery".into()),
            lane_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#recovery".into()),
        })
    }

    fn preflight_for_spawn_request(
        &self,
        request: &SpawnRequest,
        descriptor: &DexterityLaunchAdapterDescriptor,
    ) -> ModelLaneResult<()> {
        if let Some(snapshot) = self.engine_profile.as_ref() {
            snapshot.validate().map_err(|_| ModelLaneError::InvalidInput("invalid engine profile snapshot".into()))?;
            if request.model_artifact_sha256.as_deref() != Some(snapshot.profile.model.content_sha256.as_str()) {
                return Err(ModelLaneError::InvalidInput("engine profile artifact digest mismatch".into()));
            }
        }
        required_request_field("wp_id", request.wp_id.as_deref())?;
        required_request_field("mt_id", request.mt_id.as_deref())?;
        require_token("parent_session_id", &request.parent_session_id)?;
        require_token("owner_role", &request.owner_role)?;
        require_token("run_id", &self.run_id)?;
        require_token("lane_id", &self.lane_id)?;
        require_token("trace_id", &self.trace_id)?;
        require_token("run_span_id", &self.run_span_id)?;
        require_token("lane_span_id", &self.lane_span_id)?;
        require_token("routing_policy", &self.routing_policy)?;
        require_token("context_bundle_id", &self.context_bundle_id)?;
        require_token("event_ledger_stream_id", &self.event_ledger_stream_id)?;
        require_token("artifact_namespace", &self.artifact_namespace)?;
        require_token("task_board_id", &self.task_board_id)?;
        require_token("locus_binding_ref", &self.locus_binding_ref)?;
        require_token("role", &self.role)?;
        require_token("backend", &self.backend)?;
        require_token("adapter_id", &self.adapter_id)?;
        require_token(
            "effective_capability_snapshot_ref",
            &self.effective_capability_snapshot_ref,
        )?;
        require_token("memory_pack_ref", &self.memory_pack_ref)?;
        validate_sha256("memory_pack_hash", &self.memory_pack_hash)?;
        require_token("determinism_mode", &self.determinism_mode)?;
        require_token("budget_summary_ref", &self.budget_summary_ref)?;
        require_token("procedural_review_status", &self.procedural_review_status)?;
        if self.restart_generation < 0 {
            return Err(ModelLaneError::InvalidInput(
                "Dexterity launch preflight requires non-negative restart_generation".into(),
            ));
        }
        if self.capability_token_ids.is_empty() {
            return Err(ModelLaneError::InvalidInput(
                "Dexterity launch preflight requires capability_token_ids".into(),
            ));
        }
        if self.tool_gate_decision_refs.is_empty() {
            return Err(ModelLaneError::InvalidInput(
                "Dexterity launch preflight requires tool_gate_decision_refs".into(),
            ));
        }
        if self.candidate_model_ids.is_empty() {
            return Err(ModelLaneError::InvalidInput(
                "Dexterity launch preflight requires candidate_model_ids".into(),
            ));
        }
        for capability in &self.capability_token_ids {
            require_token("capability_token_ids[]", capability)?;
        }
        for decision_ref in &self.tool_gate_decision_refs {
            require_token("tool_gate_decision_refs[]", decision_ref)?;
        }
        if descriptor.requires_projection_plan {
            require_optional_token("projection_plan_ref", self.projection_plan_ref.as_deref())?;
        }
        if descriptor.requires_consent_receipt {
            require_optional_token("consent_receipt_ref", self.consent_receipt_ref.as_deref())?;
        }
        Ok(())
    }

    fn to_run(
        &self,
        request: &SpawnRequest,
        live: &LiveSession,
    ) -> ModelLaneResult<NewModelLaneRun> {
        let work_packet_id = required_request_field("wp_id", request.wp_id.as_deref())?;
        let micro_task_id = required_request_field("mt_id", request.mt_id.as_deref())?;
        let locus = self.locus(request, live)?;
        Ok(NewModelLaneRun {
            engine_profile: self.engine_profile.clone(),
            run_id: self.run_id.clone(),
            trace_id: self.trace_id.clone(),
            run_span_id: self.run_span_id.clone(),
            coordinator_session_id: request.parent_session_id.clone(),
            routing_policy: self.routing_policy.clone(),
            context_bundle_id: self.context_bundle_id.clone(),
            lane_ids: vec![self.lane_id.clone()],
            event_ledger_stream_id: self.event_ledger_stream_id.clone(),
            artifact_namespace: self.artifact_namespace.clone(),
            projection_plan_ref: self.projection_plan_ref.clone(),
            consent_receipt_ref: self.consent_receipt_ref.clone(),
            work_packet_id: Some(work_packet_id),
            micro_task_id: Some(micro_task_id),
            task_board_id: Some(self.task_board_id.clone()),
            owner_session: request.owner_role.clone(),
            idempotency_key: format!("dexterity-launch-run:{}:{}", self.run_id, self.lane_id),
            replay_order_key: format!("{}:00000000:run", self.run_id),
            replay_after_event_ledger_seq: None,
            recovery_state: ModelLaneRecoveryState::Restartable,
            failstate_code: None,
            reason_ref: None,
            recovery_hint_ref: self.run_recovery_hint_ref.clone(),
            locus_binding: Some(locus),
            memory_pack_ref: self.memory_pack_ref.clone(),
            memory_pack_hash: self.memory_pack_hash.clone(),
            determinism_mode: self.determinism_mode.clone(),
            budget_summary_ref: self.budget_summary_ref.clone(),
            selected_model_id: Some(self.persisted_model_id(request, live)),
            candidate_model_ids: self.candidate_model_ids.clone(),
            procedural_review_status: self.procedural_review_status.clone(),
            truncation_warning_ref: self.truncation_warning_ref.clone(),
            rejection_reason_refs: self.rejection_reason_refs.clone(),
        })
    }

    fn to_failed_run(
        &self,
        request: &SpawnRequest,
        failure_code: &str,
        reason_ref: &str,
    ) -> ModelLaneResult<NewModelLaneRun> {
        let work_packet_id = required_request_field("wp_id", request.wp_id.as_deref())?;
        let micro_task_id = required_request_field("mt_id", request.mt_id.as_deref())?;
        let model_session_id = failed_model_session_id(request);
        let locus = self.failed_locus(request, &model_session_id)?;
        let candidate_model_ids = self.candidate_model_ids(request);
        Ok(NewModelLaneRun {
            engine_profile: self.engine_profile.clone(),
            run_id: self.run_id.clone(),
            trace_id: self.trace_id.clone(),
            run_span_id: self.run_span_id.clone(),
            coordinator_session_id: request.parent_session_id.clone(),
            routing_policy: self.routing_policy.clone(),
            context_bundle_id: self.context_bundle_id.clone(),
            lane_ids: vec![self.lane_id.clone()],
            event_ledger_stream_id: self.event_ledger_stream_id.clone(),
            artifact_namespace: self.artifact_namespace.clone(),
            projection_plan_ref: self.projection_plan_ref.clone(),
            consent_receipt_ref: self.consent_receipt_ref.clone(),
            work_packet_id: Some(work_packet_id),
            micro_task_id: Some(micro_task_id),
            task_board_id: Some(self.task_board_id.clone()),
            owner_session: request.owner_role.clone(),
            idempotency_key: format!(
                "dexterity-launch-failed-run:{}:{}",
                self.run_id, self.lane_id
            ),
            replay_order_key: format!("{}:00000000:failed-run", self.run_id),
            replay_after_event_ledger_seq: None,
            recovery_state: ModelLaneRecoveryState::Reclaimable,
            failstate_code: Some(failure_code.to_string()),
            reason_ref: Some(reason_ref.to_string()),
            recovery_hint_ref: self.run_recovery_hint_ref.clone(),
            locus_binding: Some(locus),
            memory_pack_ref: self.memory_pack_ref.clone(),
            memory_pack_hash: self.memory_pack_hash.clone(),
            determinism_mode: self.determinism_mode.clone(),
            budget_summary_ref: self.budget_summary_ref.clone(),
            selected_model_id: Some(failed_model_id(request)),
            candidate_model_ids,
            procedural_review_status: self.procedural_review_status.clone(),
            truncation_warning_ref: self.truncation_warning_ref.clone(),
            rejection_reason_refs: self.rejection_reason_refs.clone(),
        })
    }

    fn to_lane(&self, request: &SpawnRequest, live: &LiveSession) -> ModelLaneResult<NewModelLane> {
        let work_packet_id = required_request_field("wp_id", request.wp_id.as_deref())?;
        let micro_task_id = required_request_field("mt_id", request.mt_id.as_deref())?;
        let mapped = map_spawn_provider(request)?;
        let heartbeat = chrono::Utc::now();
        let process_ownership_ref =
            format!("process-ledger://{}", live.process_record_id.as_uuid());
        let provider_feature_profile_ref = format!(
            "provider-feature-profile://{}",
            mapped.provider_kind.as_str()
        );
        let requested_execution_policy_ref = format!(
            "execution-policy://requested/{}",
            mapped.runtime_binding.as_str()
        );
        let effective_execution_policy_ref = format!(
            "execution-policy://effective/{}",
            mapped.launch_authority.as_str()
        );
        let terminal_status_mapping_ref = format!(
            "terminal-status://session-broker/{}",
            mapped.runtime_binding.as_str()
        );
        Ok(NewModelLane {
            engine_profile: self.engine_profile.clone(),
            lane_id: self.lane_id.clone(),
            run_id: self.run_id.clone(),
            trace_id: self.trace_id.clone(),
            lane_span_id: self.lane_span_id.clone(),
            event_ledger_stream_id: self.event_ledger_stream_id.clone(),
            kind: mapped.kind,
            role: self.role.clone(),
            backend: self.backend.clone(),
            model_id: Some(self.persisted_model_id(request, live)),
            session_id: runtime_session_id(request),
            model_session_id: dexterity_spawn_model_session_id(request),
            adapter_id: self.adapter_id.clone(),
            runtime_binding: mapped.runtime_binding,
            launch_authority: mapped.launch_authority,
            provider_kind: mapped.provider_kind,
            capability_token_ids: self.capability_token_ids.clone(),
            effective_capability_snapshot_ref: Some(self.effective_capability_snapshot_ref.clone()),
            capability_negotiation_ref: Some(format!(
                "capability-negotiation://{}",
                self.effective_capability_snapshot_ref
            )),
            provider_feature_profile_ref: Some(provider_feature_profile_ref),
            requested_execution_policy_ref: Some(requested_execution_policy_ref),
            effective_execution_policy_ref: Some(effective_execution_policy_ref),
            projection_plan_ref: self.projection_plan_ref.clone(),
            consent_receipt_ref: self.consent_receipt_ref.clone(),
            tool_gate_decision_refs: self.tool_gate_decision_refs.clone(),
            status: ModelLaneStatus::Ready,
            recovery_state: ModelLaneRecoveryState::Restartable,
            heartbeat_at_utc: Some(heartbeat.to_rfc3339()),
            lease_expires_at_utc: Some((heartbeat + chrono::Duration::minutes(5)).to_rfc3339()),
            reclaim_after_utc: Some((heartbeat + chrono::Duration::minutes(6)).to_rfc3339()),
            restart_generation: self.restart_generation,
            cancellation_ref: Some(format!("cancel-token://{}", self.lane_id)),
            reclaim_policy_ref: Some("reclaim-policy://swarm-coordinator-lease".into()),
            terminal_status_mapping_ref: Some(terminal_status_mapping_ref),
            process_ownership_ref: Some(process_ownership_ref.clone()),
            no_os_process_reason_ref: None,
            backpressure_ref: None,
            loop_counter_ref: Some(format!("budget://{}", self.budget_summary_ref)),
            last_runtime_status_ref: Some(process_ownership_ref),
            last_recovery_event_ref: None,
            failstate_code: None,
            startup_failure_ref: None,
            reason_ref: None,
            recovery_hint_ref: self.lane_recovery_hint_ref.clone(),
            work_packet_id: Some(work_packet_id),
            micro_task_id: Some(micro_task_id),
            task_board_id: Some(self.task_board_id.clone()),
            owner_session: request.owner_role.clone(),
            locus_binding: Some(self.locus(request, live)?),
        })
    }

    fn to_failed_lane(
        &self,
        request: &SpawnRequest,
        failure_code: &str,
        startup_failure_ref: &str,
        reason_ref: &str,
    ) -> ModelLaneResult<NewModelLane> {
        let work_packet_id = required_request_field("wp_id", request.wp_id.as_deref())?;
        let micro_task_id = required_request_field("mt_id", request.mt_id.as_deref())?;
        let mapped = map_spawn_provider(request)?;
        let heartbeat = chrono::Utc::now();
        let model_session_id = failed_model_session_id(request);
        let runtime_binding = mapped.runtime_binding.clone();
        let launch_authority = mapped.launch_authority.clone();
        let provider_kind = mapped.provider_kind.clone();
        let terminal_status_mapping_ref = format!(
            "terminal-status://session-broker/{}",
            runtime_binding.as_str()
        );
        let provider_feature_profile_ref =
            format!("provider-feature-profile://{}", provider_kind.as_str());
        let requested_execution_policy_ref =
            format!("execution-policy://requested/{}", runtime_binding.as_str());
        let effective_execution_policy_ref =
            format!("execution-policy://effective/{}", launch_authority.as_str());
        Ok(NewModelLane {
            engine_profile: self.engine_profile.clone(),
            lane_id: self.lane_id.clone(),
            run_id: self.run_id.clone(),
            trace_id: self.trace_id.clone(),
            lane_span_id: self.lane_span_id.clone(),
            event_ledger_stream_id: self.event_ledger_stream_id.clone(),
            kind: mapped.kind,
            role: self.role.clone(),
            backend: self.backend.clone(),
            model_id: Some(failed_model_id(request)),
            session_id: runtime_session_id(request),
            model_session_id: model_session_id.clone(),
            adapter_id: self.adapter_id.clone(),
            runtime_binding,
            launch_authority,
            provider_kind,
            capability_token_ids: self.capability_token_ids.clone(),
            effective_capability_snapshot_ref: Some(self.effective_capability_snapshot_ref.clone()),
            capability_negotiation_ref: Some(format!(
                "capability-negotiation://{}",
                self.effective_capability_snapshot_ref
            )),
            provider_feature_profile_ref: Some(provider_feature_profile_ref),
            requested_execution_policy_ref: Some(requested_execution_policy_ref),
            effective_execution_policy_ref: Some(effective_execution_policy_ref),
            projection_plan_ref: self.projection_plan_ref.clone(),
            consent_receipt_ref: self.consent_receipt_ref.clone(),
            tool_gate_decision_refs: self.tool_gate_decision_refs.clone(),
            status: ModelLaneStatus::Failed,
            recovery_state: ModelLaneRecoveryState::Reclaimable,
            heartbeat_at_utc: Some(heartbeat.to_rfc3339()),
            lease_expires_at_utc: Some((heartbeat + chrono::Duration::minutes(5)).to_rfc3339()),
            reclaim_after_utc: Some((heartbeat + chrono::Duration::minutes(6)).to_rfc3339()),
            restart_generation: self.restart_generation,
            cancellation_ref: Some(format!("cancel-token://{}", self.lane_id)),
            reclaim_policy_ref: Some("reclaim-policy://failed-startup".into()),
            terminal_status_mapping_ref: Some(terminal_status_mapping_ref),
            process_ownership_ref: None,
            no_os_process_reason_ref: Some(format!(
                "no-os-process://factory-create-failed/{}",
                self.lane_id
            )),
            backpressure_ref: None,
            loop_counter_ref: Some(format!("budget://{}", self.budget_summary_ref)),
            last_runtime_status_ref: Some(startup_failure_ref.to_string()),
            last_recovery_event_ref: None,
            failstate_code: Some(failure_code.to_string()),
            startup_failure_ref: Some(startup_failure_ref.to_string()),
            reason_ref: Some(reason_ref.to_string()),
            recovery_hint_ref: self.lane_recovery_hint_ref.clone(),
            work_packet_id: Some(work_packet_id),
            micro_task_id: Some(micro_task_id),
            task_board_id: Some(self.task_board_id.clone()),
            owner_session: request.owner_role.clone(),
            locus_binding: Some(self.failed_locus(request, &model_session_id)?),
        })
    }

    fn locus(
        &self,
        request: &SpawnRequest,
        _live: &LiveSession,
    ) -> ModelLaneResult<ModelLaneLocusBinding> {
        Ok(ModelLaneLocusBinding {
            work_packet_id: required_request_field("wp_id", request.wp_id.as_deref())?,
            micro_task_id: required_request_field("mt_id", request.mt_id.as_deref())?,
            task_board_id: Some(self.task_board_id.clone()),
            coordinator_session_id: request.parent_session_id.clone(),
            session_id: runtime_session_id(request),
            model_session_id: dexterity_spawn_model_session_id(request),
            owner_session: request.owner_role.clone(),
            locus_binding_ref: self.locus_binding_ref.clone(),
        })
    }

    fn failed_locus(
        &self,
        request: &SpawnRequest,
        model_session_id: &str,
    ) -> ModelLaneResult<ModelLaneLocusBinding> {
        Ok(ModelLaneLocusBinding {
            work_packet_id: required_request_field("wp_id", request.wp_id.as_deref())?,
            micro_task_id: required_request_field("mt_id", request.mt_id.as_deref())?,
            task_board_id: Some(self.task_board_id.clone()),
            coordinator_session_id: request.parent_session_id.clone(),
            session_id: runtime_session_id(request),
            model_session_id: model_session_id.to_string(),
            owner_session: request.owner_role.clone(),
            locus_binding_ref: self.locus_binding_ref.clone(),
        })
    }

    fn candidate_model_ids(&self, request: &SpawnRequest) -> Vec<String> {
        if self.candidate_model_ids.is_empty() {
            vec![request.instance_id.model_id.to_string()]
        } else {
            self.candidate_model_ids.clone()
        }
    }

    fn persisted_model_id(&self, request: &SpawnRequest, live: &LiveSession) -> String {
        if let Some(snapshot) = self.engine_profile.as_ref() { return snapshot.profile.model.id.clone(); }
        if request.provider == Some(ProviderKind::ByokCloud) {
            return self
                .candidate_model_ids(request)
                .into_iter()
                .next()
                .unwrap_or_else(|| live.model_id.to_string());
        }
        live.model_id.to_string()
    }
}

/// Pre-runtime ownership of one ordinary operator launch. This is deliberately
/// distinct from NewModelLane: no process has been created or claimed here.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct OperatorChatLaunchAdmissionV1 {
    schema_id: &'static str,
    operation_id: uuid::Uuid,
    run_id: String,
    event_ledger_stream_id: String,
    run: NewModelLaneRun,
    planned_lane_id: String,
    model_session_id: String,
    scope: super::resource_scope::ExactResourceScopeAttribution,
    engine_profile: crate::model_runtime::EngineProfileSnapshotV1,
    session_declaration: crate::storage::EngineProfileSessionDeclarationV1,
    original_request: serde_json::Value,
    original_selection: serde_json::Value,
    original_request_sha256: String,
    original_selection_sha256: String,
    expires_at_utc: String,
}

impl OperatorChatLaunchAdmissionV1 {
    pub(crate) fn from_original(
        request: &SpawnRequest,
        selection: &super::operator_chat::OperatorChatSelection,
        scope: &super::resource_scope::ExactResourceScopeAttribution,
        expires_at_utc: chrono::DateTime<chrono::Utc>,
        operation_id: uuid::Uuid,
    ) -> ModelLaneResult<Self> {
        let denied = |reason: &str| ModelLaneError::AuthorityDenied(reason.to_string());
        if selection.lane_kind != super::operator_chat::OperatorChatLaneKind::Local
            || selection.prompt.trim().is_empty() || selection.working_dir.trim().is_empty()
            || request.owner_role != selection.owner_session
            || request.parent_session_id != selection.parent_session_id
            || request.working_dir.as_deref() != Some(selection.working_dir.as_str())
            || request.worktree_id != selection.worktree_id
            || request.checkout_lease.is_some()
            || expires_at_utc <= chrono::Utc::now()
        { return Err(denied("ordinary launch admission differs from original owner or request")); }
        let contract = request.dexterity_launch.as_ref()
            .ok_or_else(|| denied("ordinary launch admission requires its original contract"))?;
        let snapshot = contract.engine_profile.as_ref()
            .ok_or_else(|| denied("ordinary launch admission requires its immutable engine profile"))?;
        snapshot.validate().map_err(|_| denied("ordinary launch admission profile is invalid"))?;
        let declaration = contract.engine_profile_session.as_ref()
            .ok_or_else(|| denied("ordinary launch session declaration is absent"))?;
        declaration.validate().map_err(|_| denied("ordinary launch session declaration is invalid"))?;
        if selection.engine_profile_session.as_ref() != Some(declaration) {
            return Err(denied("ordinary launch session declaration differs from original"));
        }
        if selection.model_id != snapshot.profile.model.id
            || request.model_artifact_sha256.as_deref() != Some(snapshot.profile.model.content_sha256.as_str())
        { return Err(denied("ordinary launch admission artifact identity differs")); }
        let work_packet_id = required_request_field("wp_id", request.wp_id.as_deref())?;
        let micro_task_id = required_request_field("mt_id", request.mt_id.as_deref())?;
        let model_session_id = dexterity_spawn_model_session_id(request);
        let locus = ModelLaneLocusBinding {
            work_packet_id: work_packet_id.clone(), micro_task_id: micro_task_id.clone(),
            task_board_id: Some(contract.task_board_id.clone()),
            coordinator_session_id: request.parent_session_id.clone(),
            session_id: runtime_session_id(request), model_session_id: model_session_id.clone(),
            owner_session: request.owner_role.clone(), locus_binding_ref: contract.locus_binding_ref.clone(),
        };
        let run = NewModelLaneRun {
            engine_profile: Some(snapshot.clone()),
            run_id: contract.run_id.clone(), trace_id: contract.trace_id.clone(),
            run_span_id: contract.run_span_id.clone(), coordinator_session_id: request.parent_session_id.clone(),
            routing_policy: contract.routing_policy.clone(), context_bundle_id: contract.context_bundle_id.clone(),
            lane_ids: vec![contract.lane_id.clone()], event_ledger_stream_id: contract.event_ledger_stream_id.clone(),
            artifact_namespace: contract.artifact_namespace.clone(), projection_plan_ref: contract.projection_plan_ref.clone(),
            consent_receipt_ref: contract.consent_receipt_ref.clone(), work_packet_id: Some(work_packet_id),
            micro_task_id: Some(micro_task_id), task_board_id: Some(contract.task_board_id.clone()),
            owner_session: request.owner_role.clone(),
            idempotency_key: format!("dexterity-launch-run:{}:{}", contract.run_id, contract.lane_id),
            replay_order_key: format!("{}:00000000:run", contract.run_id), replay_after_event_ledger_seq: None,
            recovery_state: ModelLaneRecoveryState::Restartable, failstate_code: None, reason_ref: None,
            recovery_hint_ref: contract.run_recovery_hint_ref.clone(), locus_binding: Some(locus),
            memory_pack_ref: contract.memory_pack_ref.clone(), memory_pack_hash: contract.memory_pack_hash.clone(),
            determinism_mode: contract.determinism_mode.clone(), budget_summary_ref: contract.budget_summary_ref.clone(),
            selected_model_id: Some(snapshot.profile.model.id.clone()),
            candidate_model_ids: contract.candidate_model_ids.clone(),
            procedural_review_status: contract.procedural_review_status.clone(),
            truncation_warning_ref: contract.truncation_warning_ref.clone(), rejection_reason_refs: contract.rejection_reason_refs.clone(),
        };
        validate_run(&run)?;
        let original_request = serde_json::to_value(request)?;
        let original_selection = serde_json::to_value(selection)?;
        Ok(Self {
            schema_id: "hsk.operator_chat_launch_admission@1", operation_id,
            run_id: run.run_id.clone(), event_ledger_stream_id: run.event_ledger_stream_id.clone(), run,
            planned_lane_id: contract.lane_id.clone(), model_session_id,
            scope: scope.clone(), engine_profile: snapshot.clone(), session_declaration: declaration.clone(),
            // The rule for the admission computes both hashes itself.
            original_request_sha256: crate::storage::surreal::database_json_sha256(&original_request),
            original_selection_sha256: crate::storage::surreal::database_json_sha256(&original_selection),
            original_request, original_selection, expires_at_utc: expires_at_utc.to_rfc3339(),
        })
    }

    pub(crate) fn validate_original(
        &self,
        request: &SpawnRequest,
        selection: &super::operator_chat::OperatorChatSelection,
        scope: &super::resource_scope::ExactResourceScopeAttribution,
    ) -> ModelLaneResult<()> {
        let expiry = parse_utc("admission.expires_at_utc", &self.expires_at_utc)?;
        if Self::from_original(request, selection, scope, expiry, self.operation_id)? != *self {
            return Err(ModelLaneError::AuthorityDenied("ordinary launch admission binding differs".into()));
        }
        Ok(())
    }

    pub(crate) fn run(&self) -> &NewModelLaneRun { &self.run }
    pub(crate) fn lane_id(&self) -> &str { &self.planned_lane_id }
    pub(crate) fn scope(&self) -> &super::resource_scope::ExactResourceScopeAttribution { &self.scope }
    pub(crate) fn profile(&self) -> &crate::model_runtime::EngineProfileSnapshotV1 { &self.engine_profile }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_profile: Option<crate::model_runtime::EngineProfileSnapshotV1>,
    pub run_id: String,
    pub trace_id: String,
    pub run_span_id: String,
    pub coordinator_session_id: String,
    pub routing_policy: String,
    pub context_bundle_id: String,
    pub lane_ids: Vec<String>,
    pub event_ledger_stream_id: String,
    pub artifact_namespace: String,
    pub projection_plan_ref: Option<String>,
    pub consent_receipt_ref: Option<String>,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub task_board_id: Option<String>,
    pub owner_session: String,
    pub idempotency_key: String,
    pub replay_order_key: String,
    pub replay_after_event_ledger_seq: Option<i64>,
    pub recovery_state: ModelLaneRecoveryState,
    pub failstate_code: Option<String>,
    pub reason_ref: Option<String>,
    pub recovery_hint_ref: Option<String>,
    pub locus_binding: Option<ModelLaneLocusBinding>,
    pub memory_pack_ref: String,
    pub memory_pack_hash: String,
    pub determinism_mode: String,
    pub budget_summary_ref: String,
    pub selected_model_id: Option<String>,
    pub candidate_model_ids: Vec<String>,
    pub procedural_review_status: String,
    pub truncation_warning_ref: Option<String>,
    pub rejection_reason_refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneRunRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneRun,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
}

impl Deref for ModelLaneRunRecord {
    type Target = NewModelLaneRun;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLane {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_profile: Option<crate::model_runtime::EngineProfileSnapshotV1>,
    pub lane_id: String,
    pub run_id: String,
    pub trace_id: String,
    pub lane_span_id: String,
    pub event_ledger_stream_id: String,
    pub kind: ModelLaneKind,
    pub role: String,
    pub backend: String,
    pub model_id: Option<String>,
    pub session_id: String,
    pub model_session_id: String,
    pub adapter_id: String,
    pub runtime_binding: RuntimeBinding,
    pub launch_authority: LaunchAuthority,
    pub provider_kind: ModelLaneProviderKind,
    pub capability_token_ids: Vec<String>,
    pub effective_capability_snapshot_ref: Option<String>,
    pub capability_negotiation_ref: Option<String>,
    pub provider_feature_profile_ref: Option<String>,
    pub requested_execution_policy_ref: Option<String>,
    pub effective_execution_policy_ref: Option<String>,
    pub projection_plan_ref: Option<String>,
    pub consent_receipt_ref: Option<String>,
    pub tool_gate_decision_refs: Vec<String>,
    pub status: ModelLaneStatus,
    pub recovery_state: ModelLaneRecoveryState,
    pub heartbeat_at_utc: Option<String>,
    pub lease_expires_at_utc: Option<String>,
    pub reclaim_after_utc: Option<String>,
    pub restart_generation: i64,
    pub cancellation_ref: Option<String>,
    pub reclaim_policy_ref: Option<String>,
    pub terminal_status_mapping_ref: Option<String>,
    pub process_ownership_ref: Option<String>,
    pub no_os_process_reason_ref: Option<String>,
    pub backpressure_ref: Option<String>,
    pub loop_counter_ref: Option<String>,
    pub last_runtime_status_ref: Option<String>,
    pub last_recovery_event_ref: Option<String>,
    pub failstate_code: Option<String>,
    pub startup_failure_ref: Option<String>,
    pub reason_ref: Option<String>,
    pub recovery_hint_ref: Option<String>,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub task_board_id: Option<String>,
    pub owner_session: String,
    pub locus_binding: Option<ModelLaneLocusBinding>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneRecord {
    #[serde(flatten)]
    pub inner: NewModelLane,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
}

impl Deref for ModelLaneRecord {
    type Target = NewModelLane;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneMessage {
    pub message_id: String,
    pub run_id: String,
    pub trace_id: String,
    pub message_span_id: String,
    pub parent_span_id: Option<String>,
    pub linked_span_contexts: Vec<String>,
    pub from_lane_id: String,
    pub to_lane: ModelLaneTarget,
    #[serde(default)]
    pub routing: Option<ModelLaneRoutingMetadata>,
    pub kind: ModelLaneMessageKind,
    pub payload_ref: String,
    pub payload_sha256: String,
    pub event_ledger_stream_id: String,
    pub summary: String,
    pub authority: ModelLaneAuthority,
    #[serde(default)]
    pub promotion_decision_id: Option<String>,
    pub promotion_gate_ref: Option<String>,
    pub promotion_receipt_ref: Option<String>,
    pub validator_verdict_ref: Option<String>,
    pub operator_decision_ref: Option<String>,
    pub promoted_artifact_ref: Option<String>,
    pub promoted_artifact_sha256: Option<String>,
    pub promoted_artifact_version: Option<String>,
    pub tool_gate_decision_refs: Vec<String>,
    pub coordinator_session_id: String,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub task_board_id: Option<String>,
    pub owner_session: String,
    pub locus_binding: Option<ModelLaneLocusBinding>,
    pub idempotency_key: String,
    pub replay_order_key: String,
    pub replay_after_event_ledger_seq: Option<i64>,
    pub proposal_ref: Option<String>,
    pub crdt_update_ref: Option<String>,
    pub crdt_base_snapshot_ref: Option<String>,
    pub crdt_state_vector: Option<String>,
    pub crdt_proposal_ref: Option<String>,
    pub crdt_stale_base_ref: Option<String>,
    pub failstate_code: Option<String>,
    pub reason_ref: Option<String>,
    pub recovery_hint_ref: Option<String>,
    pub created_at_utc: String,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneMessageRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneMessage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crdt_authority_binding: Option<ModelLaneCrdtAuthorityBinding>,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneMessageRecord {
    type Target = NewModelLaneMessage;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewModelLaneCrdtLease {
    pub lease_id: String,
    pub lane_id: String,
    pub document_id: String,
    pub crdt_document_id: String,
    pub actor_id: String,
    pub actor_kind: String,
    pub session_id: String,
    pub correlation_id: String,
    pub ttl_seconds: i64,
    pub kernel_task_run_id: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneCrdtLeaseRecord {
    pub lease_id: String,
    pub lane_id: String,
    pub document_id: Option<String>,
    pub crdt_document_id: Option<String>,
    pub actor_id: String,
    pub actor_kind: String,
    pub session_id: String,
    pub correlation_id: String,
    pub scope_kind: String,
    pub scope_id: String,
    pub claimed_at_utc: DateTime<Utc>,
    pub expires_at_utc: DateTime<Utc>,
    pub renewal_count: i64,
    pub released_at_utc: Option<DateTime<Utc>>,
    pub recorded_event_id: String,
    pub last_transition_event_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelLaneCrdtLeaseClaimOutcome {
    Claimed(ModelLaneCrdtLeaseRecord),
    AlreadyClaimed(ModelLaneCrdtLeaseRecord),
    ScopeHeld(ModelLaneCrdtLeaseRecord),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewModelLaneCrdtUpdate {
    pub schema_id: String,
    pub document_id: String,
    pub crdt_document_id: String,
    pub update_id: String,
    pub update_seq: i64,
    pub update_bytes: Vec<u8>,
    pub actor_id: String,
    pub actor_kind: String,
    pub session_id: String,
    pub trace_id: String,
    pub state_vector_before: String,
    pub state_vector_after: String,
    pub replay_order_key: String,
    pub dependency_update_ids: Vec<String>,
    pub site_id: String,
    pub kernel_task_run_id: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneCrdtUpdateRecord {
    pub update_id: String,
    pub update_seq: i64,
    pub update_sha256: String,
    pub update_bytes_ref: String,
    pub state_vector_before: String,
    pub state_vector_after: String,
    pub replay_order_key: String,
    pub dependency_update_ids: Vec<String>,
    pub replay_schema_version: String,
    pub event_ledger_event_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelLaneCrdtUpdateAppendOutcome {
    Stored(ModelLaneCrdtUpdateRecord),
    AlreadyStored(ModelLaneCrdtUpdateRecord),
    ContentMismatch {
        update_id: String,
    },
    StaleHead {
        head_update_seq: i64,
        head_state_vector: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewModelLaneCrdtSnapshot {
    pub schema_id: String,
    pub snapshot_id: String,
    pub document_id: String,
    pub crdt_document_id: String,
    pub covered_update_seq: i64,
    pub state_vector: String,
    pub snapshot_bytes: Vec<u8>,
    pub actor_id: String,
    pub actor_kind: String,
    pub promotion_evidence_update_ids: Vec<String>,
    pub session_id: String,
    pub kernel_task_run_id: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneCrdtSnapshotRecord {
    pub snapshot_id: String,
    pub covered_update_seq: i64,
    pub state_vector: String,
    pub snapshot_sha256: String,
    pub snapshot_bytes_ref: String,
    pub event_ledger_event_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneCrdtProposal {
    pub proposal_id: String,
    pub document_id: String,
    pub crdt_document_id: String,
    pub base_update_seq: i64,
    pub base_state_vector: String,
    pub proposed_diff: Value,
    pub source_span_citations: Vec<String>,
    pub actor_id: String,
    pub actor_kind: String,
    pub session_id: String,
    pub correlation_id: String,
    pub lease_id: String,
    pub kernel_task_run_id: String,
    pub idempotency_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneCrdtProposalDecision {
    Approved,
    Rejected,
    Promoted,
}

impl ModelLaneCrdtProposalDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Promoted => "promoted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneCrdtProposalRecord {
    pub proposal_id: String,
    pub document_id: String,
    pub crdt_document_id: String,
    pub base_update_seq: i64,
    pub base_state_vector: String,
    pub proposed_diff: Value,
    pub diff_sha256: String,
    pub actor_id: String,
    pub actor_kind: String,
    pub session_id: String,
    pub correlation_id: String,
    pub lease_id: Option<String>,
    pub review_state: String,
    pub decided_by: Option<String>,
    pub applied_update_id: Option<String>,
    /// Approved-diff integrity hash. The cited Yjs row owns its independent
    /// `update_sha256`; these two hash domains are intentionally never equated.
    pub applied_update_sha256: Option<String>,
    pub applied_event_id: Option<String>,
    pub promotion_requested_event_id: Option<String>,
    pub promotion_accepted_event_id: Option<String>,
    pub recorded_event_id: String,
    pub last_transition_event_id: String,
}

fn validated_crdt_actor(actor_id: &str, actor_kind: &str) -> ModelLaneResult<KernelActor> {
    let actor = KnowledgeActorIdV1::parse(actor_id).map_err(|error| {
        ModelLaneError::InvalidInput(format!("CRDT actor_id is invalid: {error}"))
    })?;
    if actor.kind().as_str() != actor_kind {
        return Err(ModelLaneError::InvalidInput(
            "CRDT actor_kind does not match canonical actor_id".into(),
        ));
    }
    Ok(actor.to_kernel_actor())
}

#[allow(clippy::too_many_arguments)]
fn new_surreal_crdt_event(
    scope: &SurrealModelLaneScope,
    kernel_task_run_id: &str,
    session_run_id: &str,
    aggregate_type: &str,
    aggregate_id: &str,
    idempotency_key: &str,
    event_type: KernelEventType,
    actor: KernelActor,
    correlation_id: Option<String>,
    payload: Value,
) -> ModelLaneResult<SurrealModelLaneCrdtEventWrite> {
    let event_id = scoped_crdt_event_id(scope, idempotency_key, event_type.as_str());
    let mut builder =
        NewKernelEvent::builder(kernel_task_run_id, session_run_id, event_type, actor)
            .aggregate(aggregate_type, aggregate_id)
            .idempotency_key(idempotency_key)
            .source_component("model_lane_crdt")
            .payload(payload);
    if let Some(correlation_id) = correlation_id {
        builder = builder.correlation_id(correlation_id);
    }
    let event = builder
        .build()
        .map_err(|error| ModelLaneError::InvalidInput(error.to_string()))?;
    Ok(SurrealModelLaneCrdtEventWrite {
        event_id,
        event_version: event.event_version,
        kernel_task_run_id: event.kernel_task_run_id,
        session_run_id: event.session_run_id,
        aggregate_type: event.aggregate_type,
        aggregate_id: event.aggregate_id,
        idempotency_key: event.idempotency_key,
        event_type: event.event_type.as_str().to_owned(),
        actor_kind: event.actor.actor_kind().to_owned(),
        actor_id: event.actor.actor_id().to_owned(),
        causation_id: event.causation_id,
        correlation_id: event.correlation_id,
        payload_hash: event.payload_hash,
        source_component: event.source_component,
        payload: event.payload,
    })
}

#[allow(clippy::too_many_arguments)]
fn new_surreal_crdt_promotion_event(
    scope: &SurrealModelLaneScope,
    kernel_task_run_id: &str,
    session_run_id: &str,
    proposal_id: &str,
    idempotency_key: &str,
    event_type: KernelEventType,
    actor_id: &str,
    correlation_id: &str,
    causation_id: Option<String>,
    payload: Value,
) -> ModelLaneResult<SurrealModelLaneCrdtEventWrite> {
    let event_id = scoped_crdt_event_id(scope, idempotency_key, event_type.as_str());
    let mut builder = NewKernelEvent::builder(
        kernel_task_run_id,
        session_run_id,
        event_type,
        KernelActor::Operator(actor_id.to_owned()),
    )
    .aggregate("knowledge_ai_edit_promotion", proposal_id)
    .idempotency_key(idempotency_key)
    .source_component("knowledge_crdt_ai_edit_proposal")
    .correlation_id(correlation_id)
    .payload(payload);
    if let Some(causation_id) = causation_id {
        builder = builder.causation_id(causation_id);
    }
    let event = builder
        .build()
        .map_err(|error| ModelLaneError::InvalidInput(error.to_string()))?;
    Ok(SurrealModelLaneCrdtEventWrite {
        event_id,
        event_version: event.event_version,
        kernel_task_run_id: event.kernel_task_run_id,
        session_run_id: event.session_run_id,
        aggregate_type: event.aggregate_type,
        aggregate_id: event.aggregate_id,
        idempotency_key: event.idempotency_key,
        event_type: event.event_type.as_str().to_owned(),
        actor_kind: event.actor.actor_kind().to_owned(),
        actor_id: event.actor.actor_id().to_owned(),
        causation_id: event.causation_id,
        correlation_id: event.correlation_id,
        payload_hash: event.payload_hash,
        source_component: event.source_component,
        payload: event.payload,
    })
}

fn scoped_crdt_event_id(
    scope: &SurrealModelLaneScope,
    idempotency_key: &str,
    event_type: &str,
) -> String {
    let digest = dexterity_sha256_hex(
        format!(
            "crdt-event\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            scope.owner_account_id,
            scope.actor_principal_id,
            scope.authenticated_session_id,
            scope.access_space_id,
            scope.workspace_id,
            event_type,
            idempotency_key,
        )
        .as_bytes(),
    );
    format!("crdt_evt_{digest}")
}

fn scoped_crdt_ref(kind: &str, identity: &str, scope: &SurrealModelLaneScope) -> String {
    let digest = dexterity_sha256_hex(
        format!(
            "crdt-ref\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            scope.owner_account_id,
            scope.actor_principal_id,
            scope.authenticated_session_id,
            scope.access_space_id,
            scope.workspace_id,
            kind,
            identity,
        )
        .as_bytes(),
    );
    format!("surreal://{kind}/{digest}")
}

fn crdt_lease_record(row: SurrealModelLaneCrdtLeaseHistory) -> ModelLaneCrdtLeaseRecord {
    ModelLaneCrdtLeaseRecord {
        lease_id: row.lease_id,
        lane_id: row.lane_id,
        document_id: row.document_id,
        crdt_document_id: row.crdt_document_id,
        actor_id: row.actor_id,
        actor_kind: row.actor_kind,
        session_id: row.session_id,
        correlation_id: row.correlation_id,
        scope_kind: row.scope_kind,
        scope_id: row.scope_id,
        claimed_at_utc: row.claimed_at_utc,
        expires_at_utc: row.expires_at_utc,
        renewal_count: row.renewal_count,
        released_at_utc: row.released_at_utc,
        recorded_event_id: row.recorded_event_id,
        last_transition_event_id: row.last_transition_event_id,
    }
}

fn crdt_update_record(row: SurrealModelLaneCrdtUpdate) -> ModelLaneCrdtUpdateRecord {
    ModelLaneCrdtUpdateRecord {
        update_id: row.update_id,
        update_seq: row.update_seq,
        update_sha256: row.update_sha256,
        update_bytes_ref: row.update_bytes_ref,
        state_vector_before: row.state_vector_before,
        state_vector_after: row.state_vector_after,
        replay_order_key: row.replay_order_key,
        dependency_update_ids: row.dependency_update_ids,
        replay_schema_version: row.replay_schema_version,
        event_ledger_event_id: row.event_ledger_event_id,
    }
}

fn crdt_update_append_outcome(
    outcome: SurrealCrdtUpdateAppendOutcome,
) -> ModelLaneCrdtUpdateAppendOutcome {
    match outcome {
        SurrealCrdtUpdateAppendOutcome::Stored(row) => {
            ModelLaneCrdtUpdateAppendOutcome::Stored(crdt_update_record(row))
        }
        SurrealCrdtUpdateAppendOutcome::AlreadyStored(row) => {
            ModelLaneCrdtUpdateAppendOutcome::AlreadyStored(crdt_update_record(row))
        }
        SurrealCrdtUpdateAppendOutcome::ContentMismatch { update_id } => {
            ModelLaneCrdtUpdateAppendOutcome::ContentMismatch { update_id }
        }
        SurrealCrdtUpdateAppendOutcome::StaleHead {
            head_update_seq,
            head_state_vector,
        } => ModelLaneCrdtUpdateAppendOutcome::StaleHead {
            head_update_seq,
            head_state_vector,
        },
    }
}

fn crdt_snapshot_record(row: SurrealModelLaneCrdtSnapshot) -> ModelLaneCrdtSnapshotRecord {
    ModelLaneCrdtSnapshotRecord {
        snapshot_id: row.snapshot_id,
        covered_update_seq: row.covered_update_seq,
        state_vector: row.state_vector,
        snapshot_sha256: row.snapshot_sha256,
        snapshot_bytes_ref: row.snapshot_bytes_ref,
        event_ledger_event_id: row.event_ledger_event_id,
    }
}

fn crdt_proposal_record(row: SurrealModelLaneCrdtProposalRecord) -> ModelLaneCrdtProposalRecord {
    ModelLaneCrdtProposalRecord {
        proposal_id: row.proposal_id,
        document_id: row.document_id,
        crdt_document_id: row.crdt_document_id,
        base_update_seq: row.base_update_seq,
        base_state_vector: row.base_state_vector,
        proposed_diff: row.proposed_diff,
        diff_sha256: row.diff_sha256,
        actor_id: row.actor_id,
        actor_kind: row.actor_kind,
        session_id: row.session_id,
        correlation_id: row.correlation_id,
        lease_id: row.lease_id,
        review_state: row.review_state,
        decided_by: row.decided_by,
        applied_update_id: row.applied_update_id,
        applied_update_sha256: row.applied_update_sha256,
        applied_event_id: row.applied_event_id,
        promotion_requested_event_id: row.promotion_requested_event_id,
        promotion_accepted_event_id: row.promotion_accepted_event_id,
        recorded_event_id: row.recorded_event_id,
        last_transition_event_id: row.last_transition_event_id,
    }
}

fn validate_new_crdt_lease(input: &NewModelLaneCrdtLease) -> ModelLaneResult<()> {
    for (field, value) in [
        ("lease_id", input.lease_id.as_str()),
        ("lane_id", input.lane_id.as_str()),
        ("document_id", input.document_id.as_str()),
        ("crdt_document_id", input.crdt_document_id.as_str()),
        ("actor_id", input.actor_id.as_str()),
        ("actor_kind", input.actor_kind.as_str()),
        ("session_id", input.session_id.as_str()),
        ("correlation_id", input.correlation_id.as_str()),
        ("kernel_task_run_id", input.kernel_task_run_id.as_str()),
        ("idempotency_key", input.idempotency_key.as_str()),
    ] {
        require_token(field, value)?;
    }
    if input.ttl_seconds <= 0 {
        return Err(ModelLaneError::InvalidInput(
            "CRDT lease ttl_seconds must be positive".into(),
        ));
    }
    Ok(())
}

fn validate_new_crdt_update(
    input: &NewModelLaneCrdtUpdate,
    scope: &SurrealModelLaneScope,
) -> ModelLaneResult<()> {
    for (field, value) in [
        ("schema_id", input.schema_id.as_str()),
        ("document_id", input.document_id.as_str()),
        ("crdt_document_id", input.crdt_document_id.as_str()),
        ("update_id", input.update_id.as_str()),
        ("actor_id", input.actor_id.as_str()),
        ("actor_kind", input.actor_kind.as_str()),
        ("session_id", input.session_id.as_str()),
        ("trace_id", input.trace_id.as_str()),
        ("state_vector_before", input.state_vector_before.as_str()),
        ("state_vector_after", input.state_vector_after.as_str()),
        ("replay_order_key", input.replay_order_key.as_str()),
        ("site_id", input.site_id.as_str()),
        ("kernel_task_run_id", input.kernel_task_run_id.as_str()),
        ("idempotency_key", input.idempotency_key.as_str()),
    ] {
        require_token(field, value)?;
    }
    if input.schema_id != CRDT_UPDATE_RECORD_SCHEMA_ID
        || input.update_seq <= 0
        || !input.state_vector_before.starts_with("hsk-sv1:")
        || !input.state_vector_after.starts_with("hsk-sv1:")
        || input.state_vector_before == input.state_vector_after
    {
        return Err(ModelLaneError::InvalidInput(
            "CRDT update schema, sequence, or state-vector transition is invalid".into(),
        ));
    }
    Update::decode_v1(&input.update_bytes).map_err(|error| {
        ModelLaneError::InvalidInput(format!("CRDT update is not Yjs v1: {error}"))
    })?;
    let actor = KnowledgeActorIdV1::parse(&input.actor_id).map_err(|error| {
        ModelLaneError::InvalidInput(format!("CRDT actor_id is invalid: {error}"))
    })?;
    let site = derive_knowledge_site_id(&scope.workspace_id, &input.crdt_document_id, &actor);
    if site.site_id != input.site_id {
        return Err(ModelLaneError::InvalidInput(
            "CRDT update site_id is not server-derived".into(),
        ));
    }
    Ok(())
}

fn validate_new_crdt_snapshot(input: &NewModelLaneCrdtSnapshot) -> ModelLaneResult<()> {
    for (field, value) in [
        ("schema_id", input.schema_id.as_str()),
        ("snapshot_id", input.snapshot_id.as_str()),
        ("document_id", input.document_id.as_str()),
        ("crdt_document_id", input.crdt_document_id.as_str()),
        ("state_vector", input.state_vector.as_str()),
        ("actor_id", input.actor_id.as_str()),
        ("actor_kind", input.actor_kind.as_str()),
        ("session_id", input.session_id.as_str()),
        ("kernel_task_run_id", input.kernel_task_run_id.as_str()),
        ("idempotency_key", input.idempotency_key.as_str()),
    ] {
        require_token(field, value)?;
    }
    if input.schema_id != CRDT_SNAPSHOT_RECORD_SCHEMA_ID
        || input.covered_update_seq < 0
        || !input.state_vector.starts_with("hsk-sv1:")
    {
        return Err(ModelLaneError::InvalidInput(
            "CRDT snapshot schema, sequence, or state vector is invalid".into(),
        ));
    }
    Update::decode_v1(&input.snapshot_bytes).map_err(|error| {
        ModelLaneError::InvalidInput(format!("CRDT snapshot is not Yjs v1: {error}"))
    })?;
    Ok(())
}

fn validate_new_crdt_proposal(input: &NewModelLaneCrdtProposal) -> ModelLaneResult<()> {
    for (field, value) in [
        ("proposal_id", input.proposal_id.as_str()),
        ("document_id", input.document_id.as_str()),
        ("crdt_document_id", input.crdt_document_id.as_str()),
        ("base_state_vector", input.base_state_vector.as_str()),
        ("actor_id", input.actor_id.as_str()),
        ("actor_kind", input.actor_kind.as_str()),
        ("session_id", input.session_id.as_str()),
        ("correlation_id", input.correlation_id.as_str()),
        ("lease_id", input.lease_id.as_str()),
        ("kernel_task_run_id", input.kernel_task_run_id.as_str()),
        ("idempotency_key", input.idempotency_key.as_str()),
    ] {
        require_token(field, value)?;
    }
    if input.base_update_seq < 0
        || !input.base_state_vector.starts_with("hsk-sv1:")
        || !input.proposed_diff.is_object()
        || input.source_span_citations.is_empty()
        || input
            .source_span_citations
            .iter()
            .any(|citation| citation.trim().is_empty())
    {
        return Err(ModelLaneError::InvalidInput(
            "CRDT proposal content or source citations are invalid".into(),
        ));
    }
    Ok(())
}

/// Server-derived, durable ownership and replay binding for a CRDT-bearing
/// ModelLane message. The binding is persisted in both the message projection
/// and its EventLedger payload; callers cannot supply or override it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneCrdtAuthorityBinding {
    pub run_id: String,
    pub lane_id: String,
    pub lane_session_id: String,
    pub model_session_id: String,
    pub lane_trace_id: String,
    pub crdt_session_id: String,
    pub crdt_trace_id: String,
    pub workspace_id: String,
    pub document_id: String,
    pub crdt_document_id: String,
    pub actor_id: String,
    pub actor_kind: String,
    pub lease_id: String,
    pub lease_correlation_id: String,
    pub lease_scope_kind: String,
    pub lease_scope_id: String,
    pub lease_claimed_at_utc: DateTime<Utc>,
    pub lease_expires_at_utc: DateTime<Utc>,
    pub lease_admitted_at_utc: DateTime<Utc>,
    pub crdt_site_id: String,
    pub update_id: String,
    pub update_seq: i64,
    pub update_bytes_ref: String,
    pub base_snapshot_ref: String,
    pub state_vector: String,
    /// Canonical Yjs v1 state-vector bytes derived from the locked snapshot
    /// and update bytes. This is distinct from `state_vector`, which is the
    /// kernel's site-indexed receipt clock.
    #[serde(default)]
    pub yjs_state_vector_b64: String,
    pub materialized_projection_hash: String,
    pub update_event_ledger_event_id: String,
    pub crdt_proposal_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecoveryCheckpointCloudEnvelope {
    #[serde(default)]
    cloud_consent_denial_membership: Option<RecoveryCheckpointCloudMembership>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryCheckpointCloudMembership {
    schema_version: u32,
    observation: String,
    checkpoint_id: String,
    run_id: String,
    event_ledger_stream_id: String,
    last_event_ledger_seq: i64,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
    receipts: Vec<RecoveryCheckpointCloudReceipt>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryCheckpointCloudReceipt {
    event_id: String,
    event_seq: i64,
    payload_hash: String,
    run_id: String,
    lane_id: String,
    event_ledger_stream_id: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneRecoveryCheckpoint {
    pub checkpoint_id: String,
    pub run_id: String,
    pub lane_id: Option<String>,
    pub session_id: String,
    pub model_session_id: String,
    pub lane_status: ModelLaneStatus,
    pub checkpoint_status: ModelLaneRecoveryStatus,
    pub last_event_ledger_seq: i64,
    pub last_message_id: Option<String>,
    pub open_payload_refs: Vec<String>,
    pub lease_id: Option<String>,
    pub idempotency_scope: String,
    pub recovery_state: ModelLaneRecoveryState,
    pub recovery_event_ref: Option<String>,
    pub event_ledger_stream_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub created_at_utc: String,
    pub recovery_hint_ref: Option<String>,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneRecoveryCheckpointRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneRecoveryCheckpoint,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneRecoveryCheckpointRecord {
    type Target = NewModelLaneRecoveryCheckpoint;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneRecoveryEvent {
    pub recovery_event_id: String,
    pub run_id: String,
    pub lane_id: Option<String>,
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub linked_span_contexts: Vec<String>,
    pub session_id: Option<String>,
    pub model_session_id: Option<String>,
    pub event_kind: ModelLaneRecoveryEventKind,
    pub recovery_status: ModelLaneRecoveryStatus,
    pub replay_order_seq: i64,
    pub source_event_ledger_seq: Option<i64>,
    pub payload_refs: Vec<String>,
    pub artifact_refs: Vec<String>,
    pub crdt_base_snapshot_ref: Option<String>,
    pub crdt_state_vector: Option<String>,
    pub crdt_stale_base_ref: Option<String>,
    pub lease_id: Option<String>,
    pub failure_kind: Option<ModelLaneRecoveryFailureKind>,
    pub error_code: Option<String>,
    pub replay_hint: String,
    pub event_ledger_stream_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub recovery_hint_ref: Option<String>,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneRecoveryEventRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneRecoveryEvent,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneRecoveryEventRecord {
    type Target = NewModelLaneRecoveryEvent;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneLease {
    pub lease_id: String,
    pub run_id: String,
    pub lane_id: Option<String>,
    pub scope: ModelLaneLeaseScope,
    pub scope_ref: String,
    pub holder_actor_id: String,
    pub holder_session_id: String,
    pub lease_expires_at_utc: String,
    pub takeover_policy_ref: String,
    pub state: ModelLaneLeaseState,
    pub event_ledger_stream_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub recovery_hint_ref: Option<String>,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneLeaseRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneLease,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneLeaseRecord {
    type Target = NewModelLaneLease;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneDiagnosticTierStatus {
    pub diagnostic_status_id: String,
    pub behavior_id: String,
    pub run_id: String,
    pub tier: ModelLaneDiagnosticTier,
    pub state: ModelLaneDiagnosticTierState,
    pub reason: String,
    pub evidence_ref: String,
    pub follow_up_ref: Option<String>,
    pub event_ledger_stream_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneDiagnosticTierStatusRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneDiagnosticTierStatus,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneDiagnosticTierStatusRecord {
    type Target = NewModelLaneDiagnosticTierStatus;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneDiagnosticTierPosture {
    pub run_id: String,
    pub behavior_id: String,
    pub tiers: Vec<ModelLaneDiagnosticTierStatusRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneMtRuntimeStatus {
    pub mt_status_id: String,
    pub run_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub status: ModelLaneMtRuntimeStatus,
    pub claimed_by_ref: Option<String>,
    pub blocker_ref: Option<String>,
    pub missing_resource_ref: Option<String>,
    pub proof_status_ref: Option<String>,
    pub hbr_status_ref: Option<String>,
    pub last_recovery_event_ref: Option<String>,
    pub last_runtime_status_ref: Option<String>,
    pub event_ledger_stream_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneMtRuntimeStatusRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneMtRuntimeStatus,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneMtRuntimeStatusRecord {
    type Target = NewModelLaneMtRuntimeStatus;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneCloudConsentDenialRecord {
    pub event_id: String,
    pub event_ledger_seq: i64,
    pub run_id: String,
    pub lane_id: String,
    pub reason_code: String,
    pub failure_kind: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneRecoveredRun {
    pub replay: ModelLaneReplay,
    pub checkpoint: ModelLaneRecoveryCheckpointRecord,
    pub recovery_events: Vec<ModelLaneRecoveryEventRecord>,
    pub active_leases: Vec<ModelLaneLeaseRecord>,
    pub reclaimable_lease_ids: Vec<String>,
    pub cloud_consent_denials: Vec<ModelLaneCloudConsentDenialRecord>,
    pub mt_runtime_statuses: Vec<ModelLaneMtRuntimeStatusRecord>,
}

pub const MODEL_LANE_DIAGNOSTICS_PROJECTION_SCHEMA_ID: &str =
    "hsk.model_lane_diagnostics_projection@3";
pub const MODEL_LANE_DIAGNOSTICS_SURFACE_CONTRACT_ID: &str = "native_swarm_lane_diagnostics";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneDiagnosticsProjection {
    pub schema_id: String,
    pub surface_contract_id: String,
    pub run: ModelLaneDiagnosticsRun,
    pub lanes: Vec<ModelLaneDiagnosticsLane>,
    pub messages: Vec<ModelLaneDiagnosticsMessage>,
    pub diagnostic_tiers: Vec<ModelLaneDiagnosticsTier>,
    pub mt_runtime_statuses: Vec<ModelLaneDiagnosticsMtStatus>,
    pub routing_executions: Vec<super::routing_execution::ModelLaneRoutingExecutionDiagnostics>,
    pub active_lease_count: usize,
    pub reclaimable_lease_ids: Vec<String>,
    pub orphan_state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneDiagnosticsRun {
    pub run_id: String,
    pub trace_id: String,
    pub run_span_id: String,
    pub coordinator_session_id: String,
    pub routing_policy: String,
    pub artifact_namespace: String,
    pub projection_plan_ref: Option<String>,
    pub consent_receipt_ref: Option<String>,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub task_board_id: Option<String>,
    pub owner_session: String,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub flight_recorder_correlation_id: String,
    pub context_bundle_id: String,
    pub memory_pack_ref: String,
    pub memory_pack_hash: String,
    pub locus_ref: Option<String>,
    pub loom_ref: Option<String>,
    pub fems_ref: Option<String>,
    pub status: String,
    pub recovery_hint_ref: Option<String>,
    pub selected_model_id: Option<String>,
    pub candidate_model_ids: Vec<String>,
    pub budget_summary_ref: String,
    pub determinism_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneDiagnosticsLane {
    pub lane_id: String,
    pub kind: String,
    pub role: String,
    pub backend: String,
    pub status: String,
    pub recovery_state: String,
    pub model_id: Option<String>,
    pub model_display_name: String,
    pub model_stable_anchor: Option<String>,
    pub model_anchor_unavailable_reason: Option<String>,
    pub session_id: String,
    pub model_session_id: String,
    pub adapter_id: String,
    pub provider_kind: String,
    pub runtime_binding: String,
    pub launch_authority: String,
    pub capability_token_ids: Vec<String>,
    pub effective_capability_snapshot_ref: Option<String>,
    pub capability_negotiation_ref: Option<String>,
    pub provider_feature_profile_ref: Option<String>,
    pub requested_execution_policy_ref: Option<String>,
    pub effective_execution_policy_ref: Option<String>,
    pub projection_plan_ref: Option<String>,
    pub consent_receipt_ref: Option<String>,
    pub tool_gate_decision_refs: Vec<String>,
    pub trace_id: String,
    pub lane_span_id: String,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub flight_recorder_correlation_id: String,
    pub last_activity_utc: Option<String>,
    pub message_count: usize,
    pub payload_error_count: usize,
    pub orphan_state: String,
    pub cancellation_ref: Option<String>,
    pub reclaim_policy_ref: Option<String>,
    pub terminal_status_mapping_ref: Option<String>,
    pub process_ownership_ref: Option<String>,
    pub no_os_process_reason_ref: Option<String>,
    pub last_runtime_status_ref: Option<String>,
    pub last_recovery_event_ref: Option<String>,
    pub failstate_code: Option<String>,
    pub startup_failure_ref: Option<String>,
    pub reason_ref: Option<String>,
    pub recovery_hint_ref: Option<String>,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub task_board_id: Option<String>,
    pub owner_session: String,
    pub locus_ref: Option<String>,
}

fn apply_diagnostics_model_catalog_labels(
    projection: &mut ModelLaneDiagnosticsProjection,
    model_catalog: Option<&crate::model_runtime::ModelCatalog>,
) {
    for lane in &mut projection.lanes {
        let (label, reason) = diagnostics_model_identity_label(
            &lane.kind,
            &lane.runtime_binding,
            &lane.provider_kind,
            lane.model_id.as_deref(),
            lane.model_stable_anchor.as_deref(),
            model_catalog,
        );
        lane.model_display_name = label;
        if reason.is_some() {
            lane.model_anchor_unavailable_reason = reason;
        }
    }
}

pub fn diagnostics_model_identity_label(
    kind: &str,
    runtime_binding: &str,
    provider_kind: &str,
    model_id: Option<&str>,
    stable_anchor: Option<&str>,
    model_catalog: Option<&crate::model_runtime::ModelCatalog>,
) -> (String, Option<String>) {
    let is_local_runtime = kind == ModelLaneKind::LocalModel.as_str()
        && runtime_binding == RuntimeBinding::Local.as_str()
        && provider_kind == ModelLaneProviderKind::LocalRuntime.as_str();
    if !is_local_runtime {
        return (
            model_id
                .map(|id| format!("{provider_kind} / {id}"))
                .unwrap_or_else(|| format!("{provider_kind} lane")),
            None,
        );
    }
    let Some(anchor) = stable_anchor else {
        return (
            crate::model_runtime::UNKNOWN_MODEL_LABEL.to_owned(),
            Some("legacy local lane has no persisted artifact SHA-256 anchor".to_owned()),
        );
    };
    let Some(catalog) = model_catalog else {
        return (
            crate::model_runtime::UNKNOWN_MODEL_LABEL.to_owned(),
            Some(format!(
                "live model catalog unavailable for stable anchor {anchor}"
            )),
        );
    };
    match catalog.entry_for_stable_anchor(anchor) {
        Some(entry) if entry.ready => (entry.display_name, None),
        Some(_) => (
            crate::model_runtime::UNKNOWN_MODEL_LABEL.to_owned(),
            Some(format!(
                "stable anchor {anchor} is registered but unavailable in the current model catalog"
            )),
        ),
        None => (
            crate::model_runtime::UNKNOWN_MODEL_LABEL.to_owned(),
            Some(format!(
                "stable anchor {anchor} is not loaded in the current model catalog"
            )),
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneDiagnosticsMessage {
    pub message_id: String,
    pub from_lane_id: String,
    pub to_lane: String,
    pub routing_target_role: Option<String>,
    pub routing_target_session: Option<String>,
    pub routing_correlation_id: Option<String>,
    pub routing_requires_ack: bool,
    pub routing_ack_for: Option<String>,
    pub kind: String,
    pub authority: String,
    pub promotion_state: String,
    pub payload_ref: String,
    pub payload_sha256: String,
    pub artifact_ref: Option<String>,
    pub promotion_decision_id: Option<String>,
    pub promotion_gate_ref: Option<String>,
    pub promotion_receipt_ref: Option<String>,
    pub validator_verdict_ref: Option<String>,
    pub operator_decision_ref: Option<String>,
    pub promoted_artifact_sha256: Option<String>,
    pub promoted_artifact_version: Option<String>,
    pub tool_gate_decision_refs: Vec<String>,
    pub coordinator_session_id: String,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub task_board_id: Option<String>,
    pub owner_session: String,
    pub trace_id: String,
    pub message_span_id: String,
    pub parent_span_id: Option<String>,
    pub linked_span_contexts: Vec<String>,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub flight_recorder_correlation_id: String,
    pub locus_ref: Option<String>,
    pub loom_ref: Option<String>,
    pub fems_ref: Option<String>,
    pub proposal_ref: Option<String>,
    pub crdt_update_ref: Option<String>,
    pub crdt_base_snapshot_ref: Option<String>,
    pub crdt_state_vector: Option<String>,
    pub crdt_proposal_ref: Option<String>,
    pub crdt_stale_base_ref: Option<String>,
    pub payload_error: Option<String>,
    pub reason_ref: Option<String>,
    pub recovery_hint_ref: Option<String>,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneDiagnosticsTier {
    pub tier: String,
    pub state: String,
    pub reason: String,
    pub evidence_ref: String,
    pub follow_up_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneDiagnosticsMtStatus {
    pub micro_task_id: String,
    pub status: String,
    pub proof_status_ref: Option<String>,
    pub hbr_status_ref: Option<String>,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
}

pub use handshake_model_lane_navigation::{
    ModelLaneNavigationArtifactAliases, ModelLaneNavigationLane, ModelLaneNavigationLookup,
    ModelLaneNavigationMemoryPack, ModelLaneNavigationMessage, ModelLaneNavigationProjection,
    ModelLaneNavigationRun, ModelLaneNavigationScalar, ModelLaneNavigationSource,
};

fn navigation_selector(kind: &str, value: &str) -> crate::storage::surreal::NavigationReadSelector {
    crate::storage::surreal::NavigationReadSelector { lookup_kind: kind.into(), lookup_ref: value.into(),
        run_id: None, span_id: None, behavior_id: None, tier: None, micro_task_id: None, artifact_ref: None, context_bundle_id: None,
        loom_block_id: match kind {
            "loom_block_id" => Some(value.into()),
            // The written form of a Loom reference is `loom://<block id>`; the bare id is accepted too.
            "loom_ref" => Some(value.strip_prefix("loom://").unwrap_or(value).into()),
            _ => None,
        } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneCloudProjectionPlanStatus {
    Active,
    Superseded,
}

impl ModelLaneCloudProjectionPlanStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded => "superseded",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneCloudConsentReceiptStatus {
    Approved,
    Revoked,
}

impl ModelLaneCloudConsentReceiptStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Revoked => "revoked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneCloudConsentScope {
    SingleLane,
    SingleRun,
}

impl ModelLaneCloudConsentScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SingleLane => "single_lane",
            Self::SingleRun => "single_run",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneCloudRetentionPolicy {
    NoTrainingEphemeral,
    ProviderDefault,
}

impl ModelLaneCloudRetentionPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NoTrainingEphemeral => "no_training_ephemeral",
            Self::ProviderDefault => "provider_default",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneCloudExportPosture {
    RedactedContextOnly,
    NoExport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneCloudConsentTargetBinding {
    pub lane_id: String,
    pub model_session_id: String,
    pub provider_kind: String,
    pub requested_model_id: String,
    pub capability_snapshot_ref: String,
    pub provider_endpoint_ref: String,
}

impl ModelLaneCloudExportPosture {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::RedactedContextOnly => "redacted_context_only",
            Self::NoExport => "no_export",
        }
    }
}

/// HBR-PRIV-007 remote/SaaS delegation record carried by every ProjectionPlan.
///
/// A cloud projection is a delegation of the operator's local data to a third
/// party. HBR-PRIV-007 requires that delegation to carry (a) an audience-bound
/// scope, (b) the local visibility it was derived from, and (c) the
/// authorization receipt that permits it. Without (b) there is nothing to
/// compare a remote export against, so "the export did not widen local
/// visibility" is unprovable rather than true.
///
/// `audience_refs` is validated as a SUBSET of the plan's `fan_out_targets`, so
/// the audience can never name a destination the plan did not already disclose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudExportDelegation {
    /// The exact third-party endpoints this projection may reach. Must be a
    /// subset of the plan's `fan_out_targets`.
    pub audience_refs: Vec<String>,
    /// The LOCAL account-bound visibility this export is derived from. A remote
    /// export may not exceed it, and a reader from another account may not use
    /// it. `Unattributed` means the export was produced without any
    /// authenticated account context and is therefore unusable as authority.
    pub source_scope: AccountBoundAuthority,
    /// The `consent_receipt_id` that authorizes this delegation, when the plan
    /// and receipt are minted as a 1:1 pair. Optional because a plan is durable
    /// evidence in its own right and is recorded BEFORE its receipt; when it is
    /// present it is enforced to match in [`validate_cloud_authority_pair`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_receipt_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneCloudProjectionPlan {
    pub projection_plan_id: String,
    pub run_id: String,
    pub trace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model_id: Option<String>,
    pub scope_hash: String,
    pub source_artifact_refs: Vec<String>,
    pub payload_artifact_ref: String,
    pub payload_sha256: String,
    pub redaction_policy_ref: String,
    pub redaction_summary: String,
    pub retention_policy: ModelLaneCloudRetentionPolicy,
    pub export_posture: ModelLaneCloudExportPosture,
    pub provider_profile_ref: String,
    pub fan_out_targets: Vec<String>,
    /// HBR-PRIV-007. See [`CloudExportDelegation`].
    pub export_delegation: CloudExportDelegation,
    pub consent_scope: ModelLaneCloudConsentScope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_bindings: Vec<ModelLaneCloudConsentTargetBinding>,
    pub status: ModelLaneCloudProjectionPlanStatus,
    pub event_ledger_stream_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub created_at_utc: String,
    pub user_manual_behavior_ref: String,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneCloudProjectionPlanRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneCloudProjectionPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_bindings_hash: Option<String>,
    pub projection_plan_hash: String,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneCloudProjectionPlanRecord {
    type Target = NewModelLaneCloudProjectionPlan;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneCloudConsentReceipt {
    pub consent_receipt_id: String,
    pub projection_plan_id: String,
    pub projection_plan_hash: String,
    pub run_id: String,
    pub trace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model_id: Option<String>,
    pub scope_hash: String,
    pub consent_scope: ModelLaneCloudConsentScope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_bindings: Vec<ModelLaneCloudConsentTargetBinding>,
    pub retention_policy: ModelLaneCloudRetentionPolicy,
    pub export_posture: ModelLaneCloudExportPosture,
    pub fan_out_targets: Vec<String>,
    pub approved: bool,
    /// HBR-PRIV-005/007: the ONLY authorization surface on this receipt.
    ///
    /// Every gate that decides "may this receipt authorize a cloud export"
    /// consults this typed value and nothing else. It cannot be a formatted
    /// string, because a string is what let the operator-chat path mint
    /// `operator://<governance_role_label>/cloud-selection` and call it an
    /// operator approval.
    pub approver: AccountBoundAuthority,
    /// PROVENANCE ONLY — **not** authorization.
    ///
    /// # What happened to the legacy self-minted value, and why
    ///
    /// The operator-chat path used to write
    /// `format!("operator://{}/cloud-selection", owner_session)` here, where
    /// `owner_session` is a governance ROLE LABEL. Two options were available:
    /// reject every legacy-shaped value at write time, or retain the field for
    /// provenance and refuse to treat it as authorization.
    ///
    /// Both were taken, in the narrowest defensible split:
    ///
    /// * **Retained for provenance.** Real deployed receipts and the existing
    ///   proof corpus carry human-meaningful refs (`operator://mt006/approval`,
    ///   ticket ids, UI action refs). Deleting the column would destroy real
    ///   lineage and would rewrite history to pretend the self-issued receipts
    ///   never existed. It is kept, and it is kept honest by being demoted: no
    ///   gate reads it.
    /// * **Rejected at write time, but only for the self-issuance shape.**
    ///   [`reject_self_minted_approver`] refuses a value whose identity
    ///   component IS this row's own `owner_session` — i.e. exactly
    ///   `operator://{owner_session}/...`. That is the shape that carries no
    ///   information, because the subject and the issuer are the same label. A
    ///   blanket ban on `operator://` would have been theatre: it would reject
    ///   honest refs while a caller could still self-issue under any other
    ///   scheme, and the real fix (the typed `approver`) is what closes that.
    ///
    /// Nothing here is silently trusted: the typed `approver` is required, and
    /// an `Unattributed` approver cannot satisfy any account-scoped gate.
    pub approved_by_ref: String,
    pub approved_at_utc: String,
    pub valid_from_utc: String,
    pub valid_until_utc: String,
    pub revoked_at_utc: Option<String>,
    pub revocation_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_input_hash: Option<String>,
    pub status: ModelLaneCloudConsentReceiptStatus,
    pub event_ledger_stream_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub created_at_utc: String,
    pub user_manual_behavior_ref: String,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneCloudConsentReceiptRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneCloudConsentReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_bindings_hash: Option<String>,
    pub consent_receipt_hash: String,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneCloudConsentReceiptRecord {
    type Target = NewModelLaneCloudConsentReceipt;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneCloudConsentAuthorityReplay {
    pub projection_plans: Vec<ModelLaneCloudProjectionPlanRecord>,
    pub consent_receipts: Vec<ModelLaneCloudConsentReceiptRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneCrdtHandoffMetadata {
    pub schema_id: String,
    pub document_id: String,
    pub workspace_id: String,
    pub actor_id: String,
    pub actor_kind: String,
    pub lane_id: String,
    pub crdt_site_id: String,
    pub update_seq: i64,
    pub update_bytes_ref: String,
    pub update_sha256: String,
    pub state_vector: String,
    pub base_snapshot_ref: String,
    pub materialized_projection_hash: String,
    pub replay_metadata: Value,
    pub promotion_gate_ref: String,
    pub promotion_receipt_ref: Option<String>,
    pub validation_runner_ref: String,
    pub authority_effect: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneLoomHandoffRef {
    pub workspace_id: String,
    pub block_id: String,
    pub source_block_id: Option<String>,
    pub target_block_id: Option<String>,
    pub artifact_ref: Option<String>,
    pub content_hash: String,
    pub version: String,
    pub event_ledger_evidence_ref: String,
    pub flight_recorder_evidence_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneMemoryPackHandoffRef {
    pub memory_pack_ref: String,
    pub memory_pack_hash: String,
    pub scope_tag: String,
    pub review_status: String,
    pub cloud_safe: bool,
    pub classification: String,
    pub projection_ref: Option<String>,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneContextBundleArtifactBinding {
    pub artifact_binding_id: String,
    pub run_id: String,
    pub trace_id: String,
    pub artifact_ref: String,
    pub artifact_sha256: String,
    pub content_hash: String,
    pub artifact_kind: String,
    pub artifact_manifest_ref: String,
    pub artifact_payload_ref: String,
    pub payload_json: Value,
    pub event_ledger_stream_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub created_at_utc: String,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneContextBundleArtifactBindingRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneContextBundleArtifactBinding,
    pub artifact_binding_hash: String,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneContextBundleArtifactBindingRecord {
    type Target = NewModelLaneContextBundleArtifactBinding;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLaneContextBundleHandoff {
    pub handoff_id: String,
    pub context_bundle_id: String,
    pub run_id: String,
    pub trace_id: String,
    pub handoff_span_id: String,
    pub parent_span_id: Option<String>,
    pub linked_span_contexts: Vec<String>,
    pub downstream_lane_id: String,
    pub source_lane_id: String,
    pub source_message_id: String,
    pub artifact_ref: String,
    pub artifact_sha256: String,
    pub content_hash: String,
    pub source_kind: ModelLaneHandoffSourceKind,
    pub authority_state: ModelLaneAuthority,
    pub selection_state: ModelLaneHandoffSelectionState,
    pub reason_code: String,
    pub decision_ref: Option<String>,
    pub reviewer_ref: Option<String>,
    pub replay_hint: String,
    pub crdt_payload: Option<ModelLaneCrdtHandoffMetadata>,
    pub loom_refs: Vec<ModelLaneLoomHandoffRef>,
    pub memory_pack_refs: Vec<ModelLaneMemoryPackHandoffRef>,
    pub event_ledger_stream_id: String,
    pub work_packet_id: String,
    pub micro_task_id: String,
    pub task_board_id: String,
    pub owner_session: String,
    pub idempotency_key: String,
    pub replay_order_key: String,
    pub created_at_utc: String,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneContextBundleHandoffRecord {
    #[serde(flatten)]
    pub inner: NewModelLaneContextBundleHandoff,
    pub context_bundle_hash: String,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLaneContextBundleHandoffRecord {
    type Target = NewModelLaneContextBundleHandoff;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneDownstreamContextBundle {
    pub run_id: String,
    pub context_bundle_id: String,
    pub downstream_lane_id: String,
    pub context_hash: String,
    pub allowed_context: Value,
    pub records: Vec<ModelLaneContextBundleHandoffRecord>,
}

impl ModelLaneDownstreamContextBundle {
    pub fn to_kernel_context_bundle(&self) -> crate::kernel::KernelResult<ContextBundle> {
        ContextBundle::new(
            self.run_id.clone(),
            self.downstream_lane_id.clone(),
            self.allowed_context.clone(),
        )
    }
}

pub fn model_lane_context_bundle_id_for_handoff(
    input: &NewModelLaneContextBundleHandoff,
) -> ModelLaneResult<String> {
    let hash = dexterity_sha256_hex(serde_json::to_vec(&context_bundle_identity_hash_basis(
        input,
    ))?);
    Ok(format!("CTX-{}", &hash[..16]))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewModelLanePromotionDecision {
    pub decision_id: String,
    pub run_id: String,
    pub trace_id: String,
    pub decision_span_id: String,
    pub parent_span_id: Option<String>,
    pub linked_span_contexts: Vec<String>,
    pub coordinator_session_id: String,
    pub routing_policy: ModelLaneRoutingPolicy,
    #[serde(default)]
    pub routing_launch_plan: Vec<super::routing::ModelLaneRoutingStageLaunchPlan>,
    pub input_refs: Vec<String>,
    pub selected_input_refs: Vec<String>,
    pub rejected_input_refs: Vec<String>,
    pub validator_authority_ref: Option<String>,
    pub operator_authority_ref: Option<String>,
    pub expected_event_ledger_aggregate_type: String,
    pub expected_event_ledger_aggregate_id: String,
    pub expected_event_ledger_version: i64,
    pub base_snapshot_ref: String,
    pub current_base_snapshot_ref: String,
    pub state_vector: String,
    pub current_state_vector: String,
    pub schema_id: String,
    pub deterministic_tie_break_rule: String,
    pub promotion_gate_ref: String,
    pub promotion_receipt_ref: Option<String>,
    #[serde(default)]
    pub promoted_artifact_ref: Option<String>,
    #[serde(default)]
    pub promoted_artifact_sha256: Option<String>,
    #[serde(default)]
    pub promoted_artifact_version: Option<String>,
    pub direct_authority_mutation_attempt_ref: Option<String>,
    pub event_ledger_stream_id: String,
    pub work_packet_id: Option<String>,
    pub micro_task_id: Option<String>,
    pub task_board_id: Option<String>,
    pub owner_session: String,
    pub idempotency_key: String,
    pub replay_order_key: String,
    pub recovery_hint_ref: Option<String>,
    pub created_at_utc: String,
    pub diagnostic_payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLanePromotionDecisionRecord {
    #[serde(flatten)]
    pub inner: NewModelLanePromotionDecision,
    pub outcome: ModelLanePromotionOutcome,
    pub final_state: ModelLanePromotionState,
    pub denial_reason: Option<ModelLanePromotionDenialReason>,
    pub state_history: Vec<ModelLanePromotionState>,
    pub canonical_input_refs: Vec<String>,
    pub canonical_hash_basis: Value,
    pub canonical_decision_hash: String,
    pub current_event_ledger_version: Option<i64>,
    pub current_schema_id: Option<String>,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub event_stream_version: i64,
    pub transaction_seq: i64,
}

impl Deref for ModelLanePromotionDecisionRecord {
    type Target = NewModelLanePromotionDecision;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneReplay {
    pub run: ModelLaneRunRecord,
    pub lanes: Vec<ModelLaneRecord>,
    pub messages: Vec<ModelLaneMessageRecord>,
}

pub(crate) struct ModelLaneRunCanonicalSet {
    pub(crate) run: Option<ModelLaneRunRecord>,
    pub(crate) other_runs: Vec<ModelLaneRunRecord>,
    pub(crate) lanes: Vec<ModelLaneRecord>,
    pub(crate) messages: Vec<ModelLaneMessageRecord>,
    pub(crate) checkpoints: Vec<ModelLaneRecoveryCheckpointRecord>,
    pub(crate) recovery_events: Vec<ModelLaneRecoveryEventRecord>,
    pub(crate) leases: Vec<ModelLaneLeaseRecord>,
    pub(crate) ordered_ledger: Vec<ModelLaneRunCanonicalLedgerEntry>,
    pub(crate) scope_records: Vec<(SurrealRecordKind, SurrealModelLaneRecord)>,
}

pub(crate) struct ModelLaneRunCanonicalLedgerEntry {
    pub(crate) event_id: String,
    pub(crate) event_seq: i64,
    pub(crate) event_stream_version: i64,
    pub(crate) transaction_seq: i64,
    pub(crate) aggregate_id: String,
    pub(crate) run_id: String,
    pub(crate) session_run_id: String,
    pub(crate) kernel_task_run_id: String,
    pub(crate) payload_hash: String,
    pub(crate) event_payload_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneSchemaRegistryRow {
    pub schema_id: String,
    pub schema_version: i32,
    pub record_kind: String,
    pub table_name: String,
}

pub fn build_successful_launch_records(
    request: &SpawnRequest,
    live: &LiveSession,
) -> ModelLaneResult<(NewModelLaneRun, NewModelLane)> {
    DexterityLaunchAdapterRegistry::standard().preflight_spawn_request(request)?;
    let contract = request.dexterity_launch.as_ref().ok_or_else(|| {
        ModelLaneError::InvalidInput(
            "Dexterity launch recording requires SpawnRequest::dexterity_launch".into(),
        )
    })?;
    Ok((
        contract.to_run(request, live)?,
        contract.to_lane(request, live)?,
    ))
}

/// The records of a launch whose factory failed. Only the factory error branch of the coordinator stores them.
pub(crate) fn build_failed_launch_records(
    request: &SpawnRequest,
    err: &SwarmError,
) -> ModelLaneResult<(NewModelLaneRun, NewModelLane)> {
    DexterityLaunchAdapterRegistry::standard().preflight_spawn_request(request)?;
    let contract = request.dexterity_launch.as_ref().ok_or_else(|| {
        ModelLaneError::InvalidInput(
            "Dexterity failed launch recording requires SpawnRequest::dexterity_launch".into(),
        )
    })?;
    if request.provider == Some(ProviderKind::ByokCloud) && contract.restart_generation != 0 {
        return Err(ModelLaneError::InvalidInput(
            "a BYOK cloud lane has no restart whose failure could be recorded".into(),
        ));
    }
    let failure_code = err.class().as_str();
    let reason_ref = format!(
        "reason://dexterity/{}/{}/{}",
        contract.run_id, contract.lane_id, failure_code
    );
    let startup_failure_ref = format!(
        "startup-failure://dexterity/{}/{}/{}",
        contract.run_id, contract.lane_id, failure_code
    );
    Ok((
        contract.to_failed_run(request, failure_code, &reason_ref)?,
        contract.to_failed_lane(request, failure_code, &startup_failure_ref, &reason_ref)?,
    ))
}

/// The run and lane records of a batch that is not started yet, checked against each other: all lanes share one
/// run, plan and consent. Nothing is stored. The records of a failed start are used because they need no runtime,
/// and the fields compared here are the same in the records of a successful start.
fn planned_cloud_batch_records(
    requests: &[SpawnRequest],
) -> ModelLaneResult<Vec<(NewModelLaneRun, NewModelLane)>> {
    let not_started = SwarmError::LedgerFailed("cloud batch is not started yet".into());
    let planned = requests
        .iter()
        .map(|request| build_failed_launch_records(request, &not_started))
        .collect::<ModelLaneResult<Vec<_>>>()?;
    if let Some((first, rest)) = planned.split_first() {
        for (run, lane) in rest {
            if run.run_id != first.0.run_id {
                return Err(ModelLaneError::InvalidInput(
                    "cloud batch lanes must share one run_id".into(),
                ));
            }
            require_same_run_for_lane(&first.0, run, &lane.lane_id)?;
        }
    }
    Ok(planned)
}

struct MappedSpawnProvider {
    kind: ModelLaneKind,
    runtime_binding: RuntimeBinding,
    launch_authority: LaunchAuthority,
    provider_kind: ModelLaneProviderKind,
}

fn map_spawn_provider(request: &SpawnRequest) -> ModelLaneResult<MappedSpawnProvider> {
    match request.provider.unwrap_or(ProviderKind::Local) {
        ProviderKind::Local => Ok(MappedSpawnProvider {
            kind: ModelLaneKind::LocalModel,
            runtime_binding: RuntimeBinding::Local,
            launch_authority: LaunchAuthority::ModelRuntime,
            provider_kind: ModelLaneProviderKind::LocalRuntime,
        }),
        ProviderKind::ByokCloud => {
            let provider_kind = match request.byok_cloud_provider {
                Some(ByokCloudProvider::Anthropic) => ModelLaneProviderKind::Anthropic,
                Some(ByokCloudProvider::OpenAi) => ModelLaneProviderKind::OpenAi,
                None => {
                    return Err(ModelLaneError::InvalidInput(
                        "BYOK cloud Dexterity launch requires byok_cloud_provider".into(),
                    ));
                }
            };
            Ok(MappedSpawnProvider {
                kind: ModelLaneKind::CloudModel,
                runtime_binding: RuntimeBinding::Cloud,
                launch_authority: LaunchAuthority::CloudLane,
                provider_kind,
            })
        }
        ProviderKind::OfficialCli => Ok(MappedSpawnProvider {
            kind: ModelLaneKind::CliModel,
            runtime_binding: RuntimeBinding::CliBridge,
            launch_authority: LaunchAuthority::CliBridge,
            provider_kind: ModelLaneProviderKind::OfficialCli,
        }),
        ProviderKind::ExternalCompat => Err(ModelLaneError::InvalidInput(
            "Dexterity model-lane schema does not support external_compat provider".into(),
        )),
    }
}

fn dexterity_adapter_kind_for_spawn(
    request: &SpawnRequest,
) -> ModelLaneResult<DexterityLaunchAdapterKind> {
    match request.provider.unwrap_or(ProviderKind::Local) {
        ProviderKind::Local => Ok(DexterityLaunchAdapterKind::LocalModelRuntime),
        ProviderKind::ByokCloud => match request.byok_cloud_provider {
            Some(ByokCloudProvider::Anthropic) => {
                Ok(DexterityLaunchAdapterKind::ByokCloudAnthropic)
            }
            Some(ByokCloudProvider::OpenAi) => Ok(DexterityLaunchAdapterKind::ByokCloudOpenAi),
            None => Err(ModelLaneError::InvalidInput(
                "BYOK cloud Dexterity launch requires byok_cloud_provider".into(),
            )),
        },
        ProviderKind::OfficialCli => Ok(DexterityLaunchAdapterKind::OfficialCliBridge),
        ProviderKind::ExternalCompat => Err(ModelLaneError::InvalidInput(
            "Dexterity model-lane schema does not support external_compat provider".into(),
        )),
    }
}

fn dexterity_candidate_model_ids(request: &SpawnRequest) -> Vec<String> {
    if let Some(model_name) = request.cloud_model_name.as_deref() {
        return vec![format!(
            "model://dexterity/{}/{}",
            dexterity_provider_kind_label(request.provider.unwrap_or(ProviderKind::Local)),
            model_name
        )];
    }
    vec![request.instance_id.model_id.to_string()]
}

fn dexterity_provider_kind_label(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Local => "local",
        ProviderKind::ByokCloud => "byok_cloud",
        ProviderKind::OfficialCli => "official_cli",
        ProviderKind::ExternalCompat => "external_compat",
    }
}

fn dexterity_sha256_hex(input: impl AsRef<[u8]>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_ref());
    format!("{:x}", hasher.finalize())
}

pub fn dexterity_spawn_model_session_id(request: &SpawnRequest) -> String {
    format!("swarm-session:{}", request.instance_id)
}

fn runtime_session_id(request: &SpawnRequest) -> String {
    dexterity_spawn_model_session_id(request)
}

/// The model session of a launch whose factory failed. A BYOK lane keeps the planned session, because its
/// consent names that one and the lane is stored, and later revoked, only under exactly this consent.
fn failed_model_session_id(request: &SpawnRequest) -> String {
    if request.provider == Some(ProviderKind::ByokCloud) {
        return runtime_session_id(request);
    }
    format!("failed-model-session:{}", request.instance_id)
}

/// The model of a launch whose factory failed: for BYOK the consented one, derived as in
/// `preflight_cloud_spawn_request`, otherwise the planned one, since nothing was loaded.
fn failed_model_id(request: &SpawnRequest) -> String {
    let planned = request.instance_id.model_id.to_string();
    if request.provider != Some(ProviderKind::ByokCloud) {
        return planned;
    }
    dexterity_candidate_model_ids(request)
        .into_iter()
        .next()
        .unwrap_or(planned)
}

fn required_request_field(field: &str, value: Option<&str>) -> ModelLaneResult<String> {
    let value = value.ok_or_else(|| {
        ModelLaneError::InvalidInput(format!("Dexterity launch requires SpawnRequest::{field}"))
    })?;
    require_token(field, value)?;
    Ok(value.to_string())
}

fn model_lane_event(
    event_type: KernelEventType,
    aggregate_type: &str,
    aggregate_id: &str,
    idempotency_key: &str,
    kernel_task_run_id: &str,
    session_run_id: &str,
    payload: Value,
) -> ModelLaneResult<NewKernelEvent> {
    NewKernelEvent::builder(
        kernel_task_run_id,
        session_run_id,
        event_type,
        KernelActor::ModelAdapter("Dexterity".into()),
    )
    .aggregate(aggregate_type, aggregate_id)
    .idempotency_key(idempotency_key)
    .correlation_id(format!("dexterity:{kernel_task_run_id}:{session_run_id}"))
    .source_component(SOURCE_COMPONENT)
    .payload(payload)
    .build()
    .map_err(|err| ModelLaneError::InvalidInput(err.to_string()))
}

#[derive(Debug, Clone)]
struct CloudLaunchAuthorityCheck {
    run_id: String,
    lane_id: String,
    model_session_id: String,
    provider_kind: String,
    requested_model_id: String,
    capability_snapshot_ref: String,
    provider_endpoint_ref: String,
    projection_plan_ref: Option<String>,
    consent_receipt_ref: Option<String>,
    event_ledger_stream_id: String,
    work_packet_id: String,
    micro_task_id: Option<String>,
    owner_session: String,
    user_manual_behavior_ref: String,
}

impl CloudLaunchAuthorityCheck {
    fn from_contract(
        contract: &DexterityLaunchContract,
        provider_kind: &str,
        requested_model_id: &str,
        model_session_id: String,
    ) -> ModelLaneResult<Self> {
        require_token("run_id", &contract.run_id)?;
        require_token("lane_id", &contract.lane_id)?;
        require_token("event_ledger_stream_id", &contract.event_ledger_stream_id)?;
        Ok(Self {
            run_id: contract.run_id.clone(),
            lane_id: contract.lane_id.clone(),
            model_session_id,
            provider_kind: provider_kind.to_string(),
            requested_model_id: requested_model_id.to_string(),
            capability_snapshot_ref: contract.effective_capability_snapshot_ref.clone(),
            provider_endpoint_ref: contract.adapter_id.clone(),
            projection_plan_ref: contract.projection_plan_ref.clone(),
            consent_receipt_ref: contract.consent_receipt_ref.clone(),
            event_ledger_stream_id: contract.event_ledger_stream_id.clone(),
            work_packet_id: contract.run_id.clone(),
            micro_task_id: None,
            owner_session: String::new(),
            user_manual_behavior_ref: "usermanual://model-lane-cloud-projection-consent#launch"
                .into(),
        })
    }
}

fn validate_cloud_authority_pair(
    projection: &ModelLaneCloudProjectionPlanRecord,
    consent: &ModelLaneCloudConsentReceiptRecord,
) -> ModelLaneResult<()> {
    let coherent = consent.projection_plan_id == projection.projection_plan_id
        && consent.projection_plan_hash == projection.projection_plan_hash
        && consent.run_id == projection.run_id
        && consent.trace_id == projection.trace_id
        && consent.lane_id == projection.lane_id
        && consent.model_session_id == projection.model_session_id
        && consent.provider_kind == projection.provider_kind
        && consent.requested_model_id == projection.requested_model_id
        && consent.scope_hash == projection.scope_hash
        && consent.consent_scope == projection.consent_scope
        && consent.target_bindings == projection.target_bindings
        && consent.target_bindings_hash == projection.target_bindings_hash
        && consent.retention_policy == projection.retention_policy
        && consent.export_posture == projection.export_posture
        && consent.fan_out_targets == projection.fan_out_targets
        && consent.event_ledger_stream_id == projection.event_ledger_stream_id
        && consent.work_packet_id == projection.work_packet_id
        && consent.micro_task_id == projection.micro_task_id
        && consent.task_board_id == projection.task_board_id
        && consent.owner_session == projection.owner_session;
    if !coherent {
        return Err(ModelLaneError::AuthorityDenied(format!(
            "CX-MM-007 ConsentReceipt {} is not fully coherent with ProjectionPlan {}",
            consent.consent_receipt_id, projection.projection_plan_id
        )));
    }

    // HBR-PRIV-007: the export's declared local source scope and the account that
    // approved it must be the SAME account. Otherwise account A could approve an
    // export of account B's data, which is precisely the delegation-without-
    // authorization case the pillar names. Checked separately from the coherence
    // chain above so the denial says which invariant broke.
    if !projection
        .export_delegation
        .source_scope
        .same_owner_as(&consent.approver)
    {
        return Err(ModelLaneError::AuthorityDenied(format!(
            "CX-MM-007 ConsentReceipt {} approver account does not own the ProjectionPlan {} export source scope",
            consent.consent_receipt_id, projection.projection_plan_id
        )));
    }

    // When the plan names the receipt that authorizes it, that binding is
    // enforced rather than decorative: a plan may not be paired with a receipt it
    // did not name.
    if let Some(authorized_by) = projection
        .export_delegation
        .authorization_receipt_ref
        .as_deref()
    {
        if authorized_by != consent.consent_receipt_id {
            return Err(ModelLaneError::AuthorityDenied(format!(
                "CX-MM-007 ProjectionPlan {} is authorized by {authorized_by}, not by ConsentReceipt {}",
                projection.projection_plan_id, consent.consent_receipt_id
            )));
        }
    }
    Ok(())
}

fn next_cloud_event_sequence() -> i64 {
    let observed = Utc::now().timestamp_micros().max(1);
    let mut current = CLOUD_EVENT_SEQUENCE.load(AtomicOrdering::Relaxed);
    loop {
        let next = observed.max(current.saturating_add(1));
        match CLOUD_EVENT_SEQUENCE.compare_exchange_weak(
            current,
            next,
            AtomicOrdering::SeqCst,
            AtomicOrdering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(actual) => current = actual,
        }
    }
}

fn cloud_model_lane_scope(exact: &ExactResourceScopeAttribution) -> CloudModelLaneScope {
    CloudModelLaneScope {
        owner_account_id: exact.owner_account_id.to_string(),
        actor_principal_id: exact.actor_principal_id.to_string(),
        authenticated_session_id: exact.authenticated_session_id.to_string(),
        access_space_id: exact.access_space_id.to_string(),
        workspace_id: exact.workspace_id.to_string(),
    }
}

fn validate_cloud_projection_authority_surreal(
    record: &ModelLaneCloudProjectionPlanRecord,
    stored: &CloudModelLaneStoredRow,
) -> ModelLaneResult<()> {
    validate_cloud_projection_plan(&record.inner)?;
    let expected_targets =
        cloud_consent_target_bindings_hash(record.consent_scope, &record.target_bindings)?;
    if record.target_bindings_hash != expected_targets {
        return Err(ModelLaneError::IntegrityViolation(format!(
            "ProjectionPlan {} target_bindings_hash mismatch",
            record.projection_plan_id
        )));
    }
    let expected_hash = cloud_projection_plan_hash(&record.inner)?;
    require_equal(
        "ProjectionPlan.projection_plan_hash",
        &record.projection_plan_hash,
        "canonical ProjectionPlan hash",
        &expected_hash,
    )?;
    validate_surreal_event_envelope(
        &record.event_ledger_event_id,
        record.event_ledger_seq,
        &cloud_projection_plan_event_payload(record),
        stored,
        "ProjectionPlan",
        &record.projection_plan_id,
    )
}

fn validate_cloud_consent_authority_surreal(
    record: &ModelLaneCloudConsentReceiptRecord,
    stored: &CloudModelLaneStoredRow,
) -> ModelLaneResult<()> {
    validate_cloud_consent_receipt(&record.inner)?;
    let expected_targets =
        cloud_consent_target_bindings_hash(record.consent_scope, &record.target_bindings)?;
    if record.target_bindings_hash != expected_targets {
        return Err(ModelLaneError::IntegrityViolation(format!(
            "ConsentReceipt {} target_bindings_hash mismatch",
            record.consent_receipt_id
        )));
    }
    let expected_hash = cloud_consent_receipt_hash(&record.inner)?;
    require_equal(
        "ConsentReceipt.consent_receipt_hash",
        &record.consent_receipt_hash,
        "canonical ConsentReceipt hash",
        &expected_hash,
    )?;
    validate_surreal_event_envelope(
        &record.event_ledger_event_id,
        record.event_ledger_seq,
        &cloud_consent_receipt_event_payload(record),
        stored,
        "ConsentReceipt",
        &record.consent_receipt_id,
    )
}

fn validate_surreal_event_envelope(
    event_id: &str,
    event_seq: i64,
    expected_payload: &Value,
    stored: &CloudModelLaneStoredRow,
    label: &str,
    aggregate_id: &str,
) -> ModelLaneResult<()> {
    if event_id != stored.event_id || event_seq != stored.event_seq || event_seq <= 0 {
        return Err(ModelLaneError::IntegrityViolation(format!(
            "CX-MM-007 {label} {aggregate_id} SurrealDB EventLedger envelope mismatch"
        )));
    }
    let observed_payload: Value = serde_json::from_str(&stored.event_payload_json)?;
    if observed_payload != *expected_payload {
        return Err(ModelLaneError::IntegrityViolation(format!(
            "CX-MM-007 {label} {aggregate_id} mutable/SurrealDB EventLedger authority mismatch"
        )));
    }
    Ok(())
}

fn validate_cloud_launch_pair(
    access: &ResourceAccessContext,
    projection: &ModelLaneCloudProjectionPlanRecord,
    consent: &ModelLaneCloudConsentReceiptRecord,
    check: &CloudLaunchAuthorityCheck,
) -> ModelLaneResult<()> {
    if projection.status != ModelLaneCloudProjectionPlanStatus::Active {
        return Err(ModelLaneError::InvalidInput(
            "ProjectionPlan is not active".into(),
        ));
    }
    require_equal(
        "ProjectionPlan.run_id",
        &projection.run_id,
        "lane.run_id",
        &check.run_id,
    )?;
    ensure_cloud_authority_target("ProjectionPlan", &projection.inner, check)?;
    if consent.revoked_at_utc.is_some()
        || consent.revocation_ref.is_some()
        || consent.status == ModelLaneCloudConsentReceiptStatus::Revoked
    {
        return Err(ModelLaneError::InvalidInput(
            "ConsentReceipt is revoked".into(),
        ));
    }
    if consent.status != ModelLaneCloudConsentReceiptStatus::Approved || !consent.approved {
        return Err(ModelLaneError::InvalidInput(
            "ConsentReceipt is not approved".into(),
        ));
    }
    require_equal(
        "ConsentReceipt.run_id",
        &consent.run_id,
        "lane.run_id",
        &check.run_id,
    )?;
    ensure_cloud_consent_receipt_target("ConsentReceipt", &consent.inner, check)?;
    if let Some(query) = access.read_query() {
        consent.approver.authorizes(query).map_err(|denied| {
            ModelLaneError::AuthorityDenied(format!(
                "CX-MM-007 ConsentReceipt {} carries no approval usable by this account: {}",
                consent.consent_receipt_id,
                denied.reason_code()
            ))
        })?;
    }
    let now = Utc::now();
    let valid_from = parse_utc("ConsentReceipt.valid_from_utc", &consent.valid_from_utc)?;
    let valid_until = parse_utc("ConsentReceipt.valid_until_utc", &consent.valid_until_utc)?;
    if now < valid_from || now > valid_until {
        return Err(ModelLaneError::InvalidInput(
            "ConsentReceipt validity window is not current".into(),
        ));
    }
    Ok(())
}

fn ensure_cloud_authority_target(
    label: &str,
    authority: &NewModelLaneCloudProjectionPlan,
    check: &CloudLaunchAuthorityCheck,
) -> ModelLaneResult<()> {
    ensure_cloud_target_binding(
        label,
        authority.consent_scope,
        authority.lane_id.as_deref(),
        authority.model_session_id.as_deref(),
        authority.provider_kind.as_deref(),
        authority.requested_model_id.as_deref(),
        &authority.target_bindings,
        check,
    )
}

fn ensure_cloud_consent_receipt_target(
    label: &str,
    authority: &NewModelLaneCloudConsentReceipt,
    check: &CloudLaunchAuthorityCheck,
) -> ModelLaneResult<()> {
    ensure_cloud_target_binding(
        label,
        authority.consent_scope,
        authority.lane_id.as_deref(),
        authority.model_session_id.as_deref(),
        authority.provider_kind.as_deref(),
        authority.requested_model_id.as_deref(),
        &authority.target_bindings,
        check,
    )
}

fn ensure_cloud_target_binding(
    label: &str,
    scope: ModelLaneCloudConsentScope,
    lane_id: Option<&str>,
    model_session_id: Option<&str>,
    provider_kind: Option<&str>,
    requested_model_id: Option<&str>,
    target_bindings: &[ModelLaneCloudConsentTargetBinding],
    check: &CloudLaunchAuthorityCheck,
) -> ModelLaneResult<()> {
    match scope {
        ModelLaneCloudConsentScope::SingleLane => {
            require_equal(
                &format!("{label}.lane_id"),
                lane_id.unwrap_or_default(),
                "lane.lane_id",
                &check.lane_id,
            )?;
            require_equal(
                &format!("{label}.model_session_id"),
                model_session_id.unwrap_or_default(),
                "lane.model_session_id",
                &check.model_session_id,
            )?;
            require_equal(
                &format!("{label}.provider_kind"),
                provider_kind.unwrap_or_default(),
                "lane.provider_kind",
                &check.provider_kind,
            )?;
            require_equal(
                &format!("{label}.requested_model_id"),
                requested_model_id.unwrap_or_default(),
                "lane.model_id",
                &check.requested_model_id,
            )
        }
        // The consent names every lane of the run. The database asks for the same six fields.
        ModelLaneCloudConsentScope::SingleRun => {
            let matching = target_bindings
                .iter()
                .filter(|target| {
                    target.lane_id == check.lane_id
                        && target.model_session_id == check.model_session_id
                        && target.provider_kind == check.provider_kind
                        && target.requested_model_id == check.requested_model_id
                        && target.capability_snapshot_ref == check.capability_snapshot_ref
                        && target.provider_endpoint_ref == check.provider_endpoint_ref
                })
                .count();
            if matching != 1 {
                return Err(ModelLaneError::AuthorityDenied(format!(
                    "{label} target_bindings do not name lane {} with its session, provider, model, capabilities and endpoint exactly once",
                    check.lane_id
                )));
            }
            Ok(())
        }
    }
}

/// Recovery records are children of one canonical ModelLaneRun. Account writes
/// therefore require the same complete five-dimensional scope on parent and
/// child; only an explicit system store may use the legacy NULL-scope path.
fn require_exact_recovery_account_scope(access: &ResourceAccessContext) -> ModelLaneResult<()> {
    if !access.is_system() {
        access.require_lifecycle_active()?;
    }
    if !access.is_system() && access.exact_read_scope().is_none() {
        return Err(ModelLaneError::AuthorityDenied(
            "recovery writes require exact owner, Principal, authenticated session, AccessSpace, and workspace authority"
                .into(),
        ));
    }
    Ok(())
}

/// Cloud runtime rows are externally delegated execution authority, so even an
/// explicitly named system store may not create them without immutable
/// account, Principal, authenticated-session, AccessSpace, and workspace
/// attribution. Legacy unscoped stores remain available for migration reads
/// and non-cloud compatibility paths only.
fn require_exact_cloud_launch_scope(
    access: &ResourceAccessContext,
) -> ModelLaneResult<ExactResourceScopeAttribution> {
    access.require_lifecycle_active()?;
    let write_scope = access.write_scope().ok_or_else(|| {
        ModelLaneError::AuthorityDenied(
            "cloud launch requires exact writable owner, Principal, authenticated session, AccessSpace, and workspace authority"
                .into(),
        )
    })?;
    ExactResourceScopeAttribution::try_from_resource_scope(write_scope).map_err(|error| {
        ModelLaneError::AuthorityDenied(format!(
            "cloud launch requires exact writable owner, Principal, authenticated session, AccessSpace, and workspace authority: {error}"
        ))
    })
}

/// Boot recovery is intentionally system-authority and cross-owner, but every
/// child it replays must remain pinned to the canonical run's stored scope.
/// Comparing exact stored attribution keeps malformed/missing authority fail-closed and
/// supports the explicit legacy system path where all five values are NULL.

/// System boot recovery may discover runs across owners, but every child it
/// appends remains a derivative of the canonical run. Derive that write
/// authority from the run's physical scope columns under the recovery fence;
/// never stamp the system scanner's NULL scope onto an account-owned run.

/// Current committed high-watermark (max global EventLedger `event_sequence`) for a
/// ModelLaneRun stream. Used as the forward catch-up bound when the run advanced past
/// its last checkpoint (spec 4.3.9.2.5: "apply EventLedger records after that sequence
/// in order").

/// True when the coordinator-owned ModelLaneMessage stream genuinely advanced past the
/// checkpoint (a NEW `model_lane_message` was committed after
/// `checkpoint_bound_event_ledger_seq`). Only real forward-message progress triggers
/// catch-up. Current-state adjunct writes recorded after a checkpoint with no new
/// message (post-checkpoint leases, MT status, cloud denials) are NOT forward progress.
/// Leases are reconciled separately from current ownership authority; they never widen
/// this replay bound. This distinguishes legitimate message catch-up from adjunct state.

/// Resolve the latest committed lane authority independently of checkpoint replay.
/// This is used only to attribute current lease reconciliation and never changes the
/// replay watermark or injects a post-checkpoint lane into `ModelLaneReplay`.

/// Resolve the latest canonical lane covered by a consent receipt even when
/// the mutable `model_lanes` projection was lost. Revocation uses this to
/// cancel from EventLedger authority and then rebuild the terminal projection.

fn event_payload_record<T>(
    payload: &Value,
    aggregate_type: &str,
    aggregate_id: &str,
) -> ModelLaneResult<T>
where
    T: for<'de> Deserialize<'de>,
{
    let record = payload.get("record").ok_or_else(|| {
        ModelLaneError::InvalidInput(format!(
            "{aggregate_type} EventLedger payload missing record"
        ))
    })?;
    if !aggregate_id.is_empty() {
        let payload_id = match aggregate_type {
            "model_lane_run" => record.get("run_id"),
            "model_lane" => record.get("lane_id"),
            "model_lane_message" => record.get("message_id"),
            "model_lane_cloud_projection_plan" => record.get("projection_plan_id"),
            "model_lane_cloud_consent_receipt" => record.get("consent_receipt_id"),
            "model_lane_promotion_decision" => record.get("decision_id"),
            "model_lane_context_bundle_artifact" => record.get("artifact_binding_id"),
            "model_lane_context_bundle_handoff" => record.get("handoff_id"),
            "model_lane_recovery_checkpoint" => record.get("checkpoint_id"),
            "model_lane_recovery_event" => record.get("recovery_event_id"),
            "model_lane_lease" => record.get("lease_id"),
            "model_lane_diagnostic_tier" => record.get("diagnostic_status_id"),
            "model_lane_mt_runtime_status" => record.get("mt_status_id"),
            _ => None,
        }
        .and_then(Value::as_str)
        .unwrap_or_default();
        if payload_id != aggregate_id {
            return Err(ModelLaneError::InvalidInput(format!(
                "{aggregate_type} EventLedger payload aggregate_id mismatch: payload record id {payload_id}, ledger aggregate_id {aggregate_id}"
            )));
        }
    }
    serde_json::from_value(record.clone()).map_err(Into::into)
}

/// Prove the mutable ModelLane projection column against the immutable anchor
/// captured by the initial lane EventLedger event. The current lane event
/// reference can advance to terminal/status events, so this lookup deliberately
/// resolves the original `hsk.model_lane@1` event by aggregate identity instead
/// of trusting the row's latest event pointer.

fn validate_record_json_eventledger_metadata(
    aggregate_type: &str,
    row_id: &str,
    record_json: &Value,
    row_event_ledger_event_id: &str,
    row_event_ledger_seq: i64,
    row_event_stream_version: Option<i64>,
    row_transaction_seq: Option<i64>,
    ledger_event_id: &str,
    ledger_event_sequence: i64,
) -> ModelLaneResult<()> {
    if row_event_ledger_event_id != ledger_event_id || row_event_ledger_seq != ledger_event_sequence
    {
        return Err(ModelLaneError::InvalidInput(format!(
            "{aggregate_type} {row_id} diagnostics projection row drift: row EventLedger columns do not match kernel_event_ledger"
        )));
    }
    if let Some(actual) = row_event_stream_version {
        if actual != ledger_event_sequence {
            return Err(ModelLaneError::InvalidInput(format!(
                "{aggregate_type} {row_id} diagnostics projection row drift: row event_stream_version does not match kernel_event_ledger"
            )));
        }
    }
    if let Some(actual) = row_transaction_seq {
        if actual != ledger_event_sequence {
            return Err(ModelLaneError::InvalidInput(format!(
                "{aggregate_type} {row_id} diagnostics projection row drift: row transaction_seq does not match kernel_event_ledger"
            )));
        }
    }
    let Some(record_event_id) = record_json
        .get("event_ledger_event_id")
        .and_then(Value::as_str)
    else {
        return Err(ModelLaneError::InvalidInput(format!(
            "{aggregate_type} {row_id} diagnostics projection row drift: record_json missing event_ledger_event_id"
        )));
    };
    if record_event_id != ledger_event_id {
        return Err(ModelLaneError::InvalidInput(format!(
            "{aggregate_type} {row_id} diagnostics projection row drift: record_json event_ledger_event_id does not match kernel_event_ledger"
        )));
    }
    validate_record_json_i64_metadata(
        aggregate_type,
        row_id,
        record_json,
        "event_ledger_seq",
        ledger_event_sequence,
    )?;
    validate_optional_record_json_i64_metadata(
        aggregate_type,
        row_id,
        record_json,
        "event_stream_version",
        ledger_event_sequence,
    )?;
    validate_optional_record_json_i64_metadata(
        aggregate_type,
        row_id,
        record_json,
        "transaction_seq",
        ledger_event_sequence,
    )
}

fn validate_record_json_i64_metadata(
    aggregate_type: &str,
    row_id: &str,
    record_json: &Value,
    field: &str,
    expected: i64,
) -> ModelLaneResult<()> {
    match record_json.get(field).and_then(Value::as_i64) {
        Some(actual) if actual == expected => Ok(()),
        Some(_) => Err(ModelLaneError::InvalidInput(format!(
            "{aggregate_type} {row_id} diagnostics projection row drift: record_json {field} does not match kernel_event_ledger"
        ))),
        None => Err(ModelLaneError::InvalidInput(format!(
            "{aggregate_type} {row_id} diagnostics projection row drift: record_json missing {field}"
        ))),
    }
}

fn validate_optional_record_json_i64_metadata(
    aggregate_type: &str,
    row_id: &str,
    record_json: &Value,
    field: &str,
    expected: i64,
) -> ModelLaneResult<()> {
    match record_json.get(field).and_then(Value::as_i64) {
        Some(actual) if actual == expected => Ok(()),
        Some(_) => Err(ModelLaneError::InvalidInput(format!(
            "{aggregate_type} {row_id} diagnostics projection row drift: record_json {field} does not match kernel_event_ledger"
        ))),
        None => Ok(()),
    }
}

/// Re-authorize one row's stored scope and decode it. Every generic navigation
/// helper funnels through here so the second (post-deserialization) enforcement
/// layer cannot be forgotten at an individual call site.

fn require_exact_context_bundle_read_scope(
    access: &ResourceAccessContext,
) -> ModelLaneResult<&ExactResourceScopeAttribution> {
    require_active_exact_scope(access, || {
        ModelLaneError::AuthorityDenied(
            "ContextBundle reads require exact owner, Principal, authenticated session, AccessSpace, and workspace authority"
                .into(),
        )
    })
}

/// Whether `access` names all five scope fields, whatever its lifecycle state.
/// `ResourceAccessContext::exact_read_scope` cannot answer this: it is also `None` for a complete
/// scope whose lifecycle is stale, revoked or unknown.
fn names_exact_scope(access: &ResourceAccessContext) -> bool {
    let ResourceAccessContext::Account(account) = access else {
        return false;
    };
    match account.write_scope() {
        Some(write) => ExactResourceScopeAttribution::try_from_resource_scope(write).is_ok(),
        // Read-only: only the exact reader constructors carry an exact scope or a lifecycle, and
        // they require all five fields.
        None => access.exact_read_scope().is_some() || access.lifecycle_authority().is_some(),
    }
}

/// The complete five-field scope of an active context. Shape is checked before lifecycle, so an
/// inactive context is reported as stale, revoked or unknown and never as a malformed scope.
fn require_active_exact_scope(
    access: &ResourceAccessContext,
    malformed: impl FnOnce() -> ModelLaneError,
) -> ModelLaneResult<&ExactResourceScopeAttribution> {
    if !names_exact_scope(access) {
        return Err(malformed());
    }
    access.require_lifecycle_active()?;
    // The lifecycle may change between the two reads; report the state that refused this one.
    access.exact_read_scope().ok_or_else(|| {
        access
            .require_lifecycle_active()
            .err()
            .unwrap_or(ScopeDenied::LifecycleUnknown)
            .into()
    })
}

/// Look up a single record by a field that lives inside the `record_json` JSONB
/// payload rather than as a physical column. Several ModelLane navigation
/// identifiers (`context_bundle_id`, `model_session_id`, `session_id`,
/// `memory_pack_ref`, `failstate_code`, ...) are stored only in `record_json`;
/// querying them as physical columns raises a fail-closed "column does not
/// exist" database error that surfaces to callers as a 500. Resolving through
/// the JSONB text accessor keeps a valid query from ever 500-ing.

#[derive(Debug)]
enum ValidatedNavigationOrigin {
    Run(ModelLaneRunRecord),
    Lane(ModelLaneRecord),
    Message(ModelLaneMessageRecord),
}

impl ValidatedNavigationOrigin {
    fn run_id(&self) -> &str {
        match self {
            Self::Run(record) => &record.run_id,
            Self::Lane(record) => &record.run_id,
            Self::Message(record) => &record.run_id,
        }
    }
}

/// Resolve mutable navigation origins under one locking transaction. The
/// projection row and its EventLedger authority are reconciled before any
/// caller is allowed to consume `record_json.run_id`.

fn unique_run_id_for_lookup(
    lookup_kind: &str,
    lookup_ref: &str,
    run_ids: Vec<String>,
) -> ModelLaneResult<Option<String>> {
    let unique = run_ids.into_iter().collect::<BTreeSet<_>>();
    match unique.len() {
        0 => Ok(None),
        1 => Ok(unique.into_iter().next()),
        _ => {
            let candidates = unique.into_iter().collect::<Vec<_>>();
            Err(ModelLaneError::AmbiguousLookup(format!(
                "{lookup_kind} {lookup_ref} resolves to multiple runs: {}",
                candidates.join(", ")
            )))
        }
    }
}

fn dedupe_context_handoffs(rows: &mut Vec<ModelLaneContextBundleHandoffRecord>) {
    let mut seen = BTreeSet::new();
    rows.retain(|row| seen.insert(row.handoff_id.clone()));
}

fn artifact_matches(row: &ModelLaneContextBundleArtifactBindingRecord, value: &str) -> bool {
    row.artifact_ref == value
        || row.artifact_binding_id == value
        || row.artifact_manifest_ref == value
        || row.artifact_payload_ref == value
        || row.artifact_sha256 == value
        || row.content_hash == value
}

fn message_mentions_lane(row: &ModelLaneMessageRecord, lane_id: &str) -> bool {
    row.from_lane_id == lane_id
        || matches!(&row.to_lane, ModelLaneTarget::Lane(target_lane_id) if target_lane_id == lane_id)
}

fn span_matches(span_id: Option<&str>, actual: &str) -> bool {
    span_id.map_or(true, |expected| expected == actual)
}

fn push_optional_string(refs: &mut BTreeSet<String>, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
        refs.insert(value.to_owned());
    }
}

fn push_optional_json_string(refs: &mut BTreeSet<String>, payload: &Value, key: &str) {
    push_optional_string(refs, payload.get(key).and_then(Value::as_str));
}

fn event_payload_run_id(payload: &Value) -> Option<String> {
    payload
        .get("record")
        .and_then(|record| record.get("run_id"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("run_id").and_then(Value::as_str))
        .map(str::to_owned)
}

fn validate_contiguous_recovery_order(
    run_id: &str,
    events: &[ModelLaneRecoveryEventRecord],
) -> ModelLaneResult<()> {
    for (index, event) in events.iter().enumerate() {
        let expected = index as i64 + 1;
        if event.replay_order_seq != expected {
            let failure = ModelLaneRecoveryFailureKind::EventLedgerSequenceGap;
            return Err(ModelLaneError::InvalidInput(format!(
                "{} {} fenced recovery ordering gap for run_id {run_id}: expected replay_order_seq {expected}, got {}",
                failure.code(),
                failure.as_str(),
                event.replay_order_seq
            )));
        }
    }
    Ok(())
}

fn model_lane_message_has_crdt_authority(message: &NewModelLaneMessage) -> bool {
    message.crdt_update_ref.is_some()
        || message.crdt_base_snapshot_ref.is_some()
        || message.crdt_state_vector.is_some()
        || message.crdt_proposal_ref.is_some()
        || message.crdt_stale_base_ref.is_some()
}

/// Validate one stored CRDT-bearing message from all three immutable roots:
/// the current projection row, its exact MODEL_RESPONSE_RECORDED EventLedger
/// payload, and the historical lease authority captured at admission.

/// Reconcile every durable message projection against the immutable
/// MODEL_RESPONSE_RECORDED event. CRDT messages retain their additional lease
/// validation, while non-CRDT and promoted messages can no longer bypass the
/// EventLedger authority check merely because they carry no CRDT references.

fn ensure_idempotent_input_matches<T>(
    entity: &str,
    idempotency_key: &str,
    existing: &T,
    input: &T,
) -> ModelLaneResult<()>
where
    T: Serialize + PartialEq,
{
    if existing == input {
        return Ok(());
    }
    let existing_hash =
        dexterity_sha256_hex(canonical_json_bytes(&serde_json::to_value(existing)?));
    let input_hash = dexterity_sha256_hex(canonical_json_bytes(&serde_json::to_value(input)?));
    Err(ModelLaneError::IdempotencyConflict(format!(
        "{entity} idempotency_key {idempotency_key} already belongs to semantic_hash {existing_hash}, retry supplied {input_hash}"
    )))
}

fn require_exact_lifecycle_write_scope(
    store: &ModelLaneStore,
) -> ModelLaneResult<ExactResourceScopeAttribution> {
    store.access.require_lifecycle_active()?;
    store
        .write_scope()
        .ok_or_else(|| {
            ModelLaneError::AuthorityDenied(
                "ModelLane lifecycle mutation requires exact owner, Principal, authenticated session, AccessSpace, and workspace write authority"
                    .into(),
            )
        })
        .and_then(|scope| {
            ExactResourceScopeAttribution::try_from_resource_scope(scope).map_err(|_| {
                ModelLaneError::AuthorityDenied(
                    "ModelLane lifecycle mutation requires exact owner, Principal, authenticated session, AccessSpace, and workspace write authority"
                        .into(),
                )
            })
        })
}

fn lane_has_ended(lane: &ModelLaneRecord) -> bool {
    matches!(lane.status, ModelLaneStatus::Completed | ModelLaneStatus::Failed | ModelLaneStatus::Cancelled)
}

/// A terminal lane is a durable lifecycle boundary, not merely a projection
/// hint.  Once its terminal EventLedger row is committed, no new
/// `ModelLaneMessage` may be appended from or to that lane.  Idempotent
/// retries are resolved before this check in `record_message`, so a retry of a
/// pre-terminal message remains safe and does not reopen the stream.
fn ensure_message_lane_is_live(lane: &ModelLaneRecord, direction: &str) -> ModelLaneResult<()> {
    if lane_has_ended(lane) {
        return Err(ModelLaneError::InvalidInput(format!(
            "cannot append ModelLaneMessage for terminal {direction} lane {} ({})",
            lane.lane_id,
            lane.status.as_str()
        )));
    }
    Ok(())
}

fn validate_message_payload_binding_pair(
    message: &NewModelLaneMessage,
    binding: &NewModelLaneContextBundleArtifactBinding,
) -> ModelLaneResult<()> {
    require_equal(
        "binding.run_id",
        &binding.run_id,
        "message.run_id",
        &message.run_id,
    )?;
    require_equal(
        "binding.trace_id",
        &binding.trace_id,
        "message.trace_id",
        &message.trace_id,
    )?;
    require_equal(
        "binding.artifact_ref",
        &binding.artifact_ref,
        "message.payload_ref",
        &message.payload_ref,
    )?;
    require_equal(
        "binding.artifact_payload_ref",
        &binding.artifact_payload_ref,
        "message.payload_ref",
        &message.payload_ref,
    )?;
    require_equal(
        "binding.artifact_sha256",
        &binding.artifact_sha256,
        "message.payload_sha256",
        &message.payload_sha256,
    )?;
    require_equal(
        "binding.content_hash",
        &binding.content_hash,
        "message.payload_sha256",
        &message.payload_sha256,
    )?;
    require_equal(
        "binding.event_ledger_stream_id",
        &binding.event_ledger_stream_id,
        "message.event_ledger_stream_id",
        &message.event_ledger_stream_id,
    )?;
    require_equal(
        "binding.owner_session",
        &binding.owner_session,
        "message.owner_session",
        &message.owner_session,
    )?;

    let message_wp = message.work_packet_id.as_deref().ok_or_else(|| {
        ModelLaneError::InvalidInput(
            "message.work_packet_id is required for an atomic payload binding".into(),
        )
    })?;
    let message_mt = message.micro_task_id.as_deref().ok_or_else(|| {
        ModelLaneError::InvalidInput(
            "message.micro_task_id is required for an atomic payload binding".into(),
        )
    })?;
    let message_board = message.task_board_id.as_deref().ok_or_else(|| {
        ModelLaneError::InvalidInput(
            "message.task_board_id is required for an atomic payload binding".into(),
        )
    })?;
    require_equal(
        "binding.work_packet_id",
        &binding.work_packet_id,
        "message.work_packet_id",
        message_wp,
    )?;
    require_equal(
        "binding.micro_task_id",
        &binding.micro_task_id,
        "message.micro_task_id",
        message_mt,
    )?;
    require_equal(
        "binding.task_board_id",
        &binding.task_board_id,
        "message.task_board_id",
        message_board,
    )?;
    Ok(())
}

/// Rebuild and compare a stored ContextBundle handoff against its source
/// message/lease authority and exact CONTEXT_BUNDLE_RECORDED ledger event.

fn exact_context_bundle_ledger_scope(
    payload: &Value,
    resource_id: &str,
) -> ModelLaneResult<ExactResourceScopeAttribution> {
    let scope = payload.get("resource_scope").ok_or_else(|| {
        crdt_authority_denied(format!(
            "ContextBundle EventLedger payload for {resource_id} has no resource_scope"
        ))
    })?;
    let object = scope.as_object().ok_or_else(|| {
        crdt_authority_denied(format!(
            "ContextBundle EventLedger payload for {resource_id} has malformed resource_scope"
        ))
    })?;
    const EXACT_FIELDS: [&str; 5] = [
        "owner_account_id",
        "actor_principal_id",
        "authenticated_session_id",
        "access_space_id",
        "workspace_id",
    ];
    if object.len() != EXACT_FIELDS.len()
        || EXACT_FIELDS
            .iter()
            .any(|field| !object.contains_key(*field))
    {
        return Err(crdt_authority_denied(format!(
            "ContextBundle EventLedger payload for {resource_id} has malformed resource_scope"
        )));
    }
    serde_json::from_value(scope.clone()).map_err(|_| {
        crdt_authority_denied(format!(
            "ContextBundle EventLedger payload for {resource_id} has malformed resource_scope"
        ))
    })
}

#[derive(Debug, Clone)]
struct PromotionInputResolution {
    denial_reason: Option<ModelLanePromotionDenialReason>,
    current_base_snapshot_ref: Option<String>,
    current_state_vector: Option<String>,
    selected_message_ids: Vec<String>,
}

fn canonicalize_refs(field: &str, refs: &[String]) -> ModelLaneResult<Vec<String>> {
    let mut out = BTreeSet::new();
    for reference in refs {
        require_token(field, reference)?;
        out.insert(reference.clone());
    }
    Ok(out.into_iter().collect())
}

fn require_refs_subset(field: &str, refs: &[String], input_refs: &[String]) -> ModelLaneResult<()> {
    for reference in refs {
        if !input_refs.iter().any(|candidate| candidate == reference) {
            return Err(ModelLaneError::InvalidInput(format!(
                "{field} contains {reference}, which is not present in input_refs"
            )));
        }
    }
    Ok(())
}

fn require_refs_disjoint(
    left_field: &str,
    left: &[String],
    right_field: &str,
    right: &[String],
) -> ModelLaneResult<()> {
    for reference in left {
        if right.iter().any(|candidate| candidate == reference) {
            return Err(ModelLaneError::InvalidInput(format!(
                "{left_field} and {right_field} both contain {reference}"
            )));
        }
    }
    Ok(())
}

fn validate_recovery_checkpoint(input: &NewModelLaneRecoveryCheckpoint) -> ModelLaneResult<()> {
    require_token("checkpoint_id", &input.checkpoint_id)?;
    require_token("run_id", &input.run_id)?;
    if let Some(lane_id) = input.lane_id.as_deref() {
        require_token("lane_id", lane_id)?;
    }
    require_token("session_id", &input.session_id)?;
    require_token("model_session_id", &input.model_session_id)?;
    if input.last_event_ledger_seq <= 0 {
        let failure = ModelLaneRecoveryFailureKind::CorruptCheckpoint;
        return Err(ModelLaneError::InvalidInput(format!(
            "{} {} recovery checkpoint last_event_ledger_seq must be positive",
            failure.code(), failure.as_str(),
        )));
    }
    if let Some(last_message_id) = input.last_message_id.as_deref() {
        require_token("last_message_id", last_message_id)?;
    }
    for payload_ref in &input.open_payload_refs {
        require_token("open_payload_refs[]", payload_ref)?;
    }
    if let Some(lease_id) = input.lease_id.as_deref() {
        require_token("lease_id", lease_id)?;
    }
    require_token("idempotency_scope", &input.idempotency_scope)?;
    if let Some(recovery_event_ref) = input.recovery_event_ref.as_deref() {
        require_token("recovery_event_ref", recovery_event_ref)?;
    }
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("work_packet_id", &input.work_packet_id)?;
    require_token("micro_task_id", &input.micro_task_id)?;
    require_token("task_board_id", &input.task_board_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    parse_utc("created_at_utc", &input.created_at_utc)?;
    if let Some(recovery_hint_ref) = input.recovery_hint_ref.as_deref() {
        require_token("recovery_hint_ref", recovery_hint_ref)?;
    }
    ensure_object_payload("diagnostic_payload", &input.diagnostic_payload)
}

fn validate_recovery_event(input: &NewModelLaneRecoveryEvent) -> ModelLaneResult<()> {
    require_token("recovery_event_id", &input.recovery_event_id)?;
    require_token("run_id", &input.run_id)?;
    if let Some(lane_id) = input.lane_id.as_deref() {
        require_token("lane_id", lane_id)?;
    }
    require_token("trace_id", &input.trace_id)?;
    require_token("span_id", &input.span_id)?;
    if let Some(parent_span_id) = input.parent_span_id.as_deref() {
        require_token("parent_span_id", parent_span_id)?;
    }
    for linked in &input.linked_span_contexts {
        require_token("linked_span_contexts[]", linked)?;
    }
    if let Some(session_id) = input.session_id.as_deref() {
        require_token("session_id", session_id)?;
    }
    if let Some(model_session_id) = input.model_session_id.as_deref() {
        require_token("model_session_id", model_session_id)?;
    }
    if input.replay_order_seq <= 0 {
        return Err(ModelLaneError::InvalidInput(
            "recovery event replay_order_seq must be positive".into(),
        ));
    }
    if input.source_event_ledger_seq.is_some_and(|seq| seq <= 0) {
        return Err(ModelLaneError::InvalidInput(
            "recovery event source_event_ledger_seq must be positive when present".into(),
        ));
    }
    for payload_ref in &input.payload_refs {
        require_token("payload_refs[]", payload_ref)?;
    }
    for artifact_ref in &input.artifact_refs {
        require_token("artifact_refs[]", artifact_ref)?;
    }
    if let Some(crdt_base_snapshot_ref) = input.crdt_base_snapshot_ref.as_deref() {
        require_token("crdt_base_snapshot_ref", crdt_base_snapshot_ref)?;
    }
    if let Some(crdt_state_vector) = input.crdt_state_vector.as_deref() {
        require_token("crdt_state_vector", crdt_state_vector)?;
    }
    if let Some(crdt_stale_base_ref) = input.crdt_stale_base_ref.as_deref() {
        require_token("crdt_stale_base_ref", crdt_stale_base_ref)?;
    }
    if let Some(lease_id) = input.lease_id.as_deref() {
        require_token("lease_id", lease_id)?;
    }
    if let Some(error_code) = input.error_code.as_deref() {
        require_token("error_code", error_code)?;
    }
    require_token("replay_hint", &input.replay_hint)?;
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("work_packet_id", &input.work_packet_id)?;
    require_token("micro_task_id", &input.micro_task_id)?;
    require_token("task_board_id", &input.task_board_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    if let Some(recovery_hint_ref) = input.recovery_hint_ref.as_deref() {
        require_token("recovery_hint_ref", recovery_hint_ref)?;
    }
    ensure_object_payload("diagnostic_payload", &input.diagnostic_payload)
}

fn validate_lane_lease(input: &NewModelLaneLease) -> ModelLaneResult<()> {
    require_token("lease_id", &input.lease_id)?;
    require_token("run_id", &input.run_id)?;
    if let Some(lane_id) = input.lane_id.as_deref() {
        require_token("lane_id", lane_id)?;
    } else if input.scope == ModelLaneLeaseScope::Lane {
        return Err(ModelLaneError::InvalidInput(
            "lane-scoped lease requires lane_id".into(),
        ));
    }
    require_token("scope_ref", &input.scope_ref)?;
    require_token("holder_actor_id", &input.holder_actor_id)?;
    require_token("holder_session_id", &input.holder_session_id)?;
    parse_utc("lease_expires_at_utc", &input.lease_expires_at_utc)?;
    require_token("takeover_policy_ref", &input.takeover_policy_ref)?;
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("work_packet_id", &input.work_packet_id)?;
    require_token("micro_task_id", &input.micro_task_id)?;
    require_token("task_board_id", &input.task_board_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    if let Some(recovery_hint_ref) = input.recovery_hint_ref.as_deref() {
        require_token("recovery_hint_ref", recovery_hint_ref)?;
    }
    ensure_object_payload("diagnostic_payload", &input.diagnostic_payload)
}

fn validate_diagnostic_tier_status(
    input: &NewModelLaneDiagnosticTierStatus,
) -> ModelLaneResult<()> {
    require_token("diagnostic_status_id", &input.diagnostic_status_id)?;
    require_token("behavior_id", &input.behavior_id)?;
    require_token("run_id", &input.run_id)?;
    require_token("reason", &input.reason)?;
    require_token("evidence_ref", &input.evidence_ref)?;
    if input.tier == ModelLaneDiagnosticTier::FlightRecorder
        && input.evidence_ref.starts_with("flight-recorder://")
    {
        return Err(ModelLaneError::InvalidInput(
            "FlightRecorder tier must point at kernel_event_ledger/EventLedger evidence, not a detached flight-recorder-only ref".into(),
        ));
    }
    if let Some(follow_up_ref) = input.follow_up_ref.as_deref() {
        require_token("follow_up_ref", follow_up_ref)?;
    }
    if input.state == ModelLaneDiagnosticTierState::Missing {
        return Err(ModelLaneError::InvalidInput(
            "HBR-INT-009 diagnostic tier status cannot be missing".into(),
        ));
    }
    if input.state == ModelLaneDiagnosticTierState::DeferredWithReason
        && input.follow_up_ref.is_none()
    {
        return Err(ModelLaneError::InvalidInput(
            "deferred diagnostic tier requires follow_up_ref".into(),
        ));
    }
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("work_packet_id", &input.work_packet_id)?;
    require_token("micro_task_id", &input.micro_task_id)?;
    require_token("task_board_id", &input.task_board_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    ensure_object_payload("diagnostic_payload", &input.diagnostic_payload)
}

fn validate_mt_runtime_status(input: &NewModelLaneMtRuntimeStatus) -> ModelLaneResult<()> {
    require_token("mt_status_id", &input.mt_status_id)?;
    require_token("run_id", &input.run_id)?;
    require_token("work_packet_id", &input.work_packet_id)?;
    require_token("micro_task_id", &input.micro_task_id)?;
    require_token("task_board_id", &input.task_board_id)?;
    if let Some(claimed_by_ref) = input.claimed_by_ref.as_deref() {
        require_token("claimed_by_ref", claimed_by_ref)?;
    }
    if let Some(blocker_ref) = input.blocker_ref.as_deref() {
        require_token("blocker_ref", blocker_ref)?;
    }
    if let Some(missing_resource_ref) = input.missing_resource_ref.as_deref() {
        require_token("missing_resource_ref", missing_resource_ref)?;
    }
    if let Some(proof_status_ref) = input.proof_status_ref.as_deref() {
        require_token("proof_status_ref", proof_status_ref)?;
    }
    if let Some(hbr_status_ref) = input.hbr_status_ref.as_deref() {
        require_token("hbr_status_ref", hbr_status_ref)?;
    }
    if let Some(last_recovery_event_ref) = input.last_recovery_event_ref.as_deref() {
        require_token("last_recovery_event_ref", last_recovery_event_ref)?;
    }
    if let Some(last_runtime_status_ref) = input.last_runtime_status_ref.as_deref() {
        require_token("last_runtime_status_ref", last_runtime_status_ref)?;
    }
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    ensure_object_payload("diagnostic_payload", &input.diagnostic_payload)
}

fn validate_cloud_projection_plan(input: &NewModelLaneCloudProjectionPlan) -> ModelLaneResult<()> {
    require_token("projection_plan_id", &input.projection_plan_id)?;
    require_token("run_id", &input.run_id)?;
    require_token("trace_id", &input.trace_id)?;
    validate_cloud_consent_scope_bindings(
        input.consent_scope,
        input.lane_id.as_deref(),
        input.model_session_id.as_deref(),
        input.provider_kind.as_deref(),
        input.requested_model_id.as_deref(),
        &input.target_bindings,
    )?;
    validate_sha256("scope_hash", &input.scope_hash)?;
    validate_sha256("payload_sha256", &input.payload_sha256)?;
    if input.source_artifact_refs.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "ProjectionPlan requires source_artifact_refs".into(),
        ));
    }
    for reference in &input.source_artifact_refs {
        require_token("source_artifact_refs[]", reference)?;
        reject_hidden_provider_ref("source_artifact_refs[]", reference)?;
    }
    require_token("payload_artifact_ref", &input.payload_artifact_ref)?;
    reject_hidden_provider_ref("payload_artifact_ref", &input.payload_artifact_ref)?;
    require_token("redaction_policy_ref", &input.redaction_policy_ref)?;
    require_token("redaction_summary", &input.redaction_summary)?;
    require_token("provider_profile_ref", &input.provider_profile_ref)?;
    if input.fan_out_targets.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "ProjectionPlan requires fan_out_targets".into(),
        ));
    }
    for target in &input.fan_out_targets {
        require_token("fan_out_targets[]", target)?;
    }
    validate_cloud_export_delegation(&input.export_delegation, &input.fan_out_targets)?;
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("work_packet_id", &input.work_packet_id)?;
    require_token("micro_task_id", &input.micro_task_id)?;
    require_token("task_board_id", &input.task_board_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    parse_utc("created_at_utc", &input.created_at_utc)?;
    require_token("user_manual_behavior_ref", &input.user_manual_behavior_ref)?;
    ensure_object_payload("diagnostic_payload", &input.diagnostic_payload)
}

/// HBR-PRIV-007 non-widening gate for the remote/SaaS delegation record.
///
/// The audience is checked as a subset of the plan's disclosed `fan_out_targets`
/// rather than as free text. Subset, not equality, because a plan may legitimately
/// disclose more possible destinations than one projection actually delegates to —
/// but it may never delegate to a destination it never disclosed.
fn validate_cloud_export_delegation(
    delegation: &CloudExportDelegation,
    fan_out_targets: &[String],
) -> ModelLaneResult<()> {
    if delegation.audience_refs.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "export_delegation requires audience_refs".into(),
        ));
    }
    // Duplicates are deliberately NOT rejected. A broadcast plan's fan-out list
    // legitimately repeats one provider endpoint when several lanes target it,
    // and the audience is derived from that list — requiring the audience to be
    // stricter than the list it must be a subset of would be an invented
    // constraint. A repeated destination cannot widen visibility; naming an
    // undisclosed destination can, and that is what is checked below.
    for audience in &delegation.audience_refs {
        require_token("export_delegation.audience_refs[]", audience)?;
        reject_hidden_provider_ref("export_delegation.audience_refs[]", audience)?;
        if !fan_out_targets.iter().any(|target| target == audience) {
            return Err(ModelLaneError::InvalidInput(format!(
                "export_delegation.audience_refs must not widen beyond fan_out_targets: {audience} is not a disclosed fan-out target"
            )));
        }
    }
    validate_account_bound_authority("export_delegation.source_scope", &delegation.source_scope)?;
    if let Some(receipt_ref) = delegation.authorization_receipt_ref.as_deref() {
        require_token("export_delegation.authorization_receipt_ref", receipt_ref)?;
    }
    Ok(())
}

/// Reject an identity that is structurally incapable of naming anybody.
///
/// A nil UUID is the "I had to put something here" value; accepting it would
/// reintroduce the exact failure mode this pillar exists to stop, one layer
/// deeper. An `Unattributed` authority must carry a stable reason so every
/// unattributed row is enumerable by an auditor.
fn validate_account_bound_authority(
    field: &str,
    authority: &AccountBoundAuthority,
) -> ModelLaneResult<()> {
    match authority {
        AccountBoundAuthority::Account {
            owner_account_id,
            actor_principal_id,
            ..
        } => {
            if owner_account_id.as_uuid().is_nil() {
                return Err(ModelLaneError::InvalidInput(format!(
                    "{field}.owner_account_id must not be the nil UUID"
                )));
            }
            if actor_principal_id.as_uuid().is_nil() {
                return Err(ModelLaneError::InvalidInput(format!(
                    "{field}.actor_principal_id must not be the nil UUID"
                )));
            }
            Ok(())
        }
        AccountBoundAuthority::Unattributed { reason } => {
            require_token(&format!("{field}.reason"), reason)
        }
    }
}

/// Refuse an `approved_by_ref` whose identity component is the row's own
/// governance role label — the self-issuance shape
/// `operator://{owner_session}/...` that the operator-chat cloud path used to
/// mint.
///
/// This is deliberately narrow. It rejects the shape that carries zero
/// information (issuer == subject) without pretending that string shape is where
/// authorization lives; the typed `approver` is the actual gate. Scoping it this
/// way also means an honest reference that merely happens to use the `operator://`
/// scheme is untouched, so no real lineage is destroyed to satisfy a lint.
/// A durable authorization record must name the account the store is actually
/// writing as.
///
/// Without this, `approver` would be one more client-asserted value with a nicer
/// type: a caller could stamp any account id it liked into it and the row would
/// look account-bound. The account comes from the store's
/// [`ResourceAccessContext`], which is derived from the request seam
/// (`X-Handshake-Owner-Account` today, an authenticated session after
/// WP-KERNEL-006) — never from the payload.
///
/// A legacy/system store has no write scope, so on that path only an
/// `Unattributed` authority is accepted: an unscoped call site cannot mint an
/// account-bound approval at all.
fn ensure_authority_matches_write_scope(
    field: &str,
    authority: &AccountBoundAuthority,
    access: &ResourceAccessContext,
) -> ModelLaneResult<()> {
    let permitted = AccountBoundAuthority::from_access(access);
    if authority.owner_account_id() != permitted.owner_account_id() {
        return Err(ModelLaneError::AuthorityDenied(format!(
            "CX-MM-007 {field} names an owning account this store is not authorized to write as"
        )));
    }
    Ok(())
}

fn reject_self_minted_approver(approved_by_ref: &str, owner_session: &str) -> ModelLaneResult<()> {
    let Some((_scheme, rest)) = approved_by_ref.split_once("://") else {
        return Ok(());
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if !authority.is_empty() && authority == owner_session.trim() {
        return Err(ModelLaneError::InvalidInput(format!(
            "approved_by_ref {approved_by_ref} is self-issued: its identity component is this row's own owner_session governance role label, which authorizes nothing. Record a typed approver instead."
        )));
    }
    Ok(())
}

fn validate_cloud_consent_receipt(input: &NewModelLaneCloudConsentReceipt) -> ModelLaneResult<()> {
    require_token("consent_receipt_id", &input.consent_receipt_id)?;
    require_token("projection_plan_id", &input.projection_plan_id)?;
    validate_sha256("projection_plan_hash", &input.projection_plan_hash)?;
    require_token("run_id", &input.run_id)?;
    require_token("trace_id", &input.trace_id)?;
    validate_cloud_consent_scope_bindings(
        input.consent_scope,
        input.lane_id.as_deref(),
        input.model_session_id.as_deref(),
        input.provider_kind.as_deref(),
        input.requested_model_id.as_deref(),
        &input.target_bindings,
    )?;
    validate_sha256("scope_hash", &input.scope_hash)?;
    if input.fan_out_targets.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "ConsentReceipt requires fan_out_targets".into(),
        ));
    }
    for target in &input.fan_out_targets {
        require_token("fan_out_targets[]", target)?;
    }
    validate_account_bound_authority("approver", &input.approver)?;
    require_token("approved_by_ref", &input.approved_by_ref)?;
    reject_self_minted_approver(&input.approved_by_ref, &input.owner_session)?;
    parse_utc("approved_at_utc", &input.approved_at_utc)?;
    let valid_from = parse_utc("valid_from_utc", &input.valid_from_utc)?;
    let valid_until = parse_utc("valid_until_utc", &input.valid_until_utc)?;
    if valid_until <= valid_from {
        return Err(ModelLaneError::InvalidInput(
            "valid_until_utc must be after valid_from_utc".into(),
        ));
    }
    if let Some(revoked_at_utc) = input.revoked_at_utc.as_deref() {
        parse_utc("revoked_at_utc", revoked_at_utc)?;
    }
    if input.status == ModelLaneCloudConsentReceiptStatus::Revoked {
        require_optional_token("revocation_ref", input.revocation_ref.as_deref())?;
        let hash = input.revocation_input_hash.as_deref().ok_or_else(|| {
            ModelLaneError::InvalidInput(
                "revoked ConsentReceipt requires revocation_input_hash".into(),
            )
        })?;
        validate_sha256("revocation_input_hash", hash)?;
    } else if input.revocation_input_hash.is_some() {
        return Err(ModelLaneError::InvalidInput(
            "approved ConsentReceipt must not carry revocation_input_hash".into(),
        ));
    }
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("work_packet_id", &input.work_packet_id)?;
    require_token("micro_task_id", &input.micro_task_id)?;
    require_token("task_board_id", &input.task_board_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    parse_utc("created_at_utc", &input.created_at_utc)?;
    require_token("user_manual_behavior_ref", &input.user_manual_behavior_ref)?;
    ensure_object_payload("diagnostic_payload", &input.diagnostic_payload)
}

fn validate_cloud_provider_kind(provider_kind: &str) -> ModelLaneResult<()> {
    require_token("provider_kind", provider_kind)?;
    match provider_kind {
        "openai" | "anthropic" => Ok(()),
        other => Err(ModelLaneError::InvalidInput(format!(
            "cloud provider_kind {other} is not supported by Dexterity cloud consent"
        ))),
    }
}

pub(super) fn canonicalize_cloud_consent_targets(targets: &mut Vec<ModelLaneCloudConsentTargetBinding>) {
    targets.sort_by(|left, right| {
        (
            &left.lane_id,
            &left.model_session_id,
            &left.provider_kind,
            &left.requested_model_id,
            &left.capability_snapshot_ref,
            &left.provider_endpoint_ref,
        )
            .cmp(&(
                &right.lane_id,
                &right.model_session_id,
                &right.provider_kind,
                &right.requested_model_id,
                &right.capability_snapshot_ref,
                &right.provider_endpoint_ref,
            ))
    });
}

fn validate_cloud_consent_scope_bindings(
    scope: ModelLaneCloudConsentScope,
    lane_id: Option<&str>,
    model_session_id: Option<&str>,
    provider_kind: Option<&str>,
    requested_model_id: Option<&str>,
    target_bindings: &[ModelLaneCloudConsentTargetBinding],
) -> ModelLaneResult<()> {
    match scope {
        ModelLaneCloudConsentScope::SingleLane => {
            require_optional_token("lane_id", lane_id)?;
            require_optional_token("model_session_id", model_session_id)?;
            let provider_kind = require_optional_token("provider_kind", provider_kind)?;
            validate_cloud_provider_kind(&provider_kind)?;
            require_optional_token("requested_model_id", requested_model_id)?;
            if !target_bindings.is_empty() {
                return Err(ModelLaneError::InvalidInput(
                    "single_lane cloud consent must not carry broadcast target_bindings".into(),
                ));
            }
        }
        ModelLaneCloudConsentScope::SingleRun => {
            if lane_id.is_some()
                || model_session_id.is_some()
                || provider_kind.is_some()
                || requested_model_id.is_some()
            {
                return Err(ModelLaneError::InvalidInput(
                    "single_run cloud consent must not carry lane-bound identity".into(),
                ));
            }
            // An empty list is not refused here: consents from before the bindings stay readable and revocable.
            // `require_cloud_consent_targets_for_write` refuses it for a new one, and it never admits a launch.
        }
    }

    let mut canonical = target_bindings.to_vec();
    canonicalize_cloud_consent_targets(&mut canonical);
    if canonical != target_bindings {
        return Err(ModelLaneError::InvalidInput(
            "cloud consent target_bindings must be in canonical order".into(),
        ));
    }
    let mut lane_ids = std::collections::BTreeSet::new();
    let mut model_session_ids = std::collections::BTreeSet::new();
    for target in target_bindings {
        require_token("target_bindings[].lane_id", &target.lane_id)?;
        require_token(
            "target_bindings[].model_session_id",
            &target.model_session_id,
        )?;
        validate_cloud_provider_kind(&target.provider_kind)?;
        require_token(
            "target_bindings[].requested_model_id",
            &target.requested_model_id,
        )?;
        require_token(
            "target_bindings[].capability_snapshot_ref",
            &target.capability_snapshot_ref,
        )?;
        require_token(
            "target_bindings[].provider_endpoint_ref",
            &target.provider_endpoint_ref,
        )?;
        if !lane_ids.insert(target.lane_id.as_str())
            || !model_session_ids.insert(target.model_session_id.as_str())
        {
            return Err(ModelLaneError::InvalidInput(
                "cloud consent target_bindings require unique lane_id and model_session_id".into(),
            ));
        }
    }
    Ok(())
}

/// A new SingleRun consent names its lanes. One without any could never admit a launch.
fn require_cloud_consent_targets_for_write(
    scope: ModelLaneCloudConsentScope,
    target_bindings: &[ModelLaneCloudConsentTargetBinding],
) -> ModelLaneResult<()> {
    match scope {
        ModelLaneCloudConsentScope::SingleLane => Ok(()),
        ModelLaneCloudConsentScope::SingleRun if !target_bindings.is_empty() => Ok(()),
        ModelLaneCloudConsentScope::SingleRun => Err(ModelLaneError::InvalidInput(
            "single_run cloud consent requires target_bindings".into(),
        )),
    }
}

fn cloud_consent_target_bindings_hash(
    _scope: ModelLaneCloudConsentScope,
    _target_bindings: &[ModelLaneCloudConsentTargetBinding],
) -> ModelLaneResult<Option<String>> {
    Ok(None)
}

fn cloud_projection_plan_hash(input: &NewModelLaneCloudProjectionPlan) -> ModelLaneResult<String> {
    Ok(dexterity_sha256_hex(canonical_json_bytes(
        &serde_json::to_value(input)?,
    )))
}

fn cloud_consent_receipt_hash(input: &NewModelLaneCloudConsentReceipt) -> ModelLaneResult<String> {
    Ok(dexterity_sha256_hex(canonical_json_bytes(
        &serde_json::to_value(input)?,
    )))
}

fn cloud_consent_revocation_input_hash(
    consent_receipt_id: &str,
    revoked_by_ref: &str,
    reason: &str,
) -> String {
    dexterity_sha256_hex(canonical_json_bytes(&json!({
        "consent_receipt_id": consent_receipt_id,
        "revoked_by_ref": revoked_by_ref,
        "reason": reason,
    })))
}

fn cloud_projection_plan_event_payload(record: &ModelLaneCloudProjectionPlanRecord) -> Value {
    json!({
        "schema_id": "hsk.model_lane_cloud_projection_plan@2",
        "dexterity_kernel": "Dexterity",
        "flight_recorder": "EventLedger",
        "user_manual_behavior_ref": &record.user_manual_behavior_ref,
        "record": record,
    })
}

fn cloud_consent_receipt_event_payload(record: &ModelLaneCloudConsentReceiptRecord) -> Value {
    let mut payload = json!({
        "schema_id": "hsk.model_lane_cloud_consent_receipt@2",
        "dexterity_kernel": "Dexterity",
        "flight_recorder": "EventLedger",
        "user_manual_behavior_ref": &record.user_manual_behavior_ref,
        "record": record,
    });
    if record.status == ModelLaneCloudConsentReceiptStatus::Revoked {
        if let Some(object) = payload.as_object_mut() {
            object.insert("reason_code".into(), json!("CX-MM-007"));
            object.insert("consent_status".into(), json!("CX-MM-007"));
            object.insert(
                "revocation_ref".into(),
                json!(record.revocation_ref.as_deref()),
            );
        }
    }
    payload
}

fn parse_utc(field: &str, value: &str) -> ModelLaneResult<DateTime<Utc>> {
    require_token(field, value)?;
    DateTime::parse_from_rfc3339(value)
        .map(|date| date.with_timezone(&Utc))
        .map_err(|err| ModelLaneError::InvalidInput(format!("{field} must be RFC3339 UTC: {err}")))
}

fn ensure_object_payload(field: &str, payload: &Value) -> ModelLaneResult<()> {
    if payload.is_object() {
        Ok(())
    } else {
        Err(ModelLaneError::InvalidInput(format!(
            "{field} must be a JSON object"
        )))
    }
}

fn required_json_text(payload: &Value, field: &str) -> ModelLaneResult<String> {
    let value = payload
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default();
    require_token(field, value)?;
    Ok(value.to_string())
}

fn require_json_string(payload: &Value, field: &str, expected: &str) -> ModelLaneResult<()> {
    let actual = required_json_text(payload, field)?;
    require_equal(field, &actual, "expected", expected)
}

fn json_string(payload: &Value, field: &str) -> Option<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

fn merge_diagnostic_payload(mut base: Value, overlay: Value) -> Value {
    match (&mut base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                base_map.insert(key, value);
            }
            base
        }
        (_, overlay) => overlay,
    }
}

#[cfg(feature = "test-utils")]
tokio::task_local! {
    static CLOUD_COMPLETION_WITHOUT_WORKSPACE: std::sync::Arc<std::sync::atomic::AtomicBool>;
}

fn is_cloud_lane(input: &NewModelLane) -> bool {
    input.runtime_binding == RuntimeBinding::Cloud
        || matches!(
            input.provider_kind,
            ModelLaneProviderKind::OpenAi | ModelLaneProviderKind::Anthropic
        )
}

/// The reason of a refused lane restart, see [`ModelLaneError::is_launch_grant_refusal`].
const LANE_LAUNCH_GRANT_REFUSED: &str =
    "the grant of the first launch of this lane is withdrawn, expired or not of this login, and no other grant can launch the lane again";

/// See [`ModelLaneError::launch_records_hidden`].
const LAUNCH_RECORDS_HIDDEN: &str =
    "resource authority denied: the stored run or lane of this launch is not visible under its grant";

/// Where [`PAUSED_RUN_LAUNCH`] holds a launch on a stored run.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RunLaunchPauseForTest {
    /// After the check of the first launch grant, before the run is read.
    BeforeRunRead,
    /// After the run was read, before the lane is read.
    BeforeLaneRead,
}

#[cfg(any(test, feature = "test-utils"))]
tokio::task_local! {
    pub(super) static PAUSED_RUN_LAUNCH: (
        RunLaunchPauseForTest,
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    );
}

#[cfg(any(test, feature = "test-utils"))]
async fn pause_run_launch_for_test(at: RunLaunchPauseForTest) {
    if let Ok((chosen, arrived, release)) = PAUSED_RUN_LAUNCH.try_with(Clone::clone) {
        if chosen == at {
            arrived.notify_one();
            release.notified().await;
        }
    }
}

/// The stored lane of a routing stage, see [`ModelLaneStore::routing_stage_lane`].
pub(crate) struct RoutingStageLane {
    pub(crate) lane: ModelLaneRecord,
    pub(crate) cloud: bool,
    /// The Create grant of its first launch, which every later generation needs.
    pub(crate) launch_grant: String,
}

fn is_cloud_lane_record(record: &ModelLaneRecord) -> bool {
    is_cloud_lane(&record.inner)
}

fn reject_hidden_provider_ref(field: &str, reference: &str) -> ModelLaneResult<()> {
    let normalized = reference.trim().to_ascii_lowercase();
    if normalized.starts_with("provider-session://") || normalized.starts_with("provider-memory://")
    {
        return Err(ModelLaneError::InvalidInput(format!(
            "{field} cannot use hidden provider/session memory"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ResolvedModelLaneCrdtAuthority {
    workspace_id: String,
    document_id: String,
    crdt_document_id: String,
    update_id: String,
    update_seq: i64,
    update_sha256: String,
    update_bytes_ref: String,
    actor_id: String,
    actor_kind: String,
    session_id: String,
    trace_id: String,
    state_vector_after: String,
    yjs_state_vector_b64: String,
    replay_metadata: Value,
    snapshot_bytes_ref: String,
    site_id: String,
    materialized_projection_hash: String,
    event_ledger_event_id: String,
}

#[derive(Debug, Clone)]
struct ResolvedModelLaneCrdtLeaseAuthority {
    lease_id: String,
    correlation_id: String,
    scope_kind: String,
    scope_id: String,
    claimed_at_utc: DateTime<Utc>,
    expires_at_utc: DateTime<Utc>,
    admitted_at_utc: DateTime<Utc>,
}

fn decode_surreal_crdt_bytes(
    authority_ref: &str,
    encoded: &str,
    expected_sha256: &str,
) -> ModelLaneResult<Vec<u8>> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| {
            crdt_authority_denied(format!(
                "{authority_ref} has invalid embedded SurrealDB base64 bytes: {error}"
            ))
        })?;
    if dexterity_sha256_hex(&bytes) != expected_sha256 {
        return Err(crdt_authority_denied(format!(
            "{authority_ref} stored bytes do not match its persisted sha256"
        )));
    }
    Update::decode_v1(&bytes).map_err(|error| {
        crdt_authority_denied(format!(
            "{authority_ref} does not decode as a Yjs v1 update: {error}"
        ))
    })?;
    Ok(bytes)
}

pub(crate) fn derive_crdt_proposal_application_evidence(
    proposal: &SurrealModelLaneCrdtProposalRecord, update: &SurrealModelLaneCrdtUpdate,
    snapshot: &SurrealModelLaneCrdtSnapshot, base_history: &[SurrealModelLaneCrdtUpdate],
    scope: &SurrealModelLaneScope, seen: BTreeSet<String>, approval_sequence: i64, update_sequence: i64,
) -> ModelLaneResult<Value> {
        let base_update = base_history.last().ok_or_else(|| crdt_authority_denied("canonical proposal base history is missing"))?;
        validate_surreal_crdt_update_row(base_update, scope)?;
        validate_surreal_crdt_update_row(update, scope)?;
        if !matches!(proposal.review_state.as_str(), "approved" | "promoted") || proposal.decided_event_id.is_none()
            || approval_sequence >= update_sequence || proposal.base_update_seq < 1
            || base_update.update_seq != proposal.base_update_seq || snapshot.covered_update_seq != proposal.base_update_seq
            || base_update.state_vector_after != proposal.base_state_vector || snapshot.state_vector != proposal.base_state_vector
            || proposal.document_id != update.document_id || proposal.crdt_document_id != update.crdt_document_id
            || proposal.actor_id != update.actor_id || proposal.actor_kind != update.actor_kind
            || proposal.session_id != update.session_id || proposal.correlation_id != update.trace_id
            || update.update_seq != proposal.base_update_seq.checked_add(1).ok_or_else(|| crdt_authority_denied("proposal base sequence overflow"))?
            || update.state_vector_before != proposal.base_state_vector {
            return Err(crdt_authority_denied("proposal canonical base/application identity differs"));
        }
        let intent = CanonicalAppendTextIntent::parse(&proposal.proposed_diff)?;
        if dexterity_sha256_hex(&canonical_json_bytes(&proposal.proposed_diff)) != proposal.diff_sha256 {
            return Err(crdt_authority_denied("approved proposal diff hash differs from canonical JSON"));
        }
        let expected = materialize_canonical_crdt_records(
            snapshot, &[], base_update, scope, seen.clone(), Some(&intent.root),
        )?;
        let base_semantics = canonical_append_text_semantics(&expected, &intent.root)?;
        let independently_replayed_base = materialize_proposal_base_history(base_history, scope, &intent.root)?;
        if base_semantics != canonical_append_text_semantics(&independently_replayed_base, &intent.root)?
            || expected.transact().state_vector() != independently_replayed_base.transact().state_vector() {
            return Err(crdt_authority_denied("proposal snapshot differs from complete canonical base update history"));
        }
        let actual = materialize_canonical_crdt_records(
            snapshot, std::slice::from_ref(update), update, scope, seen, Some(&intent.root),
        )?;
        let text = expected.transact().get_text(intent.root.as_str())
            .ok_or_else(|| crdt_authority_denied("approved append_text root is absent"))?;
        {
            let mut transaction = expected.transact_mut();
            let offset = text.len(&transaction);
            text.insert(&mut transaction, offset, &intent.value);
        }
        let expected_semantics = canonical_append_text_semantics(&expected, &intent.root)?;
        let actual_semantics = canonical_append_text_semantics(&actual, &intent.root)?;
        if expected_semantics != actual_semantics {
            return Err(crdt_authority_denied("persisted Yjs update does not realize the approved append_text operation"));
        }
        let evidence = json!({
            "schema_id": "hsk.model_lane_proposal_application@1", "operation": "append_text", "path": [intent.root],
            "proposal_id": proposal.proposal_id, "document_id": proposal.document_id, "crdt_document_id": proposal.crdt_document_id,
            "recorded_event_id": proposal.recorded_event_id, "approval_event_id": proposal.decided_event_id,
            "base_update_id": base_update.update_id, "base_update_seq": proposal.base_update_seq,
            "base_snapshot_id": snapshot.snapshot_id, "base_snapshot_event_id": snapshot.event_ledger_event_id,
            "base_update_event_id": base_update.event_ledger_event_id,
            "update_id": update.update_id, "update_event_id": update.event_ledger_event_id,
            "update_seq": update.update_seq, "approval_event_sequence": approval_sequence, "update_event_sequence": update_sequence,
            "approved_diff_sha256": proposal.diff_sha256,
            "yjs_update_sha256": update.update_sha256,
            "canonical_base_materialization_sha256": dexterity_sha256_hex(&canonical_json_bytes(&base_semantics)),
            "canonical_post_materialization_sha256": dexterity_sha256_hex(&canonical_json_bytes(&actual_semantics)),
        });
    Ok(evidence)
}

fn materialize_proposal_base_history(
    history: &[SurrealModelLaneCrdtUpdate], scope: &SurrealModelLaneScope, root: &str,
) -> ModelLaneResult<Doc> {
    let document = Doc::new();
    document.get_or_insert_text(root);
    let mut vector = KnowledgeStateVectorV1::new();
    let mut seen = BTreeSet::new();
    for (offset, row) in history.iter().enumerate() {
        let bytes = validate_surreal_crdt_update_row(row, scope)?;
        let actor = KnowledgeActorIdV1::parse(&row.actor_id).map_err(|error| crdt_authority_denied(error.to_string()))?;
        let site = derive_knowledge_site_id(&row.workspace_id, &row.crdt_document_id, &actor);
        if row.update_seq != i64::try_from(offset).ok().and_then(|value| value.checked_add(1)).ok_or_else(|| crdt_authority_denied("base history sequence overflow"))?
            || row.state_vector_before != vector.encode() || row.ledger_site_id != site.site_id
            || row.dependency_update_ids.iter().any(|dependency| !seen.contains(dependency)) {
            return Err(crdt_authority_denied("proposal base history has a causal/site/vector gap"));
        }
        vector.increment(&site.site_id);
        if vector.encode() != row.state_vector_after { return Err(crdt_authority_denied("proposal base history vector is not derived")); }
        let decoded = Update::decode_v1(&bytes).map_err(|error| crdt_authority_denied(error.to_string()))?;
        if !decoded.extends(&document.transact().state_vector()) { return Err(crdt_authority_denied("proposal base update does not advance actual Yjs state")); }
        document.transact_mut().apply_update(decoded).map_err(|error| crdt_authority_denied(error.to_string()))?;
        seen.insert(row.update_id.clone());
    }
    let transaction = document.transact();
    if transaction.store().pending_update().is_some() || transaction.store().pending_ds().is_some() {
        return Err(crdt_authority_denied("proposal base history has unresolved Yjs dependencies"));
    }
    drop(transaction);
    Ok(document)
}

struct CanonicalAppendTextIntent { root: String, value: String }

impl CanonicalAppendTextIntent {
    fn parse(value: &Value) -> ModelLaneResult<Self> {
        let object = value.as_object().ok_or_else(|| crdt_authority_denied("approved operation is not an object"))?;
        if object.len() != 3 || object.get("op").and_then(Value::as_str) != Some("append_text") {
            return Err(crdt_authority_denied("unsupported approved proposal operation"));
        }
        let path = object.get("path").and_then(Value::as_array)
            .ok_or_else(|| crdt_authority_denied("approved append_text path is missing"))?;
        let root = path.first().and_then(Value::as_str).filter(|root| !root.trim().is_empty())
            .ok_or_else(|| crdt_authority_denied("approved append_text root is missing"))?;
        if path.len() != 1 { return Err(crdt_authority_denied("approved append_text path is ambiguous")); }
        let text = object.get("value").and_then(Value::as_str)
            .ok_or_else(|| crdt_authority_denied("approved append_text value is not text"))?;
        Ok(Self { root: root.to_owned(), value: text.to_owned() })
    }
}

fn canonical_append_text_semantics(document: &Doc, root: &str) -> ModelLaneResult<Value> {
    let transaction = document.transact();
    let roots: Vec<_> = transaction.root_refs().collect();
    if roots.len() != 1 || roots[0].0 != root || !matches!(&roots[0].1, Out::YText(_)) {
        return Err(crdt_authority_denied("approved append_text requires one unambiguous canonical text root"));
    }
    if transaction.get_map(root).is_some_and(|map| map.len(&transaction) != 0) {
        return Err(crdt_authority_denied("approved text root contains unsupported map state"));
    }
    let text = transaction.get_text(root).ok_or_else(|| crdt_authority_denied("canonical text root is absent"))?;
    for chunk in text.diff(&transaction, |_| ()) {
        if !matches!(chunk.insert, Out::Any(Any::String(_))) || chunk.attributes.is_some() {
            return Err(crdt_authority_denied("approved append_text contains unsupported embedded or formatted state"));
        }
    }
    Ok(json!({ "roots": [{ "name": root, "type": "text", "text": text.get_string(&transaction) }] }))
}

fn materialize_canonical_crdt_records(
    snapshot: &SurrealModelLaneCrdtSnapshot, chain: &[SurrealModelLaneCrdtUpdate],
    update: &SurrealModelLaneCrdtUpdate, scope: &SurrealModelLaneScope,
    mut seen_update_ids: BTreeSet<String>, text_root: Option<&str>,
) -> ModelLaneResult<Doc> {
    let snapshot_ref = &snapshot.snapshot_bytes_ref;
    let update_ref = &update.update_bytes_ref;
    let snapshot_bytes = validate_surreal_crdt_snapshot_row(snapshot, scope)?;
        let mut derived_vector =
            KnowledgeStateVectorV1::parse(&snapshot.state_vector).map_err(|error| {
                crdt_authority_denied(format!(
                    "crdt_base_snapshot_ref {snapshot_ref} has invalid state vector: {error}"
                ))
            })?;
        let materialized = Doc::new();
        if let Some(root) = text_root { materialized.get_or_insert_text(root); }
        let decoded_snapshot = Update::decode_v1(&snapshot_bytes).map_err(|error| {
            crdt_authority_denied(format!(
                "cannot decode base snapshot {snapshot_ref}: {error}"
            ))
        })?;
        materialized
            .transact_mut()
            .apply_update(decoded_snapshot)
            .map_err(|error| {
                crdt_authority_denied(format!(
                    "cannot materialize base snapshot {snapshot_ref}: {error}"
                ))
            })?;
        for (offset, row) in chain.iter().enumerate() {
            let expected_seq =
                snapshot
                    .covered_update_seq
                    .checked_add(i64::try_from(offset).map_err(|_| {
                        crdt_authority_denied("CRDT replay chain offset exceeds i64")
                    })?)
                    .and_then(|value| value.checked_add(1))
                    .ok_or_else(|| crdt_authority_denied("CRDT replay sequence overflows i64"))?;
            if row.update_seq != expected_seq
                || row.workspace_id != update.workspace_id
                || row.document_id != update.document_id
                || row.crdt_document_id != update.crdt_document_id
                || row
                    .dependency_update_ids
                    .iter()
                    .any(|dependency| !seen_update_ids.contains(dependency))
            {
                return Err(crdt_authority_denied(format!(
                    "crdt_update_ref {} has a sequence, entity, or causal dependency mismatch",
                    row.update_bytes_ref
                )));
            }
            let bytes = validate_surreal_crdt_update_row(row, scope)?;
            let actor = KnowledgeActorIdV1::parse(&row.actor_id).map_err(|error| {
                crdt_authority_denied(format!(
                    "crdt_update_ref {} actor_id is invalid: {error}",
                    row.update_bytes_ref
                ))
            })?;
            let site = derive_knowledge_site_id(&row.workspace_id, &row.crdt_document_id, &actor);
            if derived_vector.encode() != row.state_vector_before
                || site.site_id != row.ledger_site_id
            {
                return Err(crdt_authority_denied(format!(
                    "crdt_update_ref {} has stale state or wrong site attribution",
                    row.update_bytes_ref
                )));
            }
            derived_vector.increment(&site.site_id);
            if derived_vector.encode() != row.state_vector_after {
                return Err(crdt_authority_denied(format!(
                    "crdt_update_ref {} state_vector_after is not server-derived",
                    row.update_bytes_ref
                )));
            }
            let decoded = Update::decode_v1(&bytes).map_err(|error| {
                crdt_authority_denied(format!(
                    "crdt_update_ref {} does not decode as Yjs v1: {error}",
                    row.update_bytes_ref
                ))
            })?;
            let before = materialized.transact().state_vector();
            if !decoded.extends(&before) {
                return Err(crdt_authority_denied(format!(
                    "crdt_update_ref {} does not advance persisted Yjs state",
                    row.update_bytes_ref
                )));
            }
            materialized
                .transact_mut()
                .apply_update(decoded)
                .map_err(|error| {
                    crdt_authority_denied(format!(
                        "crdt_update_ref {} cannot be materialized: {error}",
                        row.update_bytes_ref
                    ))
                })?;
            seen_update_ids.insert(row.update_id.clone());
        }
        if derived_vector.encode() != update.state_vector_after
            || (!chain.is_empty() && chain.last().map(|row| &row.update_id) != Some(&update.update_id))
            || (chain.is_empty() && (snapshot.covered_update_seq != update.update_seq
                || !snapshot.promotion_evidence_update_ids.contains(&update.update_id)))
        {
            return Err(crdt_authority_denied(format!(
                "crdt_update_ref {update_ref} is not the terminal authority of its replay chain"
            )));
        }
    let transaction = materialized.transact();
    if transaction.store().pending_update().is_some() || transaction.store().pending_ds().is_some() {
        return Err(crdt_authority_denied("canonical Yjs replay has unresolved dependencies"));
    }
    drop(transaction);
    Ok(materialized)
}

fn validate_surreal_crdt_update_row(
    row: &SurrealModelLaneCrdtUpdate,
    scope: &SurrealModelLaneScope,
) -> ModelLaneResult<Vec<u8>> {
    if row.schema_id != CRDT_UPDATE_RECORD_SCHEMA_ID
        || row.owner_account_id != scope.owner_account_id
        || row.actor_principal_id != scope.actor_principal_id
        || row.authenticated_session_id != scope.authenticated_session_id
        || row.access_space_id != scope.access_space_id
        || row.workspace_id != scope.workspace_id
        || row.storage_authority != "embedded_surrealdb"
        || !row.update_bytes_ref.starts_with("surreal://")
        || row.update_seq <= 0
        || row.replay_encoding != "yjs-update-v1"
        || row.replay_schema_version != "kernel-crdt-update-v1"
        || row.event_ledger_stream_id != format!("knowledge-crdt:{}", row.crdt_document_id)
        || row.ledger_session_run_id != row.session_id
        || row.ledger_event_type != "KNOWLEDGE_CRDT_UPDATE_RECORDED"
        || row.ledger_aggregate_type != "knowledge_crdt_document"
        || row.ledger_aggregate_id != row.crdt_document_id
        || row.ledger_actor_id != row.actor_id
        || row.ledger_correlation_id.as_deref() != Some(row.trace_id.as_str())
        || row.ledger_update_id != row.update_id
        || row.ledger_update_seq != row.update_seq
        || row.ledger_actor_payload_id != row.actor_id
        || row.ledger_update_sha256 != row.update_sha256
        || row.ledger_state_vector_before != row.state_vector_before
        || row.ledger_state_vector_after != row.state_vector_after
        || row.ledger_payload_hash.len() != 64
    {
        return Err(crdt_authority_denied(format!(
            "crdt_update_ref {} disagrees with embedded SurrealDB/EventLedger identity",
            row.update_bytes_ref
        )));
    }
    reconcile_crdt_and_ledger_actor_kind(
        &row.actor_id,
        &row.actor_kind,
        &row.ledger_actor_kind,
        &format!("crdt_update_ref {}", row.update_bytes_ref),
    )?;
    let actor = KnowledgeActorIdV1::parse(&row.actor_id).map_err(|error| {
        crdt_authority_denied(format!(
            "crdt_update_ref {} actor_id is invalid: {error}",
            row.update_bytes_ref
        ))
    })?;
    let site = derive_knowledge_site_id(&row.workspace_id, &row.crdt_document_id, &actor);
    if site.site_id != row.ledger_site_id || row.replay_order_key.trim().is_empty() {
        return Err(crdt_authority_denied(format!(
            "crdt_update_ref {} has invalid site or replay identity",
            row.update_bytes_ref
        )));
    }
    decode_surreal_crdt_bytes(
        &row.update_bytes_ref,
        &row.update_bytes_b64,
        &row.update_sha256,
    )
}

fn validate_surreal_crdt_snapshot_row(
    row: &SurrealModelLaneCrdtSnapshot,
    scope: &SurrealModelLaneScope,
) -> ModelLaneResult<Vec<u8>> {
    if row.schema_id != CRDT_SNAPSHOT_RECORD_SCHEMA_ID
        || row.owner_account_id != scope.owner_account_id
        || row.actor_principal_id != scope.actor_principal_id
        || row.authenticated_session_id != scope.authenticated_session_id
        || row.access_space_id != scope.access_space_id
        || row.workspace_id != scope.workspace_id
        || row.storage_authority != "embedded_surrealdb"
        || !row.snapshot_bytes_ref.starts_with("surreal://")
        || row.covered_update_seq < 0
        || row.event_ledger_stream_id != format!("knowledge-crdt:{}", row.crdt_document_id)
        || row.ledger_event_type != "KNOWLEDGE_CRDT_SNAPSHOT_RECORDED"
        || row.ledger_aggregate_type != "knowledge_crdt_document"
        || row.ledger_aggregate_id != row.crdt_document_id
        || row.ledger_actor_id != row.actor_id
        || row.ledger_document_id != row.document_id
        || row.ledger_state_vector != row.state_vector
        || row.ledger_covered_update_seq != row.covered_update_seq
        || row.ledger_payload_hash.len() != 64
    {
        return Err(crdt_authority_denied(format!(
            "crdt_base_snapshot_ref {} disagrees with embedded SurrealDB/EventLedger identity",
            row.snapshot_bytes_ref
        )));
    }
    reconcile_crdt_and_ledger_actor_kind(
        &row.actor_id,
        &row.actor_kind,
        &row.ledger_actor_kind,
        &format!("crdt_base_snapshot_ref {}", row.snapshot_bytes_ref),
    )?;
    decode_surreal_crdt_bytes(
        &row.snapshot_bytes_ref,
        &row.snapshot_bytes_b64,
        &row.snapshot_sha256,
    )
}

fn crdt_authority_denied(detail: impl Into<String>) -> ModelLaneError {
    ModelLaneError::AuthorityDenied(format!(
        "CX-MM-006 ModelLane CRDT authority resolution failed: {}",
        detail.into()
    ))
}

fn expected_crdt_actor_kind_for_lane(kind: &ModelLaneKind) -> &'static str {
    match kind {
        ModelLaneKind::LocalModel | ModelLaneKind::CliModel | ModelLaneKind::Subagent => {
            "local_model"
        }
        ModelLaneKind::CloudModel => "cloud_model",
        ModelLaneKind::HumanOperator => "operator",
        ModelLaneKind::Validator => "validator",
    }
}

fn crdt_lease_scope_covers_resolved_authority(
    scope_kind: &str,
    scope_id: &str,
    resolved: &ResolvedModelLaneCrdtAuthority,
) -> bool {
    match scope_kind {
        "workspace" => scope_id == resolved.workspace_id,
        // Knowledge rich-document write authority uses the CRDT document ID
        // as its typed document lease scope (see guard_lease_for_write).
        "document" => scope_id == resolved.crdt_document_id,
        _ => false,
    }
}

fn bind_crdt_authority_to_lane(
    message: &NewModelLaneMessage,
    lane: &ModelLaneRecord,
    resolved: &ResolvedModelLaneCrdtAuthority,
    lease: &ResolvedModelLaneCrdtLeaseAuthority,
) -> ModelLaneResult<ModelLaneCrdtAuthorityBinding> {
    let expected_actor_kind = expected_crdt_actor_kind_for_lane(&lane.kind);
    if resolved.actor_kind != expected_actor_kind {
        return Err(crdt_authority_denied(format!(
            "crdt actor_kind {} cannot be attributed to {} lane {}",
            resolved.actor_kind,
            lane.kind.as_str(),
            lane.lane_id
        )));
    }
    if resolved.session_id != lane.session_id && resolved.session_id != lane.model_session_id {
        return Err(crdt_authority_denied(format!(
            "crdt session {} is not owned by source lane {}",
            resolved.session_id, lane.lane_id
        )));
    }
    if !message
        .linked_span_contexts
        .iter()
        .any(|link| link == &resolved.trace_id)
    {
        return Err(crdt_authority_denied(format!(
            "message {} does not link the CRDT trace {}",
            message.message_id, resolved.trace_id
        )));
    }

    Ok(ModelLaneCrdtAuthorityBinding {
        run_id: message.run_id.clone(),
        lane_id: lane.lane_id.clone(),
        lane_session_id: lane.session_id.clone(),
        model_session_id: lane.model_session_id.clone(),
        lane_trace_id: lane.trace_id.clone(),
        crdt_session_id: resolved.session_id.clone(),
        crdt_trace_id: resolved.trace_id.clone(),
        workspace_id: resolved.workspace_id.clone(),
        document_id: resolved.document_id.clone(),
        crdt_document_id: resolved.crdt_document_id.clone(),
        actor_id: resolved.actor_id.clone(),
        actor_kind: resolved.actor_kind.clone(),
        lease_id: lease.lease_id.clone(),
        lease_correlation_id: lease.correlation_id.clone(),
        lease_scope_kind: lease.scope_kind.clone(),
        lease_scope_id: lease.scope_id.clone(),
        lease_claimed_at_utc: lease.claimed_at_utc.clone(),
        lease_expires_at_utc: lease.expires_at_utc.clone(),
        lease_admitted_at_utc: lease.admitted_at_utc.clone(),
        crdt_site_id: resolved.site_id.clone(),
        update_id: resolved.update_id.clone(),
        update_seq: resolved.update_seq,
        update_bytes_ref: resolved.update_bytes_ref.clone(),
        base_snapshot_ref: resolved.snapshot_bytes_ref.clone(),
        state_vector: resolved.state_vector_after.clone(),
        yjs_state_vector_b64: resolved.yjs_state_vector_b64.clone(),
        materialized_projection_hash: resolved.materialized_projection_hash.clone(),
        update_event_ledger_event_id: resolved.event_ledger_event_id.clone(),
        crdt_proposal_ref: message.crdt_proposal_ref.clone(),
    })
}

fn required_event_payload_string(
    payload: &Value,
    field: &str,
    authority_ref: &str,
) -> ModelLaneResult<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            crdt_authority_denied(format!(
                "EventLedger payload for {authority_ref} is missing {field}"
            ))
        })
}

/// Reconcile the CRDT-taxonomy actor recorded on a CRDT authority row
/// (`kernel_crdt_updates` / `kernel_crdt_snapshots`) with the kernel-taxonomy
/// actor recorded on its EventLedger event.
///
/// CRDT authority rows persist `actor.kind().as_str()` (`operator`,
/// `local_model`, `cloud_model`, `validator`, `system`), while every EventLedger
/// event persists `event.actor.actor_kind()`, and `KnowledgeActorIdV1::to_kernel_actor`
/// projects `LocalModel`/`CloudModel` -> `model_adapter` and `Validator` ->
/// `validation_runner`. Comparing the two raw strings denies every model- or
/// validator-authored CRDT update even though the same actor authored both rows.
///
/// This verifies, fail-closed, that (1) the row's CRDT `actor_kind` is exactly
/// the kind encoded by its canonical `actor_id`, and (2) the EventLedger
/// `actor_kind` is exactly the kernel projection of that actor. The caller still
/// cross-checks `actor_id` verbatim between row and event, so actor identity is
/// fully preserved; only the redundant taxonomy label is compared in the correct
/// space.
fn reconcile_crdt_and_ledger_actor_kind(
    crdt_actor_id: &str,
    crdt_actor_kind: &str,
    ledger_actor_kind: &str,
    reference: &str,
) -> ModelLaneResult<()> {
    let actor = KnowledgeActorIdV1::parse(crdt_actor_id).map_err(|error| {
        crdt_authority_denied(format!(
            "{reference} actor_id {crdt_actor_id} is invalid: {error}"
        ))
    })?;
    if actor.kind().as_str() != crdt_actor_kind {
        return Err(crdt_authority_denied(format!(
            "{reference} actor_kind {crdt_actor_kind} does not match canonical actor_id {crdt_actor_id}"
        )));
    }
    let expected_ledger_actor_kind = actor.to_kernel_actor().actor_kind();
    if ledger_actor_kind != expected_ledger_actor_kind {
        return Err(crdt_authority_denied(format!(
            "{reference} EventLedger actor_kind {ledger_actor_kind} does not match kernel projection {expected_ledger_actor_kind} of CRDT actor {crdt_actor_id}"
        )));
    }
    Ok(())
}

fn message_id_from_ref(field: &str, reference: &str) -> ModelLaneResult<String> {
    require_token(field, reference)?;
    let message_id = reference
        .strip_prefix("model-lane-message://")
        .ok_or_else(|| {
            ModelLaneError::InvalidInput(format!(
                "{field} must use model-lane-message://<message_id>"
            ))
        })?;
    require_token(field, message_id)?;
    Ok(message_id.to_string())
}

fn missing_promoted_artifact_binding(input: &NewModelLanePromotionDecision) -> bool {
    input.promoted_artifact_ref.is_none()
        || input.promoted_artifact_sha256.is_none()
        || input.promoted_artifact_version.is_none()
}

fn promotion_state_history(outcome: ModelLanePromotionOutcome) -> Vec<ModelLanePromotionState> {
    match outcome {
        ModelLanePromotionOutcome::Approved => vec![
            ModelLanePromotionState::Advisory,
            ModelLanePromotionState::PromotionRequested,
            ModelLanePromotionState::PendingPolicy,
            ModelLanePromotionState::PendingApproval,
            ModelLanePromotionState::Approved,
            ModelLanePromotionState::Executing,
            ModelLanePromotionState::Executed,
        ],
        ModelLanePromotionOutcome::Denied => vec![
            ModelLanePromotionState::Advisory,
            ModelLanePromotionState::PromotionRequested,
            ModelLanePromotionState::PendingPolicy,
            ModelLanePromotionState::Denied,
        ],
    }
}

fn promotion_canonical_hash_basis(
    input: &NewModelLanePromotionDecision,
    outcome: ModelLanePromotionOutcome,
    final_state: ModelLanePromotionState,
    denial_reason: Option<ModelLanePromotionDenialReason>,
    current_event_ledger_version: Option<i64>,
    current_schema_id: Option<&str>,
    exact_scope: &ExactResourceScopeAttribution,
) -> Value {
    json!({
        "schema_id": "hsk.model_lane_promotion_decision@1",
        "resource_scope": exact_scope,
        "run_id": &input.run_id,
        "trace_id": &input.trace_id,
        "coordinator_session_id": &input.coordinator_session_id,
        "routing_policy": input.routing_policy.as_str(),
        "input_refs": &input.input_refs,
        "selected_input_refs": &input.selected_input_refs,
        "rejected_input_refs": &input.rejected_input_refs,
        "validator_authority_ref": &input.validator_authority_ref,
        "operator_authority_ref": &input.operator_authority_ref,
        "expected_event_ledger": {
            "aggregate_type": &input.expected_event_ledger_aggregate_type,
            "aggregate_id": &input.expected_event_ledger_aggregate_id,
            "version": input.expected_event_ledger_version,
            "current_version": current_event_ledger_version,
        },
        "crdt": {
            "base_snapshot_ref": &input.base_snapshot_ref,
            "current_base_snapshot_ref": &input.current_base_snapshot_ref,
            "state_vector": &input.state_vector,
            "current_state_vector": &input.current_state_vector,
        },
        "schema_guard": {
            "expected_schema_id": &input.schema_id,
            "current_schema_id": current_schema_id,
        },
        "deterministic_tie_break_rule": &input.deterministic_tie_break_rule,
        "promotion_gate_ref": &input.promotion_gate_ref,
        "promotion_receipt_ref": &input.promotion_receipt_ref,
        "promoted_artifact": {
            "ref": &input.promoted_artifact_ref,
            "sha256": &input.promoted_artifact_sha256,
            "version": &input.promoted_artifact_version,
        },
        "direct_authority_mutation_attempt_ref": &input.direct_authority_mutation_attempt_ref,
        "outcome": outcome.as_str(),
        "final_state": final_state.as_str(),
        "denial_reason": denial_reason.map(|reason| reason.as_str()),
    })
}

fn validate_run_memory_pack(memory_pack_ref: &str, memory_pack_hash: &str) -> ModelLaneResult<()> {
    require_token("memory_pack_ref", memory_pack_ref)?;
    validate_sha256("memory_pack_hash", memory_pack_hash)?;
    Ok(())
}

fn validate_run(input: &NewModelLaneRun) -> ModelLaneResult<()> {
    if let Some(snapshot) = input.engine_profile.as_ref() {
        snapshot.validate().map_err(|_| ModelLaneError::InvalidInput("invalid engine profile snapshot".into()))?;
    }
    require_token("run_id", &input.run_id)?;
    require_token("trace_id", &input.trace_id)?;
    require_token("run_span_id", &input.run_span_id)?;
    require_token("coordinator_session_id", &input.coordinator_session_id)?;
    require_token("context_bundle_id", &input.context_bundle_id)?;
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("artifact_namespace", &input.artifact_namespace)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    require_token("replay_order_key", &input.replay_order_key)?;
    let work_packet_id = require_optional_token("work_packet_id", input.work_packet_id.as_deref())?;
    let micro_task_id = require_optional_token("micro_task_id", input.micro_task_id.as_deref())?;
    let task_board_id = require_optional_token("task_board_id", input.task_board_id.as_deref())?;
    validate_run_memory_pack(&input.memory_pack_ref, &input.memory_pack_hash)?;
    require_token("determinism_mode", &input.determinism_mode)?;
    require_token("budget_summary_ref", &input.budget_summary_ref)?;
    require_token("procedural_review_status", &input.procedural_review_status)?;
    if input.candidate_model_ids.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "candidate_model_ids must contain at least one model id".into(),
        ));
    }
    if input.lane_ids.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "lane_ids must contain at least one lane".into(),
        ));
    }
    let locus = validate_locus(input.locus_binding.as_ref(), "run")?;
    validate_locus_common(
        locus,
        &work_packet_id,
        &micro_task_id,
        Some(&task_board_id),
        &input.coordinator_session_id,
        &input.owner_session,
    )?;
    Ok(())
}

fn validate_lane(input: &NewModelLane) -> ModelLaneResult<()> {
    if let Some(snapshot) = input.engine_profile.as_ref() {
        snapshot.validate().map_err(|_| ModelLaneError::InvalidInput("invalid engine profile snapshot".into()))?;
    }
    require_token("lane_id", &input.lane_id)?;
    require_token("run_id", &input.run_id)?;
    require_token("trace_id", &input.trace_id)?;
    require_token("lane_span_id", &input.lane_span_id)?;
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("role", &input.role)?;
    require_token("backend", &input.backend)?;
    require_token("session_id", &input.session_id)?;
    require_token("model_session_id", &input.model_session_id)?;
    require_token("adapter_id", &input.adapter_id)?;
    require_token("owner_session", &input.owner_session)?;
    if input.restart_generation < 0 {
        return Err(ModelLaneError::InvalidInput(
            "restart_generation must be non-negative".into(),
        ));
    }
    let work_packet_id = require_optional_token("work_packet_id", input.work_packet_id.as_deref())?;
    let micro_task_id = require_optional_token("micro_task_id", input.micro_task_id.as_deref())?;
    let task_board_id = require_optional_token("task_board_id", input.task_board_id.as_deref())?;
    validate_lane_runtime_contract(input)?;
    let locus = validate_locus(input.locus_binding.as_ref(), "lane")?;
    validate_locus_common(
        locus,
        &work_packet_id,
        &micro_task_id,
        Some(&task_board_id),
        &locus.coordinator_session_id,
        &input.owner_session,
    )?;
    require_equal(
        "locus.session_id",
        &locus.session_id,
        "lane.session_id",
        &input.session_id,
    )?;
    require_equal(
        "locus.model_session_id",
        &locus.model_session_id,
        "lane.model_session_id",
        &input.model_session_id,
    )?;
    Ok(())
}

fn validate_prepared_launch_pair(
    run: &NewModelLaneRun,
    lane: &NewModelLane,
) -> ModelLaneResult<()> {
    if run.engine_profile != lane.engine_profile {
        return Err(ModelLaneError::InvalidInput("run/lane engine profile mismatch".into()));
    }

    require_equal("lane.run_id", &lane.run_id, "run.run_id", &run.run_id)?;
    if !run.lane_ids.iter().any(|id| id == &lane.lane_id) {
        return Err(ModelLaneError::InvalidInput(format!(
            "run.lane_ids must include lane.lane_id {}",
            lane.lane_id
        )));
    }
    require_equal(
        "lane.trace_id",
        &lane.trace_id,
        "run.trace_id",
        &run.trace_id,
    )?;
    require_equal(
        "lane.event_ledger_stream_id",
        &lane.event_ledger_stream_id,
        "run.event_ledger_stream_id",
        &run.event_ledger_stream_id,
    )?;
    require_equal(
        "lane.owner_session",
        &lane.owner_session,
        "run.owner_session",
        &run.owner_session,
    )?;
    require_equal(
        "lane.work_packet_id",
        lane.work_packet_id.as_deref().unwrap_or(""),
        "run.work_packet_id",
        run.work_packet_id.as_deref().unwrap_or(""),
    )?;
    require_equal(
        "lane.micro_task_id",
        lane.micro_task_id.as_deref().unwrap_or(""),
        "run.micro_task_id",
        run.micro_task_id.as_deref().unwrap_or(""),
    )?;
    require_equal(
        "lane.task_board_id",
        lane.task_board_id.as_deref().unwrap_or(""),
        "run.task_board_id",
        run.task_board_id.as_deref().unwrap_or(""),
    )?;
    Ok(())
}

fn validate_message(input: &NewModelLaneMessage) -> ModelLaneResult<()> {
    require_token("message_id", &input.message_id)?;
    require_token("run_id", &input.run_id)?;
    require_token("trace_id", &input.trace_id)?;
    require_token("message_span_id", &input.message_span_id)?;
    require_token("from_lane_id", &input.from_lane_id)?;
    require_token("payload_ref", &input.payload_ref)?;
    reject_hidden_provider_ref("payload_ref", &input.payload_ref)?;
    validate_sha256("payload_sha256", &input.payload_sha256)?;
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("coordinator_session_id", &input.coordinator_session_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    require_token("replay_order_key", &input.replay_order_key)?;
    require_token("created_at_utc", &input.created_at_utc)?;
    let work_packet_id = require_optional_token("work_packet_id", input.work_packet_id.as_deref())?;
    let micro_task_id = require_optional_token("micro_task_id", input.micro_task_id.as_deref())?;
    let task_board_id = require_optional_token("task_board_id", input.task_board_id.as_deref())?;
    validate_message_trace(input)?;
    validate_message_routing(input)?;
    for (field, value) in [
        ("proposal_ref", input.proposal_ref.as_deref()),
        ("crdt_update_ref", input.crdt_update_ref.as_deref()),
        (
            "crdt_base_snapshot_ref",
            input.crdt_base_snapshot_ref.as_deref(),
        ),
        ("crdt_proposal_ref", input.crdt_proposal_ref.as_deref()),
        ("crdt_stale_base_ref", input.crdt_stale_base_ref.as_deref()),
        (
            "promoted_artifact_ref",
            input.promoted_artifact_ref.as_deref(),
        ),
    ] {
        if let Some(reference) = value {
            reject_hidden_provider_ref(field, reference)?;
        }
    }
    validate_message_authority(input)?;
    let locus = validate_locus(input.locus_binding.as_ref(), "message")?;
    validate_locus_common(
        locus,
        &work_packet_id,
        &micro_task_id,
        Some(&task_board_id),
        &input.coordinator_session_id,
        &input.owner_session,
    )?;
    Ok(())
}

fn validate_promotion_decision(input: &NewModelLanePromotionDecision) -> ModelLaneResult<()> {
    require_token("decision_id", &input.decision_id)?;
    require_token("run_id", &input.run_id)?;
    require_token("trace_id", &input.trace_id)?;
    require_token("decision_span_id", &input.decision_span_id)?;
    require_token("coordinator_session_id", &input.coordinator_session_id)?;
    require_token(
        "expected_event_ledger_aggregate_type",
        &input.expected_event_ledger_aggregate_type,
    )?;
    require_token(
        "expected_event_ledger_aggregate_id",
        &input.expected_event_ledger_aggregate_id,
    )?;
    if input.expected_event_ledger_version <= 0 {
        return Err(ModelLaneError::InvalidInput(
            "expected_event_ledger_version must be positive".into(),
        ));
    }
    require_token("base_snapshot_ref", &input.base_snapshot_ref)?;
    require_token(
        "current_base_snapshot_ref",
        &input.current_base_snapshot_ref,
    )?;
    require_token("state_vector", &input.state_vector)?;
    require_token("current_state_vector", &input.current_state_vector)?;
    require_token("schema_id", &input.schema_id)?;
    require_token(
        "deterministic_tie_break_rule",
        &input.deterministic_tie_break_rule,
    )?;
    require_token("promotion_gate_ref", &input.promotion_gate_ref)?;
    require_optional_token(
        "promotion_receipt_ref",
        input.promotion_receipt_ref.as_deref(),
    )?;
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    require_token("replay_order_key", &input.replay_order_key)?;
    require_token("created_at_utc", &input.created_at_utc)?;
    require_optional_token("work_packet_id", input.work_packet_id.as_deref())?;
    require_optional_token("micro_task_id", input.micro_task_id.as_deref())?;
    require_optional_token("task_board_id", input.task_board_id.as_deref())?;
    require_optional_token("recovery_hint_ref", input.recovery_hint_ref.as_deref())?;
    if let Some(validator_ref) = input.validator_authority_ref.as_deref() {
        require_token("validator_authority_ref", validator_ref)?;
    }
    if let Some(operator_ref) = input.operator_authority_ref.as_deref() {
        require_token("operator_authority_ref", operator_ref)?;
    }
    let routing_authority = super::routing::ModelLaneRoutingAuthority {
        cloud_consent_receipt_ref: input
            .diagnostic_payload
            .get("cloud_consent_receipt_ref")
            .and_then(Value::as_str)
            .map(str::to_string),
        validator_authority_ref: input.validator_authority_ref.clone(),
        operator_authority_ref: input.operator_authority_ref.clone(),
    };
    super::routing::ModelLaneRoutingGraph::for_policy(input.routing_policy)
        .require_authority_contract(&routing_authority)
        .map_err(|error| ModelLaneError::InvalidInput(error.to_string()))?;
    let parent_span_id = require_optional_token("parent_span_id", input.parent_span_id.as_deref())?;
    if parent_span_id == input.decision_span_id {
        return Err(ModelLaneError::InvalidInput(
            "parent_span_id must not equal decision_span_id".into(),
        ));
    }
    if input.linked_span_contexts.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "linked_span_contexts must include at least one span".into(),
        ));
    }
    for linked in &input.linked_span_contexts {
        require_token("linked_span_contexts[]", linked)?;
        if linked == &input.decision_span_id {
            return Err(ModelLaneError::InvalidInput(
                "linked_span_contexts must not include decision_span_id".into(),
            ));
        }
    }
    if input.input_refs.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "input_refs must contain at least one advisory input".into(),
        ));
    }
    if input.selected_input_refs.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "selected_input_refs must contain at least one advisory input".into(),
        ));
    }
    for reference in &input.input_refs {
        require_token("input_refs[]", reference)?;
    }
    for reference in &input.selected_input_refs {
        require_token("selected_input_refs[]", reference)?;
    }
    for reference in &input.rejected_input_refs {
        require_token("rejected_input_refs[]", reference)?;
    }
    if let Some(attempt_ref) = input.direct_authority_mutation_attempt_ref.as_deref() {
        require_token("direct_authority_mutation_attempt_ref", attempt_ref)?;
    }
    if let Some(artifact_ref) = input.promoted_artifact_ref.as_deref() {
        require_token("promoted_artifact_ref", artifact_ref)?;
        reject_hidden_provider_ref("promoted_artifact_ref", artifact_ref)?;
    }
    if let Some(artifact_sha256) = input.promoted_artifact_sha256.as_deref() {
        validate_sha256("promoted_artifact_sha256", artifact_sha256)?;
    }
    if let Some(artifact_version) = input.promoted_artifact_version.as_deref() {
        require_token("promoted_artifact_version", artifact_version)?;
    }
    Ok(())
}

fn validate_context_artifact_content(
    artifact_ref: &str,
    artifact_sha256: &str,
    content_hash: &str,
    artifact_manifest_ref: &str,
    artifact_payload_ref: &str,
    payload_json: &Value,
) -> ModelLaneResult<()> {
    require_token("artifact_ref", artifact_ref)?;
    validate_sha256("artifact_sha256", artifact_sha256)?;
    validate_sha256("content_hash", content_hash)?;
    require_equal(
        "artifact_sha256",
        artifact_sha256,
        "content_hash",
        content_hash,
    )?;
    require_token("artifact_manifest_ref", artifact_manifest_ref)?;
    require_token("artifact_payload_ref", artifact_payload_ref)?;
    require_equal(
        "artifact_ref",
        artifact_ref,
        "artifact_payload_ref",
        artifact_payload_ref,
    )?;
    let payload_hash = dexterity_sha256_hex(canonical_json_bytes(payload_json));
    require_equal(
        "payload_json sha256",
        &payload_hash,
        "content_hash",
        content_hash,
    )?;
    Ok(())
}

fn validate_context_bundle_artifact_binding(
    input: &NewModelLaneContextBundleArtifactBinding,
) -> ModelLaneResult<()> {
    require_token("artifact_binding_id", &input.artifact_binding_id)?;
    require_token("run_id", &input.run_id)?;
    require_token("trace_id", &input.trace_id)?;
    require_token("artifact_kind", &input.artifact_kind)?;
    validate_context_artifact_content(
        &input.artifact_ref, &input.artifact_sha256, &input.content_hash,
        &input.artifact_manifest_ref, &input.artifact_payload_ref, &input.payload_json,
    )?;
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("work_packet_id", &input.work_packet_id)?;
    require_token("micro_task_id", &input.micro_task_id)?;
    require_token("task_board_id", &input.task_board_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    require_token("created_at_utc", &input.created_at_utc)?;
    if !input.diagnostic_payload.is_object() {
        return Err(ModelLaneError::InvalidInput(
            "diagnostic_payload must be a JSON object".into(),
        ));
    }
    Ok(())
}

fn validate_context_bundle_handoff(
    input: &NewModelLaneContextBundleHandoff,
) -> ModelLaneResult<()> {
    require_token("handoff_id", &input.handoff_id)?;
    require_token("context_bundle_id", &input.context_bundle_id)?;
    require_token("run_id", &input.run_id)?;
    require_token("trace_id", &input.trace_id)?;
    require_token("handoff_span_id", &input.handoff_span_id)?;
    require_token("downstream_lane_id", &input.downstream_lane_id)?;
    require_token("source_lane_id", &input.source_lane_id)?;
    require_token("source_message_id", &input.source_message_id)?;
    require_token("artifact_ref", &input.artifact_ref)?;
    validate_sha256("artifact_sha256", &input.artifact_sha256)?;
    validate_sha256("content_hash", &input.content_hash)?;
    require_token("reason_code", &input.reason_code)?;
    if let Some(decision_ref) = input.decision_ref.as_deref() {
        require_token("decision_ref", decision_ref)?;
    }
    if let Some(reviewer_ref) = input.reviewer_ref.as_deref() {
        require_token("reviewer_ref", reviewer_ref)?;
    }
    require_token("replay_hint", &input.replay_hint)?;
    require_token("event_ledger_stream_id", &input.event_ledger_stream_id)?;
    require_token("work_packet_id", &input.work_packet_id)?;
    require_token("micro_task_id", &input.micro_task_id)?;
    require_token("task_board_id", &input.task_board_id)?;
    require_token("owner_session", &input.owner_session)?;
    require_token("idempotency_key", &input.idempotency_key)?;
    require_token("replay_order_key", &input.replay_order_key)?;
    require_token("created_at_utc", &input.created_at_utc)?;
    let expected_context_bundle_id = model_lane_context_bundle_id_for_handoff(input)?;
    require_equal(
        "context_bundle_id",
        &input.context_bundle_id,
        "derived context bundle id",
        &expected_context_bundle_id,
    )?;
    let parent_span_id = require_optional_token("parent_span_id", input.parent_span_id.as_deref())?;
    if parent_span_id == input.handoff_span_id {
        return Err(ModelLaneError::InvalidInput(
            "parent_span_id must not equal handoff_span_id".into(),
        ));
    }
    if input.linked_span_contexts.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "linked_span_contexts must include at least one span".into(),
        ));
    }
    for linked in &input.linked_span_contexts {
        require_token("linked_span_contexts[]", linked)?;
        if linked == &input.handoff_span_id {
            return Err(ModelLaneError::InvalidInput(
                "linked_span_contexts must not include handoff_span_id".into(),
            ));
        }
    }
    if matches!(
        input.selection_state,
        ModelLaneHandoffSelectionState::Selected
            | ModelLaneHandoffSelectionState::Rejected
            | ModelLaneHandoffSelectionState::Superseded
    ) {
        require_optional_token("decision_ref", input.decision_ref.as_deref())?;
        require_optional_token("reviewer_ref", input.reviewer_ref.as_deref())?;
    }
    if !input.diagnostic_payload.is_object() {
        return Err(ModelLaneError::InvalidInput(
            "diagnostic_payload must be a JSON object".into(),
        ));
    }
    if let Some(crdt) = input.crdt_payload.as_ref() {
        validate_crdt_handoff_metadata(crdt)?;
    }
    if input.loom_refs.len() > MAX_CONTEXT_BUNDLE_LOOM_REFS {
        return Err(ModelLaneError::InvalidInput(format!(
            "loom_refs exceeds bounded limit {MAX_CONTEXT_BUNDLE_LOOM_REFS}"
        )));
    }
    for loom_ref in &input.loom_refs {
        validate_loom_handoff_ref(loom_ref)?;
    }
    if input.memory_pack_refs.len() > MAX_CONTEXT_BUNDLE_MEMORY_PACK_REFS {
        return Err(ModelLaneError::InvalidInput(format!(
            "memory_pack_refs exceeds bounded FEMS limit {MAX_CONTEXT_BUNDLE_MEMORY_PACK_REFS}"
        )));
    }
    for memory_pack_ref in &input.memory_pack_refs {
        validate_memory_pack_handoff_ref(memory_pack_ref)?;
    }
    Ok(())
}

fn validate_crdt_handoff_metadata(crdt: &ModelLaneCrdtHandoffMetadata) -> ModelLaneResult<()> {
    require_token("crdt_payload.schema_id", &crdt.schema_id)?;
    if crdt.schema_id != "hsk.model_lane_crdt_payload@1" {
        return Err(ModelLaneError::InvalidInput(
            "crdt_payload.schema_id must be hsk.model_lane_crdt_payload@1".into(),
        ));
    }
    require_token("crdt_payload.document_id", &crdt.document_id)?;
    require_token("crdt_payload.workspace_id", &crdt.workspace_id)?;
    require_token("crdt_payload.actor_id", &crdt.actor_id)?;
    require_token("crdt_payload.actor_kind", &crdt.actor_kind)?;
    require_token("crdt_payload.lane_id", &crdt.lane_id)?;
    require_token("crdt_payload.crdt_site_id", &crdt.crdt_site_id)?;
    if crdt.update_seq <= 0 {
        return Err(ModelLaneError::InvalidInput(
            "crdt_payload.update_seq must be positive".into(),
        ));
    }
    require_token("crdt_payload.update_bytes_ref", &crdt.update_bytes_ref)?;
    validate_sha256("crdt_payload.update_sha256", &crdt.update_sha256)?;
    require_token("crdt_payload.state_vector", &crdt.state_vector)?;
    require_token("crdt_payload.base_snapshot_ref", &crdt.base_snapshot_ref)?;
    validate_sha256(
        "crdt_payload.materialized_projection_hash",
        &crdt.materialized_projection_hash,
    )?;
    if !crdt.replay_metadata.is_object() {
        return Err(ModelLaneError::InvalidInput(
            "crdt_payload.replay_metadata must be a JSON object".into(),
        ));
    }
    let format = crdt
        .replay_metadata
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let yjs_compatible = crdt
        .replay_metadata
        .get("yjs_compatible")
        .and_then(Value::as_bool)
        == Some(true);
    if !yjs_compatible || format != "yjs_update_v1" {
        return Err(ModelLaneError::InvalidInput(
            "crdt_payload.replay_metadata must declare Yjs-compatible format yjs_update_v1".into(),
        ));
    }
    require_token("crdt_payload.promotion_gate_ref", &crdt.promotion_gate_ref)?;
    if let Some(promotion_receipt_ref) = crdt.promotion_receipt_ref.as_deref() {
        require_token("crdt_payload.promotion_receipt_ref", promotion_receipt_ref)?;
    }
    require_token(
        "crdt_payload.validation_runner_ref",
        &crdt.validation_runner_ref,
    )?;
    require_token("crdt_payload.authority_effect", &crdt.authority_effect)?;
    if crdt.authority_effect != "advisory_only" {
        return Err(ModelLaneError::InvalidInput(
            "crdt_payload.authority_effect must be advisory_only before promotion".into(),
        ));
    }
    if crdt.promotion_receipt_ref.is_some() {
        return Err(ModelLaneError::InvalidInput(
            "crdt_payload.promotion_receipt_ref must remain null while authority_effect is advisory_only"
                .into(),
        ));
    }
    Ok(())
}

fn validate_loom_handoff_ref(loom_ref: &ModelLaneLoomHandoffRef) -> ModelLaneResult<()> {
    require_token("loom_ref.workspace_id", &loom_ref.workspace_id)?;
    require_token("loom_ref.block_id", &loom_ref.block_id)?;
    if let Some(source_block_id) = loom_ref.source_block_id.as_deref() {
        require_token("loom_ref.source_block_id", source_block_id)?;
    }
    if let Some(target_block_id) = loom_ref.target_block_id.as_deref() {
        require_token("loom_ref.target_block_id", target_block_id)?;
    }
    if let Some(artifact_ref) = loom_ref.artifact_ref.as_deref() {
        require_token("loom_ref.artifact_ref", artifact_ref)?;
    }
    validate_sha256("loom_ref.content_hash", &loom_ref.content_hash)?;
    require_token("loom_ref.version", &loom_ref.version)?;
    require_token(
        "loom_ref.event_ledger_evidence_ref",
        &loom_ref.event_ledger_evidence_ref,
    )?;
    if !loom_ref
        .event_ledger_evidence_ref
        .starts_with("eventledger://")
    {
        return Err(ModelLaneError::InvalidInput(
            "loom_ref.event_ledger_evidence_ref must use eventledger://".into(),
        ));
    }
    require_token(
        "loom_ref.flight_recorder_evidence_ref",
        &loom_ref.flight_recorder_evidence_ref,
    )?;
    if !loom_ref
        .flight_recorder_evidence_ref
        .starts_with("flight-recorder://")
    {
        return Err(ModelLaneError::InvalidInput(
            "loom_ref.flight_recorder_evidence_ref must use flight-recorder://".into(),
        ));
    }
    Ok(())
}

fn validate_memory_pack_handoff_ref(
    memory_pack: &ModelLaneMemoryPackHandoffRef,
) -> ModelLaneResult<()> {
    require_token("memory_pack_ref", &memory_pack.memory_pack_ref)?;
    if is_hidden_memory_pack_ref(&memory_pack.memory_pack_ref) {
        return Err(ModelLaneError::InvalidInput(
            "MemoryPack handoff cannot use hidden provider/session memory as authority".into(),
        ));
    }
    validate_sha256("memory_pack_hash", &memory_pack.memory_pack_hash)?;
    require_token("memory_pack.scope_tag", &memory_pack.scope_tag)?;
    require_token("memory_pack.review_status", &memory_pack.review_status)?;
    if !matches!(
        memory_pack.review_status.as_str(),
        "reviewed" | "operator_reviewed" | "validator_reviewed"
    ) {
        return Err(ModelLaneError::InvalidInput(
            "MemoryPack handoff requires review_status reviewed, operator_reviewed, or validator_reviewed".into(),
        ));
    }
    require_token("memory_pack.classification", &memory_pack.classification)?;
    if !matches!(
        memory_pack.classification.as_str(),
        "cloud_safe_context" | "local_only_context" | "operator_reviewed_context"
    ) {
        return Err(ModelLaneError::InvalidInput(
            "MemoryPack handoff classification must be cloud_safe_context, local_only_context, or operator_reviewed_context".into(),
        ));
    }
    if let Some(projection_ref) = memory_pack.projection_ref.as_deref() {
        require_token("memory_pack.projection_ref", projection_ref)?;
        if is_hidden_memory_pack_ref(projection_ref) {
            return Err(ModelLaneError::InvalidInput(
                "MemoryPack handoff projection_ref cannot use hidden provider/session memory as authority".into(),
            ));
        }
    }
    require_token("memory_pack.evidence_ref", &memory_pack.evidence_ref)?;
    if !memory_pack.evidence_ref.starts_with("eventledger://")
        && !memory_pack.evidence_ref.starts_with("flight-recorder://")
    {
        return Err(ModelLaneError::InvalidInput(
            "MemoryPack handoff evidence_ref must use eventledger:// or flight-recorder://".into(),
        ));
    }
    Ok(())
}

fn is_hidden_memory_pack_ref(reference: &str) -> bool {
    let normalized = reference.trim().to_ascii_lowercase();
    [
        "hidden://",
        "provider-session://",
        "provider_memory://",
        "session-memory://",
        "chat-history://",
    ]
    .iter()
    .any(|prefix| normalized.starts_with(prefix))
}

fn context_bundle_artifact_binding_hash(
    input: &NewModelLaneContextBundleArtifactBinding,
) -> ModelLaneResult<String> {
    Ok(dexterity_sha256_hex(canonical_json_bytes(
        &context_bundle_artifact_binding_hash_basis(input),
    )))
}

fn context_bundle_artifact_binding_hash_basis(
    input: &NewModelLaneContextBundleArtifactBinding,
) -> Value {
    json!({
        "schema_id": "hsk.model_lane_context_bundle_artifact@1",
        "dexterity_kernel": "Dexterity",
        "run_id": &input.run_id,
        "trace_id": &input.trace_id,
        "artifact_ref": &input.artifact_ref,
        "artifact_sha256": &input.artifact_sha256,
        "content_hash": &input.content_hash,
        "artifact_kind": &input.artifact_kind,
        "artifact_manifest_ref": &input.artifact_manifest_ref,
        "artifact_payload_ref": &input.artifact_payload_ref,
        "payload_json": &input.payload_json,
        "event_ledger_stream_id": &input.event_ledger_stream_id,
        "work_packet_id": &input.work_packet_id,
        "micro_task_id": &input.micro_task_id,
        "task_board_id": &input.task_board_id,
        "owner_session": &input.owner_session,
        "diagnostic_payload": &input.diagnostic_payload,
    })
}

fn build_downstream_context_bundle(
    run_id: &str,
    context_bundle_id: &str,
    downstream_lane_id: &str,
    records: Vec<ModelLaneContextBundleHandoffRecord>,
) -> ModelLaneResult<ModelLaneDownstreamContextBundle> {
    let selected: Vec<_> = records
        .iter()
        .filter(|record| record.selection_state == ModelLaneHandoffSelectionState::Selected)
        .cloned()
        .collect();
    let rejected: Vec<_> = records
        .iter()
        .filter(|record| record.selection_state == ModelLaneHandoffSelectionState::Rejected)
        .cloned()
        .collect();
    let unresolved: Vec<_> = records
        .iter()
        .filter(|record| record.selection_state == ModelLaneHandoffSelectionState::Unresolved)
        .cloned()
        .collect();
    let superseded: Vec<_> = records
        .iter()
        .filter(|record| record.selection_state == ModelLaneHandoffSelectionState::Superseded)
        .cloned()
        .collect();
    let allowed_context = json!({
        "schema_id": "hsk.model_lane_downstream_context_bundle@1",
        "dexterity_kernel": "Dexterity",
        "run_id": run_id,
        "context_bundle_id": context_bundle_id,
        "downstream_lane_id": downstream_lane_id,
        "handoffs": &records,
        "selected": selected,
        "rejected": rejected,
        "unresolved": unresolved,
        "superseded": superseded,
    });
    let context_hash = dexterity_sha256_hex(canonical_json_bytes(&allowed_context));
    Ok(ModelLaneDownstreamContextBundle {
        run_id: run_id.to_string(),
        context_bundle_id: context_bundle_id.to_string(),
        downstream_lane_id: downstream_lane_id.to_string(),
        context_hash,
        allowed_context,
        records,
    })
}

fn context_bundle_identity_hash_basis(input: &NewModelLaneContextBundleHandoff) -> Value {
    json!({
        "schema_id": "hsk.model_lane_context_bundle_identity@1",
        "run_id": &input.run_id,
        "trace_id": &input.trace_id,
        "downstream_lane_id": &input.downstream_lane_id,
        "work_packet_id": &input.work_packet_id,
        "micro_task_id": &input.micro_task_id,
        "task_board_id": &input.task_board_id,
        "owner_session": &input.owner_session,
        "event_ledger_stream_id": &input.event_ledger_stream_id,
    })
}

fn context_bundle_handoff_hash(
    input: &NewModelLaneContextBundleHandoff,
) -> ModelLaneResult<String> {
    let basis = context_bundle_handoff_hash_basis(input);
    Ok(dexterity_sha256_hex(serde_json::to_vec(&basis)?))
}

fn context_bundle_handoff_hash_basis(input: &NewModelLaneContextBundleHandoff) -> Value {
    json!({
        "schema_id": "hsk.model_lane_context_bundle_handoff@1",
        "dexterity_kernel": "Dexterity",
        "context_bundle_id": &input.context_bundle_id,
        "run_id": &input.run_id,
        "trace_id": &input.trace_id,
        "handoff_span_id": &input.handoff_span_id,
        "parent_span_id": &input.parent_span_id,
        "linked_span_contexts": &input.linked_span_contexts,
        "downstream_lane_id": &input.downstream_lane_id,
        "source_lane_id": &input.source_lane_id,
        "source_message_id": &input.source_message_id,
        "artifact_ref": &input.artifact_ref,
        "artifact_sha256": &input.artifact_sha256,
        "content_hash": &input.content_hash,
        "source_kind": input.source_kind.as_str(),
        "authority_state": input.authority_state.as_str(),
        "selection_state": input.selection_state.as_str(),
        "reason_code": &input.reason_code,
        "decision_ref": &input.decision_ref,
        "reviewer_ref": &input.reviewer_ref,
        "replay_hint": &input.replay_hint,
        "crdt_payload": &input.crdt_payload,
        "loom_refs": &input.loom_refs,
        "memory_pack_refs": &input.memory_pack_refs,
        "event_ledger_stream_id": &input.event_ledger_stream_id,
        "work_packet_id": &input.work_packet_id,
        "micro_task_id": &input.micro_task_id,
        "task_board_id": &input.task_board_id,
        "owner_session": &input.owner_session,
        "replay_order_key": &input.replay_order_key,
        "diagnostic_payload": &input.diagnostic_payload,
    })
}

fn validate_locus<'a>(
    locus: Option<&'a ModelLaneLocusBinding>,
    owner_kind: &str,
) -> ModelLaneResult<&'a ModelLaneLocusBinding> {
    let locus = locus.ok_or_else(|| {
        ModelLaneError::InvalidInput(format!("{owner_kind} requires locus_binding_ref"))
    })?;
    require_token("locus.work_packet_id", &locus.work_packet_id)?;
    require_token("locus.micro_task_id", &locus.micro_task_id)?;
    require_optional_token("locus.task_board_id", locus.task_board_id.as_deref())?;
    require_token(
        "locus.coordinator_session_id",
        &locus.coordinator_session_id,
    )?;
    require_token("locus.session_id", &locus.session_id)?;
    require_token("locus.model_session_id", &locus.model_session_id)?;
    require_token("locus.owner_session", &locus.owner_session)?;
    require_token("locus_binding_ref", &locus.locus_binding_ref)?;
    Ok(locus)
}

fn validate_locus_common(
    locus: &ModelLaneLocusBinding,
    work_packet_id: &str,
    micro_task_id: &str,
    task_board_id: Option<&str>,
    coordinator_session_id: &str,
    owner_session: &str,
) -> ModelLaneResult<()> {
    require_equal(
        "locus.work_packet_id",
        &locus.work_packet_id,
        "record.work_packet_id",
        work_packet_id,
    )?;
    require_equal(
        "locus.micro_task_id",
        &locus.micro_task_id,
        "record.micro_task_id",
        micro_task_id,
    )?;
    if let Some(task_board_id) = task_board_id {
        require_equal(
            "locus.task_board_id",
            locus.task_board_id.as_deref().unwrap_or(""),
            "record.task_board_id",
            task_board_id,
        )?;
    }
    require_equal(
        "locus.coordinator_session_id",
        &locus.coordinator_session_id,
        "record.coordinator_session_id",
        coordinator_session_id,
    )?;
    require_equal(
        "locus.owner_session",
        &locus.owner_session,
        "record.owner_session",
        owner_session,
    )
}

fn validate_lane_runtime_contract(input: &NewModelLane) -> ModelLaneResult<()> {
    if input.provider_kind == ModelLaneProviderKind::Other {
        return Err(ModelLaneError::InvalidInput(
            "provider_kind other is not supported by Dexterity".into(),
        ));
    }
    if input.capability_token_ids.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "capability_token_ids must include at least one capability token".into(),
        ));
    }
    require_optional_token(
        "effective_capability_snapshot_ref",
        input.effective_capability_snapshot_ref.as_deref(),
    )?;
    require_optional_token(
        "capability_negotiation_ref",
        input.capability_negotiation_ref.as_deref(),
    )?;
    require_optional_token(
        "provider_feature_profile_ref",
        input.provider_feature_profile_ref.as_deref(),
    )?;
    require_optional_token(
        "requested_execution_policy_ref",
        input.requested_execution_policy_ref.as_deref(),
    )?;
    require_optional_token(
        "effective_execution_policy_ref",
        input.effective_execution_policy_ref.as_deref(),
    )?;
    require_optional_token("cancellation_ref", input.cancellation_ref.as_deref())?;
    require_optional_token("reclaim_policy_ref", input.reclaim_policy_ref.as_deref())?;
    require_optional_token(
        "terminal_status_mapping_ref",
        input.terminal_status_mapping_ref.as_deref(),
    )?;
    if input.tool_gate_decision_refs.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "tool_gate_decision_refs must include at least one ToolGate decision".into(),
        ));
    }
    for decision_ref in &input.tool_gate_decision_refs {
        require_token("tool_gate_decision_refs[]", decision_ref)?;
    }
    let expected = match input.runtime_binding {
        RuntimeBinding::Local => (
            ModelLaneKind::LocalModel,
            LaunchAuthority::ModelRuntime,
            vec![ModelLaneProviderKind::LocalRuntime],
        ),
        RuntimeBinding::Cloud => (
            ModelLaneKind::CloudModel,
            LaunchAuthority::CloudLane,
            vec![
                ModelLaneProviderKind::OpenAi,
                ModelLaneProviderKind::Anthropic,
            ],
        ),
        RuntimeBinding::CliBridge => (
            ModelLaneKind::CliModel,
            LaunchAuthority::CliBridge,
            vec![ModelLaneProviderKind::OfficialCli],
        ),
        RuntimeBinding::Human => (
            ModelLaneKind::HumanOperator,
            LaunchAuthority::Operator,
            vec![ModelLaneProviderKind::Human],
        ),
        RuntimeBinding::Subagent => (
            ModelLaneKind::Subagent,
            LaunchAuthority::SubagentManager,
            vec![ModelLaneProviderKind::Subagent],
        ),
        RuntimeBinding::Validator => (
            ModelLaneKind::Validator,
            LaunchAuthority::ValidatorRunner,
            vec![ModelLaneProviderKind::Validator],
        ),
    };
    if input.kind != expected.0 || input.launch_authority != expected.1 {
        return Err(ModelLaneError::InvalidInput(format!(
            "runtime_binding {:?} does not match kind {:?} and launch_authority {:?}",
            input.runtime_binding, input.kind, input.launch_authority
        )));
    }
    if !expected.2.contains(&input.provider_kind) {
        return Err(ModelLaneError::InvalidInput(format!(
            "provider_kind {:?} is not supported for runtime_binding {:?}",
            input.provider_kind, input.runtime_binding
        )));
    }
    match input.runtime_binding {
        RuntimeBinding::Local | RuntimeBinding::Cloud | RuntimeBinding::CliBridge => {
            if input.process_ownership_ref.is_some() {
                require_optional_token(
                    "process_ownership_ref",
                    input.process_ownership_ref.as_deref(),
                )?;
                if input.no_os_process_reason_ref.is_some() {
                    return Err(ModelLaneError::InvalidInput(
                        "process-backed lanes must not use no_os_process_reason_ref when process_ownership_ref exists".into(),
                    ));
                }
            } else if input.status == ModelLaneStatus::Failed && input.startup_failure_ref.is_some()
            {
                require_optional_token(
                    "no_os_process_reason_ref",
                    input.no_os_process_reason_ref.as_deref(),
                )?;
            } else {
                return Err(ModelLaneError::InvalidInput(
                    "process-backed lanes require process_ownership_ref unless startup failed before OS ownership".into(),
                ));
            }
        }
        RuntimeBinding::Human | RuntimeBinding::Subagent | RuntimeBinding::Validator => {
            require_optional_token(
                "no_os_process_reason_ref",
                input.no_os_process_reason_ref.as_deref(),
            )?;
            if input.process_ownership_ref.is_some() {
                return Err(ModelLaneError::InvalidInput(
                    "no-OS-process lanes must not use process_ownership_ref".into(),
                ));
            }
        }
    }
    if input.runtime_binding == RuntimeBinding::Cloud {
        require_optional_token("projection_plan_ref", input.projection_plan_ref.as_deref())?;
        require_optional_token("consent_receipt_ref", input.consent_receipt_ref.as_deref())?;
    }
    if matches!(
        input.status,
        ModelLaneStatus::Failed | ModelLaneStatus::Cancelled | ModelLaneStatus::Reclaimable
    ) {
        require_optional_token("failstate_code", input.failstate_code.as_deref())?;
        require_optional_token("reason_ref", input.reason_ref.as_deref())?;
    }
    if input.status == ModelLaneStatus::Failed {
        require_optional_token("startup_failure_ref", input.startup_failure_ref.as_deref())?;
    }
    Ok(())
}

fn recovery_for_status(status: &ModelLaneStatus) -> ModelLaneRecoveryState {
    match status {
        ModelLaneStatus::Planned
        | ModelLaneStatus::Ready
        | ModelLaneStatus::Running
        | ModelLaneStatus::Waiting => ModelLaneRecoveryState::Restartable,
        ModelLaneStatus::Failed | ModelLaneStatus::Reclaimable => {
            ModelLaneRecoveryState::Reclaimable
        }
        ModelLaneStatus::Cancelled | ModelLaneStatus::Completed => ModelLaneRecoveryState::Terminal,
    }
}

fn validate_message_trace(input: &NewModelLaneMessage) -> ModelLaneResult<()> {
    let parent_span_id = require_optional_token("parent_span_id", input.parent_span_id.as_deref())?;
    if parent_span_id == input.message_span_id {
        return Err(ModelLaneError::InvalidInput(
            "parent_span_id must not equal message_span_id".into(),
        ));
    }
    if input.linked_span_contexts.is_empty() {
        return Err(ModelLaneError::InvalidInput(
            "linked_span_contexts must include at least one span".into(),
        ));
    }
    for linked in &input.linked_span_contexts {
        require_token("linked_span_contexts[]", linked)?;
        if linked == &input.message_span_id {
            return Err(ModelLaneError::InvalidInput(
                "linked_span_contexts must not include message_span_id".into(),
            ));
        }
    }
    Ok(())
}

fn validate_message_routing(input: &NewModelLaneMessage) -> ModelLaneResult<()> {
    if let ModelLaneTarget::Lane(lane_id) = &input.to_lane {
        require_token("to_lane.lane_id", lane_id)?;
    }
    let routing = input
        .routing
        .as_ref()
        .ok_or_else(|| ModelLaneError::InvalidInput("routing metadata is required".into()))?;
    require_token("routing.target_role", &routing.target_role)?;
    require_token("routing.target_session", &routing.target_session)?;
    require_token("routing.correlation_id", &routing.correlation_id)?;
    if let Some(ack_for) = routing.ack_for.as_deref() {
        require_token("routing.ack_for", ack_for)?;
    }
    Ok(())
}

fn validate_message_authority(input: &NewModelLaneMessage) -> ModelLaneResult<()> {
    // Cheap pre-write CRDT posture validation. The authoritative durable
    // completeness + resolution gate is the guarded Surreal message mutation
    // (durable, fail-closed): it requires base_snapshot + state_vector when an
    // update ref is present, denies any partial CRDT metadata that lacks an
    // update ref, denies update_ref + stale_base together, and — for Proposal
    // kind — requires a persisted crdt_proposal_ref. This sync layer must NOT
    // shadow those specific denials with a generic "field is required" error.
    //
    // Per MT-002 acceptance the CRDT fields are carried "as applicable", NOT all
    // five unconditionally. The prior code required proposal_ref + all four
    // crdt_* fields whenever ANY was set, which (a) made a Proposal's kind-aware
    // proposal-ref rule dead code and (b) made every CRDT-bearing message
    // unsatisfiable, since at the time no proposal row could be minted whose
    // applied_update_sha256 equalled a Yjs-update hash. WP-1 MT-018 removed that
    // second blocker at its source: `applied_update_sha256` is the approved-DIFF
    // hash and is cross-checked against the proposal's own `diff_sha256`, while
    // Yjs update identity is carried by `applied_update_id`, so the Proposal-kind
    // CRDT path is now genuinely admissible. proposal_ref is required
    // by AUTHORITY STATE (PromotionCandidate/Promoted) below, never by CRDT.
    //
    // Fail-closed is preserved: every field that IS present must be a valid
    // non-empty token, and when a concrete update ref is present its base
    // snapshot + state vector are required here too (matching the durable gate).
    if let Some(proposal_ref) = input.proposal_ref.as_deref() {
        require_token("proposal_ref", proposal_ref)?;
    }
    if let Some(update_ref) = input.crdt_update_ref.as_deref() {
        require_token("crdt_update_ref", update_ref)?;
        let base_snapshot = input.crdt_base_snapshot_ref.as_deref().ok_or_else(|| {
            ModelLaneError::InvalidInput("crdt_base_snapshot_ref is required".into())
        })?;
        require_token("crdt_base_snapshot_ref", base_snapshot)?;
        let state_vector = input
            .crdt_state_vector
            .as_deref()
            .ok_or_else(|| ModelLaneError::InvalidInput("crdt_state_vector is required".into()))?;
        require_token("crdt_state_vector", state_vector)?;
    } else {
        if let Some(base_snapshot) = input.crdt_base_snapshot_ref.as_deref() {
            require_token("crdt_base_snapshot_ref", base_snapshot)?;
        }
        if let Some(state_vector) = input.crdt_state_vector.as_deref() {
            require_token("crdt_state_vector", state_vector)?;
        }
    }
    if let Some(proposal_ref) = input.crdt_proposal_ref.as_deref() {
        require_token("crdt_proposal_ref", proposal_ref)?;
    }
    if let Some(stale_base) = input.crdt_stale_base_ref.as_deref() {
        require_token("crdt_stale_base_ref", stale_base)?;
    }
    if matches!(
        input.kind,
        ModelLaneMessageKind::ToolRequest | ModelLaneMessageKind::ToolResult
    ) && input.tool_gate_decision_refs.is_empty()
    {
        return Err(ModelLaneError::InvalidInput(
            "tool messages require tool_gate_decision_refs".into(),
        ));
    }
    match input.authority {
        ModelLaneAuthority::Advisory => Ok(()),
        ModelLaneAuthority::PromotionCandidate => {
            require_optional_token("proposal_ref", input.proposal_ref.as_deref())?;
            require_optional_token("promotion_gate_ref", input.promotion_gate_ref.as_deref())?;
            Ok(())
        }
        ModelLaneAuthority::Promoted => {
            require_optional_token(
                "promotion_decision_id",
                input.promotion_decision_id.as_deref(),
            )
            .map_err(|_| {
                ModelLaneError::InvalidInput(
                    "Promoted ModelLaneMessage requires approved PromotionGate resolution: promotion_decision_id is required"
                        .into(),
                )
            })?;
            require_optional_token("promotion_gate_ref", input.promotion_gate_ref.as_deref())
                .map_err(|_| {
                    ModelLaneError::InvalidInput(
                        "Promoted ModelLaneMessage requires approved PromotionGate resolution: promotion_gate_ref is required"
                            .into(),
                    )
                })?;
            require_optional_token(
                "promotion_receipt_ref",
                input.promotion_receipt_ref.as_deref(),
            )
            .map_err(|_| {
                ModelLaneError::InvalidInput(
                    "Promoted ModelLaneMessage requires approved PromotionGate resolution: promotion_receipt_ref is required"
                        .into(),
                )
            })?;
            require_optional_token(
                "promoted_artifact_ref",
                input.promoted_artifact_ref.as_deref(),
            )
            .map_err(|_| {
                ModelLaneError::InvalidInput(
                    "Promoted ModelLaneMessage requires approved PromotionGate resolution: promoted_artifact_ref is required"
                        .into(),
                )
            })?;
            validate_sha256(
                "promoted_artifact_sha256",
                require_optional_token(
                    "promoted_artifact_sha256",
                    input.promoted_artifact_sha256.as_deref(),
                )?
                .as_str(),
            )?;
            require_optional_token(
                "promoted_artifact_version",
                input.promoted_artifact_version.as_deref(),
            )
            .map_err(|_| {
                ModelLaneError::InvalidInput(
                    "Promoted ModelLaneMessage requires approved PromotionGate resolution: promoted_artifact_version is required"
                        .into(),
                )
            })?;
            Ok(())
        }
        ModelLaneAuthority::OperatorDecision => {
            require_optional_token(
                "operator_decision_ref",
                input.operator_decision_ref.as_deref(),
            )?;
            Ok(())
        }
        ModelLaneAuthority::ValidatorVerdict => {
            require_optional_token(
                "validator_verdict_ref",
                input.validator_verdict_ref.as_deref(),
            )?;
            Ok(())
        }
    }
}

fn require_token(field: &str, value: &str) -> ModelLaneResult<()> {
    if value.trim().is_empty() {
        return Err(ModelLaneError::InvalidInput(format!("{field} is required")));
    }
    if value.len() > 512 {
        return Err(ModelLaneError::InvalidInput(format!(
            "{field} exceeds 512 bytes"
        )));
    }
    Ok(())
}

fn require_optional_token(field: &str, value: Option<&str>) -> ModelLaneResult<String> {
    let value =
        value.ok_or_else(|| ModelLaneError::InvalidInput(format!("{field} is required")))?;
    require_token(field, value)?;
    Ok(value.to_string())
}

fn require_equal(
    left_field: &str,
    left: &str,
    right_field: &str,
    right: &str,
) -> ModelLaneResult<()> {
    if left == right {
        return Ok(());
    }
    Err(ModelLaneError::InvalidInput(format!(
        "{left_field} must match {right_field}"
    )))
}

fn validate_sha256(field: &str, value: &str) -> ModelLaneResult<()> {
    if value.len() == 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    {
        return Ok(());
    }
    Err(ModelLaneError::InvalidInput(format!(
        "{field} must be lowercase sha256 hex"
    )))
}

impl ModelLaneStore {
    pub(crate) async fn designate_validator_runner_from_original_association(
    &self,
    issuance: &mut crate::storage::surreal::resource_authority::ValidatorAssociationIssuanceHandle,
    request: WorkspaceValidatorRunnerDesignationRequest,
    producer: std::sync::Arc<super::coordinator::ValidatorProducerKey>,
) -> Result<WorkspaceValidatorRunnerDesignationRecord,
    crate::storage::surreal::resource_authority::ValidatorAssociationRetainedFailure> {
    self.access().authorize_exact_request(&request.scope)
        .map_err(|error| issuance.retain_scope_failure(error))?;
    match issuance.complete_original_designation(request, producer).await? {
        WorkspaceOwnerActionResult::RunnerDesignation { request, event, content_hash } =>
            Ok(WorkspaceValidatorRunnerDesignationRecord { request, event, content_hash }),
        _ => Err(issuance.retain_public_authority_failure(
            crate::storage::surreal::resource_authority::ResourceAuthorityError::InvalidInput("association designation result kind differs"))),
    }
}
}

/// Owned proof of the atomic pre-runtime run/admission/audit commit. Not cloneable.
pub(crate) struct PreparedOperatorChatProfileV1 {
    admission: OperatorChatLaunchAdmissionV1,
    run: ModelLaneRunRecord,
    audit: ModelLaneSelectionAuditRecord,
    generation: i64,
    status: &'static str,
}
impl PreparedOperatorChatProfileV1 {
    pub(crate) fn run(&self) -> &ModelLaneRunRecord { &self.run }
    pub(crate) fn audit(&self) -> &ModelLaneSelectionAuditRecord { &self.audit }
    pub(crate) fn status(&self) -> &'static str { self.status }
}

#[derive(Serialize)]
struct OperatorChatAdmissionTransitionV1<'a> {
    operation_id: uuid::Uuid,
    transition_id: String,
    admission_id: &'a str,
    run_id: &'a str,
    event_ledger_stream_id: &'a str,
    original_request_sha256: &'a str,
    original_selection_sha256: &'a str,
    engine_profile: &'a crate::model_runtime::EngineProfileSnapshotV1,
    before: OperatorChatAdmissionStateV1,
    after: OperatorChatAdmissionStateV1,
    attached_lane_event_id: Option<&'a str>,
}
#[derive(Serialize)]
struct OperatorChatAdmissionStateV1 { generation: i64, status: &'static str }

impl ModelLaneStore {
    pub(crate) async fn prepare_operator_chat_profile(
        &self,
        request: &SpawnRequest,
        selection: &super::operator_chat::OperatorChatSelection,
        scope: &super::resource_scope::ExactResourceScopeAttribution,
        expires_at_utc: chrono::DateTime<chrono::Utc>,
        operation_id: uuid::Uuid,
        original_owner: std::sync::Arc<dyn std::any::Any + Send + Sync>,
    ) -> ModelLaneResult<PreparedOperatorChatProfileV1> {
        self.access.authorize_exact_request(scope)?;
        if !matches!(crate::storage::surreal::current_record_user_scope().map(|authority| authority.action),
            Some(crate::storage::surreal::resource_authority::ResourceAction::Create)) {
            return Err(ModelLaneError::AuthorityDenied("ordinary profile admission requires its original authenticated Create".into()));
        }
        let admission = OperatorChatLaunchAdmissionV1::from_original(request, selection, scope, expires_at_utc, operation_id)?;
        let audit = ModelLaneSelectionAuditRecord {
            inner: NewModelLaneSelectionAudit {
                audit_id: format!("profile-selection:{}", admission.run_id), run_id: admission.run_id.clone(),
                selected_model_id: admission.engine_profile.profile.model.id.clone(),
                actor_ref: format!("principal://{}", scope.actor_principal_id),
                reason: "operator_chat_launch_selection".to_owned(),
                selection_context: json!({
                    "engine_profile": admission.engine_profile,
                    "session_declaration": admission.session_declaration,
                    "original_request_sha256": admission.original_request_sha256,
                    "original_selection_sha256": admission.original_selection_sha256,
                }),
                event_ledger_stream_id: admission.event_ledger_stream_id.clone(),
                work_packet_id: admission.run.work_packet_id.clone().ok_or_else(|| ModelLaneError::AuthorityDenied("profile admission work packet is absent".into()))?,
                micro_task_id: admission.run.micro_task_id.clone().ok_or_else(|| ModelLaneError::AuthorityDenied("profile admission microtask is absent".into()))?,
                task_board_id: admission.run.task_board_id.clone().ok_or_else(|| ModelLaneError::AuthorityDenied("profile admission task board is absent".into()))?,
                owner_session: admission.run.owner_session.clone(),
                idempotency_key: format!("profile-selection:{}", admission.run_id),
                created_at_utc: chrono::Utc::now().to_rfc3339(),
            },
            event_ledger_event_id: String::new(), event_ledger_seq: 0, event_stream_version: 0, transaction_seq: 0,
        };
        crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::ProfileAdmissionCreate, async {
                let write_scope = self.surreal_write_scope("ordinary profile admission")?;
                let writes = [
                    profile_admission_write(SurrealRecordKind::Run, &admission.run_id, &admission.run_id,
                        &admission.run.idempotency_key, "hsk.model_lane_run@1", &admission.run, &write_scope)?,
                    profile_admission_write(SurrealRecordKind::LaunchAdmission, &admission.run_id, &admission.run_id,
                        &format!("profile-admission:{}", admission.run_id), "hsk.operator_chat_launch_admission@1", &admission, &write_scope)?,
                    profile_admission_write(SurrealRecordKind::SelectionAudit, &audit.audit_id, &admission.run_id,
                        &audit.idempotency_key, "hsk.model_lane_selection_audit@1", &audit, &write_scope)?,
                ];
                let provider = self.provider().await?;
                let rows = provider.stage_profile_admission_atomic(writes, &write_scope, operation_id, original_owner).await?;
                let [run_row, admission_row, audit_row] = rows.as_slice() else {
                    return Err(ModelLaneError::AuthorityDenied("profile admission triplet is incomplete".into()));
                };
                provider.validate_event_link(SurrealRecordKind::Run, run_row, &write_scope).await?;
                provider.validate_event_link(SurrealRecordKind::LaunchAdmission, admission_row, &write_scope).await?;
                provider.validate_event_link(SurrealRecordKind::SelectionAudit, audit_row, &write_scope).await?;
                let run = surreal_run_record(run_row.clone())?;
                let audit = surreal_selection_audit_record(audit_row.clone())?;
                if run.inner != admission.run || audit.inner.selection_context.get("engine_profile") != Some(&serde_json::to_value(&admission.engine_profile)?) {
                    return Err(ModelLaneError::AuthorityDenied("profile admission committed binding differs".into()));
                }
                Ok(PreparedOperatorChatProfileV1 { admission, run, audit, generation: 1, status: "staged" })
            },
        ).await
    }

    pub(crate) async fn transition_operator_chat_profile(
        &self,
        prepared: &mut PreparedOperatorChatProfileV1,
        request: &SpawnRequest,
        selection: &super::operator_chat::OperatorChatSelection,
        scope: &super::resource_scope::ExactResourceScopeAttribution,
        next_status: &'static str,
        attached_lane_event_id: Option<&str>,
        operation_id: uuid::Uuid,
        original_owner: std::sync::Arc<dyn std::any::Any + Send + Sync>,
    ) -> ModelLaneResult<()> {
        self.access.authorize_exact_request(scope)?;
        // Expiry/cancellation can close their own immutable origin after its deadline;
        // consumption must still validate the original fixed expiry.
        if next_status == "consumed" { prepared.admission.validate_original(request, selection, scope)?; }
        else if prepared.admission.scope != *scope || prepared.admission.original_request != serde_json::to_value(request)?
            || prepared.admission.original_selection != serde_json::to_value(selection)? {
            return Err(ModelLaneError::AuthorityDenied("profile admission terminal binding differs".into()));
        }
        let allowed = (prepared.status == "staged" && matches!(next_status, "consumed" | "abandoned" | "failed" | "cancelled" | "expired"))
            || (prepared.status == "consumed" && matches!(next_status, "runtime_attached" | "failed" | "cancelled" | "expired"));
        if !allowed { return Err(ModelLaneError::AuthorityDenied("profile admission is already consumed or closed".into())); }
        let next_generation = prepared.generation.checked_add(1)
            .ok_or_else(|| ModelLaneError::AuthorityDenied("profile admission generation exhausted".into()))?;
        if operation_id != prepared.admission.operation_id {
            return Err(ModelLaneError::AuthorityDenied("profile admission operation identity differs".into()));
        }
        let transition = OperatorChatAdmissionTransitionV1 {
            operation_id,
            transition_id: format!("{}:{next_generation}", prepared.admission.run_id),
            admission_id: &prepared.admission.run_id, run_id: &prepared.admission.run_id,
            event_ledger_stream_id: &prepared.admission.event_ledger_stream_id,
            original_request_sha256: &prepared.admission.original_request_sha256,
            original_selection_sha256: &prepared.admission.original_selection_sha256,
            engine_profile: &prepared.admission.engine_profile,
            before: OperatorChatAdmissionStateV1 { generation: prepared.generation, status: prepared.status },
            after: OperatorChatAdmissionStateV1 { generation: next_generation, status: next_status },
            attached_lane_event_id,
        };
        let purpose = if matches!(next_status, "expired" | "cancelled" | "failed") {
            crate::storage::surreal::ContextCoordinationPurpose::ProfileAdmissionFinalization
        } else { crate::storage::surreal::ContextCoordinationPurpose::ProfileAdmissionTransition };
        crate::storage::surreal::with_model_lane_operation(purpose, async {
                let write_scope = self.surreal_write_scope("ordinary profile admission transition")?;
                let write = profile_admission_write(SurrealRecordKind::LaunchAdmissionTransition,
                    &transition.transition_id, transition.run_id, &transition.transition_id,
                    "hsk.operator_chat_launch_admission_transition@1", &transition, &write_scope)?;
                self.provider().await?.transition_profile_admission_atomic(
                    &write_scope, &prepared.admission.run_id, serde_json::to_string(&prepared.admission)?,
                    prepared.generation, prepared.status, next_status, write, operation_id, original_owner,
                ).await?;
                Ok::<_, ModelLaneError>(())
            },
        ).await?;
        prepared.generation = next_generation;
        prepared.status = next_status;
        Ok(())
    }
}

fn profile_admission_write<T: Serialize>(
    kind: SurrealRecordKind, aggregate_id: &str, run_id: &str, idempotency_key: &str,
    schema_id: &str, record: &T, scope: &SurrealModelLaneScope,
) -> ModelLaneResult<SurrealModelLaneWrite> {
    let value = serde_json::to_value(record)?;
    let stream = value.get("event_ledger_stream_id").and_then(Value::as_str)
        .ok_or_else(|| ModelLaneError::AuthorityDenied("profile admission has no canonical stream".into()))?;
    Ok(SurrealModelLaneWrite {
        kind, aggregate_id: aggregate_id.to_owned(), run_id: run_id.to_owned(),
        event_ledger_stream_id: Some(stream.to_owned()), idempotency_key: idempotency_key.to_owned(),
        record_json: serde_json::to_string(record)?, search_terms: Vec::new(),
        event_payload_json: scoped_surreal_event_payload(schema_id, record, scope)?,
    })
}

#[cfg(all(test, feature = "test-utils", feature = "surreal-test-support"))]
pub(super) mod revocation_purpose_tests {
    //! R172-25 wrong-purpose companion. `CloudModelLaneStore::put_immutable` maps a consent revocation
    //! to the `CloudConsentRevocation` purpose and must refuse it under any other purpose, even inside
    //! a genuinely authenticated, same-storage protected transaction of the same Workspace Update.
    //! The act runs through `with_authenticated_transaction` under the unrelated but admissible
    //! `ProfileSessionWrite` purpose; `with_cloud_authority_transaction` is deliberately NOT used, because
    //! it rejects `ProfileSessionWrite` before the callback and would make this a false positive.
    use super::*;
    use crate::capabilities::CapabilityRegistry;
    use crate::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind};
    use crate::storage::surreal::{ContextCoordinationPurpose, ProjectedRow, RowFilter};
    use crate::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
    use futures::FutureExt;
    use surrealdb::types::SurrealValue;

    const RUN: &str = "r172-25-wrong-purpose-run";
    const LANE: &str = "r172-25-wrong-purpose-lane";
    const WP_ID: &str = "WP-KERNEL-012";
    const MT_ID: &str = "MT-172";
    const OWNER: &str = "KERNEL_BUILDER-MT172";
    const MANUAL: &str = "usermanual://model-lane-cloud-projection-consent#launch";
    const MODEL: &str = "model://dexterity/byok_cloud/gpt-4o-mini";
    /// Reads the original-operation bindings the transaction facade injects into every query.
    const PURPOSE_WITNESS: &str = "RETURN { purpose: $wp012_original_purpose, action: $wp012_original_action, \
        workspace: $wp012_original_workspace, subject_kind: $wp012_original_subject_kind, \
        subject_id: $wp012_original_subject_id };";
    /// Every table a cloud consent revocation writes, plus the lane authority it would terminate.
    const WITNESSED_TABLES: [&str; 4] = [
        "model_lane_cloud_authority",
        "model_lane_cloud_event_ledger",
        "kernel_event_ledger",
        "model_lane_authority",
    ];

    #[derive(Debug, SurrealValue)]
    struct PurposeWitness {
        purpose: Option<String>,
        action: Option<String>,
        workspace: Option<String>,
        subject_kind: Option<String>,
        subject_id: Option<String>,
    }

    fn projection_id() -> String {
        format!("cloud-projection-plan://{RUN}/{LANE}")
    }

    fn receipt_id() -> String {
        format!("cloud-consent-receipt://{RUN}/{LANE}")
    }

    fn model_session_id() -> String {
        format!("model-session-{LANE}")
    }

    fn stream_id() -> String {
        format!("mlane-stream-{RUN}")
    }

    fn sha(ch: char) -> String {
        std::iter::repeat(ch).take(64).collect()
    }

    pub(crate) fn projection(scope: &ResourceScope) -> NewModelLaneCloudProjectionPlan {
        NewModelLaneCloudProjectionPlan {
            projection_plan_id: projection_id(),
            run_id: RUN.into(),
            trace_id: format!("trace-{RUN}"),
            lane_id: Some(LANE.into()),
            model_session_id: Some(model_session_id()),
            provider_kind: Some("openai".into()),
            requested_model_id: Some(MODEL.into()),
            scope_hash: sha('a'),
            source_artifact_refs: vec![format!("artifact-store://mt172/{RUN}/context.json")],
            payload_artifact_ref: format!("artifact-store://mt172/{RUN}/payload.json"),
            payload_sha256: sha('b'),
            redaction_policy_ref: "redaction-policy://mt172/cloud-safe".into(),
            redaction_summary: "local-only secrets excluded".into(),
            retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
            export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
            provider_profile_ref: "provider-profile://mt172/openai".into(),
            fan_out_targets: vec!["provider://openai/byok".into()],
            export_delegation: CloudExportDelegation {
                audience_refs: vec!["provider://openai/byok".into()],
                source_scope: AccountBoundAuthority::from_scope(scope),
                authorization_receipt_ref: None,
            },
            consent_scope: ModelLaneCloudConsentScope::SingleLane,
            target_bindings: vec![],
            status: ModelLaneCloudProjectionPlanStatus::Active,
            event_ledger_stream_id: stream_id(),
            work_packet_id: WP_ID.into(),
            micro_task_id: MT_ID.into(),
            task_board_id: "task-board://wp-kernel-012".into(),
            owner_session: OWNER.into(),
            idempotency_key: format!("idem-projection-{RUN}-{LANE}"),
            created_at_utc: "2026-12-06T12:00:00Z".into(),
            user_manual_behavior_ref: MANUAL.into(),
            diagnostic_payload: json!({"storage_authority": "embedded_surrealdb"}),
        }
    }

    pub(crate) fn receipt(scope: &ResourceScope, projection_hash: &str) -> NewModelLaneCloudConsentReceipt {
        let now = chrono::Utc::now();
        NewModelLaneCloudConsentReceipt {
            consent_receipt_id: receipt_id(),
            projection_plan_id: projection_id(),
            projection_plan_hash: projection_hash.into(),
            run_id: RUN.into(),
            trace_id: format!("trace-{RUN}"),
            lane_id: Some(LANE.into()),
            model_session_id: Some(model_session_id()),
            provider_kind: Some("openai".into()),
            requested_model_id: Some(MODEL.into()),
            scope_hash: sha('a'),
            consent_scope: ModelLaneCloudConsentScope::SingleLane,
            target_bindings: vec![],
            retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
            export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
            fan_out_targets: vec!["provider://openai/byok".into()],
            approved: true,
            approver: AccountBoundAuthority::from_scope(scope),
            approved_by_ref: "operator-action://mt172/wrong-purpose-approval".into(),
            approved_at_utc: "2026-12-06T12:00:01Z".into(),
            valid_from_utc: (now - chrono::Duration::minutes(5)).to_rfc3339(),
            valid_until_utc: (now + chrono::Duration::hours(12)).to_rfc3339(),
            revoked_at_utc: None,
            revocation_ref: None,
            revocation_input_hash: None,
            status: ModelLaneCloudConsentReceiptStatus::Approved,
            event_ledger_stream_id: stream_id(),
            work_packet_id: WP_ID.into(),
            micro_task_id: MT_ID.into(),
            task_board_id: "task-board://wp-kernel-012".into(),
            owner_session: OWNER.into(),
            idempotency_key: format!("idem-consent-{RUN}-{LANE}"),
            created_at_utc: "2026-12-06T12:00:02Z".into(),
            user_manual_behavior_ref: MANUAL.into(),
            diagnostic_payload: json!({"provider_call_attempted": false}),
        }
    }

    fn cloud_lane() -> NewModelLane {
        NewModelLane {
            engine_profile: None,
            lane_id: LANE.into(),
            run_id: RUN.into(),
            trace_id: format!("trace-{RUN}"),
            lane_span_id: format!("span-{LANE}"),
            event_ledger_stream_id: stream_id(),
            kind: ModelLaneKind::CloudModel,
            role: "cloud-review-lane".into(),
            backend: "cloud_lane_openai".into(),
            model_id: Some(MODEL.into()),
            session_id: format!("session-{LANE}"),
            model_session_id: model_session_id(),
            adapter_id: "openai_byok".into(),
            runtime_binding: RuntimeBinding::Cloud,
            launch_authority: LaunchAuthority::CloudLane,
            provider_kind: ModelLaneProviderKind::OpenAi,
            capability_token_ids: vec!["capability://dexterity/cloud-generate".into()],
            effective_capability_snapshot_ref: Some(format!("capability-snapshot://{LANE}")),
            capability_negotiation_ref: Some(format!("capability-negotiation://{LANE}")),
            provider_feature_profile_ref: Some("provider-profile://mt172/openai".into()),
            requested_execution_policy_ref: Some(format!("execution-policy://requested/{LANE}")),
            effective_execution_policy_ref: Some(format!("execution-policy://effective/{LANE}")),
            projection_plan_ref: Some(projection_id()),
            consent_receipt_ref: Some(receipt_id()),
            tool_gate_decision_refs: vec!["toolgate://mt172/cloud-read-context".into()],
            status: ModelLaneStatus::Ready,
            recovery_state: ModelLaneRecoveryState::Restartable,
            heartbeat_at_utc: Some("2026-12-06T12:01:00Z".into()),
            lease_expires_at_utc: Some("2026-12-06T12:10:00Z".into()),
            reclaim_after_utc: Some("2026-12-06T12:11:00Z".into()),
            restart_generation: 0,
            cancellation_ref: Some(format!("cancel-token://{LANE}")),
            reclaim_policy_ref: Some("reclaim-policy://mt172/cloud".into()),
            terminal_status_mapping_ref: Some("terminal-status://mt172/cloud".into()),
            process_ownership_ref: Some(format!("process-ledger://{LANE}")),
            no_os_process_reason_ref: None,
            backpressure_ref: None,
            loop_counter_ref: Some("loop-counter://mt172".into()),
            last_runtime_status_ref: Some("runtime-status://cloud-ready".into()),
            last_recovery_event_ref: None,
            failstate_code: None,
            startup_failure_ref: None,
            reason_ref: None,
            recovery_hint_ref: Some("usermanual://model-lane-cloud-projection-consent#recovery".into()),
            work_packet_id: Some(WP_ID.into()),
            micro_task_id: Some(MT_ID.into()),
            task_board_id: Some("task-board://wp-kernel-012".into()),
            owner_session: OWNER.into(),
            locus_binding: Some(ModelLaneLocusBinding {
                work_packet_id: WP_ID.into(),
                micro_task_id: MT_ID.into(),
                task_board_id: Some("task-board://wp-kernel-012".into()),
                coordinator_session_id: format!("coordinator-session-{RUN}"),
                session_id: format!("session-{LANE}"),
                model_session_id: model_session_id(),
                owner_session: OWNER.into(),
                locus_binding_ref: format!("locus://wp-kernel-012/mt172/{RUN}/{LANE}"),
            }),
        }
    }

    /// Whole-table rows read through the test inspector (root), never through the guarded store.
    async fn table_rows(storage: &SurrealStorage, table: &str) -> Vec<ProjectedRow> {
        let inspector = storage.test_inspector();
        let selector = inspector
            .table_selector(table)
            .await
            .unwrap_or_else(|error| panic!("{table} is in the production catalog: {error}"));
        let catalog = inspector
            .table_catalog(table)
            .await
            .unwrap_or_else(|error| panic!("{table} catalog: {error}"));
        let fields = catalog
            .fields
            .iter()
            .filter_map(|field| selector.field(&field.name).ok())
            .collect::<Vec<_>>();
        let mut rows = inspector
            .project(&selector, &fields, RowFilter::All)
            .await
            .unwrap_or_else(|error| panic!("read every {table} row: {error}"));
        rows.sort_by_key(|row| serde_json::to_string(&row.record_id).expect("record identity serializes"));
        rows
    }

    async fn witnessed_rows(storage: &SurrealStorage) -> Vec<(&'static str, Vec<ProjectedRow>)> {
        let mut snapshot = Vec::new();
        for table in WITNESSED_TABLES {
            snapshot.push((table, table_rows(storage, table).await));
        }
        snapshot
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cloud_consent_revocation_requires_its_own_purpose_in_same_workspace_update() {
        let backend = crate::storage::tests::embedded_test_backend()
            .await
            .expect("an isolated store with the full production schema composition");
        let outcome = std::panic::AssertUnwindSafe(wrong_purpose_body(backend.storage.clone()))
            .catch_unwind()
            .await;
        // Close before re-raising so a failed assertion cannot leave the store open.
        let removed = backend.close_and_remove().await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
        removed.expect("remove the isolated production-schema store");
    }

    async fn wrong_purpose_body(storage: SurrealStorage) {
        // Dedicated schemas in production order before any seed (the draft-01 defect).
        SurrealModelLaneStore::initialize(storage.clone())
            .await
            .expect("install the dedicated Model Lane schema");
        bootstrap_cloud_model_lane_schema(&storage)
            .await
            .expect("install the dedicated Cloud Model Lane schema");

        // A genuine Owner record user and its owned Workspace.
        if !storage
            .reconciliation_principal_is_provisioned()
            .await
            .expect("read reconciliation principal state")
        {
            storage
                .provision_reconciliation_principal(&[], None)
                .await
                .expect("provision reconciliation principal");
        }
        let key = format!("r172-25-owner-{}", Uuid::now_v7());
        let binding_hash = format!(
            "{:x}",
            Sha256::digest(format!("r172-25-binding-{}", Uuid::now_v7()).as_bytes())
        );
        // Same Owner set as tests/account_session_support OWNER_CAPABILITIES: the first-Owner Workspace
        // create also mints the flight_recorder creator grant (fr.*), which fn::mt120_creator_grant only
        // admits when the session and principal hold every granted capability.
        let capabilities = [
            "fs.read",
            "fs.write",
            "fr.read",
            "fr.ingest.runtime_chat",
            "fr.ingest.native_editor",
            "memory.read",
            "memory.propose",
        ]
        .map(str::to_owned)
        .to_vec();
        let principal = storage
            .provision_principal(
                &key,
                &key,
                "human_account",
                &key,
                "Operator",
                &capabilities,
                &key,
                Some(&binding_hash),
                std::time::Duration::from_secs(3600),
            )
            .await
            .expect("provision the Owner principal and session");
        let workspace = AuthenticatedModelLaneTestOperation::create_workspace(
            &storage,
            &principal.session.token,
            &binding_hash,
            crate::storage::NewWorkspace { name: format!("r172-25-{}", Uuid::now_v7()) },
        )
        .await
        .expect("create the owned Workspace with its creator grant");
        let uuid = |value: &str| Uuid::parse_str(value).expect("canonical UUID");
        let scope = ResourceScope::new(
            OwnerAccountId::from_uuid(uuid(&principal.identity.account_id)),
            ActorPrincipalId::from_uuid(uuid(&principal.identity.principal_id)),
        )
        .with_session(AuthenticatedSessionRef::from_uuid(uuid(&principal.session.session_id)))
        .with_access_space(AccessSpaceRef::from_uuid(uuid(&principal.identity.access_space_id)))
        .with_workspace(WorkspaceScopeRef::new(workspace.id.clone()).expect("created workspace"));
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
            .expect("complete five-field scope");
        let lifecycle = storage.resource_access_lifecycle();
        lifecycle
            .register_active(exact.clone())
            .expect("register the active authenticated context");
        let store = ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope.clone(), lifecycle.clone());
        let registry = Arc::new(CapabilityRegistry::new());
        let request = |action, capability: &str| AuthorizationRequest {
            session_token: principal.session.token.clone(),
            channel_binding_hash: Some(binding_hash.clone()),
            capability_id: capability.to_owned(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: workspace.id.clone(),
            action,
        };

        // One committed consent and one covered lane through the genuine Create path.
        let create = AuthenticatedModelLaneTestOperation::authorize(
            storage.clone(),
            request(ResourceAction::Create, "fs.write"),
            exact.clone(),
        )
        .await
        .expect("authorize the original Workspace Create");
        let plan = create
            .run_with_configured_registry(registry.clone(), store.record_cloud_projection_plan(projection(&scope)))
            .await
            .expect("commit the cloud projection plan");
        create
            .run_with_configured_registry(
                registry.clone(),
                store.record_cloud_consent_receipt(receipt(&scope, &plan.projection_plan_hash)),
            )
            .await
            .expect("commit the approved consent");
        create
            .run_with_configured_registry(registry.clone(), store.record_lane(cloud_lane()))
            .await
            .expect("commit the covered cloud lane");

        let update = AuthenticatedModelLaneTestOperation::authorize(
            storage.clone(),
            request(ResourceAction::Update, "fs.write"),
            exact.clone(),
        )
        .await
        .expect("authorize a genuine same-Workspace Update");
        let before = witnessed_rows(&storage).await;
        assert!(
            before.iter().any(|(table, rows)| *table == "model_lane_cloud_authority" && !rows.is_empty()),
            "the seed committed cloud authority rows"
        );

        let cloud_scope = cloud_model_lane_scope(&exact);
        let revoked_at = chrono::Utc::now().to_rfc3339();
        let revocation = json!({
            "consent_receipt_id": receipt_id(),
            "projection_plan_id": projection_id(),
            "run_id": RUN,
            "lane_id": LANE,
            "approved": false,
            "status": "revoked",
            "revoked_at_utc": revoked_at,
            "revocation_ref": "operator-action://mt172/wrong-purpose-revoke",
            "reason": "R172-25 wrong-purpose companion",
        });
        let payload = json!({ "record": revocation.clone(), "consent_receipt_id": receipt_id(), "run_id": RUN });
        let transaction_storage = storage.clone();
        let outcome = update
            .run_with_configured_registry(registry.clone(), async move {
                // Captured inside the Workspace Update operation, before the transaction opens.
                let expected = crate::storage::surreal::current_record_user_scope().ok_or_else(|| {
                    ModelLaneError::AuthorityDenied("the Workspace Update installs a record-user scope".into())
                })?;
                let callback_storage = transaction_storage.clone();
                crate::storage::surreal::with_model_lane_operation(
                    ContextCoordinationPurpose::ProfileSessionWrite,
                    transaction_storage.with_authenticated_transaction(Uuid::now_v7(), move |transaction| {
                        Box::pin(async move {
                            // (a) same protected SDK transaction, same storage, unchanged authority.
                            transaction.require_authenticated_scope(&callback_storage, &expected)?;
                            // (b) the bound original purpose and subject.
                            let witness = transaction
                                .query_first::<PurposeWitness, _>(PURPOSE_WITNESS, ())
                                .await?
                                .ok_or_else(|| {
                                    ModelLaneError::IntegrityViolation("purpose witness returned no row".into())
                                })?;
                            // (c) the guard under the wrong purpose.
                            let guard = CloudModelLaneStore::new(callback_storage.clone())
                                .put_immutable(
                                    CloudModelLaneRecordKind::ConsentRevocation,
                                    &receipt_id(),
                                    RUN,
                                    Some(&projection_id()),
                                    Some(&receipt_id()),
                                    "r172-25-wrong-purpose-revocation",
                                    revocation.to_string(),
                                    format!("evt-model-lane-r172-25-{}", Uuid::now_v7()),
                                    1,
                                    payload.to_string(),
                                    &cloud_scope,
                                )
                                .await
                                .map(|_| ());
                            // (e) Ok, so the controller commits the transaction.
                            Ok::<_, ModelLaneError>((witness, guard))
                        })
                    }),
                )
                .await
            })
            .await;

        let (witness, guard) =
            outcome.expect("the same-Workspace Update transaction commits; the denial happens inside it");
        assert_eq!(witness.purpose.as_deref(), Some("profile_session_write"), "bound purpose: {witness:?}");
        assert_eq!(witness.action.as_deref(), Some("update"), "bound action: {witness:?}");
        assert_eq!(witness.workspace.as_deref(), Some(workspace.id.as_str()), "bound workspace: {witness:?}");
        assert_eq!(witness.subject_kind.as_deref(), Some("workspace"), "bound subject kind: {witness:?}");
        assert_eq!(witness.subject_id.as_deref(), Some(workspace.id.as_str()), "bound subject: {witness:?}");
        // (d) exactly the authority denial, not another error and not a write.
        assert!(
            matches!(guard, Err(SurrealStorageError::TransactionAuthorityRequired)),
            "a consent revocation under ProfileSessionWrite must be refused: {guard:?}"
        );

        let after = witnessed_rows(&storage).await;
        assert_eq!(after, before, "the refused revocation wrote nothing (full-row equality)");
        for (table, rows) in &after {
            if *table != "model_lane_cloud_authority" {
                continue;
            }
            for row in rows {
                let kind = row.values.get("kind").and_then(Value::as_str);
                assert!(
                    !matches!(kind, Some("consent_revocation" | "lane_terminal")),
                    "no revocation or terminal row exists: {row:?}"
                );
            }
        }
        let lane_rows = after
            .iter()
            .filter(|(table, _)| *table == "model_lane_authority")
            .flat_map(|(_, rows)| rows)
            .filter(|row| {
                row.values.get("record_kind").and_then(Value::as_str) == Some("lane")
                    && row.values.get("aggregate_id").and_then(Value::as_str) == Some(LANE)
            })
            .count();
        assert_eq!(lane_rows, 1, "the covered lane keeps its single committed row");

        let read = AuthenticatedModelLaneTestOperation::authorize(
            storage.clone(),
            request(ResourceAction::Read, "fs.read"),
            exact.clone(),
        )
        .await
        .expect("authorize the original Workspace Read");
        // Cloud replay requires the exact writable scope (require_exact_cloud_launch_scope),
        // as every other replay caller uses; a reader-only context is denied by design.
        let replay = read
            .run_with_configured_registry(registry.clone(), store.replay_cloud_consent_authority(RUN))
            .await
            .expect("replay the consent authority");
        assert_eq!(replay.consent_receipts.len(), 1);
        assert_eq!(replay.consent_receipts[0].inner.consent_receipt_id, receipt_id());
        assert_eq!(replay.consent_receipts[0].inner.status, ModelLaneCloudConsentReceiptStatus::Approved);
        assert!(replay.consent_receipts[0].inner.approved, "the consent is still approved");
    }
}

/// One model_lane receipt read through the envelope reader (lib tests only).
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct ValidatedModelLaneEnvelope {
    pub(crate) event_id: String,
    pub(crate) event_payload_json: String,
    pub(crate) source_component: String,
    pub(crate) kernel_task_run_id: String,
    pub(crate) session_run_id: String,
    pub(crate) payload_hash: String,
}

#[cfg(test)]
mod exact_scope_denial_tests {
    use super::super::resource_scope::SystemScopeAuthority;
    use super::*;

    fn complete_scope() -> ResourceScope {
        ResourceScope::new(OwnerAccountId::mint(), ActorPrincipalId::mint())
            .with_session(AuthenticatedSessionRef::mint())
            .with_access_space(AccessSpaceRef::mint())
            .with_workspace(WorkspaceScopeRef::new("ws-exact-denial").expect("workspace"))
    }

    fn check(access: &ResourceAccessContext) -> ModelLaneResult<()> {
        require_active_exact_scope(access, || {
            ModelLaneError::AuthorityDenied("malformed".into())
        })
        .map(|_| ())
    }

    fn malformed(access: &ResourceAccessContext) -> bool {
        matches!(check(access), Err(ModelLaneError::AuthorityDenied(reason)) if reason == "malformed")
    }

    #[test]
    fn inactive_lifecycle_is_never_reported_as_a_malformed_scope() {
        let scope = complete_scope();
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("exact");
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        let contexts = [
            ResourceAccessContext::for_account_with_lifecycle(scope.clone(), lifecycle.clone()),
            ResourceAccessContext::for_exact_reader_with_lifecycle(
                exact.clone(),
                lifecycle.clone(),
            ),
        ];
        let all_denied_as = |expected: fn(&ScopeDenied) -> bool| {
            contexts.iter().all(
                |access| matches!(check(access), Err(ModelLaneError::ScopeDenied(denied)) if expected(&denied)),
            )
        };
        assert!(all_denied_as(|denied| matches!(
            denied,
            ScopeDenied::LifecycleUnknown
        )));
        lifecycle.register_active(exact.clone()).expect("register");
        assert!(contexts.iter().all(|access| check(access).is_ok()));
        lifecycle.mark_stale(&exact).expect("stale");
        assert!(all_denied_as(|denied| matches!(
            denied,
            ScopeDenied::LifecycleStale
        )));
        lifecycle.revoke(&exact).expect("revoke");
        assert!(all_denied_as(|denied| matches!(
            denied,
            ScopeDenied::LifecycleRevoked
        )));
        // Complete scopes without any lifecycle registry stay an unknown context.
        for access in [
            ResourceAccessContext::for_account(scope),
            ResourceAccessContext::for_exact_reader(exact),
        ] {
            assert!(matches!(
                check(&access),
                Err(ModelLaneError::ScopeDenied(ScopeDenied::LifecycleUnknown))
            ));
        }
    }

    #[test]
    fn incomplete_scope_is_reported_as_malformed_with_or_without_a_lifecycle() {
        let mut no_session = complete_scope();
        no_session.authenticated_session = None;
        let mut no_space = complete_scope();
        no_space.access_space = None;
        let mut no_workspace = complete_scope();
        no_workspace.workspace = None;
        for incomplete in [no_session, no_space, no_workspace] {
            assert!(malformed(&ResourceAccessContext::for_account(
                incomplete.clone()
            )));
            assert!(malformed(
                &ResourceAccessContext::for_account_with_lifecycle(
                    incomplete,
                    ResourceAccessLifecycleRegistry::new(),
                )
            ));
        }
        assert!(malformed(&ResourceAccessContext::for_reader(
            ResourceScopeQuery::for_owner(OwnerAccountId::mint())
        )));
        assert!(malformed(&ResourceAccessContext::system(
            SystemScopeAuthority::legacy_unscoped_call_site()
        )));
    }
}

#[cfg(test)]
pub(super) mod lane_restart_model_tests {
    use super::*;
    use crate::model_runtime::{registry::RuntimeBinding as Adapter, EngineProfileSnapshotV1, ModelId};
    use crate::swarm_orchestration::ids::ModelInstanceId;

    pub(crate) fn engine_profile() -> EngineProfileSnapshotV1 {
        EngineProfileSnapshotV1::new(handshake_dexterity::EngineProfile {
            id: "restart-profile".into(), revision: 1,
            model: handshake_dexterity::Model {
                id: "profile-model".into(), format: handshake_dexterity::ModelFormat::GgufQ4_0,
                content_sha256: "1".repeat(64), compiled_context: None,
            },
            engine: handshake_dexterity::Engine::GenieXLlamaCpp, device: handshake_dexterity::Device::Cpu,
            preset: handshake_dexterity::Preset {
                name: "restart".into(), context_limit: 2048, max_tokens: 128,
                sampling: handshake_dexterity::Sampling::LlamaCpp { temperature: 0.7, top_k: 40, top_p: 0.95, min_p: 0.05 },
            },
        }).expect("valid engine profile")
    }

    #[test]
    fn only_a_load_id_changes_and_only_for_the_same_planned_model() {
        let instance = ModelInstanceId::new(ModelId::new_v7(), 1);
        let request = SpawnRequest::new(instance, Adapter::LlamaCpp, "lane-restart", "parent-session");
        let request = DexterityLaunchContract::attach_to_spawn_request(request, "WP-KERNEL-012", "MT-172")
            .expect("local launch contract");
        let (_, lane) = build_failed_launch_records(&request, &SwarmError::FactoryFailed("no runtime".into()))
            .expect("local launch records");
        let relaunched = |model_id: &str, planned: &str| {
            let mut next = lane.clone();
            next.model_id = Some(model_id.into());
            next.session_id = format!("swarm-session:{planned}#2");
            next.model_session_id = next.session_id.clone();
            next
        };
        let (planned, load) = (request.instance_id.model_id.to_string(), ModelId::new_v7().to_string());
        let snapshot = engine_profile();
        let with_profile = |mut next: NewModelLane| { next.engine_profile = Some(snapshot.clone()); next };
        let as_cli = |mut next: NewModelLane| {
            next.kind = ModelLaneKind::CliModel;
            next.runtime_binding = RuntimeBinding::CliBridge;
            next.launch_authority = LaunchAuthority::CliBridge;
            next.provider_kind = ModelLaneProviderKind::OfficialCli;
            next
        };
        let as_byok = |mut next: NewModelLane| {
            next.kind = ModelLaneKind::CloudModel;
            next.runtime_binding = RuntimeBinding::Cloud;
            next.launch_authority = LaunchAuthority::CloudLane;
            next.provider_kind = ModelLaneProviderKind::Anthropic;
            next
        };
        // A local and an official CLI launch register their model anew.
        let as_local = |next: NewModelLane| next;
        let loads: [&dyn Fn(NewModelLane) -> NewModelLane; 2] = [&as_local, &as_cli];
        for loads in loads {
            let existing = loads(lane.clone());
            assert!(lane_restart_keeps_model(&existing, &loads(relaunched(&load, &planned))));
            assert!(!lane_restart_keeps_model(&existing, &loads(relaunched(&load, &load))), "another planned model");
            assert!(!lane_restart_keeps_model(&existing, &loads(relaunched("model-by-name", &planned))), "no load id");
        }
        assert!(!lane_restart_keeps_model(&lane, &as_cli(relaunched(&load, &planned))), "a local lane as CLI lane");
        assert!(!lane_restart_keeps_model(&as_cli(lane.clone()), &relaunched(&load, &planned)), "a CLI lane as local lane");
        let mixtures: [fn(&mut NewModelLane); 4] = [
            |lane| lane.kind = ModelLaneKind::LocalModel,
            |lane| lane.runtime_binding = RuntimeBinding::Local,
            |lane| lane.launch_authority = LaunchAuthority::ModelRuntime,
            |lane| lane.provider_kind = ModelLaneProviderKind::LocalRuntime,
        ];
        for (index, mix) in mixtures.into_iter().enumerate() {
            let (mut existing, mut next) = (as_cli(lane.clone()), as_cli(relaunched(&load, &planned)));
            mix(&mut existing);
            mix(&mut next);
            assert!(!lane_restart_keeps_model(&existing, &next), "local value {index} in a CLI lane");
        }

        // The id of a profile or a provider model is a stable name.
        let cli_with_profile = |next: NewModelLane| with_profile(as_cli(next));
        let named: [&dyn Fn(NewModelLane) -> NewModelLane; 3] = [&with_profile, &cli_with_profile, &as_byok];
        for named in named {
            let existing = named(relaunched("profile-model", &planned));
            assert!(lane_restart_keeps_model(&existing, &existing));
            assert!(!lane_restart_keeps_model(&existing, &named(relaunched("other-model", &planned))), "another name");
            assert!(!lane_restart_keeps_model(&existing, &named(relaunched(&load, &planned))), "a load id");
        }
        assert!(!lane_restart_keeps_model(&with_profile(relaunched("profile-model", &planned)), &relaunched(&load, &planned)),
            "a dropped profile");
    }
}

#[cfg(test)]
mod run_input_tests {
    use super::*;
    use crate::model_runtime::{registry::RuntimeBinding as Adapter, ModelId};
    use crate::swarm_orchestration::ids::ModelInstanceId;

    #[test]
    fn a_run_without_candidate_models_is_refused() {
        let instance = ModelInstanceId::new(ModelId::new_v7(), 1);
        let request = SpawnRequest::new(instance, Adapter::LlamaCpp, "lane-candidates", "parent-session");
        let request = DexterityLaunchContract::attach_to_spawn_request(request, "WP-KERNEL-012", "MT-172")
            .expect("local launch contract");
        let (mut run, _) = build_failed_launch_records(&request, &SwarmError::FactoryFailed("no runtime".into()))
            .expect("local launch records");
        validate_run(&run).expect("the same run with a candidate model is valid");
        run.candidate_model_ids.clear();
        assert!(matches!(
            validate_run(&run),
            Err(ModelLaneError::InvalidInput(message))
                if message == "candidate_model_ids must contain at least one model id"
        ));
    }
}
