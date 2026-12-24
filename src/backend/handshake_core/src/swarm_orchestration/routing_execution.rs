//! Embedded SurrealDB/EventLedger execution state for canonical mixed-model routing graphs.
//!
//! The execution row is a replay projection. EventLedger is the append authority;
//! stage attempts and the transactional outbox make claims attributable, leased,
//! idempotent, and recoverable after coordinator failure.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use super::ids::{ByokCloudProvider, SpawnRequest};
use super::model_lane::{
    routing_expected_outbox_status,
    ModelLanePromotionDecisionRecord, ModelLanePromotionOutcome, ModelLaneRunRecord,
    ModelLaneMessageRecord, ModelLaneContextBundleArtifactBindingRecord, ModelLaneError, ModelLaneResult,
};
use super::routing::{
    ModelLaneRoutingAuthority, ModelLaneRoutingDispatchTarget, ModelLaneRoutingGraph,
    ModelLaneRoutingStageLaunchPlan, ModelLaneRoutingStageOutcome,
};
use crate::kernel::{
    context_bundle::canonical_json_bytes, KernelActor, KernelEventType, NewKernelEvent,
};
use crate::model_runtime::{cloud::access_config::CliBridgeProvider, ProviderKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const ROUTING_EXECUTION_SCHEMA_ID: &str = "hsk.model_lane_routing_execution@5";
const ROUTING_STAGE_ATTEMPT_SCHEMA_ID: &str = "hsk.model_lane_routing_stage_attempt@4";
const ROUTING_OUTBOX_SCHEMA_ID: &str = "hsk.model_lane_routing_outbox@4";
const SOURCE_COMPONENT: &str = "model_lane_routing_executor";
const DEFAULT_LEASE_MS: u64 = 30_000;
const MAX_STAGE_ATTEMPTS: u32 = 3;
pub(crate) struct RoutingAuthorityCompletionProjection {
    pub(crate) expected_revision: u64,
    pub(crate) claim: ModelLaneRoutingStageClaim,
    pub(crate) next_execution: ModelLaneRoutingExecutionState,
    pub(crate) changed_attempt: ModelLaneRoutingStageState,
    pub(crate) events: Vec<NewKernelEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CloudReviewVerdict {
    Accept,
    Reject,
    PromotionRecommended,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CloudReviewOutput {
    verdict: CloudReviewVerdict,
    review: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneRoutingExecutionStatus {
    Running,
    AwaitingAuthority,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelLaneRoutingStageStateKind {
    Scheduled,
    Claimed,
    InFlight,
    AwaitingAuthority,
    Succeeded,
    Failed,
    Joined,
    Cancelled,
    Compensated,
}

impl ModelLaneRoutingStageStateKind {
    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Joined | Self::Cancelled | Self::Compensated
        )
    }

    fn is_success(self) -> bool {
        matches!(self, Self::Succeeded | Self::Joined)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneRoutingStageState {
    pub stage_id: String,
    pub state: ModelLaneRoutingStageStateKind,
    pub attempt: u32,
    pub dispatch_target: ModelLaneRoutingDispatchTarget,
    pub expected_run_id: String,
    pub expected_lane_id: String,
    pub expected_model_id: String,
    pub expected_provider: Option<crate::model_runtime::ProviderKind>,
    pub instance_id: Option<String>,
    pub lane_id: Option<String>,
    pub input_refs: Vec<String>,
    pub output_ref: Option<String>,
    pub output_message_ref: Option<String>,
    pub authority_request_message_ref: Option<String>,
    pub output_sha256: Option<String>,
    pub output_payload: Option<Value>,
    pub authority_ref: Option<String>,
    pub lease_owner: Option<String>,
    pub fencing_token: Option<String>,
    pub lease_expires_at_unix_ms: Option<u64>,
    pub detail: Option<String>,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub updated_at_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneRoutingExecutionState {
    pub schema_id: String,
    pub execution_id: String,
    pub run_id: String,
    pub selecting_decision_id: String,
    pub selecting_decision_event_id: String,
    pub selecting_decision_event_seq: i64,
    pub trace_id: String,
    pub run_span_id: String,
    pub coordinator_session_id: String,
    pub locus_ref: String,
    pub work_packet_id: String,
    pub micro_task_id: Option<String>,
    pub task_board_id: String,
    pub owner_session: String,
    pub canonical_graph: Value,
    pub canonical_graph_sha256: String,
    #[serde(default)]
    pub canonical_launch_plan: Vec<ModelLaneRoutingStageLaunchPlan>,
    #[serde(default)]
    pub canonical_launch_plan_sha256: String,
    pub authority: ModelLaneRoutingAuthority,
    pub initial_input_ref: Option<String>,
    pub initial_input_sha256: Option<String>,
    pub status: ModelLaneRoutingExecutionStatus,
    pub failure_reason: Option<String>,
    pub cancel_reason: Option<String>,
    pub revision: u64,
    pub stages: BTreeMap<String, ModelLaneRoutingStageState>,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneRoutingExecutionContext {
    pub run_id: String,
    pub trace_id: String,
    pub run_span_id: String,
    pub coordinator_session_id: String,
    pub locus_ref: String,
    pub work_packet_id: String,
    pub micro_task_id: Option<String>,
    pub task_board_id: String,
    pub owner_session: String,
    pub initial_input_ref: String,
    pub initial_input_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelLaneRoutingStageClaim {
    pub execution_id: String,
    pub stage_id: String,
    pub attempt: u32,
    pub fencing_token: String,
    pub lease_owner: String,
    pub lease_expires_at_unix_ms: u64,
    pub dispatch_target: ModelLaneRoutingDispatchTarget,
    pub expected_run_id: String,
    pub expected_lane_id: String,
    pub expected_model_id: String,
    pub expected_provider: Option<crate::model_runtime::ProviderKind>,
}

#[derive(Clone)]
pub struct ModelLaneRoutingStageLaunch {
    pub stage_id: String,
    pub request: Option<SpawnRequest>,
    pub generate_request: Option<crate::model_runtime::GenerateRequest>,
    pub authority_lane_id: Option<String>,
    pub expected_run_id: String,
    pub expected_lane_id: String,
    pub expected_model_id: String,
    pub expected_provider: Option<crate::model_runtime::ProviderKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneRoutingStageDispatch {
    pub stage_id: String,
    pub dispatch_target: ModelLaneRoutingDispatchTarget,
    pub state: ModelLaneRoutingStageStateKind,
    pub instance_id: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelLaneRoutingDispatchBatch {
    pub execution: ModelLaneRoutingExecutionState,
    pub dispatched: Vec<ModelLaneRoutingStageDispatch>,
    /// The registered sessions of the execution whose cleanup has begun and is not finished, so they may still run: it
    /// failed and waits for a retry, or another caller is trying it at this moment. Also one whose stage is not in
    /// `dispatched`, because an earlier wave or another call ran it. A start that was refused or cancelled before its
    /// session was registered is not named when its cleanup fails.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleanup_pending_instance_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneRoutingOutboxDiagnostics {
    pub command_id: String,
    pub status: String,
    pub fencing_token: Option<String>,
    pub lease_owner: Option<String>,
    pub lease_expires_at_unix_ms: Option<u64>,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneRoutingStageDiagnostics {
    pub execution_id: String,
    pub stage_id: String,
    pub state: String,
    pub attempt: u32,
    pub dispatch_target: String,
    pub dependency_stage_ids: Vec<String>,
    pub expected_run_id: String,
    pub expected_lane_id: String,
    pub expected_model_id: String,
    pub expected_provider: Option<String>,
    pub instance_id: Option<String>,
    pub lane_id: Option<String>,
    pub input_refs: Vec<String>,
    pub output_ref: Option<String>,
    pub output_message_ref: Option<String>,
    pub authority_request_message_ref: Option<String>,
    pub output_sha256: Option<String>,
    pub authority_ref: Option<String>,
    pub lease_owner: Option<String>,
    pub fencing_token: Option<String>,
    pub lease_expires_at_unix_ms: Option<u64>,
    pub lease_expired: bool,
    pub detail: Option<String>,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
    pub updated_at_unix_ms: u64,
    pub outbox: ModelLaneRoutingOutboxDiagnostics,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLaneRoutingExecutionDiagnostics {
    pub execution_id: String,
    pub run_id: String,
    pub selecting_decision_id: String,
    pub selecting_decision_event_id: String,
    pub selecting_decision_event_seq: i64,
    pub trace_id: String,
    pub run_span_id: String,
    pub coordinator_session_id: String,
    pub locus_ref: String,
    pub work_packet_id: String,
    pub micro_task_id: Option<String>,
    pub task_board_id: String,
    pub owner_session: String,
    pub canonical_graph_sha256: String,
    pub canonical_launch_plan_sha256: String,
    pub cloud_consent_receipt_ref: Option<String>,
    pub validator_authority_ref: Option<String>,
    pub operator_authority_ref: Option<String>,
    pub initial_input_ref: Option<String>,
    pub initial_input_sha256: Option<String>,
    pub status: String,
    pub failure_reason: Option<String>,
    pub cancel_reason: Option<String>,
    pub revision: u64,
    pub stages: Vec<ModelLaneRoutingStageDiagnostics>,
    pub event_ledger_event_id: String,
    pub event_ledger_seq: i64,
}

#[derive(Debug, Clone)]
pub struct ModelLaneRoutingExecutionStore {
    model_lane_store: super::model_lane::ModelLaneStore,
    lease_owner: String,
    lease_ms: u64,
}
#[derive(Debug)]
struct StageView {
    stage_id: String,
    dispatch_target: ModelLaneRoutingDispatchTarget,
    dependencies: Vec<String>,
    activation: String,
    gate: String,
}
impl ModelLaneRoutingExecutionStore {
    pub(crate) fn new(store: super::model_lane::ModelLaneStore) -> Self {
        Self::with_lease(
            store,
            format!("routing-executor:{}", uuid::Uuid::now_v7()),
            DEFAULT_LEASE_MS,
        )
    }
    pub(crate) fn with_lease(
        store: super::model_lane::ModelLaneStore,
        owner: impl Into<String>,
        ms: u64,
    ) -> Self {
        Self {
            model_lane_store: store,
            lease_owner: owner.into(),
            lease_ms: ms.max(1),
        }
    }
    pub async fn snapshot(
        &self,
        id: &str,
    ) -> Result<Option<ModelLaneRoutingExecutionState>, String> {
        self.model_lane_store
            .routing_execution_snapshot(id)
            .await
            .map_err(|e| e.to_string())
    }
    pub(crate) async fn transition_snapshot(&self, id: &str) -> Result<Option<ModelLaneRoutingExecutionState>, String> {
        let owner = self.clone(); let id = id.to_owned();
        self.model_lane_store.with_routing_transition(id.clone(), false, move || async move {
            owner.snapshot(&id).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    pub(crate) async fn diagnostics_for_run(
        &self,
        id: &str,
    ) -> Result<Vec<ModelLaneRoutingExecutionDiagnostics>, String> {
        self.model_lane_store
            .routing_execution_diagnostics_for_run(id)
            .await
            .map_err(|e| e.to_string())
    }
    pub(crate) async fn active_instance_ids_for_cancellation(&self, id: &str) -> Result<Option<Vec<String>>, String> {
        let owner = self.clone(); let id = id.to_owned();
        self.model_lane_store.with_routing_transition(id.clone(), false, move || async move {
            owner.active_instance_ids_for_cancellation_source(&id).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn active_instance_ids_for_cancellation_source(
        &self,
        id: &str,
    ) -> Result<Option<Vec<String>>, String> {
        let Some(x) = self.snapshot(id).await? else {
            return Ok(None);
        };
        Ok(Some(
            x.stages
                .values()
                .filter(|v| {
                    matches!(
                        v.state,
                        ModelLaneRoutingStageStateKind::Claimed
                            | ModelLaneRoutingStageStateKind::InFlight
                            | ModelLaneRoutingStageStateKind::AwaitingAuthority
                    )
                })
                .filter_map(|v| v.instance_id.clone())
                .collect(),
        ))
    }
    pub(crate) async fn begin_execution(
        &self, id: &str, did: &str, authority: &ModelLaneRoutingAuthority, c: ModelLaneRoutingExecutionContext,
    ) -> Result<ModelLaneRoutingExecutionState, String> {
        let owner = self.clone(); let id = id.to_owned(); let did = did.to_owned(); let authority = authority.clone();
        self.model_lane_store.with_routing_creation(c.run_id.clone(), id.clone(), did.clone(), c.initial_input_ref.clone(),
            move || async move { owner.begin_execution_source(&id, &did, &authority, c).await.map_err(super::model_lane::ModelLaneError::InvalidInput) }
        ).await.map_err(|error| error.to_string())
    }

    async fn begin_execution_source(
        &self,
        id: &str,
        did: &str,
        authority: &ModelLaneRoutingAuthority,
        c: ModelLaneRoutingExecutionContext,
    ) -> Result<ModelLaneRoutingExecutionState, String> {
        if let Some(x) = self.snapshot(id).await? {
            if x.selecting_decision_id == did
                && x.authority == *authority
                && x.run_id == c.run_id
                && x.trace_id == c.trace_id
                && x.run_span_id == c.run_span_id
                && x.coordinator_session_id == c.coordinator_session_id
                && x.locus_ref == c.locus_ref
                && x.work_packet_id == c.work_packet_id
                && x.micro_task_id == c.micro_task_id
                && x.task_board_id == c.task_board_id
                && x.owner_session == c.owner_session
                && x.initial_input_ref.as_deref() == Some(c.initial_input_ref.as_str())
                && x.initial_input_sha256.as_deref() == Some(c.initial_input_sha256.as_str())
            {
                return Ok(x);
            }
            return Err(format!("routing execution {id} immutable context conflict"));
        }
        let d = self
            .model_lane_store
            .routing_selecting_decision(&c.run_id, did)
            .await
            .map_err(|e| e.to_string())?;
        if d.outcome != ModelLanePromotionOutcome::Approved
            || d.run_id != c.run_id
            || d.trace_id != c.trace_id
            || d.coordinator_session_id != c.coordinator_session_id
            || d.work_packet_id.as_deref() != Some(c.work_packet_id.as_str())
            || d.task_board_id.as_deref() != Some(c.task_board_id.as_str())
            || d.owner_session != c.owner_session
        {
            return Err(format!(
                "selecting promotion decision {did} lacks execution authority"
            ));
        }
        let r = self
            .model_lane_store
            .routing_source_replay(&c.run_id)
            .await
            .map_err(|e| e.to_string())?;
        check_run(&r.run, &c)?;
        self.check_input(&c).await?;
        if !d.selected_input_refs.contains(&c.initial_input_ref) {
            return Err("initial input is not selected".into());
        }
        let g = ModelLaneRoutingGraph::for_policy(d.routing_policy);
        g.validate().map_err(|e| e.to_string())?;
        let gj = serde_json::to_value(&g).map_err(|e| e.to_string())?;
        if d.diagnostic_payload.get("routing_graph") != Some(&gj) {
            return Err("selecting decision graph mismatch".into());
        }
        validate_launch_plan(&g, &d.routing_launch_plan)?;
        let ph = canonical_sha256(
            &serde_json::to_value(&d.routing_launch_plan).map_err(|e| e.to_string())?,
        )?;
        let derived = ModelLaneRoutingAuthority {
            cloud_consent_receipt_ref: d
                .diagnostic_payload
                .get("cloud_consent_receipt_ref")
                .and_then(Value::as_str)
                .map(str::to_owned),
            validator_authority_ref: d.validator_authority_ref.clone(),
            operator_authority_ref: d.operator_authority_ref.clone(),
        };
        g.require_authority_contract(&derived)
            .map_err(|e| e.to_string())?;
        if authority != &derived || c.micro_task_id.is_none() {
            return Err("routing authority mismatch".into());
        }
        let gh = canonical_sha256(&gj)?;
        let mut x = initial_execution(
            id,
            gj,
            gh,
            authority,
            c,
            did,
            &d.event_ledger_event_id,
            d.event_ledger_seq,
            d.routing_launch_plan.clone(),
            ph,
        );
        let root = stage_views(&x.canonical_graph)?
            .into_iter()
            .find(|v| v.dependencies.is_empty())
            .ok_or("routing graph has no root")?;
        let changed = stage(&x, &root, 1)?;
        x.stages.insert(root.stage_id, changed.clone());
        x.revision = 1;
        let e = events(&x, &changed, "pending", "begin")?;
        self.model_lane_store
            .commit_routing_execution_atomic(0, None, x, changed, "pending", e)
            .await
            .map_err(|e| e.to_string())
    }
    async fn check_input(&self, c: &ModelLaneRoutingExecutionContext) -> Result<(), String> {
        let id = c
            .initial_input_ref
            .strip_prefix("model-lane-message://")
            .ok_or("initial input is not a message")?;
        let p = self
            .model_lane_store
            .routing_source_replay(&c.run_id)
            .await
            .map_err(|e| e.to_string())?;
        let m = p
            .messages
            .iter()
            .find(|v| v.message_id == id)
            .ok_or("initial message missing")?;
        let a = self.model_lane_store
            .routing_artifact_by_ref(&c.run_id, &m.payload_ref)
            .await.map_err(|e| e.to_string())?
            .ok_or("initial artifact missing")?;
        if m.run_id != c.run_id
            || m.payload_sha256 != c.initial_input_sha256
            || a.artifact_sha256 != c.initial_input_sha256
            || !super::model_lane::artifact_payload_has_hash(&a.payload_json, &c.initial_input_sha256)
        {
            return Err("initial input authority mismatch".into());
        }
        Ok(())
    }
    /// Claims every ready stage. Also tells whether the selecting decision names the models of its plan. Then every
    /// launch had to ask for the model that is named for it.
    pub(crate) async fn claim_ready(&self, id: &str, launches: &[ModelLaneRoutingStageLaunch]) -> Result<(Vec<ModelLaneRoutingStageClaim>, bool), String> {
        let owner = self.clone(); let id = id.to_owned(); let launches = launches.to_vec();
        self.model_lane_store.with_routing_transition(id.clone(), false, move || async move {
            owner.claim_ready_source(&id, &launches).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn claim_ready_source(
        &self,
        id: &str,
        launches: &[ModelLaneRoutingStageLaunch],
    ) -> Result<(Vec<ModelLaneRoutingStageClaim>, bool), String> {
        let mut x = self
            .snapshot(id)
            .await?
            .ok_or("unknown routing execution")?;
        check_launches(&x, launches)?;
        let decision = self
            .model_lane_store
            .routing_selecting_decision(&x.run_id, &x.selecting_decision_id)
            .await
            .map_err(|e| e.to_string())?;
        let models = planned_stage_models(
            &ModelLaneRoutingGraph::for_policy(decision.routing_policy),
            &decision.diagnostic_payload,
        )?;
        if let Some(models) = &models {
            check_stage_models(models, launches)?;
        }
        let plan_names_models = models.is_some();
        let mut cs = Vec::new();
        // A stage that failed before the cancel would still make its successor ready.
        if has_ended_without_result(&x) {
            return Ok((cs, plan_names_models));
        }
        for v in stage_views(&x.canonical_graph)? {
            if !is_ready(&v, &x.stages) {
                continue;
            }
            let old = x.stages.get(&v.stage_id).cloned();
            if old
                .as_ref()
                .is_some_and(|s| s.state != ModelLaneRoutingStageStateKind::Scheduled)
            {
                continue;
            }
            let mut a = old.unwrap_or(stage(&x, &v, 1)?);
            let now = now_ms();
            let c = ModelLaneRoutingStageClaim {
                execution_id: x.execution_id.clone(),
                stage_id: a.stage_id.clone(),
                attempt: a.attempt,
                fencing_token: uuid::Uuid::now_v7().to_string(),
                lease_owner: self.lease_owner.clone(),
                lease_expires_at_unix_ms: now + self.lease_ms,
                dispatch_target: a.dispatch_target,
                expected_run_id: a.expected_run_id.clone(),
                expected_lane_id: a.expected_lane_id.clone(),
                expected_model_id: a.expected_model_id.clone(),
                expected_provider: a.expected_provider,
            };
            a.state = ModelLaneRoutingStageStateKind::Claimed;
            a.lease_owner = Some(c.lease_owner.clone());
            a.fencing_token = Some(c.fencing_token.clone());
            a.lease_expires_at_unix_ms = Some(c.lease_expires_at_unix_ms);
            a.updated_at_unix_ms = now;
            let rev = x.revision;
            x.stages.insert(v.stage_id, a.clone());
            x.revision = rev + 1;
            let e = events(&x, &a, "claimed", "claim")?;
            x = self
                .model_lane_store
                .commit_routing_execution_atomic(rev, None, x, a, "claimed", e)
                .await
                .map_err(|e| e.to_string())?;
            cs.push(c)
        }
        Ok((cs, plan_names_models))
    }
    pub(crate) async fn record_transition(&self, c: &ModelLaneRoutingStageClaim, s: ModelLaneRoutingStageStateKind, i: Option<String>, d: Option<String>) -> Result<ModelLaneRoutingExecutionState, String> {
        let owner = self.clone(); let c = c.clone();
        self.model_lane_store.with_routing_transition(c.execution_id.clone(), false, move || async move {
            owner.record_transition_source(&c, s, i, d).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn record_transition_source(
        &self,
        c: &ModelLaneRoutingStageClaim,
        s: ModelLaneRoutingStageStateKind,
        i: Option<String>,
        d: Option<String>,
    ) -> Result<ModelLaneRoutingExecutionState, String> {
        self.record_stage_result(c, s, i, None, None, vec![], None, None, None, None, d)
            .await
    }
    pub(crate) async fn heartbeat_claim(&self, c: &ModelLaneRoutingStageClaim, s: ModelLaneRoutingStageStateKind, i: Option<String>, l: Option<String>, r: Option<String>) -> Result<ModelLaneRoutingExecutionState, String> {
        let owner = self.clone(); let c = c.clone();
        self.model_lane_store.with_routing_transition(c.execution_id.clone(), false, move || async move {
            owner.heartbeat_claim_source(&c, s, i, l, r).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn heartbeat_claim_source(
        &self,
        c: &ModelLaneRoutingStageClaim,
        s: ModelLaneRoutingStageStateKind,
        i: Option<String>,
        l: Option<String>,
        r: Option<String>,
    ) -> Result<ModelLaneRoutingExecutionState, String> {
        if !matches!(
            s,
            ModelLaneRoutingStageStateKind::InFlight
                | ModelLaneRoutingStageStateKind::AwaitingAuthority
        ) {
            return Err("heartbeat state invalid".into());
        }
        self.record_stage_result(
            c,
            s,
            i,
            l,
            r,
            vec![],
            None,
            None,
            None,
            None,
            Some("lease heartbeat".into()),
        )
        .await
    }
    pub(crate) async fn validate_active_claim(&self, c: &ModelLaneRoutingStageClaim) -> Result<(), String> {
        let owner = self.clone(); let c = c.clone();
        self.model_lane_store.with_routing_transition(c.execution_id.clone(), false, move || async move {
            owner.validate_active_claim_source(&c).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn validate_active_claim_source(
        &self,
        c: &ModelLaneRoutingStageClaim,
    ) -> Result<(), String> {
        claim(
            &self
                .snapshot(&c.execution_id)
                .await?
                .ok_or("unknown execution")?,
            c,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_stage_result(&self, c: &ModelLaneRoutingStageClaim, s: ModelLaneRoutingStageStateKind, i: Option<String>, l: Option<String>, r: Option<String>, ins: Vec<String>, o: Option<String>, m: Option<String>, h: Option<String>, p: Option<Value>, d: Option<String>) -> Result<ModelLaneRoutingExecutionState, String> {
        let owner = self.clone(); let c = c.clone();
        self.model_lane_store.with_routing_transition(c.execution_id.clone(), false, move || async move {
            owner.record_stage_result_source(&c, s, i, l, r, ins, o, m, h, p, d).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn record_stage_result_source(
        &self,
        c: &ModelLaneRoutingStageClaim,
        s: ModelLaneRoutingStageStateKind,
        i: Option<String>,
        l: Option<String>,
        r: Option<String>,
        ins: Vec<String>,
        o: Option<String>,
        m: Option<String>,
        h: Option<String>,
        p: Option<Value>,
        d: Option<String>,
    ) -> Result<ModelLaneRoutingExecutionState, String> {
        let x = self
            .snapshot(&c.execution_id)
            .await?
            .ok_or("unknown execution")?;
        let (n, a) = self.transition(&x, c, s, i, l, r, ins, o, m, h, p, d)?;
        let (status, e) = transition_events(&n, &a)?;
        self.model_lane_store
            .commit_routing_execution_atomic(x.revision, Some(c), n, a, status, e)
            .await
            .map_err(|e| e.to_string())
    }
    #[allow(clippy::too_many_arguments)]
    fn transition(
        &self,
        x: &ModelLaneRoutingExecutionState,
        c: &ModelLaneRoutingStageClaim,
        s: ModelLaneRoutingStageStateKind,
        i: Option<String>, l: Option<String>, r: Option<String>, ins: Vec<String>,
        o: Option<String>, m: Option<String>, h: Option<String>, p: Option<Value>, d: Option<String>,
    ) -> Result<(ModelLaneRoutingExecutionState, ModelLaneRoutingStageState), String> {
        Self::transition_with_lease(x, c, s, i, l, r, ins, o, m, h, p, d, Some(self.lease_ms))
    }

    #[allow(clippy::too_many_arguments)]
    fn transition_with_lease(
        x: &ModelLaneRoutingExecutionState,
        c: &ModelLaneRoutingStageClaim,
        s: ModelLaneRoutingStageStateKind,
        i: Option<String>,
        l: Option<String>,
        r: Option<String>,
        ins: Vec<String>,
        o: Option<String>,
        m: Option<String>,
        h: Option<String>,
        p: Option<Value>,
        d: Option<String>,
        lease_ms: Option<u64>,
    ) -> Result<(ModelLaneRoutingExecutionState, ModelLaneRoutingStageState), String> {
        claim(x, c)?;
        let old = x.stages[&c.stage_id].clone();
        if old.state != s && !valid_transition(old.state, s) {
            return Err("invalid routing transition".into());
        }
        if s.is_success()
            && (o.is_none()
                || (old.dispatch_target != ModelLaneRoutingDispatchTarget::CoordinatorJoin
                    && m.is_none()))
        {
            return Err("successful routing stage lacks output authority".into());
        }
        if let Some(v) = p.as_ref() {
            if v.get("artifact_sha256").and_then(Value::as_str) != h.as_deref() {
                return Err("output hash mismatch".into());
            }
        }
        let now = now_ms();
        let active = matches!(
            s,
            ModelLaneRoutingStageStateKind::InFlight
                | ModelLaneRoutingStageStateKind::AwaitingAuthority
        );
        let mut a = ModelLaneRoutingStageState {
            stage_id: old.stage_id.clone(),
            state: s,
            instance_id: i,
            lane_id: l,
            authority_request_message_ref: r.or_else(|| old.authority_request_message_ref.clone()),
            input_refs: if ins.is_empty() {
                old.input_refs.clone()
            } else {
                ins
            },
            output_ref: o,
            output_message_ref: m,
            output_sha256: h,
            output_payload: p,
            lease_owner: active.then(|| c.lease_owner.clone()),
            fencing_token: active.then(|| c.fencing_token.clone()),
            lease_expires_at_unix_ms: if active {
                Some(now + lease_ms.ok_or("active routing transition requires its configured lease")?)
            } else { None },
            detail: d,
            updated_at_unix_ms: now,
            ..old
        };
        a.event_ledger_event_id.clear();
        a.event_ledger_seq = 0;
        let mut n = x.clone();
        n.stages.insert(c.stage_id.clone(), a.clone());
        n.revision = x.revision + 1;
        refresh_execution_status(&mut n)?;
        Ok((n, a))
    }
    pub(crate) async fn record_authority_request(&self, c: &ModelLaneRoutingStageClaim, l: String, m: super::model_lane::NewModelLaneMessage) -> Result<(ModelLaneRoutingExecutionState, super::model_lane::ModelLaneMessageRecord), String> {
        let owner = self.clone(); let c = c.clone();
        self.model_lane_store.with_routing_transition(c.execution_id.clone(), true, move || async move {
            owner.record_authority_request_source(&c, l, m).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn record_authority_request_source(
        &self,
        c: &ModelLaneRoutingStageClaim,
        l: String,
        m: super::model_lane::NewModelLaneMessage,
    ) -> Result<
        (
            ModelLaneRoutingExecutionState,
            super::model_lane::ModelLaneMessageRecord,
        ),
        String,
    > {
        let x = self
            .snapshot(&c.execution_id)
            .await?
            .ok_or("unknown execution")?;
        let (n, a) = self.transition(
            &x,
            c,
            ModelLaneRoutingStageStateKind::AwaitingAuthority,
            None,
            Some(l),
            Some(m.message_id.clone()),
            vec![],
            None,
            None,
            None,
            None,
            Some("awaiting authority".into()),
        )?;
        let e = events(&n, &a, "claimed", "authority")?;
        self.model_lane_store
            .commit_routing_authority_request_atomic(x.revision, c, n, a, "claimed", m, e)
            .await
            .map_err(|e| e.to_string())
    }
    pub(crate) async fn stage_input_envelope(&self, execution_id: &str, stage_id: &str) -> Result<String, String> {
        let owner = self.clone(); let execution_id = execution_id.to_owned(); let stage_id = stage_id.to_owned();
        self.model_lane_store.with_routing_transition(execution_id.clone(), false, move || async move {
            owner.stage_input_envelope_source(&execution_id, &stage_id).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    /// The execution and one replay of its canonical run, read in a single guarded routing transition, so an
    /// authority stage checks its lanes and its source message against the same state. `None` for an unknown
    /// execution. It captures its own Update sources when the caller holds none.
    pub(crate) async fn transition_snapshot_with_replay(
        &self,
        execution_id: &str,
    ) -> Result<Option<(ModelLaneRoutingExecutionState, super::model_lane::ModelLaneReplay)>, String> {
        let owner = self.clone(); let execution_id = execution_id.to_owned();
        self.model_lane_store.with_routing_transition(execution_id.clone(), false, move || async move {
            let Some(execution) = owner.snapshot(&execution_id).await.map_err(super::model_lane::ModelLaneError::InvalidInput)? else {
                return Ok(None);
            };
            let replay = owner.model_lane_store.routing_source_replay(&execution.run_id).await?;
            Ok(Some((execution, replay)))
        }).await.map_err(|error| error.to_string())
    }

    /// The execution and the artifact that its stage `stage_id` asks about, read in one guarded routing transition.
    /// No artifact when that stage has sent no request, or when its request and the artifact differ.
    #[cfg(feature = "runtime-full")]
    pub(crate) async fn stage_with_candidate(
        &self,
        execution_id: &str,
        stage_id: &str,
    ) -> Result<
        Option<(ModelLaneRoutingExecutionState, Option<super::model_lane::ModelLaneContextBundleArtifactBindingRecord>)>,
        String,
    > {
        let owner = self.clone(); let execution_id = execution_id.to_owned(); let stage_id = stage_id.to_owned();
        self.model_lane_store.with_routing_transition(execution_id.clone(), false, move || async move {
            let Some(execution) = owner.snapshot(&execution_id).await.map_err(super::model_lane::ModelLaneError::InvalidInput)? else {
                return Ok(None);
            };
            let request_id = execution.stages.get(&stage_id)
                .and_then(|stage| stage.authority_request_message_ref.clone());
            let replay = owner.model_lane_store.routing_source_replay(&execution.run_id).await?;
            let request = replay.messages.iter().find(|message| Some(&message.message_id) == request_id.as_ref());
            let candidate = match request {
                Some(request) => owner.model_lane_store
                    .routing_artifact_by_ref(&execution.run_id, &request.payload_ref).await?
                    .filter(|artifact| artifact.artifact_sha256 == request.payload_sha256
                        && super::model_lane::artifact_payload_has_hash(&artifact.payload_json, &request.payload_sha256)),
                None => None,
            };
            Ok(Some((execution, candidate)))
        }).await.map_err(|error| error.to_string())
    }

    async fn stage_input_envelope_source(
        &self,
        execution_id: &str,
        stage_id: &str,
    ) -> Result<String, String> {
        let execution = self
            .snapshot(execution_id)
            .await?
            .ok_or_else(|| format!("unknown routing execution {execution_id}"))?;
        let view = stage_views(&execution.canonical_graph)?
            .into_iter()
            .find(|view| view.stage_id == stage_id)
            .ok_or_else(|| format!("unknown routing stage {stage_id}"))?;
        let model_lane_store = &self.model_lane_store;
        let mut predecessors = Vec::new();
        let mut predecessor_states = Vec::new();
        for dependency in &view.dependencies {
            let Some(stage) = execution.stages.get(dependency) else {
                continue;
            };
            predecessor_states.push(json!({
                "stage_id": stage.stage_id,
                "dispatch_target": stage.dispatch_target,
                "state": stage.state,
                "attempt": stage.attempt,
                "detail": stage.detail,
            }));
            let Some(output_ref) = stage.output_ref.as_deref() else {
                if matches!(
                    stage.state,
                    ModelLaneRoutingStageStateKind::Failed
                        | ModelLaneRoutingStageStateKind::Cancelled
                        | ModelLaneRoutingStageStateKind::Compensated
                ) {
                    continue;
                }
                return Err(format!(
                    "predecessor {dependency} has no artifact reference"
                ));
            };
            let artifact = model_lane_store
                .routing_artifact_by_ref(&execution.run_id, output_ref)
                .await
                .map_err(|err| err.to_string())?
                .ok_or_else(|| format!("predecessor artifact {output_ref} is missing"))?;
            if stage.output_sha256.as_deref() != Some(artifact.artifact_sha256.as_str())
                || !super::model_lane::artifact_payload_has_hash(&artifact.payload_json, &artifact.artifact_sha256)
            {
                return Err(format!(
                    "predecessor artifact {output_ref} hash binding mismatch"
                ));
            }
            predecessors.push(json!({
                "stage_id": stage.stage_id,
                "dispatch_target": stage.dispatch_target,
                "output_ref": output_ref,
                "output_message_ref": stage.output_message_ref,
                "output_sha256": artifact.artifact_sha256,
                "payload": artifact.payload_json,
            }));
        }
        let initial_message_id = execution
            .initial_input_ref
            .as_deref()
            .and_then(|value| value.strip_prefix("model-lane-message://"))
            .ok_or_else(|| {
                "execution initial input is not a ModelLaneMessage reference".to_string()
            })?;
        let initial_projection = model_lane_store
            .routing_source_replay(&execution.run_id)
            .await
            .map_err(|err| err.to_string())?;
        let initial_message = initial_projection
            .messages
            .iter()
            .find(|message| message.message_id == initial_message_id)
            .ok_or_else(|| format!("initial message {initial_message_id} is missing"))?;
        let initial_artifact = model_lane_store
            .routing_artifact_by_ref(&execution.run_id, &initial_message.payload_ref)
            .await
            .map_err(|err| err.to_string())?
            .ok_or_else(|| {
                format!("initial message {initial_message_id} has no payload artifact")
            })?;
        if execution.initial_input_sha256.as_deref()
            != Some(initial_message.payload_sha256.as_str())
            || initial_artifact.artifact_sha256 != initial_message.payload_sha256
            || !super::model_lane::artifact_payload_has_hash(&initial_artifact.payload_json, &initial_message.payload_sha256)
        {
            return Err("initial input payload differs from selecting-decision binding".into());
        }
        serde_json::to_string(&json!({
            "schema_id": "hsk.model_lane_routing_stage_input@1",
            "execution_id": execution.execution_id,
            "run_id": execution.run_id,
            "trace_id": execution.trace_id,
            "locus_ref": execution.locus_ref,
            "stage_id": stage_id,
            "initial_input_ref": execution.initial_input_ref,
            "initial_input_sha256": execution.initial_input_sha256,
            "initial_input_payload": initial_artifact.payload_json,
            "predecessor_states": predecessor_states,
            "predecessor_outputs": predecessors,
        }))
        .map_err(|err| err.to_string())
    }

    pub(crate) async fn record_generated_output(&self, claim: &ModelLaneRoutingStageClaim, state: ModelLaneRoutingStageStateKind, instance_id: Option<String>, lane_id: Option<String>, output: String, detail: Option<String>) -> Result<ModelLaneRoutingExecutionState, String> {
        let owner = self.clone(); let claim = claim.clone();
        self.model_lane_store.with_routing_transition(claim.execution_id.clone(), true, move || async move {
            owner.record_generated_output_source(&claim, state, instance_id, lane_id, output, detail).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| {
            // An error of the step above is `InvalidInput`; a refused commit was logged there.
            if !matches!(error, ModelLaneError::InvalidInput(_)) { log_output_not_stored(&error); }
            error.to_string()
        })
    }

    async fn record_generated_output_source(
        &self,
        claim: &ModelLaneRoutingStageClaim,
        state: ModelLaneRoutingStageStateKind,
        instance_id: Option<String>,
        lane_id: Option<String>,
        output: String,
        detail: Option<String>,
    ) -> Result<ModelLaneRoutingExecutionState, String> {
        let execution_id = claim.execution_id.as_str();
        let stage_id = claim.stage_id.as_str();
        if !matches!(
            state,
            ModelLaneRoutingStageStateKind::Succeeded | ModelLaneRoutingStageStateKind::Joined
        ) {
            return Err("generated output may only complete a successful or joined stage".into());
        }
        let snapshot = self
            .snapshot(execution_id)
            .await?
            .ok_or_else(|| format!("unknown routing execution {execution_id}"))?;
        let stage = snapshot
            .stages
            .get(stage_id)
            .ok_or_else(|| format!("unknown routing stage {stage_id}"))?;
        self.validate_active_claim(claim).await?;
        let cloud_review = if stage_id == "cloud-review" {
            let parsed: CloudReviewOutput = serde_json::from_str(output.trim()).map_err(|err| {
                format!("cloud-review output must be a typed JSON verdict: {err}")
            })?;
            if parsed.review.trim().is_empty() {
                return Err("cloud-review output requires a nonblank review".into());
            }
            Some(parsed)
        } else {
            None
        };
        let predecessor_output_refs: Vec<String> = stage
            .input_refs
            .iter()
            .filter(|input_ref| snapshot.initial_input_ref.as_ref() != Some(*input_ref))
            .cloned()
            .collect();
        let typed_output = match stage_id {
            "cloud-review" => json!({
                "schema_id": "hsk.model_lane_cloud_review_verdict@1",
                "verdict": cloud_review.as_ref().map(|value| &value.verdict),
                "review": cloud_review.as_ref().map(|value| value.review.trim()),
            }),
            "debate-join" => deterministic_debate_adjudication(&output, &predecessor_output_refs)?,
            _ => json!({
                "schema_id": "hsk.model_lane_routing_proposal@1",
                "proposal": output,
            }),
        };
        let output_payload = json!({
            "schema_id": "hsk.model_lane_routing_output@1",
            "artifact_version": "1",
            "execution_id": execution_id,
            "run_id": snapshot.run_id,
            "trace_id": snapshot.trace_id,
            "locus_ref": snapshot.locus_ref,
            "stage_id": stage_id,
            "dispatch_target": stage.dispatch_target,
            "authority_ref": stage.authority_ref,
            "input_refs": stage.input_refs,
            "typed_output": typed_output,
        });
        // The rules for an acknowledgement compute this hash themselves.
        let output_sha256 = crate::storage::surreal::database_json_sha256(&output_payload);
        let output_ref = format!(
            "artifact://model-lane-routing/{execution_id}/{stage_id}/{}/{output_sha256}",
            stage.attempt
        );
        let source_lane_id = lane_id
            .clone()
            .or_else(|| {
                snapshot
                    .stages
                    .values()
                    .find(|candidate| {
                        candidate.lane_id.is_some()
                            && candidate.output_ref.as_ref().is_some_and(|output_ref| {
                                stage
                                    .input_refs
                                    .iter()
                                    .any(|input_ref| input_ref == output_ref)
                            })
                    })
                    .and_then(|candidate| candidate.lane_id.clone())
            })
            .ok_or_else(|| {
                format!("routing output {stage_id} has no canonical source ModelLane")
            })?;
        let model_lane_store = &self.model_lane_store;
        let replay = model_lane_store
            .routing_source_replay(&snapshot.run_id)
            .await
            .map_err(|err| err.to_string())?;
        let source_lane = replay
            .lanes
            .iter()
            .find(|lane| lane.lane_id == source_lane_id)
            .ok_or_else(|| format!("routing output source lane {source_lane_id} missing"))?;
        let mut linked_span_contexts = Vec::new();
        for input_ref in &stage.input_refs {
            let message = if let Some(message_id) = input_ref.strip_prefix("model-lane-message://")
            {
                replay
                    .messages
                    .iter()
                    .find(|candidate| candidate.message_id == message_id)
            } else {
                replay
                    .messages
                    .iter()
                    .find(|candidate| candidate.payload_ref == *input_ref)
            }
            .ok_or_else(|| {
                format!("routing output {stage_id} input {input_ref} has no causal message")
            })?;
            linked_span_contexts.push(message.message_span_id.clone());
        }
        linked_span_contexts.sort();
        linked_span_contexts.dedup();
        if linked_span_contexts.is_empty() {
            return Err(format!(
                "routing output {stage_id} has no causal input span"
            ));
        }
        let message_id = format!("routing-output:{execution_id}:{stage_id}:{}", stage.attempt);
        let created_at_utc =
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(stage.updated_at_unix_ms as i64)
                .ok_or_else(|| format!("routing stage {stage_id} has invalid durable timestamp"))?
                .to_rfc3339();
        // Routing-stage output is an advisory proposal over a durable artifact,
        // not automatically a CRDT mutation. CRDT authority is carried only by
        // an explicit complete CRDT posture whose refs dereference to persisted
        // bytes; ordinary advisory proposals therefore keep every CRDT field
        // null instead of synthesizing `crdt-*://` identifiers.
        let message_kind = if stage_id == "cloud-review" {
            super::model_lane::ModelLaneMessageKind::Critique
        } else if state == ModelLaneRoutingStageStateKind::Joined {
            super::model_lane::ModelLaneMessageKind::Status
        } else {
            super::model_lane::ModelLaneMessageKind::Proposal
        };
        let message = super::model_lane::NewModelLaneMessage {
            message_id: message_id.clone(),
            run_id: snapshot.run_id.clone(),
            trace_id: snapshot.trace_id.clone(),
            message_span_id: format!(
                "routing-output-span:{execution_id}:{stage_id}:{}",
                stage.attempt
            ),
            parent_span_id: Some(snapshot.run_span_id.clone()),
            linked_span_contexts,
            from_lane_id: source_lane_id,
            to_lane: super::model_lane::ModelLaneTarget::Coordinator,
            routing: Some(super::model_lane::ModelLaneRoutingMetadata {
                target_role: "coordinator".into(),
                target_session: snapshot.coordinator_session_id.clone(),
                correlation_id: format!("routing:{execution_id}:{stage_id}"),
                requires_ack: false,
                ack_for: None,
            }),
            kind: message_kind,
            payload_ref: output_ref.clone(),
            payload_sha256: output_sha256.clone(),
            event_ledger_stream_id: source_lane.event_ledger_stream_id.clone(),
            summary: format!("canonical routing output for {stage_id}"),
            authority: super::model_lane::ModelLaneAuthority::Advisory,
            promotion_decision_id: None,
            promotion_gate_ref: None,
            promotion_receipt_ref: None,
            validator_verdict_ref: None,
            operator_decision_ref: None,
            promoted_artifact_ref: None,
            promoted_artifact_sha256: None,
            promoted_artifact_version: None,
            tool_gate_decision_refs: Vec::new(),
            coordinator_session_id: snapshot.coordinator_session_id.clone(),
            work_packet_id: Some(snapshot.work_packet_id.clone()),
            micro_task_id: snapshot.micro_task_id.clone(),
            task_board_id: Some(snapshot.task_board_id.clone()),
            owner_session: snapshot.owner_session.clone(),
            locus_binding: Some(super::model_lane::ModelLaneLocusBinding {
                work_packet_id: snapshot.work_packet_id.clone(),
                micro_task_id: snapshot
                    .micro_task_id
                    .clone()
                    .ok_or_else(|| format!("routing output {stage_id} requires micro_task_id"))?,
                task_board_id: Some(snapshot.task_board_id.clone()),
                coordinator_session_id: snapshot.coordinator_session_id.clone(),
                session_id: source_lane.session_id.clone(),
                model_session_id: source_lane.model_session_id.clone(),
                owner_session: snapshot.owner_session.clone(),
                locus_binding_ref: snapshot.locus_ref.clone(),
            }),
            idempotency_key: format!("routing-output:{execution_id}:{stage_id}:{}", stage.attempt),
            replay_order_key: format!(
                "routing/{execution_id}/{stage_id}/output/{:04}",
                stage.attempt
            ),
            replay_after_event_ledger_seq: Some(stage.event_ledger_seq),
            proposal_ref: None,
            crdt_update_ref: None,
            crdt_base_snapshot_ref: None,
            crdt_state_vector: None,
            crdt_proposal_ref: None,
            crdt_stale_base_ref: None,
            failstate_code: None,
            reason_ref: None,
            recovery_hint_ref: None,
            created_at_utc: created_at_utc.clone(),
            diagnostic_payload: output_payload.clone(),
        };
        let binding = super::model_lane::NewModelLaneContextBundleArtifactBinding {
            artifact_binding_id: format!(
                "routing-output-binding:{execution_id}:{stage_id}:{}",
                stage.attempt
            ),
            run_id: snapshot.run_id.clone(),
            trace_id: snapshot.trace_id.clone(),
            artifact_ref: output_ref.clone(),
            artifact_sha256: output_sha256.clone(),
            content_hash: output_sha256.clone(),
            artifact_kind: "model_lane_routing_output".into(),
            artifact_manifest_ref: format!(
                "manifest://model-lane-routing/{execution_id}/{stage_id}/{}",
                stage.attempt
            ),
            artifact_payload_ref: output_ref.clone(),
            payload_json: output_payload.clone(),
            event_ledger_stream_id: source_lane.event_ledger_stream_id.clone(),
            work_packet_id: snapshot.work_packet_id.clone(),
            micro_task_id: snapshot
                .micro_task_id
                .clone()
                .ok_or_else(|| format!("routing output {stage_id} requires micro_task_id"))?,
            task_board_id: snapshot.task_board_id.clone(),
            owner_session: snapshot.owner_session.clone(),
            idempotency_key: format!(
                "routing-output-binding:{execution_id}:{stage_id}:{}",
                stage.attempt
            ),
            created_at_utc,
            diagnostic_payload: json!({
                "execution_id": execution_id,
                "stage_id": stage_id,
                "attempt": stage.attempt,
                "fencing_token": claim.fencing_token,
            }),
        };
        let output_message_id = (stage.dispatch_target
            != ModelLaneRoutingDispatchTarget::CoordinatorJoin)
            .then_some(message_id);
        let pointer = json!({"schema_id":"hsk.model_lane_routing_output_pointer@1","artifact_ref":output_ref,"message_ref":output_message_id,"artifact_sha256":output_sha256,"typed_output":typed_output});
        let (next, changed) = self.transition(
            &snapshot,
            claim,
            state,
            instance_id,
            lane_id,
            None,
            stage.input_refs.clone(),
            Some(output_ref.clone()),
            output_message_id.clone(),
            Some(output_sha256),
            Some(pointer),
            detail,
        )?;
        let events = events(&next, &changed, "acked", "output")?;
        let (stored, m, b) = self
            .model_lane_store
            .commit_routing_generated_output_atomic(
                snapshot.revision,
                claim,
                next,
                changed,
                "acked",
                (stage.dispatch_target != ModelLaneRoutingDispatchTarget::CoordinatorJoin)
                    .then_some(message),
                binding,
                events,
            )
            .await
            .map_err(|e| {
                log_output_not_stored(&e);
                e.to_string()
            })?;
        if b.inner.artifact_ref != output_ref
            || m.as_ref().map(|v| v.message_id.as_str()) != output_message_id.as_deref()
        {
            return Err("atomic routing output identity mismatch".into());
        }
        Ok(stored)
    }

    pub(crate) async fn complete_authority_stage(
        &self,
        permit: crate::storage::surreal::resource_authority::RoleAuthorityConsumptionPermit,
        execution_id: &str,
        stage_id: &str,
        message_id: &str,
    ) -> ModelLaneResult<ModelLaneRoutingExecutionState> {
        self.model_lane_store.complete_routing_authority_atomic(
            permit, execution_id.to_owned(), stage_id.to_owned(), message_id.to_owned(),
        ).await
    }

    pub(crate) fn project_authority_completion(
        execution: &ModelLaneRoutingExecutionState,
        stage_id: &str,
        message_id: &str,
        message: &ModelLaneMessageRecord,
        artifact: &ModelLaneContextBundleArtifactBindingRecord,
    ) -> ModelLaneResult<RoutingAuthorityCompletionProjection> {
        let stage = execution.stages.get(stage_id).ok_or_else(||
            ModelLaneError::InvalidInput(format!("unknown routing stage {stage_id}")))?;
        if stage.state != ModelLaneRoutingStageStateKind::AwaitingAuthority {
            return Err(ModelLaneError::InvalidInput(format!("stage {stage_id} is not awaiting authority")));
        }
        let authority_request_ref = stage.authority_request_message_ref.as_deref().ok_or_else(||
            ModelLaneError::AuthorityDenied("authority stage has no causal request message".into()))?;
        if message.message_id != message_id
            || stage.lane_id.as_deref() != Some(message.from_lane_id.as_str())
            || message.run_id != execution.run_id
            || message.trace_id != execution.trace_id
            || message.coordinator_session_id != execution.coordinator_session_id
            || message.work_packet_id.as_deref() != Some(execution.work_packet_id.as_str())
            || message.micro_task_id != execution.micro_task_id
            || message.task_board_id.as_deref() != Some(execution.task_board_id.as_str())
            || message.owner_session != execution.owner_session
            || message.routing.as_ref().and_then(|routing| routing.ack_for.as_deref()) != Some(authority_request_ref)
            || message.diagnostic_payload.get("execution_id").and_then(Value::as_str) != Some(execution.execution_id.as_str())
            || message.diagnostic_payload.get("stage_id").and_then(Value::as_str) != Some(stage_id)
        {
            return Err(ModelLaneError::AuthorityDenied(
                "authority message is not bound to its stage, run, owner, task and causal request".into()));
        }
        let authority_ref = stage.authority_ref.as_deref().ok_or_else(||
            ModelLaneError::AuthorityDenied("authority stage has no authority reference".into()))?;
        let valid_authority = match stage.dispatch_target {
            ModelLaneRoutingDispatchTarget::Validator =>
                message.authority == super::model_lane::ModelLaneAuthority::ValidatorVerdict
                    && message.validator_verdict_ref.as_deref() == Some(authority_ref),
            ModelLaneRoutingDispatchTarget::Operator =>
                message.authority == super::model_lane::ModelLaneAuthority::OperatorDecision
                    && message.operator_decision_ref.as_deref() == Some(authority_ref),
            _ => false,
        };
        if !valid_authority {
            return Err(ModelLaneError::AuthorityDenied("message does not satisfy stage authority".into()));
        }
        let payload = artifact.payload_json.clone();
        let hash = message.payload_sha256.clone();
        if artifact.run_id != execution.run_id
            || artifact.trace_id != execution.trace_id
            || artifact.artifact_ref != message.payload_ref
            || !super::model_lane::artifact_payload_has_hash(&payload, &hash)
            || artifact.artifact_sha256 != hash
            || artifact.content_hash != hash
        {
            return Err(ModelLaneError::IntegrityViolation("authority payload differs from its canonical artifact binding".into()));
        }
        // The report of a validator is the text that its runner has signed. It alone chooses the end of the stage.
        let recommendation = if stage.dispatch_target == ModelLaneRoutingDispatchTarget::Validator {
            let report = payload.as_str().and_then(|text| serde_json::from_str::<Value>(text).ok());
            match report.as_ref().and_then(|report| report.get("recommendation")).and_then(Value::as_str) {
                Some(value @ ("recommend_accept" | "recommend_changes")) => Some(value.to_owned()),
                _ => return Err(ModelLaneError::AuthorityDenied(
                    "validator answer recommends neither acceptance nor changes".into())),
            }
        } else { None };
        let (state, detail) = if recommendation.as_deref() == Some("recommend_changes") {
            (ModelLaneRoutingStageStateKind::Failed, Some("the validator recommends changes".to_owned()))
        } else { (ModelLaneRoutingStageStateKind::Succeeded, None) };
        let verdict = recommendation.map(Value::String).or_else(||
            payload.pointer("/diagnostic_payload/verdict").or_else(|| payload.get("verdict")).cloned());
        let claim = ModelLaneRoutingStageClaim {
            execution_id: execution.execution_id.clone(),
            stage_id: stage_id.to_owned(),
            attempt: stage.attempt,
            fencing_token: stage.fencing_token.clone().ok_or_else(||
                ModelLaneError::AuthorityDenied("authority stage has no fencing token".into()))?,
            lease_owner: stage.lease_owner.clone().ok_or_else(||
                ModelLaneError::AuthorityDenied("authority stage has no lease owner".into()))?,
            lease_expires_at_unix_ms: stage.lease_expires_at_unix_ms.ok_or_else(||
                ModelLaneError::AuthorityDenied("authority stage has no lease expiry".into()))?,
            dispatch_target: stage.dispatch_target,
            expected_run_id: stage.expected_run_id.clone(),
            expected_lane_id: stage.expected_lane_id.clone(),
            expected_model_id: stage.expected_model_id.clone(),
            expected_provider: stage.expected_provider,
        };
        let (next_execution, changed_attempt) = Self::transition_with_lease(
            execution, &claim, state,
            stage.instance_id.clone(), stage.lane_id.clone(),
            stage.authority_request_message_ref.clone(), stage.input_refs.clone(),
            Some(message.payload_ref.clone()), Some(message.message_id.clone()), Some(hash.clone()),
            Some(json!({
                "schema_id": "hsk.model_lane_routing_output_pointer@1",
                "artifact_ref": message.payload_ref,
                "message_ref": message.message_id,
                "artifact_sha256": hash,
                "typed_output": {
                    "schema_id": "hsk.model_lane_routing_authority_response_metadata@1",
                    "verdict": verdict,
                },
            })), detail, None,
        ).map_err(ModelLaneError::InvalidInput)?;
        let events = events(&next_execution, &changed_attempt, "acked", "transition")
            .map_err(ModelLaneError::InvalidInput)?;
        Ok(RoutingAuthorityCompletionProjection {
            expected_revision: execution.revision, claim, next_execution, changed_attempt, events,
        })
    }

    pub(crate) async fn recover_expired_claims(&self, id: &str) -> Result<Vec<String>, String> {
        let owner = self.clone(); let id = id.to_owned();
        self.model_lane_store.with_routing_transition(id.clone(), false, move || async move {
            owner.recover_expired_claims_source(&id).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn recover_expired_claims_source(&self, id: &str) -> Result<Vec<String>, String> {
        let mut x = self.snapshot(id).await?.ok_or("unknown execution")?;
        let mut done = vec![];
        for sid in x.stages.keys().cloned().collect::<Vec<_>>() {
            // Also after a stage of this same recover used up its attempts.
            if has_ended_without_result(&x) {
                break;
            }
            let old = x.stages[&sid].clone();
            let expired = matches!(
                old.state,
                ModelLaneRoutingStageStateKind::Claimed
                    | ModelLaneRoutingStageStateKind::InFlight
                    | ModelLaneRoutingStageStateKind::AwaitingAuthority
            ) && old.lease_expires_at_unix_ms.is_some_and(|v| v <= now_ms());
            let interrupted = old.state == ModelLaneRoutingStageStateKind::Compensated
                && old.detail.as_deref() == Some("expired lease compensated; requeue pending");
            if !expired && !interrupted {
                continue;
            }
            if expired {
                let rev = x.revision;
                let mut compensated = old.clone();
                compensated.state = ModelLaneRoutingStageStateKind::Compensated;
                compensated.lease_owner = None;
                compensated.fencing_token = None;
                compensated.lease_expires_at_unix_ms = None;
                compensated.detail = Some("expired lease compensated; requeue pending".into());
                compensated.updated_at_unix_ms = now_ms();
                x.stages.insert(sid.clone(), compensated.clone());
                x.revision = rev + 1;
                let e = events(&x, &compensated, "compensated", "compensate")?;
                x = self
                    .model_lane_store
                    .commit_routing_execution_atomic(rev, None, x, compensated, "compensated", e)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let rev = x.revision;
            let a = requeue_or_fail(&mut x, &sid)?;
            if a.state == ModelLaneRoutingStageStateKind::Scheduled {
                done.push(sid)
            }
            let status = routing_expected_outbox_status(a.state);
            let e = events(&x, &a, status, "recover")?;
            x = self
                .model_lane_store
                .commit_routing_execution_atomic(rev, None, x, a, status, e)
                .await
                .map_err(|e| e.to_string())?
        }
        Ok(done)
    }
    pub(crate) async fn expired_stage_attempts(&self, id: &str) -> Result<Vec<(String, u32, String)>, String> {
        let owner = self.clone(); let id = id.to_owned();
        self.model_lane_store.with_routing_transition(id.clone(), false, move || async move {
            owner.expired_stage_attempts_source(&id).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn expired_stage_attempts_source(
        &self,
        id: &str,
    ) -> Result<Vec<(String, u32, String)>, String> {
        let x = self.snapshot(id).await?.ok_or("unknown execution")?;
        Ok(x.stages
            .values()
            .filter(|v| v.lease_expires_at_unix_ms.is_some_and(|e| e <= now_ms()))
            .filter_map(|v| {
                v.instance_id
                    .clone()
                    .map(|i| (v.stage_id.clone(), v.attempt, i))
            })
            .collect())
    }
    pub(crate) async fn cancel_execution(&self, id: &str, reason: impl Into<String>) -> Result<ModelLaneRoutingExecutionState, String> {
        let owner = self.clone(); let id = id.to_owned(); let reason = reason.into();
        self.model_lane_store.with_routing_transition(id.clone(), false, move || async move {
            owner.cancel_execution_source(&id, reason).await.map_err(super::model_lane::ModelLaneError::InvalidInput)
        }).await.map_err(|error| error.to_string())
    }

    async fn cancel_execution_source(
        &self,
        id: &str,
        reason: impl Into<String>,
    ) -> Result<ModelLaneRoutingExecutionState, String> {
        let reason = reason.into();
        let mut x = self.snapshot(id).await?.ok_or("unknown execution")?;
        while let Some((stage, outbox_status)) = next_cancel_step(&mut x, &reason) {
            let expected_revision = x.revision - 1;
            let e = events(&x, &stage, outbox_status, "cancel")?;
            x = self
                .model_lane_store
                .commit_routing_execution_atomic(
                    expected_revision,
                    None,
                    x,
                    stage,
                    outbox_status,
                    e,
                )
                .await
                .map_err(|e| e.to_string())?
        }
        Ok(x)
    }
}

/// Logs why the output of a stage was not stored; the caller of the route learns only that the launch failed. An
/// engine error can quote a stored value, so it gives only its kind here.
fn log_output_not_stored(error: &ModelLaneError) {
    use crate::storage::surreal::SurrealStorageError;
    let reason = match error {
        ModelLaneError::IntegrityViolation(text) | ModelLaneError::AuthorityDenied(text)
        | ModelLaneError::InvalidInput(text) => text.as_str(),
        ModelLaneError::Surreal(SurrealStorageError::InvalidModelLaneRecord { reason }) => *reason,
        ModelLaneError::Surreal(SurrealStorageError::Database(error)) => error.kind_str(),
        _ => "another storage error",
    };
    tracing::error!(target: "handshake_core::swarm_orchestration", reason, "the output of a routing stage was not stored");
}

/// Whether no stage may start any more: a failed execution has no successor for any policy, and a stage
/// that is still open in it stays as it is stored until a cancel ends it.
fn has_ended_without_result(x: &ModelLaneRoutingExecutionState) -> bool {
    matches!(
        x.status,
        ModelLaneRoutingExecutionStatus::Failed | ModelLaneRoutingExecutionStatus::Cancelled
    )
}

/// Changes `x` to the state that a recover stores for a compensated stage, and returns the stage. The last
/// attempt fails, which ends the execution unless a successor is ready.
fn requeue_or_fail(
    x: &mut ModelLaneRoutingExecutionState,
    stage_id: &str,
) -> Result<ModelLaneRoutingStageState, String> {
    let mut stage = x.stages.get(stage_id).cloned().ok_or("unknown stage")?;
    let exhausted = stage.attempt >= MAX_STAGE_ATTEMPTS;
    if exhausted {
        stage.state = ModelLaneRoutingStageStateKind::Failed;
    } else {
        stage.state = ModelLaneRoutingStageStateKind::Scheduled;
        stage.attempt += 1;
    }
    stage.lease_owner = None;
    stage.fencing_token = None;
    stage.lease_expires_at_unix_ms = None;
    stage.updated_at_unix_ms = now_ms();
    x.stages.insert(stage_id.to_owned(), stage.clone());
    x.revision += 1;
    if exhausted {
        refresh_execution_status(x)?;
    }
    Ok(stage)
}

/// Changes `x` to the next state that a cancel stores, and returns the stage and the outbox status that
/// are written with it. `None` once nothing is left to cancel.
///
/// Each step ends one stage. An execution that already failed or succeeded keeps that end. An execution
/// whose stages have all ended can still be open, for example a local-first one whose local attempt was
/// cancelled. It is ended by one step that writes its latest stage again without a change, because every
/// stored revision names a stage.
fn next_cancel_step(
    x: &mut ModelLaneRoutingExecutionState,
    reason: &str,
) -> Option<(ModelLaneRoutingStageState, &'static str)> {
    let open = x.stages.values_mut().find(|s| !s.state.is_terminal());
    let stage = if let Some(stage) = open {
        stage.state = ModelLaneRoutingStageStateKind::Cancelled;
        stage.detail = Some(reason.to_owned());
        stage.lease_owner = None;
        stage.fencing_token = None;
        stage.lease_expires_at_unix_ms = None;
        stage.updated_at_unix_ms = now_ms();
        stage.clone()
    } else if matches!(
        x.status,
        ModelLaneRoutingExecutionStatus::Running
            | ModelLaneRoutingExecutionStatus::AwaitingAuthority
    ) {
        x.stages
            .values()
            .max_by_key(|stage| stage.updated_at_unix_ms)?
            .clone()
    } else {
        return None;
    };
    if !matches!(
        x.status,
        ModelLaneRoutingExecutionStatus::Failed | ModelLaneRoutingExecutionStatus::Succeeded
    ) {
        x.status = ModelLaneRoutingExecutionStatus::Cancelled;
        x.cancel_reason = Some(reason.to_owned());
    }
    x.revision += 1;
    let outbox_status = routing_expected_outbox_status(stage.state);
    Some((stage, outbox_status))
}

fn check_run(r: &ModelLaneRunRecord, c: &ModelLaneRoutingExecutionContext) -> Result<(), String> {
    if r.run_id != c.run_id
        || r.trace_id != c.trace_id
        || r.run_span_id != c.run_span_id
        || r.coordinator_session_id != c.coordinator_session_id
        || r.work_packet_id.as_deref() != Some(&c.work_packet_id)
        || r.micro_task_id != c.micro_task_id
        || r.task_board_id.as_deref() != Some(&c.task_board_id)
        || r.owner_session != c.owner_session
    {
        return Err("run context mismatch".into());
    }
    Ok(())
}
fn check_launches(
    x: &ModelLaneRoutingExecutionState,
    ls: &[ModelLaneRoutingStageLaunch],
) -> Result<(), String> {
    let vs = stage_views(&x.canonical_graph)?;
    let mut seen = BTreeSet::new();
    for l in ls {
        if !seen.insert(&l.stage_id) {
            return Err("duplicate launch".into());
        }
        let v = vs
            .iter()
            .find(|v| v.stage_id == l.stage_id)
            .ok_or("unknown launch stage")?;
        let p = x
            .canonical_launch_plan
            .iter()
            .find(|p| p.stage_id == l.stage_id)
            .ok_or("missing launch plan")?;
        if l.expected_run_id != x.run_id || p.dispatch_target != v.dispatch_target {
            return Err("launch authority mismatch".into());
        }
        if matches!(
            v.dispatch_target,
            ModelLaneRoutingDispatchTarget::LocalModel | ModelLaneRoutingDispatchTarget::CloudModel
        ) {
            let r = l.request.as_ref().ok_or("missing spawn request")?;
            let d = r
                .dexterity_launch
                .as_ref()
                .ok_or("missing launch contract")?;
            if l.generate_request.is_none()
                || d.run_id != l.expected_run_id
                || d.lane_id != l.expected_lane_id
                || r.instance_id.model_id.to_string() != l.expected_model_id
                || r.provider != l.expected_provider
                || p.lane_id.as_deref() != Some(&l.expected_lane_id)
                || p.model_id.as_deref() != Some(&l.expected_model_id)
                || p.provider != l.expected_provider
            {
                return Err("model launch mismatch".into());
            }
        }
    }
    Ok(())
}

/// The key of the diagnostic payload of a selecting decision that names the model of every model stage, by stage id.
pub(crate) const STAGE_MODELS: &str = "routing_stage_models";

/// The model that a selecting decision names for a stage, or that a launch asks for. The model id of the launch
/// plan does not tell: it is only the identity of the planned session. A local model is known by its artifact,
/// because the catalog gives it a new id at every start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum RoutingStageModel {
    Local {
        artifact_sha256: String,
    },
    OfficialCli {
        official_cli_provider: String,
        model: String,
    },
    Byok {
        byok_provider: ByokCloudProvider,
        model: String,
    },
}

impl RoutingStageModel {
    /// The model that `request` starts. `None` when the request does not name it completely.
    pub(crate) fn of_request(request: &SpawnRequest) -> Option<Self> {
        match request.provider.unwrap_or(ProviderKind::Local) {
            ProviderKind::Local => Some(Self::Local {
                artifact_sha256: request.model_artifact_sha256.clone()?,
            }),
            ProviderKind::OfficialCli => Some(Self::OfficialCli {
                official_cli_provider: request.official_cli_provider.clone()?,
                model: request.cloud_model_name.clone()?,
            }),
            ProviderKind::ByokCloud => Some(Self::Byok {
                byok_provider: request.byok_cloud_provider?,
                model: request.cloud_model_name.clone()?,
            }),
            ProviderKind::ExternalCompat => None,
        }
    }

    /// The form that a selecting decision stores, for an error or a stage detail.
    pub(crate) fn describe(model: Option<&Self>) -> String {
        model
            .and_then(|model| serde_json::to_string(model).ok())
            .unwrap_or_else(|| "an unknown model".into())
    }

    fn can_run(&self, target: ModelLaneRoutingDispatchTarget) -> bool {
        let is_name = |name: &str| !name.is_empty() && name.trim() == name;
        match (target, self) {
            (ModelLaneRoutingDispatchTarget::LocalModel, Self::Local { artifact_sha256 }) => {
                artifact_sha256.len() == 64
                    && artifact_sha256
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            }
            (
                ModelLaneRoutingDispatchTarget::CloudModel,
                Self::OfficialCli {
                    official_cli_provider,
                    model,
                },
            ) => CliBridgeProvider::from_id(official_cli_provider).is_some() && is_name(model),
            (ModelLaneRoutingDispatchTarget::CloudModel, Self::Byok { model, .. }) => is_name(model),
            _ => false,
        }
    }
}

/// The models that a selecting decision names for the model stages of `graph`. `None` when its payload has no such
/// key. Otherwise the key must hold exactly one readable entry for each model stage and nothing else.
pub(crate) fn planned_stage_models(
    graph: &ModelLaneRoutingGraph,
    diagnostic_payload: &Value,
) -> Result<Option<BTreeMap<String, RoutingStageModel>>, String> {
    let Some(named) = diagnostic_payload.get(STAGE_MODELS) else {
        return Ok(None);
    };
    let named = named
        .as_object()
        .ok_or_else(|| format!("{STAGE_MODELS} is not an object"))?;
    let mut models = BTreeMap::new();
    for stage in &graph.stages {
        if !matches!(
            stage.target,
            ModelLaneRoutingDispatchTarget::LocalModel | ModelLaneRoutingDispatchTarget::CloudModel
        ) {
            continue;
        }
        let model = named
            .get(&stage.stage_id)
            // Without this a list with the values in order would be read too.
            .filter(|entry| entry.is_object())
            .and_then(|entry| RoutingStageModel::deserialize(entry).ok())
            .filter(|model| model.can_run(stage.target))
            .ok_or_else(|| {
                format!(
                    "{STAGE_MODELS} has no readable entry for model stage {}",
                    stage.stage_id
                )
            })?;
        models.insert(stage.stage_id.clone(), model);
    }
    if let Some(other) = named.keys().find(|stage_id| !models.contains_key(*stage_id)) {
        return Err(format!(
            "{STAGE_MODELS} names {other}, which is no model stage of the plan"
        ));
    }
    Ok(Some(models))
}

/// Compares every given launch of a model stage, also of one that has ended or is not ready yet.
pub(crate) fn check_stage_models(
    models: &BTreeMap<String, RoutingStageModel>,
    launches: &[ModelLaneRoutingStageLaunch],
) -> Result<(), String> {
    for launch in launches {
        let Some(planned) = models.get(&launch.stage_id) else {
            continue;
        };
        let chosen = launch
            .request
            .as_ref()
            .and_then(RoutingStageModel::of_request);
        if chosen.as_ref() != Some(planned) {
            return Err(format!(
                "routing stage {} would launch {}, but its selecting decision names {}",
                launch.stage_id,
                RoutingStageModel::describe(chosen.as_ref()),
                RoutingStageModel::describe(Some(planned)),
            ));
        }
    }
    Ok(())
}

fn stage(
    x: &ModelLaneRoutingExecutionState,
    v: &StageView,
    n: u32,
) -> Result<ModelLaneRoutingStageState, String> {
    let p = x
        .canonical_launch_plan
        .iter()
        .find(|p| p.stage_id == v.stage_id)
        .ok_or("missing stage plan")?;
    let mut ins = predecessor_output_refs(v, &x.stages);
    if let Some(i) = x.initial_input_ref.clone() {
        ins.push(i)
    }
    Ok(ModelLaneRoutingStageState {
        stage_id: v.stage_id.clone(),
        state: ModelLaneRoutingStageStateKind::Scheduled,
        attempt: n,
        dispatch_target: v.dispatch_target,
        expected_run_id: x.run_id.clone(),
        expected_lane_id: p.lane_id.clone().unwrap_or_default(),
        expected_model_id: p.model_id.clone().unwrap_or_default(),
        expected_provider: p.provider,
        instance_id: None,
        lane_id: None,
        input_refs: ins,
        output_ref: None,
        output_message_ref: None,
        authority_request_message_ref: None,
        output_sha256: None,
        output_payload: None,
        authority_ref: authority_for_stage(v, &x.authority)?,
        lease_owner: None,
        fencing_token: None,
        lease_expires_at_unix_ms: None,
        detail: None,
        event_ledger_event_id: String::new(),
        event_ledger_seq: 0,
        updated_at_unix_ms: now_ms(),
    })
}
fn claim(x: &ModelLaneRoutingExecutionState, c: &ModelLaneRoutingStageClaim) -> Result<(), String> {
    let a = x.stages.get(&c.stage_id).ok_or("unknown stage")?;
    if c.execution_id != x.execution_id
        || a.attempt != c.attempt
        || a.lease_owner.as_deref() != Some(&c.lease_owner)
        || a.fencing_token.as_deref() != Some(&c.fencing_token)
        || a.lease_expires_at_unix_ms.is_none_or(|v| v < now_ms())
    {
        return Err("stale routing claim".into());
    }
    Ok(())
}
fn events(
    x: &ModelLaneRoutingExecutionState,
    a: &ModelLaneRoutingStageState,
    status: &str,
    act: &str,
) -> Result<Vec<NewKernelEvent>, String> {
    let k = if a.state.is_success() {
        KernelEventType::ModelResponseRecorded
    } else if matches!(
        a.state,
        ModelLaneRoutingStageStateKind::Failed
            | ModelLaneRoutingStageStateKind::Cancelled
            | ModelLaneRoutingStageStateKind::Compensated
    ) {
        KernelEventType::SessionFailed
    } else {
        KernelEventType::ModelAdapterInvoked
    };
    let aid = format!("{}:{}:{}", x.execution_id, a.stage_id, a.attempt);
    let oid = format!(
        "routing-command:{}:{}:{}",
        x.execution_id, a.stage_id, a.attempt
    );
    let e = |t: &str, id: &str, key: String, p: Value| {
        NewKernelEvent::builder(
            x.run_id.clone(),
            x.execution_id.clone(),
            k.clone(),
            KernelActor::ModelAdapter("DexterityRoutingExecutor".into()),
        )
        .aggregate(t, id)
        .idempotency_key(key)
        .correlation_id(format!("dexterity-routing:{}", x.execution_id))
        .source_component(SOURCE_COMPONENT)
        .payload(p)
        .build()
        .map_err(|e| e.to_string())
    };
    Ok(vec![
        e(
            "model_lane_routing_execution",
            &x.execution_id,
            format!("routing:{act}:execution:{}:{}", x.execution_id, x.revision),
            json!({"schema_id":ROUTING_EXECUTION_SCHEMA_ID,"record":x}),
        )?,
        e(
            "model_lane_routing_stage_attempt",
            &aid,
            format!("routing:{act}:attempt:{aid}:{}", x.revision),
            json!({"schema_id":ROUTING_STAGE_ATTEMPT_SCHEMA_ID,"record":a}),
        )?,
        e(
            "model_lane_routing_outbox",
            &oid,
            format!("routing:{act}:outbox:{oid}:{}", x.revision),
            json!({"schema_id":ROUTING_OUTBOX_SCHEMA_ID,"status":status}),
        )?,
    ])
}
/// The outbox status and the events that are stored with a claimed transition of stage `a`.
fn transition_events(
    x: &ModelLaneRoutingExecutionState,
    a: &ModelLaneRoutingStageState,
) -> Result<(&'static str, Vec<NewKernelEvent>), String> {
    let status = routing_expected_outbox_status(a.state);
    Ok((status, events(x, a, status, "transition")?))
}
pub(crate) fn validate_launch_plan(
    graph: &ModelLaneRoutingGraph,
    plan: &[ModelLaneRoutingStageLaunchPlan],
) -> Result<(), String> {
    if plan.len() != graph.stages.len() {
        return Err(
            "selecting decision launch plan must cover every canonical stage exactly once".into(),
        );
    }
    let mut seen = std::collections::BTreeSet::new();
    for stage in &graph.stages {
        let entry = plan
            .iter()
            .find(|entry| entry.stage_id == stage.stage_id)
            .ok_or_else(|| format!("selecting decision launch plan omits {}", stage.stage_id))?;
        if !seen.insert(entry.stage_id.as_str()) || entry.dispatch_target != stage.target {
            return Err(format!(
                "selecting decision launch plan conflicts with {}",
                stage.stage_id
            ));
        }
        match stage.target {
            ModelLaneRoutingDispatchTarget::LocalModel
            | ModelLaneRoutingDispatchTarget::CloudModel => {
                if entry.lane_id.as_deref().map_or(true, str::is_empty)
                    || entry.model_id.as_deref().map_or(true, str::is_empty)
                {
                    return Err(format!(
                        "model stage {} requires planned lane and model",
                        stage.stage_id
                    ));
                }
                if stage.target == ModelLaneRoutingDispatchTarget::CloudModel
                    && !matches!(
                        entry.provider,
                        Some(
                            crate::model_runtime::ProviderKind::ByokCloud
                                | crate::model_runtime::ProviderKind::OfficialCli
                        )
                    )
                {
                    return Err(format!(
                        "cloud stage {} requires a cloud provider plan",
                        stage.stage_id
                    ));
                }
            }
            ModelLaneRoutingDispatchTarget::Validator
            | ModelLaneRoutingDispatchTarget::Operator => {
                if entry.lane_id.as_deref().map_or(true, str::is_empty)
                    || entry.model_id.is_some()
                    || entry.provider.is_some()
                {
                    return Err(format!(
                        "authority stage {} requires only its authority lane",
                        stage.stage_id
                    ));
                }
            }
            ModelLaneRoutingDispatchTarget::CoordinatorJoin => {
                if entry.lane_id.is_some() || entry.model_id.is_some() || entry.provider.is_some() {
                    return Err(format!(
                        "coordinator join {} cannot carry a launch",
                        stage.stage_id
                    ));
                }
            }
        }
    }
    Ok(())
}

fn deterministic_debate_adjudication(
    envelope: &str,
    predecessor_refs: &[String],
) -> Result<Value, String> {
    let parsed: Value = serde_json::from_str(envelope)
        .map_err(|err| format!("debate join requires canonical input envelope: {err}"))?;
    let predecessors = parsed
        .get("predecessor_outputs")
        .and_then(Value::as_array)
        .ok_or_else(|| "debate join input has no predecessor outputs".to_string())?;
    if predecessors.len() != 2 {
        return Err("debate adjudication requires exactly two predecessor outputs".into());
    }
    let mut candidates = Vec::new();
    for predecessor in predecessors {
        let reference = predecessor
            .get("output_ref")
            .and_then(Value::as_str)
            .ok_or_else(|| "debate predecessor has no output_ref".to_string())?;
        let proposal = predecessor
            .pointer("/payload/typed_output/proposal")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("debate predecessor {reference} has no typed proposal"))?;
        if proposal.trim().is_empty() {
            return Err(format!(
                "debate predecessor {reference} has a blank proposal"
            ));
        }
        candidates.push((reference.to_string(), proposal.trim().to_string()));
    }
    let same = candidates[0].1.eq_ignore_ascii_case(&candidates[1].1);
    candidates.sort_by(|left, right| {
        canonical_sha256(&Value::String(left.1.clone()))
            .unwrap_or_default()
            .cmp(&canonical_sha256(&Value::String(right.1.clone())).unwrap_or_default())
            .then_with(|| left.0.cmp(&right.0))
    });
    let selected = &candidates[0];
    Ok(json!({
        "schema_id": "hsk.model_lane_parallel_debate_adjudication@1",
        "decision": if same { "consensus" } else { "selected_canonical_candidate" },
        "rationale": if same {
            "both proposals are textually equivalent after trimming and case folding"
        } else {
            "proposals conflict; selected the lowest canonical SHA-256 with artifact-ref tie-break"
        },
        "selected_output_ref": selected.0,
        "selected_output": selected.1,
        "predecessor_refs": predecessor_refs,
    }))
}

/// Test seam (MT-172 batch-12, host-lead decision): runs the production ParallelDebate
/// `debate-join` adjudication over a canonical stage-input envelope. Delegates to the same
/// private function `record_generated_output_source` uses; adds no behaviour and no
/// production path.
#[cfg(any(test, feature = "test-utils"))]
#[doc(hidden)]
pub fn test_parallel_debate_adjudication(
    envelope: &str,
    predecessor_refs: &[String],
) -> Result<Value, String> {
    deterministic_debate_adjudication(envelope, predecessor_refs)
}

fn initial_execution(
    execution_id: &str,
    canonical_graph: Value,
    graph_hash: String,
    authority: &ModelLaneRoutingAuthority,
    context: ModelLaneRoutingExecutionContext,
    selecting_decision_id: &str,
    selecting_decision_event_id: &str,
    selecting_decision_event_seq: i64,
    canonical_launch_plan: Vec<ModelLaneRoutingStageLaunchPlan>,
    canonical_launch_plan_sha256: String,
) -> ModelLaneRoutingExecutionState {
    ModelLaneRoutingExecutionState {
        schema_id: ROUTING_EXECUTION_SCHEMA_ID.into(),
        execution_id: execution_id.into(),
        run_id: context.run_id,
        selecting_decision_id: selecting_decision_id.into(),
        selecting_decision_event_id: selecting_decision_event_id.into(),
        selecting_decision_event_seq,
        trace_id: context.trace_id,
        run_span_id: context.run_span_id,
        coordinator_session_id: context.coordinator_session_id,
        locus_ref: context.locus_ref,
        work_packet_id: context.work_packet_id,
        micro_task_id: context.micro_task_id,
        task_board_id: context.task_board_id,
        owner_session: context.owner_session,
        canonical_graph,
        canonical_graph_sha256: graph_hash,
        canonical_launch_plan,
        canonical_launch_plan_sha256,
        authority: authority.clone(),
        initial_input_ref: Some(context.initial_input_ref),
        initial_input_sha256: Some(context.initial_input_sha256),
        status: ModelLaneRoutingExecutionStatus::Running,
        failure_reason: None,
        cancel_reason: None,
        revision: 0,
        stages: BTreeMap::new(),
        event_ledger_event_id: String::new(),
        event_ledger_seq: 0,
    }
}

pub(crate) fn canonical_sha256(value: &Value) -> Result<String, String> {
    Ok(format!("{:x}", Sha256::digest(canonical_json_bytes(value))))
}

fn execution_record_without_self_pointer(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.remove("event_ledger_event_id");
        object.remove("event_ledger_seq");
    }
    value
}

fn attempt_record_without_self_pointer(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.remove("event_ledger_event_id");
        object.remove("event_ledger_seq");
    }
    value
}

fn record_without_generated_event_fields(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.remove("event_ledger_event_id");
        object.remove("event_ledger_seq");
        object.remove("event_stream_version");
        object.remove("transaction_seq");
    }
    value
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn stage_views(graph: &Value) -> Result<Vec<StageView>, String> {
    let stages = graph
        .get("stages")
        .and_then(Value::as_array)
        .ok_or_else(|| "canonical routing graph has no stages array".to_string())?;
    stages
        .iter()
        .map(|stage| {
            let object = stage
                .as_object()
                .ok_or_else(|| "canonical routing stage is not an object".to_string())?;
            let stage_id = string_field(object, &["stage_id", "id"])?;
            let target_value = value_field(object, &["dispatch_target", "target"])?;
            let dispatch_target = serde_json::from_value(target_value.clone())
                .map_err(|err| format!("invalid dispatch target for {stage_id}: {err}"))?;
            let dependencies = object
                .get("depends_on")
                .or_else(|| object.get("dependencies"))
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let activation = object
                .get("activation")
                .and_then(enum_name)
                .unwrap_or_else(|| "always".into());
            let gate = object
                .get("authority_gate")
                .or_else(|| object.get("gate"))
                .and_then(enum_name)
                .unwrap_or_else(|| "none".into());
            Ok(StageView {
                stage_id,
                dispatch_target,
                dependencies,
                activation,
                gate,
            })
        })
        .collect()
}

fn authority_for_stage(
    stage: &StageView,
    authority: &ModelLaneRoutingAuthority,
) -> Result<Option<String>, String> {
    let gate = stage.gate.replace('_', "");
    match (&stage.dispatch_target, gate.as_str()) {
        (ModelLaneRoutingDispatchTarget::CloudModel, _) | (_, "cloudconsent") => authority
            .cloud_consent_receipt_ref
            .clone()
            .map(Some)
            .ok_or_else(|| format!("stage {} requires a cloud consent receipt", stage.stage_id)),
        (ModelLaneRoutingDispatchTarget::Validator, _) | (_, "validatorauthority") => authority
            .validator_authority_ref
            .clone()
            .map(Some)
            .ok_or_else(|| format!("stage {} requires validator authority", stage.stage_id)),
        (ModelLaneRoutingDispatchTarget::Operator, _) | (_, "operatorauthority") => authority
            .operator_authority_ref
            .clone()
            .map(Some)
            .ok_or_else(|| format!("stage {} requires operator authority", stage.stage_id)),
        _ => Ok(None),
    }
}

fn predecessor_output_refs(
    stage: &StageView,
    states: &BTreeMap<String, ModelLaneRoutingStageState>,
) -> Vec<String> {
    stage
        .dependencies
        .iter()
        .filter_map(|dependency| states.get(dependency))
        .filter_map(|state| state.output_ref.clone())
        .collect()
}

fn is_ready(stage: &StageView, states: &BTreeMap<String, ModelLaneRoutingStageState>) -> bool {
    if stage.dependencies.is_empty() {
        return true;
    }
    let dependencies: Option<Vec<&ModelLaneRoutingStageState>> = stage
        .dependencies
        .iter()
        .map(|dependency| states.get(dependency))
        .collect();
    let Some(dependencies) = dependencies else {
        return false;
    };
    if !dependencies.iter().all(|state| state.state.is_terminal()) {
        return false;
    }
    match stage.activation.replace('_', "").as_str() {
        "afterfailure" => dependencies
            .iter()
            .any(|state| state.state == ModelLaneRoutingStageStateKind::Failed),
        "aftersuccess" => dependencies.iter().all(|state| state.state.is_success()),
        _ => dependencies.iter().all(|state| state.state.is_success()),
    }
}

fn refresh_execution_status(execution: &mut ModelLaneRoutingExecutionState) -> Result<(), String> {
    if execution
        .stages
        .values()
        .any(|stage| stage.state == ModelLaneRoutingStageStateKind::AwaitingAuthority)
    {
        execution.status = ModelLaneRoutingExecutionStatus::AwaitingAuthority;
        return Ok(());
    }
    let policy = execution
        .canonical_graph
        .get("policy")
        .and_then(enum_name)
        .unwrap_or_default()
        .replace('_', "");
    let succeeded = |id: &str| {
        execution
            .stages
            .get(id)
            .is_some_and(|stage| stage.state.is_success())
    };
    let failed = |id: &str| {
        execution
            .stages
            .get(id)
            .is_some_and(|stage| stage.state == ModelLaneRoutingStageStateKind::Failed)
    };
    let terminal_success = match policy.as_str() {
        "localfirst" => succeeded("local-attempt") || succeeded("cloud-escalation"),
        "cloudreview" => succeeded("cloud-review"),
        "cloudplanlocalexecute" => succeeded("local-execute"),
        "paralleldebate" => succeeded("debate-join"),
        "validatorlane" => succeeded("validator-verdict"),
        "operatorlane" => succeeded("operator-decision"),
        _ => false,
    };
    if terminal_success {
        execution.status = ModelLaneRoutingExecutionStatus::Succeeded;
        return Ok(());
    }
    let terminal_failure = match policy.as_str() {
        "localfirst" => failed("cloud-escalation"),
        "cloudreview" => failed("local-candidate") || failed("cloud-review"),
        "cloudplanlocalexecute" => failed("cloud-plan") || failed("local-execute"),
        "paralleldebate" => {
            failed("debate-local") || failed("debate-cloud") || failed("debate-join")
        }
        "validatorlane" => failed("validation-candidate") || failed("validator-verdict"),
        "operatorlane" => failed("operator-candidate") || failed("operator-decision"),
        _ => false,
    };
    if terminal_failure {
        execution.status = ModelLaneRoutingExecutionStatus::Failed;
        execution.failure_reason = Some("canonical routing terminal stage failed".into());
    } else {
        execution.status = ModelLaneRoutingExecutionStatus::Running;
    }
    Ok(())
}

fn valid_transition(
    from: ModelLaneRoutingStageStateKind,
    to: ModelLaneRoutingStageStateKind,
) -> bool {
    matches!(
        (from, to),
        (
            ModelLaneRoutingStageStateKind::Scheduled,
            ModelLaneRoutingStageStateKind::Claimed
        ) | (
            ModelLaneRoutingStageStateKind::Scheduled,
            ModelLaneRoutingStageStateKind::InFlight
        ) | (
            ModelLaneRoutingStageStateKind::Scheduled,
            ModelLaneRoutingStageStateKind::Failed
        ) | (
            ModelLaneRoutingStageStateKind::Scheduled,
            ModelLaneRoutingStageStateKind::Joined
        ) | (
            ModelLaneRoutingStageStateKind::Claimed,
            ModelLaneRoutingStageStateKind::InFlight
        ) | (
            ModelLaneRoutingStageStateKind::Claimed,
            ModelLaneRoutingStageStateKind::AwaitingAuthority
        ) | (
            ModelLaneRoutingStageStateKind::Claimed,
            ModelLaneRoutingStageStateKind::Failed
        ) | (
            ModelLaneRoutingStageStateKind::Claimed,
            ModelLaneRoutingStageStateKind::Joined
        ) | (
            ModelLaneRoutingStageStateKind::Claimed,
            ModelLaneRoutingStageStateKind::Cancelled
        ) | (
            ModelLaneRoutingStageStateKind::Claimed,
            ModelLaneRoutingStageStateKind::Compensated
        ) | (
            ModelLaneRoutingStageStateKind::InFlight,
            ModelLaneRoutingStageStateKind::Succeeded
        ) | (
            ModelLaneRoutingStageStateKind::InFlight,
            ModelLaneRoutingStageStateKind::Joined
        ) | (
            ModelLaneRoutingStageStateKind::InFlight,
            ModelLaneRoutingStageStateKind::Failed
        ) | (
            ModelLaneRoutingStageStateKind::InFlight,
            ModelLaneRoutingStageStateKind::Cancelled
        ) | (
            ModelLaneRoutingStageStateKind::InFlight,
            ModelLaneRoutingStageStateKind::Compensated
        ) | (
            ModelLaneRoutingStageStateKind::AwaitingAuthority,
            ModelLaneRoutingStageStateKind::Succeeded
        ) | (
            ModelLaneRoutingStageStateKind::AwaitingAuthority,
            ModelLaneRoutingStageStateKind::Failed
        ) | (
            ModelLaneRoutingStageStateKind::AwaitingAuthority,
            ModelLaneRoutingStageStateKind::Cancelled
        )
    )
}

fn execution_status_name(status: ModelLaneRoutingExecutionStatus) -> &'static str {
    match status {
        ModelLaneRoutingExecutionStatus::Running => "running",
        ModelLaneRoutingExecutionStatus::AwaitingAuthority => "awaiting_authority",
        ModelLaneRoutingExecutionStatus::Succeeded => "succeeded",
        ModelLaneRoutingExecutionStatus::Failed => "failed",
        ModelLaneRoutingExecutionStatus::Cancelled => "cancelled",
    }
}

fn stage_kind_name(state: ModelLaneRoutingStageStateKind) -> &'static str {
    match state {
        ModelLaneRoutingStageStateKind::Scheduled => "scheduled",
        ModelLaneRoutingStageStateKind::Claimed => "claimed",
        ModelLaneRoutingStageStateKind::InFlight => "in_flight",
        ModelLaneRoutingStageStateKind::AwaitingAuthority => "awaiting_authority",
        ModelLaneRoutingStageStateKind::Succeeded => "succeeded",
        ModelLaneRoutingStageStateKind::Failed => "failed",
        ModelLaneRoutingStageStateKind::Joined => "joined",
        ModelLaneRoutingStageStateKind::Cancelled => "cancelled",
        ModelLaneRoutingStageStateKind::Compensated => "compensated",
    }
}

fn dispatch_target_name(target: &ModelLaneRoutingDispatchTarget) -> &'static str {
    match target {
        ModelLaneRoutingDispatchTarget::LocalModel => "local_model",
        ModelLaneRoutingDispatchTarget::CloudModel => "cloud_model",
        ModelLaneRoutingDispatchTarget::Validator => "validator",
        ModelLaneRoutingDispatchTarget::Operator => "operator",
        ModelLaneRoutingDispatchTarget::CoordinatorJoin => "coordinator_join",
    }
}

fn string_field(object: &serde_json::Map<String, Value>, names: &[&str]) -> Result<String, String> {
    names
        .iter()
        .find_map(|name| object.get(*name).and_then(Value::as_str))
        .map(str::to_string)
        .ok_or_else(|| format!("missing routing stage field {}", names.join("/")))
}

fn value_field<'a>(
    object: &'a serde_json::Map<String, Value>,
    names: &[&str],
) -> Result<&'a Value, String> {
    names
        .iter()
        .find_map(|name| object.get(*name))
        .ok_or_else(|| format!("missing routing stage field {}", names.join("/")))
}

fn enum_name(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(|value| value.to_ascii_lowercase())
        .or_else(|| {
            value
                .as_object()
                .and_then(|object| object.keys().next())
                .map(|value| value.to_ascii_lowercase())
        })
}

pub fn terminal_state_for_outcome(
    outcome: ModelLaneRoutingStageOutcome,
) -> ModelLaneRoutingStageStateKind {
    match outcome {
        ModelLaneRoutingStageOutcome::Succeeded => ModelLaneRoutingStageStateKind::Succeeded,
        ModelLaneRoutingStageOutcome::Failed => ModelLaneRoutingStageStateKind::Failed,
    }
}

#[cfg(test)]
mod cloud_review_output_tests {
    use super::*;

    #[test]
    fn only_a_known_verdict_with_a_review_is_a_cloud_review() {
        let parse = |output: &str| serde_json::from_str::<CloudReviewOutput>(output);
        for (verdict, expected) in [
            ("accept", CloudReviewVerdict::Accept),
            ("reject", CloudReviewVerdict::Reject),
            (
                "promotion_recommended",
                CloudReviewVerdict::PromotionRecommended,
            ),
        ] {
            let output = json!({ "verdict": verdict, "review": "checked" }).to_string();
            let review = parse(&output).expect("a known verdict");
            assert_eq!(
                (review.verdict, review.review.as_str()),
                (expected, "checked")
            );
        }
        for verdict in [
            json!(null),
            json!(1),
            json!("approve"),
            json!("Accept"),
            json!(""),
            json!(" "),
        ] {
            let output = json!({ "verdict": verdict, "review": "checked" }).to_string();
            assert!(parse(&output).is_err(), "{output}");
        }
        for output in [
            json!({ "review": "checked" }),
            json!({ "verdict": "accept" }),
            json!({ "verdict": "accept", "review": null }),
            json!({ "verdict": "accept", "review": "checked", "authority": "granted" }),
        ] {
            assert!(parse(&output.to_string()).is_err(), "{output}");
        }
    }
}

#[cfg(test)]
mod cancel_step_tests {
    use super::super::routing::ModelLaneRoutingPolicy;
    use super::*;

    /// An execution whose first stages, in graph order, have the given states.
    fn execution(
        policy: ModelLaneRoutingPolicy,
        states: &[ModelLaneRoutingStageStateKind],
    ) -> ModelLaneRoutingExecutionState {
        let graph = ModelLaneRoutingGraph::for_policy(policy);
        let plan = graph
            .stages
            .iter()
            .map(|stage| ModelLaneRoutingStageLaunchPlan {
                stage_id: stage.stage_id.clone(),
                dispatch_target: stage.target,
                lane_id: None,
                model_id: None,
                provider: None,
            })
            .collect();
        let mut execution = initial_execution(
            "execution",
            serde_json::to_value(&graph).expect("graph"),
            String::new(),
            &ModelLaneRoutingAuthority {
                cloud_consent_receipt_ref: Some("consent".into()),
                validator_authority_ref: Some("validator".into()),
                operator_authority_ref: Some("operator".into()),
            },
            ModelLaneRoutingExecutionContext {
                run_id: "run".into(),
                trace_id: "trace".into(),
                run_span_id: "span".into(),
                coordinator_session_id: "coordinator".into(),
                locus_ref: "locus".into(),
                work_packet_id: "packet".into(),
                micro_task_id: None,
                task_board_id: "board".into(),
                owner_session: "owner".into(),
                initial_input_ref: "input".into(),
                initial_input_sha256: "hash".into(),
            },
            "decision",
            "event",
            1,
            plan,
            String::new(),
        );
        let views = stage_views(&execution.canonical_graph).expect("stages");
        for (at, (view, state)) in views.iter().zip(states).enumerate() {
            let mut stage = stage(&execution, view, 1).expect("stage");
            stage.state = *state;
            stage.detail = Some("own detail".into());
            stage.updated_at_unix_ms = at as u64 + 1;
            execution.stages.insert(view.stage_id.clone(), stage);
            execution.revision += 1;
        }
        refresh_execution_status(&mut execution).expect("status");
        execution
    }

    /// The status that a claimed transition stores, for every state. The reader uses the same function.
    #[test]
    fn a_stored_transition_has_the_outbox_status_of_its_stage_state() {
        use ModelLaneRoutingStageStateKind as State;
        let states = [
            (State::Scheduled, "pending"),
            (State::Claimed, "claimed"),
            (State::InFlight, "claimed"),
            (State::AwaitingAuthority, "claimed"),
            (State::Succeeded, "acked"),
            (State::Failed, "acked"),
            (State::Joined, "acked"),
            (State::Cancelled, "cancelled"),
            (State::Compensated, "compensated"),
        ];
        for (state, expected) in states {
            let next = execution(ModelLaneRoutingPolicy::LocalFirst, &[state]);
            let (status, events) = transition_events(&next, &next.stages["local-attempt"])
                .expect("the events of a transition");
            assert_eq!(status, expected, "{state:?}");
            assert_eq!(status, routing_expected_outbox_status(state), "{state:?}");
            let outbox = events
                .iter()
                .find(|event| event.aggregate_type == "model_lane_routing_outbox")
                .expect("the outbox event");
            assert_eq!(outbox.payload["status"], expected, "{state:?}");
        }
    }

    /// The second attempt has its own request. Both answers are valid in every other field.
    #[test]
    fn an_answer_to_the_request_of_an_earlier_attempt_is_refused() {
        use ModelLaneRoutingStageStateKind as State;
        const VERDICT: &str = "validator-verdict";
        let mut waiting = execution(
            ModelLaneRoutingPolicy::ValidatorLane,
            &[State::Succeeded, State::AwaitingAuthority],
        );
        let stage = waiting.stages.get_mut(VERDICT).expect("the verdict stage");
        stage.attempt = 2;
        stage.lane_id = Some("lane-validator".into());
        stage.instance_id = Some("instance-validator".into());
        stage.authority_request_message_ref = Some("request-2".into());
        stage.lease_owner = Some("lease-owner".into());
        stage.fencing_token = Some("fence-2".into());
        stage.lease_expires_at_unix_ms = Some(now_ms() + 600_000);

        let complete = |request: &str, recommendation: &str| {
            let payload = Value::String(json!({"recommendation": recommendation}).to_string());
            let hash = canonical_sha256(&payload).expect("payload hash");
            let artifact: ModelLaneContextBundleArtifactBindingRecord = serde_json::from_value(json!({
                "artifact_binding_id": "binding",
                "run_id": "run",
                "trace_id": "trace",
                "artifact_ref": "artifact://answer",
                "artifact_sha256": hash,
                "content_hash": hash,
                "artifact_kind": "model_lane_message_payload",
                "artifact_manifest_ref": "artifact-manifest://answer",
                "artifact_payload_ref": "artifact://answer",
                "payload_json": payload,
                "event_ledger_stream_id": "stream",
                "work_packet_id": "packet",
                "micro_task_id": "microtask",
                "task_board_id": "board",
                "owner_session": "owner",
                "idempotency_key": "binding",
                "created_at_utc": "2026-12-23T00:00:00Z",
                "diagnostic_payload": {},
                "artifact_binding_hash": hash,
                "event_ledger_event_id": "event-binding",
                "event_ledger_seq": 2,
                "event_stream_version": 1,
                "transaction_seq": 2,
            }))
            .expect("the stored payload");
            let answer: ModelLaneMessageRecord = serde_json::from_value(json!({
                "message_id": "answer",
                "run_id": "run",
                "trace_id": "trace",
                "message_span_id": "span-answer",
                "linked_span_contexts": ["trace"],
                "from_lane_id": "lane-validator",
                "to_lane": {"target_kind": "coordinator"},
                "routing": {
                    "target_role": "coordinator",
                    "target_session": "coordinator",
                    "correlation_id": "correlation",
                    "requires_ack": false,
                    "ack_for": request,
                },
                "kind": "status",
                "payload_ref": "artifact://answer",
                "payload_sha256": hash,
                "event_ledger_stream_id": "stream",
                "summary": "the verdict",
                "authority": "validator_verdict",
                "validator_verdict_ref": "validator",
                "tool_gate_decision_refs": [],
                "coordinator_session_id": "coordinator",
                "work_packet_id": "packet",
                "task_board_id": "board",
                "owner_session": "owner",
                "idempotency_key": "answer",
                "replay_order_key": "0001",
                "created_at_utc": "2026-12-23T00:00:00Z",
                "diagnostic_payload": {"execution_id": "execution", "stage_id": VERDICT},
                "event_ledger_event_id": "event-answer",
                "event_ledger_seq": 3,
                "event_stream_version": 1,
                "transaction_seq": 3,
            }))
            .expect("the stored answer");
            ModelLaneRoutingExecutionStore::project_authority_completion(
                &waiting, VERDICT, "answer", &answer, &artifact,
            )
        };

        let late = complete("request-1", "recommend_accept").map(|_| ()).expect_err("a late answer");
        assert_eq!(
            late.to_string(),
            "model lane authority denied: authority message is not bound to its stage, run, owner, \
             task and causal request"
        );
        let current = complete("request-2", "recommend_accept").expect("the answer to the current request");
        assert_eq!(current.expected_revision, waiting.revision);
        assert_eq!(
            (current.claim.attempt, current.claim.fencing_token.as_str()),
            (2, "fence-2")
        );
        assert_eq!(current.changed_attempt.attempt, 2);
        assert_eq!(current.changed_attempt.state, State::Succeeded);
        assert_eq!(current.changed_attempt.output_message_ref.as_deref(), Some("answer"));
        assert_eq!(
            current.next_execution.status,
            ModelLaneRoutingExecutionStatus::Succeeded
        );

        // The same answer with the other recommendation ends the stage and the execution as failed.
        let changes = complete("request-2", "recommend_changes").expect("a request for changes is an answer");
        assert_eq!(changes.changed_attempt.state, State::Failed);
        assert_eq!(changes.next_execution.status, ModelLaneRoutingExecutionStatus::Failed);
        assert_eq!(changes.changed_attempt.detail.as_deref(), Some("the validator recommends changes"));
        assert_eq!(changes.changed_attempt.output_payload.expect("output")["typed_output"]["verdict"], "recommend_changes");
        assert!(complete("request-2", "unable_to_review").is_err());
    }

    /// The HTTP request cannot name another model identity than the plan, so only this check sees one.
    #[test]
    fn a_launch_that_differs_from_the_canonical_plan_is_refused() {
        use super::super::operator_chat::{build_spawn_request, OperatorChatSelection};
        use crate::model_runtime::{
            CancellationToken, GenPrompt, GenerateRequest, ModelId, ProviderKind, SamplingParams,
        };
        const LOCAL: &str = "debate-local";
        const CLOUD: &str = "debate-cloud";
        type Change = fn(&mut ModelLaneRoutingExecutionState, &mut ModelLaneRoutingStageLaunch);

        let mut planned = execution(
            ModelLaneRoutingPolicy::ParallelDebate,
            &[
                ModelLaneRoutingStageStateKind::Scheduled,
                ModelLaneRoutingStageStateKind::Scheduled,
            ],
        );
        let mut launch = |stage_id: &str, provider: Option<ProviderKind>| {
            let model_id = ModelId::new_v7();
            let lane_id = format!("lane-{stage_id}");
            let plan = planned
                .canonical_launch_plan
                .iter_mut()
                .find(|plan| plan.stage_id == stage_id)
                .expect("planned stage");
            plan.lane_id = Some(lane_id.clone());
            plan.model_id = Some(model_id.to_string());
            plan.provider = provider;
            let selection: OperatorChatSelection = serde_json::from_value(json!({
                "lane_kind": "cli",
                "model_id": "never-called-model",
                "cli_provider": "codex",
                "working_dir": "never-opened-checkout",
                "prompt": "Execute the routing stage.",
                "owner_session": "owner",
                "parent_session_id": "coordinator",
            }))
            .expect("selection");
            let mut request = build_spawn_request(&selection, 1).expect("spawn request");
            request.instance_id.model_id = model_id;
            request.provider = provider;
            let contract = request.dexterity_launch.as_mut().expect("launch contract");
            contract.run_id = "run".into();
            contract.lane_id = lane_id.clone();
            ModelLaneRoutingStageLaunch {
                stage_id: stage_id.to_owned(),
                request: Some(request),
                generate_request: Some(GenerateRequest {
                    id: model_id,
                    prompt: GenPrompt::new("Execute the routing stage."),
                    sampling: SamplingParams::default(),
                    lora_overrides: vec![],
                    steering_overrides: vec![],
                    kv_prefix_handle: None,
                    cancel: CancellationToken::new(),
                    max_tokens: 1,
                    stop_sequences: vec![],
                    speculative_mode: None,
                    structured_decoding: None,
                }),
                authority_lane_id: None,
                expected_run_id: "run".into(),
                expected_lane_id: lane_id,
                expected_model_id: model_id.to_string(),
                expected_provider: provider,
            }
        };
        let launches = [
            launch(LOCAL, None),
            launch(CLOUD, Some(ProviderKind::OfficialCli)),
        ];
        assert_eq!(check_launches(&planned, &launches), Ok(()));

        // Request and expectation change together, so that only the plan can tell the difference.
        fn set_provider(launch: &mut ModelLaneRoutingStageLaunch, provider: Option<ProviderKind>) {
            launch.request.as_mut().expect("spawn request").provider = provider;
            launch.expected_provider = provider;
        }
        let another_model: Change = |_, launch| {
            let model_id = ModelId::new_v7();
            let request = launch.request.as_mut().expect("spawn request");
            request.instance_id.model_id = model_id;
            launch.expected_model_id = model_id.to_string();
        };
        let another_lane: Change = |_, launch| {
            let request = launch.request.as_mut().expect("spawn request");
            let contract = request.dexterity_launch.as_mut().expect("launch contract");
            contract.lane_id = "another-lane".into();
            launch.expected_lane_id = "another-lane".into();
        };
        let another_run: Change = |_, launch| {
            let request = launch.request.as_mut().expect("spawn request");
            let contract = request.dexterity_launch.as_mut().expect("launch contract");
            contract.run_id = "another-run".into();
            launch.expected_run_id = "another-run".into();
        };
        let another_target: Change = |execution, launch| {
            let plan = execution
                .canonical_launch_plan
                .iter_mut()
                .find(|plan| plan.stage_id == launch.stage_id)
                .expect("planned stage");
            plan.dispatch_target = ModelLaneRoutingDispatchTarget::CoordinatorJoin;
        };
        let to_cli: Change = |_, launch| set_provider(launch, Some(ProviderKind::OfficialCli));
        let to_byok: Change = |_, launch| set_provider(launch, Some(ProviderKind::ByokCloud));
        let to_local: Change = |_, launch| set_provider(launch, None);
        const MODEL: &str = "model launch mismatch";
        const AUTHORITY: &str = "launch authority mismatch";
        for (name, stage_id, change, refusal) in [
            ("local model", LOCAL, another_model, MODEL),
            ("cloud model", CLOUD, another_model, MODEL),
            ("local stage in the cloud", LOCAL, to_cli, MODEL),
            ("another cloud provider", CLOUD, to_byok, MODEL),
            ("cloud stage as a local one", CLOUD, to_local, MODEL),
            ("local lane", LOCAL, another_lane, MODEL),
            ("cloud lane", CLOUD, another_lane, MODEL),
            ("local run", LOCAL, another_run, AUTHORITY),
            ("cloud run", CLOUD, another_run, AUTHORITY),
            ("local target", LOCAL, another_target, AUTHORITY),
            ("cloud target", CLOUD, another_target, AUTHORITY),
        ] {
            let (mut execution, mut changed) = (planned.clone(), launches.clone());
            let launch = changed
                .iter_mut()
                .find(|launch| launch.stage_id == stage_id)
                .expect("launch of the stage");
            change(&mut execution, launch);
            assert_eq!(check_launches(&execution, &changed), Err(refusal.to_owned()), "{name}");
        }
    }

    #[test]
    fn a_cancel_ends_an_execution_whose_stages_have_all_ended() {
        for (state, outbox) in [
            (ModelLaneRoutingStageStateKind::Cancelled, "cancelled"),
            (ModelLaneRoutingStageStateKind::Failed, "acked"),
            (ModelLaneRoutingStageStateKind::Compensated, "compensated"),
        ] {
            let mut open = execution(ModelLaneRoutingPolicy::LocalFirst, &[state]);
            assert_eq!(open.status, ModelLaneRoutingExecutionStatus::Running);
            let before = open.clone();
            let (stage, outbox_status) =
                next_cancel_step(&mut open, "operator").expect("the execution is still open");
            assert_eq!(stage, before.stages["local-attempt"]);
            assert_eq!(outbox_status, outbox);
            assert_eq!(open.stages, before.stages);
            assert_eq!(open.status, ModelLaneRoutingExecutionStatus::Cancelled);
            assert_eq!(open.cancel_reason.as_deref(), Some("operator"));
            assert_eq!(open.revision, before.revision + 1);
            assert!(next_cancel_step(&mut open, "again").is_none());
            assert_eq!(open.cancel_reason.as_deref(), Some("operator"));
        }
    }

    #[test]
    fn a_cancel_ends_every_open_stage_with_its_reason() {
        let mut open = execution(
            ModelLaneRoutingPolicy::ParallelDebate,
            &[
                ModelLaneRoutingStageStateKind::InFlight,
                ModelLaneRoutingStageStateKind::Claimed,
            ],
        );
        let revision = open.revision;
        let mut steps = 0;
        while let Some((stage, outbox_status)) = next_cancel_step(&mut open, "refused") {
            steps += 1;
            assert_eq!(stage.state, ModelLaneRoutingStageStateKind::Cancelled);
            assert_eq!(stage.detail.as_deref(), Some("refused"));
            assert_eq!(outbox_status, "cancelled");
            assert_eq!(open.revision, revision + steps);
        }
        assert_eq!(steps, 2);
        assert_eq!(open.status, ModelLaneRoutingExecutionStatus::Cancelled);
    }

    /// A stage can stay open when its sibling failed but its own cancel could not be stored.
    #[test]
    fn a_cancel_ends_an_open_stage_of_a_failed_execution_and_keeps_the_failure() {
        use ModelLaneRoutingStageStateKind as State;
        let mut failed = execution(
            ModelLaneRoutingPolicy::ParallelDebate,
            &[State::Failed, State::InFlight],
        );
        assert_eq!(failed.status, ModelLaneRoutingExecutionStatus::Failed);
        assert!(has_ended_without_result(&failed));
        let (stage, _) = next_cancel_step(&mut failed, "operator").expect("one stage is open");
        assert_eq!(stage.state, State::Cancelled);
        assert_eq!(failed.status, ModelLaneRoutingExecutionStatus::Failed);
        assert_eq!(failed.cancel_reason, None);
        assert!(next_cancel_step(&mut failed, "operator").is_none());
    }

    /// No execution stays open with nothing left to do after a stage used up its attempts, and no policy
    /// has a stage that could still start once its execution failed.
    #[test]
    fn the_last_expired_attempt_ends_the_execution_or_makes_a_successor_ready() {
        use ModelLaneRoutingStageStateKind as State;
        for policy in [
            ModelLaneRoutingPolicy::LocalFirst,
            ModelLaneRoutingPolicy::CloudReview,
            ModelLaneRoutingPolicy::CloudPlanLocalExecute,
            ModelLaneRoutingPolicy::ParallelDebate,
            ModelLaneRoutingPolicy::ValidatorLane,
            ModelLaneRoutingPolicy::OperatorLane,
        ] {
            let before = match policy {
                ModelLaneRoutingPolicy::LocalFirst => State::Failed,
                _ => State::Succeeded,
            };
            for at in 0..ModelLaneRoutingGraph::for_policy(policy).stages.len() {
                let mut states = vec![before; at];
                states.push(State::Compensated);
                let mut next = execution(policy, &states);
                let views = stage_views(&next.canonical_graph).expect("stages");
                let stage_id = views[at].stage_id.clone();

                let again = requeue_or_fail(&mut next, &stage_id).expect("requeue");
                assert_eq!((again.state, again.attempt), (State::Scheduled, 2));
                assert!(!has_ended_without_result(&next), "{policy:?} {stage_id}");

                let last = next.stages.get_mut(&stage_id).expect("the stage");
                last.state = State::Compensated;
                last.attempt = MAX_STAGE_ATTEMPTS;
                let last = requeue_or_fail(&mut next, &stage_id).expect("the last attempt");
                assert_eq!(last.state, State::Failed);
                let ready = views.iter().any(|view| {
                    !next.stages.contains_key(&view.stage_id) && is_ready(view, &next.stages)
                });
                let escalates = policy == ModelLaneRoutingPolicy::LocalFirst && at == 0;
                assert_eq!(
                    has_ended_without_result(&next),
                    !escalates,
                    "{policy:?} {stage_id}"
                );
                if escalates {
                    assert!(ready);
                }
            }
        }
    }

    #[test]
    fn a_cancel_keeps_the_end_of_an_ended_execution() {
        for state in [
            ModelLaneRoutingStageStateKind::Succeeded,
            ModelLaneRoutingStageStateKind::Failed,
        ] {
            let mut ended = execution(
                ModelLaneRoutingPolicy::LocalFirst,
                &[ModelLaneRoutingStageStateKind::Failed, state],
            );
            let before = ended.clone();
            assert!(next_cancel_step(&mut ended, "operator").is_none());
            assert_eq!(ended, before);
        }
    }
}

#[cfg(test)]
mod stage_model_tests {
    use super::super::ids::ModelInstanceId;
    use super::super::routing::ModelLaneRoutingPolicy;
    use super::*;
    use crate::model_runtime::{registry::RuntimeBinding, ModelId};

    const LOCAL: &str = "debate-local";
    const CLOUD: &str = "debate-cloud";

    fn planned(payload: &Value) -> Result<Option<BTreeMap<String, RoutingStageModel>>, String> {
        planned_stage_models(
            &ModelLaneRoutingGraph::for_policy(ModelLaneRoutingPolicy::ParallelDebate),
            payload,
        )
    }

    fn request() -> SpawnRequest {
        SpawnRequest::new(
            ModelInstanceId::new(ModelId::new_v7(), 1),
            RuntimeBinding::Candle,
            "owner",
            "coordinator",
        )
    }

    fn launch(stage_id: &str, request: SpawnRequest) -> ModelLaneRoutingStageLaunch {
        ModelLaneRoutingStageLaunch {
            stage_id: stage_id.into(),
            expected_run_id: "run".into(),
            expected_lane_id: format!("lane-{stage_id}"),
            expected_model_id: request.instance_id.model_id.to_string(),
            expected_provider: request.provider,
            request: Some(request),
            generate_request: None,
            authority_lane_id: None,
        }
    }

    #[test]
    fn a_launch_must_ask_for_the_model_that_its_decision_names() {
        let (hash, other_hash) = ("a1".repeat(32), "b2".repeat(32));
        let local = |hash: &str| request().with_local_artifact("model.gguf", hash);
        let cli = |provider: &str, model: &str| {
            request()
                .with_cloud_provider(ProviderKind::OfficialCli, model)
                .with_official_cli_provider(provider)
        };
        let byok = |provider, model: &str| {
            request()
                .with_cloud_provider(ProviderKind::ByokCloud, model)
                .with_byok_cloud_provider(provider)
        };
        let models = |cloud: Value| {
            planned(&json!({ "routing_stage_models": {
                "debate-local": { "artifact_sha256": hash }, "debate-cloud": cloud } }))
            .expect("a readable plan")
            .expect("a plan that names its models")
        };
        let by_cli = models(json!({ "official_cli_provider": "codex", "model": "model-a" }));
        let by_key = models(json!({ "byok_provider": "openai", "model": "model-a" }));

        // Every request has a new model id, so only the artifact, the provider and the name count.
        for (name, plan, stage_id, request, same) in [
            ("local", &by_cli, LOCAL, local(&hash), true),
            ("another artifact", &by_cli, LOCAL, local(&other_hash), false),
            ("no artifact", &by_cli, LOCAL, request(), false),
            ("CLI", &by_cli, CLOUD, cli("codex", "model-a"), true),
            ("another CLI model", &by_cli, CLOUD, cli("codex", "model-b"), false),
            ("another CLI", &by_cli, CLOUD, cli("claude_code", "model-a"), false),
            (
                "an unnamed CLI",
                &by_cli,
                CLOUD,
                request().with_cloud_provider(ProviderKind::OfficialCli, "model-a"),
                false,
            ),
            ("BYOK for CLI", &by_cli, CLOUD, byok(ByokCloudProvider::OpenAi, "model-a"), false),
            ("BYOK", &by_key, CLOUD, byok(ByokCloudProvider::OpenAi, "model-a"), true),
            ("another BYOK model", &by_key, CLOUD, byok(ByokCloudProvider::OpenAi, "model-b"), false),
            ("another key", &by_key, CLOUD, byok(ByokCloudProvider::Anthropic, "model-a"), false),
            (
                "an unnamed key",
                &by_key,
                CLOUD,
                request().with_cloud_provider(ProviderKind::ByokCloud, "model-a"),
                false,
            ),
            ("CLI for BYOK", &by_key, CLOUD, cli("codex", "model-a"), false),
        ] {
            let checked = check_stage_models(plan, &[launch(stage_id, request)]);
            assert_eq!(checked.is_ok(), same, "{name}: {checked:?}");
        }

        // A wrong launch is found behind a right one, and the refusal names both models.
        let refused = check_stage_models(
            &by_cli,
            &[launch(LOCAL, local(&hash)), launch(CLOUD, cli("codex", "model-b"))],
        );
        assert_eq!(
            refused,
            Err(concat!(
                "routing stage debate-cloud would launch ",
                r#"{"official_cli_provider":"codex","model":"model-b"}, but its selecting decision names "#,
                r#"{"official_cli_provider":"codex","model":"model-a"}"#
            )
            .to_owned())
        );
    }

    #[test]
    fn a_decision_names_each_model_stage_once_or_has_no_key_at_all() {
        assert_eq!(planned(&json!({})), Ok(None));
        assert_eq!(planned(&json!({ "cloud_consent_receipt_ref": "consent" })), Ok(None));

        let local = json!({ "artifact_sha256": "a1".repeat(32) });
        let cloud = json!({ "official_cli_provider": "claude_code", "model": "model-a" });
        let named = |models: Value| planned(&json!({ "routing_stage_models": models }));
        let both = |local: &Value, cloud: &Value| named(json!({ "debate-local": local, "debate-cloud": cloud }));
        assert_eq!(both(&local, &cloud).expect("readable").expect("named").len(), 2);
        assert!(both(&local, &json!({ "byok_provider": "anthropic", "model": "model-a" })).is_ok());

        for (name, models) in [
            ("null", Value::Null),
            ("text", json!("model-a")),
            ("list", json!([local, cloud])),
            ("empty", json!({})),
            ("no cloud stage", json!({ "debate-local": local })),
            ("no local stage", json!({ "debate-cloud": cloud })),
            ("the join", json!({ "debate-local": local, "debate-cloud": cloud, "debate-join": cloud })),
            ("an unknown stage", json!({ "debate-local": local, "debate-cloud": cloud, "other": local })),
        ] {
            assert!(named(models).is_err(), "{name}");
        }
        for (name, entry) in [
            ("null", Value::Null),
            ("a cloud model", cloud.clone()),
            ("a list", json!(["a1".repeat(32)])),
            ("a short hash", json!({ "artifact_sha256": "a1" })),
            ("an upper-case hash", json!({ "artifact_sha256": "A1".repeat(32) })),
            ("no hash", json!({ "artifact_sha256": null })),
            ("another field", json!({ "artifact_sha256": "a1".repeat(32), "model": "model-a" })),
        ] {
            assert!(both(&entry, &cloud).is_err(), "local stage: {name}");
        }
        for (name, entry) in [
            ("a local model", local.clone()),
            ("an unknown CLI", json!({ "official_cli_provider": "gemini", "model": "model-a" })),
            ("an unknown key", json!({ "byok_provider": "gemini", "model": "model-a" })),
            ("no model", json!({ "official_cli_provider": "codex" })),
            ("an empty model", json!({ "official_cli_provider": "codex", "model": "" })),
            ("a padded model", json!({ "byok_provider": "openai", "model": " model-a" })),
            ("no provider", json!({ "model": "model-a" })),
            (
                "two providers",
                json!({ "official_cli_provider": "codex", "byok_provider": "openai", "model": "model-a" }),
            ),
        ] {
            assert!(both(&local, &entry).is_err(), "cloud stage: {name}");
        }
    }
}
