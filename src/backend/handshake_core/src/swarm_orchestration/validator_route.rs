//! The start of a `validator_lane` route from the approval and the designation of the workspace Owner: the designated
//! runner reviews the approved artifact, its lane and the selecting decision are stored, and the execution starts. The
//! same runner then reviews the candidate, and its report ends the execution.
//!
//! What a start has reached is kept in this process only, like the runner. After a restart the runner is gone, and the
//! person begins again with a new one.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::Utc;
use handshake_role_authority::domain as role;
use serde_json::{json, Value};
use uuid::Uuid;

use super::checkout_lease::CheckoutLeaseGuard;
use super::error::SwarmError;
use super::model_lane::{
    FinalPromotionAuthoritySelectors, ModelLaneError, ModelLaneMessageRecord, ModelLanePromotionOutcome,
    ModelLaneRunRecord, ModelLaneStatus, NewModelLanePromotionDecision, RoleEvidenceConsumeSelector,
    WorkspaceValidatorRunnerDesignationRecord,
};
use super::operator_chat::{
    validator_prior_selector, ApprovedArtifact, OperatorChatError, OperatorChatLaunchService,
    OperatorChatRoutingLifecycleRequest, OperatorChatRoutingStageRequest, OperatorRoutingAnswer, StageUnderReview,
    ValidatorRouteDecision, ValidatorStageReviewRequest,
};
use super::resource_scope::ExactResourceScopeAttribution;
use super::routing::{
    ModelLaneRoutingAuthority, ModelLaneRoutingDispatchTarget, ModelLaneRoutingGraph, ModelLaneRoutingPolicy,
    ModelLaneRoutingStageLaunchPlan,
};
use super::routing_execution::{
    check_stage_models, planned_stage_models, ModelLaneRoutingExecutionState, ModelLaneRoutingExecutionStatus,
    ModelLaneRoutingStageStateKind, RoutingStageModel, STAGE_MODELS,
};
use super::{ModelInstanceId, ModelSessionState};
use crate::storage::surreal::resource_authority::{
    InitialValidatorIssuance, RecordUserScope, ResourceAction, ResourceKind, RoleAuthorityAuthInput,
};
use crate::storage::surreal::{with_model_lane_subject, ModelLaneOperationSubject};

fn refused(code: &'static str) -> OperatorChatError {
    OperatorChatError::RoutingDecisionRefused { code, needed: None, available: None }
}

fn review_can_be_asked(operation_id: Uuid, criteria: &[String]) -> bool {
    operation_id.get_version_num() == 7 && (1..=128).contains(&criteria.len())
        && criteria.iter().all(|criterion| !criterion.trim().is_empty())
}

/// What a person is told about one review.
fn told_review(
    operation_id: Uuid,
    report: Result<handshake_validator_review::domain::AdvisoryReport, handshake_validator_review::domain::ReviewError>,
) -> Value {
    let (report, unusable) = match report {
        Ok(report) => (Some(report), None),
        Err(error) => (None, Some(error.to_string())),
    };
    json!({
        "operation_id": operation_id,
        "report": report,
        "unusable_answer": unusable,
        "answer_ref": format!("artifact-store://validator-review/{operation_id}/output"),
    })
}

/// The designations and the starts of this process.
#[derive(Default)]
pub(super) struct ValidatorRoutes(Mutex<Routes>);

#[derive(Default)]
struct Routes {
    designations: HashMap<String, WorkspaceValidatorRunnerDesignationRecord>,
    by_execution: HashMap<String, Arc<ValidatorRoute>>,
    /// The operations of second reviews, and of the starts that a later one replaced.
    spent: HashSet<Uuid>,
}

impl Routes {
    /// The start that this request began. Its operation id is refused for every other request.
    fn begun_by(
        &self,
        execution_id: &str,
        operation_id: Uuid,
        request_sha256: &str,
    ) -> Result<Option<Arc<ValidatorRoute>>, OperatorChatError> {
        let begun = self.by_execution.iter().find(|(_, route)| route.operation_id == operation_id);
        match begun {
            Some((execution, route)) if execution == execution_id && route.request_sha256 == request_sha256 => {
                Ok(Some(route.clone()))
            }
            None if !self.spent.contains(&operation_id) => Ok(None),
            _ => Err(refused("operation_id_used")),
        }
    }
}

impl ValidatorRoutes {
    fn lock(&self) -> std::sync::MutexGuard<'_, Routes> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn keep_designation(&self, record: &WorkspaceValidatorRunnerDesignationRecord) {
        let designation_ref = format!("eventledger://validator-designation/{}", record.event().event_id);
        self.lock().designations.insert(designation_ref, record.clone());
    }

    fn of_execution(&self, execution_id: &str) -> Option<Arc<ValidatorRoute>> {
        self.lock().by_execution.get(execution_id).cloned()
    }

    /// Keeps `route`, unless its execution or its runner still belongs to another start.
    fn claim(&self, execution_id: &str, route: ValidatorRoute) -> Result<Arc<ValidatorRoute>, OperatorChatError> {
        let mut routes = self.lock();
        // The same request can have come twice at the same time.
        if let Some(begun) = routes.begun_by(execution_id, route.operation_id, &route.request_sha256)? {
            return Ok(begun);
        }
        if routes.by_execution.iter().any(|(other_id, other)| {
            (other_id == execution_id || other.runner == route.runner) && !other.may_be_replaced()
        }) {
            return Err(refused("execution_or_runner_in_use"));
        }
        let route = Arc::new(route);
        // Also a start of the same runner under another execution id: its cancel would end the runner of this one.
        let replaced: Vec<String> = routes.by_execution.iter()
            .filter(|(other_id, other)| *other_id == execution_id || other.runner == route.runner)
            .map(|(other_id, _)| other_id.clone())
            .collect();
        for other_id in replaced {
            if let Some(other) = routes.by_execution.remove(&other_id) {
                routes.spent.insert(other.operation_id);
            }
        }
        routes.by_execution.insert(execution_id.to_owned(), route.clone());
        Ok(route)
    }

    /// Takes `operation_id` for one second review. No start and no other review has or gets it.
    fn spend(&self, operation_id: Uuid) -> Result<(), OperatorChatError> {
        let mut routes = self.lock();
        if routes.by_execution.values().any(|route| route.operation_id == operation_id)
            || !routes.spent.insert(operation_id)
        {
            return Err(refused("operation_id_used"));
        }
        Ok(())
    }
}

