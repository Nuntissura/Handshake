//! Focused embedded-Surreal proof for routing execution durability.
//!
//! These tests exercise the public ModelLane persistence facade. The higher-level
//! executor's lease/recovery methods are crate-private, so their control flow is
//! covered by unit tests in that module; this target attacks their durable CAS,
//! fencing, cancellation, scope, restart, and EventLedger boundary.

mod surreal_test_store_support;

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use handshake_core::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use handshake_core::storage::surreal::{
    RowFilter, ScalarValue, SurrealStorage, TableSelector, TestFieldMutation, TestMutationValue,
};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneLocusBinding, ModelLaneRecoveryState, ModelLaneRunRecord, ModelLaneStore,
    NewModelLaneRun,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceScope, WorkspaceScopeRef,
};
use handshake_core::swarm_orchestration::routing::{
    ModelLaneRoutingAuthority, ModelLaneRoutingDispatchTarget, ModelLaneRoutingStageLaunchPlan,
};
use handshake_core::swarm_orchestration::routing_execution::{
    ModelLaneRoutingExecutionState, ModelLaneRoutingExecutionStatus, ModelLaneRoutingStageClaim,
    ModelLaneRoutingStageState, ModelLaneRoutingStageStateKind,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surreal_test_store_support::IsolatedSurrealTestStore;
use uuid::Uuid;
use std::{sync::Arc, future::Future, pin::Pin};
use futures::FutureExt;
use handshake_core::AccountBootstrapState;
use handshake_core::storage::{Database, surreal::SurrealDatabase};
use handshake_core::storage::surreal::resource_authority::{
    AuthorizationDecision, AuthorizationRequest, ResourceAction, ResourceGrantSpec, ResourceKind,
};
use handshake_core::test_harness::{ac9_role_authority::Ac9RoleAuthorityFixture,
    crdt_workspace::{AuthenticatedModelLaneFixture, AuthenticatedModelLaneTestOperation}};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneError, ModelLaneResult, ModelLanePromotionDecisionRecord, ModelLanePromotionOutcome,
    ModelLaneMessageRecord, ModelLaneRecord,
    NewModelLane, NewModelLaneMessage, NewModelLanePromotionDecision,
    NewModelLaneContextBundleArtifactBinding, LaunchAuthority, ModelLaneAuthority, ModelLaneKind,
    ModelLaneMessageKind, ModelLaneProviderKind, ModelLaneRoutingMetadata, ModelLaneRoutingPolicy,
    ModelLaneRoutingTestStep, ModelLaneRoutingTestWrite, ModelLaneStatus, ModelLaneTarget, RuntimeBinding,
};
use handshake_core::swarm_orchestration::routing::{ModelLaneRoutingGraph};
use handshake_core::swarm_orchestration::routing_execution::ModelLaneRoutingExecutionDiagnostics;

const WP_ID: &str = "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1";
const MT_ID: &str = "MT-017";
const BOARD_ID: &str = "task-board://wp-1";
const STAGE_ID: &str = "local-attempt";
const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct OpenHandle<T>(Option<T>);
impl<T> std::ops::Deref for OpenHandle<T> {
    type Target = T;
    fn deref(&self) -> &T { self.0.as_ref().expect("open owned fixture handle") }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleRetirement { Unknown, Owned, Retired }
type RoleRetirementMarkers = Arc<std::sync::Mutex<BTreeMap<String, RoleRetirement>>>;
struct AuthenticatedRoutingStore {
    inner: ModelLaneStore,
    retirement: RoleRetirementMarkers,
    scope: ResourceScope,
    bootstrap: AccountBootstrapState,
    authorization: AuthorizationRequest,
}
impl AuthenticatedRoutingStore {
    fn mark_role_retirement(&self, state: RoleRetirement) {
        self.retirement.lock().unwrap_or_else(|error| error.into_inner())
            .insert(self.authorization.external_resource_id.clone(), state);
    }
    async fn operation(&self, action: ResourceAction) -> ModelLaneResult<AuthenticatedModelLaneTestOperation> {
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&self.scope)
            .map_err(|error| ModelLaneError::AuthorityDenied(format!("exact owner scope required: {error}")))?;
        let mut request = self.authorization.clone();
        request.action = action;
        request.capability_id = if action == ResourceAction::Read { "fs.read" } else { "fs.write" }.into();
        AuthenticatedModelLaneTestOperation::authorize(self.bootstrap.surreal.clone(), request, exact).await
    }
    async fn commit_routing_execution_atomic(&self, revision: u64, claim: Option<&ModelLaneRoutingStageClaim>,
        next: ModelLaneRoutingExecutionState, attempt: ModelLaneRoutingStageState,
        status: &str, events: Vec<NewKernelEvent>) -> ModelLaneResult<ModelLaneRoutingExecutionState> {
        self.operation(if revision == 0 { ResourceAction::Create } else { ResourceAction::Update }).await?
            .run_with_configured_registry(self.bootstrap.capability_registry.clone(),
                self.inner.commit_routing_execution_atomic(revision, claim, next, attempt, status, events)).await
    }
    async fn routing_execution_snapshot(&self, id: &str) -> ModelLaneResult<Option<ModelLaneRoutingExecutionState>> {
        self.operation(ResourceAction::Read).await?.run_with_configured_registry(
            self.bootstrap.capability_registry.clone(), self.inner.routing_execution_snapshot(id)).await
    }
    async fn routing_execution_diagnostics_for_run(&self, run: &str) -> ModelLaneResult<Vec<ModelLaneRoutingExecutionDiagnostics>> {
        self.operation(ResourceAction::Read).await?.run_with_configured_registry(
            self.bootstrap.capability_registry.clone(), self.inner.routing_execution_diagnostics_for_run(run)).await
    }
}

struct Fixture {
    native: authenticated_promotion_fixture::PublicPromotionFixture,
    storage: OpenHandle<SurrealStorage>,
    scope: ResourceScope,
    store: OpenHandle<AuthenticatedRoutingStore>,
    run: ModelLaneRunRecord,
    selection: ModelLanePromotionDecisionRecord,
    role_owner: Option<Ac9RoleAuthorityFixture>,
    execution_id: String,
}
impl std::ops::Deref for Fixture {
    type Target = authenticated_promotion_fixture::PublicPromotionFixture;
    fn deref(&self) -> &Self::Target { &self.native }
}
impl Fixture {
    async fn create(label: &str) -> Self {
        let mut native = authenticated_promotion_fixture::PublicPromotionFixture::create().await;
        let prepared = std::panic::AssertUnwindSafe(async {
            native.authenticate_workspace().await;
            let scope = native.scope.as_ref().expect("native workspace").clone();
            let store = Self::scoped_store(&native, scope.clone());
            let (run, selection, role_owner) = seed_selecting_authority(&store, sample_run(label), label).await;
            (scope, store, run, selection, role_owner)
        }).catch_unwind().await;
        match prepared {
            Ok((scope, store, run, selection, role_owner)) => Self {
                storage: OpenHandle(Some(native.isolated.storage().clone())), native, scope,
                store: OpenHandle(Some(store)), run, selection, role_owner: Some(role_owner),
                execution_id: format!("routing-{label}-{}", Uuid::now_v7().simple()),
            },
            Err(primary) => {
                let cleanup = std::panic::AssertUnwindSafe(native.cleanup()).catch_unwind().await.err();
                std::panic::resume_unwind(Box::new((primary, cleanup)));
            }
        }
    }
    fn scoped_store(native: &authenticated_promotion_fixture::PublicPromotionFixture, scope: ResourceScope)
        -> AuthenticatedRoutingStore {
        let mut authorization = native.authorization();
        if let Some(workspace) = scope.workspace.as_ref() {
            authorization.external_resource_id = workspace.as_str().into();
        }
        AuthenticatedRoutingStore {
            scope: scope.clone(),
            retirement: native.retirement.clone(),
            inner: ModelLaneStore::new_scoped_with_lifecycle(native.isolated.storage().clone(), scope,
                native.isolated.storage().resource_access_lifecycle()),
            bootstrap: native.bootstrap.as_ref().expect("actual bootstrap").clone(), authorization,
        }
    }
    fn store_for(&self, scope: ResourceScope) -> AuthenticatedRoutingStore { Self::scoped_store(&self.native, scope) }
    fn incomplete_store_for(&self, scope: ResourceScope) -> AuthenticatedRoutingStore { self.store_for(scope) }
    fn initial_projection(&self) -> (ModelLaneRoutingExecutionState, ModelLaneRoutingStageState) {
        projection(&self.run, &self.selection, &self.execution_id, 1, ModelLaneRoutingStageStateKind::Scheduled,
            None, None, None, ModelLaneRoutingExecutionStatus::Running, None)
    }
    async fn reopen(&mut self) {
        let registry = self.native.bootstrap.as_ref().unwrap().capability_registry.clone();
        if let Some(role) = self.role_owner.take() {
            retire_role_owner(&self.store, role).await.expect("drain original role owner before storage close; failure retains UNKNOWN allocation");
        }
        self.native.assert_roles_retired();
        drop(self.store.0.take());
        drop(self.storage.0.take());
        drop(self.native.bootstrap.take());
        self.native.isolated.reopen().await.expect("reopen original isolated storage after all handles drain");
        let storage = self.native.isolated.storage().clone();
        let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(storage.clone()));
        self.native.bootstrap = Some(AccountBootstrapState::new(database, storage.clone(), registry));
        self.store.0 = Some(Self::scoped_store(&self.native, self.scope.clone()));
        self.storage.0 = Some(storage);
    }
    async fn cleanup(&mut self) {
        if let Some(role) = self.role_owner.take() {
            retire_role_owner(&self.store, role).await
                .expect("original genuine role owner drain failed; retain UNKNOWN allocation");
        }
        self.native.assert_roles_retired();
        drop(self.store.0.take());
        drop(self.storage.0.take());
        self.native.cleanup().await;
    }
}

/// Callers need a multi-thread runtime: the role producer blocks its thread until the Flight Recorder
/// acknowledges an event, which a single-thread runtime cannot do meanwhile.
async fn with_fixture<F>(label: &str, case: F)
where F: for<'a> FnOnce(&'a mut Fixture) -> Pin<Box<dyn Future<Output = ()> + 'a>> {
    let mut fixture = Fixture::create(label).await;
    let primary = std::panic::AssertUnwindSafe(case(&mut fixture)).catch_unwind().await.err();
    let cleanup = std::panic::AssertUnwindSafe(fixture.cleanup()).catch_unwind().await.err();
    if primary.is_some() || cleanup.is_some() { std::panic::resume_unwind(Box::new((primary, cleanup))); }
}

fn assert_scope_denial(error: ModelLaneError, dimension: &str) {
    assert!(matches!(&error, ModelLaneError::AuthorityDenied(_)), "{dimension}: expected native authority/scope denial, got {error}");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initial_creation_retry_extra_event_and_restart_share_one_event_authority() {
    with_fixture("initial-restart", |fixture| Box::pin(async move {


    let namespace = fixture.isolated.namespace().to_owned();
    let database = fixture.isolated.database().to_owned();
    let (next, attempt) = fixture.initial_projection();
    let mut events = required_events(&next, &attempt, "initial", "pending");
    let context_handoff = extra_event(
        &next,
        "context-handoff-a",
        json!({
            "kind": "context_handoff",
            "from": "local-attempt",
            "to": "coordinator"
        }),
    );
    let context_idempotency = context_handoff.idempotency_key.clone();
    let (scoped_key, scoped_event_id) = scoped_event_identity(&fixture.scope, &context_idempotency,
        "model_lane_context_handoff", &format!("{}:context-handoff-a", fixture.execution_id));
    events.push(context_handoff);

    let committed = fixture
        .store
        .commit_routing_execution_atomic(
            0,
            None,
            next.clone(),
            attempt.clone(),
            "pending",
            events.clone(),
        )
        .await
        .expect("atomically create routing projection and canonical events");
    assert_eq!(committed.revision, 1);
    assert!(!committed.event_ledger_event_id.is_empty());
    assert!(committed.event_ledger_seq > 0);
    let committed_attempt = committed.stages.get(STAGE_ID).expect("durable stage");
    assert!(!committed_attempt.event_ledger_event_id.is_empty());
    assert!(committed_attempt.event_ledger_seq > 0);

    let inspector = fixture.storage.test_inspector();
    assert!(
        field_value_exists(
            &inspector,
            "kernel_event_ledger",
            "event_id",
            &committed.event_ledger_event_id,
        )
        .await,
        "execution projection must resolve to its canonical EventLedger row"
    );
    assert!(
        field_value_exists(
            &inspector,
            "kernel_event_ledger",
            "event_id",
            &committed_attempt.event_ledger_event_id,
        )
        .await,
        "attempt projection must resolve to its canonical EventLedger row"
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_execution").await,
        1
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_stage_attempt").await,
        1
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_outbox").await,
        1
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_extra_event_link").await,
        1
    );
    assert_one_scoped_extra_event(&inspector, &context_idempotency, &scoped_key, &scoped_event_id).await;
    let ledger_count = table_count(&inspector, "kernel_event_ledger").await;

    let retried = fixture
        .store
        .commit_routing_execution_atomic(0, None, next, attempt, "pending", events)
        .await
        .expect("identical initial retry returns the existing projection");
    assert_eq!(retried, committed);
    assert_eq!(
        table_count(&inspector, "kernel_event_ledger").await,
        ledger_count
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_extra_event_link").await,
        1
    );
    assert_one_scoped_extra_event(&inspector, &context_idempotency, &scoped_key, &scoped_event_id).await;

    drop(inspector);
    fixture.reopen().await;
    assert_eq!(fixture.isolated.namespace(), namespace);
    assert_eq!(fixture.isolated.database(), database);
    
    assert_eq!(
        fixture
            .store
            .routing_execution_snapshot(&fixture.execution_id)
            .await
            .expect("read restarted routing projection"),
        Some(committed)
    );


    })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_cas_event_set_conflict_and_stale_fence_cannot_mutate_cancellation() {
    with_fixture("cas-fence-cancel", |fixture| Box::pin(async move {


    let (initial, scheduled) = fixture.initial_projection();
    fixture
        .store
        .commit_routing_execution_atomic(
            0,
            None,
            initial.clone(),
            scheduled,
            "pending",
            required_events(
                &initial,
                initial.stages.get(STAGE_ID).expect("scheduled stage"),
                "initial",
                "pending",
            ),
        )
        .await
        .expect("seed initial routing revision");

    let lease_expiry = now_ms() + 600_000;
    let (claimed, claimed_attempt) = projection(
        &fixture.run,
        &fixture.selection,
        &fixture.execution_id,
        2,
        ModelLaneRoutingStageStateKind::Claimed,
        Some("worker-a"),
        Some("fence-a"),
        Some(lease_expiry),
        ModelLaneRoutingExecutionStatus::Running,
        None,
    );
    let claim_events = required_events(&claimed, &claimed_attempt, "claim", "claimed");
    let durable_claimed = fixture
        .store
        .commit_routing_execution_atomic(
            1,
            None,
            claimed.clone(),
            claimed_attempt.clone(),
            "claimed",
            claim_events.clone(),
        )
        .await
        .expect("claim revision wins CAS");

    let mut competing = claimed.clone();
    competing
        .stages
        .get_mut(STAGE_ID)
        .expect("competing stage")
        .detail = Some("losing concurrent writer".into());
    let competing_attempt = competing
        .stages
        .get(STAGE_ID)
        .expect("competing stage")
        .clone();
    let stale_error = fixture
        .store
        .commit_routing_execution_atomic(
            1,
            None,
            competing.clone(),
            competing_attempt.clone(),
            "claimed",
            required_events(&competing, &competing_attempt, "competing", "claimed"),
        )
        .await
        .expect_err("different writer at the committed revision must lose");
    assert!(
        stale_error.to_string().contains("conflict")
            || stale_error.to_string().contains("retry")
            || stale_error.to_string().contains("revision"),
        "CAS denial must identify the conflict boundary: {stale_error}"
    );

    let mut extra_conflict_events = claim_events.clone();
    extra_conflict_events.push(extra_event(
        &claimed,
        "unexpected-retry-event",
        json!({"kind": "different_retry_set"}),
    ));
    let event_set_error = fixture
        .store
        .commit_routing_execution_atomic(
            1,
            None,
            claimed.clone(),
            claimed_attempt.clone(),
            "claimed",
            extra_conflict_events,
        )
        .await
        .expect_err("retry with a widened event set must fail");
    assert!(
        event_set_error.to_string().contains("event")
            || event_set_error.to_string().contains("retry")
    );

    let mut foreign_claim = stage_claim(
        &fixture.execution_id,
        &claimed_attempt,
        "worker-a",
        "fence-a",
        lease_expiry,
    );
    foreign_claim.expected_run_id = "same-scope-foreign-run".into();
    let (cancelled, cancelled_attempt) = projection(
        &fixture.run,
        &fixture.selection,
        &fixture.execution_id,
        3,
        ModelLaneRoutingStageStateKind::Cancelled,
        None,
        None,
        None,
        ModelLaneRoutingExecutionStatus::Cancelled,
        Some("operator cancellation"),
    );
    let cancel_events = required_events(&cancelled, &cancelled_attempt, "cancel", "cancelled");
    fixture
        .store
        .commit_routing_execution_atomic(
            2,
            Some(&foreign_claim),
            cancelled.clone(),
            cancelled_attempt.clone(),
            "cancelled",
            cancel_events.clone(),
        )
        .await
        .expect_err("same-scope foreign claim receipt must not authorize cancellation");

    let stale_claim = stage_claim(
        &fixture.execution_id,
        &claimed_attempt,
        "worker-a",
        "wrong-fence",
        lease_expiry,
    );
    fixture
        .store
        .commit_routing_execution_atomic(
            2,
            Some(&stale_claim),
            cancelled.clone(),
            cancelled_attempt.clone(),
            "cancelled",
            cancel_events.clone(),
        )
        .await
        .expect_err("stale fencing token must not cancel the execution");
    assert_eq!(
        fixture
            .store
            .routing_execution_snapshot(&fixture.execution_id)
            .await
            .expect("read after denied stale fence"),
        Some(durable_claimed)
    );

    let live_claim = stage_claim(
        &fixture.execution_id,
        &claimed_attempt,
        "worker-a",
        "fence-a",
        lease_expiry,
    );
    let durable_cancelled = fixture
        .store
        .commit_routing_execution_atomic(
            2,
            Some(&live_claim),
            cancelled,
            cancelled_attempt,
            "cancelled",
            cancel_events,
        )
        .await
        .expect("matching lease and fence atomically cancel execution");
    assert_eq!(
        durable_cancelled.status,
        ModelLaneRoutingExecutionStatus::Cancelled
    );
    assert_eq!(
        durable_cancelled.cancel_reason.as_deref(),
        Some("operator cancellation")
    );

    fixture.reopen().await;
    
    assert_eq!(
        fixture
            .store
            .routing_execution_snapshot(&fixture.execution_id)
            .await
            .expect("recover cancellation after restart"),
        Some(durable_cancelled)
    );


    })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_scope_mismatches_and_incomplete_scopes_fail_closed_without_rows_or_events() {
    with_fixture("scope-denial", |fixture| Box::pin(async move {


    let (initial, attempt) = fixture.initial_projection();
    let events = required_events(&initial, &attempt, "initial", "pending");
    fixture
        .store
        .commit_routing_execution_atomic(
            0,
            None,
            initial.clone(),
            attempt.clone(),
            "pending",
            events.clone(),
        )
        .await
        .expect("seed exact-scope routing authority");
    let inspector = fixture.storage.test_inspector();
    let routing_rows = table_count(&inspector, "model_lane_routing_execution").await;
    let event_rows = table_count(&inspector, "kernel_event_ledger").await;

    let mut mismatches = Vec::new();
    let mut owner = fixture.scope.clone();
    owner.owner_account_id = OwnerAccountId::mint();
    mismatches.push(("owner_account_id", owner));
    let mut actor = fixture.scope.clone();
    actor.actor_principal_id = ActorPrincipalId::mint();
    mismatches.push(("actor_principal_id", actor));
    let mut session = fixture.scope.clone();
    session.authenticated_session = Some(AuthenticatedSessionRef::mint());
    mismatches.push(("authenticated_session_id", session));
    let mut access = fixture.scope.clone();
    access.access_space = Some(AccessSpaceRef::mint());
    mismatches.push(("access_space_id", access));
    let mut workspace = fixture.scope.clone();
    workspace.workspace = Some(WorkspaceScopeRef::new("workspace-other").expect("workspace"));
    mismatches.push(("workspace_id", workspace));

    for (dimension, scope) in mismatches {
        let denied = fixture.store_for(scope);
        assert_scope_denial(denied.routing_execution_snapshot(&fixture.execution_id).await
            .expect_err("one-field scope mismatch must not expose an execution"), dimension);
        assert_scope_denial(denied.routing_execution_diagnostics_for_run(&fixture.run.run_id).await
            .expect_err("one-field scope mismatch must not expose identifiers"), dimension);
        let denied_write = denied
            .commit_routing_execution_atomic(
                0,
                None,
                initial.clone(),
                attempt.clone(),
                "pending",
                events.clone(),
            )
            .await
            .expect_err("one-field scope mismatch unexpectedly mutated routing");
        assert_scope_denial(denied_write, dimension);
    }

    let incomplete = [
        ResourceScope::new(
            fixture.scope.owner_account_id,
            fixture.scope.actor_principal_id,
        )
        .with_access_space(fixture.scope.access_space.expect("access"))
        .with_workspace(fixture.scope.workspace.clone().expect("workspace")),
        ResourceScope::new(
            fixture.scope.owner_account_id,
            fixture.scope.actor_principal_id,
        )
        .with_session(fixture.scope.authenticated_session.expect("session"))
        .with_workspace(fixture.scope.workspace.clone().expect("workspace")),
        ResourceScope::new(
            fixture.scope.owner_account_id,
            fixture.scope.actor_principal_id,
        )
        .with_session(fixture.scope.authenticated_session.expect("session"))
        .with_access_space(fixture.scope.access_space.expect("access")),
    ];
    for scope in incomplete {
        let denied = fixture.incomplete_store_for(scope);
        let error = denied
            .routing_execution_snapshot(&fixture.execution_id)
            .await
            .expect_err("incomplete read scope must fail before storage access");
        assert!(error.to_string().contains("exact owner"));
        denied
            .commit_routing_execution_atomic(
                0,
                None,
                initial.clone(),
                attempt.clone(),
                "pending",
                events.clone(),
            )
            .await
            .expect_err("incomplete write scope must fail before storage access");
    }

    assert_eq!(
        table_count(&inspector, "model_lane_routing_execution").await,
        routing_rows
    );
    assert_eq!(
        table_count(&inspector, "kernel_event_ledger").await,
        event_rows
    );
    drop(inspector);


    })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projection_and_required_event_counterfactuals_fail_without_mutation() {
    with_fixture("event-counterfactuals", |fixture| Box::pin(async move {


    let (initial, attempt) = fixture.initial_projection();
    let valid_events = required_events(&initial, &attempt, "initial", "pending");
    let inspector = fixture.storage.test_inspector();
    let run_event_rows = table_count(&inspector, "kernel_event_ledger").await;

    let mut mismatched_payload = valid_events.clone();
    mismatched_payload[0].payload = json!({"valid_looking_hash_but": "different payload"});
    fixture
        .store
        .commit_routing_execution_atomic(
            0,
            None,
            initial.clone(),
            attempt.clone(),
            "pending",
            mismatched_payload,
        )
        .await
        .expect_err("payload bytes that do not match payload_hash must fail");
    assert_eq!(
        table_count(&inspector, "model_lane_routing_execution").await,
        0
    );
    assert_eq!(
        table_count(&inspector, "kernel_event_ledger").await,
        run_event_rows
    );

    let committed = fixture
        .store
        .commit_routing_execution_atomic(
            0,
            None,
            initial.clone(),
            attempt.clone(),
            "pending",
            valid_events.clone(),
        )
        .await
        .expect("valid initial commit remains available after rejected payload");
    let committed_event_rows = table_count(&inspector, "kernel_event_ledger").await;

    let mut changed_projection = initial.clone();
    changed_projection.owner_session = "changed-owner-session".into();
    changed_projection.initial_input_sha256 = Some(HASH_A.into());
    let changed_attempt = changed_projection
        .stages
        .get(STAGE_ID)
        .expect("changed retry stage")
        .clone();
    fixture
        .store
        .commit_routing_execution_atomic(
            0,
            None,
            changed_projection.clone(),
            changed_attempt.clone(),
            "pending",
            required_events(&changed_projection, &changed_attempt, "initial", "pending"),
        )
        .await
        .expect_err("initial retry cannot retarget owner session or input digest");

    let mut changed_envelope = valid_events;
    changed_envelope[0].source_component = "tampered-routing-source".into();
    fixture
        .store
        .commit_routing_execution_atomic(0, None, initial, attempt, "pending", changed_envelope)
        .await
        .expect_err("same idempotency and payload hash cannot hide a changed event envelope");
    assert_eq!(
        fixture
            .store
            .routing_execution_snapshot(&fixture.execution_id)
            .await
            .expect("read after counterfactual retries"),
        Some(committed)
    );
    assert_eq!(
        table_count(&inspector, "kernel_event_ledger").await,
        committed_event_rows
    );
    drop(inspector);


    })).await;
    with_fixture("false-event-pointer", |false_pointer| Box::pin(async move {

    let (mut initial, mut attempt) = false_pointer.initial_projection();
    initial.event_ledger_event_id = "fabricated-execution-event".into();
    initial.event_ledger_seq = 777;
    attempt.event_ledger_event_id = "fabricated-attempt-event".into();
    attempt.event_ledger_seq = 778;
    initial.stages.insert(STAGE_ID.into(), attempt.clone());
    let false_inspector = false_pointer.storage.test_inspector();
    let false_event_rows = table_count(&false_inspector, "kernel_event_ledger").await;
    false_pointer
        .store
        .commit_routing_execution_atomic(
            0,
            None,
            initial.clone(),
            attempt.clone(),
            "pending",
            required_events(&initial, &attempt, "false-pointer", "pending"),
        )
        .await
        .expect_err("positive but false projection EventLedger pointers must fail");
    assert_eq!(
        table_count(&false_inspector, "model_lane_routing_execution").await,
        0
    );
    assert_eq!(
        table_count(&false_inspector, "kernel_event_ledger").await,
        false_event_rows
    );
    drop(false_inspector);


    })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identical_logical_routing_ids_are_isolated_between_two_exact_scopes() {
    with_fixture("scope-a", |fixture| Box::pin(async move {


    let scope_b = fixture.native.additional_workspace("scope-b").await;
    let store_b = fixture.store_for(scope_b.clone());
    let (run_b, selection_b, role_b) = seed_selecting_authority(&store_b, fixture.run.inner.clone(), "scope-b").await;
    let secondary_result = std::panic::AssertUnwindSafe(async {
    let (execution_a, attempt_a) = fixture.initial_projection();
    let (execution_b, attempt_b) = projection(
        &run_b,
        &selection_b,
        &fixture.execution_id,
        1,
        ModelLaneRoutingStageStateKind::Scheduled,
        None,
        None,
        None,
        ModelLaneRoutingExecutionStatus::Running,
        None,
    );
    let stored_a = fixture
        .store
        .commit_routing_execution_atomic(
            0,
            None,
            execution_a.clone(),
            attempt_a.clone(),
            "pending",
            required_events(&execution_a, &attempt_a, "scope-a", "pending"),
        )
        .await
        .expect("commit logical routing identity in first exact scope");
    let stored_b = store_b
        .commit_routing_execution_atomic(
            0,
            None,
            execution_b.clone(),
            attempt_b.clone(),
            "pending",
            required_events(&execution_b, &attempt_b, "scope-b", "pending"),
        )
        .await
        .expect("commit same logical routing identity in second exact scope");

    assert_eq!(
        fixture
            .store
            .routing_execution_snapshot(&fixture.execution_id)
            .await
            .expect("read first exact scope"),
        Some(stored_a.clone())
    );
    assert_eq!(
        store_b
            .routing_execution_snapshot(&fixture.execution_id)
            .await
            .expect("read second exact scope"),
        Some(stored_b.clone())
    );
    assert_ne!(
        stored_a.event_ledger_event_id,
        stored_b.event_ledger_event_id
    );
    let inspector = fixture.storage.test_inspector();
    assert_eq!(
        table_count(&inspector, "model_lane_routing_execution").await,
        2
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_stage_attempt").await,
        2
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_outbox").await,
        2
    );
    drop(inspector);
    }).catch_unwind().await.err();
    let secondary_cleanup = retire_role_owner(&store_b, role_b).await;
    assert!(secondary_cleanup.is_ok(), "second scoped owner drain (UNKNOWN retained on failure): {secondary_cleanup:?}");
    drop(store_b);
    if let Some(primary) = secondary_result { std::panic::resume_unwind(primary); }


    })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preexisting_canonical_receipt_without_routing_projection_is_rejected_as_orphan() {
    with_fixture("orphan-receipt", |fixture| Box::pin(async move {


    let (initial, attempt) = fixture.initial_projection();
    let events = required_events(&initial, &attempt, "initial", "pending");
    seed_orphan_execution_receipt(fixture, &events[0]).await;
    let inspector = fixture.storage.test_inspector();
    let event_rows = table_count(&inspector, "kernel_event_ledger").await;

    let error = fixture
        .store
        .commit_routing_execution_atomic(0, None, initial, attempt, "pending", events)
        .await
        .expect_err("orphan canonical receipt must block initial routing creation");
    assert!(
        error.to_string().contains("complete projection")
            || error.to_string().contains("without its complete"),
        "orphan denial must identify incomplete projection authority: {error}"
    );
    assert_eq!(
        fixture
            .store
            .routing_execution_snapshot(&fixture.execution_id)
            .await
            .expect("read after orphan denial"),
        None
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_execution").await,
        0
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_stage_attempt").await,
        0
    );
    assert_eq!(
        table_count(&inspector, "model_lane_routing_outbox").await,
        0
    );
    assert_eq!(
        table_count(&inspector, "kernel_event_ledger").await,
        event_rows
    );
    drop(inspector);


    })).await;
}

type RoutingCommit = (ModelLaneRoutingExecutionState, ModelLaneRoutingStageState, Vec<NewKernelEvent>);

/// Signed-in routing on a selecting decision that `seed_selecting_decision` stored as root. It needs no
/// role producer and does NOT prove promotion authority: no role approved the decision. The path through
/// the genuine producer is `initial_creation_retry_extra_event_and_restart_share_one_event_authority`.
struct SeededRouting {
    isolated: IsolatedSurrealTestStore,
    authority: AuthenticatedModelLaneFixture,
    store: ModelLaneStore,
    run: ModelLaneRunRecord,
    selection: ModelLanePromotionDecisionRecord,
    execution_id: String,
}
impl SeededRouting {
    async fn create(label: &str) -> Self {
        let isolated = IsolatedSurrealTestStore::create().await.expect("isolated routing database");
        let authority = AuthenticatedModelLaneFixture::create(isolated.storage(), label, &[]).await
            .expect("canonical authenticated ModelLane fixture");
        let store = authority.store();
        let (run, selection) = seed_selected_run(&authority, label).await;
        Self { isolated, authority, store, run, selection, execution_id: format!("routing-{label}") }
    }
    fn projection(&self, revision: u64, kind: ModelLaneRoutingStageStateKind, lease: Option<(&str, &str, u64)>)
        -> (ModelLaneRoutingExecutionState, ModelLaneRoutingStageState) {
        projection(&self.run, &self.selection, &self.execution_id, revision, kind, lease.map(|lease| lease.0),
            lease.map(|lease| lease.1), lease.map(|lease| lease.2), ModelLaneRoutingExecutionStatus::Running, None)
    }
    /// Revision 1 with its three required events and, last, one extra event.
    fn initial(&self) -> RoutingCommit {
        let (next, attempt) = self.projection(1, ModelLaneRoutingStageStateKind::Scheduled, None);
        let mut events = required_events(&next, &attempt, "initial", "pending");
        events.push(extra_event(&next, "context-handoff-a", json!({"kind": "context_handoff"})));
        (next, attempt, events)
    }
    async fn commit(&self, expected_revision: u64, status: &str, (next, attempt, events): RoutingCommit)
        -> ModelLaneResult<ModelLaneRoutingExecutionState> {
        let action = if expected_revision == 0 { ResourceAction::Create } else { ResourceAction::Update };
        signed_in(&self.authority, action,
            self.store.commit_routing_execution_atomic(expected_revision, None, next, attempt, status, events)).await
    }
    async fn snapshot(&self) -> Option<ModelLaneRoutingExecutionState> {
        signed_in(&self.authority, ResourceAction::Read, self.store.routing_execution_snapshot(&self.execution_id)).await
            .expect("signed-in routing snapshot")
    }
    /// Runs `steps` through the routing test seam, in a routing transition of this execution.
    async fn write(&self, write: ModelLaneRoutingTestWrite, steps: &[ModelLaneRoutingTestStep]) -> ModelLaneResult<Vec<usize>> {
        signed_in(&self.authority, ResourceAction::Update,
            self.store.test_routing_write(&self.execution_id, &self.store, write, steps)).await
    }
    /// The claimed stage at `revision`, with receipts of its own `action`.
    fn claimed(&self, revision: u64, action: &str) -> RoutingCommit {
        claimed_commit(&self.run, &self.selection, &self.execution_id, revision, action)
    }
    /// The content, status, lease and receipt columns of every row in the three tables, for a comparison
    /// before and after. Left out are the other scope columns, `stage_id`, the ids that a listed key contains,
    /// and `created_at_unix_ms`.
    async fn stored(&self) -> Vec<Value> {
        let inspector = self.authority.storage.test_inspector();
        let mut stored = Vec::new();
        for (table, fields) in [
            ("model_lane_routing_execution", &["execution_id", "run_id", "revision", "context_hash", "record_json",
                "event_ledger_event_id", "event_ledger_seq", "workspace_id"][..]),
            ("model_lane_routing_stage_attempt", &["attempt_id", "attempt", "state", "lease_owner", "fencing_token",
                "lease_expires_at_unix_ms", "record_json", "event_ledger_event_id", "event_ledger_seq", "workspace_id"][..]),
            ("model_lane_routing_outbox", &["command_id", "attempt", "status", "lease_owner", "fencing_token",
                "lease_expires_at_unix_ms", "updated_at_unix_ms", "event_ledger_event_id", "event_ledger_seq", "workspace_id"][..]),
        ] {
            let table = inspector.table_selector(table).await.expect("select a routing table");
            let fields = fields.iter().map(|field| table.field(field).expect("cataloged field")).collect::<Vec<_>>();
            let rows = inspector.project(&table, &fields, RowFilter::All).await.expect("read a routing table as root");
            assert!(!rows.is_empty(), "{} holds rows to compare", table.name());
            stored.push(serde_json::to_value(rows).expect("comparable rows"));
        }
        stored
    }
    /// One execution row at `revision`, `attempts` attempt and outbox rows, and one receipt of each kind for
    /// every revision so far.
    async fn assert_revision(&self, revision: u64, attempts: u64) {
        self.assert_rows(&[("model_lane_routing_execution", 1), ("model_lane_routing_stage_attempt", attempts),
            ("model_lane_routing_outbox", attempts)]).await;
        let inspector = self.authority.storage.test_inspector();
        let executions = inspector.table_selector("model_lane_routing_execution").await.expect("select the executions");
        let rows = inspector.project(&executions, &[executions.field("revision").expect("cataloged field")], RowFilter::All)
            .await.expect("read the execution");
        assert_eq!(rows[0].values["revision"].as_u64(), Some(revision));
        let ledger = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
        for kind in ["model_lane_routing_execution", "model_lane_routing_stage_attempt", "model_lane_routing_outbox"] {
            let receipts = inspector.row_count(&ledger, RowFilter::FieldEquals {
                field: ledger.field("aggregate_type").expect("cataloged field"), value: kind.into(),
            }).await.expect("count the receipts");
            assert_eq!(receipts, revision, "{kind} receipts at revision {revision}");
        }
    }
    async fn assert_commit(&self, commit: &RoutingCommit, outbox_status: &str) {
        assert_commit(&self.authority.storage, commit, outbox_status).await;
    }
    async fn rows(&self, table: &str) -> u64 { table_count(&self.authority.storage.test_inspector(), table).await }
    async fn assert_rows(&self, counts: &[(&str, u64)]) {
        for (table, count) in counts { assert_eq!(self.rows(table).await, *count, "{table}"); }
    }
    async fn cleanup(self) {
        let Self { mut isolated, authority, store, .. } = self;
        drop(store);
        drop(authority);
        isolated.cleanup().await.expect("close and clean the isolated routing database");
    }
}

/// Reads as root that `commit` is the stored head of its execution: the revision, the state of the attempt, the
/// outbox status, the lease in both, and in all three rows the sequence of the newest receipt of their kind.
async fn assert_commit(storage: &SurrealStorage, (execution, attempt, _): &RoutingCommit, outbox_status: &str) {
    let inspector = &storage.test_inspector();
    let execution_id = execution.execution_id.as_str();
    let read = |table: &'static str, fields: &'static [&'static str], key: &'static str| async move {
        let table = inspector.table_selector(table).await.expect("select a table");
        let field = |name: &str| table.field(name).expect("cataloged field");
        let fields = fields.iter().map(|name| field(name)).collect::<Vec<_>>();
        inspector.project(&table, &fields, RowFilter::FieldEquals {
            field: field(key), value: ScalarValue::from(execution_id),
        }).await.expect("read as root").into_iter().map(|row| row.values).collect::<Vec<_>>()
    };
    let receipts = read("kernel_event_ledger", &["aggregate_type", "event_sequence"], "session_run_id").await;
    let newest = |kind: &str| receipts.iter().filter(|receipt| receipt["aggregate_type"] == kind)
        .filter_map(|receipt| receipt["event_sequence"].as_i64()).max();
    let revision = execution.revision;

    let executions = read("model_lane_routing_execution", &["revision", "event_ledger_seq"], "execution_id").await;
    assert_eq!(executions.len(), 1);
    assert_eq!(executions[0]["revision"].as_u64(), Some(revision));
    assert_eq!(executions[0]["event_ledger_seq"].as_i64(), newest("model_lane_routing_execution"), "revision {revision}");

    let state = serde_json::to_value(attempt.state).expect("stage state name");
    let attempts = read("model_lane_routing_stage_attempt", &["attempt", "state", "lease_owner", "fencing_token",
        "lease_expires_at_unix_ms", "event_ledger_seq"], "execution_id").await;
    let outbox = read("model_lane_routing_outbox", &["attempt", "status", "lease_owner", "fencing_token",
        "lease_expires_at_unix_ms", "event_ledger_seq"], "execution_id").await;
    for (kind, rows, column, value) in [
        ("model_lane_routing_stage_attempt", attempts, "state", state),
        ("model_lane_routing_outbox", outbox, "status", outbox_status.into()),
    ] {
        let row = rows.iter().find(|row| row["attempt"].as_u64() == Some(attempt.attempt.into())).expect("the row of the attempt");
        assert_eq!(row[column], value, "{kind} at revision {revision}");
        assert_eq!((row["lease_owner"].as_str(), row["fencing_token"].as_str(), row["lease_expires_at_unix_ms"].as_u64()),
            (attempt.lease_owner.as_deref(), attempt.fencing_token.as_deref(), attempt.lease_expires_at_unix_ms),
            "{kind} lease at revision {revision}");
        assert_eq!(row["event_ledger_seq"].as_i64(), newest(kind), "{kind} receipt at revision {revision}");
    }
}

async fn signed_in<T>(authority: &AuthenticatedModelLaneFixture, action: ResourceAction,
    operation: impl Future<Output = ModelLaneResult<T>>) -> ModelLaneResult<T> {
    let capability = if action == ResourceAction::Read { "fs.read" } else { "fs.write" };
    authority.operation(ResourceKind::Workspace, &authority.identity.workspace_id, action, capability).await?
        .run_with_configured_registry(authority.capabilities.clone(), operation).await
}

/// A run of the login, its inputs, and the selecting decision seeded for it.
async fn seed_selected_run(authority: &AuthenticatedModelLaneFixture, label: &str)
    -> (ModelLaneRunRecord, ModelLanePromotionDecisionRecord) {
    let store = authority.store();
    let (run, lane, proposal) = signed_in(authority, ResourceAction::Create,
        record_routing_inputs(&store, sample_run(label), label)).await.expect("persist the routing inputs signed in");
    let selection = authority.seed_selecting_decision(selecting_candidate(&run, &lane, &proposal, label)).await;
    (run, selection)
}

fn claimed_commit(run: &ModelLaneRunRecord, selection: &ModelLanePromotionDecisionRecord, execution_id: &str,
    revision: u64, action: &str) -> RoutingCommit {
    let (next, attempt) = projection(run, selection, execution_id, revision, ModelLaneRoutingStageStateKind::Claimed,
        Some("worker-a"), Some("fence-a"), Some(now_ms() + 600_000), ModelLaneRoutingExecutionStatus::Running, None);
    let events = required_events(&next, &attempt, action, "claimed");
    (next, attempt, events)
}

/// What a genuine writer binds for `commit`.
fn genuine((execution, attempt, events): RoutingCommit, outbox_status: &str) -> ModelLaneRoutingTestWrite {
    ModelLaneRoutingTestWrite {
        expected_revision: Some(execution.revision - 1),
        claimed_revision: execution.revision,
        execution,
        attempt,
        outbox_status: outbox_status.into(),
        events,
        context_hash: None,
    }
}

/// The steps of a genuine transition, and the rows they store.
const TRANSITION: [ModelLaneRoutingTestStep; 4] = [ModelLaneRoutingTestStep::Receipts,
    ModelLaneRoutingTestStep::Execution, ModelLaneRoutingTestStep::Attempt, ModelLaneRoutingTestStep::Outbox];
const TRANSITION_ROWS: [usize; 4] = [3, 1, 1, 1];

/// The live grant of the login for `action` on its workspace.
async fn workspace_decision(authority: &AuthenticatedModelLaneFixture, action: ResourceAction) -> AuthorizationDecision {
    authority.storage.authorize_protected_resource(AuthorizationRequest {
        session_token: authority.identity.session_token.clone(),
        channel_binding_hash: Some(authority.identity.channel_binding_hash.clone()),
        capability_id: if action == ResourceAction::Read { "fs.read" } else { "fs.write" }.into(),
        resource_kind: ResourceKind::Workspace,
        external_resource_id: authority.identity.workspace_id.clone(),
        action,
    }).await.expect("the login holds a live grant")
}

/// Grants the login `action` alone, on the resource and under the delegation of `owning`.
async fn grant_action(authority: &AuthenticatedModelLaneFixture, owning: &AuthorizationDecision, action: ResourceAction) -> String {
    let capability = if action == ResourceAction::Read { "fs.read" } else { "fs.write" };
    authority.storage.grant_resource(&authority.identity.account_id, &authority.identity.access_space_id, ResourceGrantSpec {
        principal_id: authority.identity.principal_id.clone(), resource_id: owning.resource_id.clone(),
        actions: vec![action], capability_ids: vec![capability.into()], expires_at: None,
        delegation_chain: owning.delegation_chain.clone(),
    }).await.expect("grant one action").grant_id
}

/// Seeded decision, see [`SeededRouting`]: this does not prove promotion authority.
#[tokio::test]
async fn signed_in_creation_on_a_seeded_decision_stores_every_routing_row() {
    let routing = SeededRouting::create("seeded-creation").await;
    let ledger = routing.rows("kernel_event_ledger").await;
    let initial = routing.initial();
    let committed = routing.commit(0, "pending", initial.clone()).await.expect("signed-in routing creation");
    assert_eq!(committed.revision, 1);
    let stored = [
        ("model_lane_routing_execution", 1),
        ("model_lane_routing_stage_attempt", 1),
        ("model_lane_routing_outbox", 1),
        ("model_lane_routing_extra_event_link", 1),
        ("kernel_event_ledger", ledger + 4),
    ];
    routing.assert_rows(&stored).await;
    let inspector = routing.authority.storage.test_inspector();
    for event_id in [&committed.event_ledger_event_id, &committed.stages[STAGE_ID].event_ledger_event_id] {
        assert!(field_value_exists(&inspector, "kernel_event_ledger", "event_id", event_id).await);
    }
    drop(inspector);
    assert_eq!(routing.snapshot().await.as_ref(), Some(&committed));

    assert_eq!(routing.commit(0, "pending", initial).await.expect("an identical retry changes nothing"), committed);
    routing.assert_rows(&stored).await;
    routing.cleanup().await;
}

/// Seeded decision, see [`SeededRouting`]: this does not prove promotion authority.
#[tokio::test]
async fn signed_in_claim_and_authority_request_commit_or_leave_nothing() {
    let label = "seeded-transition";
    let routing = SeededRouting::create(label).await;
    let initial = routing.initial();
    let first_extra = initial.2.last().expect("extra event").clone();
    routing.commit(0, "pending", initial).await.expect("signed-in routing creation");

    let expiry = now_ms() + 600_000;
    let lease = Some(("worker-a", "fence-a", expiry));
    let (next, attempt) = routing.projection(2, ModelLaneRoutingStageStateKind::Claimed, lease);
    let events = required_events(&next, &attempt, "claim", "claimed");
    let claimed = routing.commit(1, "claimed", (next, attempt.clone(), events)).await.expect("signed-in claim");
    assert_eq!((claimed.revision, claimed.stages[STAGE_ID].state), (2, ModelLaneRoutingStageStateKind::Claimed));

    let claim = stage_claim(&routing.execution_id, &attempt, "worker-a", "fence-a", expiry);
    let message = run_message(&routing.run, label, "authority-request");
    let (mut next, mut attempt) = routing.projection(3, ModelLaneRoutingStageStateKind::AwaitingAuthority, lease);
    attempt.authority_request_message_ref = Some(message.message_id.clone());
    next.stages.insert(STAGE_ID.into(), attempt.clone());
    let events = required_events(&next, &attempt, "authority", "claimed");
    let request = |events: Vec<NewKernelEvent>| signed_in(&routing.authority, ResourceAction::Update,
        routing.store.commit_routing_authority_request_atomic(2, &claim, next.clone(), attempt.clone(), "claimed",
            message.clone(), events));
    let ledger = routing.rows("kernel_event_ledger").await;
    let authority = routing.rows("model_lane_authority").await;

    // Reusing the extra event of revision 1 is refused after the three required receipts were created.
    let mut reused = events.clone();
    reused.push(first_extra);
    let refused = request(reused).await.expect_err("an already recorded extra event cannot join another revision");
    assert!(refused.to_string().contains("extra event exists without its complete projection"), "{refused}");
    routing.assert_rows(&[("kernel_event_ledger", ledger), ("model_lane_authority", authority)]).await;
    assert_eq!(routing.snapshot().await.as_ref(), Some(&claimed));

    let (waiting, stored) = request(events.clone()).await.expect("signed-in authority request");
    assert_eq!((waiting.revision, &stored.message_id), (3, &message.message_id));
    let after = [
        ("kernel_event_ledger", ledger + 4),
        ("model_lane_authority", authority + 1),
        ("model_lane_routing_extra_event_link", 1),
    ];
    routing.assert_rows(&after).await;
    let inspector = routing.authority.storage.test_inspector();
    for event_id in [&waiting.event_ledger_event_id, &stored.event_ledger_event_id] {
        assert!(field_value_exists(&inspector, "kernel_event_ledger", "event_id", event_id).await);
    }
    drop(inspector);
    assert_eq!(routing.snapshot().await.as_ref(), Some(&waiting));
    assert_eq!(request(events).await.expect("an identical retry changes nothing"), (waiting, stored));
    routing.assert_rows(&after).await;
    routing.cleanup().await;
}

/// The product statement stores no execution row when the permission of the table refuses it.
const NO_EXECUTION_ROW: &str = "atomic routing commit returned no row for the execution";

/// The login writes the record of a new execution itself. Red when one is stored that has already ended, or whose graph
/// or authority is not that of its selecting decision.
#[tokio::test]
async fn a_new_routing_execution_is_that_of_its_selecting_decision() {
    let routing = SeededRouting::create("forged-creation").await;
    let (initial, stage, _) = routing.initial();
    let mut ended_stage = stage.clone();
    ended_stage.state = ModelLaneRoutingStageStateKind::Succeeded;
    let mut stage_ended = initial.clone();
    stage_ended.stages.insert(STAGE_ID.into(), ended_stage.clone());
    let mut execution_ended = initial.clone();
    execution_ended.status = ModelLaneRoutingExecutionStatus::Succeeded;
    let mut graph = initial.clone();
    graph.canonical_graph["stages"][1]["target"] = "local_model".into();
    graph.canonical_graph_sha256 = canonical_sha256(&graph.canonical_graph);
    let mut authority = initial;
    authority.authority.operator_authority_ref = Some("operator://another".into());
    for (name, forged, stage, outbox) in [
        ("a stage that has succeeded", stage_ended, ended_stage, "acked"),
        ("an execution that has succeeded", execution_ended, stage.clone(), "pending"),
        ("another graph", graph, stage.clone(), "pending"),
        ("another authority", authority, stage, "pending"),
    ] {
        let events = required_events(&forged, &stage, "forged", outbox);
        let refused = routing.commit(0, outbox, (forged, stage, events)).await.expect_err(name);
        assert!(refused.to_string().contains(NO_EXECUTION_ROW), "{name}: {refused}");
    }
    routing.assert_rows(&[("model_lane_routing_execution", 0), ("model_lane_routing_stage_attempt", 0),
        ("model_lane_routing_outbox", 0)]).await;
    routing.commit(0, "pending", routing.initial()).await.expect("the execution of the decision");
    routing.cleanup().await;
}

/// The update permission takes its row for the stored one when it equals `SELECT * FROM ONLY $row.id`. An
/// update that changes nothing passes on that equality alone, because its receipt is not newer than the
/// stored one. The receipts prove the scope and the fence. The two statements that keep the stored receipt
/// store their row here with the stored values, so that their refusals below are not a broken statement.
#[tokio::test]
async fn an_update_permission_sees_the_stored_row_in_all_three_routing_tables() {
    use ModelLaneRoutingTestStep::{ExecutionContextHash, OutboxLease, Receipts, SameAttempt, SameExecution, SameOutbox};
    let routing = SeededRouting::create("same-row").await;
    let mut head = routing.initial();
    routing.commit(0, "pending", head.clone()).await.expect("signed-in routing creation");
    head.2.truncate(3);
    let before = routing.stored().await;
    // The execution is compared while the next revision is bound, its children while their own is.
    assert_eq!(routing.write(genuine(routing.claimed(2, "same-row"), "claimed"),
        &[Receipts, SameExecution, ExecutionContextHash]).await.expect("a valid transition"), [3, 1, 1],
        "model_lane_routing_execution");
    let rows = routing.write(genuine(head, "pending"), &[SameAttempt, SameOutbox]).await.expect("a valid transition");
    assert_eq!(rows[0], 1, "model_lane_routing_stage_attempt");
    assert_eq!(rows[1], 1, "model_lane_routing_outbox");
    assert_eq!(routing.stored().await, before);

    // With a lease to write: the initial one is empty.
    let claimed = routing.claimed(2, "claim");
    assert_eq!(routing.write(genuine(claimed.clone(), "claimed"), &TRANSITION).await.expect("a genuine transition"),
        TRANSITION_ROWS);
    let before = routing.stored().await;
    assert_eq!(routing.write(genuine(claimed, "claimed"), &[OutboxLease]).await.expect("a valid transition"), [1]);
    assert_eq!(routing.stored().await, before);
    routing.cleanup().await;
}

/// The output of a stage is covered by `stage_launch::an_execution_launches_and_completes_its_local_stage`.
#[tokio::test]
async fn every_signed_in_routing_transition_stores_one_revision_with_three_receipts() {
    use ModelLaneRoutingStageStateKind as State;
    let label = "every-transition";
    let routing = SeededRouting::create(label).await;
    let initial = routing.initial();
    routing.commit(0, "pending", initial.clone()).await.expect("create");
    routing.assert_revision(1, 1).await;
    routing.assert_commit(&initial, "pending").await;

    let expiry = now_ms() + 600_000;
    let lease = Some(("worker-a", "fence-a", expiry));
    let renewed = Some(("worker-a", "fence-a", expiry + 30_000));
    let transition = |revision: u64, state: State, lease: Option<(&str, &str, u64)>, number: u32, action: &str, outbox: &str|
        -> RoutingCommit {
        let (mut next, mut attempt) = routing.projection(revision, state, lease);
        attempt.attempt = number;
        next.stages.insert(STAGE_ID.into(), attempt.clone());
        let events = required_events(&next, &attempt, action, outbox);
        (next, attempt, events)
    };
    let claimed = transition(2, State::Claimed, lease, 1, "claim", "claimed");
    let claim = stage_claim(&routing.execution_id, &claimed.1, "worker-a", "fence-a", expiry);
    routing.commit(1, "claimed", claimed.clone()).await.expect("claim");
    routing.assert_revision(2, 1).await;
    routing.assert_commit(&claimed, "claimed").await;

    for (revision, lease, action) in [(3, lease, "transition"), (4, renewed, "heartbeat")] {
        let commit = transition(revision, State::InFlight, lease, 1, action, "claimed");
        let (next, attempt, events) = commit.clone();
        signed_in(&routing.authority, ResourceAction::Update, routing.store.commit_routing_execution_atomic(
            revision - 1, Some(&claim), next, attempt, "claimed", events)).await
            .unwrap_or_else(|error| panic!("{action}: {error}"));
        routing.assert_revision(revision, 1).await;
        routing.assert_commit(&commit, "claimed").await;
    }

    let message = run_message(&routing.run, label, "authority-request");
    let (mut next, mut attempt, _) = transition(5, State::AwaitingAuthority, renewed, 1, "authority", "claimed");
    attempt.authority_request_message_ref = Some(message.message_id.clone());
    next.stages.insert(STAGE_ID.into(), attempt.clone());
    let events = required_events(&next, &attempt, "authority", "claimed");
    let waiting = (next.clone(), attempt.clone(), events.clone());
    signed_in(&routing.authority, ResourceAction::Update, routing.store.commit_routing_authority_request_atomic(
        4, &claim, next, attempt, "claimed", message, events)).await.expect("authority request");
    routing.assert_revision(5, 1).await;
    routing.assert_commit(&waiting, "claimed").await;

    let compensated = transition(6, State::Compensated, None, 1, "compensate", "compensated");
    routing.commit(5, "compensated", compensated.clone()).await.expect("compensate the first attempt");
    routing.assert_revision(6, 1).await;
    routing.assert_commit(&compensated, "compensated").await;
    let scheduled = transition(7, State::Scheduled, None, 2, "recover", "pending");
    routing.commit(6, "pending", scheduled.clone()).await.expect("schedule a new attempt");
    routing.assert_revision(7, 2).await;
    routing.assert_commit(&scheduled, "pending").await;

    let (mut next, attempt, _) = transition(8, State::Cancelled, None, 2, "cancel", "cancelled");
    next.status = ModelLaneRoutingExecutionStatus::Cancelled;
    next.cancel_reason = Some("operator stop".into());
    let events = required_events(&next, &attempt, "cancel", "cancelled");
    let cancelled = (next, attempt, events);
    routing.commit(7, "cancelled", cancelled.clone()).await.expect("cancel");
    routing.assert_revision(8, 2).await;
    routing.assert_commit(&cancelled, "cancelled").await;
    routing.cleanup().await;
}

/// One write that breaks a rule of the routing tables, inside a valid transition of the execution.
struct RoutingAttack {
    name: &'static str,
    write: ModelLaneRoutingTestWrite,
    /// Each step with the rows it stores. Receipts of the transition are always admitted.
    steps: &'static [(ModelLaneRoutingTestStep, usize)],
    /// Stores the receipts in a transaction of their own before `steps`. They are still newer than the
    /// receipt of the stored row.
    receipts_first: bool,
}

/// The writes that must change nothing. `head` is the stored commit, `initial` that of revision 1 and `earlier`
/// one between them.
fn routing_attacks(routing: &SeededRouting, initial: &RoutingCommit, earlier: &RoutingCommit, head: &RoutingCommit)
    -> Vec<RoutingAttack> {
    use ModelLaneRoutingTestStep::{Attempt, Execution, ExecutionContextHash, Outbox, OutboxLease, Receipts};
    const REFUSED_EXECUTION: &[(ModelLaneRoutingTestStep, usize)] = &[(Receipts, 3), (Execution, 0)];
    let revision = head.0.revision;
    let next = |action: &str| genuine(routing.claimed(revision + 1, action), "claimed");
    // `commit` after the stored revision, bound with the revision of its own record.
    let as_itself = |commit: RoutingCommit| ModelLaneRoutingTestWrite {
        expected_revision: Some(revision), ..genuine(commit, "claimed") };
    // `commit`, bound as the revision after the stored one.
    let as_next = |commit: RoutingCommit, status: &str| ModelLaneRoutingTestWrite {
        expected_revision: Some(revision), claimed_revision: revision + 1, ..genuine(commit, status) };
    let steal = |mut write: ModelLaneRoutingTestWrite| {
        write.attempt.lease_owner = Some("thief".into());
        write.attempt.fencing_token = Some("stolen-fence".into());
        write.attempt.lease_expires_at_unix_ms = Some(now_ms() + 900_000);
        write
    };
    let same_revision = |action: &str| {
        let (mut next, mut attempt, _) = routing.claimed(revision, action);
        attempt.detail = Some("changed at the same revision".into());
        next.stages.insert(STAGE_ID.into(), attempt.clone());
        let events = required_events(&next, &attempt, action, "claimed");
        (next, attempt, events)
    };
    let mut beside = head.1.clone();
    beside.detail = Some("rewritten beside its execution".into());
    let beside_events = required_events(&head.0, &beside, "attempt-beside", "claimed");
    let replayed_events = vec![head.2[0].clone(), head.2[1].clone(), earlier.2[2].clone()];

    let new = |name, write, steps| RoutingAttack { name, write, steps, receipts_first: false };
    let receipts_first = |name, write, steps| RoutingAttack { name, write, steps, receipts_first: true };
    vec![
        new("outbox lease at the stored revision, without a new receipt",
            steal(genuine(head.clone(), "claimed")), &[(OutboxLease, 0)]),
        new("outbox lease while the next revision is bound", steal(next("outbox-lease")), &[(OutboxLease, 0)]),
        new("context hash of the execution alone",
            ModelLaneRoutingTestWrite { context_hash: Some(HASH_A.into()), ..next("context-hash") }, &[(ExecutionContextHash, 0)]),
        new("another context hash with the next revision",
            ModelLaneRoutingTestWrite { context_hash: Some(HASH_A.into()), ..next("context-hash-next") }, REFUSED_EXECUTION),
        new("attempt before its execution", next("attempt-first"), &[(Receipts, 3), (Attempt, 0)]),
        new("outbox before its execution", next("outbox-first"), &[(Receipts, 3), (Outbox, 0)]),
        new("back to the receipt and content of revision 1", as_next(initial.clone(), "pending"), &[(Execution, 0)]),
        new("lowered revision under a new receipt", as_next(routing.claimed(1, "lowered"), "claimed"), REFUSED_EXECUTION),
        receipts_first("lowered revision under receipts of an earlier transaction", as_next(routing.claimed(1, "old-lowered"), "claimed"), &[(Execution, 0)]),
        new("skipped revision under a new receipt",
            as_next(routing.claimed(revision + 3, "skipped"), "claimed"), REFUSED_EXECUTION),
        receipts_first("skipped revision under receipts of an earlier transaction",
            as_next(routing.claimed(revision + 3, "old-skipped"), "claimed"), &[(Execution, 0)]),
        new("skipped revision, bound as itself",
            as_itself(routing.claimed(revision + 3, "skipped-itself")), REFUSED_EXECUTION),
        new("revision 1, bound as itself", as_itself(routing.claimed(1, "lowered-itself")), REFUSED_EXECUTION),
        new("changed record at the stored revision", genuine(same_revision("same-revision"), "claimed"), REFUSED_EXECUTION),
        new("changed record at the stored revision, bound as the next one",
            as_next(same_revision("same-revision-next"), "claimed"), REFUSED_EXECUTION),
        new("stale expected revision",
            ModelLaneRoutingTestWrite { expected_revision: Some(revision - 1), ..next("expected-stale") }, REFUSED_EXECUTION),
        new("unset expected revision",
            ModelLaneRoutingTestWrite { expected_revision: None, ..next("expected-unset") }, REFUSED_EXECUTION),
        new("expected revision one too high",
            ModelLaneRoutingTestWrite { expected_revision: Some(revision + 1), ..next("expected-high") }, REFUSED_EXECUTION),
        new("expected and next revision one too high",
            genuine(routing.claimed(revision + 2, "both-high"), "claimed"), REFUSED_EXECUTION),
        new("attempt under a new receipt while the execution stands still",
            genuine((head.0.clone(), beside, beside_events), "claimed"), &[(Receipts, 3), (Attempt, 0)]),
        // The status, the lease and the grant are those of the stored row: only the receipt number is lower.
        new("replayed outbox receipt of an earlier transition while the execution stands still",
            genuine((head.0.clone(), head.1.clone(), replayed_events), "claimed"), &[(Outbox, 0)]),
    ]
}

/// The refusals are the permission's own: no production check runs before these statements. After each one
/// the next revision passes through the same seam.
#[tokio::test]
async fn a_routing_update_outside_its_own_revision_changes_no_row() {
    let routing = SeededRouting::create("attacks").await;
    let mut initial = routing.initial();
    routing.commit(0, "pending", initial.clone()).await.expect("signed-in routing creation");
    initial.2.truncate(3);
    let earlier = routing.claimed(2, "control");
    let mut head = routing.claimed(3, "control");
    for commit in [&earlier, &head] {
        assert_eq!(routing.write(genuine(commit.clone(), "claimed"), &TRANSITION).await.expect("a genuine transition"),
            TRANSITION_ROWS);
    }
    for index in 0..routing_attacks(&routing, &initial, &earlier, &head).len() {
        // Bound to the head that the last control stored.
        let RoutingAttack { name, write, steps, receipts_first } =
            routing_attacks(&routing, &initial, &earlier, &head).swap_remove(index);
        let before = routing.stored().await;
        if receipts_first {
            assert_eq!(routing.write(write.clone(), &[ModelLaneRoutingTestStep::Receipts]).await
                .expect("a valid transition"), [3], "{name}");
        }
        let (steps, stored): (Vec<_>, Vec<_>) = steps.iter().copied().unzip();
        let rows = routing.write(write, &steps).await.unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(rows, stored, "{name}");
        assert_eq!(routing.stored().await, before, "{name}");

        let next = routing.claimed(head.0.revision + 1, "control");
        assert_eq!(routing.write(genuine(next.clone(), "claimed"), &TRANSITION).await.expect("a genuine transition"),
            TRANSITION_ROWS, "after: {name}");
        assert_eq!(routing.snapshot().await.expect("the execution").revision, next.0.revision, "after: {name}");
        head = next;
    }
    routing.cleanup().await;
}

/// The execution of another run of the same login, and one of another account in its own workspace.
#[tokio::test]
async fn a_routing_transition_reaches_no_foreign_execution_or_workspace() {
    use ModelLaneRoutingTestStep::{ExecutionContextHash, OutboxLease, Receipts, SameAttempt, SameExecution, SameOutbox};
    let routing = SeededRouting::create("own-execution").await;
    routing.commit(0, "pending", routing.initial()).await.expect("signed-in routing creation");
    let other = AuthenticatedModelLaneFixture::create(routing.isolated.storage(), "other-workspace", &[]).await
        .expect("a second login with its own workspace");
    for (name, owner) in [("foreign-execution", &routing.authority), ("foreign-workspace", &other)] {
        let (run, selection) = seed_selected_run(owner, name).await;
        let (store, execution_id) = (owner.store(), format!("routing-{name}"));
        let (next, attempt) = projection(&run, &selection, &execution_id, 1, ModelLaneRoutingStageStateKind::Scheduled,
            None, None, None, ModelLaneRoutingExecutionStatus::Running, None);
        let events = required_events(&next, &attempt, "initial", "pending");
        signed_in(owner, ResourceAction::Create, store.commit_routing_execution_atomic(0, None, next, attempt, "pending", events))
            .await.unwrap_or_else(|error| panic!("create the {name}: {error}"));

        let before = routing.stored().await;
        let ledger = routing.rows("kernel_event_ledger").await;
        let mut write = genuine(claimed_commit(&run, &selection, &execution_id, 2, "foreign"), "claimed");
        write.context_hash = Some(HASH_A.into());
        let rows = signed_in(&routing.authority, ResourceAction::Update, routing.store.test_routing_write(
            &routing.execution_id, &store, write,
            &[Receipts, ExecutionContextHash, OutboxLease, SameExecution, SameAttempt, SameOutbox])).await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(rows, [0; 6], "{name}");
        assert_eq!(routing.stored().await, before, "{name}");
        routing.assert_rows(&[("kernel_event_ledger", ledger)]).await;

        let commit = claimed_commit(&run, &selection, &execution_id, 2, "owner");
        let rows = signed_in(owner, ResourceAction::Update,
            store.test_routing_write(&execution_id, &store, genuine(commit.clone(), "claimed"), &TRANSITION)).await
            .unwrap_or_else(|error| panic!("the owner of the {name}: {error}"));
        assert_eq!(rows, TRANSITION_ROWS, "the owner of the {name}");
        assert_commit(&owner.storage, &commit, "claimed").await;
    }
    drop(other);
    routing.cleanup().await;
}

/// Without a live Update grant no routing transition opens, whatever else the login holds. These refusals come
/// from the authorization in Rust, before any statement runs, and not from the permissions of the tables. For
/// those see `a_routing_update_needs_receipts_of_its_own_grant`.
#[tokio::test]
async fn a_routing_write_needs_a_live_update_grant() {
    for (label, action) in [("create-only", ResourceAction::Create), ("read-only", ResourceAction::Read)] {
        let routing = SeededRouting::create(label).await;
        routing.commit(0, "pending", routing.initial()).await.expect("signed-in routing creation");
        // The one grant of the workspace creator covers every action.
        let creator = workspace_decision(&routing.authority, ResourceAction::Create).await;
        grant_action(&routing.authority, &creator, action).await;
        routing.authority.storage.revoke_grant(&creator.grant_id).await.expect("withdraw the creator's grant");
        let before = routing.stored().await;

        let write = genuine(routing.claimed(2, "no-update"), "claimed");
        let refused = routing.write(write.clone(), &TRANSITION).await.expect_err("the login holds no Update");
        assert!(matches!(&refused, ModelLaneError::AuthorityDenied(reason) if reason == "authorization denied"), "{refused}");
        let refused = signed_in(&routing.authority, action, routing.store.test_routing_write(
            &routing.execution_id, &routing.store, write, &TRANSITION)).await
            .expect_err("the grant that is left opens no transition");
        assert!(matches!(&refused, ModelLaneError::InvalidInput(reason) if reason == "routing original operation differs"),
            "{refused}");
        assert_eq!(routing.stored().await, before);

        let update = grant_action(&routing.authority, &creator, ResourceAction::Update).await;
        let control = routing.claimed(2, "control");
        assert_eq!(routing.write(genuine(control.clone(), "claimed"), &TRANSITION).await
            .expect("the same write with an Update"), TRANSITION_ROWS);
        routing.assert_commit(&control, "claimed").await;

        // Revoked after the operation was authorized and before its transition opens.
        let before = routing.stored().await;
        let write = genuine(routing.claimed(3, "revoked"), "claimed");
        let storage = routing.authority.storage.clone();
        let refused = signed_in(&routing.authority, ResourceAction::Update, async {
            // On its own task, which does not inherit the authority of the operation.
            tokio::spawn(async move { storage.revoke_grant(&update).await }).await
                .expect("the revocation task").expect("revoke the Update");
            routing.store.test_routing_write(&routing.execution_id, &routing.store, write, &TRANSITION).await
        }).await.expect_err("the Update is revoked");
        assert!(matches!(&refused, ModelLaneError::AuthorityDenied(reason) if reason == "resource authority denied"), "{refused}");
        assert_eq!(routing.stored().await, before);
        grant_action(&routing.authority, &creator, ResourceAction::Update).await;
        let control = routing.claimed(3, "control");
        assert_eq!(routing.write(genuine(control.clone(), "claimed"), &TRANSITION).await
            .expect("the same write with a new Update"), TRANSITION_ROWS);
        routing.assert_commit(&control, "claimed").await;
        routing.cleanup().await;
    }
}

/// The permission checks the bound receipt in full. A receipt names the grant that stored it, so one that an
/// earlier, revoked Update stored admits nothing under the next Update of the same login.
#[tokio::test]
async fn a_routing_update_needs_receipts_of_its_own_grant() {
    use ModelLaneRoutingTestStep::{Attempt, Execution, Outbox, Receipts};
    let routing = SeededRouting::create("receipt-grant").await;
    routing.commit(0, "pending", routing.initial()).await.expect("signed-in routing creation");
    let creator = workspace_decision(&routing.authority, ResourceAction::Create).await;
    grant_action(&routing.authority, &creator, ResourceAction::Read).await;
    let first = grant_action(&routing.authority, &creator, ResourceAction::Update).await;
    routing.authority.storage.revoke_grant(&creator.grant_id).await.expect("withdraw the creator's grant");

    // Receipts of an earlier transaction serve while their grant is the current one.
    let control = routing.claimed(2, "control");
    let write = genuine(control.clone(), "claimed");
    assert_eq!(routing.write(write.clone(), &[Receipts]).await.expect("store the receipts"), [3]);
    assert_eq!(routing.write(write, &[Execution, Attempt, Outbox]).await.expect("the same grant"), [1, 1, 1]);
    routing.assert_commit(&control, "claimed").await;

    let write = genuine(routing.claimed(3, "revoked-grant"), "claimed");
    assert_eq!(routing.write(write.clone(), &[Receipts]).await.expect("store the receipts"), [3]);
    let before = routing.stored().await;
    routing.authority.storage.revoke_grant(&first).await.expect("revoke the Update");
    grant_action(&routing.authority, &creator, ResourceAction::Update).await;
    assert_eq!(routing.write(write, &[Execution]).await.expect("a valid transition"), [0]);
    assert_eq!(routing.stored().await, before);

    let control = routing.claimed(3, "control");
    assert_eq!(routing.write(genuine(control.clone(), "claimed"), &TRANSITION).await
        .expect("the same write with receipts of the new Update"), TRANSITION_ROWS);
    routing.assert_commit(&control, "claimed").await;
    routing.cleanup().await;
}

fn sample_run(label: &str) -> NewModelLaneRun {
    let suffix = Uuid::now_v7().simple().to_string();
    let run_id = format!("run-routing-{label}-{suffix}");
    let coordinator_session_id = format!("coordinator-{suffix}");
    let owner_session = format!("owner-session-{suffix}");
    NewModelLaneRun {
        engine_profile: None,
        run_id: run_id.clone(),
        trace_id: format!("trace-{suffix}"),
        run_span_id: format!("run-span-{suffix}"),
        coordinator_session_id: coordinator_session_id.clone(),
        routing_policy: ModelLaneRoutingPolicy::LocalFirst.as_str().into(),
        context_bundle_id: format!("context-bundle-{suffix}"),
        lane_ids: vec![format!("lane-{suffix}")],
        event_ledger_stream_id: format!("stream-{suffix}"),
        artifact_namespace: format!("artifact-routing-{suffix}"),
        projection_plan_ref: None,
        consent_receipt_ref: None,
        work_packet_id: Some(WP_ID.into()),
        micro_task_id: Some(MT_ID.into()),
        task_board_id: Some(BOARD_ID.into()),
        owner_session: owner_session.clone(),
        idempotency_key: format!("run-routing-idem-{suffix}"),
        replay_order_key: format!("routing-replay-{suffix}"),
        replay_after_event_ledger_seq: None,
        recovery_state: ModelLaneRecoveryState::Restartable,
        failstate_code: None,
        reason_ref: None,
        recovery_hint_ref: Some("recovery://routing/restart".into()),
        locus_binding: Some(ModelLaneLocusBinding {
            work_packet_id: WP_ID.into(),
            micro_task_id: MT_ID.into(),
            task_board_id: Some(BOARD_ID.into()),
            coordinator_session_id,
            session_id: format!("session-{suffix}"),
            model_session_id: format!("model-session-{suffix}"),
            owner_session,
            locus_binding_ref: format!("locus://routing/{suffix}"),
        }),
        memory_pack_ref: format!("memory-pack://routing/{suffix}"),
        memory_pack_hash: HASH_A.into(),
        determinism_mode: "strict".into(),
        budget_summary_ref: format!("budget://routing/{suffix}"),
        selected_model_id: Some("local-routing-model".into()),
        candidate_model_ids: vec!["local-routing-model".into()],
        procedural_review_status: "approved".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn projection(
    run: &ModelLaneRunRecord,
    selection: &ModelLanePromotionDecisionRecord,
    execution_id: &str,
    revision: u64,
    stage_kind: ModelLaneRoutingStageStateKind,
    lease_owner: Option<&str>,
    fencing_token: Option<&str>,
    lease_expires_at_unix_ms: Option<u64>,
    status: ModelLaneRoutingExecutionStatus,
    cancel_reason: Option<&str>,
) -> (ModelLaneRoutingExecutionState, ModelLaneRoutingStageState) {
    let canonical_graph = serde_json::to_value(ModelLaneRoutingGraph::for_policy(selection.routing_policy)).expect("canonical policy graph");
    let canonical_launch_plan = selection.routing_launch_plan.clone();
    let canonical_graph_sha256 = canonical_sha256(&canonical_graph);
    let canonical_launch_plan_sha256 = canonical_sha256(
        &serde_json::to_value(&canonical_launch_plan).expect("serialize canonical launch plan"),
    );
    let attempt = ModelLaneRoutingStageState {
        stage_id: STAGE_ID.into(),
        state: stage_kind,
        attempt: 1,
        dispatch_target: ModelLaneRoutingDispatchTarget::LocalModel,
        expected_run_id: run.run_id.clone(),
        expected_lane_id: run.lane_ids[0].clone(),
        expected_model_id: "local-routing-model".into(),
        expected_provider: Some(handshake_core::model_runtime::ProviderKind::Local),
        instance_id: None,
        lane_id: Some(run.lane_ids[0].clone()),
        input_refs: selection.selected_input_refs.clone(),
        output_ref: None,
        output_message_ref: None,
        authority_request_message_ref: None,
        output_sha256: None,
        output_payload: None,
        authority_ref: None,
        lease_owner: lease_owner.map(str::to_owned),
        fencing_token: fencing_token.map(str::to_owned),
        lease_expires_at_unix_ms,
        detail: Some(format!("routing revision {revision}")),
        event_ledger_event_id: String::new(),
        event_ledger_seq: 0,
        updated_at_unix_ms: now_ms(),
    };
    let stages = BTreeMap::from([(STAGE_ID.to_owned(), attempt.clone())]);
    (
        ModelLaneRoutingExecutionState {
            schema_id: "hsk.model_lane_routing_execution@5".into(),
            execution_id: execution_id.into(),
            run_id: run.run_id.clone(),
            selecting_decision_id: selection.decision_id.clone(),
            selecting_decision_event_id: selection.event_ledger_event_id.clone(),
            selecting_decision_event_seq: selection.event_ledger_seq,
            trace_id: run.trace_id.clone(),
            run_span_id: run.run_span_id.clone(),
            coordinator_session_id: run.coordinator_session_id.clone(),
            locus_ref: run
                .locus_binding
                .as_ref()
                .expect("run locus")
                .locus_binding_ref
                .clone(),
            work_packet_id: WP_ID.into(),
            micro_task_id: Some(MT_ID.into()),
            task_board_id: BOARD_ID.into(),
            owner_session: run.owner_session.clone(),
            canonical_graph,
            canonical_graph_sha256,
            canonical_launch_plan,
            canonical_launch_plan_sha256,
            authority: ModelLaneRoutingAuthority {
                cloud_consent_receipt_ref: selection.diagnostic_payload["cloud_consent_receipt_ref"].as_str().map(str::to_owned),
                validator_authority_ref: selection.validator_authority_ref.clone(),
                operator_authority_ref: selection.operator_authority_ref.clone(),
            },
            initial_input_ref: selection.selected_input_refs.first().cloned(),
            initial_input_sha256: Some(HASH_B.into()),
            status,
            failure_reason: None,
            cancel_reason: cancel_reason.map(str::to_owned),
            revision,
            stages,
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
        },
        attempt,
    )
}

fn required_events(
    execution: &ModelLaneRoutingExecutionState,
    attempt: &ModelLaneRoutingStageState,
    action: &str,
    outbox_status: &str,
) -> Vec<NewKernelEvent> {
    let event_type = match attempt.state {
        ModelLaneRoutingStageStateKind::Succeeded | ModelLaneRoutingStageStateKind::Joined => {
            KernelEventType::ModelResponseRecorded
        }
        ModelLaneRoutingStageStateKind::Failed
        | ModelLaneRoutingStageStateKind::Cancelled
        | ModelLaneRoutingStageStateKind::Compensated => KernelEventType::SessionFailed,
        _ => KernelEventType::ModelAdapterInvoked,
    };
    let attempt_id = format!(
        "{}:{}:{}",
        execution.execution_id, attempt.stage_id, attempt.attempt
    );
    let command_id = format!(
        "routing-command:{}:{}:{}",
        execution.execution_id, attempt.stage_id, attempt.attempt
    );
    vec![
        routing_event(
            execution,
            "model_lane_routing_execution",
            &execution.execution_id,
            format!(
                "routing:{action}:execution:{}:{}",
                execution.execution_id, execution.revision
            ),
            json!({"schema_id": execution.schema_id, "record": execution}),
            event_type.clone(),
        ),
        routing_event(
            execution,
            "model_lane_routing_stage_attempt",
            &attempt_id,
            format!(
                "routing:{action}:attempt:{attempt_id}:{}",
                execution.revision
            ),
            json!({"schema_id": "hsk.model_lane_routing_stage_attempt@4", "record": attempt}),
            event_type.clone(),
        ),
        routing_event(
            execution,
            "model_lane_routing_outbox",
            &command_id,
            format!(
                "routing:{action}:outbox:{command_id}:{}",
                execution.revision
            ),
            json!({"schema_id": "hsk.model_lane_routing_outbox@4", "status": outbox_status}),
            event_type,
        ),
    ]
}

fn extra_event(
    execution: &ModelLaneRoutingExecutionState,
    tag: &str,
    payload: Value,
) -> NewKernelEvent {
    routing_event(
        execution,
        "model_lane_context_handoff",
        &format!("{}:{tag}", execution.execution_id),
        format!(
            "routing:extra:{}:{}:{tag}",
            execution.execution_id, execution.revision
        ),
        payload,
        KernelEventType::ModelAdapterInvoked,
    )
}

fn routing_event(
    execution: &ModelLaneRoutingExecutionState,
    aggregate_type: &str,
    aggregate_id: &str,
    idempotency_key: String,
    payload: Value,
    event_type: KernelEventType,
) -> NewKernelEvent {
    NewKernelEvent::builder(
        execution.run_id.clone(),
        execution.execution_id.clone(),
        event_type,
        KernelActor::ModelAdapter("DexterityRoutingExecutor".into()),
    )
    .aggregate(aggregate_type, aggregate_id)
    .idempotency_key(idempotency_key)
    .correlation_id(format!("dexterity-routing:{}", execution.execution_id))
    .source_component("model_lane_routing_executor")
    .payload(payload)
    .build()
    .expect("build valid canonical routing event")
}

fn stage_claim(
    execution_id: &str,
    attempt: &ModelLaneRoutingStageState,
    lease_owner: &str,
    fencing_token: &str,
    lease_expires_at_unix_ms: u64,
) -> ModelLaneRoutingStageClaim {
    ModelLaneRoutingStageClaim {
        execution_id: execution_id.into(),
        stage_id: attempt.stage_id.clone(),
        attempt: attempt.attempt,
        fencing_token: fencing_token.into(),
        lease_owner: lease_owner.into(),
        lease_expires_at_unix_ms,
        dispatch_target: attempt.dispatch_target,
        expected_run_id: attempt.expected_run_id.clone(),
        expected_lane_id: attempt.expected_lane_id.clone(),
        expected_model_id: attempt.expected_model_id.clone(),
        expected_provider: attempt.expected_provider.clone(),
    }
}

/// The five scope values in the order the production identities hash them.
fn scope_fields(scope: &ResourceScope) -> [(&'static str, String); 5] {
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope).expect("complete exact scope");
    [
        ("owner_account_id", exact.owner_account_id.to_string()),
        ("actor_principal_id", exact.actor_principal_id.to_string()),
        ("authenticated_session_id", exact.authenticated_session_id.to_string()),
        ("access_space_id", exact.access_space_id.to_string()),
        ("workspace_id", exact.workspace_id.as_str().to_owned()),
    ]
}

/// The `(idempotency_key, event_id)` a routing event is stored under. The ledger holds one global UNIQUE
/// index on the key, so production stores a scoped hash of it. Written out here, never taken from the
/// production helper, so that a change of the stored identity fails these tests.
fn scoped_event_identity(scope: &ResourceScope, key: &str, aggregate_type: &str, aggregate_id: &str) -> (String, String) {
    let logical = format!("{key}\u{1f}{aggregate_type}\u{1f}{aggregate_id}");
    let scope = scope_fields(scope);
    let hash = |kind: &str| {
        let parts = ["handshake.model-lane.authority.v1", kind, logical.as_str()].into_iter()
            .chain(scope.iter().map(|(_, value)| value.as_str())).collect::<Vec<_>>();
        hex::encode(Sha256::digest(parts.join("\0")))
    };
    (format!("routing-idempotency-{}", hash("routing_event_idempotency")),
        format!("routing-event-{}", hash("routing_event")))
}

/// Exactly one receipt and one link carry the scoped key, the link points to that receipt, and nothing
/// is stored under the raw key.
async fn assert_one_scoped_extra_event(
    inspector: &handshake_core::storage::surreal::SurrealTestInspector,
    raw_key: &str,
    scoped_key: &str,
    scoped_event_id: &str,
) {
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
    let links = inspector.table_selector("model_lane_routing_extra_event_link").await.expect("select the event links");
    let with_key = |table: &TableSelector, key: &str| RowFilter::FieldEquals {
        field: table.field("idempotency_key").expect("cataloged field"),
        value: key.into(),
    };
    assert_eq!(inspector.row_count(&ledger, with_key(&ledger, raw_key)).await.expect("count the raw key"), 0,
        "the raw idempotency key is never stored");
    let receipts = inspector.project(&ledger, &[ledger.field("event_id").expect("cataloged field"),
        ledger.field("event_sequence").expect("cataloged field")], with_key(&ledger, scoped_key))
        .await.expect("read the scoped receipt");
    assert_eq!(receipts.len(), 1, "one receipt carries the scoped key");
    assert_eq!(receipts[0].values["event_id"].as_str(), Some(scoped_event_id));
    let linked = inspector.project(&links, &[links.field("event_ledger_event_id").expect("cataloged field"),
        links.field("event_ledger_seq").expect("cataloged field")], with_key(&links, scoped_key))
        .await.expect("read the scoped link");
    assert_eq!(linked.len(), 1, "one link carries the scoped key");
    let target = linked[0].values["event_ledger_event_id"].as_str().expect("record link as text");
    assert!(target.starts_with("kernel_event_ledger:") && target.contains(scoped_event_id),
        "the link points to the scoped receipt: {target}");
    assert_eq!(linked[0].values["event_ledger_seq"], receipts[0].values["event_sequence"]);
}

/// Stores, as root, a readable execution receipt that holds the key `event` will be committed under but
/// belongs to no routing projection. Its event id differs, so only the key can reveal it.
async fn seed_orphan_execution_receipt(fixture: &Fixture, event: &NewKernelEvent) {
    let (scoped_key, scoped_event_id) = scoped_event_identity(&fixture.scope, &event.idempotency_key,
        "model_lane_routing_execution", &fixture.execution_id);
    let event_id = format!("routing-event-orphan-{}", Uuid::now_v7().simple());
    assert_ne!(event_id, scoped_event_id);
    let decision = fixture.storage.authorize_protected_resource(fixture.store.authorization.clone()).await
        .expect("the Create authority a genuine receipt records");
    let inspector = fixture.storage.test_inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
    let sessions = inspector.table_selector("authenticated_sessions").await.expect("select the sessions");
    let resources = inspector.table_selector("protected_resources").await.expect("select the resources");
    let grants = inspector.table_selector("resource_grants").await.expect("select the grants");
    let scope = scope_fields(&fixture.scope);
    let text = |value: &str| TestMutationValue::string(value);
    let mut receipt = vec![
        ("event_id", text(&event_id)),
        ("event_version", text(&event.event_version)),
        ("kernel_task_run_id", text(&fixture.run.run_id)),
        ("session_run_id", text(&fixture.execution_id)),
        ("aggregate_type", text("model_lane_routing_execution")),
        ("aggregate_id", text(&fixture.execution_id)),
        ("idempotency_key", text(&scoped_key)),
        ("event_type", text(event.event_type.as_str())),
        ("actor_kind", text(event.actor.actor_kind())),
        ("actor_id", text(event.actor.actor_id())),
        ("payload_hash", text(&canonical_sha256(&event.payload))),
        ("source_component", text("model_lane_routing_executor")),
        ("payload", TestMutationValue::json(event.payload.clone())),
        ("authority_resource_id", TestMutationValue::record(&resources, decision.resource_id.as_str())),
        ("authority_grant_id", TestMutationValue::record(&grants, decision.grant_id.as_str())),
        ("authority_session_id", TestMutationValue::record(&sessions, decision.session_id.as_str())),
        ("authority_capability_id", text("fs.write")),
        ("authority_action", text("create")),
        ("wsids", TestMutationValue::array([text(&scope[4].1)])),
    ];
    receipt.extend(scope.iter().map(|(field, value)| (*field, text(value))));
    let mutations = receipt.into_iter()
        .map(|(field, value)| TestFieldMutation::new(ledger.field(field).expect("cataloged field"), value))
        .collect::<Vec<_>>();
    fixture.storage.test_mutator().create_row(&ledger, event_id.as_str(), &mutations).await
        .expect("seed the orphan execution receipt as root");
}

async fn table_count(
    inspector: &handshake_core::storage::surreal::SurrealTestInspector,
    table: &str,
) -> u64 {
    let table = inspector
        .table_selector(table)
        .await
        .unwrap_or_else(|error| panic!("select {table}: {error}"));
    inspector
        .row_count(&table, RowFilter::All)
        .await
        .unwrap_or_else(|error| panic!("count {}: {error}", table.name()))
}

async fn field_value_exists(
    inspector: &handshake_core::storage::surreal::SurrealTestInspector,
    table: &str,
    field: &str,
    value: &str,
) -> bool {
    let table = inspector
        .table_selector(table)
        .await
        .unwrap_or_else(|error| panic!("select {table}: {error}"));
    let field = table
        .field(field)
        .unwrap_or_else(|error| panic!("select {} field: {error}", table.name()));
    inspector
        .exists(
            &table,
            RowFilter::FieldEquals {
                field,
                value: ScalarValue::from(value),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("inspect {} value: {error}", table.name()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_millis() as u64
}

fn canonical_sha256(value: &Value) -> String {
    format!("{:x}", Sha256::digest(canonical_json_bytes(value)))
}

fn canonical_json_bytes(value: &Value) -> Vec<u8> {
    fn write(output: &mut String, value: &Value) {
        match value {
            Value::Null => output.push_str("null"),
            Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
            Value::Number(value) => output.push_str(&value.to_string()),
            Value::String(value) => {
                output.push('"');
                for ch in value.chars() {
                    match ch {
                        '"' => output.push_str("\\\""),
                        '\\' => output.push_str("\\\\"),
                        '\n' => output.push_str("\\n"),
                        '\r' => output.push_str("\\r"),
                        '\t' => output.push_str("\\t"),
                        ch => output.push(ch),
                    }
                }
                output.push('"');
            }
            Value::Array(items) => {
                output.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        output.push(',');
                    }
                    write(output, item);
                }
                output.push(']');
            }
            Value::Object(map) => {
                output.push('{');
                let mut keys = map.keys().collect::<Vec<_>>();
                keys.sort();
                for (index, key) in keys.into_iter().enumerate() {
                    if index != 0 {
                        output.push(',');
                    }
                    write(output, &Value::String(key.clone()));
                    output.push(':');
                    write(output, &map[key]);
                }
                output.push('}');
            }
        }
    }

    let mut output = String::new();
    write(&mut output, value);
    output.into_bytes()
}

mod authenticated_promotion_fixture {
    use super::*;
    use std::path::Path;
    use std::sync::{Arc, Mutex, MutexGuard};
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use futures::FutureExt;
    use handshake_core::api::{authority, stage, workspaces};
    use handshake_core::capabilities::CapabilityRegistry;
    use handshake_core::storage::Database;
    use handshake_core::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind};
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
    use handshake_core::AccountBootstrapState;
    use serde_json::Value;
    use tower::ServiceExt;
    use uuid::Uuid;

    static CHANNEL_LOCK: Mutex<()> = Mutex::new(());

    pub(super) struct NativeChannel {
        _lock: MutexGuard<'static, ()>,
        _directory: tempfile::TempDir,
        previous: Option<std::ffi::OsString>,
        pub(super) token: String,
    }

    impl NativeChannel {
        pub(super) fn create(root: &Path) -> Self {
            let lock = CHANNEL_LOCK.lock().unwrap_or_else(|error| error.into_inner());
            let directory = tempfile::tempdir_in(root).expect("own promotion native binding");
            let token = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
            let path = directory.path().join("native-binding.json");
            std::fs::write(&path, serde_json::to_vec(
                &stage::current_process_native_session_binding(&token),
            ).expect("serialize actual promotion process binding")).expect("write owned native binding");
            let previous = std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE");
            std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", path);
            Self { _lock: lock, _directory: directory, previous, token }
        }
    }

    impl Drop for NativeChannel {
        fn drop(&mut self) {
            match &self.previous {
                Some(previous) => std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", previous),
                None => std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE"),
            }
        }
    }

    struct OwnedSession { token: String, identity: Value }

    pub(super) struct PublicPromotionFixture {
        pub(super) retirement: RoleRetirementMarkers,
        pub(super) isolated: IsolatedSurrealTestStore,
        pub(super) bootstrap: Option<AccountBootstrapState>,
        channel: NativeChannel,
        session: Option<OwnedSession>,
        pub(super) scope: Option<ResourceScope>,
    }

    impl PublicPromotionFixture {
        pub(super) async fn create() -> Self {
            let owner = std::path::PathBuf::from(
                std::env::var_os(surreal_test_store_support::TEST_STORE_ROOT_ENV)
                    .filter(|value| !value.is_empty())
                    .expect("explicit admitted promotion store root"),
            );
            assert!(owner.is_absolute(), "promotion store root must be absolute");
            let isolated = IsolatedSurrealTestStore::create_in(&owner).await.expect("isolated promotion database");
            let channel = NativeChannel::create(isolated.scope_path().parent().expect("validated promotion store owner"));
            let registry = Arc::new(CapabilityRegistry::new());
            registry.profile_by_id("Operator").expect("actual loaded Operator profile");
            let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(isolated.storage().clone()));
            let bootstrap = AccountBootstrapState::new(database, isolated.storage().clone(), registry);
            Self { retirement: Arc::new(Mutex::new(BTreeMap::new())), isolated, bootstrap: Some(bootstrap), channel, session: None, scope: None }
        }

        fn router(&self) -> Router {
            let state = self.bootstrap.as_ref().expect("owned bootstrap").clone();
            let (activation, _receiver) = tokio::sync::mpsc::channel(1);
            authority::bootstrap_routes(state.clone(), activation).merge(workspaces::bootstrap_routes(state))
        }

        pub(super) async fn authenticate_workspace(&mut self) {
            assert!(self.session.is_none(), "one original session per fixture");
            let router = self.router();
            let (status, setup) = dispatch(&router, "GET", "/authority/setup", &self.channel.token, None, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "read canonical setup state");
            let credentials = json!({"account_name": "Synthetic isolated promotion operator",
                "password": "synthetic isolated promotion fixture password without egress"});
            if setup["setup_required"].as_bool().expect("typed setup state") {
                let (status, _) = dispatch(&router, "POST", "/authority/setup", &self.channel.token, None, credentials.clone()).await;
                assert_eq!(status, StatusCode::OK, "actual one-time account setup");
            }
            let (status, credential) = dispatch(&router, "POST", "/authority/login", &self.channel.token, None, credentials).await;
            assert_eq!(status, StatusCode::OK, "actual password authentication");
            let (status, identity) = dispatch(&router, "POST", "/authority/session", &self.channel.token, None,
                json!({"account_id": field(&credential, "account_id"), "principal_id": field(&credential, "principal_id"),
                    "access_space_id": field(&credential, "access_space_id"), "authentication_token": field(&credential, "token")})).await;
            assert_eq!(status, StatusCode::OK, "actual session and vault exchange");
            let token = field(&identity, "session_token").to_owned();
            self.session = Some(OwnedSession { token: token.clone(), identity });
            let session = self.session.as_ref().expect("session cleanup custody installed");
            for key in ["account_id", "principal_id", "access_space_id"] {
                assert_eq!(field(&credential, key), field(&session.identity, key));
            }
            let (status, workspace) = dispatch(&router, "POST", "/workspaces", &self.channel.token, Some(&token),
                json!({"name": "Authenticated MT-017 promotion fixture"})).await;
            assert_eq!(status, StatusCode::CREATED, "real workspace/resource/Create grant producer");
            self.scope = Some(ResourceScope::new(
                OwnerAccountId::from_uuid(id(&session.identity, "account_id")),
                ActorPrincipalId::from_uuid(id(&session.identity, "principal_id")),
            ).with_session(AuthenticatedSessionRef::from_uuid(id(&session.identity, "session_id")))
                .with_access_space(AccessSpaceRef::from_uuid(id(&session.identity, "access_space_id")))
                .with_workspace(WorkspaceScopeRef::new(field(&workspace, "id")).expect("returned workspace id")));
        }

        pub(super) async fn additional_workspace(&self, label: &str) -> ResourceScope {
            let session = self.session.as_ref().expect("original authenticated session");
            let (status, workspace) = dispatch(&self.router(), "POST", "/workspaces", &self.channel.token,
                Some(&session.token), json!({"name":format!("Authenticated MT-017 {label}")})).await;
            assert_eq!(status, StatusCode::CREATED, "canonical additional workspace and owning grant");
            let mut scope = self.scope.as_ref().expect("original canonical account/session tuple").clone();
            scope.workspace = Some(WorkspaceScopeRef::new(field(&workspace, "id")).expect("real returned workspace"));
            scope
        }

        pub(super) fn authorization(&self) -> AuthorizationRequest {
            let session = self.session.as_ref().expect("actual authenticated session");
            let scope = self.scope.as_ref().expect("actual workspace scope");
            AuthorizationRequest { session_token: session.token.clone(),
                channel_binding_hash: Some(hex::encode(Sha256::digest(self.channel.token.as_bytes()))),
                capability_id: "fs.write".into(), resource_kind: ResourceKind::Workspace,
                external_resource_id: scope.workspace.as_ref().expect("actual workspace").as_str().to_owned(),
                action: ResourceAction::Create }
        }

        pub(super) fn scoped_store(&self) -> ModelLaneStore {
            ModelLaneStore::new_scoped_with_lifecycle(self.isolated.storage().clone(),
                self.scope.as_ref().expect("actual complete scope").clone(),
                self.isolated.storage().resource_access_lifecycle())
        }

        pub(super) fn assert_roles_retired(&self) {
            let markers = self.retirement.lock().unwrap_or_else(|error| error.into_inner());
            assert!(markers.values().all(|state| *state == RoleRetirement::Retired),
                "retain isolated allocation {}: role retirement not proven; markers={markers:?}",
                self.isolated.store_path().display());
        }
        pub(super) async fn cleanup(&mut self) {
            self.assert_roles_retired();
            let logout_failure = std::panic::AssertUnwindSafe(async {
                if let Some(session) = self.session.as_ref() {
                    let router = self.router();
                    let (status, body) = dispatch(&router, "POST", "/authority/logout", &self.channel.token,
                        Some(&session.token), Value::Null).await;
                    assert_eq!(status, StatusCode::OK, "revoke actual session and remove its vault secret");
                    assert!(body.is_object(), "typed native logout response");
                }
            }).catch_unwind().await.err();
            self.session.take();
            drop(self.bootstrap.take());
            let database_failure = std::panic::AssertUnwindSafe(async {
                self.isolated.cleanup().await.expect("close actual promotion fixture database");
            }).catch_unwind().await.err();
            if logout_failure.is_some() || database_failure.is_some() {
                std::panic::resume_unwind(Box::new((logout_failure, database_failure)));
            }
        }
    }

    async fn dispatch(router: &Router, method: &str, path: &str, channel: &str, token: Option<&str>, payload: Value)
        -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path)
            .header("content-type", "application/json").header("x-hsk-channel-binding-token", channel);
        if let Some(token) = token { request = request.header("x-hsk-session-token", token); }
        let response = router.clone().oneshot(request.body(Body::from(serde_json::to_vec(&payload)
            .expect("serialize actual public fixture request"))).expect("public fixture request")).await
            .expect("dispatch actual bootstrap route");
        let status = response.status();
        let body = to_bytes(response.into_body(), 128 * 1024).await.expect("bounded public fixture response");
        (status, serde_json::from_slice(&body).expect("actual public response JSON"))
    }

    fn field<'a>(value: &'a Value, key: &str) -> &'a str {
        value.get(key).and_then(Value::as_str).filter(|value| !value.is_empty()).expect("canonical response field")
    }
    fn id(value: &Value, key: &str) -> Uuid { Uuid::parse_str(field(value, key)).expect("canonical response UUID") }

}

fn sample_decision(
    label: &str,
    decision_id: &str,
    idempotency_key: &str,
    expected_version: i64,
) -> NewModelLanePromotionDecision {
    NewModelLanePromotionDecision {
        decision_id: decision_id.into(),
        run_id: format!("run-mt004-{label}"),
        trace_id: format!("trace-mt004-{label}"),
        decision_span_id: format!("span-{decision_id}"),
        parent_span_id: Some(format!("span-lane-mt004-{label}")),
        linked_span_contexts: vec![
            format!("span-message-mt004-{label}-proposal"),
            format!("span-message-mt004-{label}-critique"),
        ],
        coordinator_session_id: format!("coordinator-mt004-{label}"),
        routing_policy: ModelLaneRoutingPolicy::OperatorLane,
        routing_launch_plan: Vec::new(),
        input_refs: vec![
            format!("model-lane-message://message-mt004-{label}-critique"),
            format!("model-lane-message://message-mt004-{label}-proposal"),
        ],
        selected_input_refs: vec![format!(
            "model-lane-message://message-mt004-{label}-proposal"
        )],
        rejected_input_refs: vec![format!(
            "model-lane-message://message-mt004-{label}-critique"
        )],
        validator_authority_ref: None,
        operator_authority_ref: Some(format!("operator://mt004/{label}")),
        expected_event_ledger_aggregate_type: "model_lane_message".into(),
        expected_event_ledger_aggregate_id: format!("message-mt004-{label}-proposal"),
        expected_event_ledger_version: expected_version,
        base_snapshot_ref: "not-applicable".into(),
        current_base_snapshot_ref: "not-applicable".into(),
        state_vector: "not-applicable".into(),
        current_state_vector: "not-applicable".into(),
        schema_id: "hsk.model_lane_message@1".into(),
        deterministic_tie_break_rule: "lexicographic_selected_ref_then_lowest_event_seq".into(),
        promotion_gate_ref: format!("promotion-gate://mt004/{label}"),
        promotion_receipt_ref: Some(format!("promotion-receipt://mt004/{label}")),
        promoted_artifact_ref: Some(format!("artifact://mt004/{label}/promoted")),
        promoted_artifact_sha256: Some(promoted_artifact_hash(label)),
        promoted_artifact_version: Some("1".into()),
        direct_authority_mutation_attempt_ref: None,
        event_ledger_stream_id: format!("model-lane://mt004/{label}"),
        work_packet_id: Some("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into()),
        micro_task_id: Some("MT-004".into()),
        task_board_id: Some("task-board://wp-1".into()),
        owner_session: format!("owner-mt004-{label}"),
        idempotency_key: idempotency_key.into(),
        replay_order_key: format!("0020-{decision_id}"),
        recovery_hint_ref: Some("usermanual://model-lane/promotion".into()),
        created_at_utc: "2026-09-02T00:02:00Z".into(),
        diagnostic_payload: json!({
            "flight_recorder": "kernel_event_ledger",
            "operator_authority_ref": format!("operator://mt004/{label}")
        }),
    }
}

fn sample_artifact_binding(label: &str) -> NewModelLaneContextBundleArtifactBinding {
    let payload = promoted_artifact_payload(label);
    let hash = promoted_artifact_hash(label);
    let artifact_ref = format!("artifact://mt004/{label}/promoted");
    NewModelLaneContextBundleArtifactBinding {
        artifact_binding_id: format!("artifact-binding-mt004-{label}"),
        run_id: format!("run-mt004-{label}"),
        trace_id: format!("trace-mt004-{label}"),
        artifact_ref: artifact_ref.clone(),
        artifact_sha256: hash.clone(),
        content_hash: hash,
        artifact_kind: "model_lane_promoted_artifact".into(),
        artifact_manifest_ref: format!("artifact-manifest://mt004/{label}"),
        artifact_payload_ref: artifact_ref,
        payload_json: payload,
        event_ledger_stream_id: format!("model-lane://mt004/{label}"),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-004".into(),
        task_board_id: "task-board://wp-1".into(),
        owner_session: format!("owner-mt004-{label}"),
        idempotency_key: format!("artifact-binding-mt004-{label}"),
        created_at_utc: "2026-09-02T00:01:00Z".into(),
        diagnostic_payload: json!({"flight_recorder": "kernel_event_ledger"}),
    }
}

/// The promoted artifact of a run with this label has colour codes in its text.
const COLOURED_ARTIFACT: &str = "stage-acknowledged-coloured";

fn promoted_artifact_payload(label: &str) -> serde_json::Value {
    let colour = if label == COLOURED_ARTIFACT { "\u{1b}[32m" } else { "" };
    json!({
        "schema_id": "hsk.model_lane_promoted_artifact@1",
        "artifact_version": "1",
        "body": format!("{colour}deterministic promoted artifact {label}")
    })
}

fn promoted_artifact_hash(label: &str) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(&promoted_artifact_payload(label)).expect("serialize artifact"),
    ))
}


fn sample_lane(label: &str) -> NewModelLane {
    let session = format!("session-mt004-{label}");
    let model_session = format!("model-session-mt004-{label}");
    NewModelLane {
        engine_profile: None,
        lane_id: format!("lane-mt004-{label}"),
        run_id: format!("run-mt004-{label}"),
        trace_id: format!("trace-mt004-{label}"),
        lane_span_id: format!("span-lane-mt004-{label}"),
        event_ledger_stream_id: format!("model-lane://mt004/{label}"),
        kind: ModelLaneKind::LocalModel,
        role: "proposal-author".into(),
        backend: "embedded-model-runtime".into(),
        model_id: Some("model://local/mt004".into()),
        session_id: session.clone(),
        model_session_id: model_session.clone(),
        adapter_id: "local-runtime".into(),
        runtime_binding: RuntimeBinding::Local,
        launch_authority: LaunchAuthority::ModelRuntime,
        provider_kind: ModelLaneProviderKind::LocalRuntime,
        capability_token_ids: vec!["capability://mt004/context".into()],
        effective_capability_snapshot_ref: Some("capability://mt004/snapshot".into()),
        capability_negotiation_ref: Some("capability://mt004/negotiation".into()),
        provider_feature_profile_ref: Some("provider://mt004/local".into()),
        requested_execution_policy_ref: Some("execution://mt004/requested".into()),
        effective_execution_policy_ref: Some("execution://mt004/effective".into()),
        projection_plan_ref: None,
        consent_receipt_ref: None,
        tool_gate_decision_refs: vec!["tool-gate://mt004/context".into()],
        status: ModelLaneStatus::Ready,
        recovery_state: ModelLaneRecoveryState::Restartable,
        heartbeat_at_utc: Some("2026-09-02T00:00:00Z".into()),
        lease_expires_at_utc: Some("2099-09-02T00:00:00Z".into()),
        reclaim_after_utc: Some("2099-09-02T00:01:00Z".into()),
        restart_generation: 0,
        cancellation_ref: Some(format!("cancel://mt004/{label}")),
        reclaim_policy_ref: Some("reclaim://mt004".into()),
        terminal_status_mapping_ref: Some("terminal://mt004".into()),
        process_ownership_ref: Some(format!("process://mt004/{label}")),
        no_os_process_reason_ref: None,
        backpressure_ref: None,
        loop_counter_ref: Some("loop://mt004".into()),
        last_runtime_status_ref: Some("runtime://mt004/ready".into()),
        last_recovery_event_ref: None,
        failstate_code: None,
        startup_failure_ref: None,
        reason_ref: None,
        recovery_hint_ref: Some("usermanual://model-lane/promotion".into()),
        work_packet_id: Some("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into()),
        micro_task_id: Some("MT-004".into()),
        task_board_id: Some("task-board://wp-1".into()),
        owner_session: format!("owner-mt004-{label}"),
        locus_binding: Some(sample_locus_for(label, &session, &model_session)),
    }
}

fn sample_message(label: &str, kind: &str) -> NewModelLaneMessage {
    let message_id = format!("message-mt004-{label}-{kind}");
    NewModelLaneMessage {
        message_id: message_id.clone(),
        run_id: format!("run-mt004-{label}"),
        trace_id: format!("trace-mt004-{label}"),
        message_span_id: format!("span-{message_id}"),
        parent_span_id: Some(format!("span-lane-mt004-{label}")),
        linked_span_contexts: vec![format!("trace-mt004-{label}")],
        from_lane_id: format!("lane-mt004-{label}"),
        to_lane: ModelLaneTarget::Coordinator,
        routing: Some(ModelLaneRoutingMetadata {
            target_role: "coordinator".into(),
            target_session: format!("coordinator-mt004-{label}"),
            correlation_id: format!("correlation-{message_id}"),
            requires_ack: true,
            ack_for: None,
        }),
        kind: ModelLaneMessageKind::Proposal,
        payload_ref: format!("artifact://mt004/{label}/{kind}"),
        payload_sha256: if kind == "proposal" {
            "b".repeat(64)
        } else {
            "c".repeat(64)
        },
        event_ledger_stream_id: format!("model-lane://mt004/{label}"),
        summary: format!("{kind} advisory"),
        authority: ModelLaneAuthority::Advisory,
        promotion_decision_id: None,
        promotion_gate_ref: None,
        promotion_receipt_ref: None,
        validator_verdict_ref: None,
        operator_decision_ref: None,
        promoted_artifact_ref: None,
        promoted_artifact_sha256: None,
        promoted_artifact_version: None,
        tool_gate_decision_refs: vec!["tool-gate://mt004/context".into()],
        coordinator_session_id: format!("coordinator-mt004-{label}"),
        work_packet_id: Some("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into()),
        micro_task_id: Some("MT-004".into()),
        task_board_id: Some("task-board://wp-1".into()),
        owner_session: format!("owner-mt004-{label}"),
        locus_binding: Some(sample_locus(label)),
        idempotency_key: format!("message-mt004-{label}-{kind}"),
        replay_order_key: format!("0010-{kind}"),
        replay_after_event_ledger_seq: None,
        proposal_ref: None,
        crdt_update_ref: None,
        crdt_base_snapshot_ref: None,
        crdt_state_vector: None,
        crdt_proposal_ref: None,
        crdt_stale_base_ref: None,
        failstate_code: None,
        reason_ref: None,
        recovery_hint_ref: Some("usermanual://model-lane/promotion".into()),
        created_at_utc: "2026-09-02T00:01:30Z".into(),
        diagnostic_payload: json!({"flight_recorder": "kernel_event_ledger"}),
    }
}


fn sample_locus(label: &str) -> ModelLaneLocusBinding {
    sample_locus_for(
        label,
        &format!("session-mt004-{label}"),
        &format!("model-session-mt004-{label}"),
    )
}

fn sample_locus_for(
    label: &str,
    session_id: &str,
    model_session_id: &str,
) -> ModelLaneLocusBinding {
    ModelLaneLocusBinding {
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-004".into(),
        task_board_id: Some("task-board://wp-1".into()),
        coordinator_session_id: format!("coordinator-mt004-{label}"),
        session_id: session_id.into(),
        model_session_id: model_session_id.into(),
        owner_session: format!("owner-mt004-{label}"),
        locus_binding_ref: format!("locus://wp1/mt004/{label}"),
    }
}


/// The run, its first lane and the proposal that a selecting decision names; the caller authorizes Create.
async fn record_routing_inputs(store: &ModelLaneStore, input: NewModelLaneRun, label: &str)
    -> ModelLaneResult<(ModelLaneRunRecord, ModelLaneRecord, ModelLaneMessageRecord)> {
    let run = store.record_run(input).await?;
    let mut lane = sample_lane(label);
    lane.run_id = run.run_id.clone(); lane.trace_id = run.trace_id.clone();
    lane.lane_id = run.lane_ids[0].clone(); lane.model_id = run.selected_model_id.clone();
    lane.event_ledger_stream_id = run.event_ledger_stream_id.clone();
    lane.work_packet_id = run.work_packet_id.clone(); lane.micro_task_id = run.micro_task_id.clone();
    lane.task_board_id = run.task_board_id.clone(); lane.owner_session = run.owner_session.clone();
    let locus = run.locus_binding.as_ref().expect("original run locus");
    lane.session_id = locus.session_id.clone(); lane.model_session_id = locus.model_session_id.clone();
    lane.locus_binding = Some(locus.clone());
    let lane = store.record_lane(lane).await?;
    let proposal = store.record_message(run_message(&run, label, "proposal")).await?;
    Ok((run, lane, proposal))
}

/// [`sample_message`] from the first lane of `run` to its coordinator.
fn run_message(run: &ModelLaneRunRecord, label: &str, kind: &str) -> NewModelLaneMessage {
    let mut message = sample_message(label, kind);
    message.run_id = run.run_id.clone(); message.trace_id = run.trace_id.clone();
    message.from_lane_id = run.lane_ids[0].clone(); message.coordinator_session_id = run.coordinator_session_id.clone();
    message.event_ledger_stream_id = run.event_ledger_stream_id.clone();
    message.work_packet_id = run.work_packet_id.clone(); message.micro_task_id = run.micro_task_id.clone();
    message.task_board_id = run.task_board_id.clone(); message.owner_session = run.owner_session.clone();
    message.locus_binding = run.locus_binding.clone();
    if let Some(routing) = message.routing.as_mut() { routing.target_session = run.coordinator_session_id.clone(); }
    message
}

/// The decision input that selects `proposal` for a local-first route over `lane`.
fn selecting_candidate(run: &ModelLaneRunRecord, lane: &ModelLaneRecord, proposal: &ModelLaneMessageRecord, label: &str)
    -> NewModelLanePromotionDecision {
    let mut candidate = sample_decision(label, &format!("select-routing-{}", run.run_id),
        &format!("select-routing-{}", run.run_id), proposal.event_stream_version);
    candidate.run_id = run.run_id.clone(); candidate.trace_id = run.trace_id.clone();
    candidate.coordinator_session_id = run.coordinator_session_id.clone();
    candidate.owner_session = run.owner_session.clone(); candidate.work_packet_id = run.work_packet_id.clone();
    candidate.micro_task_id = run.micro_task_id.clone(); candidate.task_board_id = run.task_board_id.clone();
    candidate.event_ledger_stream_id = run.event_ledger_stream_id.clone();
    candidate.routing_policy = ModelLaneRoutingPolicy::LocalFirst;
    candidate.routing_launch_plan = vec![
        ModelLaneRoutingStageLaunchPlan { stage_id: STAGE_ID.into(), dispatch_target: ModelLaneRoutingDispatchTarget::LocalModel,
            lane_id: Some(lane.lane_id.clone()), model_id: run.selected_model_id.clone(),
            provider: Some(handshake_core::model_runtime::ProviderKind::Local) },
        // Complete persisted optional plan; this persistence target never dispatches it.
        ModelLaneRoutingStageLaunchPlan { stage_id: "cloud-escalation".into(), dispatch_target: ModelLaneRoutingDispatchTarget::CloudModel,
            lane_id: Some(format!("cloud-planned-{}", run.run_id)), model_id: Some("routing-persistence-cloud-model".into()),
            provider: Some(handshake_core::model_runtime::ProviderKind::OfficialCli) },
    ];
    let proposal_ref = format!("model-lane-message://{}", proposal.message_id);
    candidate.input_refs = vec![proposal_ref.clone()]; candidate.selected_input_refs = vec![proposal_ref];
    candidate.rejected_input_refs.clear();
    candidate.expected_event_ledger_aggregate_id = proposal.message_id.clone();
    candidate
}

async fn seed_selecting_authority(store: &AuthenticatedRoutingStore, input: NewModelLaneRun, label: &str)
    -> (ModelLaneRunRecord, ModelLanePromotionDecisionRecord, Ac9RoleAuthorityFixture) {
    let operation = store.operation(ResourceAction::Create).await.expect("native Create for canonical inputs");
    let (run, lane, artifact, proposal) = operation.run_with_configured_registry(
        store.bootstrap.capability_registry.clone(), async {
            let (run, lane, proposal) = record_routing_inputs(&store.inner, input, label).await?;
            let mut artifact = sample_artifact_binding(label);
            artifact.run_id = run.run_id.clone(); artifact.trace_id = run.trace_id.clone();
            artifact.event_ledger_stream_id = run.event_ledger_stream_id.clone();
            artifact.work_packet_id = WP_ID.into(); artifact.micro_task_id = MT_ID.into();
            artifact.task_board_id = BOARD_ID.into(); artifact.owner_session = run.owner_session.clone();
            let artifact = store.inner.record_context_bundle_artifact_binding(artifact).await?;
            Ok((run, lane, artifact, proposal))
        }).await.expect("canonical persisted inputs under original Create");
    drop(operation);
    let mut candidate = selecting_candidate(&run, &lane, &proposal, label);
    candidate.promoted_artifact_ref = Some(artifact.artifact_ref.clone());
    candidate.promoted_artifact_sha256 = Some(artifact.artifact_sha256.clone());
    let policy = ".GOV/task_packets/WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1/MT-017.json#/ac9_current_surreal_two_author_source_admission_20261015/pure_role_authority_five_new_path_source_admission_20261015/actual_closed_handoff/exact_full_contract";
    let retention = handshake_role_authority::domain::RetentionBinding {
        policy_ref: policy.into(), authority_class: "Owner".into(), replay_policy_ref: policy.into(),
        artifact_retention_ttl_days: None,
    };
    let task = json!({"format_version":1,"task_id":format!("routing-persistence-{label}"),"claimed_revision":1,
        "operations":[
            {"tool":"delegate_workspace_read","resource_kind":"workspace",
             "external_resource_id":store.authorization.external_resource_id,"action":"read","capability_id":"fs.read"},
            {"tool":"delegate_workspace_create","resource_kind":"workspace",
             "external_resource_id":store.authorization.external_resource_id,"action":"create","capability_id":"fs.write"}
        ]});
    let operation = store.operation(ResourceAction::Create).await.expect("native Create for the role producer");
    store.mark_role_retirement(RoleRetirement::Unknown);
    let role = operation.run_with_configured_registry(store.bootstrap.capability_registry.clone(),
        Ac9RoleAuthorityFixture::produce(&store.bootstrap, store.inner.clone(), store.authorization.clone(),
            &run, &lane, &artifact, &candidate, retention.clone(), retention, task)).await
        .expect("MissingPrerequisite or genuine existing configured CLI role production failure");
    store.mark_role_retirement(RoleRetirement::Owned);
    let selectors = role.selectors();
    candidate.operator_authority_ref = Some(selectors.operator.evidence_ref.as_str().to_owned());
    candidate.validator_authority_ref = Some(selectors.validator.evidence_ref.as_str().to_owned());
    let selected = std::panic::AssertUnwindSafe(async { match store.operation(ResourceAction::Create).await {
        Ok(operation) => operation.run_with_configured_registry(store.bootstrap.capability_registry.clone(),
            role.record_promotion_decision(&store.bootstrap, store.authorization.clone(), Uuid::now_v7(), candidate)).await,
        Err(error) => Err(error),
    } }).catch_unwind().await;
    match selected {
        Ok(Ok(selected)) => {
            if selected.outcome != ModelLanePromotionOutcome::Approved {
                let cleanup = retire_role_owner(store, role).await;
                panic!("genuine selecting authority was {:?}; role cleanup: {cleanup:?}", selected.outcome);
            }
            (run, selected, role)
        }
        Ok(Err(error)) => {
            let cleanup = retire_role_owner(store, role).await;
            panic!("genuine selecting decision failed: {error}; role cleanup: {cleanup:?}");
        }
        Err(primary) => {
            let cleanup = retire_role_owner(store, role).await;
            std::panic::resume_unwind(Box::new((primary, cleanup.err())));
        }
    }
}
async fn retire_role_owner(store: &AuthenticatedRoutingStore, role: Ac9RoleAuthorityFixture) -> ModelLaneResult<()> {
    store.mark_role_retirement(RoleRetirement::Unknown);
    let mut role = Some(role);
    let result = match store.operation(ResourceAction::Create).await {
        Ok(operation) => operation.run_with_configured_registry(store.bootstrap.capability_registry.clone(),
            async { role.take().expect("one role owner").shutdown().await }).await,
        Err(error) => Err(error),
    };
    // Authorization can fail before the shutdown takes the role owner, which must still be drained.
    let (drained, result) = match role.take() {
        Some(role) => {
            let drained = role.shutdown().await;
            (drained.is_ok(), result.and(drained))
        }
        None => (result.is_ok(), result),
    };
    if drained { store.mark_role_retirement(RoleRetirement::Retired); }
    result
}

/// Routing stage launches over the mounted HTTP producers, on real storage with a durable ProcessLedger and an
/// in-process runtime that contacts no provider. The selecting decision is seeded, see [`SeededRouting`].
mod stage_launch {
    use super::*;
    use super::authenticated_promotion_fixture::NativeChannel;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use axum::{Extension, Router};
    use futures::stream;
    use handshake_core::api::{account_scope::ProductLocalResourceScope, operator_chat};
    use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
    use handshake_core::model_runtime::catalog::ModelCatalog;
    use handshake_core::model_runtime::cloud::{
        AllowlistedCliBridgeConfig, CliBridgeAuthStatus, CliBridgeAuthStatusProbe, CliBridgeConfig,
        CliBridgeModelRuntime, CliBridgeProvider, CliInvocationContext, CliInvocationReceipt,
        CliKind, CliModelAllowlist, CliOutputFormat, CliSubprocessSpawner, OfficialCliBridgeError,
    };
    use handshake_core::model_runtime::registry::RuntimeBinding as EngineBinding;
    use handshake_core::model_runtime::{
        BaseModelTag, CancellationToken, Embedding, FinishReason, GenerateRequest, GeneratedToken, KvCacheHandle,
        LoadSpec, LoraStackHandle, ModelCapabilities, ModelId, ModelRegistration, ModelRegistry, ModelRuntime,
        ModelRuntimeError, OperatorId, ProviderKind, Score, SteeringHookHandle, TokenStream,
    };
    use handshake_core::process_ledger::{
        drain_and_join_ledger_writer, LedgerBatcher, LedgerBatcherConfig, LedgerDrainJoinOutcome, NoopOverflowSink,
        ProcessEngineKind, ProcessLedgerError, ProcessOwnershipRecordId, ProcessStart, ReclaimResourceScope,
    };
    use handshake_core::storage::surreal::SurrealProcessLedgerStore;
    use handshake_core::swarm_orchestration::coordinator::LaneSaveFaultForTest;
    use handshake_core::swarm_orchestration::operator_chat::{
        OperatorChatLaneKind, OperatorChatLaunchService, OperatorChatRoutingAuthorityRequest,
        OperatorChatRoutingLifecycleRequest,
        OperatorChatRoutingStageRequest, OperatorChatSelection,
    };
    use handshake_core::swarm_orchestration::routing_execution::{
        ModelLaneRoutingDispatchBatch, ModelLaneRoutingExecutionContext,
    };
    use handshake_core::swarm_orchestration::ids::ModelInstanceId;
    use handshake_core::swarm_orchestration::model_lane::{
        ArtifactOperatorApprovalRequest, ModelLaneCloudConsentScope, ModelLaneCloudConsentTargetBinding,
        ModelLaneContextBundleArtifactBindingRecord, NewModelLaneCloudConsentReceipt, NewModelLaneCloudProjectionPlan,
    };
    use handshake_core::swarm_orchestration::state::ModelSessionState;
    use handshake_core::swarm_orchestration::{
        LiveSession, ModelSessionFactory, RecordingSwarmSink, RunBudget, SessionTeardown, SpawnRequest, SwarmConfig,
        SwarmCoordinator, SwarmError,
    };
    use std::time::Duration;
    use tokio::sync::Notify;
    use tokio::time::{sleep, timeout, Instant};
    use tower::ServiceExt;

    const OUTPUT: &str = "local routing stage output";
    /// Of an official CLI stage. A debate selects the text with the lowest SHA-256 of its JSON, which is [`OUTPUT`].
    const CLI_OUTPUT: &str = "in-process CLI stage output";
    const FAILURE: &str = "the local model failed";
    const DEBATE_LOCAL: &str = "debate-local";
    const DEBATE_CLOUD: &str = "debate-cloud";
    const DEBATE_JOIN: &str = "debate-join";
    /// The longest wait of a grant or session change while a stage generates or waits for its authority.
    /// Shorter than the lease and longer than any storage step.
    const PUBLICATION: Duration = Duration::from_secs(15);

    /// Stops a step of the factory once: `arrived` tells the test, which then gives `release`.
    #[derive(Clone, Default)]
    struct Hold {
        arrived: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl Hold {
        async fn reached(&self, step: &str) {
            timeout(Duration::from_secs(60), self.arrived.notified()).await
                .unwrap_or_else(|_| panic!("the stage reaches its {step}"));
        }
    }

    /// What the in-process runtime observed.
    #[derive(Default)]
    struct Probe {
        generating: tokio::sync::Notify,
        processes: std::sync::Mutex<Vec<Uuid>>,
        /// One for every call of the factory.
        instances: std::sync::Mutex<Vec<ModelInstanceId>>,
        /// Failed or abandoned starts that the coordinator told the factory to clean up.
        compensated: std::sync::Mutex<Vec<ModelInstanceId>>,
        /// Unloads that succeeded.
        unloads: AtomicUsize,
        refuse_next_unload: AtomicBool,
        /// The output of a local stage in place of [`OUTPUT`].
        local_output: std::sync::Mutex<Option<&'static str>>,
        /// Before the process of a session starts.
        hold_create: std::sync::Mutex<Option<Hold>>,
        hold_load: std::sync::Mutex<Option<Hold>>,
        /// Not taken by a refused unload.
        hold_unload: std::sync::Mutex<Option<Hold>>,
        /// The output of an official CLI stage in place of [`CLI_OUTPUT`].
        cli_output: std::sync::Mutex<Option<&'static str>>,
        /// The output of an official CLI stage is the event log of Codex.
        cli_is_codex: AtomicBool,
        /// The prompt of every generation, in order.
        prompts: std::sync::Mutex<Vec<String>>,
        /// A review answers with the example of its prompt, which asks for changes; with this it accepts.
        review_accepts: AtomicBool,
    }

    impl Probe {
        fn hold(step: &std::sync::Mutex<Option<Hold>>) -> Hold {
            let hold = Hold::default();
            *step.lock().expect("hold") = Some(hold.clone());
            hold
        }
        async fn wait_if_held(step: &std::sync::Mutex<Option<Hold>>) {
            let hold = step.lock().expect("hold").take();
            if let Some(hold) = hold {
                hold.arrived.notify_one();
                hold.release.notified().await;
            }
        }
    }

    /// When a generation ends.
    #[derive(Clone)]
    enum End {
        AtOnce,
        OnCancel,
        /// Not at all, not even on a cancel.
        Never,
        /// With text that is marked with `reason` and a normal end of the stream: at once, or on a cancel.
        CutOff { at_once: bool, reason: FinishReason },
        /// With its output when the test releases it.
        WhenReleased(Arc<Notify>),
        /// With [`FAILURE`].
        Fail,
        /// The start of an official CLI session fails with [`FAILURE`]. Another generation ends at once, or else as
        /// with `OnCancel`.
        CliStartFails { at_once: bool },
        /// The generation of the official CLI session, or the one of the local session, ends at once. The other
        /// one ends when the test releases it.
        First { cli: bool, release: Arc<Notify> },
        /// The local session fails as with `Fail`. The official CLI session, which the plan then has, ends at once.
        LocalFails,
        /// The first generation gives its output at once. It then blocks the thread of its worker until the test sends
        /// to it, so that worker renews no lease and sees no cancel. Every later one ends as with `WhenReleased`.
        FirstLate { first: Arc<std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>>, release: Arc<Notify> },
        /// Together with every other generation of the barrier.
        Together(Arc<tokio::sync::Barrier>),
    }

    struct LocalFactory {
        ledger: LedgerBatcher,
        scope: ReclaimResourceScope,
        end: End,
        probe: Arc<Probe>,
    }

    #[async_trait]
    impl ModelSessionFactory for LocalFactory {
        async fn cancel_pending_create(&self, request: &SpawnRequest) -> Result<(), SwarmError> {
            self.probe.compensated.lock().expect("compensation probe").push(request.instance_id);
            Ok(())
        }
        async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
            self.probe.instances.lock().expect("instance probe").push(request.instance_id);
            if matches!(self.end, End::CliStartFails { .. }) && request.provider == Some(ProviderKind::OfficialCli) {
                return Err(SwarmError::FactoryFailed(FAILURE.into()));
            }
            Probe::wait_if_held(&self.probe.hold_create).await;
            let process = ProcessOwnershipRecordId::new_v7();
            let os_pid = 62_000 + request.instance_id.instance;
            let engine = match request.provider {
                Some(ProviderKind::OfficialCli) => ProcessEngineKind::OfficialCliBridge,
                _ => request.runtime_binding.process_engine_kind(),
            };
            let start = ProcessStart::new(engine, request.owner_role.clone(), request.owner_wp.clone())
                .with_process_uuid(process.as_uuid())
                .with_os_pid(os_pid)
                .with_parent_session_id(request.parent_session_id.clone())
                .with_wp_id(request.wp_id.clone().expect("routing stage work packet"))
                .with_mt_id(request.mt_id.clone().expect("routing stage microtask"))
                .with_metadata_jsonb(json!({
                    "owner_account_id": self.scope.account_uuid.to_string(),
                    "actor_principal_id": self.scope.actor_uuid.to_string(),
                    "authenticated_session_id": self.scope.session_uuid.to_string(),
                    "access_space_id": self.scope.access_space_uuid.to_string(),
                    "workspace_id": self.scope.workspace_id,
                }));
            self.ledger.record_start(start).map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
            self.probe.processes.lock().expect("process probe").push(process.as_uuid());
            Probe::wait_if_held(&self.probe.hold_load).await;
            let probe = self.probe.clone();
            let teardown: SessionTeardown = Arc::new(move || {
                let probe = probe.clone();
                Box::pin(async move {
                    if probe.refuse_next_unload.swap(false, Ordering::SeqCst) {
                        return Err(SwarmError::Internal("injected unload failure".into()));
                    }
                    Probe::wait_if_held(&probe.hold_unload).await;
                    probe.unloads.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            });
            // As in the real adapters, every load has an id of its own.
            let loaded = ModelId::new_v7();
            let mut runtime = LocalRuntime::new(loaded, self.end.clone(), self.probe.clone());
            if request.provider == Some(ProviderKind::OfficialCli) {
                runtime.output = self.probe.cli_output.lock().expect("CLI output").unwrap_or(CLI_OUTPUT);
                runtime.codex = self.probe.cli_is_codex.load(Ordering::SeqCst).then(codex_bridge);
            } else if let Some(output) = *self.probe.local_output.lock().expect("local output") {
                runtime.output = output;
            }
            Ok(LiveSession::new(Arc::new(runtime), loaded, CancellationToken::new(), teardown, process, os_pid))
        }
    }

    /// Starts no program: only the real reading of the answer is used.
    struct NoProgram;

    impl CliSubprocessSpawner for NoProgram {
        fn spawn(&self, config: &CliBridgeConfig, _invocation: &CliInvocationContext, _model_name: &str,
            _prompt: &str) -> Result<CliInvocationReceipt, OfficialCliBridgeError> {
            Err(OfficialCliBridgeError::ExecutableNotFound(config.executable_path.clone()))
        }
    }

    fn codex_bridge() -> CliBridgeModelRuntime {
        let config = CliBridgeConfig {
            cli_kind: CliKind::CodexCli,
            executable_path: "codex".into(),
            args_template: ["exec", "--json", "--model", "{model}", "{prompt}"].map(String::from).to_vec(),
            output_format: CliOutputFormat::JsonStream,
            env_vars: Default::default(),
            working_dir: None,
            timeout_seconds: 60,
        };
        let models = CliModelAllowlist::new(["a-codex-model".to_owned()]).expect("one model");
        CliBridgeModelRuntime::new(Arc::new(NoProgram), AllowlistedCliBridgeConfig::new(config, models))
    }

    struct LocalRuntime {
        loaded: ModelId,
        output: &'static str,
        codex: Option<CliBridgeModelRuntime>,
        end: End,
        probe: Arc<Probe>,
        capabilities: ModelCapabilities,
        kv: KvCacheHandle,
        lora: LoraStackHandle,
        steering: SteeringHookHandle,
    }

    impl LocalRuntime {
        fn new(loaded: ModelId, end: End, probe: Arc<Probe>) -> Self {
            Self {
                loaded,
                output: OUTPUT,
                codex: None,
                end,
                probe,
                capabilities: ModelCapabilities::default(),
                kv: KvCacheHandle::new("routing-stage-kv"),
                lora: LoraStackHandle::new("routing-stage-lora"),
                steering: SteeringHookHandle::new("routing-stage-steering"),
            }
        }
    }

    #[async_trait]
    impl ModelRuntime for LocalRuntime {
        async fn load(&mut self, _spec: LoadSpec) -> Result<ModelId, ModelRuntimeError> { Ok(ModelId::new_v7()) }
        async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> { Ok(()) }
        fn answer_from_output(&self, output: String) -> Result<String, ModelRuntimeError> {
            match &self.codex {
                Some(codex) => codex.answer_from_output(output),
                None => Ok(output),
            }
        }
        fn generate(&self, request: GenerateRequest) -> TokenStream {
            if request.id != self.loaded {
                let refused = ModelRuntimeError::GenerateError(format!("model {} is not loaded", request.id));
                return Box::pin(stream::once(async move { Err(refused) }));
            }
            self.probe.prompts.lock().expect("prompt probe").push(request.prompt.text.clone());
            self.probe.generating.notify_one();
            let report = request.prompt.text.strip_prefix("Independently review the artifact")
                .and_then(|text| text.lines().find(|line| line.starts_with('{')));
            let output: &'static str = match report {
                Some(report) if self.probe.review_accepts.load(Ordering::SeqCst) =>
                    report.replacen("recommend_changes", "recommend_accept", 1).leak(),
                Some(report) => report.to_owned().leak(),
                None => self.output,
            };
            let end = self.end.clone();
            if let End::FirstLate { first, .. } = &end {
                if let Some(sent) = first.lock().expect("first generation").take() {
                    let token =
                        GeneratedToken { token_id: 1, text: output.to_owned(), logprob: None, finish_reason: None };
                    return Box::pin(stream::unfold((Some(token), sent), |(token, sent)| async move {
                        if let Some(token) = token { return Some((Ok(token), (None, sent))); }
                        let _ = tokio::task::block_in_place(|| sent.recv());
                        None
                    }));
                }
            }
            Box::pin(stream::once(async move {
                match end {
                    End::AtOnce | End::CliStartFails { at_once: true } => {}
                    End::First { cli, .. } if cli == (output == CLI_OUTPUT) => {}
                    End::LocalFails if output == CLI_OUTPUT => {}
                    End::OnCancel | End::CliStartFails { .. } => {
                        request.cancel.cancelled().await;
                        return Err(ModelRuntimeError::Cancelled);
                    }
                    End::Never => std::future::pending::<()>().await,
                    End::WhenReleased(release) | End::First { release, .. }
                    | End::FirstLate { release, .. } => tokio::select! {
                        () = release.notified() => {}
                        () = request.cancel.cancelled() => return Err(ModelRuntimeError::Cancelled),
                    },
                    End::CutOff { at_once, reason } => {
                        if !at_once { request.cancel.cancelled().await; }
                        return Ok(GeneratedToken { token_id: 1, text: output.to_owned(), logprob: None,
                            finish_reason: Some(reason) });
                    }
                    End::Fail | End::LocalFails => return Err(ModelRuntimeError::GenerateError(FAILURE.into())),
                    End::Together(barrier) => { barrier.wait().await; }
                }
                Ok(GeneratedToken { token_id: 1, text: output.to_owned(), logprob: None, finish_reason: None })
            }))
        }
        async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
            Ok(Score { token_logprobs: Vec::new(), mean_logprob: 0.0 })
        }
        async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
            Ok(Embedding { vector: Vec::new() })
        }
        fn capabilities(&self, _id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> { Ok(&self.capabilities) }
        fn kv_cache(&self, _id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> { Ok(self.kv.clone()) }
        fn lora_stack(&self, _id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> { Ok(self.lora.clone()) }
        fn steering_hooks(&self, _id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> { Ok(self.steering.clone()) }
        fn cancel(&self, token: CancellationToken) { token.cancel(); }
    }

    /// The run, the selecting decision and the request of one routing execution.
    struct StagePlan {
        run: ModelLaneRunRecord,
        selection: ModelLanePromotionDecisionRecord,
        /// The planned lane of the local stage; no row exists before its launch.
        lane_id: String,
        /// The planned model, not the id of a load.
        model_id: String,
        request: OperatorChatRoutingLifecycleRequest,
    }

    /// The Owner approves the input artifact through the production issuer. Returns the reference of the receipt.
    async fn operator_approval(authority: &AuthenticatedModelLaneFixture, bootstrap: &AccountBootstrapState,
        run: &ModelLaneRunRecord, artifact: &ModelLaneContextBundleArtifactBindingRecord,
        candidate: &NewModelLanePromotionDecision) -> String {
        use handshake_role_authority::domain as role;
        let hash = |hex: &str| role::ContentSha256::from_hex(hex).expect("canonical hash");
        let action_id = Uuid::now_v7().to_string();
        let plan = serde_json::to_vec(&candidate.routing_launch_plan).expect("launch plan JSON");
        let approval = role::ApproveOperatorArtifact {
            action: role::ActionKey { action_id: action_id.clone(), request_id: action_id.clone(), idempotency_key: action_id },
            scope: authority.identity.exact.clone(),
            run: role::RunBinding {
                run_id: run.run_id.clone(), trace_id: run.trace_id.clone(),
                coordinator_session_id: run.coordinator_session_id.clone(), owner_session: run.owner_session.clone(),
                work_packet_id: WP_ID.into(), micro_task_id: MT_ID.into(), task_board_id: BOARD_ID.into(),
                locus_binding_ref: run.locus_binding.as_ref().expect("run locus").locus_binding_ref.clone(),
                launch_plan_hash: hash(&hex::encode(Sha256::digest(plan))),
            },
            subject: role::ArtifactSubject {
                artifact_ref: artifact.artifact_ref.clone(), manifest_ref: artifact.artifact_manifest_ref.clone(),
                sha256: hash(&artifact.artifact_sha256),
                version: artifact.payload_json["artifact_version"].as_str().expect("artifact version").into(),
            },
            expected: role::ExpectedBase {
                aggregate_id: candidate.expected_event_ledger_aggregate_id.clone(),
                aggregate_version: candidate.expected_event_ledger_version.try_into().expect("stream version"),
                base_ref: Some(candidate.base_snapshot_ref.clone()), base_vector_ref: Some(candidate.state_vector.clone()),
                schema_id: candidate.schema_id.clone(),
            },
            retention: role::RetentionBinding { policy_ref: "retention://routing-stage-launch".into(),
                authority_class: "Owner".into(), replay_policy_ref: "retention://routing-stage-launch/replay".into(),
                artifact_retention_ttl_days: None },
        };
        let authorization = AuthorizationRequest {
            session_token: authority.identity.session_token.clone(),
            channel_binding_hash: Some(authority.identity.channel_binding_hash.clone()),
            capability_id: "fs.write".into(), resource_kind: ResourceKind::Workspace,
            external_resource_id: authority.identity.workspace_id.clone(), action: ResourceAction::Create,
        };
        let approved = signed_in(authority, ResourceAction::Create, authority.store().approve_artifact(bootstrap, authorization,
            ArtifactOperatorApprovalRequest { operation_id: Uuid::now_v7(), approval })).await
            .expect("the Owner approves the input artifact");
        format!("eventledger://role-authority/{}", approved.receipt().event.event_id)
    }

    impl StagePlan {
        /// The planned lane of a model stage.
        fn lane_of(&self, stage_id: &str) -> &str {
            self.selection.inner.routing_launch_plan.iter().find(|stage| stage.stage_id == stage_id)
                .and_then(|stage| stage.lane_id.as_deref()).expect("the planned lane of the stage")
        }
        /// With `approver`, the operator authority of the decision is a genuine approval receipt. `cloud` is the
        /// provider of the cloud stage of a debate, a cloud review or a cloud plan. The in-process factory serves an
        /// official CLI, which needs no consent record. A BYOK stage never starts here: see
        /// [`StageLaunch::store_ended_cloud_lane`]. With `escalates`, the cloud stage of a local-first plan can start
        /// too.
        async fn create(authority: &AuthenticatedModelLaneFixture, label: &str, policy: ModelLaneRoutingPolicy,
            cloud: ProviderKind, model: ModelId, checkout: &std::path::Path, approver: Option<&AccountBootstrapState>,
            escalates: bool) -> Self {
            let store = authority.store();
            let model_id = model.to_string();
            let mut input = sample_run(label);
            let lane_id = format!("stage-{}", input.lane_ids[0]);
            let successor_id = format!("successor-{}", input.lane_ids[0]);
            input.routing_policy = policy.as_str().into();
            input.lane_ids.extend([lane_id.clone(), successor_id.clone()]);
            let byok = cloud == ProviderKind::ByokCloud;
            if byok { input.projection_plan_ref = Some(format!("cloud-projection-plan://{successor_id}")); }
            let debate = policy == ModelLaneRoutingPolicy::ParallelDebate;
            let runs_cloud = debate || escalates
                || matches!(policy, ModelLaneRoutingPolicy::CloudReview | ModelLaneRoutingPolicy::CloudPlanLocalExecute);
            let cloud_checkout = checkout.join("cloud");
            if runs_cloud { std::fs::create_dir(&cloud_checkout).expect("own checkout of the cloud stage"); }
            let graph = ModelLaneRoutingGraph::for_policy(policy);
            let authority_lane = graph.stages.iter().find_map(|stage| match stage.target {
                ModelLaneRoutingDispatchTarget::Operator => Some(operator_lane as AuthorityLane),
                ModelLaneRoutingDispatchTarget::Validator => Some(validator_lane as AuthorityLane),
                _ => None,
            });

            let (run, lane, artifact, message) = signed_in(authority, ResourceAction::Create, async {
                let (run, lane, _) = record_routing_inputs(&store, input, label).await?;
                if let Some(authority_lane) = authority_lane {
                    store.record_lane(authority_lane(&lane, &successor_id)).await?;
                }
                let mut artifact = sample_artifact_binding(label);
                artifact.run_id = run.run_id.clone(); artifact.trace_id = run.trace_id.clone();
                artifact.event_ledger_stream_id = run.event_ledger_stream_id.clone();
                artifact.micro_task_id = MT_ID.into(); artifact.owner_session = run.owner_session.clone();
                let artifact = store.record_context_bundle_artifact_binding(artifact).await?;
                let mut message = run_message(&run, label, "input");
                message.payload_ref = artifact.artifact_ref.clone();
                message.payload_sha256 = artifact.artifact_sha256.clone();
                let message = store.record_message(message).await?;
                Ok((run, lane, artifact, message))
            }).await.expect("persist the routing inputs signed in");

            let mut candidate = selecting_candidate(&run, &lane, &message, label);
            candidate.routing_policy = policy;
            if policy == ModelLaneRoutingPolicy::ValidatorLane {
                candidate.validator_authority_ref = Some(format!("validator://routing/{label}"));
            }
            candidate.routing_launch_plan = graph.stages.iter().map(|stage| {
                let (lane_id, model_id, provider) = match stage.target {
                    ModelLaneRoutingDispatchTarget::LocalModel => (Some(&lane_id), Some(model_id.clone()), None),
                    ModelLaneRoutingDispatchTarget::CloudModel => {
                        // Otherwise never launched: the request then has no launch for this stage.
                        let model = if runs_cloud { ModelId::new_v7().to_string() } else { "never-launched-model".into() };
                        (Some(&successor_id), Some(model), Some(cloud))
                    }
                    ModelLaneRoutingDispatchTarget::CoordinatorJoin => (None, None, None),
                    ModelLaneRoutingDispatchTarget::Operator | ModelLaneRoutingDispatchTarget::Validator =>
                        (Some(&successor_id), None, None),
                };
                ModelLaneRoutingStageLaunchPlan { stage_id: stage.stage_id.clone(), dispatch_target: stage.target,
                    lane_id: lane_id.cloned(), model_id, provider }
            }).collect();
            // Only the consent of a BYOK stage is ever stored.
            let consent = (runs_cloud || policy == ModelLaneRoutingPolicy::LocalFirst)
                .then(|| format!("cloud-consent-receipt://{}/{}", if byok { "stage" } else { "never-used" }, run.run_id));
            if let Some(consent) = &consent {
                candidate.diagnostic_payload["cloud_consent_receipt_ref"] = consent.as_str().into();
            }
            // One entry for each model stage, also for one that is never launched. `request` asks for the same models.
            candidate.diagnostic_payload["routing_stage_models"] = graph.stages.iter().filter_map(|stage| {
                let named = match stage.target {
                    ModelLaneRoutingDispatchTarget::LocalModel =>
                        json!({ "artifact_sha256": hex::encode(artifact_sha256(&model_id)) }),
                    ModelLaneRoutingDispatchTarget::CloudModel if byok =>
                        json!({ "byok_provider": "openai", "model": "never-called-model" }),
                    ModelLaneRoutingDispatchTarget::CloudModel =>
                        json!({ "official_cli_provider": "codex", "model": "in-process-model" }),
                    _ => return None,
                };
                Some((stage.stage_id.clone(), named))
            }).collect::<serde_json::Map<String, Value>>().into();
            if let Some(approver) = approver {
                let receipt = operator_approval(authority, approver, &run, &artifact, &candidate).await;
                candidate.diagnostic_payload["operator_authority_ref"] = receipt.as_str().into();
                candidate.operator_authority_ref = Some(receipt);
            }
            let routing_authority = ModelLaneRoutingAuthority {
                cloud_consent_receipt_ref: consent,
                validator_authority_ref: candidate.validator_authority_ref.clone(),
                operator_authority_ref: candidate.operator_authority_ref.clone(),
            };
            let selection = authority.seed_selecting_decision(candidate).await;

            let selection_of = |lane_kind, model_id: &str, checkout: &std::path::Path| OperatorChatSelection {
                engine_profile: None,
                engine_profile_session: None,
                lane_kind,
                model_id: model_id.to_owned(),
                cloud_provider: None,
                cli_provider: None,
                working_dir: checkout.to_str().expect("UTF-8 checkout path").to_owned(),
                worktree_id: None,
                prompt: "Execute the routing stage.".into(),
                owner_session: run.owner_session.clone(),
                parent_session_id: run.coordinator_session_id.clone(),
                work_packet_id: Some(WP_ID.into()),
                micro_task_id: Some(MT_ID.into()),
            };
            let request = OperatorChatRoutingLifecycleRequest {
                execution_id: format!("routing-{label}"),
                selecting_decision_id: selection.decision_id.clone(),
                authority: routing_authority,
                context: ModelLaneRoutingExecutionContext {
                    run_id: run.run_id.clone(),
                    trace_id: run.trace_id.clone(),
                    run_span_id: run.run_span_id.clone(),
                    coordinator_session_id: run.coordinator_session_id.clone(),
                    locus_ref: run.locus_binding.as_ref().expect("run locus").locus_binding_ref.clone(),
                    work_packet_id: WP_ID.into(),
                    micro_task_id: Some(MT_ID.into()),
                    task_board_id: BOARD_ID.into(),
                    owner_session: run.owner_session.clone(),
                    initial_input_ref: selection.selected_input_refs[0].clone(),
                    initial_input_sha256: message.payload_sha256.clone(),
                },
                stages: graph.stages.iter().filter_map(|stage| match stage.target {
                    ModelLaneRoutingDispatchTarget::LocalModel => Some(OperatorChatRoutingStageRequest {
                        stage_id: stage.stage_id.clone(),
                        lane_id: Some(lane_id.clone()),
                        selection: Some(selection_of(OperatorChatLaneKind::Local, &model_id, checkout)),
                        authority_lane_id: None,
                    }),
                    ModelLaneRoutingDispatchTarget::CloudModel if runs_cloud => Some(OperatorChatRoutingStageRequest {
                        stage_id: stage.stage_id.clone(),
                        lane_id: Some(successor_id.clone()),
                        selection: Some(if byok {
                            OperatorChatSelection { cloud_provider: Some("openai".into()),
                                ..selection_of(OperatorChatLaneKind::Cloud, "never-called-model", &cloud_checkout) }
                        } else {
                            OperatorChatSelection { cli_provider: Some("codex".into()),
                                ..selection_of(OperatorChatLaneKind::Cli, "in-process-model", &cloud_checkout) }
                        }),
                        authority_lane_id: None,
                    }),
                    ModelLaneRoutingDispatchTarget::Operator | ModelLaneRoutingDispatchTarget::Validator
                        => Some(OperatorChatRoutingStageRequest {
                        stage_id: stage.stage_id.clone(),
                        lane_id: Some(successor_id.clone()),
                        selection: None,
                        authority_lane_id: Some(successor_id.clone()),
                    }),
                    _ => None,
                }).collect(),
            };
            Self { run, selection, lane_id, model_id, request }
        }
        async fn replay(&self, authority: &AuthenticatedModelLaneFixture)
            -> handshake_core::swarm_orchestration::model_lane::ModelLaneReplay {
            signed_in(authority, ResourceAction::Read, authority.store().replay_run(&self.run.run_id)).await
                .expect("signed-in replay of the run")
        }
    }

    struct StageLaunch {
        /// The run and the decision are those of `plan`.
        seeded: SeededRouting,
        plan: StagePlan,
        router: Router,
        service: Arc<OperatorChatLaunchService>,
        coordinator: Arc<SwarmCoordinator>,
        probe: Arc<Probe>,
        ledger: LedgerBatcher,
        writer: tokio::task::JoinHandle<Result<(), ProcessLedgerError>>,
        processes: Arc<SurrealProcessLedgerStore>,
        process_scope: ReclaimResourceScope,
        /// A second registered model, for a second plan.
        second_model: ModelId,
        catalog: Arc<ModelCatalog>,
        checkout: tempfile::TempDir,
        channel: NativeChannel,
    }

    impl StageLaunch {
        async fn create(label: &str, policy: ModelLaneRoutingPolicy, end: End) -> Self {
            Self::open(label, policy, ProviderKind::OfficialCli, end, false).await
        }
        /// `cloud` and `approved`: see [`StagePlan::create`].
        async fn open(label: &str, policy: ModelLaneRoutingPolicy, cloud: ProviderKind, end: End, approved: bool) -> Self {
            let isolated = IsolatedSurrealTestStore::create().await.expect("isolated stage launch database");
            let root = isolated.scope_path().parent().expect("owned test store root").to_owned();
            let channel = NativeChannel::create(&root);
            let checkout = tempfile::tempdir_in(&root).expect("own checkout of the stage");
            let authority = AuthenticatedModelLaneFixture::create_with_channel_binding(isolated.storage(), label, &[],
                Some(&hex::encode(Sha256::digest(channel.token.as_bytes())))).await
                .expect("canonical authenticated ModelLane fixture");
            let store = authority.store();
            let (model, second_model) = (ModelId::new_v7(), ModelId::new_v7());
            let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(authority.storage.clone()));
            let bootstrap = AccountBootstrapState::new(database, authority.storage.clone(), authority.capabilities.clone());
            let plan = StagePlan::create(&authority, label, policy, cloud, model, checkout.path(),
                approved.then_some(&bootstrap), matches!(end, End::LocalFails)).await;

            let exact = &authority.identity.exact;
            let process_scope = ReclaimResourceScope {
                account_uuid: exact.owner_account_id.as_uuid(),
                actor_uuid: exact.actor_principal_id.as_uuid(),
                session_uuid: exact.authenticated_session_id.as_uuid(),
                workspace_id: exact.workspace_id.as_str().to_owned(),
                access_space_uuid: exact.access_space_id.as_uuid(),
            };
            let processes = Arc::new(SurrealProcessLedgerStore::open(authority.storage.clone()).await
                .expect("open the ProcessLedger on the same storage"));
            let (ledger, writer) = LedgerBatcher::spawn(processes.clone(), Arc::new(NoopOverflowSink),
                LedgerBatcherConfig::default());
            let probe = Arc::new(Probe::default());
            let catalog = local_catalog([model, second_model].map(|model| (model, artifact_sha256(&model.to_string()))));
            let (coordinator, service, router) = Self::mount(&authority, bootstrap, &store, &catalog,
                LocalFactory { ledger: ledger.clone(), scope: process_scope.clone(), end, probe: probe.clone() });
            let seeded = SeededRouting { isolated, authority, store, run: plan.run.clone(),
                selection: plan.selection.clone(), execution_id: plan.request.execution_id.clone() };
            Self { seeded, plan, router, service, coordinator, probe, ledger, writer, processes, process_scope,
                second_model, catalog, checkout, channel }
        }
        /// A new coordinator with its service and its mounted routes, as at the start of the backend.
        fn mount(authority: &AuthenticatedModelLaneFixture, bootstrap: AccountBootstrapState, store: &ModelLaneStore,
            catalog: &Arc<ModelCatalog>, factory: LocalFactory)
            -> (Arc<SwarmCoordinator>, Arc<OperatorChatLaunchService>, Router) {
            let ledger = factory.ledger.clone();
            let coordinator = Arc::new(SwarmCoordinator::new_with_model_lane_store(
                // No deadline may end a held step, or a lock it holds, before the test does.
                SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(60))
                    .with_provider_deadlines(Duration::from_secs(300), Duration::from_secs(120)),
                Arc::new(factory),
                Arc::new(RecordingSwarmSink::new()),
                ledger,
                store.clone(),
            ));
            let recorder = Arc::new(SurrealFlightRecorder::new(authority.storage.clone(), 7).expect("own test recorder"));
            let service = Arc::new(OperatorChatLaunchService::new(coordinator.clone(), catalog.clone(), recorder.clone()));
            let exact = authority.identity.exact.clone();
            let router = operator_chat::scoped_routes(operator_chat::OperatorChatState::production()
                .with_account_bootstrap(bootstrap)
                .with_launch_service(service.clone())
                .with_recorder(recorder))
                .layer(Extension(ProductLocalResourceScope::from_exact(exact).expect("mount the exact owner context")))
                .layer(Extension(authority.lifecycle.clone()));
            (coordinator, service, router)
        }
        /// The backend starts again on the same database, with sessions that end at once.
        fn start_again(&mut self) {
            let authority = &self.seeded.authority;
            let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(authority.storage.clone()));
            let bootstrap = AccountBootstrapState::new(database, authority.storage.clone(), authority.capabilities.clone());
            let factory = LocalFactory { ledger: self.ledger.clone(), scope: self.process_scope.clone(), end: End::AtOnce,
                probe: self.probe.clone() };
            (self.coordinator, self.service, self.router) =
                Self::mount(authority, bootstrap, &self.seeded.store, &self.catalog, factory);
        }

        async fn post(&self, action: &str, payload: Value) -> (StatusCode, Value) {
            self.answer_to(action, payload).await
        }
        /// As [`Self::post`], for a task of its own.
        fn answer_to(&self, action: &str, payload: Value) -> impl Future<Output = (StatusCode, Value)> + Send + 'static {
            let answer = self.raw_answer_to(action, payload);
            async move {
                let (status, body) = answer.await;
                (status, serde_json::from_slice(&body).expect("routing response JSON"))
            }
        }
        /// As [`Self::answer_to`], for an answer that is no JSON.
        fn raw_answer_to(&self, action: &str, payload: Value) -> impl Future<Output = (StatusCode, Vec<u8>)> + Send + 'static {
            let router = self.router.clone();
            let request = Request::post(format!("/operator-chat/routing/{action}"))
                .header("content-type", "application/json")
                .header("x-hsk-session-token", &self.seeded.authority.identity.session_token)
                .header("x-hsk-channel-binding-token", &self.channel.token)
                .body(Body::from(payload.to_string())).expect("routing request");
            async move {
                let response = Box::pin(router.oneshot(request)).await.expect("dispatch the mounted routing route");
                let status = response.status();
                let body = to_bytes(response.into_body(), 4 * 1024 * 1024).await.expect("bounded routing response");
                (status, body.to_vec())
            }
        }
        async fn dispatch_plan(&self, action: &str, plan: &StagePlan) -> ModelLaneRoutingDispatchBatch {
            dispatched(self.post(action, serde_json::to_value(&plan.request).expect("routing request JSON")).await)
        }
        async fn dispatch(&self, action: &str) -> ModelLaneRoutingDispatchBatch {
            self.dispatch_plan(action, &self.plan).await
        }

        /// Stores `revision` 1 (scheduled), 2 (claimed by a stopped worker whose lease has ended) or 3 (cancelled,
        /// while the execution stays running), with the launch identity of the plan.
        async fn store_revision(&self, revision: u64) {
            let (kind, action, status, lease) = match revision {
                1 => (ModelLaneRoutingStageStateKind::Scheduled, "initial", "pending", None),
                2 => (ModelLaneRoutingStageStateKind::Claimed, "claim", "claimed",
                    Some(("stopped-worker", "stopped-fence", now_ms() - 1_000))),
                3 => (ModelLaneRoutingStageStateKind::Cancelled, "cancel", "cancelled", None),
                other => panic!("unplanned revision {other}"),
            };
            self.store_stage(STAGE_ID, 1, revision, (kind, action, status, lease)).await;
        }
        /// Stores `revision` with attempt `number` of the model stage `stage_id`, the only stage so far.
        async fn store_stage(&self, stage_id: &str, number: u32, revision: u64,
            (kind, action, status, lease): (ModelLaneRoutingStageStateKind, &str, &str, Option<(&str, &str, u64)>)) {
            let (mut next, mut attempt) = self.seeded.projection(revision, kind, lease);
            let planned = self.plan.selection.inner.routing_launch_plan.iter().find(|stage| stage.stage_id == stage_id)
                .expect("the planned stage");
            attempt.stage_id = stage_id.into();
            attempt.attempt = number;
            attempt.dispatch_target = planned.dispatch_target;
            attempt.expected_lane_id = planned.lane_id.clone().expect("the planned lane");
            attempt.expected_model_id = planned.model_id.clone().expect("the planned model");
            attempt.expected_provider = planned.provider;
            attempt.lane_id = None;
            next.authority = self.plan.request.authority.clone();
            if planned.dispatch_target == ModelLaneRoutingDispatchTarget::CloudModel {
                attempt.authority_ref = next.authority.cloud_consent_receipt_ref.clone();
            }
            next.initial_input_sha256 = Some(self.plan.request.context.initial_input_sha256.clone());
            next.stages = BTreeMap::from([(stage_id.to_owned(), attempt.clone())]);
            let events = required_events(&next, &attempt, action, status);
            self.seeded.commit(revision - 1, status, (next, attempt, events)).await
                .unwrap_or_else(|error| panic!("store routing revision {revision}: {error}"));
        }
        /// Stores the revision after `execution`, see [`one_later`].
        async fn store_next(&self, name: &str, execution: &ModelLaneRoutingExecutionState,
            status: ModelLaneRoutingExecutionStatus, stage: ModelLaneRoutingStageState) -> ModelLaneRoutingExecutionState {
            let (commit, outbox) = one_later(execution, status, stage);
            self.seeded.commit(execution.revision, outbox, commit).await.unwrap_or_else(|error| panic!("{name}: {error}"))
        }
        /// The permission of the execution row refuses `commit`, and no routing row changes.
        async fn assert_write_refused(&self, name: &str, (commit, outbox): (RoutingCommit, &'static str)) {
            let before = self.seeded.stored().await;
            let refused = self.seeded.commit(commit.0.revision - 1, outbox, commit).await.expect_err(name);
            assert!(refused.to_string().contains(NO_EXECUTION_ROW), "{name}: {refused}");
            assert_eq!(self.seeded.stored().await, before, "{name}");
        }
        /// Stores the execution with its scheduled first stage and runs only the first wave, which is a recovery. A
        /// lifecycle request would go on with the next wave.
        async fn first_wave(&self) -> ModelLaneRoutingDispatchBatch {
            let first = self.plan.selection.inner.routing_launch_plan[0].stage_id.as_str();
            self.store_stage(first, 1, 1, (ModelLaneRoutingStageStateKind::Scheduled, "initial", "pending", None)).await;
            self.dispatch("recover").await
        }
        /// Stores the revisions 1 to 8: three attempts of `stage_id`, each claimed by a worker that stopped and whose
        /// lease has ended, and the recovery of the first two.
        async fn store_three_expired_attempts(&self, stage_id: &str) {
            use ModelLaneRoutingStageStateKind as State;
            for number in 1..=3u32 {
                let (scheduled, action) = (u64::from(number) * 3 - 2, if number == 1 { "initial" } else { "recover" });
                self.store_stage(stage_id, number, scheduled, (State::Scheduled, action, "pending", None)).await;
                let fence = format!("stopped-fence-{number}");
                self.store_stage(stage_id, number, scheduled + 1, (State::Claimed, "claim", "claimed",
                    Some(("stopped-worker", fence.as_str(), now_ms() - 1_000)))).await;
                if number < 3 {
                    self.store_stage(stage_id, number, scheduled + 2, (State::Compensated, "compensate", "compensated", None)).await;
                }
            }
        }
        /// The execution as its receipt of `revision` holds it, read as root.
        async fn recorded_execution(&self, revision: u64) -> Value {
            let inspector = self.seeded.authority.storage.test_inspector();
            let table = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
            let field = |name: &str| table.field(name).expect("cataloged field");
            let mut recorded: Vec<_> = inspector.project(&table, &[field("aggregate_type"), field("payload")], RowFilter::FieldEquals {
                field: field("session_run_id"), value: self.seeded.execution_id.as_str().into(),
            }).await.expect("read the routing receipts as root").into_iter()
                .filter(|row| row.values["aggregate_type"] == "model_lane_routing_execution")
                .map(|row| row.values["payload"]["record"].clone())
                .filter(|record| record["revision"].as_u64() == Some(revision)).collect();
            assert_eq!(recorded.len(), 1, "one receipt of revision {revision}");
            recorded.remove(0)
        }

        /// The lane that a launch of the stage stores, built by the code of that launch. No process belongs to it.
        fn launched_lane(&self, stage_id: &str) -> NewModelLane {
            let teardown: SessionTeardown = Arc::new(|| Box::pin(async { Ok(()) }));
            let loaded = ModelId::new_v7();
            let stopped = LiveSession::new(Arc::new(LocalRuntime::new(loaded, End::AtOnce, Arc::default())), loaded,
                CancellationToken::new(), teardown, ProcessOwnershipRecordId::new_v7(), 61_999);
            self.service.routing_stage_lane_for_test(&self.plan.request, &self.plan.run,
                &self.plan.selection.inner.routing_launch_plan, stage_id, &stopped).expect("the lane of a launch")
        }
        async fn store_cancelled(&self, lane: NewModelLane) -> ModelLaneRecord {
            let lane_id = lane.lane_id.clone();
            let ended = signed_in(&self.seeded.authority, ResourceAction::Create, async {
                self.seeded.store.record_lane(lane).await?;
                self.seeded.store.record_lane_terminal_status(&lane_id, ModelLaneStatus::Cancelled, "worker stopped").await
            }).await.expect("store the ended first generation");
            assert_eq!((ended.status.clone(), ended.restart_generation), (ModelLaneStatus::Cancelled, 0));
            ended
        }
        /// The stage lane of the first attempt, ended by the stopped worker.
        async fn store_cancelled_first_generation(&self) -> ModelLaneRecord {
            self.store_cancelled(self.launched_lane(STAGE_ID)).await
        }
        /// The same for the BYOK stage of a debate, after its projection plan and consent.
        async fn store_ended_cloud_lane(&self) -> ModelLaneRecord {
            let lane = self.launched_lane(DEBATE_CLOUD);
            self.seeded.authority.record_consent_for(&lane).await.expect("store the consent for the cloud lane");
            self.store_cancelled(lane).await
        }

        fn payload(&self) -> Value { serde_json::to_value(&self.plan.request).expect("routing request JSON") }
        async fn stored_stage(&self, stage_id: &str) -> ModelLaneRoutingStageState {
            self.seeded.snapshot().await.expect("the stored execution").stages[stage_id].clone()
        }
        async fn stored_lease_of(&self, stage_id: &str) -> u64 {
            self.stored_stage(stage_id).await.lease_expires_at_unix_ms.expect("the lease of an active stage")
        }
        /// Returns after the stored lease of the stage has ended.
        async fn pass_lease_of(&self, stage_id: &str) {
            let started = Instant::now();
            while now_ms() <= self.stored_lease_of(stage_id).await {
                assert!(started.elapsed() < Duration::from_secs(90), "nothing renews the lease of {stage_id}");
                sleep(Duration::from_millis(500)).await;
            }
        }
        /// Holds the start of the session of `stage_id`, one of the two root stages of a debate, after the renewal
        /// of its lease. Armed at once; the future ends when that stage is held, and gives its release. The other
        /// stage goes on.
        fn hold_spawn_of<'a>(&'a self, stage_id: &'a str) -> impl Future<Output = Arc<Notify>> + 'a {
            let at_spawn = move || {
                let hold = Hold::default();
                self.coordinator.set_routing_before_pending_registration_pause_for_test(hold.arrived.clone(), hold.release.clone());
                hold
            };
            // The first stage takes the hold at the intent, so the other one takes that at the spawn.
            let (intent, spawn) = (Hold::default(), at_spawn());
            self.coordinator.set_routing_after_launch_intent_pause_for_test(intent.arrived.clone(), intent.release.clone());
            async move {
                intent.reached("launch intent").await;
                spawn.reached("session start").await;
                let renewed = |stage: &ModelLaneRoutingStageState| stage.detail.as_deref() == Some("lease heartbeat");
                let execution = self.seeded.snapshot().await.expect("the stored execution");
                assert_eq!(execution.stages.values().filter(|&stage| renewed(stage)).count(), 1, "only one stage is at its start");
                if renewed(&execution.stages[stage_id]) {
                    intent.release.notify_one();
                    return spawn.release;
                }
                let wanted = at_spawn();
                intent.release.notify_one();
                wanted.reached("session start").await;
                spawn.release.notify_one();
                wanted.release
            }
        }
        async fn wait_for_generation(&self) {
            timeout(Duration::from_secs(60), self.probe.generating.notified()).await.expect("the model generates");
        }
        /// Waits until the only running session generates for `stage_id` and has just renewed its lease, so that
        /// no renewal meets a change that the test makes next.
        async fn wait_for_generation_of(&self, stage_id: &str) {
            self.wait_for_generation().await;
            timeout(Duration::from_secs(60), async {
                loop {
                    let stage = self.stored_stage(stage_id).await;
                    if stage.state == ModelLaneRoutingStageStateKind::InFlight && stage.instance_id.is_some()
                        && stage.detail.as_deref() == Some("lease heartbeat") { break; }
                    sleep(Duration::from_millis(100)).await;
                }
            }).await.expect("the generating stage renews its lease");
            assert_eq!(self.coordinator.live_session_count(), 1, "one session runs");
        }
        /// A held stage can still be launched.
        async fn assert_lease_of(&self, stage_id: &str) {
            assert!(now_ms() < self.stored_lease_of(stage_id).await,
                "the test needs the other stage to generate within the 30 s lease of the held one: this machine was too slow");
        }
        /// The error of a refused lifecycle request. The route answers every such error with the same body.
        async fn lifecycle_error(&self) -> String {
            signed_in(&self.seeded.authority, ResourceAction::Create, async {
                Ok(Box::pin(self.service.execute_routing_lifecycle(self.plan.request.clone())).await)
            }).await.expect("authorize the lifecycle").expect_err("the lifecycle fails").to_string()
        }
        /// The same for a refused recovery.
        async fn recovery_error(&self) -> String {
            signed_in(&self.seeded.authority, ResourceAction::Update, async {
                Ok(Box::pin(self.service.recover_routing_lifecycle(self.plan.request.clone())).await)
            }).await.expect("authorize the recovery").expect_err("the recovery fails").to_string()
        }
        /// The model selection of the requested stage.
        fn selection_mut(&mut self, stage_id: &str) -> &mut OperatorChatSelection {
            self.plan.request.stages.iter_mut().find(|stage| stage.stage_id == stage_id)
                .and_then(|stage| stage.selection.as_mut()).expect("the model selection of the stage")
        }
        /// Selects the same plan by another decision, with `models` as its `routing_stage_models`.
        async fn select_again(&mut self, models: Option<Value>) {
            let mut changed = self.plan.selection.inner.clone();
            changed.decision_id.push_str("-again");
            changed.idempotency_key.push_str("-again");
            let diagnostics = changed.diagnostic_payload.as_object_mut().expect("the diagnostics of the decision");
            assert!(diagnostics.remove("routing_stage_models").is_some(), "the first decision names its models");
            if let Some(models) = models { diagnostics.insert("routing_stage_models".into(), models); }
            let selection = self.seeded.authority.seed_selecting_decision(changed).await;
            self.plan.request.selecting_decision_id = selection.decision_id.clone();
            self.plan.selection = selection.clone();
            self.seeded.selection = selection;
        }
        /// A recovery that asks for one of `models` (stage, model and CLI provider) claims nothing, starts nothing and
        /// leaves the stored execution with its revision as it is.
        async fn assert_other_models_refused(&mut self, models: &[(&str, &str, Option<&str>)]) {
            let (planned, before) = (self.plan.request.stages.clone(), self.seeded.snapshot().await);
            assert!(before.is_some(), "the execution is stored");
            let loads = self.probe.instances.lock().expect("instance probe").len();
            for &(stage_id, model, cli) in models {
                let selection = self.selection_mut(stage_id);
                selection.model_id = model.into();
                selection.cli_provider = cli.map(Into::into);
                let error = self.recovery_error().await;
                assert!(error.contains(&format!("routing stage {stage_id} would launch ")), "{model} {cli:?}: {error}");
                assert_eq!(self.seeded.snapshot().await, before, "{stage_id}: {model} {cli:?}");
                assert_eq!(self.probe.instances.lock().expect("instance probe").len(), loads, "no call of the factory");
                assert_eq!(self.coordinator.live_session_count(), 0);
                self.plan.request.stages = planned.clone();
            }
        }
        /// What the launch intent of `stage_id`, stored as `revision`, says about the model.
        async fn launched_model(&self, stage_id: &str, revision: u64) -> String {
            let recorded = self.recorded_execution(revision).await;
            let detail = recorded["stages"][stage_id]["detail"].as_str().expect("the detail of the launch");
            assert!(detail.starts_with("launch_intent "), "{detail}");
            detail.split_once(" uses=").expect("the launch names its model").1.to_owned()
        }
        /// Cancels the running execution `left`, whose stages have all ended. Only the execution changes. Nothing
        /// starts later. Returns what is stored.
        async fn assert_cancel_ends(&self, left: &ModelLaneRoutingExecutionState) -> ModelLaneRoutingExecutionState {
            const OUTBOX: &str = "model_lane_routing_outbox";
            assert_eq!(left.status, ModelLaneRoutingExecutionStatus::Running);
            let commands = self.seeded.rows(OUTBOX).await;
            let (status, cancelled) = self.post("cancel",
                json!({ "execution_id": self.plan.request.execution_id, "reason": "operator stop" })).await;
            assert_eq!(status, StatusCode::OK, "{cancelled}");
            let ended = self.seeded.snapshot().await.expect("the stored execution");
            assert_eq!(serde_json::from_value::<ModelLaneRoutingExecutionState>(cancelled).expect("typed cancelled execution"), ended);
            assert_eq!((ended.status, ended.cancel_reason.as_deref(), ended.revision),
                (ModelLaneRoutingExecutionStatus::Cancelled, Some("operator stop"), left.revision + 1));
            let content = |execution: &ModelLaneRoutingExecutionState| execution.stages.values().map(without_receipt).collect::<Vec<_>>();
            assert_eq!(content(&ended), content(left));
            assert_eq!(self.seeded.rows(OUTBOX).await, commands, "the cancel adds no command");

            let recovered = self.dispatch("recover").await;
            assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
            assert_eq!(recovered.execution, ended);
            assert_eq!(self.seeded.snapshot().await.as_ref(), Some(&ended));
            assert_eq!(self.seeded.rows(OUTBOX).await, commands, "the recovery adds no command");
            ended
        }
        /// Waits until one of two sessions has ended.
        async fn wait_for_one_end(&self) {
            timeout(Duration::from_secs(60), async {
                while self.probe.unloads.load(Ordering::SeqCst) != 1 || self.coordinator.live_session_count() != 1 {
                    sleep(Duration::from_millis(100)).await;
                }
            }).await.expect("one session ends and the other one stays");
        }
        /// The stage still renews its lease some time after the call.
        async fn assert_runs_on(&self, stage_id: &str) {
            sleep(Duration::from_secs(2)).await;
            let (started, lease) = (Instant::now(), self.stored_lease_of(stage_id).await);
            while self.stored_lease_of(stage_id).await <= lease {
                assert!(started.elapsed() < Duration::from_secs(25), "{stage_id} renews its lease");
                sleep(Duration::from_millis(500)).await;
            }
        }
        /// `started` sessions were started and are over, and each of `lanes` names a process of its own.
        async fn assert_lanes(&self, started: usize, lanes: &[(&str, ModelLaneStatus, i64)]) {
            assert_eq!((self.coordinator.live_session_count(), self.probe.unloads.load(Ordering::SeqCst)), (0, started));
            let mut processes: Vec<_> = self.probe.processes.lock().expect("process probe").iter()
                .map(|process| Some(format!("process-ledger://{process}"))).collect();
            assert_eq!(processes.len(), started);
            let replay = self.plan.replay(&self.seeded.authority).await;
            for (lane_id, status, generation) in lanes {
                let lane = replay.lanes.iter().find(|lane| lane.lane_id == *lane_id).expect("the replay shows the stage lane");
                assert_eq!((&lane.status, lane.restart_generation), (status, *generation), "{lane_id}");
                let own = processes.iter().position(|process| process == &lane.process_ownership_ref)
                    .expect("the lane names a started process of its own");
                processes.remove(own);
            }
        }
        /// The next recovery runs the join of a debate whose two model stages have succeeded and whose lanes have
        /// ended. It writes an artifact and no message.
        async fn assert_join_completes(&self) {
            let batch = self.dispatch("recover").await;
            assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
                [(DEBATE_JOIN, ModelLaneRoutingStageStateKind::Joined)], "{:?}", batch.dispatched);
            assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
            assert_eq!(self.seeded.snapshot().await.expect("the stored execution"), batch.execution);
            let stages = &batch.execution.stages;
            let join = &stages[DEBATE_JOIN];
            assert!(join.output_ref.is_some() && join.output_message_ref.is_none(), "{join:?}");
            let output = &join.output_payload.as_ref().expect("join output")["typed_output"];
            assert_eq!(stages[DEBATE_CLOUD].output_payload.as_ref().expect("CLI output")["typed_output"]["proposal"], CLI_OUTPUT);
            assert_eq!((&output["decision"], &output["selected_output"]), (&json!("selected_canonical_candidate"), &json!(OUTPUT)));
            assert_eq!(output["selected_output_ref"].as_str(), stages[DEBATE_LOCAL].output_ref.as_deref());
            let mut sources = [DEBATE_CLOUD, DEBATE_LOCAL].map(|stage| stages[stage].output_ref.clone().expect("stage output reference"));
            let mut joined: Vec<String> = serde_json::from_value(output["predecessor_refs"].clone()).expect("joined references");
            sources.sort();
            joined.sort();
            assert_eq!(joined, sources);
            // The join takes the lane of the first stage, by id, whose output it reads as its source.
            let source = stages.values().find(|stage| stage.lane_id.is_some()
                && stage.output_ref.as_ref().is_some_and(|output| join.input_refs.contains(output))).expect("the source stage");
            assert_eq!(source.lane_id.as_deref(), Some(self.plan.lane_of(DEBATE_CLOUD)));
        }

        /// The input that the latest generation got.
        fn latest_input(&self) -> Value {
            let prompts = self.probe.prompts.lock().expect("prompt probe");
            let prompt = prompts.last().expect("a generation");
            // The input is one JSON value, followed by the instruction of the stage.
            serde_json::Deserializer::from_str(prompt).into_iter::<Value>().next()
                .expect("the stage input").expect("stage input JSON")
        }
        /// The latest generation got the stored output of the stage `before` as its only predecessor output.
        fn assert_latest_input(&self, before: &ModelLaneRoutingStageState) {
            let input = self.latest_input();
            let outputs = input["predecessor_outputs"].as_array().expect("predecessor outputs");
            assert_eq!(outputs.len(), 1, "{input}");
            assert_eq!(outputs[0]["stage_id"], json!(before.stage_id));
            assert_eq!(outputs[0]["output_ref"], json!(before.output_ref));
            assert_eq!(outputs[0]["output_sha256"], json!(before.output_sha256));
            assert_eq!(outputs[0]["payload"]["typed_output"],
                before.output_payload.as_ref().expect("predecessor output")["typed_output"]);
        }
        async fn stage_lane(&self) -> ModelLaneRecord {
            self.plan.replay(&self.seeded.authority).await.lanes.into_iter()
                .find(|lane| lane.lane_id == self.plan.lane_id).expect("the replay shows the stage lane")
        }
        /// The stage lane is the restart of `first`: another session and load of the same planned model.
        async fn assert_restart_of(&self, first: &ModelLaneRecord) {
            let lane = self.stage_lane().await;
            assert_eq!((first.restart_generation, lane.restart_generation), (0, 1));
            let planned = format!("swarm-session:{}#", self.plan.model_id);
            assert!(first.session_id.starts_with(&planned) && lane.session_id.starts_with(&planned),
                "{} {}", first.session_id, lane.session_id);
            assert_ne!(first.session_id, lane.session_id);
            assert_ne!(first.model_id, lane.model_id, "every load has its own id");
            assert_ne!(first.process_ownership_ref, lane.process_ownership_ref);
        }

        /// The stage returned the output of the runtime, and the replay holds the message for it.
        async fn assert_output(&self, plan: &StagePlan, batch: &ModelLaneRoutingDispatchBatch, stage_id: &str) {
            let stage = &batch.execution.stages[stage_id];
            assert_eq!(stage.state, ModelLaneRoutingStageStateKind::Succeeded, "{:?}", stage.detail);
            assert_eq!(stage.output_payload.as_ref().expect("stage output")["typed_output"]["proposal"], OUTPUT);
            let reference = stage.output_ref.as_ref().expect("stage output reference");
            assert!(plan.replay(&self.seeded.authority).await.messages.iter().any(|message| &message.payload_ref == reference
                && message.from_lane_id == plan.lane_id), "the replay holds the stage output message");
        }

        /// Every session of `plans` was started once and is over: no slot, runtime unloaded, and the lane in the
        /// replay with its own process. `finish` checks the stored STOP, after the writer has flushed.
        async fn assert_ended(&self, plans: &[&StagePlan], status: ModelLaneStatus, generation: i64) {
            assert_eq!(self.coordinator.live_session_count(), 0, "the session slot is free");
            assert_eq!(self.probe.unloads.load(Ordering::SeqCst), plans.len(), "every runtime was unloaded once");
            let mut processes: Vec<_> = self.probe.processes.lock().expect("process probe").iter()
                .map(|process| Some(format!("process-ledger://{process}"))).collect();
            for plan in plans {
                let replay = plan.replay(&self.seeded.authority).await;
                let lane = replay.lanes.iter().find(|lane| lane.lane_id == plan.lane_id).expect("the replay shows the stage lane");
                assert_eq!((&lane.status, lane.restart_generation), (&status, generation));
                let own = processes.iter().position(|process| process == &lane.process_ownership_ref)
                    .expect("the lane names a started process of its own");
                processes.remove(own);
            }
            assert!(processes.is_empty(), "no other process was started: {processes:?}");
        }

        /// Stores the run of the plan with another trace, as the owner of the database: its receipt carries the changed
        /// record with the right hash. An event of the schema refuses the update of a run, so the row is created again.
        async fn store_run_with_another_trace(&self) {
            const OTHER_TRACE: &str = "another-trace";
            let storage = &self.seeded.authority.storage;
            let (inspector, mutator) = (storage.test_inspector(), storage.test_mutator());
            let authority = inspector.table_selector("model_lane_authority").await.expect("select the ModelLane authority");
            let ledger = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
            let columns = ["record_kind", "aggregate_id", "run_id", "idempotency_key", "record_json", "search_terms", "event_id",
                "event_seq", "event_stream_version", "transaction_seq", "owner_account_id", "actor_principal_id",
                "authenticated_session_id", "access_space_id", "workspace_id"]
                .map(|name| authority.field(name).expect("cataloged field"));
            let mut run = inspector.project(&authority, &columns, RowFilter::FieldEquals {
                field: authority.field("aggregate_id").expect("cataloged field"), value: self.plan.run.run_id.as_str().into(),
            }).await.expect("read the run as root").into_iter()
                .find(|row| row.values["record_kind"] == "run").expect("the stored run");
            let key = run.record_id.key_string().expect("run key").to_owned();
            let event_id = self.plan.run.event_ledger_event_id.as_str();
            assert_eq!(run.values["event_id"], event_id);

            let mut record: Value = serde_json::from_str(run.values["record_json"].as_str().expect("record text")).expect("record JSON");
            assert_eq!(record["trace_id"], json!(self.plan.selection.trace_id));
            record["trace_id"] = OTHER_TRACE.into();
            run.values.insert("record_json".into(), record.to_string().into());

            let payload_field = ledger.field("payload").expect("cataloged field");
            let mut payload = inspector.project(&ledger, &[payload_field.clone()], RowFilter::IdEquals(event_id.to_owned())).await
                .expect("read the receipt of the run as root").remove(0).values["payload"].clone();
            let mut body: Value = serde_json::from_str(payload["event_payload_json"].as_str().expect("payload text")).expect("payload JSON");
            body["record"] = record;
            let body = body.to_string();
            let hash = hex::encode(Sha256::digest(&body));
            payload["event_payload_json"] = body.into();
            mutator.update_row(&ledger, event_id, &[
                TestFieldMutation::new(payload_field, TestMutationValue::json(payload)),
                TestFieldMutation::new(ledger.field("payload_hash").expect("cataloged field"), TestMutationValue::string(hash)),
            ]).await.expect("change the receipt of the run");

            let mut row: Vec<_> = columns.into_iter().map(|column| {
                let value = TestMutationValue::json(run.values[column.name()].clone());
                TestFieldMutation::new(column, value)
            }).collect();
            row.push(TestFieldMutation::new(authority.field("event_ledger_event_id").expect("cataloged field"),
                TestMutationValue::record(&ledger, event_id)));
            mutator.delete_row(&authority, key.as_str()).await.expect("remove the row of the run");
            mutator.create_row(&authority, key.as_str(), &row).await.expect("create the changed row of the run");
        }

        /// A second login on the same database, with grants of its own.
        async fn another_login(&self) -> AuthenticatedModelLaneFixture {
            AuthenticatedModelLaneFixture::create(self.seeded.isolated.storage(), "unrelated", &[]).await
                .expect("a second login with its own workspace")
        }
        /// Revokes a grant of `other`, which has to wait for the authority publication lock.
        async fn revoke_grant_of(&self, other: &AuthenticatedModelLaneFixture) {
            let grant = workspace_decision(other, ResourceAction::Read).await.grant_id;
            timeout(PUBLICATION, self.seeded.authority.storage.revoke_grant(&grant)).await
                .expect("a grant change does not wait for the stage").expect("revoke the unrelated grant");
        }
        /// As [`Self::revoke_grant_of`], for the session of `other`.
        async fn revoke_session_of(&self, other: &AuthenticatedModelLaneFixture) {
            timeout(PUBLICATION, self.seeded.authority.storage.revoke_session(&other.identity.session_id)).await
                .expect("a session change does not wait for the stage").expect("revoke the unrelated session");
        }
        /// The statuses of all stored rows of the stage lane, read as root.
        async fn stored_lane_statuses(&self) -> Vec<ModelLaneStatus> {
            let inspector = self.seeded.authority.storage.test_inspector();
            let table = inspector.table_selector("model_lane_authority").await.expect("select the ModelLane authority");
            let field = |name: &str| table.field(name).expect("cataloged field");
            inspector.project(&table, &[field("record_kind"), field("record_json")], RowFilter::FieldEquals {
                field: field("aggregate_id"), value: self.plan.lane_id.as_str().into(),
            }).await.expect("read the lane as root").into_iter()
                .filter(|row| row.values["record_kind"] == "lane")
                .map(|row| {
                    let record: Value = serde_json::from_str(row.values["record_json"].as_str().expect("record text"))
                        .expect("record JSON");
                    serde_json::from_value(record["status"].clone()).expect("lane status")
                }).collect()
        }
        /// The numbers of all stored messages and artifacts, read as root.
        async fn stored_messages_and_artifacts(&self) -> [u64; 2] {
            let inspector = self.seeded.authority.storage.test_inspector();
            let table = inspector.table_selector("model_lane_authority").await.expect("select the ModelLane authority");
            let mut counts = [0; 2];
            for (count, kind) in counts.iter_mut().zip(["message", "context_artifact"]) {
                *count = inspector.row_count(&table, RowFilter::FieldEquals {
                    field: table.field("record_kind").expect("cataloged field"), value: kind.into(),
                }).await.expect("count the records as root");
            }
            counts
        }
        async fn lane_events(&self) -> Vec<[Value; 5]> { self.lane_events_of(&self.plan.lane_id).await }
        /// Every stored event of a lane in order, read as root: sequence, id, type, grant and payload hash.
        async fn lane_events_of(&self, lane_id: &str) -> Vec<[Value; 5]> {
            const FIELDS: [&str; 5] = ["event_sequence", "event_id", "event_type", "authority_grant_id", "payload_hash"];
            let inspector = self.seeded.authority.storage.test_inspector();
            let table = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
            let field = |name: &str| table.field(name).expect("cataloged field");
            let mut selected = FIELDS.map(field).to_vec();
            selected.push(field("aggregate_type"));
            let mut events: Vec<_> = inspector.project(&table, &selected, RowFilter::FieldEquals {
                field: field("aggregate_id"), value: lane_id.into(),
            }).await.expect("read the lane events as root").into_iter()
                .filter(|row| row.values["aggregate_type"] == "lane")
                .map(|row| FIELDS.map(|name| row.values[name].clone())).collect();
            events.sort_by_key(|event| event[0].as_i64().expect("event sequence"));
            events
        }
        /// The stage lane has `count` events, and each one names `grant`.
        async fn assert_lane_events_name(&self, grant: &str, count: usize) {
            let events = self.lane_events().await;
            assert_eq!(events.len(), count, "{events:?}");
            assert!(events.iter().all(|event| event[3].as_str().is_some_and(|named| named.contains(grant))), "{events:?}");
        }
        fn assert_factory_not_called(&self) {
            assert!(self.probe.instances.lock().expect("instance probe").is_empty(), "the factory was not called");
        }
        /// A refused lifecycle request stored no execution and started no session.
        async fn assert_nothing_started(&self) {
            self.seeded.assert_rows(&[("model_lane_routing_execution", 0), ("model_lane_routing_stage_attempt", 0),
                ("model_lane_routing_outbox", 0)]).await;
            self.assert_factory_not_called();
            assert_eq!(self.coordinator.live_session_count(), 0);
        }
        /// Executes the local-first plan, cancels it over HTTP when its stage reaches `hold`, and lets the stage go on
        /// after the answer. Stage and execution end with that cancel. Returns what is stored.
        async fn cancel_at(&self, hold: &Hold, step: &str) -> ModelLaneRoutingExecutionState {
            let cancel = async {
                hold.reached(step).await;
                let (status, body) = self.post("cancel",
                    json!({ "execution_id": self.plan.request.execution_id, "reason": "operator stop" })).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                hold.release.notify_one();
                serde_json::from_value::<ModelLaneRoutingExecutionState>(body).expect("typed cancelled execution")
            };
            let (response, cancelled) = tokio::join!(self.post("lifecycle", self.payload()), cancel);
            let batch = dispatched(response);
            assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
                [(STAGE_ID, ModelLaneRoutingStageStateKind::Cancelled)], "{step}");
            assert_eq!((cancelled.status, cancelled.cancel_reason.as_deref()),
                (ModelLaneRoutingExecutionStatus::Cancelled, Some("operator stop")), "{step}");
            assert_eq!(batch.execution, cancelled, "{step}");
            assert_eq!(self.seeded.snapshot().await.as_ref(), Some(&cancelled), "{step}");
            cancelled
        }
        /// Read as root: the local stage has the attempts 1 to `attempts`, and no other stage of the execution has
        /// an attempt or a lane.
        async fn assert_only_local_attempts(&self, attempts: u64) {
            let inspector = self.seeded.authority.storage.test_inspector();
            let table = inspector.table_selector("model_lane_routing_stage_attempt").await.expect("select the stage attempts");
            let field = |name: &str| table.field(name).expect("cataloged field");
            let mut stored: Vec<_> = inspector.project(&table, &[field("stage_id"), field("attempt")], RowFilter::All).await
                .expect("read the attempts as root").into_iter()
                .map(|row| (row.values["stage_id"].as_str().expect("stage id").to_owned(),
                    row.values["attempt"].as_u64().expect("attempt number"))).collect();
            stored.sort();
            assert_eq!(stored, (1..=attempts).map(|attempt| (STAGE_ID.to_owned(), attempt)).collect::<Vec<_>>());
            for planned in &self.plan.selection.inner.routing_launch_plan {
                let Some(lane_id) = planned.lane_id.as_ref().filter(|_| planned.stage_id != STAGE_ID) else { continue };
                assert!(!field_value_exists(&inspector, "model_lane_authority", "aggregate_id", lane_id).await,
                    "{} has no lane", planned.stage_id);
            }
        }
        /// Read as root: the first attempt of the local stage was taken back and holds no claim. `left` is how its worker
        /// left it. The second attempt had another fence, as its claim was recorded.
        async fn assert_first_attempt_compensated(&self, left: &ModelLaneRoutingStageState) {
            let inspector = self.seeded.authority.storage.test_inspector();
            let table = inspector.table_selector("model_lane_routing_stage_attempt").await.expect("select the stage attempts");
            let fields = ["attempt", "state", "lease_owner", "fencing_token", "lease_expires_at_unix_ms"]
                .map(|name| table.field(name).expect("cataloged field"));
            let rows = inspector.project(&table, &fields, RowFilter::All).await.expect("read the attempts as root");
            let first = rows.iter().find(|row| row.values["attempt"].as_u64() == Some(1)).expect("the first attempt");
            assert_eq!(first.values["state"].as_str(), Some("compensated"));
            assert!(["lease_owner", "fencing_token", "lease_expires_at_unix_ms"].iter().all(|name| first.values[*name].is_null()),
                "{:?}", first.values);

            let ledger = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
            let field = |name: &str| ledger.field(name).expect("cataloged field");
            let fences: Vec<Value> = inspector.project(&ledger, &[field("payload")], RowFilter::FieldEquals {
                field: field("aggregate_id"), value: format!("{}:{STAGE_ID}:2", self.seeded.execution_id).as_str().into(),
            }).await.expect("read the receipts of the second attempt as root").into_iter()
                .map(|row| row.values["payload"]["record"]["fencing_token"].clone()).filter(|fence| !fence.is_null()).collect();
            assert!(left.fencing_token.is_some() && !fences.is_empty(), "{left:?}");
            assert!(fences.iter().all(|fence| fence.as_str() != left.fencing_token.as_deref()), "the second attempt has its own fence");
        }
        /// The stored request of the waiting stage links the span of the output that it asks about, names its schema and
        /// claims no change of a document.
        async fn assert_authority_request(&self, execution: &ModelLaneRoutingExecutionState, source: &str, waiting: &str) {
            let messages = self.plan.replay(&self.seeded.authority).await.messages;
            let named = |reference: &Option<String>| messages.iter().find(|message| Some(&message.message_id) == reference.as_ref())
                .unwrap_or_else(|| panic!("the replay holds {reference:?}"));
            let request = named(&execution.stages[waiting].authority_request_message_ref);
            let output = named(&execution.stages[source].output_message_ref);
            assert_eq!(request.linked_span_contexts, [output.message_span_id.clone()]);
            assert_eq!(request.diagnostic_payload["schema_id"], json!("hsk.model_lane_routing_authority_request@1"));
            for (field, value) in [("proposal_ref", &request.proposal_ref), ("crdt_update_ref", &request.crdt_update_ref),
                ("crdt_base_snapshot_ref", &request.crdt_base_snapshot_ref),
                ("crdt_state_vector", &request.crdt_state_vector), ("crdt_proposal_ref", &request.crdt_proposal_ref),
                ("crdt_stale_base_ref", &request.crdt_stale_base_ref)] {
                assert_eq!(value.as_deref(), None, "{field}");
            }
        }
        /// The approval that the operator gives to the request of the waiting decision stage.
        async fn operator_answer(&self, label: &str, execution: &ModelLaneRoutingExecutionState) -> NewModelLaneMessage {
            const DECISION: &str = "operator-decision";
            let seeded = &self.seeded;
            let waiting = &execution.stages[DECISION];
            let messages = self.plan.replay(&seeded.authority).await.messages;
            let request = messages.iter().find(|message| Some(&message.message_id) == waiting.authority_request_message_ref.as_ref())
                .expect("the replay holds the operator request");
            let input = messages.iter().find(|message| self.plan.request.context.initial_input_ref
                == format!("model-lane-message://{}", message.message_id)).expect("the replay holds the input");

            let mut response = run_message(&self.plan.run, label, "decision");
            response.from_lane_id = waiting.lane_id.clone().expect("operator lane");
            response.kind = ModelLaneMessageKind::Status;
            response.authority = ModelLaneAuthority::OperatorDecision;
            response.operator_decision_ref = self.plan.selection.operator_authority_ref.clone();
            // The approved artifact is the input.
            response.payload_ref = input.payload_ref.clone(); response.payload_sha256 = input.payload_sha256.clone();
            response.parent_span_id = Some(request.message_span_id.clone());
            response.linked_span_contexts = vec![request.message_span_id.clone()];
            let routing = response.routing.as_mut().expect("message routing");
            routing.correlation_id = request.routing.as_ref().expect("request routing").correlation_id.clone();
            routing.requires_ack = false; routing.ack_for = Some(request.message_id.clone());
            response.diagnostic_payload = json!({ "execution_id": seeded.execution_id, "stage_id": DECISION });
            response
        }
        /// Stores that approval. Returns it with the payload that acknowledges the stage with it.
        async fn record_operator_answer(&self, label: &str, execution: &ModelLaneRoutingExecutionState)
            -> (ModelLaneMessageRecord, Value) {
            const DECISION: &str = "operator-decision";
            let seeded = &self.seeded;
            let response = self.operator_answer(label, execution).await;
            let response = signed_in(&seeded.authority, ResourceAction::Create, seeded.store.record_message(response)).await
                .expect("the operator answers signed in");
            let payload = serde_json::to_value(OperatorChatRoutingAuthorityRequest {
                execution_id: seeded.execution_id.clone(), stage_id: DECISION.into(), message_id: response.message_id.clone(),
                routing_request: self.plan.request.clone(),
            }).expect("authority request JSON");
            (response, payload)
        }
        /// The approval of the waiting `stage_id` in `execution`, with the candidate as that answer of the route shows it.
        fn approval_of(&self, execution: &ModelLaneRoutingExecutionState, stage_id: &str) -> Value {
            let waiting = &execution.stages[stage_id];
            let source = execution.stages.values()
                .find(|stage| stage.output_ref.as_ref().is_some_and(|output| waiting.input_refs.contains(output)))
                .expect("the stage whose output the waiting stage asks about");
            json!({ "execution_id": self.seeded.execution_id, "stage_id": stage_id, "routing_request": self.payload(),
                "candidate": { "artifact_ref": source.output_ref, "artifact_sha256": source.output_sha256, "attempt": waiting.attempt } })
        }
        /// Waits until a heartbeat has raised the revision of the stored execution.
        async fn pass_a_renewal(&self) {
            let revision = || async { self.seeded.snapshot().await.expect("the stored execution").revision };
            let before = revision().await;
            timeout(Duration::from_secs(25), async {
                while revision().await == before { sleep(Duration::from_millis(100)).await; }
            }).await.expect("the waiting stage renews its lease");
        }
        /// Holds the next acknowledgement between its capture and its transaction.
        fn hold_acknowledgement(&self) -> Hold {
            let hold = Hold::default();
            self.coordinator.set_routing_before_acknowledgement_pause_for_test(hold.arrived.clone(), hold.release.clone());
            hold
        }
        /// The stored answers to the request of the waiting `stage_id`.
        async fn answers_to(&self, execution: &ModelLaneRoutingExecutionState, stage_id: &str) -> Vec<ModelLaneMessageRecord> {
            let request = execution.stages[stage_id].authority_request_message_ref.clone();
            assert!(request.is_some(), "the stage has asked");
            self.plan.replay(&self.seeded.authority).await.messages.into_iter()
                .filter(|message| message.routing.as_ref().is_some_and(|routing| routing.ack_for == request)).collect()
        }
        /// As [`Self::finish`], when a withdrawn login or grant kept the end of a session from being stored. The
        /// shutdown closes that session and changes nothing in the lane.
        async fn finish_held(self) {
            let lanes = self.stored_lane_statuses().await;
            self.coordinator.drain_all().await.expect("the shutdown closes a session whose access has ended");
            assert_eq!(self.coordinator.live_session_count(), 0, "the session slot is free");
            assert_eq!(self.stored_lane_statuses().await, lanes, "the shutdown stores no end of the lane");
            self.finish().await;
        }
        async fn stored_stage_is(&self, state: &str) -> bool {
            field_value_exists(&self.seeded.authority.storage.test_inspector(), "model_lane_routing_stage_attempt",
                "state", state).await
        }

        /// The only session of the plan is torn down, but its end is not stored. It keeps its slot.
        async fn assert_held(&self) {
            assert_eq!(self.probe.unloads.load(Ordering::SeqCst), 1, "the runtime was unloaded once");
            let instances = self.probe.instances.lock().expect("instance probe").clone();
            assert_eq!(instances.len(), 1, "no other process was started");
            assert_eq!(self.coordinator.session_state(instances[0]), Some(ModelSessionState::Cancelling));
            assert_eq!(self.coordinator.live_session_count(), 1, "the session holds its slot");
            let statuses = self.stored_lane_statuses().await;
            assert!(!statuses.is_empty() && !statuses.contains(&ModelLaneStatus::Completed)
                && !statuses.contains(&ModelLaneStatus::Cancelled), "{statuses:?}");
        }

        /// The only session that the coordinator still has.
        fn open_sessions(&self) -> Vec<String> {
            let instances = self.probe.instances.lock().expect("instance probe").clone();
            let open: Vec<_> = instances.into_iter()
                .filter(|instance_id| self.coordinator.session_state(*instance_id).is_some())
                .map(|instance_id| instance_id.to_string()).collect();
            assert_eq!(open.len(), 1, "one session is left");
            open
        }
        /// The answer to a cancel that is stored but could not end that session.
        fn cancel_incomplete(&self) -> (StatusCode, Value) {
            (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "routing_cancel_cleanup_incomplete", "cancelled": true,
                "cleanup_pending_instance_ids": self.open_sessions() }))
        }

        /// Ends the writer, checks that every started process has its STOP stored, and closes the database.
        async fn finish(self) {
            let Self { seeded, router, service, coordinator, ledger, writer, processes, process_scope, probe,
                checkout, channel, .. } = self;
            coordinator.drain_all().await.expect("drain the stage coordinator");
            drop(router); drop(service); drop(coordinator);
            let flushed = drain_and_join_ledger_writer(&ledger, writer, std::time::Duration::from_secs(5)).await;
            assert!(matches!(flushed, LedgerDrainJoinOutcome::Flushed), "{flushed:?}");
            let started = probe.processes.lock().expect("process probe").clone();
            for process in started {
                let owned = processes.inspect_ownership_by_process_uuid(&process_scope, process).await
                    .expect("inspect the process owner").expect("the process lifecycle is stored");
                assert!(owned.stopped_at.is_some(), "the process STOP is stored");
                let inspector = seeded.authority.storage.test_inspector();
                let events = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
                let field = |name: &str| events.field(name).expect("cataloged field");
                let stops = inspector.project(&events, &[field("event_type")], RowFilter::FieldEquals {
                    field: field("aggregate_id"), value: process.to_string().as_str().into(),
                }).await.expect("read the process receipts as root").into_iter()
                    .filter(|row| row.values["event_type"] == "PROCESS_STOP").count();
                assert_eq!(stops, 1, "the process STOP is stored once");
            }
            drop(ledger); drop(processes);
            seeded.cleanup().await;
            drop(checkout); drop(channel);
        }
    }

    fn failed_closed() -> (StatusCode, Value) {
        (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "launch_failed_closed" }))
    }

    fn dispatched((status, body): (StatusCode, Value)) -> ModelLaneRoutingDispatchBatch {
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value(body).expect("typed routing dispatch batch")
    }

    /// Makes the lane of an authority stage from the first lane of the run.
    type AuthorityLane = fn(&NewModelLane, &str) -> NewModelLane;

    fn operator_lane(first: &NewModelLane, lane_id: &str) -> NewModelLane {
        let mut lane = first.clone();
        lane.lane_id = lane_id.into(); lane.lane_span_id = format!("span-{lane_id}-lane");
        lane.kind = ModelLaneKind::HumanOperator; lane.runtime_binding = RuntimeBinding::Human;
        lane.launch_authority = LaunchAuthority::Operator; lane.provider_kind = ModelLaneProviderKind::Human;
        lane.role = "operator".into(); lane.backend = "human".into(); lane.adapter_id = "operator_chat_human".into();
        lane.model_id = None;
        lane.process_ownership_ref = None;
        lane.no_os_process_reason_ref = Some(format!("no-os://operator/{lane_id}"));
        lane.session_id = format!("session-{lane_id}"); lane.model_session_id = format!("model-session-{lane_id}");
        let locus = lane.locus_binding.as_mut().expect("lane locus");
        locus.session_id = lane.session_id.clone(); locus.model_session_id = lane.model_session_id.clone();
        lane
    }

    fn validator_lane(first: &NewModelLane, lane_id: &str) -> NewModelLane {
        let mut lane = operator_lane(first, lane_id);
        lane.kind = ModelLaneKind::Validator; lane.runtime_binding = RuntimeBinding::Validator;
        lane.launch_authority = LaunchAuthority::ValidatorRunner; lane.provider_kind = ModelLaneProviderKind::Validator;
        lane.role = "validator".into(); lane.backend = "validator_runner".into(); lane.adapter_id = "validator_runner".into();
        lane.no_os_process_reason_ref = Some(format!("no-os://validator/{lane_id}"));
        lane
    }

    /// The artifact of the model that a test registers as `model_id`.
    fn artifact_sha256(model_id: &str) -> [u8; 32] { Sha256::digest(model_id.as_bytes()).into() }

    /// Each model with the hash of its artifact.
    fn local_catalog(models: [(ModelId, [u8; 32]); 2]) -> Arc<ModelCatalog> {
        let mut registry = ModelRegistry::default();
        for (model_id, sha256) in models {
            registry.register(ModelRegistration {
                model_id,
                artifact_path: format!("routing-stage-launch-{model_id}.gguf").into(),
                sha256,
                runtime_binding: EngineBinding::Candle,
                declared_capabilities: ModelCapabilities::default(),
                base_model_tag: BaseModelTag::new("Routing stage launch"),
                registered_at_utc: chrono::Utc::now(),
                registered_by: OperatorId::new("routing-stage-launch-test"),
                provider: ProviderKind::Local,
            }).expect("register the local model");
            registry.mark_loaded(model_id).expect("mark the local model ready");
        }
        ModelCatalog::from_registry(Arc::new(registry))
    }

    /// The coordinator session of the run and the session below it, as the launch route looks them up.
    async fn sessions_of(run: &ModelLaneRunRecord) -> Arc<handshake_core::workflows::SessionRegistry> {
        use handshake_core::storage::{ModelSession, ModelSessionState as StoredSessionState};
        use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
        let registry = Arc::new(SessionRegistry::new(SessionSchedulerConfig::default()));
        for (session_id, parent, depth) in [(&run.coordinator_session_id, None, 0),
            (&run.owner_session, Some(run.coordinator_session_id.clone()), 1)] {
            registry.upsert_session(ModelSession {
                engine_profile_binding: None, session_id: session_id.clone(), parent_session_id: parent, spawn_depth: depth,
                state: StoredSessionState::Active, model_id: "operator-chat-test-model".into(), backend: "embedded".into(),
                parameter_class: "standard".into(), role: "CODER".into(), wp_id: Some(WP_ID.into()),
                mt_id: Some(MT_ID.into()), work_profile_id: None, execution_mode: "delegated".into(),
                memory_policy: "SESSION_SCOPED".into(), consent_receipt_id: None, capability_grants: Vec::new(),
                capability_token_ids: None, job_id: None, checkpoint_artifact_id: None, last_checkpoint_at: None,
                checkpoint_count: 0, merge_back_artifact: None, agent: None, purpose: None, close_reason: None,
                closed_by_actor: None, closed_at: None, created_at: chrono::Utc::now(), updated_at: chrono::Utc::now(),
            }).await;
        }
        registry
    }

    struct LoggedInCli;

    impl CliBridgeAuthStatusProbe for LoggedInCli {
        fn auth_status(&self, _provider: CliBridgeProvider) -> CliBridgeAuthStatus { CliBridgeAuthStatus::LoggedIn }
    }

    /// The mounted routes of `login` with the models of `launch`, a signed-in Codex tool and `registry`.
    fn routes_with_sessions(launch: &StageLaunch, login: &AuthenticatedModelLaneFixture,
        service: &Arc<OperatorChatLaunchService>, registry: &Arc<handshake_core::workflows::SessionRegistry>) -> Router {
        let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(login.storage.clone()));
        operator_chat::scoped_routes(operator_chat::OperatorChatState::production()
            .with_account_bootstrap(AccountBootstrapState::new(database, login.storage.clone(), login.capabilities.clone()))
            .with_catalog(launch.catalog.clone()).with_session_registry(registry.clone())
            .with_cli_bridge_auth_probe(Arc::new(LoggedInCli))
            .with_cli_bridge_launchable_providers(["codex".to_owned()])
            .with_launch_service(service.clone()))
            .layer(Extension(ProductLocalResourceScope::from_exact(login.identity.exact.clone())
                .expect("mount the exact scope of the login")))
            .layer(Extension(login.lifecycle.clone()))
    }

    /// What `POST /operator-chat/{path}` answers to `login` on `router`.
    async fn post_as(launch: &StageLaunch, router: &Router, login: &AuthenticatedModelLaneFixture, path: &str,
        body: &Value) -> (StatusCode, Value) {
        let request = Request::post(format!("/operator-chat/{path}"))
            .header("content-type", "application/json")
            .header("x-hsk-session-token", &login.identity.session_token)
            .header("x-hsk-channel-binding-token", &launch.channel.token)
            .body(Body::from(body.to_string())).expect("operator chat request");
        let response = Box::pin(router.clone().oneshot(request)).await.expect("dispatch the mounted route");
        let status = response.status();
        let body = to_bytes(response.into_body(), 4 * 1024 * 1024).await.expect("bounded answer");
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    /// What `GET /operator-chat/routing/waiting` answers to `login` on `router`.
    async fn waiting_for(launch: &StageLaunch, router: &Router, login: &AuthenticatedModelLaneFixture, query: &str)
        -> (StatusCode, Value) {
        let request = Request::get(format!("/operator-chat/routing/waiting{query}"))
            .header("x-hsk-session-token", &login.identity.session_token)
            .header("x-hsk-channel-binding-token", &launch.channel.token)
            .body(Body::empty()).expect("the question for the waiting stages");
        let response = Box::pin(router.clone().oneshot(request)).await.expect("dispatch the mounted route");
        let status = response.status();
        let body = to_bytes(response.into_body(), 4 * 1024 * 1024).await.expect("bounded answer");
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    /// The person sees the work that waits for a decision, and the listed values are enough for the approval. Another
    /// person of the workspace and another workspace of the same person get nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_stage_shows_its_work_only_to_its_owner_and_can_be_approved_with_it() {
        use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneIdentity;
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::open("stage-waiting", ModelLaneRoutingPolicy::OperatorLane,
            ProviderKind::OfficialCli, End::AtOnce, true).await;
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
        let owner = &launch.seeded.authority;
        let nothing = (StatusCode::OK, json!({ "waiting": [], "unreadable": [], "next": null }));

        let (status, listed) = waiting_for(&launch, &launch.router, owner, "").await;
        assert_eq!((status, listed["waiting"].as_array().map(Vec::len), &listed["unreadable"], &listed["next"]),
            (StatusCode::OK, Some(1), &json!([]), &Value::Null), "{listed}");
        let entry = &listed["waiting"][0];
        let work = json!({ "text": OUTPUT, "shortened": false, "characters": OUTPUT.len(), "unreadable": null });
        assert_eq!((&entry["execution_id"], &entry["stage_id"], &entry["waits_for"], &entry["lease_has_ended"],
            &entry["work"], &entry["candidate"], &entry["validator"]),
            (&json!(launch.seeded.execution_id), &json!(DECISION), &json!("operator"), &json!(false),
            &work, &launch.approval_of(&batch.execution, DECISION)["candidate"], &Value::Null), "{entry}");
        let one = |stage_id: &str| format!("?execution_id={}&stage_id={stage_id}", launch.seeded.execution_id);
        let (status, single) = waiting_for(&launch, &launch.router, owner, &one(DECISION)).await;
        assert_eq!((status, &single["waiting"][0]["work"]), (StatusCode::OK, &work), "{single}");

        let colleague = owner.colleague("reader").await.expect("another person");
        owner.grant_to(&colleague, ResourceKind::Workspace, &owner.identity.workspace_id, &[ResourceAction::Read]).await
            .expect("the other person may read the workspace");
        let other_workspace = AuthenticatedModelLaneTestOperation::create_workspace(&owner.storage,
            &owner.identity.session_token, &owner.identity.channel_binding_hash,
            handshake_core::storage::NewWorkspace { name: "another workspace of the same person".to_owned() }).await
            .expect("create another workspace").id;
        let scope = owner.identity.scope.clone()
            .with_workspace(WorkspaceScopeRef::new(other_workspace.clone()).expect("workspace reference"));
        AuthenticatedModelLaneFixture::register_active(&owner.storage, &scope).expect("register the scope");
        let elsewhere = AuthenticatedModelLaneFixture {
            storage: owner.storage.clone(),
            lifecycle: owner.lifecycle.clone(),
            capabilities: owner.capabilities.clone(),
            identity: AuthenticatedModelLaneIdentity {
                exact: ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("exact scope"),
                scope,
                workspace_id: other_workspace,
                ..owner.identity.clone()
            },
        };
        for (case, login) in [("another person", &colleague), ("another workspace", &elsewhere)] {
            let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(login.storage.clone()));
            let app = StageLaunch::mount(login,
                AccountBootstrapState::new(database, login.storage.clone(), login.capabilities.clone()), &login.store(),
                &launch.catalog, LocalFactory { ledger: launch.ledger.clone(), scope: launch.process_scope.clone(),
                    end: End::AtOnce, probe: launch.probe.clone() });
            for query in ["", &one(DECISION)] {
                assert_eq!(waiting_for(&launch, &app.2, login, query).await, nothing, "{case} {query}");
            }
        }

        let completed = dispatched(launch.post("authority", json!({
            "execution_id": entry["execution_id"], "stage_id": entry["stage_id"],
            "candidate": entry["candidate"], "routing_request": entry["routing_request"],
        })).await);
        assert_eq!(completed.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        assert_eq!(waiting_for(&launch, &launch.router, owner, "").await, nothing, "it does not wait any more");
        // The app asks again and again, and the records of who was let in are never removed. The heartbeat of the stage
        // stores such records too, but for an update.
        {
            let inspector = owner.storage.test_inspector();
            let records = inspector.table_selector("authorization_audit_events").await.expect("select the records");
            let reads = || inspector.row_count(&records, RowFilter::FieldEquals {
                field: records.field("action").expect("cataloged field"), value: ScalarValue::from("read"),
            });
            let before = reads().await.expect("count the records");
            assert_eq!(waiting_for(&launch, &launch.router, owner, "").await, nothing);
            assert_eq!(reads().await.expect("count the records"), before + 1, "only the record of the route itself");
        }
        drop(elsewhere); drop(colleague);
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The Owner starts a validator runner that lives long enough for both reviews and the candidate. A request that is
    /// not exactly that starts nothing, and a spawned agent may not start one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_validator_runner_starts_on_its_run_for_the_owner_only() {
        let launch = StageLaunch::create("validator-runner", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let owner = &launch.seeded.authority;
        let run = &launch.plan.run;
        let registry = sessions_of(run).await;
        let request = json!({
            "lane_kind": "local", "model_id": launch.plan.model_id, "working_dir": launch.checkout.path(),
            "prompt": "Wait for the review.", "owner_session_id": run.owner_session,
            "validator_runner": { "run_id": run.run_id },
        });
        let agent = owner.agent("runner-agent").await.expect("a spawned agent");
        owner.grant_to(&agent, ResourceKind::Workspace, &owner.identity.workspace_id,
            &[ResourceAction::Create, ResourceAction::Read]).await.expect("let the agent read and create");
        let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(agent.storage.clone()));
        let agent_app = StageLaunch::mount(&agent,
            AccountBootstrapState::new(database, agent.storage.clone(), agent.capabilities.clone()), &agent.store(),
            &launch.catalog, LocalFactory { ledger: launch.ledger.clone(), scope: launch.process_scope.clone(),
                end: End::AtOnce, probe: launch.probe.clone() });
        assert_eq!(post_as(&launch, &routes_with_sessions(&launch, &agent, &agent_app.1, &registry), &agent, "launch", &request).await,
            (StatusCode::FORBIDDEN, json!({ "error": "HSK-403-PROTECTED-RESOURCE" })));
        drop(agent_app);

        let app = routes_with_sessions(&launch, owner, &launch.service, &registry);
        let with = |field: &str, value: Value| {
            let mut body = request.clone();
            body[field] = value;
            body
        };
        let mut misspelt = request.clone();
        misspelt["validator_runer"] = misspelt.as_object_mut().expect("the body").remove("validator_runner").expect("the field");
        for body in [misspelt, with("validator_runner", Value::Null)] {
            assert_eq!(post_as(&launch, &app, owner, "launch", &body).await.0, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        let refused = |code: &str, needed: Value, available: Value| (StatusCode::CONFLICT, json!({
            "error": "validator_runner_refused", "code": code, "needed": needed, "available": available }));
        assert_eq!(post_as(&launch, &app, owner, "launch", &with("lane_kind", "cloud".into())).await,
            refused("no_consent_covers_the_review_texts", Value::Null, Value::Null));
        assert_eq!(post_as(&launch, &app, owner, "launch", &with("validator_runner", json!({ "run_id": run.run_id, "lifetime_seconds": 899 }))).await,
            refused("lifetime_too_short", 900.into(), 899.into()));
        assert!(launch.probe.instances.lock().expect("instance probe").is_empty(), "nothing was started");

        let (status, started) = post_as(&launch, &app, owner, "launch", &request).await;
        assert_eq!(status, StatusCode::OK, "{started}");
        let instances = launch.probe.instances.lock().expect("instance probe").clone();
        let [instance] = instances.as_slice() else { panic!("one session: {instances:?}") };
        assert_eq!(started["runner"]["instance_ref"], json!(instance.to_string()));
        assert_eq!(launch.coordinator.session_state(*instance), Some(ModelSessionState::Ready), "it waits for its review");
        assert_eq!((&started["run_id"], &started["lifetime_seconds"]), (&json!(run.run_id), &json!(1_800)));
        let ends_at = chrono::DateTime::parse_from_rfc3339(started["ends_at_utc"].as_str().expect("the end")).expect("a time");
        assert!((ends_at.to_utc() - chrono::Utc::now()).num_seconds() > 1_700, "{started}");
        drop(app); drop(agent);
        launch.finish().await;
    }

    /// A stored chat message, and the request that approves it as the input of a validator route.
    async fn approval_request(launch: &StageLaunch, label: &str) -> (Value, Value) {
        let capture = json!({ "text": "The text to approve." });
        let mut answer = run_message(&launch.plan.run, label, "chat-answer");
        answer.payload_sha256 = canonical_sha256(&capture);
        answer.diagnostic_payload["capture"] = capture.clone();
        let answer = signed_in(&launch.seeded.authority, ResourceAction::Create, launch.seeded.store.record_message(answer))
            .await.expect("store the chat message");
        (json!({
            "operation_id": Uuid::now_v7(), "source_run_id": answer.run_id, "source_message_id": answer.message_id,
            "policy": "validator_lane",
            "stages": [{ "stage_id": "validation-candidate", "lane_kind": "local", "model_id": launch.plan.model_id }],
        }), capture)
    }

    /// Only the Owner approves a chat message. The approval names a new run with the lane of its validator, and the same
    /// request again stores nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_artifact_approval_of_the_owner_stores_one_run_with_its_plan_and_validator_lane() {
        let launch = StageLaunch::create("artifact-approval", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let owner = &launch.seeded.authority;
        let (request, capture) = approval_request(&launch, "artifact-approval").await;

        let agent = owner.agent("approver").await.expect("a spawned agent");
        owner.grant_to(&agent, ResourceKind::Workspace, &owner.identity.workspace_id,
            &[ResourceAction::Create, ResourceAction::Read]).await.expect("let the agent read and create");
        let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(agent.storage.clone()));
        let bootstrap = AccountBootstrapState::new(database, agent.storage.clone(), agent.capabilities.clone());
        let factory = LocalFactory { ledger: launch.ledger.clone(), scope: launch.process_scope.clone(), end: End::AtOnce,
            probe: launch.probe.clone() };
        let agent_app = StageLaunch::mount(&agent, bootstrap, &agent.store(), &launch.catalog, factory);
        let before = launch.seeded.rows("model_lane_authority").await;
        assert_eq!(post_as(&launch, &agent_app.2, &agent, "artifact-approval", &request).await,
            (StatusCode::FORBIDDEN, json!({ "error": "HSK-403-PROTECTED-RESOURCE" })));
        assert_eq!(launch.seeded.rows("model_lane_authority").await, before, "nothing is stored for the agent");
        drop(agent_app);

        let (status, approved) = post_as(&launch, &launch.router, owner, "artifact-approval", &request).await;
        assert_eq!(status, StatusCode::OK, "{approved}");
        let run_id = approved["context"]["run_id"].as_str().expect("the new run");
        let stored = signed_in(owner, ResourceAction::Read, launch.seeded.store.replay_run(run_id)).await
            .expect("read the new run");
        let lane = approved["validator_lane_id"].as_str().expect("the lane of the validator").to_owned();
        assert_eq!((stored.run.routing_policy.as_str(), stored.run.engine_profile.is_none()), ("validator_lane", true));
        assert!(stored.run.lane_ids.contains(&lane), "{:?}", stored.run.lane_ids);
        assert_eq!(approved["launch_plan"][1]["lane_id"], json!(lane));
        let [message] = stored.messages.as_slice() else { panic!("one message: {:?}", stored.messages) };
        assert_eq!(message.diagnostic_payload["capture"]["content"], capture);
        assert_eq!(approved["artifact"]["sha256"], json!(message.payload_sha256));
        assert_eq!(message.diagnostic_payload["routing_stage_models"]["validation-candidate"]["artifact_sha256"],
            json!(hex::encode(artifact_sha256(&launch.plan.model_id))));

        let mut selection = launch.plan.request.stages[0].selection.clone().expect("the selection of the model stage");
        selection.prompt = "Wait as the validator runner.".into();
        let spawn = launch.service.build_spawn_request(&selection).expect("a session of the same owner");
        let runner = signed_in(owner, ResourceAction::Create, async {
            Ok(launch.coordinator.spawn_session(spawn).await)
        }).await.expect("the Create right").expect("start the runner");
        let record = |lane: &str| {
            let (service, run, lane) = (launch.service.clone(), stored.run.run_id.clone(), lane.to_owned());
            signed_in(owner, ResourceAction::Create, async move {
                Ok(service.record_validator_lane(&run, &lane, runner).await)
            })
        };
        let recorded = record(&lane).await.expect("the Create right").expect("store the planned validator lane");
        assert_eq!((recorded.lane_id.as_str(), &recorded.kind, &recorded.status),
            (lane.as_str(), &ModelLaneKind::Validator, &ModelLaneStatus::Ready));
        let again = record(&lane).await.expect("the Create right").expect("the stored lane");
        assert_eq!(again.event_ledger_event_id, recorded.event_ledger_event_id, "a repeat stores no second lane");
        for foreign in ["lane-not-planned", stored.lanes[0].lane_id.as_str()] {
            let refused = record(foreign).await.expect("the Create right").expect_err("no validator lane of the plan");
            assert!(refused.to_string().contains("is not the validator lane"), "{refused}");
        }
        for status in [ModelLaneStatus::Completed, ModelLaneStatus::Cancelled] {
            let ended = signed_in(owner, ResourceAction::Create, async {
                Ok(launch.service.end_validator_lane(&stored.run.run_id, &lane, status, "the review is over").await)
            }).await.expect("the Create right").expect("end the validator lane").expect("the stored lane");
            assert_eq!(ended.status, ModelLaneStatus::Completed, "the first end stays");
        }

        let after = launch.seeded.rows("model_lane_authority").await;
        assert_eq!(post_as(&launch, &launch.router, owner, "artifact-approval", &request).await, (StatusCode::OK, approved));
        let mut other = request.clone();
        other["source_message_id"] = "another-message".into();
        assert_eq!(post_as(&launch, &launch.router, owner, "artifact-approval", &other).await,
            (StatusCode::CONFLICT, json!({ "error": "artifact_approval_id_used" })));
        assert_eq!(launch.seeded.rows("model_lane_authority").await, after, "a repeat stores nothing");
        drop(agent);
        launch.finish().await;
    }

    /// The Owner has approved an artifact, started a runner in its own folder and designated it. Returns the request
    /// that starts the route, and the folder of the runner. With `cli`, the runner is a session of the official CLI.
    async fn designated_validator_route(launch: &StageLaunch, router: &Router, label: &str, cli: bool)
        -> (Value, std::path::PathBuf) {
        let owner = &launch.seeded.authority;
        let (approval, _) = approval_request(launch, label).await;
        let (status, approved) = post_as(launch, router, owner, "artifact-approval", &approval).await;
        assert_eq!(status, StatusCode::OK, "{approved}");
        let folder = launch.checkout.path().join("review");
        std::fs::create_dir(&folder).expect("own folder of the runner");
        let mut runner = json!({
            "lane_kind": "local", "model_id": launch.plan.model_id, "working_dir": folder,
            "prompt": "Wait for the review.", "owner_session_id": launch.plan.run.owner_session,
            "validator_runner": { "run_id": approved["context"]["run_id"] },
        });
        if cli {
            runner["lane_kind"] = "cli".into();
            runner["cli_provider"] = "codex".into();
            runner["model_id"] = "gpt-5-codex".into();
        }
        let (status, started) = post_as(launch, router, owner, "launch", &runner).await;
        assert_eq!(status, StatusCode::OK, "{started}");

        let operation_id = Uuid::now_v7().to_string();
        let mut designation = approved["designation"].clone();
        designation["operation_id"] = json!(operation_id);
        designation["action"] = json!({ "action_id": operation_id, "request_id": operation_id, "idempotency_key": operation_id });
        designation["scope"] = json!(owner.identity.exact);
        designation["runner"] = started["runner"].clone();
        let workspace = &owner.identity.workspace_id;
        designation["requested_task_snapshot"] = json!({ "format_version": 1, "task_id": label, "claimed_revision": 1,
            "operations": [
                { "tool": "delegate_workspace_read", "resource_kind": "workspace", "external_resource_id": workspace,
                    "action": "read", "capability_id": "fs.read" },
                { "tool": "delegate_workspace_create", "resource_kind": "workspace", "external_resource_id": workspace,
                    "action": "create", "capability_id": "fs.write" },
            ] });
        let (status, designated) = post_as(launch, router, owner, "validator-designation", &designation).await;
        assert_eq!(status, StatusCode::OK, "{designated}");
        let event_id = designated["event"]["event_id"].as_str().expect("the event of the designation");

        let mut selection = launch.plan.request.stages[0].selection.clone().expect("the selection of the model stage");
        selection.prompt = "Write the candidate.".into();
        (json!({
            "execution_id": format!("execution-{label}"),
            "context": approved["context"],
            "stages": [{ "stage_id": "validation-candidate", "lane_id": approved["launch_plan"][0]["lane_id"],
                "selection": selection }],
            "decision": {
                "operation_id": Uuid::now_v7(),
                "approval_ref": approved["operator_authority_ref"],
                "designation_ref": format!("eventledger://validator-designation/{event_id}"),
                "criteria": ["The text can be approved."],
            },
        }), folder)
    }

    /// The accepting review of the designated runner starts the route, which then waits for the second review. Only the
    /// Owner may do that, and what can be refused before is refused before the review.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_accepting_review_starts_the_validator_route_once() {
        let launch = StageLaunch::create("validator-route", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.probe.review_accepts.store(true, Ordering::SeqCst);
        let owner = &launch.seeded.authority;
        let app = routes_with_sessions(&launch, owner, &launch.service, &sessions_of(&launch.plan.run).await);
        let (request, folder) = designated_validator_route(&launch, &app, "validator-route", false).await;
        let runner = launch.probe.instances.lock().expect("instance probe")[0];
        let generations = || launch.probe.prompts.lock().expect("prompt probe").len();

        let agent = owner.agent("route-agent").await.expect("a spawned agent");
        owner.grant_to(&agent, ResourceKind::Workspace, &owner.identity.workspace_id,
            &[ResourceAction::Create, ResourceAction::Read]).await.expect("let the agent read and create");
        let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(agent.storage.clone()));
        let agent_app = StageLaunch::mount(&agent,
            AccountBootstrapState::new(database, agent.storage.clone(), agent.capabilities.clone()), &agent.store(),
            &launch.catalog, LocalFactory { ledger: launch.ledger.clone(), scope: launch.process_scope.clone(),
                end: End::AtOnce, probe: launch.probe.clone() });
        assert_eq!(post_as(&launch, &agent_app.2, &agent, "routing/lifecycle", &request).await,
            (StatusCode::FORBIDDEN, json!({ "error": "HSK-403-PROTECTED-RESOURCE" })));
        drop(agent_app);

        let refused = |code: &str| (StatusCode::CONFLICT, json!({
            "error": "routing_decision_refused", "code": code, "needed": null, "available": null }));
        let mut foreign = request.clone();
        foreign["decision"]["approval_ref"] = "eventledger://role-authority/another-approval".into();
        assert_eq!(post_as(&launch, &app, owner, "routing/lifecycle", &foreign).await, refused("approval_of_another_run"));
        let mut shared = request.clone();
        shared["stages"][0]["selection"]["working_dir"] = json!(folder);
        assert_eq!(post_as(&launch, &app, owner, "routing/lifecycle", &shared).await, refused("folder_in_use"));
        assert_eq!(generations(), 0, "refused before the review");

        let (status, started) = post_as(&launch, &app, owner, "routing/lifecycle", &request).await;
        assert_eq!(status, StatusCode::OK, "{started}");
        assert_eq!((&started["decision"]["started"], &started["execution"]["status"], &started["validator_runner"]["ended"]),
            (&json!(true), &json!("awaiting_authority"), &json!(false)), "{started}");
        assert_eq!(generations(), 2, "the review and the candidate");
        assert_eq!(launch.coordinator.session_state(runner), Some(ModelSessionState::Ready), "it waits for the second review");
        let (status, again) = post_as(&launch, &app, owner, "routing/lifecycle", &request).await;
        assert_eq!((status, &again["decision"]), (StatusCode::OK, &started["decision"]), "{again}");
        assert_eq!(generations(), 2, "a repeat reviews nothing");

        let (status, cancelled) = post_as(&launch, &app, owner, "routing/cancel",
            &json!({ "execution_id": request["execution_id"], "reason": "test over" })).await;
        assert_eq!((status, &cancelled["validator_runner"]["ended"]), (StatusCode::OK, &json!(true)), "{cancelled}");
        let run_id = request["context"]["run_id"].as_str().expect("the run");
        let stored = signed_in(owner, ResourceAction::Read, launch.seeded.store.replay_run(run_id)).await.expect("read the run");
        let lane = stored.lanes.iter().find(|lane| json!(lane.lane_id) == started["decision"]["validator_lane_id"])
            .expect("the lane of the validator");
        assert_eq!((&lane.kind, &lane.status), (&ModelLaneKind::Validator, &ModelLaneStatus::Cancelled));
        assert_eq!(lane.session_id, runner.to_string());
        drop(app); drop(agent);
        launch.finish().await;
    }

    /// A review that asks for changes starts nothing, also when the same request comes again, and ends the runner.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_review_that_asks_for_changes_starts_no_validator_route() {
        let launch = StageLaunch::create("validator-changes", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let owner = &launch.seeded.authority;
        let app = routes_with_sessions(&launch, owner, &launch.service, &sessions_of(&launch.plan.run).await);
        let (request, _) = designated_validator_route(&launch, &app, "validator-changes", false).await;
        let executions = launch.seeded.rows("model_lane_routing_execution").await;

        let (status, answer) = post_as(&launch, &app, owner, "routing/lifecycle", &request).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!((&answer["decision"]["started"], &answer["decision"]["report"]["recommendation"],
            &answer["validator_runner"]["ended"]), (&json!(false), &json!("recommend_changes"), &json!(true)), "{answer}");
        assert_eq!(post_as(&launch, &app, owner, "routing/lifecycle", &request).await, (StatusCode::OK, answer));
        assert_eq!(launch.probe.prompts.lock().expect("prompt probe").len(), 1, "one review and no candidate");
        assert_eq!(launch.seeded.rows("model_lane_routing_execution").await, executions);
        drop(app);
        launch.finish().await;
    }

    /// The runner reviews the candidate, and its report ends the execution, the runner and its lane. The same request
    /// again reviews nothing, and only the Owner may ask for a review.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_second_review_of_the_runner_ends_the_validator_route() {
        for (label, accepts) in [("validator-accepts", true), ("validator-rejects", false)] {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
            launch.probe.review_accepts.store(true, Ordering::SeqCst);
            let owner = &launch.seeded.authority;
            let app = routes_with_sessions(&launch, owner, &launch.service, &sessions_of(&launch.plan.run).await);
            let (request, _) = designated_validator_route(&launch, &app, label, true).await;
            let runner = launch.probe.instances.lock().expect("instance probe")[0];
            let generations = || launch.probe.prompts.lock().expect("prompt probe").len();
            let (status, started) = post_as(&launch, &app, owner, "routing/lifecycle", &request).await;
            assert_eq!((status, &started["execution"]["status"]), (StatusCode::OK, &json!("awaiting_authority")), "{started}");
            assert_eq!(generations(), 2, "the first review and the candidate");
            let (status, listed) = waiting_for(&launch, &app, owner, "").await;
            let entry = &listed["waiting"][0];
            assert_eq!((status, &entry["waits_for"], &entry["request"]["text"], &entry["work"]["text"], &entry["model"]["kind"]),
                (StatusCode::OK, &json!("validator"), &json!("The text to approve."), &json!(OUTPUT), &json!("local")), "{listed}");
            let validator = &entry["validator"];
            assert_eq!((&validator["designation_ref"], &validator["state"], &validator["model"]["name"]),
                (&request["decision"]["designation_ref"], &json!("ready"), &json!("gpt-5-codex")), "{listed}");
            let review = json!({
                "execution_id": request["execution_id"], "stage_id": "validator-verdict",
                "designation_ref": request["decision"]["designation_ref"],
                "operation_id": Uuid::now_v7(), "criteria": ["The candidate can be used."],
            });

            if accepts {
                let agent = owner.agent("review-agent").await.expect("a spawned agent");
                owner.grant_to(&agent, ResourceKind::Workspace, &owner.identity.workspace_id,
                    &[ResourceAction::Create, ResourceAction::Read, ResourceAction::Update]).await
                    .expect("let the agent read, create and update");
                let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(agent.storage.clone()));
                let agent_app = StageLaunch::mount(&agent,
                    AccountBootstrapState::new(database, agent.storage.clone(), agent.capabilities.clone()), &agent.store(),
                    &launch.catalog, LocalFactory { ledger: launch.ledger.clone(), scope: launch.process_scope.clone(),
                        end: End::AtOnce, probe: launch.probe.clone() });
                assert_eq!(post_as(&launch, &agent_app.2, &agent, "routing/validator-review", &review).await,
                    (StatusCode::FORBIDDEN, json!({ "error": "HSK-403-PROTECTED-RESOURCE" })));
                assert_eq!(generations(), 2, "refused before the review");
            }

            launch.probe.review_accepts.store(accepts, Ordering::SeqCst);
            let (status, ended) = post_as(&launch, &app, owner, "routing/validator-review", &review).await;
            assert_eq!(status, StatusCode::OK, "{ended}");
            let (recommendation, execution) =
                if accepts { ("recommend_accept", "succeeded") } else { ("recommend_changes", "failed") };
            assert_eq!((&ended["review"]["signed"], &ended["review"]["report"]["recommendation"],
                &ended["execution"]["status"], &ended["validator_runner"]["ended"]),
                (&json!(true), &json!(recommendation), &json!(execution), &json!(true)), "{ended}");
            let prompt = launch.probe.prompts.lock().expect("prompt probe").last().cloned().expect("the second review");
            assert!(prompt.contains(OUTPUT), "it reviews the candidate: {prompt}");
            assert_eq!(post_as(&launch, &app, owner, "routing/validator-review", &review).await, (StatusCode::OK, ended));
            assert_eq!(generations(), 3, "a repeat reviews nothing");

            let run_id = request["context"]["run_id"].as_str().expect("the run");
            let stored = signed_in(owner, ResourceAction::Read, launch.seeded.store.replay_run(run_id)).await
                .expect("read the run");
            let lane = stored.lanes.iter().find(|lane| json!(lane.lane_id) == started["decision"]["validator_lane_id"])
                .expect("the lane of the validator");
            assert_eq!((&lane.status, launch.coordinator.session_state(runner)), (&ModelLaneStatus::Completed, None));
            drop(app);
            launch.finish().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_execution_launches_and_completes_its_local_stage() {
        let launch = StageLaunch::create("stage-execute", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.dispatched.len(), 1);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.seeded.assert_revision(batch.execution.revision, 1).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_http_recovery_launches_and_completes_a_scheduled_local_stage() {
        let launch = StageLaunch::create("stage-recover", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.store_revision(1).await;
        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.dispatched.len(), 1);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_http_cancellation_ends_the_running_local_stage() {
        let launch = StageLaunch::create("stage-cancel", ModelLaneRoutingPolicy::LocalFirst, End::OnCancel).await;
        let mut execute = Box::pin(launch.dispatch("lifecycle"));
        tokio::select! {
            batch = &mut execute => panic!("the stage ended before its cancellation: {:?}", batch.dispatched),
            () = launch.probe.generating.notified() => {}
        }
        assert_eq!(launch.coordinator.live_session_count(), 1);
        let cancel = launch.post("cancel", json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" }));
        let (batch, (status, cancelled)) = tokio::join!(execute, cancel);
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        let cancelled: ModelLaneRoutingExecutionState = serde_json::from_value(cancelled).expect("typed cancelled execution");
        assert_eq!((cancelled.status, cancelled.stages[STAGE_ID].state),
            (ModelLaneRoutingExecutionStatus::Cancelled, ModelLaneRoutingStageStateKind::Cancelled));
        assert_eq!(batch.dispatched[0].state, ModelLaneRoutingStageStateKind::Cancelled);
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Cancelled, 0).await;
        launch.finish().await;
    }

    /// The same request twice. First the second one comes while the stage of the first one is held after its launch
    /// intent. Then both come at once; there the later writer may be refused, so only one answer has to be a success.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_same_lifecycle_request_twice_starts_one_session_and_stores_one_output() {
        for held in [true, false] {
            let label = if held { "stage-twice-held" } else { "stage-twice-at-once" };
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
            let [messages, artifacts] = launch.stored_messages_and_artifacts().await;
            let batch = if held {
                let intent = Hold::default();
                launch.coordinator.set_routing_after_launch_intent_pause_for_test(intent.arrived.clone(), intent.release.clone());
                let second = async {
                    intent.reached("launch intent").await;
                    let second = launch.dispatch("lifecycle").await;
                    assert!(second.dispatched.is_empty(), "{:?}", second.dispatched);
                    assert_eq!(second.execution.status, ModelLaneRoutingExecutionStatus::Running);
                    launch.assert_factory_not_called();
                    launch.assert_lease_of(STAGE_ID).await;
                    intent.release.notify_one();
                };
                tokio::join!(launch.dispatch("lifecycle"), second).0
            } else {
                let (first, second) = tokio::join!(launch.post("lifecycle", launch.payload()), launch.post("lifecycle", launch.payload()));
                let mut started: Vec<_> = [first, second].into_iter()
                    .filter(|(status, _)| *status == StatusCode::OK).map(dispatched)
                    .filter(|batch| !batch.dispatched.is_empty()).collect();
                assert_eq!(started.len(), 1, "one request runs the stage");
                started.remove(0)
            };
            assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
                [(STAGE_ID, ModelLaneRoutingStageStateKind::Succeeded)], "{label}");
            assert_eq!(launch.probe.instances.lock().expect("instance probe").len(), 1, "{label}: one call of the factory");
            launch.assert_only_local_attempts(1).await;
            launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
            assert_eq!(launch.stored_messages_and_artifacts().await, [messages + 1, artifacts + 1], "{label}: one output");
            launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
            launch.finish().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_http_recovery_restarts_an_ended_local_stage_at_generation_one() {
        let launch = StageLaunch::create("stage-restart", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.store_revision(1).await;
        launch.store_revision(2).await;
        let first = launch.store_cancelled_first_generation().await;
        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.execution.stages[STAGE_ID].attempt, 2);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_restart_of(&first).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 1).await;
        launch.finish().await;
    }

    /// The database computes the hash of every routing receipt itself, from a text with escaped control characters.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stage_output_with_colour_codes_is_stored_unchanged_and_completes_the_execution() {
        const COLOURED: &str = "\u{1b}[32mdone\u{1b}[0m\u{c} \u{8}\u{7f}";
        let launch = StageLaunch::create("stage-coloured-output", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        *launch.probe.local_output.lock().expect("local output") = Some(COLOURED);
        let batch = launch.dispatch("lifecycle").await;
        let stage = &batch.execution.stages[STAGE_ID];
        assert_eq!((batch.execution.status, stage.state),
            (ModelLaneRoutingExecutionStatus::Succeeded, ModelLaneRoutingStageStateKind::Succeeded), "{:?}", stage.detail);
        let stored = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!(stored, batch.execution);
        let output = stored.stages[STAGE_ID].output_payload.as_ref().expect("stage output");
        assert_eq!(output["typed_output"]["proposal"], COLOURED);
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_reason_with_colour_codes_is_stored_unchanged() {
        const REASON: &str = "\u{1b}[31mstop\u{1b}[0m\u{c}";
        let launch = StageLaunch::create("stage-coloured-cancel", ModelLaneRoutingPolicy::OperatorLane, End::AtOnce).await;
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
        let (status, body) = launch.post("cancel",
            json!({ "execution_id": launch.plan.request.execution_id, "reason": REASON })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stored = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((stored.status, stored.cancel_reason.as_deref()),
            (ModelLaneRoutingExecutionStatus::Cancelled, Some(REASON)));
        let returned: ModelLaneRoutingExecutionState = serde_json::from_value(body).expect("typed cancelled execution");
        assert_eq!(returned, stored);
        launch.finish().await;
    }

    /// The candidate keeps its session until the operator request is stored, which the recovery does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_http_recovery_requests_the_operator_decision_and_ends_the_candidate() {
        const CANDIDATE: &str = "operator-candidate";
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::create("stage-authority", ModelLaneRoutingPolicy::OperatorLane, End::AtOnce).await;
        let batch = launch.first_wave().await;
        launch.assert_output(&launch.plan, &batch, CANDIDATE).await;
        assert_eq!(launch.coordinator.live_session_count(), 1);

        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
            [(DECISION, ModelLaneRoutingStageStateKind::AwaitingAuthority)]);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
        let request = batch.execution.stages[DECISION].authority_request_message_ref.as_ref().expect("operator request");
        let operator = launch.plan.request.stages[1].authority_lane_id.clone().expect("operator lane");
        assert!(launch.plan.replay(&launch.seeded.authority).await.messages.iter().any(|message| &message.message_id == request
            && message.from_lane_id == launch.plan.lane_id && message.to_lane == ModelLaneTarget::Lane(operator.clone())));
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;

        // The heartbeat of the waiting stage ends with its execution.
        let (status, cancelled) = launch.post("cancel",
            json!({ "execution_id": launch.plan.request.execution_id, "reason": "test over" })).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        launch.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_unload_leaves_the_stored_stage_outcome_and_a_recovery_ends_the_session() {
        let launch = StageLaunch::create("stage-cleanup", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.probe.refuse_next_unload.store(true, Ordering::SeqCst);
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        assert_eq!((batch.dispatched[0].state, batch.dispatched[0].detail.as_deref()),
            (ModelLaneRoutingStageStateKind::Succeeded, Some("session cleanup pending")));
        assert_eq!(batch.cleanup_pending_instance_ids, launch.open_sessions());
        assert_eq!(launch.probe.unloads.load(Ordering::SeqCst), 0);

        // A recovery first retries the cleanups of its own execution, which has nothing left to dispatch.
        let recovered = launch.dispatch("recover").await;
        assert_eq!((recovered.dispatched.len(), recovered.execution), (0, batch.execution));
        assert!(recovered.cleanup_pending_instance_ids.is_empty(), "{:?}", recovered.cleanup_pending_instance_ids);
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The dispatch reads the run after the launch intent. When that read comes, the owner of the database has stored the
    /// run again with another trace, in its row and in its receipt. The run is still readable, so the routing store takes
    /// the end of the stage, but the run no longer fits its selecting decision and the launch refuses it. The schema lets
    /// nobody update a run like this, so its row is removed and created again.
    ///
    /// It replaces the run part of `ac9_rejects_policy_decision_projection_pointer_run_and_attempt_tamper`. It does not
    /// prove the answer to a run whose receipt is damaged; for that see the next test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_run_read_stores_the_stage_as_failed_and_starts_nothing() {
        let launch = StageLaunch::create("stage-run-read", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let (arrived, release) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        launch.coordinator.set_routing_after_launch_intent_pause_for_test(arrived.clone(), release.clone());
        let mut execute = Box::pin(launch.dispatch("lifecycle"));
        tokio::select! {
            batch = &mut execute => panic!("the stage ended before its launch intent: {:?}", batch.dispatched),
            () = arrived.notified() => {}
        }
        launch.store_run_with_another_trace().await;
        release.notify_one();
        let batch = execute.await;
        let stage = &batch.dispatched[0];
        assert_eq!((stage.state, stage.instance_id.as_ref()), (ModelLaneRoutingStageStateKind::Failed, None));
        let detail = stage.detail.as_deref().expect("refusal detail");
        assert!(detail.starts_with("routing launch run read failed"), "{detail}");
        assert_eq!(batch.execution.stages[STAGE_ID].state, ModelLaneRoutingStageStateKind::Failed);
        assert!(launch.probe.processes.lock().expect("process probe").is_empty(), "no runtime was created");
        assert_eq!(launch.coordinator.live_session_count(), 0);
        launch.finish().await;
    }

    /// The stored decision changes after the launch intent, in its receipt sequence or in its content, or the receipt of
    /// the run no longer has the hash of its payload. Every routing step needs both, so no end of the stage can be stored:
    /// the request fails, no session starts and the routing rows stay as they are. With the stored value back, the stage
    /// is still in flight.
    ///
    /// It replaces the decision part of `ac9_rejects_policy_decision_projection_pointer_run_and_attempt_tamper`. It does
    /// not prove which step refuses first, because the route answers every such error with the same body.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_decision_or_run_receipt_that_changes_after_the_launch_intent_starts_nothing_and_stores_no_end() {
        for (label, table, field) in [("stage-decision-seq", "model_lane_authority", "event_seq"),
            ("stage-decision-record", "model_lane_authority", "record_json"),
            ("stage-run-receipt", "kernel_event_ledger", "payload_hash")] {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
            let intent = Hold::default();
            launch.coordinator.set_routing_after_launch_intent_pause_for_test(intent.arrived.clone(), intent.release.clone());
            let storage = &launch.seeded.authority.storage;
            let table = storage.test_inspector().table_selector(table).await.expect("select the damaged table");
            let selected = table.field(field).expect("cataloged field");
            let key = if field == "payload_hash" {
                launch.plan.run.event_ledger_event_id.clone()
            } else {
                launch.seeded.authority.identity.selecting_decision_key(&launch.plan.selection.decision_id)
            };
            let mut rows = storage.test_inspector().project(&table, &[selected.clone()], RowFilter::IdEquals(key.clone())).await
                .expect("read the stored value as root");
            assert_eq!(rows.len(), 1, "{field}");
            let own = rows.remove(0).values[field].clone();
            let damaged = match field {
                "event_seq" => json!(own.as_i64().expect("receipt sequence") + 1),
                "payload_hash" => json!("0".repeat(64)),
                _ => {
                    let mut record: Value = serde_json::from_str(own.as_str().expect("record text")).expect("record JSON");
                    assert_eq!(record["trace_id"], json!(launch.plan.selection.trace_id));
                    record["trace_id"] = "another-trace".into();
                    json!(record.to_string())
                }
            };
            assert_ne!(own, damaged, "{field}");
            let write = |value: Value| {
                let change = TestFieldMutation::new(selected.clone(), TestMutationValue::json(value));
                let (table, key) = (&table, key.as_str());
                async move { storage.test_mutator().update_row(table, key, &[change]).await }
            };

            let damage = async {
                intent.reached("launch intent").await;
                let stored = launch.seeded.stored().await;
                write(damaged).await.expect("damage the stored value");
                intent.release.notify_one();
                stored
            };
            let (response, stored) = tokio::join!(launch.post("lifecycle", launch.payload()), damage);
            assert_eq!(response, failed_closed(), "{field}");
            assert_eq!(launch.seeded.stored().await, stored, "{field}: no end is stored");
            assert!(launch.probe.processes.lock().expect("process probe").is_empty(), "{field}: no runtime was created");
            assert_eq!(launch.coordinator.live_session_count(), 0, "{field}");

            write(own).await.expect("restore the stored value");
            let execution = launch.seeded.snapshot().await.expect("the stored execution");
            let stage = &execution.stages[STAGE_ID];
            assert_eq!((execution.status, stage.state, stage.attempt),
                (ModelLaneRoutingExecutionStatus::Running, ModelLaneRoutingStageStateKind::InFlight, 1), "{field}");
            launch.finish().await;
        }
    }

    /// Two executions of one login on their own runs. Two local stages of one execution do not exist: the
    /// only policy with parallel model stages has a cloud stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_local_stages_that_end_together_both_complete() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let launch = StageLaunch::create("stage-pair-a", ModelLaneRoutingPolicy::LocalFirst, End::Together(barrier)).await;
        let checkout = launch.checkout.path().join("second");
        std::fs::create_dir(&checkout).expect("own checkout of the second stage");
        let second = StagePlan::create(&launch.seeded.authority, "stage-pair-b", ModelLaneRoutingPolicy::LocalFirst,
            ProviderKind::OfficialCli, launch.second_model, &checkout, None, false).await;
        // Each checks its own outcome, so that a stage which fails early does not leave the other one waiting.
        let launch_ref = &launch;
        let complete = |plan| async move {
            let batch = launch_ref.dispatch_plan("lifecycle", plan).await;
            launch_ref.assert_output(plan, &batch, STAGE_ID).await;
        };
        tokio::join!(complete(&launch.plan), complete(&second));
        launch.assert_ended(&[&launch.plan, &second], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The store side, with the changed and the foreign run, is in `swarm_orchestration::tests::stage_enrollment`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_with_a_changed_run_context_starts_nothing() {
        let mut launch = StageLaunch::create("stage-changed-run", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.plan.request.context.trace_id.push_str("-changed");
        let payload = serde_json::to_value(&launch.plan.request).expect("routing request JSON");
        assert_eq!(launch.post("lifecycle", payload).await, (StatusCode::BAD_REQUEST, json!({ "error": "bad_request" })));
        launch.seeded.assert_rows(&[("model_lane_routing_execution", 0), ("model_lane_routing_stage_attempt", 0)]).await;
        assert!(launch.probe.processes.lock().expect("process probe").is_empty(), "no runtime was created");
        assert_eq!(launch.coordinator.live_session_count(), 0);

        // The run context of the request is right again, but the decision names another graph than that of its policy.
        launch.plan.request.context.trace_id = launch.plan.run.trace_id.clone();
        let mut changed = launch.plan.selection.inner.clone();
        changed.decision_id.push_str("-graph");
        changed.idempotency_key.push_str("-graph");
        let graph = &mut changed.diagnostic_payload["routing_graph"]["stages"][1]["activation"];
        assert_eq!(*graph, "after_failure", "the cloud stage of the policy waits for a failure");
        *graph = "always".into();
        let changed = launch.seeded.authority.seed_selecting_decision_with_its_graph(changed).await;
        launch.plan.request.selecting_decision_id = changed.decision_id.clone();
        let error = launch.lifecycle_error().await;
        assert!(error.contains("selecting decision graph mismatch"), "{error}");
        launch.seeded.assert_rows(&[("model_lane_routing_execution", 0), ("model_lane_routing_stage_attempt", 0),
            ("model_lane_routing_outbox", 0)]).await;
        launch.assert_factory_not_called();
        assert_eq!(launch.coordinator.live_session_count(), 0);
        launch.finish().await;
    }

    /// Local and cloud stage of a debate. A request cannot name another model identity than the plan; the check for
    /// that is in `routing_execution::cancel_step_tests`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_that_differs_from_the_launch_plan_starts_nothing() {
        type Change = fn(&mut StagePlan);
        const LANE: &str = "routing canonical launch identity differs";
        const PROVIDER: &str = "routing provider differs from canonical launch plan";
        fn stage<'a>(plan: &'a mut StagePlan, stage_id: &str) -> &'a mut OperatorChatRoutingStageRequest {
            plan.request.stages.iter_mut().find(|stage| stage.stage_id == stage_id).expect("the requested stage")
        }
        fn select<'a>(plan: &'a mut StagePlan, stage_id: &str) -> &'a mut OperatorChatSelection {
            stage(plan, stage_id).selection.as_mut().expect("the model selection of the stage")
        }
        let local_lane: Change = |plan| {
            let other = plan.lane_of(DEBATE_CLOUD).to_owned();
            stage(plan, DEBATE_LOCAL).lane_id = Some(other);
        };
        let cloud_lane: Change = |plan| {
            let other = plan.lane_of(DEBATE_LOCAL).to_owned();
            stage(plan, DEBATE_CLOUD).lane_id = Some(other);
        };
        let local_in_the_cloud: Change = |plan| {
            let selection = select(plan, DEBATE_LOCAL);
            selection.lane_kind = OperatorChatLaneKind::Cli;
            selection.model_id = "in-process-model".into();
            selection.cli_provider = Some("codex".into());
        };
        let cli_as_byok: Change = |plan| {
            let selection = select(plan, DEBATE_CLOUD);
            selection.lane_kind = OperatorChatLaneKind::Cloud;
            selection.cloud_provider = Some("openai".into());
            selection.cli_provider = None;
        };
        let cloud_as_local: Change = |plan| {
            let registered = plan.model_id.clone();
            let selection = select(plan, DEBATE_CLOUD);
            selection.lane_kind = OperatorChatLaneKind::Local;
            selection.model_id = registered;
            selection.cli_provider = None;
        };

        let mut launch = StageLaunch::create("stage-changed-plan", ModelLaneRoutingPolicy::ParallelDebate, End::AtOnce).await;
        let planned = launch.plan.request.stages.clone();
        for (name, change, refusal) in [("local lane", local_lane, LANE), ("cloud lane", cloud_lane, LANE),
            ("local stage in the cloud", local_in_the_cloud, PROVIDER), ("official CLI as BYOK", cli_as_byok, PROVIDER),
            ("cloud stage as a local one", cloud_as_local, PROVIDER)] {
            change(&mut launch.plan);
            assert_eq!(launch.post("lifecycle", launch.payload()).await,
                (StatusCode::BAD_REQUEST, json!({ "error": "bad_request" })), "{name}");
            let error = launch.lifecycle_error().await;
            assert!(error.contains(refusal), "{name}: {error}");
            launch.assert_nothing_started().await;
            launch.plan.request.stages = planned.clone();
        }

        let batch = launch.dispatch("lifecycle").await;
        assert_eq!((batch.dispatched.len(), batch.execution.status), (2, ModelLaneRoutingExecutionStatus::Running));
        launch.assert_lanes(2, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Completed, 0),
            (launch.plan.lane_of(DEBATE_CLOUD), ModelLaneStatus::Completed, 0)]).await;
        launch.assert_join_completes().await;
        launch.finish().await;
    }

    fn local_model(model_id: &str) -> String {
        format!(r#"{{"artifact_sha256":"{}"}}"#, hex::encode(artifact_sha256(model_id)))
    }

    /// Every launch carries the model identity of the plan, whatever model it uses. Only the artifact tells another
    /// local model. A new start of the backend registers the same artifact under a new id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_local_stage_starts_only_the_artifact_that_its_decision_names() {
        let mut launch = StageLaunch::create("stage-model-local", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let (planned, other) = (launch.plan.model_id.clone(), launch.second_model.to_string());
        launch.selection_mut(STAGE_ID).model_id = other.clone();
        let error = launch.lifecycle_error().await;
        assert!(error.contains(&format!("routing stage {STAGE_ID} would launch {}, but its selecting decision names {}",
            local_model(&other), local_model(&planned))), "{error}");
        launch.seeded.assert_revision(1, 1).await;
        let stage = launch.stored_stage(STAGE_ID).await;
        assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::Scheduled, 1));
        assert!(stage.lease_owner.is_none() && stage.fencing_token.is_none(), "nothing was claimed: {stage:?}");
        launch.assert_factory_not_called();

        launch.coordinator.drain_all().await.expect("stop the first backend");
        let (renamed, changed) = (ModelId::new_v7(), ModelId::new_v7());
        launch.catalog = local_catalog([(renamed, artifact_sha256(&planned)), (changed, artifact_sha256(&other))]);
        launch.start_again();
        launch.assert_other_models_refused(&[(STAGE_ID, changed.to_string().as_str(), None)]).await;
        launch.selection_mut(STAGE_ID).model_id = renamed.to_string();
        let batch = launch.dispatch("recover").await;
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        // 2 claimed, 3 the launch intent.
        assert_eq!(launch.launched_model(STAGE_ID, 3).await,
            format!("{}; the plan names this model", local_model(&planned)));
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The first wave runs an official CLI, the second one the local model. All given launches are compared before
    /// each wave, also that of a later stage and that of an ended one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn another_model_is_refused_before_each_wave() {
        const PLAN: &str = "cloud-plan";
        const EXECUTE: &str = "local-execute";
        let policy = ModelLaneRoutingPolicy::CloudPlanLocalExecute;
        let mut launch = StageLaunch::create("stage-model-waves", policy, End::AtOnce).await;
        let (planned, other) = (launch.plan.model_id.clone(), launch.second_model.to_string());
        let others = [(PLAN, "another-model", Some("codex")), (PLAN, "in-process-model", Some("claude_code")),
            (EXECUTE, other.as_str(), None)];
        launch.store_stage(PLAN, 1, 1, (ModelLaneRoutingStageStateKind::Scheduled, "initial", "pending", None)).await;
        launch.assert_other_models_refused(&others).await;
        launch.seeded.assert_revision(1, 1).await;

        let first = launch.dispatch("recover").await;
        assert_eq!(stages_of(&first), [(PLAN, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", first.dispatched);
        assert_eq!(launch.launched_model(PLAN, 3).await,
            r#"{"official_cli_provider":"codex","model":"in-process-model"}; the plan names this model"#);
        launch.assert_other_models_refused(&others).await;
        launch.seeded.assert_rows(&[("model_lane_routing_stage_attempt", 1)]).await;

        let second = launch.dispatch("recover").await;
        assert_eq!(stages_of(&second), [(EXECUTE, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", second.dispatched);
        assert_eq!(second.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        // The claim and the launch intent follow the last revision of the first wave.
        assert_eq!(launch.launched_model(EXECUTE, first.execution.revision + 2).await,
            format!("{}; the plan names this model", local_model(&planned)));
        launch.assert_lanes(2, &[(launch.plan.lane_of(PLAN), ModelLaneStatus::Completed, 0),
            (launch.plan.lane_of(EXECUTE), ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    /// The recovery itself still ends the expired first attempt and schedules the second one. The claim is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_with_another_model_is_not_claimed() {
        let mut launch = StageLaunch::create("stage-model-retry", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.store_revision(1).await;
        launch.store_revision(2).await;
        let (planned, other) = (launch.plan.model_id.clone(), launch.second_model.to_string());
        launch.selection_mut(STAGE_ID).model_id = other.clone();
        let error = launch.recovery_error().await;
        assert!(error.contains(&format!("routing stage {STAGE_ID} would launch {}", local_model(&other))), "{error}");
        // 3 compensated, 4 scheduled.
        launch.seeded.assert_revision(4, 2).await;
        let stage = launch.stored_stage(STAGE_ID).await;
        assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::Scheduled, 2));
        launch.selection_mut(STAGE_ID).model_id = planned.clone();
        launch.assert_other_models_refused(&[(STAGE_ID, other.as_str(), None)]).await;

        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.execution.stages[STAGE_ID].attempt, 2);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        // 5 claimed, 6 the launch intent.
        assert_eq!(launch.launched_model(STAGE_ID, 6).await,
            format!("{}; the plan names this model", local_model(&planned)));
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// As every plan that was stored before `routing_stage_models`. Nothing is compared, and the launch says so.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plan_that_names_no_model_starts_and_its_launch_says_so() {
        let mut launch = StageLaunch::create("stage-model-unnamed", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.select_again(None).await;
        let other = launch.second_model.to_string();
        launch.selection_mut(STAGE_ID).model_id = other.clone();
        let batch = launch.dispatch("lifecycle").await;
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        assert_eq!(launch.launched_model(STAGE_ID, 3).await, format!("{}; the plan names no model", local_model(&other)));
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The decision is stored as root, so that only the claim can refuse it. The cloud stage is not ready and has no
    /// launch, but it is a model stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plan_that_leaves_out_one_model_stage_is_not_claimed() {
        let mut launch = StageLaunch::create("stage-model-missing", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let named = launch.plan.selection.inner.diagnostic_payload["routing_stage_models"][STAGE_ID].clone();
        launch.select_again(Some(json!({ STAGE_ID: named }))).await;
        let error = launch.lifecycle_error().await;
        assert!(error.contains("routing_stage_models has no readable entry for model stage cloud-escalation"), "{error}");
        launch.seeded.assert_revision(1, 1).await;
        launch.assert_factory_not_called();
        launch.finish().await;
    }

    /// The foreign decision is approved and belongs to another run of the same login.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_or_foreign_selecting_decision_starts_nothing() {
        let mut launch = StageLaunch::create("stage-decision", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let checkout = launch.checkout.path().join("second");
        std::fs::create_dir(&checkout).expect("own checkout of the second plan");
        let second = StagePlan::create(&launch.seeded.authority, "stage-decision-b", ModelLaneRoutingPolicy::LocalFirst,
            ProviderKind::OfficialCli, launch.second_model, &checkout, None, false).await;
        let own = launch.plan.request.selecting_decision_id.clone();
        assert_ne!(second.request.selecting_decision_id, own);
        for (name, decision) in [("unknown", format!("{own}-unknown")), ("foreign", second.request.selecting_decision_id.clone())] {
            launch.plan.request.selecting_decision_id = decision;
            assert_eq!(launch.post("lifecycle", launch.payload()).await,
                (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "model_lane_error" })), "{name}");
            let error = launch.lifecycle_error().await;
            assert!(error.contains("model lane not found: routing selecting decision"), "{name}: {error}");
            launch.assert_nothing_started().await;
        }

        launch.plan.request.selecting_decision_id = own;
        let batch = launch.dispatch("lifecycle").await;
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// Damages one stored value at a time, as the owner of the database: the pointers of the execution, of its
    /// attempt and of its outbox command, the receipts that they name, the content of the execution and of the attempt,
    /// and the identity, lease and status of the attempt and the command.
    ///
    /// It replaces the attempt part of `ac9_rejects_policy_decision_projection_pointer_run_and_attempt_tamper` and
    /// `ac9_outbox_projection_and_pointer_tamper_fail_eventledger_replay`. The outbox no longer stores a `command_json`:
    /// its columns hold that content. Not proven: a damage of the scope columns, of `updated_at_unix_ms`, or of a row
    /// together with its receipt.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_routing_row_that_differs_from_its_receipt_is_not_read_and_not_recovered() {
        const EXECUTION: &str = "model_lane_routing_execution";
        const ATTEMPT: &str = "model_lane_routing_stage_attempt";
        const OUTBOX: &str = "model_lane_routing_outbox";
        const LEDGER: &str = "kernel_event_ledger";
        const NO_EXECUTION: &str = "routing transition execution";
        const NO_ATTEMPT: &str = "routing execution is missing its current attempt authority";
        const NO_COMMAND: &str = "routing execution is missing its current outbox authority";
        const OTHER_COMMAND: &str = "routing outbox projection/EventLedger identity mismatch";
        const OTHER_CONTEXT: &str = "routing execution projection does not bind its exact durable row";
        let launch = StageLaunch::create("stage-receipt", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        for revision in 1..=2 { launch.store_revision(revision).await; }
        let original = launch.seeded.snapshot().await.expect("the stored execution");
        let rows = launch.seeded.stored().await;
        let stage = &original.stages[STAGE_ID];
        {
            let storage = &launch.seeded.authority.storage;
            let (inspector, mutator) = (storage.test_inspector(), storage.test_mutator());
            let ledger = inspector.table_selector(LEDGER).await.expect("select the EventLedger");
            let mut keys = BTreeMap::new();
            let mut sequences = BTreeMap::new();
            for name in [EXECUTION, ATTEMPT, OUTBOX] {
                let table = inspector.table_selector(name).await.expect("select a routing table");
                let sequence = table.field("event_ledger_seq").expect("cataloged field");
                let stored = inspector.project(&table, &[sequence], RowFilter::All).await.expect("read the row as root");
                assert_eq!(stored.len(), 1, "{name}");
                keys.insert(name, stored[0].record_id.key_string().expect("string record key").to_owned());
                sequences.insert(name, stored[0].values["event_ledger_seq"].as_i64().expect("receipt sequence"));
            }
            let executions = inspector.table_selector(EXECUTION).await.expect("select the executions");
            let context = inspector.project(&executions, &[executions.field("context_hash").expect("cataloged field")], RowFilter::All)
                .await.expect("read the context hash as root").remove(0).values["context_hash"].as_str().expect("context hash").to_owned();
            let revision = i64::try_from(original.revision).expect("small revision");
            let lease = i64::try_from(stage.lease_expires_at_unix_ms.expect("the lease of the claim")).expect("lease in milliseconds");
            let command = format!("routing-command:{}:{STAGE_ID}:{}", original.execution_id, stage.attempt);
            let text = |value: &str| TestMutationValue::string(value);
            let number = TestMutationValue::i64;
            // The write merges, so this changes one value of the record.
            let record = |name: &str, value: &str| TestMutationValue::json(json!({ name: value }));
            let event = |id: &str| TestMutationValue::record(&ledger, id);
            let (execution_event, attempt_event) = (original.event_ledger_event_id.as_str(), stage.event_ledger_event_id.as_str());
            for (table, key, field, own, damaged, refusal) in [
                (EXECUTION, keys[EXECUTION].as_str(), "event_ledger_seq",
                    number(sequences[EXECUTION]), number(sequences[EXECUTION] + 1), NO_EXECUTION),
                (EXECUTION, keys[EXECUTION].as_str(), "event_ledger_event_id",
                    event(execution_event), event(attempt_event), NO_EXECUTION),
                (LEDGER, execution_event, "aggregate_id",
                    text(&original.execution_id), text("another-execution"), NO_EXECUTION),
                (ATTEMPT, keys[ATTEMPT].as_str(), "event_ledger_seq",
                    number(sequences[ATTEMPT]), number(sequences[ATTEMPT] + 1), NO_ATTEMPT),
                (ATTEMPT, keys[ATTEMPT].as_str(), "event_ledger_event_id",
                    event(attempt_event), event(execution_event), NO_ATTEMPT),
                (LEDGER, attempt_event, "aggregate_type", text(ATTEMPT), text(OUTBOX), NO_ATTEMPT),
                (OUTBOX, keys[OUTBOX].as_str(), "event_ledger_seq",
                    number(sequences[OUTBOX]), number(sequences[OUTBOX] + 1), NO_COMMAND),
                (OUTBOX, keys[OUTBOX].as_str(), "lease_owner", text("stopped-worker"), text("another-worker"), OTHER_COMMAND),
                (OUTBOX, keys[OUTBOX].as_str(), "fencing_token", text("stopped-fence"), text("another-fence"), OTHER_COMMAND),
                (OUTBOX, keys[OUTBOX].as_str(), "status", text("claimed"), text("pending"), NO_COMMAND),
                (EXECUTION, keys[EXECUTION].as_str(), "record_json",
                    record("trace_id", &original.trace_id), record("trace_id", "another-trace"), NO_EXECUTION),
                (EXECUTION, keys[EXECUTION].as_str(), "revision", number(revision), number(revision + 1), NO_EXECUTION),
                (EXECUTION, keys[EXECUTION].as_str(), "context_hash", text(&context), text(&"0".repeat(64)), OTHER_CONTEXT),
                (ATTEMPT, keys[ATTEMPT].as_str(), "record_json", record("expected_lane_id", &stage.expected_lane_id),
                    record("expected_lane_id", "another-lane"), NO_ATTEMPT),
                (ATTEMPT, keys[ATTEMPT].as_str(), "state", text("claimed"), text("scheduled"), NO_ATTEMPT),
                (ATTEMPT, keys[ATTEMPT].as_str(), "lease_owner", text("stopped-worker"), text("another-worker"), NO_ATTEMPT),
                (ATTEMPT, keys[ATTEMPT].as_str(), "fencing_token", text("stopped-fence"), text("another-fence"), NO_ATTEMPT),
                (ATTEMPT, keys[ATTEMPT].as_str(), "lease_expires_at_unix_ms", number(lease), number(lease + 1), NO_ATTEMPT),
                (OUTBOX, keys[OUTBOX].as_str(), "lease_expires_at_unix_ms", number(lease), number(lease + 1), OTHER_COMMAND),
                (OUTBOX, keys[OUTBOX].as_str(), "run_id", text(&original.run_id), text("another-run"), NO_COMMAND),
                (OUTBOX, keys[OUTBOX].as_str(), "command_id", text(&command), text("another-command"), NO_COMMAND),
                (OUTBOX, keys[OUTBOX].as_str(), "stage_id", text(STAGE_ID), text("another-stage"), NO_COMMAND),
                (OUTBOX, keys[OUTBOX].as_str(), "attempt", number(1), number(2), NO_COMMAND),
            ] {
                let name = format!("{table}.{field}");
                let selector = inspector.table_selector(table).await.expect("select the damaged table");
                let write = |value| TestFieldMutation::new(selector.field(field).expect("cataloged field"), value);
                mutator.update_row(&selector, key, &[write(damaged)]).await.unwrap_or_else(|error| panic!("damage {name}: {error}"));
                let damaged_rows = launch.seeded.stored().await;

                let read = signed_in(&launch.seeded.authority, ResourceAction::Read,
                    launch.seeded.store.routing_execution_snapshot(&original.execution_id)).await;
                match read {
                    // The store reports an execution that it cannot bind to its receipt as absent.
                    Ok(found) => assert!(refusal == NO_EXECUTION && found.is_none(), "{name}: {found:?}"),
                    Err(error) => assert!(refusal != NO_EXECUTION && error.to_string().contains(refusal), "{name}: {error}"),
                }
                let error = launch.recovery_error().await;
                assert!(error.contains(refusal), "{name}: {error}");
                assert_eq!(launch.seeded.stored().await, damaged_rows, "{name}: the refused recovery writes nothing");
                launch.assert_factory_not_called();
                assert_eq!(launch.coordinator.live_session_count(), 0, "{name}");

                mutator.update_row(&selector, key, &[write(own)]).await.unwrap_or_else(|error| panic!("restore {name}: {error}"));
                assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&original), "{name}");
                assert_eq!(launch.seeded.stored().await, rows, "{name}");
            }
        }

        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.execution.stages[STAGE_ID].attempt, 2);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The cancel comes after the launch intent of the stage, or after the last read before the start of its session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_before_the_session_start_calls_no_factory() {
        for (label, at_spawn) in [("stage-cancel-intent", false), ("stage-cancel-spawn", true)] {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
            let records = launch.stored_messages_and_artifacts().await;
            let hold = Hold::default();
            let (arrived, release) = (hold.arrived.clone(), hold.release.clone());
            if at_spawn {
                launch.coordinator.set_routing_before_pending_registration_pause_for_test(arrived, release);
            } else {
                launch.coordinator.set_routing_after_launch_intent_pause_for_test(arrived, release);
            }
            let ended = launch.cancel_at(&hold, label).await;
            launch.assert_factory_not_called();
            assert_eq!(launch.coordinator.pending_spawn_count_for_test(), 0);
            launch.assert_lanes(0, &[]).await;
            assert_eq!(launch.lane_events().await, Vec::<[Value; 5]>::new(), "{label}: no lane was stored");
            assert_eq!(launch.stored_messages_and_artifacts().await, records, "{label}");

            let recovered = launch.dispatch("recover").await;
            assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
            assert_eq!(recovered.execution, ended);
            launch.assert_factory_not_called();
            launch.finish().await;
        }
    }

    /// The factory has started its process and blocks in the load when the cancel comes. The session that it still
    /// returns is torn down and never becomes a lane.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_during_the_model_load_stores_no_lane_and_stops_the_process() {
        let launch = StageLaunch::create("stage-cancel-load", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let records = launch.stored_messages_and_artifacts().await;
        let load = Probe::hold(&launch.probe.hold_load);
        let ended = launch.cancel_at(&load, "model load").await;
        assert_eq!(launch.coordinator.pending_spawn_count_for_test(), 0);
        launch.assert_lanes(1, &[]).await;
        assert_eq!(launch.lane_events().await, Vec::<[Value; 5]>::new(), "no lane was stored");
        assert_eq!(launch.stored_messages_and_artifacts().await, records);

        let recovered = launch.dispatch("recover").await;
        assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
        assert_eq!(recovered.execution, ended);
        launch.assert_lanes(1, &[]).await;
        launch.finish().await;
    }

    /// As above, when the failed start of the cloud stage cancels the local stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_sibling_during_the_model_load_stores_no_lane_and_stops_the_process() {
        let launch = StageLaunch::create("stage-sibling-load", ModelLaneRoutingPolicy::ParallelDebate,
            End::CliStartFails { at_once: false }).await;
        let load = Probe::hold(&launch.probe.hold_load);
        let held = launch.hold_spawn_of(DEBATE_CLOUD);
        let order = async {
            let start = held.await;
            load.reached("model load").await;
            for stage in [DEBATE_LOCAL, DEBATE_CLOUD] { launch.assert_lease_of(stage).await; }
            assert!(!launch.coordinator.pending_spawns_are_cancelled_for_test());
            start.notify_one();
            timeout(Duration::from_secs(60), async {
                while !launch.coordinator.pending_spawns_are_cancelled_for_test() { sleep(Duration::from_millis(100)).await; }
            }).await.expect("the failure cancels the pending start of the local stage");
            assert_eq!(launch.stored_stage(DEBATE_LOCAL).await.state, ModelLaneRoutingStageStateKind::Cancelled);
            load.release.notify_one();
        };
        let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), order);
        let batch = dispatched(response);
        assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
            [(DEBATE_CLOUD, ModelLaneRoutingStageStateKind::Failed), (DEBATE_LOCAL, ModelLaneRoutingStageStateKind::Cancelled)]);
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!(ended, batch.execution);
        assert_eq!((ended.status, ended.stages.len()), (ModelLaneRoutingExecutionStatus::Failed, 2), "no join was scheduled");
        assert_eq!(ended.stages[DEBATE_LOCAL].detail.as_deref(), Some("routing sibling failed; immediate terminal cleanup"));
        assert_eq!(launch.coordinator.pending_spawn_count_for_test(), 0);
        launch.assert_lanes(1, &[]).await;
        assert_eq!(launch.lane_events().await, Vec::<[Value; 5]>::new(), "the local stage has no lane");
        launch.finish().await;
    }

    /// Recovery compensates revision 2 and schedules the next attempt in one covering transaction, so the second
    /// commit must see the first. The claim and the refusal without a launch follow in their own transactions.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_recovery_compensates_and_reschedules_an_expired_claim() {
        let launch = StageLaunch::create("stage-two-commits", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.store_revision(1).await;
        launch.store_revision(2).await;
        let batch = signed_in(&launch.seeded.authority, ResourceAction::Update, async {
            Ok(launch.coordinator.recover_routing_execution(&launch.plan.request.execution_id, Vec::new()).await)
        }).await.expect("signed-in Update").expect("recover the expired claim");
        // 3 compensated, 4 scheduled, 5 claimed, 6 failed.
        assert_eq!((batch.execution.revision, batch.execution.stages[STAGE_ID].attempt), (6, 2));
        let detail = batch.dispatched[0].detail.as_deref().expect("refusal detail");
        assert!(detail.contains("has no launch contract"), "{detail}");
        launch.seeded.assert_rows(&[("model_lane_routing_execution", 1), ("model_lane_routing_stage_attempt", 2),
            ("model_lane_routing_outbox", 2)]).await;
        let inspector = launch.seeded.authority.storage.test_inspector();
        for state in ["compensated", "failed"] {
            assert!(field_value_exists(&inspector, "model_lane_routing_stage_attempt", "state", state).await, "{state}");
        }
        drop(inspector);
        launch.finish().await;
    }

    /// Revokes the session of the login itself while the model of the stage generates, and lets the model end
    /// afterwards. Known limit: nothing can store the end of the session for the withdrawn login, so the
    /// session stays `Cancelling` in its slot until the shutdown closes it and leaves its lane open.
    async fn revoke_the_own_session_while_the_model_generates(label: &str, action: &str) {
        let release = Arc::new(Notify::new());
        let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::WhenReleased(release.clone())).await;
        if action == "recover" { launch.store_revision(1).await; }
        let payload = serde_json::to_value(&launch.plan.request).expect("routing request JSON");
        let own = launch.seeded.authority.identity.session_id.clone();
        let revoke = async {
            timeout(Duration::from_secs(60), launch.probe.generating.notified()).await.expect("the model generates");
            timeout(PUBLICATION, launch.seeded.authority.storage.revoke_session(&own)).await
                .expect("a session change does not wait for the model").expect("revoke the own session");
            let records = launch.seeded.rows("model_lane_authority").await;
            release.notify_one();
            records
        };
        let (response, records) = tokio::join!(launch.post(action, payload), revoke);
        assert_eq!(response, (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "launch_failed_closed" })));
        launch.seeded.assert_rows(&[("model_lane_authority", records)]).await;
        assert!(launch.stored_stage_is("in_flight").await && !launch.stored_stage_is("failed").await,
            "the stage keeps its last stored state");
        // No cloud stage: neither another attempt nor another outbox entry.
        launch.seeded.assert_rows(&[("model_lane_routing_stage_attempt", 1), ("model_lane_routing_outbox", 1)]).await;
        launch.assert_held().await;
        launch.finish_held().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_revoked_own_session_ends_the_running_stage_of_an_execution_without_an_output() {
        revoke_the_own_session_while_the_model_generates("stage-own-execute", "lifecycle").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_revoked_own_session_ends_the_running_stage_of_a_recovery_without_an_output() {
        revoke_the_own_session_while_the_model_generates("stage-own-recover", "recover").await;
    }

    /// The control of the two tests above.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unrelated_grant_is_revoked_while_the_model_generates_and_the_stage_completes() {
        for (label, action) in [("stage-other-execute", "lifecycle"), ("stage-other-recover", "recover")] {
            let release = Arc::new(Notify::new());
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::WhenReleased(release.clone())).await;
            if action == "recover" { launch.store_revision(1).await; }
            let other = launch.another_login().await;
            let revoke = async {
                timeout(Duration::from_secs(60), launch.probe.generating.notified()).await.expect("the model generates");
                launch.revoke_grant_of(&other).await;
                release.notify_one();
            };
            let (batch, ()) = tokio::join!(launch.dispatch(action), revoke);
            launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
            launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
            drop(other);
            launch.finish().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unrelated_grant_and_session_are_revoked_while_a_stage_loads_and_unloads_its_model() {
        for (label, action) in [("stage-load-execute", "lifecycle"), ("stage-load-recover", "recover")] {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
            if action == "recover" { launch.store_revision(1).await; }
            let other = launch.another_login().await;
            let (load, unload) = (Probe::hold(&launch.probe.hold_load), Probe::hold(&launch.probe.hold_unload));
            let revoke = async {
                load.reached("model load").await;
                launch.revoke_grant_of(&other).await;
                load.release.notify_one();
                unload.reached("model unload").await;
                launch.revoke_session_of(&other).await;
                unload.release.notify_one();
            };
            let (batch, ()) = tokio::join!(launch.dispatch(action), revoke);
            launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
            launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
            drop(other);
            launch.finish().await;
        }
    }

    /// The first heartbeat fires at once, so only the renewals after the revocation count.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unrelated_grant_is_revoked_while_a_stage_waits_for_its_authority_and_the_lease_is_renewed() {
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::create("stage-waiting", ModelLaneRoutingPolicy::OperatorLane, End::AtOnce).await;
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
        let attempt = batch.execution.stages[DECISION].attempt;
        let other = launch.another_login().await;
        launch.revoke_grant_of(&other).await;

        let lease = || async {
            let stage = launch.seeded.snapshot().await.expect("the stored execution").stages[DECISION].clone();
            assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::AwaitingAuthority, attempt));
            stage.lease_expires_at_unix_ms.expect("the lease of a waiting stage")
        };
        let revoked = Instant::now();
        let (mut last, mut renewals) = (lease().await, 0);
        while renewals < 2 || revoked.elapsed() <= Duration::from_secs(10) {
            assert!(revoked.elapsed() < Duration::from_secs(45), "{renewals} renewals after the revocation");
            sleep(Duration::from_millis(500)).await;
            let next = lease().await;
            if next > last { renewals += 1; }
            last = next;
        }
        let (status, cancelled) = launch.post("cancel",
            json!({ "execution_id": launch.plan.request.execution_id, "reason": "test over" })).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        drop(other);
        launch.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_http_recovery_ends_the_lane_of_a_failed_generation() {
        let launch = StageLaunch::create("stage-failed", ModelLaneRoutingPolicy::LocalFirst, End::Fail).await;
        launch.store_revision(1).await;
        let batch = launch.dispatch("recover").await;
        let stage = &batch.execution.stages[STAGE_ID];
        assert_eq!(stage.state, ModelLaneRoutingStageStateKind::Failed);
        let detail = stage.detail.as_deref().expect("failure detail");
        assert!(detail.contains(FAILURE), "{detail}");
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Failed, 0).await;
        launch.finish().await;
    }

    /// A lane stays bound to the Create grant of its launch. After that grant is withdrawn a recovery takes no
    /// other authority for the end of the candidate, not even a new Create grant of the same login.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lane_does_not_end_under_another_create_grant_than_that_of_its_launch() {
        let launch = StageLaunch::create("stage-no-create", ModelLaneRoutingPolicy::OperatorLane, End::AtOnce).await;
        launch.first_wave().await;
        let authority = &launch.seeded.authority;
        let creator = workspace_decision(authority, ResourceAction::Create).await;
        grant_action(authority, &creator, ResourceAction::Read).await;
        grant_action(authority, &creator, ResourceAction::Update).await;
        authority.storage.revoke_grant(&creator.grant_id).await.expect("withdraw the creator's grant");

        let payload = serde_json::to_value(&launch.plan.request).expect("routing request JSON");
        let refused = (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "launch_failed_closed" }));
        assert_eq!(launch.post("recover", payload.clone()).await, refused);
        launch.assert_held().await;
        assert!(!launch.stored_stage_is("awaiting_authority").await, "no request without a Create");
        assert!(!launch.stored_stage_is("failed").await && !launch.stored_stage_is("cancelled").await,
            "the decision stage stays recoverable");

        let renewed = grant_action(authority, &creator, ResourceAction::Create).await;
        assert_ne!(renewed, creator.grant_id);
        assert_eq!(launch.post("recover", payload).await, refused);
        launch.assert_held().await;

        // The cancel is stored. Its answer names the candidate, which it could not end either.
        assert_eq!(launch.post("cancel",
            json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })).await,
            launch.cancel_incomplete());
        let cancelled = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((cancelled.status, cancelled.cancel_reason.as_deref()),
            (ModelLaneRoutingExecutionStatus::Cancelled, Some("operator stop")));
        launch.assert_held().await;
        launch.finish_held().await;
    }

    /// The approval receipt is genuine, only the selecting decision is seeded. No policy has a stage after its
    /// authority stage, so the resumed execution ends without another launch. It retries the unload that failed
    /// when the operator was asked, and the authority change comes while that unload is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_acknowledgement_completes_the_execution_and_holds_no_publication_lock() {
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::open("stage-acknowledged", ModelLaneRoutingPolicy::OperatorLane,
            ProviderKind::OfficialCli, End::AtOnce, true).await;
        launch.probe.refuse_next_unload.store(true, Ordering::SeqCst);
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
        assert_eq!((launch.probe.unloads.load(Ordering::SeqCst), launch.coordinator.live_session_count()), (0, 1),
            "the candidate still waits for its cleanup");
        let seeded = &launch.seeded;
        let (response, payload) = launch.record_operator_answer("stage-acknowledged", &batch.execution).await;
        let other = launch.another_login().await;
        let unload = Probe::hold(&launch.probe.hold_unload);
        let revoke = async {
            unload.reached("retried unload").await;
            launch.revoke_grant_of(&other).await;
            unload.release.notify_one();
        };
        let (response_body, ()) = tokio::join!(launch.post("authority", payload), revoke);
        let completed = dispatched(response_body);
        assert!(completed.dispatched.is_empty(), "nothing is left to launch: {:?}", completed.dispatched);
        let stage = &completed.execution.stages[DECISION];
        assert_eq!((completed.execution.status, stage.state),
            (ModelLaneRoutingExecutionStatus::Succeeded, ModelLaneRoutingStageStateKind::Succeeded));
        assert_eq!(stage.output_message_ref.as_deref(), Some(response.message_id.as_str()));
        assert_eq!(seeded.snapshot().await.expect("the stored execution"), completed.execution);

        let (receipt, _) = signed_in(&seeded.authority, ResourceAction::Read,
            seeded.store.test_routing_authority_ack_receipt(&seeded.execution_id, DECISION)).await
            .expect("the acknowledgement receipt is stored");
        let handshake_role_authority::domain::Purpose::StageAcknowledgement(key) = &receipt.body.purpose else {
            panic!("not an acknowledgement: {:?}", receipt.body.purpose);
        };
        assert_eq!((key.execution_id.as_str(), key.stage_id.as_str(), Some(key.prior_receipt_ref.as_str())),
            (seeded.execution_id.as_str(), DECISION, launch.plan.selection.operator_authority_ref.as_deref()));
        drop(other);
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The refusal of an approval that already completed its stage.
    fn already_used() -> (StatusCode, Value) {
        (StatusCode::CONFLICT, json!({ "error": "routing_approval_already_used",
            "detail": "the stage has already succeeded with this approval" }))
    }

    /// The operator names the execution, the stage and the candidate. The server stores the answer once, and nothing for
    /// a request that it refuses.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_approval_without_a_message_stores_its_answer_and_completes_the_execution() {
        const DECISION: &str = "operator-decision";
        let bad_request = || (StatusCode::BAD_REQUEST, json!({ "error": "bad_request" }));
        let launch = StageLaunch::open("stage-unnamed-answer", ModelLaneRoutingPolicy::OperatorLane,
            ProviderKind::OfficialCli, End::AtOnce, true).await;
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
        let counts = launch.stored_messages_and_artifacts().await;

        let approval = launch.approval_of(&batch.execution, DECISION);
        let changed = |change: &dyn Fn(&mut Value)| { let mut other = approval.clone(); change(&mut other); other };
        for (name, refused) in [
            ("another execution", changed(&|other| other["execution_id"] = "another-execution".into())),
            ("another run", changed(&|other| other["routing_request"]["context"]["trace_id"] = "another-trace".into())),
            ("no such stage", changed(&|other| other["stage_id"] = "no-such-stage".into())),
            ("a model stage", changed(&|other| other["stage_id"] = "operator-candidate".into())),
            ("no candidate", changed(&|other| { other.as_object_mut().expect("the body").remove("candidate"); })),
            ("a candidate and a message", changed(&|other| other["message_id"] = "a-message".into())),
        ] {
            assert_eq!(launch.post("authority", refused).await, bad_request(), "{name}");
        }
        let candidate_changed = (StatusCode::CONFLICT, json!({ "error": "routing_approval_candidate_changed",
            "detail": "the stage asks about another candidate or in another attempt; nothing was stored" }));
        for (field, value) in [("artifact_ref", json!("artifact://another")), ("artifact_sha256", json!("0".repeat(64))),
            ("attempt", json!(2))] {
            assert_eq!(launch.post("authority", changed(&|other| other["candidate"][field] = value.clone())).await,
                candidate_changed, "another {field}");
        }
        for (name, unread) in [
            ("a misspelled message_id", changed(&|other| other["messageId"] = "a-message".into())),
            ("a null message_id", changed(&|other| other["message_id"] = Value::Null)),
            ("a null candidate", changed(&|other| other["candidate"] = Value::Null)),
            ("an unknown field of the candidate", changed(&|other| other["candidate"]["stage_id"] = DECISION.into())),
        ] {
            let (status, body) = launch.raw_answer_to("authority", unread).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {}", String::from_utf8_lossy(&body));
        }
        // An empty id is not a missing one.
        let blank = changed(&|other| {
            other.as_object_mut().expect("the body").remove("candidate");
            other["message_id"] = "".into();
        });
        assert_eq!(launch.post("authority", blank).await,
            (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "model_lane_error" })));
        assert_eq!(launch.stored_messages_and_artifacts().await, counts, "a refused approval stores no answer");

        let completed = dispatched(launch.post("authority", approval.clone()).await);
        let stage = &completed.execution.stages[DECISION];
        assert_eq!((completed.execution.status, stage.state),
            (ModelLaneRoutingExecutionStatus::Succeeded, ModelLaneRoutingStageStateKind::Succeeded));
        let answers = launch.answers_to(&batch.execution, DECISION).await;
        let [answer] = answers.as_slice() else { panic!("one answer: {answers:?}") };
        let execution_id = &launch.seeded.execution_id;
        assert_eq!(answer.message_id, format!("routing-authority-response:{execution_id}:{DECISION}:1"));
        assert_eq!(stage.output_message_ref.as_ref(), Some(&answer.message_id));
        assert_eq!((&answer.authority, &answer.kind), (&ModelLaneAuthority::OperatorDecision, &ModelLaneMessageKind::Status));
        assert_eq!(Some(&answer.from_lane_id), stage.lane_id.as_ref());
        assert_eq!(answer.operator_decision_ref, launch.plan.selection.operator_authority_ref);
        // The answer approves the input. The output of the candidate is only named.
        assert_eq!(answer.payload_sha256, launch.plan.request.context.initial_input_sha256);
        let candidate = &batch.execution.stages["operator-candidate"];
        assert_eq!(answer.diagnostic_payload["candidate_artifact_ref"], json!(candidate.output_ref));
        assert_eq!(answer.diagnostic_payload["candidate_artifact_sha256"], json!(candidate.output_sha256));
        signed_in(&launch.seeded.authority, ResourceAction::Read,
            launch.seeded.store.test_routing_authority_ack_receipt(execution_id, DECISION)).await
            .expect("the acknowledgement receipt is stored");

        let counts = launch.stored_messages_and_artifacts().await;
        assert_eq!(launch.post("authority", approval.clone()).await, already_used(), "the stage has ended with it");
        assert_eq!(launch.stored_messages_and_artifacts().await, counts);
        launch.assert_write_refused("a later write turns the success into a failure", one_later(&completed.execution,
            ModelLaneRoutingExecutionStatus::Failed,
            in_state(&completed.execution.stages[DECISION], ModelLaneRoutingStageStateKind::Failed))).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// An earlier approval stored its answer and then failed, here because nothing went on after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repeated_operator_approval_uses_the_answer_that_is_already_stored() {
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::open("stage-repeated-answer", ModelLaneRoutingPolicy::OperatorLane,
            ProviderKind::OfficialCli, End::AtOnce, true).await;
        let batch = launch.dispatch("lifecycle").await;
        let mut answer = launch.operator_answer("stage-repeated-answer", &batch.execution).await;
        answer.message_id = format!("routing-authority-response:{}:{DECISION}:1", launch.seeded.execution_id);
        answer.message_span_id = "span-of-the-first-answer".into();
        answer.idempotency_key = answer.message_id.clone();
        let stored = signed_in(&launch.seeded.authority, ResourceAction::Create, launch.seeded.store.record_message(answer)).await
            .expect("the answer of the first approval");

        let completed = dispatched(launch.post("authority", launch.approval_of(&batch.execution, DECISION)).await);
        assert_eq!(completed.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        assert_eq!(completed.execution.stages[DECISION].output_message_ref.as_ref(), Some(&stored.message_id));
        let answers = launch.answers_to(&batch.execution, DECISION).await;
        let spans: Vec<_> = answers.iter().map(|answer| answer.message_span_id.as_str()).collect();
        assert_eq!(spans, ["span-of-the-first-answer"], "no second answer");
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// A double click. Two equal approvals arrive together, and then again while the first is held after its capture, so
    /// that the second one completes the stage under it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_equal_operator_approvals_at_once_complete_the_stage_once() {
        const DECISION: &str = "operator-decision";
        for (label, held) in [("stage-double-click", false), ("stage-overtaken-click", true)] {
            let launch = StageLaunch::open(label, ModelLaneRoutingPolicy::OperatorLane,
                ProviderKind::OfficialCli, End::AtOnce, true).await;
            let batch = launch.dispatch("lifecycle").await;
            let approval = launch.approval_of(&batch.execution, DECISION);
            let (first, second) = if held {
                let hold = launch.hold_acknowledgement();
                let overtake = async {
                    hold.reached("acknowledgement").await;
                    let second = launch.post("authority", approval.clone()).await;
                    hold.release.notify_one();
                    second
                };
                let (first, second) = tokio::join!(launch.post("authority", approval.clone()), overtake);
                assert_eq!(second.0, StatusCode::OK, "{label}: {}", second.1);
                (first, second)
            } else {
                tokio::join!(launch.post("authority", approval.clone()), launch.post("authority", approval.clone()))
            };
            let (completed, refused) = if first.0 == StatusCode::OK { (first, second) } else { (second, first) };
            let completed = dispatched(completed);
            assert_eq!(refused, already_used(), "{label}");
            let answers = launch.answers_to(&batch.execution, DECISION).await;
            let [answer] = answers.as_slice() else { panic!("{label}: one answer: {answers:?}") };
            let stored = launch.seeded.snapshot().await.expect("the stored execution");
            assert_eq!((stored.status, stored.stages[DECISION].output_message_ref.as_ref()),
                (ModelLaneRoutingExecutionStatus::Succeeded, Some(&answer.message_id)), "{label}");
            assert_eq!(stored, completed.execution, "{label}");
            // The read refuses a second receipt of the stage.
            signed_in(&launch.seeded.authority, ResourceAction::Read,
                launch.seeded.store.test_routing_authority_ack_receipt(&launch.seeded.execution_id, DECISION)).await
                .expect("one acknowledgement receipt");
            launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
            launch.finish().await;
        }
    }

    /// The lease of the waiting stage is renewed between the capture and the acknowledgement. One renewal does not matter
    /// to the operator. After a second one the approval completes nothing and says so, and the same request succeeds later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_approval_is_captured_once_more_after_a_renewal_of_the_lease() {
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::open("stage-renewed-approval", ModelLaneRoutingPolicy::OperatorLane,
            ProviderKind::OfficialCli, End::AtOnce, true).await;
        let batch = launch.dispatch("lifecycle").await;
        let approval = launch.approval_of(&batch.execution, DECISION);
        for renewals in [2, 1] {
            let mut hold = launch.hold_acknowledgement();
            let renew = async {
                for renewal in 1..=renewals {
                    hold.reached("acknowledgement").await;
                    launch.pass_a_renewal().await;
                    let release = hold.release.clone();
                    if renewal < renewals { hold = launch.hold_acknowledgement(); }
                    release.notify_one();
                }
            };
            let (answer, ()) = tokio::join!(launch.post("authority", approval.clone()), renew);
            let stored = launch.seeded.snapshot().await.expect("the stored execution");
            if renewals == 2 {
                assert_eq!(answer, (StatusCode::CONFLICT, json!({ "error": "routing_execution_changed", "detail":
                    "another write came in while the approval was checked; nothing was completed, send the same request again" })));
                assert_eq!(stored.stages[DECISION].state, ModelLaneRoutingStageStateKind::AwaitingAuthority);
            } else {
                assert_eq!(dispatched(answer).execution, stored);
                assert_eq!(stored.status, ModelLaneRoutingExecutionStatus::Succeeded);
            }
            assert_eq!(launch.answers_to(&batch.execution, DECISION).await.len(), 1, "one answer");
        }
        signed_in(&launch.seeded.authority, ResourceAction::Read,
            launch.seeded.store.test_routing_authority_ack_receipt(&launch.seeded.execution_id, DECISION)).await
            .expect("one acknowledgement receipt");
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The worker that asked has stopped and its lease has ended. Red when the answer is stored before that is seen.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_approval_after_the_lease_has_ended_stores_no_answer() {
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::open("stage-lapsed-approval", ModelLaneRoutingPolicy::OperatorLane,
            ProviderKind::OfficialCli, End::AtOnce, true).await;
        let batch = launch.dispatch("lifecycle").await;
        // Just after a renewal, so that no other one meets the change. The next one is refused, because the lease has ended.
        launch.pass_a_renewal().await;
        let mut lapsed = launch.seeded.snapshot().await.expect("the stored execution");
        let revision = lapsed.revision;
        lapsed.revision += 1;
        let stage = lapsed.stages.get_mut(DECISION).expect("the waiting stage");
        stage.lease_expires_at_unix_ms = Some(now_ms() - 1_000);
        stage.updated_at_unix_ms = now_ms();
        let stage = stage.clone();
        let events = required_events(&lapsed, &stage, "heartbeat", "claimed");
        launch.seeded.commit(revision, "claimed", (lapsed, stage, events)).await.expect("store the ended lease");

        let (stored, counts) = (launch.seeded.stored().await, launch.stored_messages_and_artifacts().await);
        assert_eq!(launch.post("authority", launch.approval_of(&batch.execution, DECISION)).await,
            (StatusCode::BAD_REQUEST, json!({ "error": "bad_request" })));
        assert_eq!(launch.stored_messages_and_artifacts().await, counts, "no answer is stored");
        assert_eq!(launch.seeded.stored().await, stored, "no routing row changes");
        let (status, cancelled) = launch.post("cancel",
            json!({ "execution_id": launch.plan.request.execution_id, "reason": "test over" })).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        launch.finish().await;
    }

    /// The operator cannot answer for a validator, and no answer is stored for the attempt.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_approval_without_a_message_is_refused_for_a_validator_stage() {
        const VERDICT: &str = "validator-verdict";
        let launch = StageLaunch::create("stage-unnamed-verdict", ModelLaneRoutingPolicy::ValidatorLane, End::AtOnce).await;
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.execution.stages[VERDICT].state, ModelLaneRoutingStageStateKind::AwaitingAuthority);
        let counts = launch.stored_messages_and_artifacts().await;
        assert_eq!(launch.post("authority", launch.approval_of(&batch.execution, VERDICT)).await,
            (StatusCode::BAD_REQUEST, json!({ "error": "bad_request" })));
        assert_eq!(launch.stored_messages_and_artifacts().await, counts);
        assert_eq!(launch.stored_stage(VERDICT).await.state, ModelLaneRoutingStageStateKind::AwaitingAuthority);
        // The heartbeat of the waiting stage ends with its execution.
        let (status, cancelled) = launch.post("cancel",
            json!({ "execution_id": launch.plan.request.execution_id, "reason": "test over" })).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        launch.finish().await;
    }

    /// The database computes the hash of the approved artifact itself, from a text with escaped control characters.
    /// Red when an artifact with that hash is refused, or when a stage stores its output with another hash.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_approved_artifact_with_colour_codes_is_acknowledged_and_its_receipt_can_be_read() {
        const DECISION: &str = "operator-decision";
        const COLOURED: &str = "\u{1b}[32mdone\u{1b}[0m";
        let launch = StageLaunch::open(COLOURED_ARTIFACT, ModelLaneRoutingPolicy::OperatorLane,
            ProviderKind::OfficialCli, End::AtOnce, true).await;
        *launch.probe.local_output.lock().expect("local output") = Some(COLOURED);
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
        let seeded = &launch.seeded;

        let candidate = batch.execution.stages.values().find(|stage| stage.stage_id != DECISION).expect("the candidate");
        let inspector = seeded.authority.storage.test_inspector();
        let table = inspector.table_selector("model_lane_authority").await.expect("select the ModelLane authority");
        let field = |name: &str| table.field(name).expect("cataloged field");
        let stored: Vec<Value> = inspector.project(&table, &[field("record_json")], RowFilter::FieldEquals {
            field: field("aggregate_id"),
            value: format!("routing-output-binding:{}:{}:{}", seeded.execution_id, candidate.stage_id, candidate.attempt).as_str().into(),
        }).await.expect("read the output of the candidate as root").into_iter()
            .map(|row| serde_json::from_str(row.values["record_json"].as_str().expect("record text")).expect("record JSON"))
            .collect();
        let [output] = stored.as_slice() else { panic!("one output of the candidate: {stored:?}") };
        assert_eq!(output["payload_json"]["typed_output"]["proposal"], COLOURED);
        let escaped = serde_json::to_vec(&output["payload_json"]).expect("the text of the output");
        assert_eq!(output["artifact_sha256"], hex::encode(Sha256::digest(escaped)));
        assert_eq!(output["artifact_sha256"], json!(candidate.output_sha256));

        let (response, payload) = launch.record_operator_answer(COLOURED_ARTIFACT, &batch.execution).await;
        let completed = dispatched(launch.post("authority", payload).await);
        assert_eq!(completed.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        assert_eq!(completed.execution.stages[DECISION].output_sha256.as_ref(), Some(&response.payload_sha256));
        let (receipt, _) = signed_in(&seeded.authority, ResourceAction::Read,
            seeded.store.test_routing_authority_ack_receipt(&seeded.execution_id, DECISION)).await
            .expect("the acknowledgement receipt can be read");
        assert_eq!(receipt.body.subject.sha256.to_hex(), promoted_artifact_hash(COLOURED_ARTIFACT));
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The cloud stage is an official CLI, whose lane is not a cloud lane for the store. The join over an ended
    /// cloud lane is in `swarm_orchestration::tests::stage_enrollment`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_debate_joins_the_outputs_of_two_ended_lanes_and_completes() {
        let launch = StageLaunch::create("stage-debate", ModelLaneRoutingPolicy::ParallelDebate, End::AtOnce).await;
        let batch = launch.first_wave().await;
        assert_eq!((batch.dispatched.len(), batch.execution.status), (2, ModelLaneRoutingExecutionStatus::Running));
        for stage in [DEBATE_LOCAL, DEBATE_CLOUD] {
            let stage = &batch.execution.stages[stage];
            assert_eq!(stage.state, ModelLaneRoutingStageStateKind::Succeeded, "{}: {:?}", stage.stage_id, stage.detail);
        }
        launch.assert_lanes(2, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Completed, 0),
            (launch.plan.lane_of(DEBATE_CLOUD), ModelLaneStatus::Completed, 0)]).await;
        launch.assert_join_completes().await;
        launch.finish().await;
    }

    /// The candidate succeeds, and then the review is refused. The refused review leaves no output of any kind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_malformed_cloud_review_is_refused_without_an_artifact_or_a_message() {
        const CANDIDATE: &str = "local-candidate";
        const REVIEW: &str = "cloud-review";
        for (label, output, refusal) in [
            ("stage-review-verdict", r#"{"verdict":null,"review":"checked"}"#, "cloud-review output must be a typed JSON verdict"),
            ("stage-review-blank", r#"{"verdict":"accept","review":" "}"#, "cloud-review output requires a nonblank review"),
        ] {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::CloudReview, End::AtOnce).await;
            *launch.probe.cli_output.lock().expect("CLI output") = Some(output);
            let batch = launch.first_wave().await;
            assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
                [(CANDIDATE, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
            let stored = launch.stored_messages_and_artifacts().await;

            let error = launch.recovery_error().await;
            assert!(error.contains(refusal), "{error}");
            let left = launch.seeded.snapshot().await.expect("the stored execution");
            let review = &left.stages[REVIEW];
            assert_eq!((left.status, review.state, review.attempt),
                (ModelLaneRoutingExecutionStatus::Running, ModelLaneRoutingStageStateKind::InFlight, 1));
            assert!(review.output_ref.is_none() && review.output_message_ref.is_none() && review.output_payload.is_none(),
                "{review:?}");
            assert_eq!(launch.stored_messages_and_artifacts().await, stored, "the refused review stores nothing");
            launch.assert_lanes(2, &[(launch.plan.lane_of(CANDIDATE), ModelLaneStatus::Completed, 0),
                (launch.plan.lane_of(REVIEW), ModelLaneStatus::Cancelled, 0)]).await;
            launch.finish().await;
        }
    }

    /// The review reads the candidate and answers with a verdict, which is stored as one artifact and one critique.
    ///
    /// The in-process CLI session answers with the plain JSON text. For the event log of a Codex session see
    /// [`a_cloud_review_of_codex_is_its_answer_and_not_its_event_log`].
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plain_text_cloud_review_stores_its_verdict_and_completes_the_execution() {
        const CANDIDATE: &str = "local-candidate";
        const REVIEW: &str = "cloud-review";
        let launch = StageLaunch::create("stage-review-accept", ModelLaneRoutingPolicy::CloudReview, End::AtOnce).await;
        *launch.probe.cli_output.lock().expect("CLI output") = Some(r#"{"verdict":"accept","review":"checked"}"#);
        let batch = launch.first_wave().await;
        assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
            [(CANDIDATE, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Running);
        let [messages, artifacts] = launch.stored_messages_and_artifacts().await;

        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
            [(REVIEW, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        assert_eq!(launch.seeded.snapshot().await.expect("the stored execution"), batch.execution);
        launch.assert_latest_input(&batch.execution.stages[CANDIDATE]);
        let review = &batch.execution.stages[REVIEW];
        assert_eq!(review.output_payload.as_ref().expect("review output")["typed_output"],
            json!({ "schema_id": "hsk.model_lane_cloud_review_verdict@1", "verdict": "accept", "review": "checked" }));
        assert_eq!(launch.stored_messages_and_artifacts().await, [messages + 1, artifacts + 1]);
        let replay = launch.plan.replay(&launch.seeded.authority).await;
        let critiques: Vec<_> = replay.messages.iter()
            .filter(|message| message.kind == ModelLaneMessageKind::Critique
                && message.from_lane_id == launch.plan.lane_of(REVIEW))
            .collect();
        assert_eq!(critiques.len(), 1, "{critiques:?}");
        assert_eq!((Some(&critiques[0].message_id), Some(&critiques[0].payload_ref), Some(&critiques[0].payload_sha256)),
            (review.output_message_ref.as_ref(), review.output_ref.as_ref(), review.output_sha256.as_ref()));
        launch.assert_lanes(2, &[(launch.plan.lane_of(CANDIDATE), ModelLaneStatus::Completed, 0),
            (launch.plan.lane_of(REVIEW), ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    /// Codex writes an event log. Its last message is the verdict; without a message the stage fails and nothing of
    /// the log is stored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cloud_review_of_codex_is_its_answer_and_not_its_event_log() {
        const REVIEW: &str = "cloud-review";
        const ANSWERED: &str = concat!(
            r#"{"type":"thread.started","thread_id":"t"}"#, "\n",
            r#"{"type":"item.completed","item":{"id":"0","type":"agent_message","text":"I read the candidate."}}"#, "\n",
            r#"{"type":"item.completed","item":{"id":"1","type":"command_execution","command":"LOG","status":"completed"}}"#, "\n",
            r#"{"type":"item.completed","item":{"id":"2","type":"agent_message","text":"{\"verdict\":\"accept\",\"review\":\"checked\"}"}}"#, "\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#, "\n",
        );
        const SILENT: &str = concat!(
            r#"{"type":"item.completed","item":{"id":"1","type":"command_execution","command":"LOG","status":"completed"}}"#, "\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#, "\n",
        );
        for (label, log, answered) in [("stage-review-codex", ANSWERED, true), ("stage-review-silent", SILENT, false)] {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::CloudReview, End::AtOnce).await;
            *launch.probe.cli_output.lock().expect("CLI output") = Some(log);
            launch.probe.cli_is_codex.store(true, Ordering::SeqCst);
            launch.first_wave().await;
            let stored = launch.stored_messages_and_artifacts().await;
            let batch = launch.dispatch("recover").await;
            let review = &batch.execution.stages[REVIEW];
            if answered {
                assert_eq!(review.state, ModelLaneRoutingStageStateKind::Succeeded, "{:?}", review.detail);
                assert_eq!(review.output_payload.as_ref().expect("review output")["typed_output"],
                    json!({ "schema_id": "hsk.model_lane_cloud_review_verdict@1", "verdict": "accept", "review": "checked" }));
            } else {
                assert_eq!(review.state, ModelLaneRoutingStageStateKind::Failed, "{:?}", review.detail);
                let detail = review.detail.as_deref().expect("failure detail");
                assert!(detail.contains("gave no answer") && !detail.contains("LOG"), "{detail}");
                assert!(review.output_ref.is_none() && review.output_payload.is_none(), "{review:?}");
                assert_eq!(launch.stored_messages_and_artifacts().await, stored, "nothing of the log is stored");
            }
            launch.finish().await;
        }
    }

    /// The cloud stage writes the plan and the local stage then gets it as its input. The in-process CLI session
    /// answers with plain text, see [`a_plain_text_cloud_review_stores_its_verdict_and_completes_the_execution`].
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_plain_text_cloud_plan_is_the_input_of_the_local_stage_that_completes_the_execution() {
        const PLAN: &str = "cloud-plan";
        const EXECUTE: &str = "local-execute";
        let policy = ModelLaneRoutingPolicy::CloudPlanLocalExecute;
        let launch = StageLaunch::create("stage-cloud-plan", policy, End::AtOnce).await;
        let batch = launch.first_wave().await;
        assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
            [(PLAN, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Running);

        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
            [(EXECUTE, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        assert_eq!(launch.seeded.snapshot().await.expect("the stored execution"), batch.execution);
        let plan = &batch.execution.stages[PLAN];
        assert_eq!(plan.output_payload.as_ref().expect("the plan")["typed_output"]["proposal"], CLI_OUTPUT);
        launch.assert_latest_input(plan);
        assert!(batch.execution.stages[EXECUTE].input_refs.contains(plan.output_ref.as_ref().expect("plan reference")));
        launch.assert_output(&launch.plan, &batch, EXECUTE).await;
        launch.assert_lanes(2, &[(launch.plan.lane_of(PLAN), ModelLaneStatus::Completed, 0),
            (launch.plan.lane_of(EXECUTE), ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    /// The BYOK lane is stored directly, with genuine consent records, and has ended. This proves that such a
    /// stage is refused before a generation. It does not prove the delayed launch that would leave such a lane
    /// behind: the coordinator cannot launch a BYOK stage today.
    ///
    /// A stage that fails cancels its running sibling, so the first stage is held before it reads its lane. The
    /// cloud stage waits there for the end of the local one. When the local stage comes first, it is cancelled
    /// there and starts nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_seeded_ended_cloud_lane_is_refused_before_a_generation() {
        let launch = StageLaunch::open("stage-cloud-refused", ModelLaneRoutingPolicy::ParallelDebate,
            ProviderKind::ByokCloud, End::AtOnce, false).await;
        let stored = launch.store_ended_cloud_lane().await;
        let first = Hold::default();
        launch.coordinator.set_routing_after_launch_intent_pause_for_test(first.arrived.clone(), first.release.clone());
        let order = async {
            first.reached("launch intent").await;
            timeout(Duration::from_secs(60), async {
                loop {
                    let stages = launch.seeded.snapshot().await.expect("the stored execution").stages;
                    let (local, cloud) = (&stages[DEBATE_LOCAL], &stages[DEBATE_CLOUD]);
                    match (local.state, cloud.state) {
                        (ModelLaneRoutingStageStateKind::Succeeded, ModelLaneRoutingStageStateKind::InFlight)
                            if launch.coordinator.live_session_count() == 0 => {
                            assert!(now_ms() < cloud.lease_expires_at_unix_ms.expect("the lease of the held stage"),
                                "the test needs the local stage to end within the 30 s lease of the held one: this machine was too slow");
                            break;
                        }
                        (ModelLaneRoutingStageStateKind::Cancelled, ModelLaneRoutingStageStateKind::Failed) => break,
                        _ => sleep(Duration::from_millis(100)).await,
                    }
                }
            }).await.expect("the stage that is not held ends");
            first.release.notify_one();
        };
        let (batch, ()) = tokio::join!(launch.dispatch("lifecycle"), order);
        let (local, cloud) = (&batch.execution.stages[DEBATE_LOCAL], &batch.execution.stages[DEBATE_CLOUD]);
        assert_eq!(cloud.state, ModelLaneRoutingStageStateKind::Failed, "{:?}", cloud.detail);
        let detail = cloud.detail.as_deref().expect("refusal detail");
        assert!(detail.contains("cannot launch its cloud lane again"), "{detail}");
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Failed);
        // The cloud stage starts no session in either order.
        match local.state {
            ModelLaneRoutingStageStateKind::Succeeded =>
                launch.assert_lanes(1, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Completed, 0)]).await,
            ModelLaneRoutingStageStateKind::Cancelled => {
                launch.assert_lanes(0, &[]).await;
                assert!(launch.stored_lane_statuses().await.is_empty(), "the local stage has no lane");
            }
            state => panic!("{state:?}: {:?}", local.detail),
        }
        assert!(launch.plan.replay(&launch.seeded.authority).await.lanes.contains(&stored), "the cloud lane is unchanged");
        launch.finish().await;
    }

    /// The start of the cloud session is held until the local stage generates, so the order is fixed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_launch_cancels_the_generating_sibling_and_a_recovery_starts_nothing() {
        let launch = StageLaunch::create("stage-sibling-cancel", ModelLaneRoutingPolicy::ParallelDebate,
            End::CliStartFails { at_once: false }).await;
        let held = launch.hold_spawn_of(DEBATE_CLOUD);
        let order = async {
            let start = held.await;
            launch.wait_for_generation_of(DEBATE_LOCAL).await;
            launch.assert_lease_of(DEBATE_CLOUD).await;
            start.notify_one();
        };
        let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), order);
        let batch = dispatched(response);
        assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
            [(DEBATE_CLOUD, ModelLaneRoutingStageStateKind::Failed), (DEBATE_LOCAL, ModelLaneRoutingStageStateKind::Cancelled)]);
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!(ended, batch.execution);
        assert_eq!((ended.status, ended.stages.len()), (ModelLaneRoutingExecutionStatus::Failed, 2), "no join was scheduled");
        let (local, cloud) = (&ended.stages[DEBATE_LOCAL], &ended.stages[DEBATE_CLOUD]);
        assert_eq!((cloud.state, cloud.attempt), (ModelLaneRoutingStageStateKind::Failed, 1));
        assert!(cloud.detail.as_deref().is_some_and(|detail| detail.contains(FAILURE)), "{:?}", cloud.detail);
        assert_eq!((local.state, local.attempt, local.detail.as_deref()), (ModelLaneRoutingStageStateKind::Cancelled, 1,
            Some("routing sibling failed; immediate terminal cleanup")));
        assert!(local.lease_owner.is_none() && local.fencing_token.is_none() && local.lease_expires_at_unix_ms.is_none());

        // One start and one end. `finish` checks that the only process has one stored STOP.
        let lanes = [(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Cancelled, 0)];
        launch.assert_lanes(1, &lanes).await;
        let events = launch.lane_events().await;
        assert_eq!(events.len(), 2, "{events:?}");

        // The failed launch is stored on its own lane, which names no process. The coordinator only logs a lane that
        // it cannot store and adds the reason to the detail of the stage.
        let cloud_lane_id = launch.plan.lane_of(DEBATE_CLOUD);
        let stored = launch.plan.replay(&launch.seeded.authority).await.lanes;
        let failed = stored.iter().find(|lane| lane.lane_id == cloud_lane_id)
            .unwrap_or_else(|| panic!("the failed cloud lane is stored: {:?}", cloud.detail));
        assert_eq!((&failed.kind, &failed.status, &failed.recovery_state, failed.restart_generation),
            (&ModelLaneKind::CliModel, &ModelLaneStatus::Failed, &ModelLaneRecoveryState::Reclaimable, 0));
        assert_eq!(failed.failstate_code.as_deref(), Some("factory_failed"));
        let failure = format!("dexterity/{}/{cloud_lane_id}/factory_failed", launch.plan.run.run_id);
        assert_eq!(failed.startup_failure_ref, Some(format!("startup-failure://{failure}")));
        assert_eq!(failed.reason_ref, Some(format!("reason://{failure}")));
        assert_eq!((failed.process_ownership_ref.as_deref(), failed.no_os_process_reason_ref.as_deref()),
            (None, Some(format!("no-os-process://factory-create-failed/{cloud_lane_id}").as_str())));
        let cloud_events = launch.lane_events_of(cloud_lane_id).await;
        assert_eq!(cloud_events.len(), 1, "{cloud_events:?}");
        let compensated = launch.probe.compensated.lock().expect("compensation probe").clone();
        assert_eq!(compensated.len(), 1, "the failed start is cleaned up once");
        assert_eq!(failed.session_id, format!("swarm-session:{}", compensated[0]));

        let recovered = launch.dispatch("recover").await;
        assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
        assert_eq!(recovered.execution, ended);
        assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&ended));
        launch.assert_lanes(1, &lanes).await;
        assert_eq!(launch.lane_events().await, events);
        assert_eq!(launch.plan.replay(&launch.seeded.authority).await.lanes, stored);
        assert_eq!(launch.lane_events_of(cloud_lane_id).await, cloud_events);
        assert_eq!(launch.probe.instances.lock().expect("instance probe").len(), 2, "the recovery did not call the factory");
        launch.finish().await;
    }

    /// The cloud stage is refused before its provider is called, and another run already has the denial of its lane
    /// name. Red without the match on `CLOUD_LANE_NAME_INDEX` in `deny_cloud_launch`: the error of the unique index
    /// leaves the stage unsettled, and the route answers with an error. The coordinator cannot launch a BYOK stage
    /// today, so every such stage ends here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cloud_stage_whose_lane_name_another_run_was_refused_fails_with_its_denial() {
        let launch = StageLaunch::open("stage-cloud-name-refused", ModelLaneRoutingPolicy::ParallelDebate,
            ProviderKind::ByokCloud, End::CliStartFails { at_once: false }, false).await;
        let mut elsewhere = launch.launched_lane(DEBATE_CLOUD);
        let plan = elsewhere.projection_plan_ref.clone().expect("the plan of the cloud stage");
        elsewhere.run_id = "run-elsewhere".into();
        let refused = signed_in(&launch.seeded.authority, ResourceAction::Create, launch.seeded.store.record_lane(elsewhere))
            .await.expect_err("the other run has no stored plan");
        assert!(matches!(&refused, ModelLaneError::InvalidInput(reason)
            if reason.starts_with("CX-MM-007 cloud lane launch denied for run_id run-elsewhere ")), "{refused}");

        let held = launch.hold_spawn_of(DEBATE_CLOUD);
        let order = async {
            let start = held.await;
            launch.wait_for_generation_of(DEBATE_LOCAL).await;
            launch.assert_lease_of(DEBATE_CLOUD).await;
            start.notify_one();
        };
        let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), order);
        let batch = dispatched(response);
        assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
            [(DEBATE_CLOUD, ModelLaneRoutingStageStateKind::Failed), (DEBATE_LOCAL, ModelLaneRoutingStageStateKind::Cancelled)]);
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!(ended, batch.execution);
        assert_eq!((ended.status, ended.stages.len()), (ModelLaneRoutingExecutionStatus::Failed, 2), "no join was scheduled");
        let (local, cloud) = (&ended.stages[DEBATE_LOCAL], &ended.stages[DEBATE_CLOUD]);
        let cloud_lane_id = launch.plan.lane_of(DEBATE_CLOUD);
        let denial = format!("CX-MM-007 cloud lane launch denied for run_id {} lane_id {cloud_lane_id}: \
            invalid model lane input: ProjectionPlan {plan} is not durable", launch.plan.run.run_id);
        assert!(cloud.detail.as_deref().is_some_and(|detail| detail.contains(&denial)), "{:?}", cloud.detail);
        assert_eq!(local.detail.as_deref(), Some("routing sibling failed; immediate terminal cleanup"));
        launch.assert_lanes(1, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Cancelled, 0)]).await;
        assert!(launch.lane_events_of(cloud_lane_id).await.is_empty(), "the refused cloud stage has no lane");
        launch.finish().await;
    }

    /// The stored end of the sibling fails once. The sibling is stopped all the same and the caller is told. What the
    /// stage of the sibling then says is left open: its own worker may still store an end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sibling_whose_cancellation_is_not_stored_is_stopped_and_the_failure_is_returned() {
        let launch = StageLaunch::create("stage-sibling-unsaved", ModelLaneRoutingPolicy::ParallelDebate,
            End::CliStartFails { at_once: false }).await;
        launch.coordinator.fail_next_sibling_cancellation_persistence_for_test();
        let held = launch.hold_spawn_of(DEBATE_CLOUD);
        let order = async {
            let start = held.await;
            launch.wait_for_generation_of(DEBATE_LOCAL).await;
            launch.assert_lease_of(DEBATE_CLOUD).await;
            start.notify_one();
        };
        let (error, ()) = timeout(Duration::from_secs(120), async { tokio::join!(launch.lifecycle_error(), order) }).await
            .expect("the lifecycle ends although its sibling generates without an end");
        assert!(error.contains("routing sibling cancellation persistence failed for debate-local attempt 1: \
            injected sibling cancellation persistence failure"), "{error}");
        // One session was started and is over. `finish` checks that it has one stored STOP.
        launch.assert_lanes(1, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Cancelled, 0)]).await;
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((ended.status, ended.stages.len()), (ModelLaneRoutingExecutionStatus::Failed, 2), "no join was scheduled");
        assert_eq!(ended.stages[DEBATE_CLOUD].state, ModelLaneRoutingStageStateKind::Failed);
        launch.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_operator_cancel_ends_two_generating_siblings() {
        let launch = StageLaunch::create("stage-cancel-both", ModelLaneRoutingPolicy::ParallelDebate, End::OnCancel).await;
        let held = launch.hold_spawn_of(DEBATE_CLOUD);
        let order = async {
            let start = held.await;
            launch.wait_for_generation_of(DEBATE_LOCAL).await;
            launch.assert_lease_of(DEBATE_CLOUD).await;
            start.notify_one();
            launch.wait_for_generation().await;
            assert_eq!(launch.coordinator.live_session_count(), 2, "both sessions run");
            launch.post("cancel", json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })).await
        };
        let (response, (status, cancelled)) = timeout(Duration::from_secs(180),
            async { tokio::join!(launch.post("lifecycle", launch.payload()), order) }).await.expect("both generations end");
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        let cancelled: ModelLaneRoutingExecutionState = serde_json::from_value(cancelled).expect("typed cancelled execution");
        assert_eq!((cancelled.status, cancelled.cancel_reason.as_deref(), cancelled.stages.len()),
            (ModelLaneRoutingExecutionStatus::Cancelled, Some("operator stop"), 2));
        for stage in [DEBATE_LOCAL, DEBATE_CLOUD] {
            assert_eq!(cancelled.stages[stage].state, ModelLaneRoutingStageStateKind::Cancelled, "{stage}");
        }
        let batch = dispatched(response);
        let mut ends: Vec<_> = batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect();
        ends.sort_by_key(|(stage, _)| *stage);
        assert_eq!(ends, [(DEBATE_CLOUD, ModelLaneRoutingStageStateKind::Cancelled),
            (DEBATE_LOCAL, ModelLaneRoutingStageStateKind::Cancelled)]);
        assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&cancelled), "nothing changes after the cancel");
        launch.assert_lanes(2, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Cancelled, 0),
            (launch.plan.lane_of(DEBATE_CLOUD), ModelLaneStatus::Cancelled, 0)]).await;
        launch.finish().await;
    }

    /// The unload of one of two cancelled sessions fails. The cancel ends the other one all the same, and its answer
    /// names the session that is left. A repeated cancel ends that one too. The generations never end by themselves, so
    /// only a cancel can end a session here.
    ///
    /// `ac9_cancel_attempts_every_live_sibling_after_first_cleanup_error` asks the coordinator the same, and there also
    /// for the cleanup receipts. Neither test proves that the error is logged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_ends_the_other_sibling_after_a_failed_unload_and_a_repeated_cancel_ends_both() {
        let launch = StageLaunch::create("stage-cancel-unload", ModelLaneRoutingPolicy::ParallelDebate, End::Never).await;
        let held = launch.hold_spawn_of(DEBATE_CLOUD);
        let sessions = || (launch.probe.unloads.load(Ordering::SeqCst), launch.coordinator.live_session_count());
        let cancel = |reason: &str|
            launch.post("cancel", json!({ "execution_id": launch.plan.request.execution_id, "reason": reason }));
        let order = async {
            let start = held.await;
            launch.wait_for_generation_of(DEBATE_LOCAL).await;
            launch.assert_lease_of(DEBATE_CLOUD).await;
            start.notify_one();
            launch.wait_for_generation().await;
            assert_eq!(sessions(), (0, 2), "both sessions run");
            launch.probe.refuse_next_unload.store(true, Ordering::SeqCst);
            let incomplete = cancel("operator stop").await;
            assert_eq!(sessions(), (1, 1), "the other session has ended");
            assert_eq!(incomplete, launch.cancel_incomplete());
            let cancelled = launch.seeded.snapshot().await.expect("the stored execution");
            let (status, repeated) = cancel("operator stop again").await;
            assert_eq!(status, StatusCode::OK, "{repeated}");
            assert_eq!(serde_json::from_value::<ModelLaneRoutingExecutionState>(repeated).expect("typed cancelled execution"),
                cancelled, "the first cancel stays stored");
            assert_eq!(sessions(), (2, 0), "both sessions have ended");
            cancelled
        };
        let (response, cancelled) = timeout(Duration::from_secs(180),
            async { tokio::join!(launch.post("lifecycle", launch.payload()), order) }).await.expect("both workers see the cancel");
        assert_eq!((cancelled.status, cancelled.cancel_reason.as_deref()),
            (ModelLaneRoutingExecutionStatus::Cancelled, Some("operator stop")));
        let batch = dispatched(response);
        let mut ends = stages_of(&batch);
        ends.sort_by_key(|(stage, _)| *stage);
        assert_eq!(ends, [(DEBATE_CLOUD, ModelLaneRoutingStageStateKind::Cancelled),
            (DEBATE_LOCAL, ModelLaneRoutingStageStateKind::Cancelled)]);
        assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&cancelled));
        launch.assert_lanes(2, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Cancelled, 0),
            (launch.plan.lane_of(DEBATE_CLOUD), ModelLaneStatus::Cancelled, 0)]).await;
        launch.finish().await;
    }

    /// The cancel is stored just before the request to the operator would be. The request then leaves no message, no
    /// artifact and no receipt, and the candidate that waited for it ends with the cancel.
    ///
    /// It replaces `ac9_cancel_before_authority_request_commit_leaves_no_post_terminal_side_effects`. It does not prove
    /// what happens when the cancel comes while the request is being committed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_before_the_operator_request_is_stored_leaves_no_request() {
        const CANDIDATE: &str = "operator-candidate";
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::create("stage-cancel-request", ModelLaneRoutingPolicy::OperatorLane, End::AtOnce).await;
        let first = launch.first_wave().await;
        assert_eq!(launch.coordinator.live_session_count(), 1, "the candidate waits");
        let counts = launch.stored_messages_and_artifacts().await;
        let request = Hold::default();
        launch.coordinator.set_routing_before_authority_request_commit_pause_for_test(request.arrived.clone(), request.release.clone());
        let cancel = async {
            request.reached("authority request").await;
            let (status, body) = launch.post("cancel",
                json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            request.release.notify_one();
            serde_json::from_value::<ModelLaneRoutingExecutionState>(body).expect("typed cancelled execution")
        };
        let (batch, cancelled) = tokio::join!(launch.dispatch("recover"), cancel);
        assert_eq!(stages_of(&batch), [(DECISION, ModelLaneRoutingStageStateKind::Cancelled)], "{:?}", batch.dispatched);
        assert_eq!((cancelled.status, cancelled.cancel_reason.as_deref()),
            (ModelLaneRoutingExecutionStatus::Cancelled, Some("operator stop")));
        assert_eq!(batch.execution, cancelled);
        assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&cancelled));
        let stage = &cancelled.stages[DECISION];
        assert!(stage.state == ModelLaneRoutingStageStateKind::Cancelled && stage.authority_request_message_ref.is_none(), "{stage:?}");

        let output = first.execution.stages[CANDIDATE].output_message_ref.clone().expect("the output message of the candidate");
        let refused = format!("routing-authority-request:{}:{DECISION}:1", launch.plan.request.execution_id);
        let inspector = launch.seeded.authority.storage.test_inspector();
        for table in ["kernel_event_ledger", "model_lane_authority"] {
            // The output message of the candidate shows that this read finds a stored message.
            for (message, stored) in [(&output, true), (&refused, false)] {
                assert_eq!(field_value_exists(&inspector, table, "aggregate_id", message).await, stored, "{table}: {message}");
            }
        }
        assert_eq!(launch.stored_messages_and_artifacts().await, counts);
        launch.assert_lanes(1, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Cancelled, 0)]).await;
        launch.finish().await;
    }

    /// An output that was generated but not stored says nothing about the stage. It stays in flight, so the cloud
    /// stage does not start in its place.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dispatch_error_leaves_its_stage_to_a_recovery_and_starts_no_cloud_stage() {
        let launch = StageLaunch::create("stage-output-error", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.coordinator.fail_next_routing_output_persistence_for_test();
        let error = launch.lifecycle_error().await;
        assert!(error.contains("injected routing output persistence failure"), "{error}");
        let left = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((left.status, left.stages[STAGE_ID].state, left.stages[STAGE_ID].attempt),
            (ModelLaneRoutingExecutionStatus::Running, ModelLaneRoutingStageStateKind::InFlight, 1));
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Cancelled, 0).await;
        launch.assert_only_local_attempts(1).await;

        let first = launch.stage_lane().await;
        launch.pass_lease_of(STAGE_ID).await;
        let batch = launch.dispatch("recover").await;
        assert_eq!((batch.execution.status, batch.execution.stages[STAGE_ID].attempt),
            (ModelLaneRoutingExecutionStatus::Succeeded, 2));
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_restart_of(&first).await;
        launch.assert_lanes(2, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, 1)]).await;
        launch.assert_only_local_attempts(2).await;
        launch.finish().await;
    }

    /// The output of one stage is not stored while the other stage generates, once with each stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dispatch_error_lets_the_generating_sibling_finish_and_a_recovery_completes_the_debate() {
        for (label, failing, sibling) in [("stage-error-cli", DEBATE_CLOUD, DEBATE_LOCAL),
            ("stage-error-local", DEBATE_LOCAL, DEBATE_CLOUD)] {
            let release = Arc::new(Notify::new());
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::ParallelDebate,
                End::First { cli: failing == DEBATE_CLOUD, release: release.clone() }).await;
            let held = launch.hold_spawn_of(failing);
            let order = async {
                let start = held.await;
                launch.wait_for_generation_of(sibling).await;
                launch.coordinator.fail_next_routing_output_persistence_for_test();
                launch.assert_lease_of(failing).await;
                start.notify_one();
                launch.wait_for_one_end().await;
                launch.assert_runs_on(sibling).await;
                release.notify_one();
            };
            let (error, ()) = tokio::join!(launch.lifecycle_error(), order);
            assert!(error.contains("injected routing output persistence failure"), "{error}");
            let left = launch.seeded.snapshot().await.expect("the stored execution");
            assert_eq!((left.status, left.stages.len()), (ModelLaneRoutingExecutionStatus::Running, 2), "no join was scheduled");
            assert_eq!([failing, sibling].map(|stage| (left.stages[stage].state, left.stages[stage].attempt)),
                [(ModelLaneRoutingStageStateKind::InFlight, 1), (ModelLaneRoutingStageStateKind::Succeeded, 1)]);
            let (failing_lane, sibling_lane) = (launch.plan.lane_of(failing), launch.plan.lane_of(sibling));
            launch.assert_lanes(2, &[(failing_lane, ModelLaneStatus::Cancelled, 0),
                (sibling_lane, ModelLaneStatus::Completed, 0)]).await;

            launch.pass_lease_of(failing).await;
            let batch = launch.dispatch("recover").await;
            assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
                [(failing, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
            assert_eq!([failing, sibling].map(|stage| batch.execution.stages[stage].attempt), [2, 1]);
            launch.assert_lanes(3, &[(failing_lane, ModelLaneStatus::Completed, 1),
                (sibling_lane, ModelLaneStatus::Completed, 0)]).await;
            launch.assert_join_completes().await;
            launch.finish().await;
        }
    }

    /// The output of the local stage is not stored, and then the cloud launch fails. With `cancel_lost` the end of the
    /// local stage is not stored either. The lane of the local stage has ended.
    async fn fail_cloud_after_a_local_dispatch_error(label: &str, cancel_lost: bool) -> StageLaunch {
        let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::ParallelDebate,
            End::CliStartFails { at_once: true }).await;
        if cancel_lost { launch.coordinator.fail_next_sibling_cancellation_persistence_for_test(); }
        launch.coordinator.fail_next_routing_output_persistence_for_test();
        let held = launch.hold_spawn_of(DEBATE_CLOUD);
        let order = async {
            let start = held.await;
            timeout(Duration::from_secs(60), async {
                while launch.probe.unloads.load(Ordering::SeqCst) != 1 || launch.coordinator.live_session_count() != 0 {
                    sleep(Duration::from_millis(100)).await;
                }
            }).await.expect("the local session ends");
            assert_eq!(launch.stored_stage(DEBATE_LOCAL).await.state, ModelLaneRoutingStageStateKind::InFlight);
            for stage in [DEBATE_LOCAL, DEBATE_CLOUD] { launch.assert_lease_of(stage).await; }
            start.notify_one();
        };
        let (error, ()) = tokio::join!(launch.lifecycle_error(), order);
        assert!(error.contains("injected routing output persistence failure"), "the first error is returned: {error}");
        launch.assert_lanes(1, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Cancelled, 0)]).await;
        launch
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_sibling_ends_a_stage_that_a_dispatch_error_left_in_flight() {
        let launch = fail_cloud_after_a_local_dispatch_error("stage-error-failed", false).await;
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((ended.status, ended.stages.len()), (ModelLaneRoutingExecutionStatus::Failed, 2), "no join was scheduled");
        assert_eq!([DEBATE_LOCAL, DEBATE_CLOUD].map(|stage| (ended.stages[stage].state, ended.stages[stage].attempt)),
            [(ModelLaneRoutingStageStateKind::Cancelled, 1), (ModelLaneRoutingStageStateKind::Failed, 1)]);
        let recovered = launch.dispatch("recover").await;
        assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
        assert_eq!(recovered.execution, ended);
        launch.finish().await;
    }

    /// The execution has failed while its local stage is still open. A recovery leaves both alone, and the operator can
    /// end the stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_cancel_ends_an_open_stage_of_a_failed_execution_and_keeps_the_failure() {
        let launch = fail_cloud_after_a_local_dispatch_error("stage-failed-open", true).await;
        let failed = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((failed.status, failed.stages.len()), (ModelLaneRoutingExecutionStatus::Failed, 2), "no join was scheduled");
        assert_eq!([DEBATE_LOCAL, DEBATE_CLOUD].map(|stage| (failed.stages[stage].state, failed.stages[stage].attempt)),
            [(ModelLaneRoutingStageStateKind::InFlight, 1), (ModelLaneRoutingStageStateKind::Failed, 1)]);
        assert!(failed.failure_reason.is_some());
        launch.pass_lease_of(DEBATE_LOCAL).await;
        let recovered = launch.dispatch("recover").await;
        assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
        assert_eq!(recovered.execution, failed);

        let (status, cancelled) = launch.post("cancel",
            json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!(serde_json::from_value::<ModelLaneRoutingExecutionState>(cancelled).expect("typed execution"), ended);
        assert_eq!((ended.status, &ended.failure_reason, &ended.cancel_reason, ended.revision),
            (ModelLaneRoutingExecutionStatus::Failed, &failed.failure_reason, &None, failed.revision + 1));
        let local = &ended.stages[DEBATE_LOCAL];
        assert_eq!((local.state, local.attempt, local.detail.as_deref()),
            (ModelLaneRoutingStageStateKind::Cancelled, 1, Some("operator stop")));
        assert!(local.lease_owner.is_none() && local.fencing_token.is_none() && local.lease_expires_at_unix_ms.is_none());
        assert_eq!(ended.stages[DEBATE_CLOUD], failed.stages[DEBATE_CLOUD]);

        let recovered = launch.dispatch("recover").await;
        assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
        assert_eq!(recovered.execution, ended);
        launch.assert_lanes(1, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Cancelled, 0)]).await;
        launch.finish().await;
    }

    /// The lease of the decision stage ends before its request is stored, which is an error that settles no stage. The
    /// candidate waited for that request, so its session ends with it.
    ///
    /// Known limit, not a wanted result: the lane of the candidate has ended as well, and the store takes no message
    /// from an ended lane. So a recovery cannot repeat the request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_error_of_the_decision_stage_ends_the_waiting_candidate_and_a_recovery_cannot_ask_again() {
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::create("stage-request-error", ModelLaneRoutingPolicy::OperatorLane, End::AtOnce).await;
        launch.first_wave().await;
        assert_eq!(launch.coordinator.live_session_count(), 1, "the candidate waits");
        let request = Hold::default();
        launch.coordinator.set_routing_before_authority_request_commit_pause_for_test(request.arrived.clone(), request.release.clone());
        let delay = async {
            request.reached("authority request").await;
            launch.pass_lease_of(DECISION).await;
            request.release.notify_one();
        };
        let (error, ()) = tokio::join!(launch.recovery_error(), delay);
        assert!(error.contains("authority request persistence failed") && error.contains("stale routing claim"), "{error}");
        let candidate = [(launch.plan.lane_id.as_str(), ModelLaneStatus::Cancelled, 0)];
        launch.assert_lanes(1, &candidate).await;
        let events = launch.lane_events().await;
        assert_eq!(events.len(), 2, "one start and one end: {events:?}");
        let assert_open = |execution: ModelLaneRoutingExecutionState, attempt: u32| {
            let stage = &execution.stages[DECISION];
            assert_eq!((execution.status, stage.state, stage.attempt),
                (ModelLaneRoutingExecutionStatus::Running, ModelLaneRoutingStageStateKind::Claimed, attempt));
            assert!(stage.authority_request_message_ref.is_none(), "{stage:?}");
        };
        assert_open(launch.seeded.snapshot().await.expect("the stored execution"), 1);

        let error = launch.recovery_error().await;
        assert!(error.contains("cannot append ModelLaneMessage for terminal source lane"), "{error}");
        assert_open(launch.seeded.snapshot().await.expect("the stored execution"), 2);
        launch.assert_lanes(1, &candidate).await;
        assert_eq!(launch.lane_events().await, events);
        assert_eq!(launch.probe.instances.lock().expect("instance probe").len(), 1, "the recovery did not call the factory");
        launch.finish().await;
    }

    /// The recovery finds the third attempt expired and fails it. Only a local-first execution goes on from there. Its
    /// cloud stage has no launch contract in this fixture, so it is claimed and then fails: a claim needs an execution
    /// that has not failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_third_expired_attempt_makes_only_the_cloud_stage_of_a_local_first_execution_ready() {
        use ModelLaneRoutingExecutionStatus as Status;
        use ModelLaneRoutingStageStateKind as State;
        const ESCALATION: &str = "cloud-escalation";
        for (label, policy, stage_id, after) in [
            ("stage-expired-local", ModelLaneRoutingPolicy::LocalFirst, STAGE_ID, Status::Running),
            ("stage-expired-operator", ModelLaneRoutingPolicy::OperatorLane, "operator-candidate", Status::Failed),
        ] {
            let launch = StageLaunch::create(label, policy, End::AtOnce).await;
            launch.store_three_expired_attempts(stage_id).await;
            let batch = launch.dispatch("recover").await;
            // 9 compensated, 10 failed.
            let recorded = launch.recorded_execution(10).await;
            assert_eq!(recorded["status"], json!(after), "{label}");
            assert_eq!(recorded["stages"].as_object().expect("the recorded stages").len(), 1, "{label}");
            let (last, stored) = (&recorded["stages"][stage_id], &batch.execution.stages[stage_id]);
            assert_eq!((&last["state"], &last["attempt"]), (&json!(State::Failed), &json!(3)), "{label}");
            assert_eq!((stored.state, stored.attempt), (State::Failed, 3), "{label}");
            assert!(stored.lease_owner.is_none() && stored.fencing_token.is_none() && stored.lease_expires_at_unix_ms.is_none());
            if after == Status::Running {
                // 11 claimed, 12 failed.
                assert_eq!(batch.execution.revision, 12);
                assert_eq!(launch.recorded_execution(11).await["stages"][ESCALATION]["state"], json!(State::Claimed));
                assert_eq!(batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect::<Vec<_>>(),
                    [(ESCALATION, State::Failed)]);
                let detail = batch.dispatched[0].detail.as_deref().expect("refusal detail");
                assert!(detail.contains("has no launch contract"), "{detail}");
            } else {
                assert_eq!((batch.execution.revision, batch.execution.stages.len()), (10, 1), "no decision was scheduled");
                assert!(batch.dispatched.is_empty(), "{:?}", batch.dispatched);
            }
            assert_eq!(batch.execution.status, Status::Failed);
            assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&batch.execution));
            let recovered = launch.dispatch("recover").await;
            assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
            assert_eq!(recovered.execution, batch.execution);
            launch.assert_factory_not_called();
            launch.finish().await;
        }
    }

    /// The local stage did not settle: it is still in flight with its first attempt. The cloud stage succeeded.
    async fn assert_only_the_local_stage_is_unsettled(launch: &StageLaunch) {
        let execution = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!(execution.status, ModelLaneRoutingExecutionStatus::Running);
        assert_eq!([DEBATE_LOCAL, DEBATE_CLOUD].map(|stage| (execution.stages[stage].state, execution.stages[stage].attempt)),
            [(ModelLaneRoutingStageStateKind::InFlight, 1), (ModelLaneRoutingStageStateKind::Succeeded, 1)]);
    }

    /// The start of the local session takes longer than the lease of its stage, while the other stage generates.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stage_that_starts_after_its_lease_ends_alone_and_a_recovery_restarts_it() {
        let release = Arc::new(Notify::new());
        let launch = StageLaunch::create("stage-late-start", ModelLaneRoutingPolicy::ParallelDebate,
            End::WhenReleased(release.clone())).await;
        let held = launch.hold_spawn_of(DEBATE_LOCAL);
        let delay = async {
            let start = held.await;
            launch.wait_for_generation().await;
            launch.pass_lease_of(DEBATE_LOCAL).await;
            start.notify_one();
            launch.wait_for_one_end().await;
            launch.assert_runs_on(DEBATE_CLOUD).await;
            release.notify_one();
        };
        let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), delay);
        assert_eq!(response, failed_closed());
        assert_only_the_local_stage_is_unsettled(&launch).await;
        let (local, cloud) = (launch.plan.lane_of(DEBATE_LOCAL), launch.plan.lane_of(DEBATE_CLOUD));
        launch.assert_lanes(2, &[(local, ModelLaneStatus::Cancelled, 0), (cloud, ModelLaneStatus::Completed, 0)]).await;

        let first = launch.stage_lane().await;
        release.notify_one();
        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.execution.stages[DEBATE_LOCAL].attempt, 2);
        launch.assert_output(&launch.plan, &batch, DEBATE_LOCAL).await;
        launch.assert_restart_of(&first).await;
        launch.assert_lanes(3, &[(local, ModelLaneStatus::Completed, 1), (cloud, ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    /// The lane save of the local stage ends without an answer while its lease still runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stage_with_an_unknown_lane_save_stays_in_flight_and_its_sibling_completes() {
        let release = Arc::new(Notify::new());
        let launch = StageLaunch::create("stage-unknown-save", ModelLaneRoutingPolicy::ParallelDebate,
            End::WhenReleased(release.clone())).await;
        let held = launch.hold_spawn_of(DEBATE_LOCAL);
        let delay = async {
            let start = held.await;
            // The lane of the other stage is stored by then, so the fault is left for this one.
            launch.wait_for_generation().await;
            launch.coordinator.set_lane_save_fault_for_test(LaneSaveFaultForTest::NotApplied);
            start.notify_one();
            launch.wait_for_one_end().await;
            assert!(now_ms() < launch.stored_lease_of(DEBATE_LOCAL).await,
                "the test needs the failed save to end within the 30 s lease of its stage: this machine was too slow");
            launch.assert_runs_on(DEBATE_CLOUD).await;
            release.notify_one();
        };
        let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), delay);
        assert_eq!(response, failed_closed());
        assert_only_the_local_stage_is_unsettled(&launch).await;
        launch.assert_lanes(2, &[(launch.plan.lane_of(DEBATE_CLOUD), ModelLaneStatus::Completed, 0)]).await;
        assert!(launch.stored_lane_statuses().await.is_empty(), "the local stage has no lane");

        launch.pass_lease_of(DEBATE_LOCAL).await;
        release.notify_one();
        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.execution.stages[DEBATE_LOCAL].attempt, 2);
        launch.assert_output(&launch.plan, &batch, DEBATE_LOCAL).await;
        // The first attempt stored no lane, so this one is not a restart.
        launch.assert_lanes(3, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Completed, 0),
            (launch.plan.lane_of(DEBATE_CLOUD), ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    /// The lane of the first attempt is stored, but its launch sees a timeout. That does not fail the stage, which
    /// would start the cloud stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stored_lane_whose_save_timed_out_is_ended_and_restarted_without_the_cloud_stage() {
        let launch = StageLaunch::create("stage-save-timeout", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.coordinator.set_lane_save_fault_for_test(LaneSaveFaultForTest::AppliedButTimedOut);
        assert_eq!(launch.post("lifecycle", launch.payload()).await, failed_closed());
        let stage = launch.stored_stage(STAGE_ID).await;
        assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::InFlight, 1));
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Cancelled, 0).await;
        launch.assert_only_local_attempts(1).await;

        let first = launch.stage_lane().await;
        launch.pass_lease_of(STAGE_ID).await;
        let batch = launch.dispatch("recover").await;
        assert_eq!((batch.execution.status, batch.execution.stages[STAGE_ID].attempt),
            (ModelLaneRoutingExecutionStatus::Succeeded, 2));
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_restart_of(&first).await;
        launch.assert_lanes(2, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, 1)]).await;
        launch.assert_only_local_attempts(2).await;
        launch.finish().await;
    }

    /// The generation follows the stored lane, not the attempt: the second attempt ends before its lane is stored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_third_attempt_restarts_the_lane_of_the_first_one_as_generation_one() {
        let launch = StageLaunch::create("stage-three-attempts", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        let save = Hold::default();
        launch.coordinator.set_lane_save_fault_for_test(LaneSaveFaultForTest::Pause {
            arrived: save.arrived.clone(), release: save.release.clone() });
        let delay = async {
            save.reached("lane save").await;
            launch.pass_lease_of(STAGE_ID).await;
            save.release.notify_one();
        };
        let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), delay);
        assert_eq!(response, failed_closed());
        let first = launch.stage_lane().await;
        assert_eq!((&first.status, first.restart_generation), (&ModelLaneStatus::Cancelled, 0));

        launch.coordinator.set_lane_save_fault_for_test(LaneSaveFaultForTest::NotApplied);
        assert_eq!(launch.post("recover", launch.payload()).await, failed_closed());
        assert_eq!(launch.stage_lane().await, first, "the second attempt stores no lane");
        let stage = launch.stored_stage(STAGE_ID).await;
        assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::InFlight, 2));

        launch.pass_lease_of(STAGE_ID).await;
        let batch = launch.dispatch("recover").await;
        assert_eq!(batch.execution.stages[STAGE_ID].attempt, 3);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_restart_of(&first).await;
        launch.assert_lanes(3, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, 1)]).await;
        launch.finish().await;
    }

    /// Withdraws the only grant of the login and gives it the same actions again, under new grants.
    async fn renew_grants(launch: &StageLaunch) {
        let authority = &launch.seeded.authority;
        let creator = workspace_decision(authority, ResourceAction::Create).await;
        for action in [ResourceAction::Read, ResourceAction::Update] { grant_action(authority, &creator, action).await; }
        authority.storage.revoke_grant(&creator.grant_id).await.expect("withdraw the creator's grant");
        let renewed = grant_action(authority, &creator, ResourceAction::Create).await;
        assert_ne!(renewed, creator.grant_id);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stage_without_a_lane_launches_under_a_new_create_grant() {
        let launch = StageLaunch::create("stage-new-grant", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.store_revision(1).await;
        renew_grants(&launch).await;
        let batch = launch.dispatch("recover").await;
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The lane stays bound to the withdrawn grant. How the recovery reports that is not part of this test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stage_with_an_ended_lane_does_not_run_again_under_a_new_create_grant() {
        let launch = StageLaunch::create("stage-old-grant", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.store_revision(1).await;
        launch.store_revision(2).await;
        launch.store_cancelled_first_generation().await;
        renew_grants(&launch).await;
        let (status, body) = launch.post("recover", launch.payload()).await;
        assert!(launch.probe.generating.notified().now_or_never().is_none(), "nothing was generated: {status} {body}");
        assert_eq!(launch.stored_lane_statuses().await, [ModelLaneStatus::Cancelled], "{status} {body}");
        launch.assert_factory_not_called();
        launch.assert_lanes(0, &[]).await;
        assert_ne!(launch.stored_stage(STAGE_ID).await.state, ModelLaneRoutingStageStateKind::Succeeded);

        let (status, cancelled) = launch.post("cancel",
            json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(launch.seeded.snapshot().await.expect("the stored execution").status, ModelLaneRoutingExecutionStatus::Cancelled);
        launch.finish().await;
    }

    /// The stored reason of a lane restart that was refused for good.
    fn assert_refusal(reason: &Option<String>) {
        let reason = reason.as_deref().expect("the stored reason");
        assert!(reason.contains("was not launched") && reason.contains("grant of the first launch"), "{reason}");
    }

    /// Where a lane save stops.
    type SavePause = fn(Hold) -> LaneSaveFaultForTest;
    /// Before the grant of the first launch is checked again.
    fn before_save(hold: Hold) -> LaneSaveFaultForTest {
        LaneSaveFaultForTest::Pause { arrived: hold.arrived, release: hold.release }
    }
    /// After that check, before the run is read.
    fn before_run_read(hold: Hold) -> LaneSaveFaultForTest {
        LaneSaveFaultForTest::PauseBeforeRunRead { arrived: hold.arrived, release: hold.release }
    }
    /// After the run was read, before the lane is read.
    fn before_lane_read(hold: Hold) -> LaneSaveFaultForTest {
        LaneSaveFaultForTest::PauseBeforeLaneRead { arrived: hold.arrived, release: hold.release }
    }

    /// A login with two live Create grants. The stage lane is bound to `bound`, and the grant lookup returns `found`.
    struct TwoCreates {
        launch: StageLaunch,
        found: String,
        bound: String,
        /// The ended first generation of the stage lane.
        first: ModelLaneRecord,
    }

    impl TwoCreates {
        async fn create(label: &str) -> Self {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
            launch.store_revision(1).await;
            launch.store_revision(2).await;
            Self::bind_first_lane(launch, STAGE_ID).await
        }
        /// Before the first request of a debate.
        async fn create_debate(label: &str, end: End) -> Self {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::ParallelDebate, end).await;
            Self::bind_first_lane(launch, DEBATE_LOCAL).await
        }
        async fn bind_first_lane(launch: StageLaunch, stage_id: &str) -> Self {
            let authority = &launch.seeded.authority;
            let creator = workspace_decision(authority, ResourceAction::Create).await;
            // These two keep the login able to read and update while the grant of its creator is expired.
            for action in [ResourceAction::Read, ResourceAction::Update] { grant_action(authority, &creator, action).await; }
            let bound = grant_action(authority, &creator, ResourceAction::Create).await;
            let found = creator.grant_id;
            Self::expire(&launch, &found, true).await;
            let first = launch.store_cancelled(launch.launched_lane(stage_id)).await;
            Self::expire(&launch, &found, false).await;
            let creates = Self { launch, found, bound, first };
            creates.launch.assert_lane_events_name(&creates.bound, 2).await;
            creates.assert_lookup().await;
            creates
        }
        async fn expire(launch: &StageLaunch, grant: &str, expired: bool) {
            let at = expired.then(|| chrono::Utc::now() - chrono::Duration::hours(1));
            launch.seeded.authority.storage.test_set_grant_expiry(grant, at).await.expect("store the expiry of a grant");
        }
        /// During a launch. The other Create stays.
        async fn withdraw_bound(&self) {
            timeout(PUBLICATION, self.launch.seeded.authority.storage.revoke_grant(&self.bound)).await
                .expect("a grant change does not wait for the launch").expect("withdraw the launch grant");
            self.assert_lookup().await;
        }
        /// The lookup has no order. If it returned the grant of the lane, the tests below would prove nothing.
        async fn assert_lookup(&self) {
            let found = workspace_decision(&self.launch.seeded.authority, ResourceAction::Create).await.grant_id;
            assert_ne!(self.found, self.bound);
            assert_eq!(found, self.found, "these tests need the lookup to return the Create that the lane is not bound to");
        }
        /// A recovery was refused because the grant of the lane is gone: the execution has ended with that reason,
        /// nothing ran, the lane and its events are those of the first attempt, and nothing changes them later.
        async fn assert_refused(&self, events: &[[Value; 5]], response: &(StatusCode, Value)) {
            let launch = &self.launch;
            assert!(launch.probe.generating.notified().now_or_never().is_none(), "nothing was generated: {response:?}");
            let ended = launch.seeded.snapshot().await.expect("the stored execution");
            let stage = &ended.stages[STAGE_ID];
            assert_eq!((ended.status, stage.state, stage.attempt),
                (ModelLaneRoutingExecutionStatus::Cancelled, ModelLaneRoutingStageStateKind::Cancelled, 2), "{response:?}");
            for reason in [&ended.cancel_reason, &stage.detail] { assert_refusal(reason); }
            self.assert_unchanged(&ended, events).await;

            let recovered = launch.dispatch("recover").await;
            assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
            assert_eq!(recovered.execution, ended);
            self.assert_unchanged(&ended, events).await;

            let (status, cancelled) = launch.post("cancel",
                json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })).await;
            assert_eq!(status, StatusCode::OK, "{cancelled}");
            assert_eq!(serde_json::from_value::<ModelLaneRoutingExecutionState>(cancelled).expect("typed cancelled execution"), ended);
            self.assert_unchanged(&ended, events).await;
        }
        async fn assert_unchanged(&self, ended: &ModelLaneRoutingExecutionState, events: &[[Value; 5]]) {
            assert_eq!(self.launch.seeded.snapshot().await.as_ref(), Some(ended));
            assert_eq!(self.launch.stage_lane().await, self.first);
            assert_eq!(self.launch.lane_events().await, events);
            self.launch.assert_only_local_attempts(2).await;
        }
    }

    /// The restart and the completion of the lane both name the grant of its first launch, although the lookup
    /// returns another one before and after them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lane_restarts_and_ends_under_its_launch_grant_when_the_lookup_returns_another() {
        let creates = TwoCreates::create("stage-two-creates").await;
        let batch = creates.launch.dispatch("recover").await;
        let launch = &creates.launch;
        assert_eq!(batch.execution.stages[STAGE_ID].attempt, 2);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_restart_of(&creates.first).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 1).await;
        creates.assert_lookup().await;
        // Both generations were stored and ended.
        launch.assert_lane_events_name(&creates.bound, 4).await;
        creates.launch.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lane_does_not_restart_when_its_launch_grant_is_withdrawn_or_expired() {
        for (label, withdrawn) in [("stage-bound-withdrawn", true), ("stage-bound-expired", false)] {
            let creates = TwoCreates::create(label).await;
            let launch = &creates.launch;
            let events = launch.lane_events().await;
            if withdrawn {
                launch.seeded.authority.storage.revoke_grant(&creates.bound).await.expect("withdraw the launch grant");
            } else {
                TwoCreates::expire(launch, &creates.bound, true).await;
            }
            creates.assert_lookup().await;
            let response = launch.post("recover", launch.payload()).await;
            launch.assert_factory_not_called();
            launch.assert_lanes(0, &[]).await;
            creates.assert_refused(&events, &response).await;
            launch.assert_factory_not_called();
            creates.launch.finish().await;
        }
    }

    /// The grant that the lookup returns does not show a restarted lane. A recovery must not take that for a
    /// stage without a lane.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_lane_that_still_runs_is_not_launched_again_when_the_lookup_returns_another_grant() {
        let creates = TwoCreates::create("stage-bound-running").await;
        let launch = &creates.launch;
        let mut restart = launch.launched_lane(STAGE_ID);
        restart.restart_generation = 1;
        TwoCreates::expire(launch, &creates.found, true).await;
        signed_in(&launch.seeded.authority, ResourceAction::Create, launch.seeded.store.record_lane(restart)).await
            .expect("store the running restart");
        TwoCreates::expire(launch, &creates.found, false).await;
        creates.assert_lookup().await;
        launch.assert_lane_events_name(&creates.bound, 3).await;
        let (running, events) = (launch.stage_lane().await, launch.lane_events().await);
        assert_eq!((&running.status, running.restart_generation), (&ModelLaneStatus::Ready, 1));

        assert_eq!(launch.post("recover", launch.payload()).await, failed_closed());
        launch.assert_factory_not_called();
        launch.assert_lanes(0, &[]).await;
        assert!(launch.probe.generating.notified().now_or_never().is_none(), "nothing was generated");
        assert_eq!(launch.stage_lane().await, running);
        assert_eq!(launch.lane_events().await, events);
        let stage = launch.stored_stage(STAGE_ID).await;
        assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::InFlight, 2));
        launch.assert_only_local_attempts(2).await;
        creates.launch.finish().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_launch_grant_withdrawn_during_the_load_ends_the_session_and_stores_no_restart() {
        let points: [(&str, SavePause, bool); 4] = [("stage-bound-load", before_save, false),
            ("stage-bound-late-load", before_save, true), ("stage-bound-run-read", before_run_read, false),
            ("stage-bound-lane-read", before_lane_read, false)];
        for (label, pause, late) in points {
            let creates = TwoCreates::create(label).await;
            let launch = &creates.launch;
            let events = launch.lane_events().await;
            let save = Hold::default();
            launch.coordinator.set_lane_save_fault_for_test(pause(save.clone()));
            let withdraw = async {
                save.reached("lane save").await;
                creates.withdraw_bound().await;
                // An ended lease does not turn the refusal into a stage that a recovery can try again.
                if late { launch.pass_lease_of(STAGE_ID).await; }
                save.release.notify_one();
            };
            let (response, ()) = tokio::join!(launch.post("recover", launch.payload()), withdraw);
            // One session was started and is over. `finish` checks its stored STOP.
            launch.assert_lanes(1, &[]).await;
            creates.assert_refused(&events, &response).await;
            launch.assert_lanes(1, &[]).await;
            creates.launch.finish().await;
        }
    }

    /// No lane is stored yet, so the withdrawn grant does not bind the stage. The other Create becomes live only
    /// after the save has taken its grant. It does not serve this save, but the one of the recovery.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_first_launch_whose_grant_ends_during_the_lane_save_is_left_to_a_recovery() {
        let points: [(&str, SavePause); 2] = [("stage-first-run-read", before_run_read),
            ("stage-first-lane-read", before_lane_read)];
        for (label, pause) in points {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
            launch.store_revision(1).await;
            let authority = &launch.seeded.authority;
            let creator = workspace_decision(authority, ResourceAction::Create).await;
            for action in [ResourceAction::Read, ResourceAction::Update] { grant_action(authority, &creator, action).await; }
            let first = grant_action(authority, &creator, ResourceAction::Create).await;
            TwoCreates::expire(&launch, &creator.grant_id, true).await;
            assert_eq!(workspace_decision(authority, ResourceAction::Create).await.grant_id, first);
            let save = Hold::default();
            launch.coordinator.set_lane_save_fault_for_test(pause(save.clone()));
            let withdraw = async {
                save.reached("lane save").await;
                // The session has loaded, but no lane is stored for it, so nobody can make it Ready.
                let instance = launch.probe.instances.lock().expect("instance probe")[0];
                let early = launch.coordinator.transition(instance, ModelSessionState::Ready);
                assert!(matches!(&early, Err(SwarmError::LedgerFailed(reason))
                    if reason == "Dexterity session cannot become Ready before ModelLane persistence commits"), "{early:?}");
                assert_eq!(launch.coordinator.session_state(instance), Some(ModelSessionState::Loading));
                assert!(launch.coordinator.session_llm_client(instance).is_none(),
                    "no caller gets the client of a model whose lane is not stored");
                assert!(launch.coordinator.session_runtime(instance).is_none(),
                    "no caller gets the runtime of a model whose lane is not stored");
                assert!(launch.coordinator.session_model_id(instance).is_none(),
                    "no caller gets the id of a model whose lane is not stored");
                let generation = launch.coordinator.generate_session(instance, GenerateRequest {
                    id: ModelId::new_v7(),
                    prompt: handshake_core::model_runtime::GenPrompt::new("too early"),
                    sampling: handshake_core::model_runtime::SamplingParams::default(),
                    lora_overrides: Vec::new(),
                    steering_overrides: Vec::new(),
                    kv_prefix_handle: None,
                    cancel: CancellationToken::new(),
                    max_tokens: 1,
                    stop_sequences: Vec::new(),
                    speculative_mode: None,
                    structured_decoding: None,
                });
                let Err(refused) = generation else { panic!("a model generates before its lane is stored") };
                assert!(matches!(&refused, SwarmError::LedgerFailed(reason)
                    if *reason == format!("session {instance} must be Ready before generation; got Loading")), "{refused:?}");
                timeout(PUBLICATION, authority.storage.revoke_grant(&first)).await
                    .expect("a grant change does not wait for the save").expect("withdraw the launch grant");
                TwoCreates::expire(&launch, &creator.grant_id, false).await;
                save.release.notify_one();
            };
            let (response, ()) = tokio::join!(launch.post("recover", launch.payload()), withdraw);
            assert_eq!(response, failed_closed());
            let left = launch.seeded.snapshot().await.expect("the stored execution");
            assert_eq!((left.status, left.stages[STAGE_ID].state, left.stages[STAGE_ID].attempt),
                (ModelLaneRoutingExecutionStatus::Running, ModelLaneRoutingStageStateKind::InFlight, 1));
            launch.assert_lanes(1, &[]).await;
            assert!(launch.stored_lane_statuses().await.is_empty(), "no lane is stored");
            launch.assert_only_local_attempts(1).await;

            launch.pass_lease_of(STAGE_ID).await;
            let batch = launch.dispatch("recover").await;
            assert_eq!((batch.execution.status, batch.execution.stages[STAGE_ID].attempt),
                (ModelLaneRoutingExecutionStatus::Succeeded, 2));
            launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
            launch.assert_lanes(2, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, 0)]).await;
            launch.assert_lane_events_name(&creator.grant_id, 2).await;
            launch.assert_only_local_attempts(2).await;
            launch.finish().await;
        }
    }

    /// The operator cancels after the restart was refused and before that refusal ends the execution.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_restart_keeps_the_reason_of_a_cancel_that_was_stored_first() {
        let creates = TwoCreates::create("stage-cancel-first").await;
        let launch = &creates.launch;
        let events = launch.lane_events().await;
        let (save, refusal) = (Hold::default(), Hold::default());
        launch.coordinator.set_lane_save_fault_for_test(before_save(save.clone()));
        launch.coordinator.set_routing_before_dispatch_error_cleanup_pause_for_test(refusal.arrived.clone(), refusal.release.clone());
        let cancel = async {
            save.reached("lane save").await;
            creates.withdraw_bound().await;
            save.release.notify_one();
            refusal.reached("refusal").await;
            let (status, cancelled) = launch.post("cancel",
                json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })).await;
            assert_eq!(status, StatusCode::OK, "{cancelled}");
            refusal.release.notify_one();
            serde_json::from_value::<ModelLaneRoutingExecutionState>(cancelled).expect("typed cancelled execution")
        };
        let (response, cancelled) = tokio::join!(launch.post("recover", launch.payload()), cancel);
        assert_eq!(response, failed_closed());
        let stage = &cancelled.stages[STAGE_ID];
        assert_eq!((cancelled.status, cancelled.cancel_reason.as_deref(), stage.state, stage.detail.as_deref()),
            (ModelLaneRoutingExecutionStatus::Cancelled, Some("operator stop"),
                ModelLaneRoutingStageStateKind::Cancelled, Some("operator stop")));
        launch.assert_lanes(1, &[]).await;
        creates.assert_unchanged(&cancelled, &events).await;
        creates.launch.finish().await;
    }

    /// The end of the refused execution is not stored once. The cloud stage runs on, and the next recovery meets
    /// the refusal again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_whose_cancel_was_not_stored_ends_the_execution_at_the_next_recovery() {
        let release = Arc::new(Notify::new());
        let creates = TwoCreates::create_debate("stage-refusal-lost", End::WhenReleased(release.clone())).await;
        let launch = &creates.launch;
        let events = launch.lane_events().await;
        let held = launch.hold_spawn_of(DEBATE_LOCAL);
        let withdraw = async {
            let start = held.await;
            launch.wait_for_generation_of(DEBATE_CLOUD).await;
            creates.withdraw_bound().await;
            launch.coordinator.fail_next_routing_cancellation_persistence_for_test();
            launch.assert_lease_of(DEBATE_LOCAL).await;
            start.notify_one();
            launch.wait_for_one_end().await;
            launch.assert_runs_on(DEBATE_CLOUD).await;
            release.notify_one();
        };
        let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), withdraw);
        assert_eq!(response, failed_closed());
        assert_only_the_local_stage_is_unsettled(launch).await;
        let left = launch.seeded.snapshot().await.expect("the stored execution");
        let lanes = [(launch.plan.lane_of(DEBATE_CLOUD), ModelLaneStatus::Completed, 0)];
        launch.assert_lanes(2, &lanes).await;

        launch.pass_lease_of(DEBATE_LOCAL).await;
        assert_eq!(launch.post("recover", launch.payload()).await, failed_closed());
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((ended.status, ended.stages.len()), (ModelLaneRoutingExecutionStatus::Cancelled, 2), "no join was scheduled");
        let local = &ended.stages[DEBATE_LOCAL];
        assert_eq!((local.state, local.attempt), (ModelLaneRoutingStageStateKind::Cancelled, 2));
        for reason in [&ended.cancel_reason, &local.detail] { assert_refusal(reason); }
        assert_eq!(ended.stages[DEBATE_CLOUD], left.stages[DEBATE_CLOUD]);

        let recovered = launch.dispatch("recover").await;
        assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
        assert_eq!(recovered.execution, ended);
        assert_eq!(launch.probe.instances.lock().expect("instance probe").len(), 2, "no recovery called the factory");
        launch.assert_lanes(2, &lanes).await;
        assert_eq!((launch.stage_lane().await, launch.lane_events().await), (creates.first.clone(), events));
        creates.launch.finish().await;
    }

    /// The local stage is held after its grant was checked and before its load. The grant goes away then, while the
    /// cloud stage generates under the other Create.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_restart_of_a_debate_stage_cancels_its_generating_sibling() {
        let creates = TwoCreates::create_debate("stage-refused-debate", End::OnCancel).await;
        let launch = &creates.launch;
        let events = launch.lane_events().await;
        let held = launch.hold_spawn_of(DEBATE_LOCAL);
        let withdraw = async {
            let start = held.await;
            launch.wait_for_generation_of(DEBATE_CLOUD).await;
            creates.withdraw_bound().await;
            launch.assert_lease_of(DEBATE_LOCAL).await;
            start.notify_one();
        };
        let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), withdraw);
        assert_eq!(response, failed_closed());
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((ended.status, ended.stages.len()), (ModelLaneRoutingExecutionStatus::Cancelled, 2), "no join was scheduled");
        let mut reasons = vec![&ended.cancel_reason];
        for stage in ended.stages.values() {
            assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::Cancelled, 1), "{}", stage.stage_id);
            reasons.push(&stage.detail);
        }
        for reason in reasons { assert_refusal(reason); }
        // Both sessions were started and are over. `finish` checks that each has one stored STOP.
        let cloud = launch.plan.lane_of(DEBATE_CLOUD);
        launch.assert_lanes(2, &[(cloud, ModelLaneStatus::Cancelled, 0)]).await;
        let cloud_events = launch.lane_events_of(cloud).await;
        assert_eq!(cloud_events.len(), 2, "one start and one end: {cloud_events:?}");
        assert_eq!((launch.stage_lane().await, launch.lane_events().await), (creates.first.clone(), events.clone()));

        let recovered = launch.dispatch("recover").await;
        assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
        assert_eq!(recovered.execution, ended);
        assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&ended));
        launch.assert_lanes(2, &[(cloud, ModelLaneStatus::Cancelled, 0)]).await;
        assert_eq!((launch.lane_events_of(cloud).await, launch.lane_events().await), (cloud_events, events));
        creates.launch.finish().await;
    }

    /// As above, but the unload of the sibling fails. The end of the refused execution is stored all the same, so nothing
    /// ends the sessions of the wave once more. Red when the refused launch takes the open cleanup for an end that was
    /// not stored: that pass closes the sibling before the answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_restart_counts_its_end_as_stored_although_the_unload_of_the_sibling_failed() {
        let creates = TwoCreates::create_debate("stage-refused-unload", End::OnCancel).await;
        let launch = &creates.launch;
        let held = launch.hold_spawn_of(DEBATE_LOCAL);
        let unload = Probe::hold(&launch.probe.hold_unload);
        let withdraw = async {
            let start = held.await;
            launch.wait_for_generation_of(DEBATE_CLOUD).await;
            creates.withdraw_bound().await;
            launch.assert_lease_of(DEBATE_LOCAL).await;
            start.notify_one();
            // The refused session is unloaded first. The next unload is that of its sibling, by the cancel.
            unload.reached("unload").await;
            launch.probe.refuse_next_unload.store(true, Ordering::SeqCst);
            unload.release.notify_one();
        };
        let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), withdraw);
        assert_eq!(response, failed_closed());
        assert_eq!((launch.probe.unloads.load(Ordering::SeqCst), launch.coordinator.live_session_count()), (1, 1));
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!(ended.status, ModelLaneRoutingExecutionStatus::Cancelled);
        assert_refusal(&ended.cancel_reason);

        let (status, cancelled) = launch.post("cancel",
            json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(serde_json::from_value::<ModelLaneRoutingExecutionState>(cancelled).expect("typed cancelled execution"), ended);
        launch.assert_lanes(2, &[(launch.plan.lane_of(DEBATE_CLOUD), ModelLaneStatus::Cancelled, 0)]).await;
        creates.launch.finish().await;
    }

    /// The failed local attempt makes the cloud stage ready, so only the stored cancellation keeps it from starting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_recovery_starts_no_cloud_stage_after_a_failed_local_attempt_was_cancelled() {
        let launch = StageLaunch::create("stage-failed-cancel", ModelLaneRoutingPolicy::LocalFirst, End::Fail).await;
        let failed = launch.first_wave().await.execution;
        assert_eq!((failed.status, failed.stages[STAGE_ID].state),
            (ModelLaneRoutingExecutionStatus::Running, ModelLaneRoutingStageStateKind::Failed));
        launch.assert_cancel_ends(&failed).await;
        launch.assert_only_local_attempts(1).await;
        launch.assert_lanes(1, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Failed, 0)]).await;
        launch.finish().await;
    }

    /// The local stage fails and the same request runs the cloud stage in its place, which completes the execution. The
    /// failure stays stored. The cloud stage gets the first input and the failure, and no output of the failed stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cloud_escalation_completes_a_local_first_execution_and_keeps_the_local_failure() {
        const ESCALATION: &str = "cloud-escalation";
        let launch = StageLaunch::create("stage-escalation", ModelLaneRoutingPolicy::LocalFirst, End::LocalFails).await;
        let [messages, artifacts] = launch.stored_messages_and_artifacts().await;

        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(stages_of(&batch), [(STAGE_ID, ModelLaneRoutingStageStateKind::Failed),
            (ESCALATION, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        assert_eq!(launch.seeded.snapshot().await.expect("the stored execution"), batch.execution);
        let (local, cloud) = (&batch.execution.stages[STAGE_ID], &batch.execution.stages[ESCALATION]);
        assert_eq!((local.state, local.attempt), (ModelLaneRoutingStageStateKind::Failed, 1));
        assert!(local.detail.as_deref().is_some_and(|detail| detail.contains(FAILURE)), "{:?}", local.detail);
        assert!(local.output_ref.is_none() && local.output_message_ref.is_none() && local.output_payload.is_none(),
            "{local:?}");
        assert_eq!(cloud.attempt, 1);
        assert_eq!(cloud.output_payload.as_ref().expect("cloud output")["typed_output"]["proposal"], CLI_OUTPUT);
        assert_eq!(launch.stored_messages_and_artifacts().await, [messages + 1, artifacts + 1],
            "only the cloud stage stores an output");

        let input = launch.latest_input();
        let context = &launch.plan.request.context;
        assert_eq!((&input["stage_id"], &input["initial_input_ref"], &input["initial_input_sha256"]),
            (&json!(ESCALATION), &json!(context.initial_input_ref), &json!(context.initial_input_sha256)));
        assert_eq!(input["predecessor_outputs"], json!([]));
        assert_eq!(input["predecessor_states"], json!([{ "stage_id": STAGE_ID, "dispatch_target": local.dispatch_target,
            "state": local.state, "attempt": 1, "detail": local.detail }]));

        let lanes = [(launch.plan.lane_of(STAGE_ID), ModelLaneStatus::Failed, 0),
            (launch.plan.lane_of(ESCALATION), ModelLaneStatus::Completed, 0)];
        launch.assert_lanes(2, &lanes).await;
        launch.finish().await;
    }

    /// The first worker hangs with its finished output until its lease has ended and a second attempt runs. Its late
    /// output is refused, and the second attempt keeps its claim and its session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_late_output_of_a_replaced_attempt_is_refused_and_the_second_attempt_completes() {
        let release = Arc::new(Notify::new());
        let (end_first, first) = std::sync::mpsc::channel();
        let launch = StageLaunch::create("stage-late-output", ModelLaneRoutingPolicy::LocalFirst,
            End::FirstLate { first: Arc::new(std::sync::Mutex::new(Some(first))), release: release.clone() }).await;
        let late = tokio::spawn(launch.answer_to("lifecycle", launch.payload()));
        launch.wait_for_generation().await;
        let replaced = launch.stored_stage(STAGE_ID).await;
        assert_eq!((replaced.state, replaced.attempt), (ModelLaneRoutingStageStateKind::InFlight, 1));
        let [messages, artifacts] = launch.stored_messages_and_artifacts().await;
        launch.pass_lease_of(STAGE_ID).await;

        let order = async {
            launch.wait_for_generation_of(STAGE_ID).await;
            let running = launch.stored_stage(STAGE_ID).await;
            assert_eq!(running.attempt, 2);
            assert!(running.fencing_token.is_some() && running.fencing_token != replaced.fencing_token, "{running:?}");
            assert_ne!(running.instance_id, replaced.instance_id);

            end_first.send(()).expect("the first worker waits");
            let answer = timeout(Duration::from_secs(60), late).await.expect("the first request ends").expect("join it");
            assert_eq!(answer, failed_closed());
            let kept = launch.stored_stage(STAGE_ID).await;
            assert_eq!((kept.state, kept.attempt, &kept.fencing_token, &kept.instance_id),
                (ModelLaneRoutingStageStateKind::InFlight, 2, &running.fencing_token, &running.instance_id));
            assert_eq!(launch.coordinator.live_session_count(), 1, "the second session runs on");
            assert_eq!(launch.stored_messages_and_artifacts().await, [messages, artifacts],
                "the late output is not stored");
            release.notify_one();
        };
        let (batch, ()) = tokio::join!(launch.dispatch("recover"), order);
        assert_eq!(stages_of(&batch), [(STAGE_ID, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!((batch.execution.status, batch.execution.stages[STAGE_ID].attempt),
            (ModelLaneRoutingExecutionStatus::Succeeded, 2));
        assert_eq!(launch.seeded.snapshot().await.expect("the stored execution"), batch.execution);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        assert_eq!(launch.stored_messages_and_artifacts().await, [messages + 1, artifacts + 1]);
        launch.assert_only_local_attempts(2).await;
        launch.assert_lanes(2, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, 1)]).await;
        launch.finish().await;
    }

    /// The request that runs a stage is dropped, before the process of its session starts or while it generates. A
    /// generating session is ended by that. The stage stays as it was until its lease has ended. A recovery then ends the
    /// first attempt and runs a second one with a fence of its own.
    ///
    /// It replaces `ac9_crash_after_intent_before_spawn_completion_recovers_without_orphan` and
    /// `ac9_crash_after_persisted_spawn_intent_recovers_with_new_fence_and_compensation`. It does not prove the end of a
    /// process whose START was recorded when the request was dropped during the load, nor that of a stopped backend.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_worker_leaves_its_stage_to_a_recovery_and_no_session_behind() {
        for (label, generating) in [("stage-abort-start", false), ("stage-abort-generation", true)] {
            let release = Arc::new(Notify::new());
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::WhenReleased(release.clone())).await;
            let counts = launch.stored_messages_and_artifacts().await;
            let start = (!generating).then(|| Probe::hold(&launch.probe.hold_create));
            let worker = tokio::spawn(launch.answer_to("lifecycle", launch.payload()));
            match &start {
                Some(start) => start.reached("session start").await,
                None => launch.wait_for_generation_of(STAGE_ID).await,
            }
            worker.abort();
            assert!(worker.await.expect_err("the worker was aborted").is_cancelled(), "{label}");
            let started = usize::from(generating);
            timeout(Duration::from_secs(60), async {
                while (launch.probe.unloads.load(Ordering::SeqCst), launch.coordinator.live_session_count()) != (started, 0) {
                    sleep(Duration::from_millis(100)).await;
                }
            }).await.expect("the session of the aborted worker ends");
            let left = launch.stored_stage(STAGE_ID).await;
            assert_eq!((left.state, left.attempt), (ModelLaneRoutingStageStateKind::InFlight, 1), "{label}");
            assert_eq!(launch.probe.processes.lock().expect("process probe").len(), started, "{label}");
            let first = if generating { Some(launch.stage_lane().await) } else { None };
            if let Some(first) = &first {
                assert_eq!((&first.status, first.restart_generation), (&ModelLaneStatus::Cancelled, 0));
            }
            launch.pass_lease_of(STAGE_ID).await;
            assert_eq!(launch.stored_stage(STAGE_ID).await, left, "{label}: nothing changes the stage before the recovery");
            assert_eq!(launch.stored_messages_and_artifacts().await, counts, "{label}: no output of the dropped generation");

            release.notify_one();
            let batch = launch.dispatch("recover").await;
            assert_eq!(stages_of(&batch), [(STAGE_ID, ModelLaneRoutingStageStateKind::Succeeded)], "{label}: {:?}", batch.dispatched);
            assert_eq!(batch.execution.stages[STAGE_ID].attempt, 2, "{label}");
            launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
            assert_eq!(launch.stored_messages_and_artifacts().await, counts.map(|count| count + 1), "{label}: one output");
            launch.assert_only_local_attempts(2).await;
            launch.assert_first_attempt_compensated(&left).await;
            if let Some(first) = &first { launch.assert_restart_of(first).await; }
            launch.assert_lanes(started + 1, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, started as i64)]).await;
            launch.finish().await;
        }
    }

    /// What a recovery stores when it takes the attempt of `stage_id` in `execution` back.
    fn taken_back(execution: &ModelLaneRoutingExecutionState, stage_id: &str) -> RoutingCommit {
        let mut next = execution.clone();
        next.revision += 1;
        let stage = next.stages.get_mut(stage_id).expect("the stage to take back");
        stage.state = ModelLaneRoutingStageStateKind::Compensated;
        stage.lease_owner = None;
        stage.fencing_token = None;
        stage.lease_expires_at_unix_ms = None;
        stage.detail = Some("expired lease compensated; requeue pending".into());
        stage.updated_at_unix_ms = now_ms();
        let attempt = stage.clone();
        let events = required_events(&next, &attempt, "compensate", "compensated");
        (next, attempt, events)
    }

    /// Two recoveries read the execution while its stage generates and store their change only after the output was
    /// stored, which either took the very next revision or a later one. Both are refused and change no row, and no
    /// second attempt starts.
    ///
    /// It replaces `ac9_reassignment_cannot_cross_post_validation_output_barrier_or_create_stale_rows`, which held the
    /// output inside its transaction. It does not prove the order of two writes that are committed at the same time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stage_that_stored_its_output_is_not_taken_back_by_an_older_read() {
        let release = Arc::new(Notify::new());
        let launch = StageLaunch::create("stage-taken-back", ModelLaneRoutingPolicy::LocalFirst,
            End::WhenReleased(release.clone())).await;
        let counts = launch.stored_messages_and_artifacts().await;
        let order = async {
            launch.wait_for_generation_of(STAGE_ID).await;
            let older = launch.seeded.snapshot().await.expect("the stored execution");
            // Ends just after a renewal, so that the output is the next revision.
            launch.assert_runs_on(STAGE_ID).await;
            let last = launch.seeded.snapshot().await.expect("the stored execution");
            release.notify_one();
            (older, last)
        };
        let (batch, (older, last)) = tokio::join!(launch.dispatch("lifecycle"), order);
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        assert!(older.revision < last.revision);
        assert_eq!(batch.execution.revision, last.revision + 1, "the output was stored before the next renewal");
        let stored = launch.seeded.stored().await;
        for (read, refusal) in [(&older, "stale model-lane routing execution revision"),
            (&last, "model-lane routing execution retry conflict")] {
            assert_eq!((read.stages[STAGE_ID].state, read.stages[STAGE_ID].attempt), (ModelLaneRoutingStageStateKind::InFlight, 1));
            let error = launch.seeded.commit(read.revision, "compensated", taken_back(read, STAGE_ID)).await
                .expect_err("the stage has its output").to_string();
            assert!(error.contains(refusal), "{refusal}: {error}");
            assert_eq!(launch.seeded.stored().await, stored, "{refusal}: no row changes");
        }

        let recovered = launch.dispatch("recover").await;
        assert_eq!((recovered.dispatched.len(), &recovered.execution), (0, &batch.execution));
        assert_eq!(launch.stored_messages_and_artifacts().await, counts.map(|count| count + 1), "one output");
        launch.assert_only_local_attempts(1).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The operator answers the request of the first attempt, but a second attempt of the decision stage is stored
    /// before that answer is used. The answer is refused and changes nothing. The same answer to a waiting first attempt
    /// completes the execution: see `an_operator_acknowledgement_completes_the_execution_and_holds_no_publication_lock`.
    ///
    /// It replaces `ac9_authority_retry_rejects_late_prior_attempt_ack_and_uses_new_fence`. A second attempt that waits
    /// for its own answer cannot be reached, because the lane of the candidate has ended and takes no new request. So
    /// this does not prove the comparison of the answer with the request of the second attempt, nor a later success.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_operator_answer_does_not_settle_the_second_attempt() {
        const DECISION: &str = "operator-decision";
        let launch = StageLaunch::open("stage-late-answer", ModelLaneRoutingPolicy::OperatorLane,
            ProviderKind::OfficialCli, End::AtOnce, true).await;
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
        let (_, answer) = launch.record_operator_answer("stage-late-answer", &batch.execution).await;

        // Just after a renewal, so that no other one meets the change.
        let lease = launch.stored_lease_of(DECISION).await;
        timeout(Duration::from_secs(25), async {
            while launch.stored_lease_of(DECISION).await == lease { sleep(Duration::from_millis(100)).await; }
        }).await.expect("the waiting stage renews its lease");
        let waiting = launch.seeded.snapshot().await.expect("the stored execution");
        launch.seeded.commit(waiting.revision, "compensated", taken_back(&waiting, DECISION)).await
            .expect("take the first attempt back");
        let error = launch.recovery_error().await;
        assert!(error.contains("cannot append ModelLaneMessage for terminal source lane"), "{error}");
        let second = launch.stored_stage(DECISION).await;
        assert_eq!((second.state, second.attempt), (ModelLaneRoutingStageStateKind::Claimed, 2));
        assert!(second.fencing_token.is_some() && second.fencing_token != waiting.stages[DECISION].fencing_token, "{second:?}");

        let (stored, counts) = (launch.seeded.stored().await, launch.stored_messages_and_artifacts().await);
        assert_eq!(launch.post("authority", answer).await,
            (StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "model_lane_error" })));
        assert_eq!(launch.seeded.stored().await, stored, "the late answer changes no routing row");
        assert_eq!(launch.stored_messages_and_artifacts().await, counts);
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// A renewal of the lease is a stored revision with receipts of its own: the stage and the execution name newer ones
    /// than before, and the claim stays the same.
    ///
    /// It replaces `ac9_inflight_heartbeat_renews_lease_and_eventledger_pointer`. It does not prove the renewal of a
    /// stage that waits for its authority.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lease_renewal_moves_the_stage_and_its_execution_to_new_receipts() {
        let release = Arc::new(Notify::new());
        let launch = StageLaunch::create("stage-renewal", ModelLaneRoutingPolicy::LocalFirst,
            End::WhenReleased(release.clone())).await;
        let order = async {
            launch.wait_for_generation_of(STAGE_ID).await;
            let before = launch.seeded.snapshot().await.expect("the stored execution");
            launch.assert_runs_on(STAGE_ID).await;
            let after = launch.seeded.snapshot().await.expect("the stored execution");
            release.notify_one();
            (before, after)
        };
        let (batch, (before, after)) = tokio::join!(launch.dispatch("lifecycle"), order);
        assert!(after.revision > before.revision);
        let (old, new) = (&before.stages[STAGE_ID], &after.stages[STAGE_ID]);
        assert!(new.lease_expires_at_unix_ms > old.lease_expires_at_unix_ms, "{old:?} {new:?}");
        assert_eq!((new.state, new.attempt, &new.lease_owner, &new.fencing_token, &new.instance_id),
            (ModelLaneRoutingStageStateKind::InFlight, 1, &old.lease_owner, &old.fencing_token, &old.instance_id));
        let inspector = launch.seeded.authority.storage.test_inspector();
        for (kind, old_event, new_event, old_sequence, new_sequence) in [
            ("stage", &old.event_ledger_event_id, &new.event_ledger_event_id, old.event_ledger_seq, new.event_ledger_seq),
            ("execution", &before.event_ledger_event_id, &after.event_ledger_event_id, before.event_ledger_seq, after.event_ledger_seq),
        ] {
            assert_ne!(new_event, old_event, "{kind}");
            assert!(new_sequence > old_sequence, "{kind}: {old_sequence} {new_sequence}");
            for event in [old_event, new_event] {
                assert!(field_value_exists(&inspector, "kernel_event_ledger", "event_id", event).await, "{kind}: {event} is stored");
            }
        }
        launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// The content of a stage, without the receipt that every stored revision gives it.
    fn without_receipt(stage: &ModelLaneRoutingStageState) -> ModelLaneRoutingStageState {
        ModelLaneRoutingStageState { event_ledger_event_id: String::new(), event_ledger_seq: 0, ..stage.clone() }
    }

    /// Both model stages of the debate have succeeded and its join has not run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancellation_before_the_join_ends_the_debate_and_keeps_both_outputs() {
        let launch = StageLaunch::create("stage-cancel-join", ModelLaneRoutingPolicy::ParallelDebate, End::AtOnce).await;
        let left = launch.first_wave().await.execution;
        assert_eq!(left.stages.values().map(|stage| stage.state).collect::<Vec<_>>(), [ModelLaneRoutingStageStateKind::Succeeded; 2]);
        let ended = launch.assert_cancel_ends(&left).await;
        assert!(ended.stages.values().all(|stage| stage.output_ref.is_some()), "{:?}", ended.stages);
        launch.assert_lanes(2, &[(launch.plan.lane_of(DEBATE_LOCAL), ModelLaneStatus::Completed, 0),
            (launch.plan.lane_of(DEBATE_CLOUD), ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    /// The fixture stores the running execution with its ended stage through the public commit of the store. A cancel
    /// has to end such an execution, whatever left it behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancellation_ends_a_running_execution_whose_only_stage_is_cancelled() {
        let launch = StageLaunch::create("stage-left-running", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        for revision in 1..=3 { launch.store_revision(revision).await; }
        let left = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((left.status, left.stages[STAGE_ID].state),
            (ModelLaneRoutingExecutionStatus::Running, ModelLaneRoutingStageStateKind::Cancelled));
        launch.assert_cancel_ends(&left).await;
        launch.assert_only_local_attempts(1).await;
        launch.assert_factory_not_called();
        launch.finish().await;
    }

    /// The ids and states of the dispatched stages, in the order of the answer.
    fn stages_of(batch: &ModelLaneRoutingDispatchBatch) -> Vec<(&str, ModelLaneRoutingStageStateKind)> {
        batch.dispatched.iter().map(|stage| (stage.stage_id.as_str(), stage.state)).collect()
    }

    /// One lifecycle request runs every wave of its policy, to the end or to the wait for a decision. The answer
    /// names the stages of all waves in order, and every stage has one attempt.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_lifecycle_request_runs_the_whole_graph_of_every_policy() {
        use ModelLaneRoutingExecutionStatus as Status;
        use ModelLaneRoutingPolicy as Policy;
        use ModelLaneRoutingStageStateKind::{AwaitingAuthority, Joined, Succeeded};
        type Expected = &'static [(&'static str, ModelLaneRoutingStageStateKind)];
        let policies: [(&str, Policy, Expected, Status); 6] = [
            ("graph-local-first", Policy::LocalFirst, &[(STAGE_ID, Succeeded)], Status::Succeeded),
            ("graph-cloud-review", Policy::CloudReview,
                &[("local-candidate", Succeeded), ("cloud-review", Succeeded)], Status::Succeeded),
            ("graph-cloud-plan", Policy::CloudPlanLocalExecute,
                &[("cloud-plan", Succeeded), ("local-execute", Succeeded)], Status::Succeeded),
            ("graph-debate", Policy::ParallelDebate,
                &[(DEBATE_CLOUD, Succeeded), (DEBATE_LOCAL, Succeeded), (DEBATE_JOIN, Joined)], Status::Succeeded),
            ("graph-validator", Policy::ValidatorLane,
                &[("validation-candidate", Succeeded), ("validator-verdict", AwaitingAuthority)],
                Status::AwaitingAuthority),
            ("graph-operator", Policy::OperatorLane,
                &[("operator-candidate", Succeeded), ("operator-decision", AwaitingAuthority)], Status::AwaitingAuthority),
        ];
        for (label, policy, expected, status) in policies {
            let launch = StageLaunch::create(label, policy, End::AtOnce).await;
            if policy == Policy::CloudReview {
                *launch.probe.cli_output.lock().expect("CLI output") = Some(r#"{"verdict":"accept","review":"checked"}"#);
            }
            let batch = launch.dispatch("lifecycle").await;
            let mut stages = stages_of(&batch);
            // The two stages of the first wave of a debate end in any order.
            if policy == Policy::ParallelDebate { stages[..2].sort_by_key(|stage| stage.0); }
            assert_eq!(stages, expected, "{label}: {:?}", batch.dispatched);
            assert_eq!(batch.execution.status, status, "{label}");
            assert_eq!(batch.execution.stages.len(), expected.len(), "{label}");
            for (stage_id, state) in expected {
                let stage = &batch.execution.stages[*stage_id];
                assert_eq!((stage.state, stage.attempt), (*state, 1), "{label}: {stage_id}");
            }
            launch.seeded.assert_rows(&[("model_lane_routing_stage_attempt", expected.len() as u64)]).await;
            let lanes: Vec<_> = expected.iter().filter(|(_, state)| *state == Succeeded)
                .map(|(stage_id, _)| (launch.plan.lane_of(stage_id), ModelLaneStatus::Completed, 0)).collect();
            launch.assert_lanes(lanes.len(), &lanes).await;
            if policy == Policy::ParallelDebate {
                // The join reads the first input of the execution and the outputs of the two model stages.
                let stages = &batch.execution.stages;
                let mut inputs = stages[DEBATE_JOIN].input_refs.clone();
                let mut wanted = vec![launch.plan.request.context.initial_input_ref.clone()];
                wanted.extend([DEBATE_CLOUD, DEBATE_LOCAL].map(|stage| stages[stage].output_ref.clone().expect("output")));
                inputs.sort();
                wanted.sort();
                assert_eq!(inputs, wanted, "{label}");
            }
            if status == Status::AwaitingAuthority {
                launch.assert_authority_request(&batch.execution, expected[0].0, expected[1].0).await;
                // A renewal of the lease may already have been stored, so only the request is compared.
                let stored = launch.stored_stage(expected[1].0).await;
                assert!(stored.authority_request_message_ref.is_some(), "{label}: {stored:?}");
                assert_eq!(stored.authority_request_message_ref,
                    batch.execution.stages[expected[1].0].authority_request_message_ref, "{label}");
                // The heartbeat of the waiting stage ends with its execution.
                let (status, cancelled) = launch.post("cancel",
                    json!({ "execution_id": launch.plan.request.execution_id, "reason": "test over" })).await;
                assert_eq!(status, StatusCode::OK, "{cancelled}");
            } else {
                assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&batch.execution), "{label}");
            }
            launch.finish().await;
        }
    }

    /// The operator cancels after the output of the first stage is stored and before its wave has ended. The next
    /// wave starts nothing, and the output stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_cancel_between_two_waves_starts_no_later_stage() {
        const CANDIDATE: &str = "local-candidate";
        let launch = StageLaunch::create("stage-cancel-wave", ModelLaneRoutingPolicy::CloudReview, End::AtOnce).await;
        let unload = Probe::hold(&launch.probe.hold_unload);
        let cancel = async {
            unload.reached("model unload").await;
            assert_eq!(launch.stored_stage(CANDIDATE).await.state, ModelLaneRoutingStageStateKind::Succeeded);
            // The cancel waits for the held unload, so the unload goes on once the cancel is stored.
            let stored = async {
                timeout(Duration::from_secs(60), async {
                    while launch.seeded.snapshot().await.expect("the stored execution").status
                        != ModelLaneRoutingExecutionStatus::Cancelled
                    {
                        sleep(Duration::from_millis(100)).await;
                    }
                }).await.expect("the cancel is stored");
                unload.release.notify_one();
            };
            tokio::join!(launch.post("cancel",
                json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })), stored).0
        };
        let (batch, (status, cancelled)) = tokio::join!(launch.dispatch("lifecycle"), cancel);
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(stages_of(&batch), [(CANDIDATE, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((ended.status, ended.cancel_reason.as_deref(), ended.stages.len()),
            (ModelLaneRoutingExecutionStatus::Cancelled, Some("operator stop"), 1));
        assert_eq!(batch.execution, ended);
        assert!(ended.stages[CANDIDATE].output_ref.is_some(), "{:?}", ended.stages);
        launch.seeded.assert_rows(&[("model_lane_routing_stage_attempt", 1)]).await;
        assert_eq!(launch.probe.instances.lock().expect("instance probe").len(), 1, "one call of the factory");
        launch.assert_lanes(1, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    /// A drain begins after the output of the first stage is stored and before its wave has ended. The next stage is not
    /// claimed, so the execution stays running, and a recovery after a new start of the backend completes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drain_between_two_waves_leaves_the_execution_to_a_later_recovery() {
        const CANDIDATE: &str = "local-candidate";
        const REVIEW: &str = "cloud-review";
        let mut launch = StageLaunch::create("stage-drain-wave", ModelLaneRoutingPolicy::CloudReview, End::AtOnce).await;
        *launch.probe.cli_output.lock().expect("CLI output") = Some(r#"{"verdict":"accept","review":"checked"}"#);
        let unload = Probe::hold(&launch.probe.hold_unload);
        let drain = async {
            unload.reached("model unload").await;
            let mut drain = Box::pin(launch.coordinator.drain_all());
            // The first step of the drain refuses new sessions. The drain then waits for the held unload.
            assert!(futures::poll!(drain.as_mut()).is_pending(), "the drain waits for the session");
            unload.release.notify_one();
            drain.await
        };
        let (batch, drained) = tokio::join!(launch.dispatch("lifecycle"), drain);
        drained.expect("drain the coordinator");
        assert_eq!(stages_of(&batch), [(CANDIDATE, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!((batch.execution.status, batch.execution.stages.len()), (ModelLaneRoutingExecutionStatus::Running, 1));
        assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&batch.execution));
        launch.seeded.assert_rows(&[("model_lane_routing_stage_attempt", 1)]).await;
        assert_eq!(launch.probe.instances.lock().expect("instance probe").len(), 1, "one call of the factory");

        launch.start_again();
        let batch = launch.dispatch("recover").await;
        assert_eq!(stages_of(&batch), [(REVIEW, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        launch.assert_lanes(2, &[(launch.plan.lane_of(CANDIDATE), ModelLaneStatus::Completed, 0),
            (launch.plan.lane_of(REVIEW), ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    /// After a drain has begun a lifecycle request stores its execution and a recovery reads it, but both start
    /// nothing. A recovery after a new start of the backend completes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drained_coordinator_starts_no_stage_and_a_later_recovery_completes_the_execution() {
        let mut launch = StageLaunch::create("stage-drained", ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
        launch.coordinator.drain_all().await.expect("drain the coordinator");
        let begun = launch.dispatch("lifecycle").await;
        assert!(begun.dispatched.is_empty(), "{:?}", begun.dispatched);
        assert_eq!((begun.execution.status, begun.execution.stages.len()), (ModelLaneRoutingExecutionStatus::Running, 1));
        // The new execution already has its first stage, which waits for a claim.
        let first = &begun.execution.stages[STAGE_ID];
        assert_eq!((first.state, first.attempt), (ModelLaneRoutingStageStateKind::Scheduled, 1));
        assert!(first.lease_owner.is_none() && first.fencing_token.is_none() && first.lease_expires_at_unix_ms.is_none()
            && first.instance_id.is_none() && first.lane_id.is_none(), "{first:?}");
        launch.seeded.assert_revision(1, 1).await;

        let recovered = launch.dispatch("recover").await;
        assert!(recovered.dispatched.is_empty(), "{:?}", recovered.dispatched);
        assert_eq!(recovered.execution, begun.execution, "the recovery changes nothing");
        assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&begun.execution));
        launch.seeded.assert_revision(1, 1).await;
        launch.assert_factory_not_called();
        assert!(launch.stored_lane_statuses().await.is_empty(), "no launch is stored");

        launch.start_again();
        let batch = launch.dispatch("recover").await;
        assert_eq!(stages_of(&batch), [(STAGE_ID, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Completed, 0).await;
        launch.finish().await;
    }

    /// A drain begins after the claim of the local stage: before the start of its session, or while its model loads.
    /// The stage stays in flight and the cloud stage does not get ready. After a new start of the backend and the end
    /// of the lease a recovery completes the local stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drain_after_the_claim_leaves_the_local_stage_in_flight_and_starts_no_cloud_stage() {
        for (label, loading) in [("stage-drain-claimed", false), ("stage-drain-loading", true)] {
            let mut launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, End::AtOnce).await;
            let hold = if loading { Probe::hold(&launch.probe.hold_load) } else { Hold::default() };
            if !loading {
                launch.coordinator.set_routing_after_launch_intent_pause_for_test(hold.arrived.clone(), hold.release.clone());
            }
            let drain = async {
                hold.reached(label).await;
                let mut drain = Box::pin(launch.coordinator.drain_all());
                // The first step of the drain refuses new sessions and cancels a load.
                let first = futures::poll!(drain.as_mut());
                hold.release.notify_one();
                match first {
                    std::task::Poll::Ready(drained) => drained,
                    std::task::Poll::Pending => drain.await,
                }
            };
            let (response, drained) = tokio::join!(launch.post("lifecycle", launch.payload()), drain);
            drained.expect("drain the coordinator");
            assert_eq!(response, failed_closed(), "{label}");
            let execution = launch.seeded.snapshot().await.expect("the stored execution");
            assert_eq!(execution.status, ModelLaneRoutingExecutionStatus::Running, "{label}");
            let stage = &execution.stages[STAGE_ID];
            assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::InFlight, 1), "{label}: {stage:?}");
            launch.assert_only_local_attempts(1).await;
            launch.assert_lanes(usize::from(loading), &[]).await;

            launch.start_again();
            launch.pass_lease_of(STAGE_ID).await;
            let batch = launch.dispatch("recover").await;
            assert_eq!(stages_of(&batch), [(STAGE_ID, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
            assert_eq!((batch.execution.status, batch.execution.stages[STAGE_ID].attempt),
                (ModelLaneRoutingExecutionStatus::Succeeded, 2), "{label}");
            launch.assert_only_local_attempts(2).await;
            launch.assert_lanes(usize::from(loading) + 1,
                &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, 0)]).await;
            launch.finish().await;
        }
    }

    /// A drain ends the generation of the local stage: the runtime reports an error, or cut-off text and a normal end.
    /// The stage stays in flight without an output, and the cloud stage does not get ready. After a new start of the
    /// backend and the end of the lease a recovery completes the local stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_drain_during_the_generation_leaves_the_local_stage_in_flight_without_an_output() {
        for (label, end) in [("stage-drain-error", End::OnCancel),
            ("stage-drain-cut-off", End::CutOff { at_once: false, reason: FinishReason::Cancelled })] {
            let mut launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst, end).await;
            let [messages, artifacts] = launch.stored_messages_and_artifacts().await;
            let mut execute = Box::pin(launch.post("lifecycle", launch.payload()));
            tokio::select! {
                response = &mut execute => panic!("{label}: the stage ended before the drain: {response:?}"),
                () = launch.probe.generating.notified() => {}
            }
            let (response, drained) = tokio::join!(execute, launch.coordinator.drain_all());
            drained.expect("drain the coordinator");
            assert_eq!(response, failed_closed(), "{label}");
            let execution = launch.seeded.snapshot().await.expect("the stored execution");
            assert_eq!(execution.status, ModelLaneRoutingExecutionStatus::Running, "{label}");
            let stage = &execution.stages[STAGE_ID];
            assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::InFlight, 1), "{label}: {stage:?}");
            assert!(stage.output_ref.is_none(), "{label}: {stage:?}");
            assert_eq!(launch.stored_messages_and_artifacts().await, [messages, artifacts], "{label}: no output");
            launch.assert_only_local_attempts(1).await;
            launch.assert_ended(&[&launch.plan], ModelLaneStatus::Cancelled, 0).await;
            let first = launch.stage_lane().await;

            launch.start_again();
            launch.pass_lease_of(STAGE_ID).await;
            let batch = launch.dispatch("recover").await;
            assert_eq!(stages_of(&batch), [(STAGE_ID, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
            assert_eq!((batch.execution.status, batch.execution.stages[STAGE_ID].attempt),
                (ModelLaneRoutingExecutionStatus::Succeeded, 2), "{label}");
            launch.assert_output(&launch.plan, &batch, STAGE_ID).await;
            assert_eq!(launch.stored_messages_and_artifacts().await, [messages + 1, artifacts + 1], "{label}: one output");
            launch.assert_only_local_attempts(2).await;
            launch.assert_restart_of(&first).await;
            launch.assert_lanes(2, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, 1)]).await;
            launch.finish().await;
        }
    }

    /// Without a drain and without a cancel of the operator, text that the runtime marks as cancelled or as ended by an
    /// error fails its stage, although the stream ends normally.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cut_off_generation_fails_its_stage_and_stores_no_output() {
        for (label, reason, failure) in [("stage-cut-off", FinishReason::Cancelled, "generation was cancelled"),
            ("stage-cut-off-error", FinishReason::Error, "generation ended with an error")] {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::LocalFirst,
                End::CutOff { at_once: true, reason }).await;
            let stored = launch.stored_messages_and_artifacts().await;
            let batch = launch.first_wave().await;
            assert_eq!(stages_of(&batch), [(STAGE_ID, ModelLaneRoutingStageStateKind::Failed)], "{:?}", batch.dispatched);
            let stage = &batch.execution.stages[STAGE_ID];
            assert!(stage.output_ref.is_none(), "{label}: {stage:?}");
            let detail = stage.detail.as_deref().expect("failure detail");
            assert!(detail.contains(failure), "{label}: {detail}");
            assert_eq!(launch.stored_messages_and_artifacts().await, stored, "{label}: no output");
            launch.assert_ended(&[&launch.plan], ModelLaneStatus::Cancelled, 0).await;
            launch.finish().await;
        }
    }

    /// The local stage of a debate finishes after a drain has begun, while the start of the cloud session still holds
    /// that drain up. The finished output is stored; only the cloud stage stays in flight.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_output_that_finishes_during_a_drain_is_stored() {
        let release = Arc::new(Notify::new());
        let launch = StageLaunch::create("stage-drain-finished", ModelLaneRoutingPolicy::ParallelDebate,
            End::WhenReleased(release.clone())).await;
        let held = launch.hold_spawn_of(DEBATE_CLOUD);
        let drain = async {
            let start = held.await;
            launch.wait_for_generation_of(DEBATE_LOCAL).await;
            let mut drain = Box::pin(launch.coordinator.drain_all());
            // The first step of the drain refuses new sessions. It cancels nothing before the held start goes on.
            assert!(futures::poll!(drain.as_mut()).is_pending(), "the drain waits for the held start");
            release.notify_one();
            timeout(Duration::from_secs(60), async {
                while launch.probe.unloads.load(Ordering::SeqCst) == 0 { sleep(Duration::from_millis(100)).await; }
            }).await.expect("the local session ends");
            start.notify_one();
            drain.await
        };
        let (response, drained) = tokio::join!(launch.post("lifecycle", launch.payload()), drain);
        drained.expect("drain the coordinator");
        assert_eq!(response, failed_closed());
        let execution = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((execution.status, execution.stages.len()), (ModelLaneRoutingExecutionStatus::Running, 2));
        let (local, cloud) = (&execution.stages[DEBATE_LOCAL], &execution.stages[DEBATE_CLOUD]);
        assert_eq!(local.state, ModelLaneRoutingStageStateKind::Succeeded, "{local:?}");
        assert_eq!(local.output_payload.as_ref().expect("stage output")["typed_output"]["proposal"], OUTPUT);
        assert_eq!((cloud.state, cloud.attempt), (ModelLaneRoutingStageStateKind::InFlight, 1), "{cloud:?}");
        assert!(cloud.output_ref.is_none(), "{cloud:?}");
        let lanes = launch.plan.replay(&launch.seeded.authority).await.lanes;
        let lane = lanes.iter().find(|lane| lane.lane_id == launch.plan.lane_of(DEBATE_LOCAL)).expect("the local lane");
        assert_eq!(lane.status, ModelLaneStatus::Completed);
        assert_eq!(launch.coordinator.live_session_count(), 0);
        launch.finish().await;
    }

    /// The operator cancels while a drain that ended the generation still unloads the model. The stored cancel wins.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_operator_cancel_during_a_drain_ends_the_stage_as_cancelled() {
        let launch = StageLaunch::create("stage-drain-cancel", ModelLaneRoutingPolicy::LocalFirst, End::OnCancel).await;
        let unload = Probe::hold(&launch.probe.hold_unload);
        let mut execute = Box::pin(launch.dispatch("lifecycle"));
        tokio::select! {
            batch = &mut execute => panic!("the stage ended before the drain: {:?}", batch.dispatched),
            () = launch.probe.generating.notified() => {}
        }
        let cancel = async {
            unload.reached("model unload").await;
            // The cancel and the stage wait for the held unload, so the unload goes on once the cancel is stored.
            let stored = async {
                timeout(Duration::from_secs(60), async {
                    while launch.seeded.snapshot().await.expect("the stored execution").status
                        != ModelLaneRoutingExecutionStatus::Cancelled
                    {
                        sleep(Duration::from_millis(100)).await;
                    }
                }).await.expect("the cancel is stored");
                unload.release.notify_one();
            };
            tokio::join!(launch.post("cancel",
                json!({ "execution_id": launch.plan.request.execution_id, "reason": "operator stop" })), stored).0
        };
        let (batch, drained, (status, cancelled)) = tokio::join!(execute, launch.coordinator.drain_all(), cancel);
        drained.expect("drain the coordinator");
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(stages_of(&batch), [(STAGE_ID, ModelLaneRoutingStageStateKind::Cancelled)], "{:?}", batch.dispatched);
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((ended.status, ended.cancel_reason.as_deref(), ended.stages[STAGE_ID].state),
            (ModelLaneRoutingExecutionStatus::Cancelled, Some("operator stop"), ModelLaneRoutingStageStateKind::Cancelled));
        launch.assert_only_local_attempts(1).await;
        launch.assert_ended(&[&launch.plan], ModelLaneStatus::Cancelled, 0).await;
        launch.finish().await;
    }

    /// The login loses its session or its grant after the output of the first stage is stored and before its wave
    /// has ended. No later stage starts, and the stored output stays. Known limit, as in the tests of a revoked own
    /// session: nothing can store the end of the cleanup for the withdrawn login, so the session keeps its slot
    /// until the shutdown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_login_withdrawn_between_two_waves_starts_no_later_stage() {
        for (label, session) in [("stage-wave-session", true), ("stage-wave-grant", false)] {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::CloudReview, End::AtOnce).await;
            let authority = &launch.seeded.authority;
            let grant = workspace_decision(authority, ResourceAction::Update).await.grant_id;
            let unload = Probe::hold(&launch.probe.hold_unload);
            let withdraw = async {
                unload.reached("model unload").await;
                let withdrawn = async {
                    if session { authority.storage.revoke_session(&authority.identity.session_id).await }
                    else { authority.storage.revoke_grant(&grant).await }
                };
                timeout(PUBLICATION, withdrawn).await.expect("an authority change does not wait for the stage")
                    .expect("withdraw the login");
                unload.release.notify_one();
            };
            let (response, ()) = tokio::join!(launch.post("lifecycle", launch.payload()), withdraw);
            assert_eq!(response, failed_closed(), "{label}");
            launch.seeded.assert_rows(&[("model_lane_routing_stage_attempt", 1), ("model_lane_routing_outbox", 1)]).await;
            assert!(launch.stored_stage_is("succeeded").await, "{label}: the output of the first wave stays");
            assert_eq!(launch.probe.instances.lock().expect("instance probe").len(), 1, "{label}: one call of the factory");
            assert_eq!(launch.stored_lane_statuses().await, [ModelLaneStatus::Completed], "{label}");
            launch.finish_held().await;
        }
    }

    /// The local stage of the second wave has a lane from before. The grant of that lane goes away while the first
    /// wave ends, so the second launch is refused before its load. That ends the execution with the reason, and the
    /// plan of the first wave stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_launch_refused_in_the_second_wave_ends_the_execution_and_keeps_the_first_output() {
        const PLAN: &str = "cloud-plan";
        const EXECUTE: &str = "local-execute";
        let policy = ModelLaneRoutingPolicy::CloudPlanLocalExecute;
        let launch = StageLaunch::create("stage-wave-refused", policy, End::AtOnce).await;
        let creates = TwoCreates::bind_first_lane(launch, EXECUTE).await;
        let launch = &creates.launch;
        let events = launch.lane_events().await;
        let unload = Probe::hold(&launch.probe.hold_unload);
        let withdraw = async {
            unload.reached("model unload").await;
            creates.withdraw_bound().await;
            unload.release.notify_one();
        };
        let (error, ()) = tokio::join!(launch.lifecycle_error(), withdraw);
        assert!(error.contains("routing initial execution committed at"), "{error}");
        assert_refusal(&Some(error));
        let ended = launch.seeded.snapshot().await.expect("the stored execution");
        assert_eq!((ended.status, ended.stages.len()), (ModelLaneRoutingExecutionStatus::Cancelled, 2));
        assert_refusal(&ended.cancel_reason);
        assert_eq!([PLAN, EXECUTE].map(|stage| (ended.stages[stage].state, ended.stages[stage].attempt)),
            [(ModelLaneRoutingStageStateKind::Succeeded, 1), (ModelLaneRoutingStageStateKind::Cancelled, 1)]);
        assert_eq!(ended.stages[PLAN].output_payload.as_ref().expect("the plan")["typed_output"]["proposal"], CLI_OUTPUT);
        launch.assert_lanes(1, &[(launch.plan.lane_of(PLAN), ModelLaneStatus::Completed, 0)]).await;
        assert_eq!((launch.stage_lane().await, launch.lane_events().await), (creates.first.clone(), events));
        assert_eq!(launch.probe.instances.lock().expect("instance probe").len(), 1, "one call of the factory");
        creates.launch.finish().await;
    }

    /// The same lifecycle request again while the stage of the second wave generates. It claims nothing and answers
    /// at once, and the first request ends with one output for every stage.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_lifecycle_request_during_the_second_wave_starts_nothing() {
        const PLAN: &str = "cloud-plan";
        const EXECUTE: &str = "local-execute";
        let release = Arc::new(Notify::new());
        let launch = StageLaunch::create("stage-wave-twice", ModelLaneRoutingPolicy::CloudPlanLocalExecute,
            End::First { cli: true, release: release.clone() }).await;
        let [messages, artifacts] = launch.stored_messages_and_artifacts().await;
        let again = async {
            timeout(Duration::from_secs(60), async {
                while launch.probe.prompts.lock().expect("prompt probe").len() < 2 {
                    sleep(Duration::from_millis(100)).await;
                }
            }).await.expect("the stage of the second wave generates");
            let second = launch.dispatch("lifecycle").await;
            assert!(second.dispatched.is_empty(), "{:?}", second.dispatched);
            assert_eq!((second.execution.status, second.execution.stages[EXECUTE].state),
                (ModelLaneRoutingExecutionStatus::Running, ModelLaneRoutingStageStateKind::InFlight));
            release.notify_one();
        };
        let (batch, ()) = tokio::join!(launch.dispatch("lifecycle"), again);
        assert_eq!(stages_of(&batch), [(PLAN, ModelLaneRoutingStageStateKind::Succeeded),
            (EXECUTE, ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        assert_eq!(launch.seeded.snapshot().await.as_ref(), Some(&batch.execution));
        assert_eq!(launch.probe.instances.lock().expect("instance probe").len(), 2, "two calls of the factory");
        launch.seeded.assert_rows(&[("model_lane_routing_stage_attempt", 2)]).await;
        assert_eq!(launch.stored_messages_and_artifacts().await, [messages + 2, artifacts + 2], "one output per stage");
        launch.assert_lanes(2, &[(launch.plan.lane_of(PLAN), ModelLaneStatus::Completed, 0),
            (launch.plan.lane_of(EXECUTE), ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    const CLOUD_PLAN: &str = "cloud-plan";
    const WITHDRAWN: &str = "ConsentReceipt is revoked";
    const EXPIRED: &str = "ConsentReceipt validity window is not current";

    type ConsentChange = fn(&mut NewModelLaneCloudProjectionPlan, &mut NewModelLaneCloudConsentReceipt);

    fn unchanged(_: &mut NewModelLaneCloudProjectionPlan, _: &mut NewModelLaneCloudConsentReceipt) {}
    fn expired(_: &mut NewModelLaneCloudProjectionPlan, consent: &mut NewModelLaneCloudConsentReceipt) {
        let now = chrono::Utc::now();
        consent.valid_from_utc = (now - chrono::Duration::hours(2)).to_rfc3339();
        consent.valid_until_utc = (now - chrono::Duration::hours(1)).to_rfc3339();
    }
    /// One consent for the whole run, with the lane of the CLI stage as its only target.
    fn whole_run(plan: &mut NewModelLaneCloudProjectionPlan, consent: &mut NewModelLaneCloudConsentReceipt) {
        let target = ModelLaneCloudConsentTargetBinding {
            lane_id: plan.lane_id.take().expect("lane of the plan"),
            model_session_id: plan.model_session_id.take().expect("session of the plan"),
            provider_kind: plan.provider_kind.take().expect("provider of the plan"),
            requested_model_id: plan.requested_model_id.take().expect("model of the plan"),
            capability_snapshot_ref: "capability-snapshot://cli-consent".into(),
            provider_endpoint_ref: plan.fan_out_targets[0].clone(),
        };
        (plan.consent_scope, plan.target_bindings) = (ModelLaneCloudConsentScope::SingleRun, vec![target]);
        (consent.lane_id, consent.model_session_id, consent.provider_kind, consent.requested_model_id) = (None, None, None, None);
        (consent.consent_scope, consent.target_bindings) = (plan.consent_scope, plan.target_bindings.clone());
    }

    impl StageLaunch {
        /// Stores the consent that the request names, for the official CLI stage `stage_id`. No route stores a consent
        /// for a CLI lane. The writer takes only a BYOK provider, and the check of a CLI launch does not compare it.
        async fn store_cli_consent(&self, stage_id: &str, change: ConsentChange) {
            let mut lane = self.launched_lane(stage_id);
            assert_eq!(lane.provider_kind, ModelLaneProviderKind::OfficialCli);
            assert_eq!(lane.consent_receipt_ref, self.plan.request.authority.cloud_consent_receipt_ref);
            lane.projection_plan_ref = Some(format!("cloud-projection-plan://{}", lane.lane_id));
            self.seeded.authority.record_consent_with(&lane, |plan, consent| {
                plan.provider_kind = Some("openai".into());
                consent.provider_kind = plan.provider_kind.clone();
                change(plan, consent);
            }).await.expect("store the consent for the CLI stage");
        }
        async fn withdraw_consent(&self) {
            let consent = self.plan.request.authority.cloud_consent_receipt_ref.as_deref().expect("the named consent");
            let cancelled = timeout(PUBLICATION, signed_in(&self.seeded.authority, ResourceAction::Update, async {
                Ok(Box::pin(self.coordinator.revoke_cloud_consent_receipt(consent, "operator-action://cli-consent",
                    "no longer wanted")).await)
            })).await.expect("a withdrawal does not wait for the stage").expect("sign in for the withdrawal")
                .expect("withdraw the consent");
            assert!(cancelled.is_empty(), "no cloud lane is stored: {cancelled:?}");
        }
        /// The last dispatched stage failed on its consent before the program started, and that ended the execution.
        /// `started` sessions had started before.
        async fn assert_consent_refused(&self, batch: &ModelLaneRoutingDispatchBatch, stage_id: &str, attempt: u32,
            reason: &str, started: usize) {
            let last = batch.dispatched.last().expect("a dispatched stage");
            assert_eq!((last.stage_id.as_str(), last.state), (stage_id, ModelLaneRoutingStageStateKind::Failed), "{last:?}");
            let stage = &batch.execution.stages[stage_id];
            assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::Failed, attempt), "{stage:?}");
            let detail = stage.detail.as_deref().expect("the reason of the refusal");
            assert!(detail.contains("Dexterity cloud consent preflight failed") && detail.contains(reason), "{detail}");
            assert!(stage.output_ref.is_none(), "{stage:?}");
            assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Failed);
            assert_eq!(self.seeded.snapshot().await.as_ref(), Some(&batch.execution));
            assert_eq!(self.probe.instances.lock().expect("instance probe").len(), started, "calls of the factory");
            assert_eq!(self.probe.prompts.lock().expect("prompt probe").len(), started, "sent prompts");
            assert_eq!(self.coordinator.live_session_count(), 0);
        }
    }

    /// Red when the launch of an official CLI session does not read its stored consent: the program then starts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cli_stage_does_not_start_without_a_valid_stored_consent() {
        for (label, change, withdrawn, retry, reason) in [
            ("cli-consent-withdrawn", unchanged as ConsentChange, true, false, WITHDRAWN),
            ("cli-consent-expired", expired as ConsentChange, false, false, EXPIRED),
            ("cli-consent-retry", unchanged as ConsentChange, true, true, WITHDRAWN),
        ] {
            let launch = StageLaunch::create(label, ModelLaneRoutingPolicy::CloudPlanLocalExecute, End::AtOnce).await;
            launch.store_cli_consent(CLOUD_PLAN, change).await;
            if retry {
                launch.store_stage(CLOUD_PLAN, 1, 1, (ModelLaneRoutingStageStateKind::Scheduled, "initial", "pending", None)).await;
                launch.store_stage(CLOUD_PLAN, 1, 2, (ModelLaneRoutingStageStateKind::Claimed, "claim", "claimed",
                    Some(("stopped-worker", "stopped-fence", now_ms() - 1_000)))).await;
            }
            if withdrawn { launch.withdraw_consent().await; }
            let batch = launch.dispatch(if retry { "recover" } else { "lifecycle" }).await;
            launch.assert_consent_refused(&batch, CLOUD_PLAN, if retry { 2 } else { 1 }, reason, 0).await;
            launch.finish().await;
        }
    }

    /// The database hides a damaged consent row, so its read gives no row. Red when that counts as a reference without
    /// a stored consent, which starts the program.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cli_stage_does_not_start_when_its_stored_consent_cannot_be_read() {
        let launch = StageLaunch::create("cli-consent-damaged", ModelLaneRoutingPolicy::CloudPlanLocalExecute, End::AtOnce).await;
        launch.store_cli_consent(CLOUD_PLAN, unchanged).await;
        {
            let storage = &launch.seeded.authority.storage;
            let (inspector, mutator) = (storage.test_inspector(), storage.test_mutator());
            let table = inspector.table_selector("model_lane_cloud_authority").await.expect("select the cloud authority");
            let field = |name: &str| table.field(name).expect("cataloged field");
            let stored = inspector.project(&table, &[field("kind")], RowFilter::FieldEquals {
                field: field("kind"), value: "consent_receipt".into(),
            }).await.expect("read the consent as root");
            assert_eq!(stored.len(), 1, "one stored consent");
            mutator.update_row(&table, stored[0].record_id.key_string().expect("string record key"),
                &[TestFieldMutation::new(field("record_json"), TestMutationValue::string("{}"))]).await.expect("damage the consent");
        }
        let batch = launch.dispatch("lifecycle").await;
        launch.assert_consent_refused(&batch, CLOUD_PLAN, 1, "is stored but cannot be read", 0).await;
        launch.finish().await;
    }

    /// The consent is withdrawn while the first wave ends. Red when the launch of the second wave does not read it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_consent_withdrawn_between_two_waves_starts_no_cli_stage() {
        const REVIEW: &str = "cloud-review";
        let launch = StageLaunch::create("cli-consent-wave", ModelLaneRoutingPolicy::CloudReview, End::AtOnce).await;
        launch.store_cli_consent(REVIEW, unchanged).await;
        let unload = Probe::hold(&launch.probe.hold_unload);
        let withdraw = async {
            unload.reached("model unload").await;
            launch.withdraw_consent().await;
            unload.release.notify_one();
        };
        let (batch, ()) = tokio::join!(launch.dispatch("lifecycle"), withdraw);
        assert_eq!(stages_of(&batch), [("local-candidate", ModelLaneRoutingStageStateKind::Succeeded),
            (REVIEW, ModelLaneRoutingStageStateKind::Failed)], "{:?}", batch.dispatched);
        launch.assert_consent_refused(&batch, REVIEW, 1, WITHDRAWN, 1).await;
        launch.assert_lanes(1, &[(launch.plan.lane_id.as_str(), ModelLaneStatus::Completed, 0)]).await;
        launch.finish().await;
    }

    /// A drain interrupts the CLI stage while it generates. With its consent still valid, a recovery after a new start
    /// of the backend sends the prompt again. Withdrawn or expired in the meantime, it starts nothing; that is red when
    /// the resumed launch does not read the consent again. So that no clock decides, the expired consent is stored after
    /// the interruption: the first launch finds an unknown reference, and only the resumed one finds the expired consent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupted_cli_stage_sends_its_prompt_again_only_with_a_valid_consent() {
        for (label, change, withdrawn, refusal) in [
            ("cli-resume-valid", unchanged as ConsentChange, false, None),
            ("cli-resume-withdrawn", unchanged as ConsentChange, true, Some(WITHDRAWN)),
            ("cli-resume-expired", expired as ConsentChange, false, Some(EXPIRED)),
        ] {
            let mut launch = StageLaunch::create(label, ModelLaneRoutingPolicy::CloudPlanLocalExecute, End::OnCancel).await;
            let late = refusal == Some(EXPIRED);
            if !late { launch.store_cli_consent(CLOUD_PLAN, change).await; }
            let mut execute = Box::pin(launch.post("lifecycle", launch.payload()));
            tokio::select! {
                response = &mut execute => panic!("{label}: the stage ended before the drain: {response:?}"),
                () = launch.wait_for_generation() => {}
            }
            let (response, drained) = tokio::join!(execute, launch.coordinator.drain_all());
            drained.expect("drain the coordinator");
            assert_eq!(response, failed_closed(), "{label}");
            let stage = launch.stored_stage(CLOUD_PLAN).await;
            assert_eq!((stage.state, stage.attempt), (ModelLaneRoutingStageStateKind::InFlight, 1), "{label}: {stage:?}");
            let lane_id = launch.plan.lane_of(CLOUD_PLAN).to_owned();
            launch.assert_lanes(1, &[(lane_id.as_str(), ModelLaneStatus::Cancelled, 0)]).await;

            launch.start_again();
            if late { launch.store_cli_consent(CLOUD_PLAN, change).await; }
            if withdrawn { launch.withdraw_consent().await; }
            launch.pass_lease_of(CLOUD_PLAN).await;
            let batch = launch.dispatch("recover").await;
            if let Some(reason) = refusal {
                launch.assert_consent_refused(&batch, CLOUD_PLAN, 2, reason, 1).await;
                launch.assert_lanes(1, &[(lane_id.as_str(), ModelLaneStatus::Cancelled, 0)]).await;
            } else {
                assert_eq!(batch.dispatched.first().map(|stage| (stage.stage_id.as_str(), stage.state)),
                    Some((CLOUD_PLAN, ModelLaneRoutingStageStateKind::Succeeded)), "{:?}", batch.dispatched);
                assert_eq!(batch.execution.stages[CLOUD_PLAN].attempt, 2);
                assert_eq!(launch.probe.prompts.lock().expect("prompt probe").len(), 2, "the prompt is sent again");
            }
            launch.finish().await;
        }
    }

    /// The consent is withdrawn while the CLI stage generates, or while the local stage before it does. Red when the
    /// withdrawal reports "live cleanup does not match the committed lane and process" for such a session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_withdrawn_consent_cancels_a_running_stage_without_a_cloud_lane() {
        for (label, policy, running, cli) in [
            ("cli-withdraw-running", ModelLaneRoutingPolicy::CloudPlanLocalExecute, CLOUD_PLAN, CLOUD_PLAN),
            ("local-withdraw-running", ModelLaneRoutingPolicy::CloudReview, "local-candidate", "cloud-review"),
        ] {
            let launch = StageLaunch::create(label, policy, End::OnCancel).await;
            launch.store_cli_consent(cli, unchanged).await;
            let withdraw = async {
                launch.wait_for_generation_of(running).await;
                launch.withdraw_consent().await;
            };
            let (batch, ()) = timeout(Duration::from_secs(120), async { tokio::join!(launch.dispatch("lifecycle"), withdraw) })
                .await.expect("the withdrawal ends the generation");
            assert_eq!(stages_of(&batch), [(running, ModelLaneRoutingStageStateKind::Failed)], "{label}: {:?}", batch.dispatched);
            assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Failed, "{label}");
            assert!(batch.execution.stages[running].output_ref.is_none(), "{label}");
            launch.assert_lanes(1, &[(launch.plan.lane_of(running), ModelLaneStatus::Cancelled, 0)]).await;
            launch.finish().await;
        }
    }

    /// Red when the routing refuses a consent for a whole run although no stage is BYOK. That a BYOK stage refuses it
    /// is proven by `a_routing_stage_refuses_a_consent_for_a_whole_run`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cli_stage_runs_under_a_consent_for_a_whole_run() {
        let launch = StageLaunch::create("cli-consent-run", ModelLaneRoutingPolicy::CloudPlanLocalExecute, End::AtOnce).await;
        launch.store_cli_consent(CLOUD_PLAN, whole_run).await;
        let batch = launch.dispatch("lifecycle").await;
        assert_eq!(stages_of(&batch), [(CLOUD_PLAN, ModelLaneRoutingStageStateKind::Succeeded),
            ("local-execute", ModelLaneRoutingStageStateKind::Succeeded)], "{:?}", batch.dispatched);
        assert_eq!(batch.execution.status, ModelLaneRoutingExecutionStatus::Succeeded);
        launch.finish().await;
    }

    /// `stage` in another state, with a new lease only where the product gives one.
    fn in_state(stage: &ModelLaneRoutingStageState, state: ModelLaneRoutingStageStateKind) -> ModelLaneRoutingStageState {
        use ModelLaneRoutingStageStateKind as State;
        let leased = matches!(state, State::Claimed | State::InFlight | State::AwaitingAuthority);
        ModelLaneRoutingStageState {
            state,
            lease_owner: leased.then(|| "worker-a".into()),
            fencing_token: leased.then(|| "fence-a".into()),
            lease_expires_at_unix_ms: leased.then(|| now_ms() + 600_000),
            updated_at_unix_ms: now_ms(),
            ..stage.clone()
        }
    }

    /// The revision after `execution`, with `status` and the changed `stage`, and the outbox status of that stage.
    fn one_later(execution: &ModelLaneRoutingExecutionState, status: ModelLaneRoutingExecutionStatus,
        stage: ModelLaneRoutingStageState) -> (RoutingCommit, &'static str) {
        use ModelLaneRoutingStageStateKind as State;
        let outbox = match stage.state {
            State::Scheduled => "pending",
            State::Claimed | State::InFlight | State::AwaitingAuthority => "claimed",
            State::Succeeded | State::Failed | State::Joined => "acked",
            State::Cancelled => "cancelled",
            State::Compensated => "compensated",
        };
        let mut next = execution.clone();
        next.revision += 1;
        next.status = status;
        next.stages.insert(stage.stage_id.clone(), stage.clone());
        let events = required_events(&next, &stage, "one-later", outbox);
        ((next, stage, events), outbox)
    }

    /// The login writes the records itself, without an acknowledgement and without a worker. The decision stage enters
    /// the record at its first claim, as in the product. Red when such a write stores the decision, ends its execution,
    /// or changes who decides and by which authority. What the product writes before and after it stays allowed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_decision_and_its_execution_change_only_as_the_product_changes_them() {
        use ModelLaneRoutingExecutionStatus as Status;
        use ModelLaneRoutingStageStateKind as State;
        for (label, policy, candidate, decision) in [
            ("stage-forged-operator", ModelLaneRoutingPolicy::OperatorLane, "operator-candidate", "operator-decision"),
            ("stage-forged-validator", ModelLaneRoutingPolicy::ValidatorLane, "validation-candidate", "validator-verdict"),
        ] {
            let launch = StageLaunch::create(label, policy, End::AtOnce).await;
            launch.store_stage(candidate, 1, 1, (State::Scheduled, "initial", "pending", None)).await;
            let mut head = launch.seeded.snapshot().await.expect("the stored execution");
            for state in [State::Claimed, State::InFlight, State::Succeeded] {
                let stage = in_state(&head.stages[candidate], state);
                head = launch.store_next(label, &head, Status::Running, stage).await;
            }
            launch.assert_write_refused("the execution succeeds before its decision",
                one_later(&head, Status::Succeeded, head.stages[candidate].clone())).await;

            let planned = launch.plan.selection.inner.routing_launch_plan.iter().find(|stage| stage.stage_id == decision)
                .expect("the planned decision");
            let claimed = ModelLaneRoutingStageState {
                stage_id: decision.into(),
                dispatch_target: planned.dispatch_target,
                expected_lane_id: planned.lane_id.clone().expect("the lane of the decision"),
                expected_model_id: String::new(),
                expected_provider: None,
                authority_ref: if policy == ModelLaneRoutingPolicy::OperatorLane { head.authority.operator_authority_ref.clone() }
                    else { head.authority.validator_authority_ref.clone() },
                ..in_state(&head.stages[candidate], State::Claimed)
            };
            head = launch.store_next("the first claim", &head, Status::Running, claimed.clone()).await;
            let waiting = ModelLaneRoutingStageState {
                lane_id: Some(claimed.expected_lane_id.clone()),
                authority_request_message_ref: Some("message-request".into()),
                ..in_state(&claimed, State::AwaitingAuthority)
            };
            head = launch.store_next("the wait", &head, Status::AwaitingAuthority, waiting.clone()).await;

            for (name, status, forged) in [
                ("the decision succeeds", Status::Succeeded, in_state(&waiting, State::Succeeded)),
                ("another target", Status::AwaitingAuthority, ModelLaneRoutingStageState {
                    dispatch_target: ModelLaneRoutingDispatchTarget::LocalModel, ..waiting.clone() }),
                ("another authority", Status::AwaitingAuthority, ModelLaneRoutingStageState {
                    authority_ref: Some("operator://another".into()), ..waiting.clone() }),
                ("another lane", Status::AwaitingAuthority, ModelLaneRoutingStageState {
                    expected_lane_id: launch.plan.lane_id.clone(), ..waiting.clone() }),
            ] {
                launch.assert_write_refused(name, one_later(&head, status, forged)).await;
            }
            let mut unnamed = head.clone();
            unnamed.stages.insert(decision.into(), in_state(&waiting, State::Succeeded));
            launch.assert_write_refused("a write that names the candidate",
                one_later(&unnamed, Status::Succeeded, head.stages[candidate].clone())).await;
            // The product statement compares the hash of these fields first, so this one goes to the permission alone.
            let mut other = head.clone();
            other.authority.operator_authority_ref = Some("operator://another".into());
            let (mut commit, outbox) = one_later(&other, Status::AwaitingAuthority, waiting.clone());
            commit.2 = required_events(&commit.0, &commit.1, "other-authority", outbox);
            assert_eq!(launch.seeded.write(genuine(commit, outbox), &[ModelLaneRoutingTestStep::Receipts,
                ModelLaneRoutingTestStep::Execution]).await.expect("a valid transition"), [3, 0], "{label}: another authority");

            head = launch.store_next("a new lease", &head, Status::AwaitingAuthority, in_state(&waiting, State::AwaitingAuthority)).await;
            head = launch.seeded.commit(head.revision, "compensated", taken_back(&head, decision)).await
                .expect("the recovery takes the attempt back");
            let second = ModelLaneRoutingStageState { attempt: 2, ..in_state(&head.stages[decision], State::Scheduled) };
            head = launch.store_next("the second attempt", &head, Status::AwaitingAuthority, second.clone()).await;
            head = launch.store_next("its claim", &head, Status::AwaitingAuthority, in_state(&second, State::Claimed)).await;
            launch.store_next("the cancellation", &head, Status::Cancelled, in_state(&second, State::Cancelled)).await;
            launch.finish().await;
        }
    }
}