struct ValidatorRoute {
    operation_id: Uuid,
    request_sha256: String,
    run_id: String,
    /// The lane that the launch plan gives to the validator stage.
    lane_id: String,
    runner: ModelInstanceId,
    /// The stages of the request, with that lane in the validator stage.
    stages: Vec<OperatorChatRoutingStageRequest>,
    phase: Mutex<RoutePhase>,
    /// Held while a request works on the start, so a repeat waits for its result.
    progress: tokio::sync::Mutex<RouteProgress>,
    /// Set when the execution is about to be stored.
    started: OnceLock<StartedRoute>,
    /// The last review of the candidate. Held while a request works on it, so a repeat waits for its result.
    stage_review: Arc<tokio::sync::Mutex<Option<StageReview>>>,
    /// The verdict of the runner has ended the execution.
    reviewed: AtomicBool,
}

/// What the second review needs of the start.
struct StartedRoute {
    /// The request of the stored execution.
    request: OperatorChatRoutingLifecycleRequest,
    reviewer: Reviewer,
}

#[derive(Clone)]
struct Reviewer {
    designation: WorkspaceValidatorRunnerDesignationRecord,
    operator: RoleEvidenceConsumeSelector,
    /// The first receipt of the runner.
    receipt: role::RoleReceipt,
}

/// The designated validator of a waiting stage, as the list of the waiting stages shows it.
pub(super) struct WaitingValidator {
    pub(super) designation_ref: String,
    /// `ready`, `busy` or `ended`.
    pub(super) state: &'static str,
    pub(super) ends_at_utc: Option<chrono::DateTime<Utc>>,
    pub(super) model: Option<RoutingStageModel>,
}

struct StageReview {
    operation_id: Uuid,
    request_sha256: String,
    /// The request of the stage that this review answers. Every attempt of the stage has its own.
    stage_request: String,
    state: StageReviewState,
}

enum StageReviewState {
    /// The review began and gave no result.
    Spent,
    /// The stage still waits; the answer to the person.
    NotSigned(Value),
    /// The runner signed. The stage ends with exactly this review, also when a repeat has to do it.
    Signed { review: Arc<InitialValidatorIssuance>, told: Value },
    /// The stage has ended; the answer to the person.
    Ended(Value),
}

/// One request for the second review, while it has the review of its route.
pub(crate) struct StageReviewTurn {
    route: Arc<ValidatorRoute>,
    kept: tokio::sync::OwnedMutexGuard<Option<StageReview>>,
    /// Only for a request that has not reviewed yet.
    todo: Option<(StageUnderReview, Value)>,
}

impl StageReviewTurn {
    pub(crate) fn reviews(&self) -> bool {
        self.todo.is_some()
    }

    /// The review that the stage must still end with, and the request of its execution.
    pub(crate) fn signed(&self) -> Option<(Arc<InitialValidatorIssuance>, OperatorChatRoutingLifecycleRequest)> {
        match (&*self.kept, self.route.started.get()) {
            (Some(StageReview { state: StageReviewState::Signed { review, .. }, .. }), Some(started)) => {
                Some((review.clone(), started.request.clone()))
            }
            _ => None,
        }
    }

    /// The stage of `execution` has ended with the signed review. Returns the answer without the state of the runner.
    pub(crate) fn ended(&self, execution: &ModelLaneRoutingExecutionState) -> Value {
        self.route.reviewed.store(true, Ordering::SeqCst);
        let told = match &*self.kept {
            Some(StageReview { state: StageReviewState::Signed { told, .. }, .. }) => told.clone(),
            _ => Value::Null,
        };
        json!({ "execution": execution, "review": told })
    }

    /// Keeps the whole answer for a repeat. The signed review is not needed any more.
    pub(crate) fn keep(&mut self, answer: Value) {
        self.set(StageReviewState::Ended(answer));
    }

    fn set(&mut self, state: StageReviewState) {
        if let Some(review) = self.kept.as_mut() {
            review.state = state;
        }
    }

    pub(crate) fn answer(&self) -> Result<Value, OperatorChatError> {
        match self.kept.as_ref().map(|review| &review.state) {
            Some(StageReviewState::NotSigned(answer) | StageReviewState::Ended(answer)) => Ok(answer.clone()),
            _ => Err(refused("review_without_result")),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoutePhase {
    /// No execution is stored.
    Open,
    /// The execution is stored, or is being stored.
    Started,
    /// Cancelled before that.
    Cancelled,
}

enum RouteProgress {
    Checked(Box<CheckedRoute>),
    /// The review began and gave no result.
    ReviewSpent,
    /// The route does not start; the answer to the person.
    NotStarted(Value),
    Accepted(Box<AcceptedRoute>),
    Decided { decision_id: String, authority: ModelLaneRoutingAuthority, reviewer: Box<Reviewer> },
}

/// Everything that can be refused before the review has been checked.
struct CheckedRoute {
    designation: WorkspaceValidatorRunnerDesignationRecord,
    operator: RoleEvidenceConsumeSelector,
    run: ModelLaneRunRecord,
    message: ModelLaneMessageRecord,
    plan: Vec<ModelLaneRoutingStageLaunchPlan>,
}

/// The runner signed its verdict. A repeat must store the decision with exactly the same values.
struct AcceptedRoute {
    designation: WorkspaceValidatorRunnerDesignationRecord,
    selectors: FinalPromotionAuthoritySelectors,
    receipt: role::RoleReceipt,
    custody: Arc<InitialValidatorIssuance>,
    decision_operation_id: Uuid,
    decision: NewModelLanePromotionDecision,
}

impl ValidatorRoute {
    fn phase(&self) -> std::sync::MutexGuard<'_, RoutePhase> {
        self.phase.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Moves an open start to `next`. Returns the phase after that.
    fn leave_open(&self, next: RoutePhase) -> RoutePhase {
        let mut phase = self.phase();
        if *phase == RoutePhase::Open {
            *phase = next;
        }
        *phase
    }

    fn require_not_cancelled(&self) -> Result<(), OperatorChatError> {
        let phase = *self.phase();
        if phase == RoutePhase::Cancelled { Err(refused("execution_cancelled")) } else { Ok(()) }
    }

    /// Only a start whose review is over without a decision.
    fn may_be_replaced(&self) -> bool {
        let phase = *self.phase();
        phase == RoutePhase::Open
            && self.progress.try_lock().is_ok_and(|progress| {
                matches!(*progress, RouteProgress::ReviewSpent | RouteProgress::NotStarted(_))
            })
    }
}

impl AcceptedRoute {
    /// The decision that selects the approved message for the plan of its run.
    fn new(
        checked: CheckedRoute,
        validator: RoleEvidenceConsumeSelector,
        receipt: role::RoleReceipt,
        custody: Arc<InitialValidatorIssuance>,
        operation_id: Uuid,
    ) -> Self {
        let CheckedRoute { designation, operator, run, message, plan } = checked;
        let approved = &operator.expectation;
        let input_ref = format!("model-lane-message://{}", message.message_id);
        let no_base = || "not-applicable".to_owned();
        let decision_id = format!("promotion-decision-{operation_id}");
        let decision = NewModelLanePromotionDecision {
            decision_id: decision_id.clone(),
            run_id: run.run_id.clone(),
            trace_id: run.trace_id.clone(),
            decision_span_id: format!("span-{decision_id}"),
            parent_span_id: Some(run.run_span_id.clone()),
            linked_span_contexts: vec![message.message_span_id.clone()],
            coordinator_session_id: run.coordinator_session_id.clone(),
            routing_policy: ModelLaneRoutingPolicy::ValidatorLane,
            routing_launch_plan: plan,
            input_refs: vec![input_ref.clone()],
            selected_input_refs: vec![input_ref],
            rejected_input_refs: Vec::new(),
            validator_authority_ref: Some(validator.evidence_ref.as_str().to_owned()),
            operator_authority_ref: Some(operator.evidence_ref.as_str().to_owned()),
            expected_event_ledger_aggregate_type: "model_lane_message".into(),
            expected_event_ledger_aggregate_id: approved.expected.aggregate_id.clone(),
            expected_event_ledger_version: message.event_stream_version,
            base_snapshot_ref: no_base(),
            current_base_snapshot_ref: no_base(),
            state_vector: no_base(),
            current_state_vector: no_base(),
            schema_id: approved.expected.schema_id.clone(),
            deterministic_tie_break_rule: "lexicographic_selected_ref_then_lowest_event_seq".into(),
            promotion_gate_ref: "promotion-gate://operator-chat/validator-route".into(),
            // The stored verdict that this decision rests on.
            promotion_receipt_ref: Some(validator.evidence_ref.as_str().to_owned()),
            promoted_artifact_ref: Some(approved.subject.artifact_ref.clone()),
            promoted_artifact_sha256: Some(approved.subject.sha256.to_hex()),
            promoted_artifact_version: Some(approved.subject.version.clone()),
            direct_authority_mutation_attempt_ref: None,
            event_ledger_stream_id: run.event_ledger_stream_id.clone(),
            work_packet_id: run.work_packet_id.clone(),
            micro_task_id: run.micro_task_id.clone(),
            task_board_id: run.task_board_id.clone(),
            owner_session: run.owner_session.clone(),
            idempotency_key: decision_id.clone(),
            replay_order_key: decision_id,
            recovery_hint_ref: Some("usermanual://operator-chat-launch#recovery".into()),
            created_at_utc: Utc::now().to_rfc3339(),
            diagnostic_payload: json!({ (STAGE_MODELS): message.diagnostic_payload[STAGE_MODELS] }),
        };
        Self {
            designation,
            selectors: FinalPromotionAuthoritySelectors { operator, validator },
            receipt,
            custody,
            decision_operation_id: Uuid::now_v7(),
            decision,
        }
    }
}

impl OperatorChatLaunchService {
    /// Takes the route of `request` from the review of the designated runner to its running execution. Only the
    /// workspace Owner may do that; needs the Create right of that login in the current scope.
    ///
    /// Everything that can be known before is checked before the review, which costs the first generation.
    pub(crate) async fn start_validator_route(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authentication: RoleAuthorityAuthInput,
        scope: &ExactResourceScopeAttribution,
        mut request: OperatorChatRoutingLifecycleRequest,
        decision: ValidatorRouteDecision,
    ) -> Result<Value, OperatorChatError> {
        bootstrap.surreal.authorize_validator_delegation_parent(
            &bootstrap.capability_registry, authentication.clone(), scope,
        ).await.map_err(OperatorChatError::ValidatorAssociationReadback)?;
        let request_sha256 = super::operator_chat::sha256_hex(
            &serde_json::to_vec(&(&request, &decision)).map_err(ModelLaneError::from)?,
        );
        let begun = self.validator_routes().lock()
            .begun_by(&request.execution_id, decision.operation_id, &request_sha256)?;
        let route = match begun {
            Some(route) => route,
            None => {
                let route = Box::pin(self.check_validator_route(
                    bootstrap, authentication.clone(), scope, &request, &decision, request_sha256,
                )).await?;
                self.validator_routes().claim(&request.execution_id, route)?
            }
        };

        let mut progress = route.progress.lock().await;
        if matches!(*progress, RouteProgress::Checked(_)) {
            route.require_not_cancelled()?;
            // From here on the operation is spent, also when this step fails: no request may review twice.
            if let RouteProgress::Checked(checked) = std::mem::replace(&mut *progress, RouteProgress::ReviewSpent) {
                *progress = Box::pin(self.review_validator_route(
                    bootstrap, authentication.clone(), &route, *checked, decision.criteria,
                )).await?;
            }
        }
        if let RouteProgress::Accepted(accepted) = &*progress {
            let decided = Box::pin(self.decide_validator_route(
                bootstrap, authentication.clone(), scope, &route, accepted,
            )).await;
            match decided {
                Ok(decided) => *progress = decided,
                // Accepted stays, so the same request tries again; after a cancel below it only ends the lane.
                Err(error) if route.require_not_cancelled().is_ok() => return Err(error),
                Err(_) => {}
            }
        }
        if let RouteProgress::NotStarted(answer) = &*progress {
            return Ok(answer.clone());
        }
        let decided = match &*progress {
            RouteProgress::Decided { decision_id, authority, reviewer } => {
                Some((decision_id.clone(), authority.clone(), reviewer.clone()))
            }
            _ => None,
        };
        let next = if decided.is_some() { RoutePhase::Started } else { RoutePhase::Open };
        if route.leave_open(next) == RoutePhase::Cancelled {
            // The cancel may have looked for the lane before it was stored.
            self.end_validator_route(&route, ModelLaneStatus::Cancelled).await;
            return Err(refused("execution_cancelled"));
        }
        let (decision_id, authority, reviewer) = decided.ok_or_else(|| refused("review_without_result"))?;
        request.selecting_decision_id = decision_id.clone();
        request.authority = authority.clone();
        request.stages = route.stages.clone();
        // A repeat has the same values.
        let _ = route.started.set(StartedRoute { request: request.clone(), reviewer: *reviewer });
        let batch = Box::pin(self.execute_routing_lifecycle(request)).await?;
        let mut answer = serde_json::to_value(&batch).map_err(ModelLaneError::from)?;
        answer["decision"] = json!({
            "operation_id": route.operation_id,
            "started": true,
            "selecting_decision_id": decision_id,
            "authority": authority,
            "validator_lane_id": route.lane_id,
        });
        answer["validator_runner"] = json!(self.settle_validator_route(&batch.execution).await);
        Ok(answer)
    }

    async fn check_validator_route(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authentication: RoleAuthorityAuthInput,
        scope: &ExactResourceScopeAttribution,
        request: &OperatorChatRoutingLifecycleRequest,
        decision: &ValidatorRouteDecision,
        request_sha256: String,
    ) -> Result<ValidatorRoute, OperatorChatError> {
        let invalid = |reason: &str| OperatorChatError::Invalid(reason.to_owned());
        let store = self.coordinator().model_lane_store()
            .ok_or_else(|| invalid("a validator route requires canonical storage"))?;
        if request.execution_id.trim().is_empty() || !review_can_be_asked(decision.operation_id, &decision.criteria) {
            return Err(invalid("a validator route needs an execution id, a new operation id and 1 to 128 criteria"));
        }
        let given = &request.authority;
        if !request.selecting_decision_id.is_empty() || given.validator_authority_ref.is_some()
            || given.cloud_consent_receipt_ref.is_some()
            || given.operator_authority_ref.as_ref().is_some_and(|approval| *approval != decision.approval_ref)
        {
            return Err(refused("decision_and_authority_are_made_here"));
        }

        let designation = self.validator_routes().lock().designations.get(&decision.designation_ref).cloned()
            .filter(|designation| designation.request().scope == *scope)
            .ok_or_else(|| refused("designation_unknown"))?;
        let run_id = &request.context.run_id;
        let not_approved = || refused("run_of_no_artifact_approval");
        let approval_operation: Uuid = run_id.strip_prefix(super::operator_chat::ARTIFACT_APPROVAL_RUN)
            .and_then(|id| id.parse().ok())
            .ok_or_else(not_approved)?;
        let replay = match Box::pin(bootstrap.surreal.read_owner_model_lane_replay(
            bootstrap, authentication.clone(), &store, run_id,
        )).await {
            Ok(replay) => replay,
            Err(ModelLaneError::NotFound(_)) => return Err(not_approved()),
            Err(error) => return Err(error.into()),
        };
        let run = replay.run;
        let message = replay.messages.into_iter()
            .find(|message| message.diagnostic_payload.get("routing_launch_plan").is_some())
            .ok_or_else(not_approved)?;
        if run.routing_policy != ModelLaneRoutingPolicy::ValidatorLane.as_str() {
            return Err(refused("policy_is_not_validator_lane"));
        }
        // Repeats the approval that the Owner already sent, which answers with the stored one.
        let ApprovedArtifact { plan, approval, evidence_ref } = Box::pin(self.approve_stored_artifact(
            bootstrap, authentication.clone(), scope, approval_operation, &run, &message,
        )).await?;
        if evidence_ref != decision.approval_ref {
            return Err(refused("approval_of_another_run"));
        }
        let designated = designation.request();
        if designated.run != approval.run || designated.subject != approval.subject
            || designated.expected != approval.expected
        {
            return Err(refused("designation_of_another_artifact"));
        }
        if [approval_operation, designated.operation_id].contains(&decision.operation_id) {
            return Err(refused("operation_id_used"));
        }
        if request.context.initial_input_ref != format!("model-lane-message://{}", message.message_id)
            || request.context.initial_input_sha256 != message.payload_sha256
        {
            return Err(refused("input_of_another_artifact"));
        }

        let (verdict_stage, lane_id) = plan.iter()
            .find(|stage| stage.dispatch_target == ModelLaneRoutingDispatchTarget::Validator)
            .and_then(|stage| Some((stage.stage_id.clone(), stage.lane_id.clone()?)))
            .ok_or_else(not_approved)?;
        let mut stages = request.stages.clone();
        if !stages.iter().any(|stage| stage.stage_id == verdict_stage) {
            stages.push(OperatorChatRoutingStageRequest {
                stage_id: verdict_stage.clone(),
                lane_id: Some(lane_id.clone()),
                selection: None,
                authority_lane_id: None,
            });
        }
        for stage in stages.iter_mut().filter(|stage| stage.stage_id == verdict_stage) {
            // Without this lane the validator stage would fail after the candidate was generated.
            for named in [&mut stage.lane_id, &mut stage.authority_lane_id] {
                if *named.get_or_insert_with(|| lane_id.clone()) != lane_id {
                    return Err(refused("another_validator_lane"));
                }
            }
        }
        let launches = self.routing_launches_from_canonical_run(
            &OperatorChatRoutingLifecycleRequest { stages: stages.clone(), ..request.clone() }, &run, &plan,
        )?;
        let complete = launches.len() == plan.len() && plan.iter().all(|planned| {
            launches.iter().any(|launch| launch.stage_id == planned.stage_id
                && launch.request.is_some() == planned.model_id.is_some())
        });
        if !complete {
            return Err(refused("stages_differ_from_the_plan"));
        }
        let graph = ModelLaneRoutingGraph::for_policy(ModelLaneRoutingPolicy::ValidatorLane);
        let models = planned_stage_models(&graph, &message.diagnostic_payload)
            .map_err(OperatorChatError::Invalid)?
            .ok_or_else(not_approved)?;
        check_stage_models(&models, &launches).map_err(|_| refused("model_differs_from_the_plan"))?;

        let runner = self.designated_runner(&designation)?;
        let coordinator = self.coordinator();
        if coordinator.session_state(runner) != Some(ModelSessionState::Ready) {
            return Err(refused("runner_is_busy"));
        }
        let counted = |code, needed: u64, available: u64| OperatorChatError::RoutingDecisionRefused {
            code, needed: Some(needed), available: Some(available),
        };
        // Both reviews and the candidate between them.
        let needed = coordinator.provider_invocation_timeout().saturating_mul(3);
        let left = coordinator.session_lease_end(runner)
            .and_then(|end| (end - Utc::now()).to_std().ok())
            .unwrap_or_default();
        if left < needed {
            return Err(counted("runner_ends_too_early", needed.as_secs(), left.as_secs()));
        }
        let (sessions, used) = (coordinator.max_concurrent() as u64, coordinator.slot_occupancy() as u64);
        if sessions <= used {
            return Err(counted("no_free_session", used + 1, sessions));
        }
        for launch in launches.iter().filter_map(|launch| launch.request.as_ref()) {
            // Only a look: the folder is free again at once. The runner holds the lock of its own folder.
            match CheckoutLeaseGuard::acquire(launch, 0) {
                Ok(_) => {}
                Err(SwarmError::CheckoutLeaseConflict { .. }) => return Err(refused("folder_in_use")),
                Err(error) => return Err(error.into()),
            }
        }
        let read = Self::owner_read_scope(bootstrap, &authentication, scope).await?;
        let executions = bootstrap.surreal.with_record_user_scope(read, with_model_lane_subject(
            ModelLaneOperationSubject { kind: ResourceKind::Workspace, external_id: scope.workspace_id.to_string() },
            Box::pin(store.routing_execution_diagnostics_for_run(run_id)),
        )).await?;
        if executions.iter().any(|execution| execution.execution_id == request.execution_id) {
            return Err(refused("execution_exists"));
        }

        let operator = RoleEvidenceConsumeSelector {
            evidence_ref: role::RoleEvidenceRef::parse(&evidence_ref)
                .map_err(|error| OperatorChatError::Invalid(error.to_string()))?,
            expectation: role::ResolutionExpectation {
                receipt_scope: approval.scope,
                role: role::Role::Operator,
                run: approval.run,
                subject: approval.subject,
                purpose: role::Purpose::PriorSelection,
                expected: approval.expected,
            },
            designation_ref: None,
            producer: None,
        };
        Ok(ValidatorRoute {
            operation_id: decision.operation_id,
            request_sha256,
            run_id: run.run_id.clone(),
            lane_id,
            runner,
            stages,
            phase: Mutex::new(RoutePhase::Open),
            progress: tokio::sync::Mutex::new(RouteProgress::Checked(Box::new(
                CheckedRoute { designation, operator, run, message, plan },
            ))),
            started: OnceLock::new(),
            stage_review: Arc::default(),
            reviewed: AtomicBool::new(false),
        })
    }

    /// The Read right of the login for its workspace. The current scope is its Create right, with which the executions
    /// of a run cannot be read.
    async fn owner_read_scope(
        bootstrap: &crate::AccountBootstrapState,
        authentication: &RoleAuthorityAuthInput,
        scope: &ExactResourceScopeAttribution,
    ) -> Result<RecordUserScope, OperatorChatError> {
        let mut authorization = authentication.workspace_creation_request(scope.workspace_id.as_str());
        authorization.capability_id = "fs.read".into();
        authorization.action = ResourceAction::Read;
        let (session_token, channel_binding_hash) =
            (authorization.session_token.clone(), authorization.channel_binding_hash.clone());
        let decision = bootstrap.surreal.authorize_protected_resource(authorization).await
            .map_err(OperatorChatError::ValidatorAssociationReadback)?;
        Ok(RecordUserScope {
            grant_id: Some(decision.grant_id),
            workspace_id: Some(scope.workspace_id.to_string()),
            session_token,
            channel_binding_hash,
            resource_id: decision.resource_id,
            session_id: decision.session_id,
            capability_id: "fs.read".into(),
            action: ResourceAction::Read,
        })
    }

    /// The session of the runner, as long as it is the one that was designated.
    fn designated_runner(
        &self,
        designation: &WorkspaceValidatorRunnerDesignationRecord,
    ) -> Result<ModelInstanceId, OperatorChatError> {
        let named = &designation.request().runner;
        let ended = || refused("runner_has_ended");
        let registered = self.coordinator()
            .registered_validator_instance_by_ref(&named.producer_instance_ref)
            .map_err(|_| ended())?;
        self.coordinator().current_validator_producer(&registered).ok().flatten()
            .filter(|producer| producer.registration_ref() == named.producer_registration_ref
                && producer.spawn_generation() == named.producer_spawn_generation
                && producer.registered_principal() == &named.producer_registered_principal)
            .ok_or_else(ended)?;
        Ok(*registered.instance_id())
    }

    /// The validator that was designated for the waiting validator stage of `execution_id`, when this process still holds
    /// the start of that route and `scope` designated it. Only reads.
    pub(super) fn waiting_validator(
        &self,
        execution_id: &str,
        lane_id: Option<&str>,
        scope: &ExactResourceScopeAttribution,
    ) -> Option<WaitingValidator> {
        let route = self.validator_routes().of_execution(execution_id)
            .filter(|route| lane_id == Some(route.lane_id.as_str()))?;
        let designation = &route.started.get()?.reviewer.designation;
        if designation.request().scope != *scope {
            return None;
        }
        let coordinator = self.coordinator();
        let state = self.designated_runner(designation).ok()
            .and_then(|runner| coordinator.session_state(runner));
        let state = match state {
            Some(ModelSessionState::Ready) => "ready",
            Some(ModelSessionState::Generating) => "busy",
            _ => "ended",
        };
        let live = state != "ended";
        Some(WaitingValidator {
            designation_ref: format!("eventledger://validator-designation/{}", designation.event().event_id),
            state,
            ends_at_utc: coordinator.session_lease_end(route.runner).filter(|_| live),
            model: coordinator.running_operator_chat_launches(scope).iter()
                .find(|launch| live && launch.instance_id() == route.runner)
                .and_then(|launch| RoutingStageModel::of_request(launch.committed_request())),
        })
    }

    async fn review_validator_route(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authentication: RoleAuthorityAuthInput,
        route: &ValidatorRoute,
        checked: CheckedRoute,
        criteria: Vec<String>,
    ) -> Result<RouteProgress, OperatorChatError> {
        use handshake_validator_review::domain::AdvisoryRecommendation;
        let review = Box::pin(self.review_with_designated_runner(
            bootstrap, authentication, &checked.designation, checked.operator.clone(), route.operation_id,
            &checked.message.diagnostic_payload["capture"], criteria, None,
        )).await;
        // A cancel ends the runner, and the review then fails.
        route.require_not_cancelled()?;
        let review = review?;
        if let Some((receipt, custody)) = review.signed {
            let validator = validator_prior_selector(&checked.designation, &receipt)?;
            let accepted = AcceptedRoute::new(checked, validator, receipt, custody, route.operation_id);
            return Ok(RouteProgress::Accepted(Box::new(accepted)));
        }
        let report = review.report;
        let changes = report.as_ref()
            .is_ok_and(|report| report.recommendation == AdvisoryRecommendation::RecommendChanges);
        // This verdict is final for the artifact. After any other answer the same runner can be asked again.
        let runner = if changes {
            self.end_validator_route(route, ModelLaneStatus::Completed).await
        } else {
            self.validator_runner_state(route)
        };
        let mut told = told_review(route.operation_id, report);
        told["started"] = false.into();
        Ok(RouteProgress::NotStarted(json!({ "decision": told, "validator_runner": runner })))
    }

    async fn decide_validator_route(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authentication: RoleAuthorityAuthInput,
        scope: &ExactResourceScopeAttribution,
        route: &ValidatorRoute,
        accepted: &AcceptedRoute,
    ) -> Result<RouteProgress, OperatorChatError> {
        route.require_not_cancelled()?;
        let store = self.coordinator().model_lane_store()
            .ok_or_else(|| OperatorChatError::Invalid("a validator route requires canonical storage".into()))?;
        // The lane is that of the plan, and only for the runner that is designated for this run.
        let runner = self.designated_runner(&accepted.designation)?;
        let lane = Box::pin(self.record_validator_lane(&route.run_id, &route.lane_id, runner)).await?;
        let session = runner.to_string();
        if lane.session_id != session || lane.model_session_id != session || lane.status != ModelLaneStatus::Ready {
            return Err(refused("validator_lane_of_another_runner"));
        }
        let authorization = authentication.workspace_creation_request(scope.workspace_id.as_str());
        let (operation_id, selectors, input) =
            (accepted.decision_operation_id, &accepted.selectors, &accepted.decision);
        let stored = Box::pin(store.record_promotion_decision_with_read_custody(
            bootstrap, authorization.clone(), operation_id, selectors.clone(), input.clone(), accepted.custody.clone(),
        )).await;
        let decision = match stored {
            Ok(decision) => decision,
            // An earlier attempt may have stored it and lost the answer.
            Err(error) => Box::pin(store.retry_committed_promotion_decision(
                bootstrap, authorization, operation_id, selectors.clone(), input.clone(),
            )).await.map_err(|_| error)?,
        };
        if decision.outcome != ModelLanePromotionOutcome::Approved {
            let runner = self.end_validator_route(route, ModelLaneStatus::Cancelled).await;
            return Ok(RouteProgress::NotStarted(json!({
                "decision": {
                    "operation_id": route.operation_id,
                    "started": false,
                    "selecting_decision_id": decision.decision_id,
                    "denial_reason": decision.denial_reason,
                },
                "validator_runner": runner,
            })));
        }
        Ok(RouteProgress::Decided {
            decision_id: decision.decision_id.clone(),
            authority: ModelLaneRoutingAuthority {
                cloud_consent_receipt_ref: None,
                validator_authority_ref: input.validator_authority_ref.clone(),
                operator_authority_ref: input.operator_authority_ref.clone(),
            },
            reviewer: Box::new(Reviewer {
                designation: accepted.designation.clone(),
                operator: accepted.selectors.operator.clone(),
                receipt: accepted.receipt.clone(),
            }),
        })
    }

    /// Prepares the review of the candidate that the validator stage waits for. A repeat gets what its first request
    /// has reached. Only the workspace Owner may do that; needs the Update right of that login in the current scope.
    ///
    /// Everything that can be known before is checked here, because the review costs a generation.
    pub(crate) async fn begin_stage_review(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authentication: RoleAuthorityAuthInput,
        scope: &ExactResourceScopeAttribution,
        request: &ValidatorStageReviewRequest,
    ) -> Result<StageReviewTurn, OperatorChatError> {
        bootstrap.surreal.authorize_validator_delegation_parent(&bootstrap.capability_registry, authentication, scope)
            .await.map_err(OperatorChatError::ValidatorAssociationReadback)?;
        if !review_can_be_asked(request.operation_id, &request.criteria) {
            return Err(OperatorChatError::Invalid("a review needs a new operation id and 1 to 128 criteria".into()));
        }
        let route = self.validator_routes().of_execution(&request.execution_id)
            .ok_or_else(|| refused("no_validator_route"))?;
        let StartedRoute { request: started, reviewer } =
            route.started.get().ok_or_else(|| refused("stage_does_not_wait_yet"))?;
        let designation_event = &reviewer.designation.event().event_id;
        if reviewer.designation.request().scope != *scope
            || request.designation_ref != format!("eventledger://validator-designation/{designation_event}")
        {
            return Err(refused("designation_of_another_artifact"));
        }
        if !started.stages.iter()
            .any(|stage| stage.stage_id == request.stage_id && stage.lane_id.as_ref() == Some(&route.lane_id))
        {
            return Err(refused("not_the_validator_stage"));
        }
        let request_sha256 = super::operator_chat::sha256_hex(
            &serde_json::to_vec(request).map_err(ModelLaneError::from)?,
        );

        let mut kept = route.stage_review.clone().lock_owned().await;
        if let Some(review) = kept.as_ref().filter(|review| review.operation_id == request.operation_id) {
            if review.request_sha256 != request_sha256 {
                return Err(refused("operation_id_used"));
            }
            return Ok(StageReviewTurn { route: route.clone(), kept, todo: None });
        }
        let (stage, stage_request) = self.stage_to_review(&route, &reviewer.receipt, request).await?;
        if kept.as_ref().is_some_and(|review| matches!(review.state, StageReviewState::Signed { .. })
            && review.stage_request == stage_request)
        {
            return Err(refused("signed_review_waits"));
        }
        let runner = self.designated_runner(&reviewer.designation)?;
        let coordinator = self.coordinator();
        if coordinator.session_state(runner) != Some(ModelSessionState::Ready) {
            return Err(refused("runner_is_busy"));
        }
        // One call, and time to sign.
        let needed = coordinator.provider_invocation_timeout() + std::time::Duration::from_secs(30);
        let left = coordinator.session_lease_end(runner)
            .and_then(|end| (end - Utc::now()).to_std().ok())
            .unwrap_or_default();
        if left < needed {
            return Err(OperatorChatError::RoutingDecisionRefused {
                code: "runner_ends_too_early", needed: Some(needed.as_secs()), available: Some(left.as_secs()),
            });
        }
        self.validator_routes().spend(request.operation_id)?;
        *kept = Some(StageReview {
            operation_id: request.operation_id,
            request_sha256,
            stage_request,
            state: StageReviewState::Spent,
        });
        Ok(StageReviewTurn { route: route.clone(), kept, todo: Some(stage) })
    }

    /// The candidate of the stage of `request` with its content, and the message with which the stage asks for it.
    async fn stage_to_review(
        &self,
        route: &ValidatorRoute,
        receipt: &role::RoleReceipt,
        request: &ValidatorStageReviewRequest,
    ) -> Result<((StageUnderReview, Value), String), OperatorChatError> {
        use ModelLaneRoutingStageStateKind as State;
        let store = self.coordinator().routing_execution_store()
            .ok_or_else(|| OperatorChatError::Invalid("a review requires a scoped ModelLaneStore".into()))?;
        let (execution, candidate) = Box::pin(store.stage_with_candidate(&request.execution_id, &request.stage_id)).await
            .map_err(SwarmError::LedgerFailed)?
            .ok_or_else(|| refused("stage_does_not_wait_yet"))?;
        let stage = execution.stages.get(&request.stage_id).ok_or_else(|| refused("not_the_validator_stage"))?;
        let over = !matches!(execution.status,
            ModelLaneRoutingExecutionStatus::Running | ModelLaneRoutingExecutionStatus::AwaitingAuthority);
        match stage.state {
            State::AwaitingAuthority if !over => {}
            State::Scheduled | State::Claimed | State::InFlight if !over => {
                return Err(refused("stage_does_not_wait_yet"));
            }
            _ => return Err(refused("stage_has_ended")),
        }
        let now = u64::try_from(Utc::now().timestamp_millis()).unwrap_or_default();
        if stage.lease_expires_at_unix_ms.is_none_or(|ends| ends <= now) {
            return Err(refused("stage_lease_has_ended"));
        }
        let prior_ref = format!("eventledger://role-authority/{}", receipt.event.event_id);
        if stage.authority_ref.as_ref() != Some(&prior_ref) || stage.lane_id.as_ref() != Some(&route.lane_id) {
            return Err(refused("validator_lane_of_another_runner"));
        }
        // The runner may not judge its own work.
        let runner = route.runner.to_string();
        if execution.stages.values().any(|stage| stage.instance_id.as_ref() == Some(&runner)) {
            return Err(refused("runner_wrote_the_candidate"));
        }
        let (Some(candidate), Some(asked)) = (candidate, stage.authority_request_message_ref.clone()) else {
            return Err(refused("candidate_is_missing"));
        };
        let under_review = StageUnderReview {
            prior: receipt.clone(),
            key: role::StageAckKey {
                execution_id: execution.execution_id.clone(),
                stage_id: stage.stage_id.clone(),
                lane_id: route.lane_id.clone(),
                authority_request_message_ref: asked.clone(),
                prior_receipt_ref: role::RoleEvidenceRef::parse(&prior_ref)
                    .map_err(|error| OperatorChatError::Invalid(error.to_string()))?,
                selecting_decision_id: Some(execution.selecting_decision_id.clone()),
            },
            candidate: role::ArtifactSubject {
                artifact_ref: candidate.artifact_ref.clone(),
                manifest_ref: candidate.artifact_manifest_ref.clone(),
                version: candidate.event_stream_version.to_string(),
                sha256: role::ContentSha256::from_hex(&candidate.artifact_sha256)
                    .map_err(|error| OperatorChatError::Invalid(error.to_string()))?,
            },
        };
        Ok(((under_review, candidate.payload_json.clone()), asked))
    }

    /// The runner reviews the candidate of `turn` and signs its report. Needs the Create right of the login in the
    /// current scope.
    pub(crate) async fn review_stage(
        &self,
        bootstrap: &crate::AccountBootstrapState,
        authentication: RoleAuthorityAuthInput,
        turn: &mut StageReviewTurn,
        criteria: Vec<String>,
    ) -> Result<(), OperatorChatError> {
        let route = turn.route.clone();
        let (Some((stage, candidate)), Some(started), Some(operation_id)) =
            (turn.todo.take(), route.started.get(), turn.kept.as_ref().map(|review| review.operation_id))
        else {
            return Err(refused("review_without_result"));
        };
        let reviewer = &started.reviewer;
        let review = Box::pin(self.review_with_designated_runner(
            bootstrap, authentication, &reviewer.designation, reviewer.operator.clone(), operation_id, &candidate,
            criteria, Some(stage),
        )).await;
        let review = match review {
            Ok(review) => review,
            // A cancel of the execution ends the runner, and the review then fails.
            Err(error) => {
                self.designated_runner(&reviewer.designation)?;
                return Err(error.into());
            }
        };
        let mut told = told_review(operation_id, review.report);
        told["signed"] = review.signed.is_some().into();
        turn.set(match review.signed {
            Some((receipt, review)) => {
                told["verdict_ref"] = format!("eventledger://role-authority/{}", receipt.event.event_id).into();
                StageReviewState::Signed { review, told }
            }
            None => StageReviewState::NotSigned(json!({
                "review": told, "validator_runner": self.validator_runner_state(&route),
            })),
        });
        Ok(())
    }

    /// The execution, when its stage has ended with `review`. Needs the Update right of the login in the current scope.
    pub(crate) async fn execution_ended_by(
        &self,
        execution_id: &str,
        stage_id: &str,
        review: &InitialValidatorIssuance,
    ) -> Result<Option<ModelLaneRoutingExecutionState>, OperatorChatError> {
        if !matches!(self.validator_routing_answer(execution_id, stage_id, review).await?, OperatorRoutingAnswer::Used) {
            return Ok(None);
        }
        let Some(store) = self.coordinator().routing_execution_store() else { return Ok(None) };
        Ok(Box::pin(store.transition_snapshot_with_replay(execution_id)).await
            .map_err(SwarmError::LedgerFailed)?
            .map(|(execution, _)| execution))
    }

    /// Cancels the start of `execution_id` when no execution is stored for it yet. `false` when there is no such start.
    /// The caller has the Update right of the login, and ends the runner with [`Self::end_cancelled_validator_route`].
    pub(crate) fn cancel_validator_route_before_start(&self, execution_id: &str) -> bool {
        self.validator_routes().of_execution(execution_id)
            .is_some_and(|route| route.leave_open(RoutePhase::Cancelled) == RoutePhase::Cancelled)
    }

    pub(crate) fn has_validator_route(&self, execution_id: &str) -> bool {
        self.validator_routes().of_execution(execution_id).is_some()
    }

    pub(crate) async fn end_cancelled_validator_route(&self, execution_id: &str) -> Option<Value> {
        let route = self.validator_routes().of_execution(execution_id)?;
        Some(self.end_validator_route(&route, ModelLaneStatus::Cancelled).await)
    }

    /// Ends the runner and its lane when the execution has ended; until then the runner waits for its second review.
    /// `None` when this process has no validator route of the execution. Needs the Create right of the login.
    pub(crate) async fn settle_validator_route(&self, execution: &ModelLaneRoutingExecutionState) -> Option<Value> {
        let route = self.validator_routes().of_execution(&execution.execution_id)?;
        let status = match execution.status {
            ModelLaneRoutingExecutionStatus::Running | ModelLaneRoutingExecutionStatus::AwaitingAuthority => {
                return Some(self.validator_runner_state(&route));
            }
            ModelLaneRoutingExecutionStatus::Succeeded => ModelLaneStatus::Completed,
            // The runner did its work: its report asked for changes.
            ModelLaneRoutingExecutionStatus::Failed if route.reviewed.load(Ordering::SeqCst) => ModelLaneStatus::Completed,
            ModelLaneRoutingExecutionStatus::Failed | ModelLaneRoutingExecutionStatus::Cancelled => {
                ModelLaneStatus::Cancelled
            }
        };
        Some(self.end_validator_route(&route, status).await)
    }

    /// A failure is only told: it changes nothing in the result of the route, and the runner ends with its lifetime.
    async fn end_validator_route(&self, route: &ValidatorRoute, status: ModelLaneStatus) -> Value {
        let coordinator = self.coordinator();
        let completed = status == ModelLaneStatus::Completed;
        let reason = if completed { "the validator route is over" } else { "the validator route did not succeed" };
        if coordinator.session_state(route.runner).is_some() {
            let ended = if completed {
                Box::pin(coordinator.complete_session(route.runner)).await
            } else {
                Box::pin(coordinator.cancel_session(route.runner, reason)).await
            };
            if let Err(error) = ended {
                tracing::warn!(target: "handshake_core::swarm_orchestration", runner = %route.runner, %error,
                    "a validator runner was not ended; it ends with its lifetime");
            }
        }
        let lane = Box::pin(self.end_validator_lane(&route.run_id, &route.lane_id, status, reason)).await;
        if let Err(error) = &lane {
            tracing::warn!(target: "handshake_core::swarm_orchestration", lane_id = %route.lane_id, %error,
                "the lane of a validator runner was not ended");
        }
        let mut state = self.validator_runner_state(route);
        state["lane_ended"] = lane.is_ok().into();
        state
    }

    fn validator_runner_state(&self, route: &ValidatorRoute) -> Value {
        json!({
            "instance_ref": route.runner.to_string(),
            "ended": self.coordinator().session_state(route.runner).is_none(),
            "ends_at_utc": self.coordinator().session_lease_end(route.runner).map(|end| end.to_rfc3339()),
        })
    }
}
