//! MT-004 PromotionGate authority over one embedded SurrealDB namespace/database.

mod surreal_test_store_support;
#[path = "routing_execution_surreal_tests.rs"]
mod routing_execution;
#[path = "model_runtime_registry_api_tests.rs"]
mod model_runtime_registry_api;
#[path = "model_registry_persistence_tests.rs"]
mod model_registry_persistence;
#[path = "workspace_settings_surreal_tests.rs"]
mod workspace_settings;
#[cfg(windows)]
#[allow(dead_code)] // The proofs of the native app use the rest of it.
#[path = "../src/storage/owned_vault_test_support.rs"]
mod owned_vault;

use handshake_core::storage::surreal::{
    RowFilter, ScalarValue, SurrealStorage, SurrealTestInspector,
};
use handshake_core::swarm_orchestration::model_lane::{
    LaunchAuthority, ModelLaneAuthority, ModelLaneAuthorityTestCorruption, ModelLaneKind,
    ModelLaneLocusBinding, ModelLaneMessageKind, ModelLanePromotionDenialReason,
    ModelLanePromotionOutcome, ModelLanePromotionState, ModelLaneProviderKind,
    ModelLaneRecoveryState, ModelLaneRoutingMetadata, ModelLaneRoutingPolicy, ModelLaneStatus,
    ModelLaneStore, ModelLaneTarget, NewModelLane, NewModelLaneContextBundleArtifactBinding,
    NewModelLaneMessage, NewModelLanePromotionDecision, NewModelLaneRun, RuntimeBinding,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceScope, WorkspaceScopeRef,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use surreal_test_store_support::IsolatedSurrealTestStore;
use surrealdb::types::SurrealValue;

use std::{collections::BTreeMap, sync::Arc};
use handshake_core::{AccountBootstrapState, capabilities::CapabilityRegistry};
use handshake_core::storage::{Database, surreal::SurrealDatabase};
use handshake_core::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction};
use handshake_core::test_harness::{ac9_role_authority::Ac9RoleAuthorityFixture,
    crdt_workspace::{AuthenticatedModelLaneFixture, AuthenticatedModelLaneIdentity,
        AuthenticatedModelLaneTestOperation, SurrealAdmissibleCrdtPosture}};
use handshake_core::swarm_orchestration::model_lane::{
    FinalPromotionAuthoritySelectors, ModelLaneError, ModelLaneResult, ModelLanePromotionDecisionRecord,
    ModelLaneContextBundleArtifactBindingRecord, ModelLaneMessageRecord, ModelLaneNavigationProjection,
    ModelLaneRecord, ModelLaneReplay, ModelLaneRunRecord,
};
use tokio::sync::Mutex;
use futures::FutureExt;
use uuid::Uuid;

type PromotionAuthorities = Arc<Mutex<BTreeMap<String, HeldPromotionAuthority>>>;
type PromotionDecisionFuture<'a> = futures::future::LocalBoxFuture<'a, ModelLaneResult<ModelLanePromotionDecisionRecord>>;

struct HeldPromotionAuthority {
    operations: BTreeMap<String, Uuid>,
    selectors: FinalPromotionAuthoritySelectors,
    runtime: Option<Ac9RoleAuthorityFixture>,
}

struct AuthenticatedPromotionStore {
    store: ModelLaneStore,
    bootstrap: AccountBootstrapState,
    authorization: AuthorizationRequest,
    authorities: PromotionAuthorities,
}

impl AuthenticatedPromotionStore {
    async fn operation(&self, action: ResourceAction) -> ModelLaneResult<AuthenticatedModelLaneTestOperation> {
        let mut request = self.authorization.clone();
        request.action = action;
        request.capability_id = if action == ResourceAction::Read { "fs.read" } else { "fs.write" }.into();
        AuthenticatedModelLaneTestOperation::authorize(self.bootstrap.surreal.clone(), request,
            self.store.access().exact_read_scope().expect("complete configured test scope").clone()).await
    }

    async fn record_promotion_decision(&self, mut input: NewModelLanePromotionDecision)
        -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        let mut authorities = self.authorities.lock().await;
        let held = authorities.get_mut(&input.run_id).expect("genuine roles acquired before input mutation");
        if self.store.access().exact_read_scope() != Some(&held.selectors.operator.expectation.receipt_scope) {
            return Err(handshake_core::swarm_orchestration::model_lane::ModelLaneError::AuthorityDenied(
                "configured promotion store differs from the retained genuine owner scope".into()));
        }
        let operation_id = *held.operations.entry(input.decision_id.clone()).or_insert_with(Uuid::now_v7);
        input.operator_authority_ref = Some(held.selectors.operator.evidence_ref.as_str().into());
        input.validator_authority_ref = Some(held.selectors.validator.evidence_ref.as_str().into());
        match held.runtime.as_ref() {
            Some(runtime) => {
                let operation = self.operation(ResourceAction::Create).await?;
                let decision: PromotionDecisionFuture<'_> = Box::pin(runtime.record_promotion_decision(
                    &self.bootstrap, self.authorization.clone(), operation_id, input));
                operation.run_with_configured_registry(self.bootstrap.capability_registry.clone(), decision).await
            }
            None => {
                let retry: PromotionDecisionFuture<'_> = Box::pin(self.store.retry_committed_promotion_decision(
                    &self.bootstrap, self.authorization.clone(), operation_id, held.selectors.clone(), input));
                retry.await
            }
        }
    }
    async fn record_message(&self, mut input: NewModelLaneMessage) -> ModelLaneResult<ModelLaneMessageRecord> {
        if input.authority == ModelLaneAuthority::Promoted {
            let authorities = self.authorities.lock().await;
            let held = authorities.get(&input.run_id).expect("original canonical promotion roles");
            input.operator_decision_ref = Some(held.selectors.operator.evidence_ref.as_str().into());
            input.validator_verdict_ref = Some(held.selectors.validator.evidence_ref.as_str().into());
        }
        self.operation(ResourceAction::Create).await?.run(self.store.record_message(input)).await
    }

    async fn replay_promotion_decisions(&self, run: &str) -> ModelLaneResult<Vec<ModelLanePromotionDecisionRecord>> {
        self.operation(ResourceAction::Read).await?.run_with_configured_registry(
            self.bootstrap.capability_registry.clone(), self.store.replay_promotion_decisions(run)).await
    }
    async fn replay_run(&self, run: &str) -> ModelLaneResult<ModelLaneReplay> {
        self.operation(ResourceAction::Read).await?.run(self.store.replay_run(run)).await
    }
    /// Table permissions hide a broken row from a signed-in reader. The store owner sees it, so here
    /// the EventLedger link check itself must refuse it.
    async fn replay_run_as_store_owner(&self, run: &str) -> ModelLaneResult<ModelLaneReplay> {
        self.store.replay_run(run).await
    }
    /// Navigation admits only its own capability: under `fs.read` it refuses every run, tampered or not.
    async fn navigate(&self, navigation: impl std::future::Future<Output = ModelLaneResult<ModelLaneNavigationProjection>>)
        -> ModelLaneResult<ModelLaneNavigationProjection> {
        self.run_as(ResourceAction::Read, "model_lane.navigation.read", navigation).await
    }
    async fn run_as<T>(&self, action: ResourceAction, capability: &str,
        operation: impl std::future::Future<Output = ModelLaneResult<T>>) -> ModelLaneResult<T> {
        let mut request = self.authorization.clone();
        request.action = action;
        request.capability_id = capability.into();
        AuthenticatedModelLaneTestOperation::authorize_with_configured_registry(self.bootstrap.surreal.clone(), request,
            self.store.access().exact_read_scope().expect("complete configured test scope").clone(),
            self.bootstrap.capability_registry.clone()).await?
            .run_with_configured_registry(self.bootstrap.capability_registry.clone(), operation).await
    }
    /// The decisions of a run that the table permission returns to a signed-in `source_read`.
    async fn decisions_readable_as_source(&self, run: &str) -> ModelLaneResult<Vec<String>> {
        self.operation(ResourceAction::Read).await?.run_source_read_with_configured_registry(
            self.bootstrap.capability_registry.clone(), self.select_decisions(run)).await
    }
    /// The same rows under the purpose that records a message.
    async fn decisions_readable_for_a_new_message(&self, run: &str) -> ModelLaneResult<Vec<String>> {
        self.operation(ResourceAction::Create).await?.run_with_configured_registry(
            self.bootstrap.capability_registry.clone(),
            handshake_core::storage::surreal::test_with_guarded_message_operation(self.select_decisions(run))).await
    }
    async fn select_decisions(&self, run: &str) -> ModelLaneResult<Vec<String>> {
        let bindings = DecisionRunBinding { run_id: run.into() };
        Ok(self.bootstrap.surreal.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<String, _>(
                "SELECT VALUE aggregate_id FROM model_lane_authority
                 WHERE record_kind = 'promotion_decision' AND run_id = $run_id;", bindings).await
        })).await?)
    }
    async fn navigation_by_run(&self, run: &str) -> ModelLaneResult<ModelLaneNavigationProjection> {
        self.navigate(self.store.navigation_by_run(run)).await
    }
    async fn navigation_by_lane(&self, lane: &str) -> ModelLaneResult<ModelLaneNavigationProjection> {
        self.navigate(self.store.navigation_by_lane(lane)).await
    }
    async fn navigation_by_message(&self, message: &str) -> ModelLaneResult<ModelLaneNavigationProjection> {
        self.navigate(self.store.navigation_by_message(message)).await
    }
    /// Runs as the store owner: a signed-in user may not change a stored row or its receipt.
    async fn test_corrupt_scoped_authority(&self, kind: &str, id: &str,
        corruption: ModelLaneAuthorityTestCorruption) -> ModelLaneResult<()> {
        self.store.test_corrupt_scoped_authority(kind, id, corruption).await
    }
    /// The role runtimes drain inside a current Create operation. If that is refused, `Harness::cleanup`
    /// still shuts them down.
    async fn drain_roles(&self) -> ModelLaneResult<()> {
        if !self.authorities.lock().await.values().any(|held| held.runtime.is_some()) {
            return Ok(());
        }
        self.operation(ResourceAction::Create).await?.run_with_configured_registry(
            self.bootstrap.capability_registry.clone(), async {
                Harness::shutdown_roles(&self.authorities).await;
                Ok(())
            }).await
    }
}

#[derive(surrealdb::types::SurrealValue)]
struct DecisionRunBinding { run_id: String }

struct OpenHandle<T>(Option<T>);
impl<T> std::ops::Deref for OpenHandle<T> {
    type Target = T;
    fn deref(&self) -> &T { self.0.as_ref().expect("owned open handle outside close/reopen") }
}

struct PromotionFixtureFailure {
    primary: Option<Box<dyn std::any::Any + Send>>,
    cleanup: Option<Box<dyn std::any::Any + Send>>,
}

struct Harness {
    fixture: authenticated_promotion_fixture::PublicPromotionFixture,
    storage: OpenHandle<SurrealStorage>,
    scope: ResourceScope,
    store: OpenHandle<AuthenticatedPromotionStore>,
    authorities: PromotionAuthorities,
}

impl Harness {
    async fn create(_label: &str) -> Self {
        Self::from_fixture(authenticated_promotion_fixture::PublicPromotionFixture::create().await)
            .await
    }

    /// The owner and the workspace also hold `diagnostics.read`.
    async fn create_with_diagnostics() -> Self {
        let mut fixture = authenticated_promotion_fixture::PublicPromotionFixture::create().await;
        fixture.diagnostics_read = true;
        Self::from_fixture(fixture).await
    }

    async fn from_fixture(
        mut fixture: authenticated_promotion_fixture::PublicPromotionFixture,
    ) -> Self {
        let authenticated = std::panic::AssertUnwindSafe(fixture.authenticate_workspace()).catch_unwind().await;
        if let Err(primary) = authenticated {
            let cleanup = std::panic::AssertUnwindSafe(fixture.cleanup()).catch_unwind().await.err();
            std::panic::resume_unwind(Box::new(PromotionFixtureFailure { primary: Some(primary), cleanup }));
        }
        let storage = fixture.isolated.storage().clone();
        let scope = fixture.scope.as_ref().expect("publicly created workspace/session").clone();
        let authorities = Arc::new(Mutex::new(BTreeMap::new()));
        let store = AuthenticatedPromotionStore { store: fixture.scoped_store(),
            bootstrap: fixture.bootstrap.as_ref().expect("original bootstrap").clone(),
            authorization: fixture.authorization(), authorities: authorities.clone() };
        Self { fixture, storage: OpenHandle(Some(storage)), scope, store: OpenHandle(Some(store)), authorities }
    }

    async fn iteration(&self, label: &str) -> AuthenticatedPromotionStore {
        let scope = self.fixture.additional_workspace(label).await;
        let mut store = self.store_for(scope.clone());
        store.authorization.external_resource_id = scope.workspace.as_ref().unwrap().as_str().into();
        store
    }

    /// A second user of the owner's account, signed in with an `fs.read` grant on the owner's workspace.
    async fn other_reader(&self, name: &str) -> AuthenticatedPromotionStore {
        use handshake_core::storage::surreal::resource_authority::ResourceGrantSpec;
        let owner = self.store.store.access().exact_read_scope().expect("complete owner scope");
        let inspector = self.storage.test_inspector();
        let mut keys = Vec::new();
        for (table, field, id) in [("local_accounts", "account_key", owner.owner_account_id.to_string()),
            ("access_spaces", "space_key", owner.access_space_id.to_string())] {
            let table = inspector.table_selector(table).await.expect("identity table");
            let rows = inspector.project(&table, &[table.field(field).expect("identity key field")],
                RowFilter::IdEquals(id)).await.expect("read the owner's identity key");
            assert_eq!(rows.len(), 1);
            keys.push(rows[0].values[field].as_str().expect("identity key").to_owned());
        }
        let mut authorization = self.fixture.authorization();
        let reader = self.storage.provision_principal(&keys[0], name, "human_account", name, "Operator",
            &["fs.read".to_owned()], &keys[1], authorization.channel_binding_hash.as_deref(),
            std::time::Duration::from_secs(3600)).await.expect("sign in the second user");
        let workspace = self.storage.register_workspace_resource(&reader.identity, &authorization.external_resource_id)
            .await.expect("find the owner's workspace resource");
        self.storage.grant_resource(&reader.identity.account_id, &reader.identity.access_space_id, ResourceGrantSpec {
            principal_id: reader.identity.principal_id.clone(), resource_id: workspace.resource_id,
            actions: vec![ResourceAction::Read], capability_ids: vec!["fs.read".into()],
            expires_at: Some(reader.session.expires_at), delegation_chain: vec![],
        }).await.expect("grant the second user a workspace read");
        let id = |value: &str| Uuid::parse_str(value).expect("canonical identity");
        let mut scope = self.scope.clone();
        scope.actor_principal_id = ActorPrincipalId::from_uuid(id(&reader.identity.principal_id));
        scope.authenticated_session = Some(AuthenticatedSessionRef::from_uuid(id(&reader.session.session_id)));
        authenticated_promotion_fixture::PublicPromotionFixture::register_active_scope(&self.storage, &scope).await;
        authorization.session_token = reader.session.token;
        AuthenticatedPromotionStore { authorization, ..self.store_for(scope) }
    }

    /// The owner's own user in a second session. It relies on the grant the owner already holds.
    async fn second_owner_session(&self) -> AuthenticatedPromotionStore {
        let owner = self.store.store.access().exact_read_scope().expect("complete owner scope");
        let mut authorization = self.fixture.authorization();
        let session = self.storage.issue_authenticated_session(&owner.owner_account_id.to_string(),
            &owner.actor_principal_id.to_string(), &owner.access_space_id.to_string(),
            authorization.channel_binding_hash.as_deref(), std::time::Duration::from_secs(3600)).await
            .expect("issue a second session");
        let mut scope = self.scope.clone();
        scope.authenticated_session = Some(AuthenticatedSessionRef::from_uuid(
            Uuid::parse_str(&session.session_id).expect("canonical session")));
        authenticated_promotion_fixture::PublicPromotionFixture::register_active_scope(&self.storage, &scope).await;
        authorization.session_token = session.token;
        AuthenticatedPromotionStore { authorization, ..self.store_for(scope) }
    }

    fn store_for(&self, scope: ResourceScope) -> AuthenticatedPromotionStore {
        AuthenticatedPromotionStore {
            store: ModelLaneStore::new_scoped_with_lifecycle(self.storage.clone(), scope,
                self.storage.resource_access_lifecycle()),
            bootstrap: self.fixture.bootstrap.as_ref().expect("original bootstrap").clone(),
            authorization: self.fixture.authorization(), authorities: self.authorities.clone(),
        }
    }

    async fn shutdown_roles(authorities: &PromotionAuthorities) {
        let mut held = authorities.lock().await;
        let mut failures = Vec::new();
        for entry in held.values_mut() {
            if let Some(runtime) = entry.runtime.take() {
                if let Err(error) = runtime.shutdown().await { failures.push(error.to_string()); }
            }
        }
        assert!(failures.is_empty(), "genuine role runtimes must drain: {failures:?}");
    }

    async fn reopen(&mut self) {
        let capability_registry = self.fixture.bootstrap.as_ref().expect("actual original bootstrap")
            .capability_registry.clone();
        Self::shutdown_roles(&self.authorities).await;
        drop(self.store.0.take());
        drop(self.storage.0.take());
        drop(self.fixture.bootstrap.take());
        let identity = (self.fixture.isolated.store_path().to_owned(),
            self.fixture.isolated.namespace().to_owned(), self.fixture.isolated.database().to_owned());
        self.fixture.isolated.reopen().await.expect("reopen same scope after all original handles drain");
        assert_eq!(identity, (self.fixture.isolated.store_path().to_owned(),
            self.fixture.isolated.namespace().to_owned(), self.fixture.isolated.database().to_owned()));
        let storage = self.fixture.isolated.storage().clone();
        let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(storage.clone()));
        self.fixture.bootstrap = Some(AccountBootstrapState::new(database, storage.clone(),
            capability_registry));
        authenticated_promotion_fixture::PublicPromotionFixture::register_active_scope(&storage, &self.scope).await;
        self.store.0 = Some(AuthenticatedPromotionStore {
            store: ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), self.scope.clone(),
                storage.resource_access_lifecycle()),
            bootstrap: self.fixture.bootstrap.as_ref().unwrap().clone(),
            authorization: self.fixture.authorization(), authorities: self.authorities.clone(),
    });
        self.storage.0 = Some(storage);
    }

    async fn cleanup(&mut self) {
        let roles = std::panic::AssertUnwindSafe(Self::shutdown_roles(&self.authorities))
            .catch_unwind()
            .await;
        drop(self.store.0.take());
        drop(self.storage.0.take());
        finish_cleanup(roles, self.fixture.cleanup()).await;
    }
}

async fn finish_cleanup(
    first: std::thread::Result<()>,
    cleanup: impl std::future::Future<Output = ()>,
) {
    let Err(primary) = first else {
        return cleanup.await;
    };
    match std::panic::AssertUnwindSafe(cleanup).catch_unwind().await {
        Ok(()) => std::panic::resume_unwind(primary),
        Err(cleanup) => std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: Some(primary),
            cleanup: Some(cleanup),
        })),
    }
}

struct Seeded {
    proposal_version: i64,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_lane_promotion_appends_eventledger_and_replays_decision() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("promotion-positive").await;
    let result = std::panic::AssertUnwindSafe(async {
        // The probe scope lets seed_authority produce the roles inside its Create operation.
        let seeded = AC9_DESIGNATION_PROBE
            .scope((), seed_authority(&harness.store, "promotion-positive", true)).await;
        let decision = sample_decision(
            "promotion-positive",
            "decision-approved",
            "idem-approved",
            seeded.proposal_version,
        );
        let stored = harness
            .store
            .record_promotion_decision(decision.clone())
            .await
            .expect("record canonical PromotionGate decision");
        assert_eq!(stored.outcome, ModelLanePromotionOutcome::Approved);
        assert_eq!(stored.final_state, ModelLanePromotionState::Executed);
        assert_eq!(
            stored.state_history,
            vec![
                ModelLanePromotionState::Advisory,
                ModelLanePromotionState::PromotionRequested,
                ModelLanePromotionState::PendingPolicy,
                ModelLanePromotionState::PendingApproval,
                ModelLanePromotionState::Approved,
                ModelLanePromotionState::Executing,
                ModelLanePromotionState::Executed,
            ]
        );
        assert!(stored.event_ledger_seq > 0);
        assert_eq!(
            harness
                .store
                .record_promotion_decision(decision)
                .await
                .expect("identical decision retry"),
            stored
        );
        assert_eq!(
            harness
                .store
                .replay_promotion_decisions("run-mt004-promotion-positive")
                .await
                .expect("replay decisions"),
            vec![stored.clone()]
        );

        harness.store.drain_roles().await.expect("role runtimes drain under Create before the reopen");
        harness.reopen().await;
        assert_eq!(harness.store.replay_promotion_decisions("run-mt004-promotion-positive").await
            .expect("decision survives restart with original authenticated session"), vec![stored]);
    }).catch_unwind().await;
    let roles = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(finish_cleanup(roles, harness.cleanup())).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_lane_promotion_rejects_stale_base_schema_mismatch_and_direct_mutation() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;
    use surreal_test_store_support::{canonical_artifacts_root_for_proof, TEST_STORE_ROOT_ENV};

    let assigned = canonical_artifacts_root_for_proof()
        .expect("verified promotion artifact root")
        .join("WP-KERNEL-012")
        .join("MT-172");
    let owner = std::path::PathBuf::from(
        std::env::var_os(TEST_STORE_ROOT_ENV).expect("configured AC9 test store required"),
    );
    assert!(owner.starts_with(&assigned));
    assert!(!owner
        .components()
        .any(|part| part == std::path::Component::ParentDir));
    let canonical = dunce::canonicalize(&owner).expect("canonical AC9 test store required");
    let native = owner
        .to_str()
        .expect("UTF-8 AC9 test store required")
        .replace('/', std::path::MAIN_SEPARATOR_STR);
    assert!(canonical.as_os_str() == std::ffi::OsStr::new(&native));
    assert!(canonical != assigned && canonical.starts_with(&assigned));
    let fixture = authenticated_promotion_fixture::PublicPromotionFixture::create_in(&owner).await;
    let mut harness = Harness::from_fixture(fixture).await;
    let result = std::panic::AssertUnwindSafe(async {
        let seeded = AC9_DESIGNATION_PROBE
            .scope(
                (),
                seed_authority(&harness.store, "promotion-denials", true),
            )
            .await;

        let mut stale = sample_decision(
            "promotion-denials",
            "decision-stale",
            "idem-stale",
            seeded.proposal_version,
        );
        stale.base_snapshot_ref = "snapshot://stale".into();
        let stale = harness
            .store
            .record_promotion_decision(stale)
            .await
            .expect("stale base is a durable denial");
        assert_eq!(stale.outcome, ModelLanePromotionOutcome::Denied);
        assert_eq!(
            stale.denial_reason,
            Some(ModelLanePromotionDenialReason::InputRefMismatch)
        );

        let mut schema = sample_decision(
            "promotion-denials",
            "decision-schema",
            "idem-schema",
            seeded.proposal_version,
        );
        schema.schema_id = "hsk.model_lane_message@999".into();
        let schema = harness
            .store
            .record_promotion_decision(schema)
            .await
            .expect("schema mismatch is a durable denial");
        assert_eq!(
            schema.denial_reason,
            Some(ModelLanePromotionDenialReason::SchemaMismatch)
        );

        let mut direct = sample_decision(
            "promotion-denials",
            "decision-direct",
            "idem-direct",
            seeded.proposal_version,
        );
        direct.direct_authority_mutation_attempt_ref = Some("mutation://forbidden".into());
        let direct = harness
            .store
            .record_promotion_decision(direct)
            .await
            .expect("direct mutation is a durable denial");
        assert_eq!(
            direct.denial_reason,
            Some(ModelLanePromotionDenialReason::DirectAuthorityMutation)
        );
        assert_eq!(
            harness
                .store
                .replay_promotion_decisions("run-mt004-promotion-denials")
                .await
                .expect("replay durable denials")
                .len(),
            3
        );
    }).catch_unwind().await;
    let mut cleanup: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
    let has_runtime = harness
        .authorities
        .lock()
        .await
        .values()
        .any(|entry| entry.runtime.is_some());
    if has_runtime {
        let mut entered = false;
        let drain = std::panic::AssertUnwindSafe(async {
            let create = harness.store.operation(ResourceAction::Create).await?;
            create
                .run_with_configured_registry(
                    harness.store.bootstrap.capability_registry.clone(),
                    async {
                        entered = true;
                        Harness::shutdown_roles(&harness.authorities).await;
                        Ok(())
                    },
                )
                .await
        })
        .catch_unwind()
        .await;
        match drain {
            Ok(Ok(())) => {}
            Ok(Err(error)) => cleanup.push(Box::new(error)),
            Err(panic) => cleanup.push(panic),
        }
        // Authorization can fail before shutdown_roles takes the retained runtime.
        if !entered {
            if let Err(panic) =
                std::panic::AssertUnwindSafe(Harness::shutdown_roles(&harness.authorities))
                    .catch_unwind()
                    .await
            {
                cleanup.push(panic);
            }
        }
    }
    if let Err(panic) = std::panic::AssertUnwindSafe(harness.cleanup())
        .catch_unwind()
        .await
    {
        cleanup.push(panic);
    }
    if result.is_err() || !cleanup.is_empty() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(),
            cleanup: if cleanup.is_empty() {
                None
            } else {
                Some(Box::new(cleanup))
            },
        }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_lane_promotion_reordered_inputs_keep_same_decision_hash() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("promotion-order").await;
    let result = std::panic::AssertUnwindSafe(async {
        // The probe scope lets seed_authority produce the roles inside its Create operation.
        let seeded = AC9_DESIGNATION_PROBE
            .scope((), seed_authority(&harness.store, "promotion-order", true)).await;
        let first = harness
            .store
            .record_promotion_decision(sample_decision(
                "promotion-order",
                "decision-order-a",
                "idem-order-a",
                seeded.proposal_version,
            ))
            .await
            .expect("first canonical decision");
        let mut reordered = sample_decision(
            "promotion-order",
            "decision-order-b",
            "idem-order-b",
            seeded.proposal_version,
        );
        reordered.input_refs.reverse();
        let second = harness
            .store
            .record_promotion_decision(reordered)
            .await
            .expect("reordered canonical decision");
        assert_eq!(first.canonical_input_refs, second.canonical_input_refs);
        assert_eq!(first.canonical_hash_basis, second.canonical_hash_basis);
        assert_eq!(
            first.canonical_decision_hash,
            second.canonical_decision_hash
        );
    }).catch_unwind().await;
    let roles = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(finish_cleanup(roles, harness.cleanup())).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_lane_promotion_preserves_exact_scope_and_denies_foreign_or_mixed_sources() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("promotion-scope").await;
    let result = std::panic::AssertUnwindSafe(async {
        // The probe scope lets seed_authority produce the roles inside its Create operation.
        let seeded = AC9_DESIGNATION_PROBE
            .scope((), seed_authority(&harness.store, "promotion-scope", true))
            .await;
        let owner = harness
            .store
            .record_promotion_decision(sample_decision(
                "promotion-scope",
                "decision-owner",
                "idem-owner",
                seeded.proposal_version,
            ))
            .await
            .expect("owner decision");
        assert_eq!(owner.outcome, ModelLanePromotionOutcome::Approved);

        let inspector = harness.storage.test_inspector();
        let authority_rows = table_count(&inspector, "model_lane_authority").await;
        let promotion_events = promotion_event_count(&inspector).await;
        for (index, foreign_scope) in one_field_mismatches(&harness.scope).into_iter().enumerate() {
            let foreign_metadata = [foreign_scope.owner_account_id.to_string(),
                foreign_scope.actor_principal_id.to_string(),
                foreign_scope.authenticated_session.unwrap().to_string(),
                foreign_scope.access_space.unwrap().to_string(),
                foreign_scope.workspace.as_ref().unwrap().as_str().to_owned()];
            let foreign = harness.store_for(foreign_scope);
            let denial = foreign.record_promotion_decision(sample_decision(
                "promotion-scope", &format!("decision-foreign-{index}"),
                &format!("idem-foreign-{index}"), seeded.proposal_version,
            )).await.expect_err("forged configured tuple must fail before promotion publication");
            assert!(matches!(&denial, handshake_core::swarm_orchestration::model_lane::ModelLaneError::AuthorityDenied(_)));
            let rendered = denial.to_string();
            assert!(foreign_metadata.iter().all(|value| !rendered.contains(value)),
                "denial must not disclose forged or actual identity metadata");
            assert_eq!(table_count(&inspector, "model_lane_authority").await, authority_rows,
                "forged configured tuple must not publish protected promotion authority");
            assert_eq!(promotion_event_count(&inspector).await, promotion_events,
                "forged configured tuple must not append promotion events; auth audit remains permitted");
            assert_eq!(harness.store.replay_promotion_decisions("run-mt004-promotion-scope").await.unwrap(),
                vec![owner.clone()], "owner decision stays unchanged after every rejected selector");
        }
        drop(inspector);
        assert_eq!(
            harness
                .store
                .replay_promotion_decisions("run-mt004-promotion-scope")
                .await
                .expect("owner decision unchanged"),
            vec![owner]
        );
    }).catch_unwind().await;
    // The role runtimes drain inside Create too. If that operation is refused, harness.cleanup()
    // still shuts them down.
    let roles = std::panic::AssertUnwindSafe(async {
        let create = harness.store.operation(ResourceAction::Create).await?;
        create
            .run_with_configured_registry(
                harness.store.bootstrap.capability_registry.clone(),
                async {
                    Harness::shutdown_roles(&harness.authorities).await;
                    Ok(())
                },
            )
            .await
    })
    .catch_unwind()
    .await
    .and_then(|drained: ModelLaneResult<()>| {
        drained.map_err(|error| Box::new(error) as Box<dyn std::any::Any + Send>)
    });
    let cleanup = std::panic::AssertUnwindSafe(finish_cleanup(roles, harness.cleanup()))
        .catch_unwind()
        .await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

/// Two runs of one scope, each with its own genuine roles. The first decision of run A is refused with the
/// role evidence of run B and with evidence that does not exist. A refusal stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_promotion_refuses_foreign_and_unknown_role_evidence_without_new_rows() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    /// Records with the roles that `role_run` holds and leaves the authority refs of `input` as they are.
    async fn record_with_roles_of(store: &AuthenticatedPromotionStore, role_run: &str,
        input: NewModelLanePromotionDecision) -> ModelLaneResult<ModelLanePromotionDecisionRecord> {
        let authorities = store.authorities.lock().await;
        let runtime = authorities[role_run].runtime.as_ref().expect("live original role runtime");
        let operation = store.operation(ResourceAction::Create).await?;
        let decision: PromotionDecisionFuture<'_> = Box::pin(runtime.record_promotion_decision(
            &store.bootstrap, store.authorization.clone(), Uuid::now_v7(), input));
        operation.run_with_configured_registry(store.bootstrap.capability_registry.clone(), decision).await
    }

    let (run_a, run_b) = ("run-mt004-role-evidence-a", "run-mt004-role-evidence-b");
    let mut harness = Harness::create("role-evidence").await;
    let result = std::panic::AssertUnwindSafe(Box::pin(async {
        let store = &*harness.store;
        let seeded = AC9_DESIGNATION_PROBE
            .scope((), Box::pin(seed_authority(store, "role-evidence-a", true))).await;
        AC9_DESIGNATION_PROBE.scope((), Box::pin(seed_authority(store, "role-evidence-b", true))).await;
        let (refs_a, refs_b) = {
            let held = store.authorities.lock().await;
            let refs = |run: &str| {
                let selectors = &held[run].selectors;
                (selectors.operator.evidence_ref.as_str().to_owned(),
                    selectors.validator.evidence_ref.as_str().to_owned())
            };
            (refs(run_a), refs(run_b))
        };
        assert_ne!(refs_a.0, refs_b.0, "each run has its own Operator evidence");
        assert_ne!(refs_a.1, refs_b.1, "each run has its own Validator evidence");

        let inspector = harness.storage.test_inspector();
        let before = stored_rows(&inspector).await;
        for rows in ["messages", "message_events"] {
            assert!(!before[rows].as_array().expect("complete canonical rows").is_empty(), "{rows} are compared");
        }
        for family in ["model_lane_authority/promotion_decision", "kernel_event_ledger/promotion_decision"] {
            assert_eq!(before["settlement"][family], json!([]), "no decision exists yet");
        }
        let before_a = store.replay_run(run_a).await.expect("run A before the refusals");
        let before_b = store.replay_run(run_b).await.expect("run B before the refusals");

        let with_refs = |operator: &str, validator: &str| {
            let mut input = sample_decision("role-evidence-a", "decision-role-evidence", "idem-role-evidence",
                seeded.proposal_version);
            input.operator_authority_ref = Some(operator.into());
            input.validator_authority_ref = Some(validator.into());
            input
        };
        let unknown = format!("eventledger://role-authority/{}", Uuid::now_v7());
        let foreign_roles = "final promotion does not bind both canonical role expectations";
        // Raised inside the transaction, after it has written the consumption of the role evidence.
        let foreign_reference = "approved final promotion differs from its canonical role bindings";
        for (label, role_run, operator, validator, expected) in [
            ("the roles of run B", run_b, &refs_b.0, &refs_b.1, foreign_roles),
            ("the evidence refs of run B", run_a, &refs_b.0, &refs_b.1, foreign_reference),
            ("an unknown Operator evidence ref", run_a, &unknown, &refs_a.1, foreign_reference),
            ("an unknown Validator evidence ref", run_a, &refs_a.0, &unknown, foreign_reference),
        ] {
            let refused = record_with_roles_of(store, role_run, with_refs(operator, validator)).await;
            assert!(matches!(&refused, Err(ModelLaneError::AuthorityDenied(reason)) if reason == expected),
                "{label}: {refused:?}");
            assert_eq!(stored_rows(&inspector).await, before, "{label} must leave no row");
            assert_eq!(store.replay_run(run_a).await.expect("run A after a refusal"), before_a, "{label}");
            assert_eq!(store.replay_run(run_b).await.expect("run B after a refusal"), before_b, "{label}");
        }

        let approved = record_with_roles_of(store, run_a, with_refs(&refs_a.0, &refs_a.1)).await
            .expect("the same decision with its own role evidence");
        assert_eq!(approved.outcome, ModelLanePromotionOutcome::Approved);
        let after = stored_rows(&inspector).await;
        for family in ["model_lane_authority/promotion_decision", "kernel_event_ledger/promotion_decision",
            "model_lane_authority/role_evidence_consumption", "kernel_event_ledger/role_evidence_consumption"] {
            let count = |rows: &serde_json::Value| rows["settlement"][family].as_array().expect("row set").len();
            assert_eq!(count(&after), count(&before) + 1, "only the approved decision adds a {family} row");
        }
        assert_eq!(store.replay_promotion_decisions(run_a).await.expect("decisions of run A"), vec![approved]);
        assert_eq!(store.replay_run(run_b).await.expect("run B after the approval"), before_b);
    })).catch_unwind().await;
    let roles = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(finish_cleanup(roles, harness.cleanup())).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promotion_same_scope_cross_run_input_is_a_durable_typed_denial() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("same-scope-mixed-run").await;
    let result = std::panic::AssertUnwindSafe(async {
        let seeded = AC9_DESIGNATION_PROBE
            .scope((), seed_authority(&harness.store, "mixed-run-a", true)).await;
        let operation = harness.store.operation(ResourceAction::Create).await.unwrap();
        operation.run(async {
            Ok(seed_advisory_inputs(&harness.store.store, "mixed-run-b", true).await)
        }).await.expect("canonical B messages under the same genuine authenticated tuple");
        drop(operation);
        let before_b = harness.store.replay_run("run-mt004-mixed-run-b").await.unwrap();
        let mut candidate = sample_decision("mixed-run-a", "decision-mixed-run", "idem-mixed-run", seeded.proposal_version);
        let selected = "model-lane-message://message-mt004-mixed-run-b-proposal".to_owned();
        candidate.input_refs = vec![selected.clone(), "model-lane-message://message-mt004-mixed-run-a-critique".into()];
        candidate.selected_input_refs = vec![selected];
        let denied = harness.store.record_promotion_decision(candidate.clone()).await
            .expect("genuine A roles consume a mixed-run command and persist its typed denial");
        assert_eq!(denied.outcome, ModelLanePromotionOutcome::Denied);
        assert_eq!(denied.denial_reason, Some(ModelLanePromotionDenialReason::InputRefMismatch));
        assert!(denied.event_ledger_seq > 0);
        assert!(!denied.event_ledger_event_id.is_empty());
        let settled = promotion_settlement_sets(&harness.storage.test_inspector()).await;
        for key in ["model_lane_authority/promotion_decision", "model_lane_authority/role_evidence_consumption",
            "kernel_event_ledger/promotion_decision", "kernel_event_ledger/role_evidence_consumption"] {
            assert!(!settled[key].as_array().expect("complete canonical family set").is_empty(),
                "positive settled families make retry nonmutation controls nonvacuous");
        }
        let original_operation = {
            let held = harness.authorities.lock().await;
            held["run-mt004-mixed-run-a"].operations["decision-mixed-run"]
        };
        let original_selectors = {
            let held = harness.authorities.lock().await;
            held["run-mt004-mixed-run-a"].selectors.clone()
        };
        assert!(settled["model_lane_authority/role_evidence_consumption"].as_array().unwrap().iter().any(|row| {
            let body: serde_json::Value = serde_json::from_str(row["values"]["record_json"].as_str()
                .expect("actual canonical consumption JSON string")).expect("parse actual consumption body");
            body["schema_id"] == "handshake.role-promotion-consumption@1"
                && body["operation_id"] == original_operation.to_string()
                && body["decision_id"] == "decision-mixed-run"
        }), "positive canonical sets include the actual original CURRENT consumption, not only issuance lineage");
        let unchanged_retry_input = candidate.clone();
        let original_registry = harness.store.bootstrap.capability_registry.clone();
        assert_eq!(harness.store.record_promotion_decision(candidate.clone()).await.unwrap(), denied,
            "identical retry retains original operation and canonical denial");
        assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, settled,
            "same live-owner committed retry cannot create another decision, consumption or ledger row");
        assert_eq!(harness.store.replay_promotion_decisions("run-mt004-mixed-run-a").await.unwrap(), vec![denied.clone()],
            "canonical replay validates the decision and EventLedger link");
        assert_eq!(harness.store.replay_run("run-mt004-mixed-run-b").await.unwrap(), before_b,
            "cross-run denial must not mutate B's canonical data");
        harness.store.drain_roles().await.expect("role runtimes drain under Create before the reopen");
        harness.reopen().await;
        assert!(Arc::ptr_eq(&original_registry, &harness.store.bootstrap.capability_registry),
            "canonical reopen retains the exact actual configured registry Arc");
        assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, settled,
            "actual handle drain and canonical reopen retain the complete settlement sets");
        {
            let held = harness.authorities.lock().await;
            assert!(held["run-mt004-mixed-run-a"].runtime.is_none(), "original actual role owner was shut down before reopen");
            assert_eq!(held["run-mt004-mixed-run-a"].operations["decision-mixed-run"], original_operation);
            let retained = &held["run-mt004-mixed-run-a"].selectors;
            for (role, actual, original) in [
                ("Operator", &retained.operator, &original_selectors.operator),
                ("Validator", &retained.validator, &original_selectors.validator),
            ] {
                assert_eq!(actual.evidence_ref, original.evidence_ref, "{role} evidence ref changed on reopen");
                assert_eq!(actual.expectation, original.expectation, "{role} resolution expectation changed on reopen");
                assert_eq!(actual.designation_ref, original.designation_ref, "{role} designation ref changed on reopen");
                assert_eq!(actual.producer, original.producer, "{role} producer registration changed on reopen");
            }
        }
        assert_eq!(harness.store.replay_promotion_decisions("run-mt004-mixed-run-a").await.unwrap(), vec![denied.clone()]);
        assert_eq!(harness.store.record_promotion_decision(candidate).await.unwrap(), denied,
            "same original role selectors and operation survive canonical reopen");
        assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, settled,
            "retired-owner retry returns the unchanged settled result without new decisions, consumptions or receipts");

        assert_eq!(harness.store.replay_run("run-mt004-mixed-run-b").await.unwrap(), before_b);
        let mut exact_retry_input = unchanged_retry_input;
        exact_retry_input.operator_authority_ref = Some(original_selectors.operator.evidence_ref.as_str().into());
        exact_retry_input.validator_authority_ref = Some(original_selectors.validator.evidence_ref.as_str().into());
        let mut changed_input = exact_retry_input.clone();
        changed_input.diagnostic_payload = json!({"changed_committed_retry_input": true});
        let changed = harness.store.store.retry_committed_promotion_decision(&harness.store.bootstrap,
            harness.store.authorization.clone(), original_operation, original_selectors.clone(), changed_input).await;
        assert!(matches!(changed, Err(handshake_core::swarm_orchestration::model_lane::ModelLaneError::IdempotencyConflict(_))),
            "same committed operation cannot accept a changed complete input");
        assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, settled);
        assert!(harness.store.store.retry_committed_promotion_decision(&harness.store.bootstrap,
            harness.store.authorization.clone(), Uuid::now_v7(), original_selectors.clone(), exact_retry_input.clone()).await.is_err(),
            "an uncommitted operation cannot borrow another operation's settlement or fall back to first consumption");
        assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, settled);
        let mut different_selectors = original_selectors.clone();
        different_selectors.operator.expectation.expected.aggregate_version += 1;
        assert!(harness.store.store.retry_committed_promotion_decision(&harness.store.bootstrap,
            harness.store.authorization.clone(), original_operation, different_selectors, exact_retry_input.clone()).await.is_err(),
            "committed retry must preserve the full original selector expectations");
        assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, settled);
        let mut missing = harness.store.authorization.clone();
        missing.session_token.clear();
        let mut invalid = harness.store.authorization.clone();
        invalid.session_token = "0".repeat(64);
        let mut wrong_channel = harness.store.authorization.clone();
        wrong_channel.channel_binding_hash = Some("0".repeat(64));
        let mut read_only = harness.store.authorization.clone();
        read_only.action = ResourceAction::Read;
        read_only.capability_id = "fs.read".into();
        for authorization in [missing, invalid, wrong_channel, read_only] {
            assert!(harness.store.store.retry_committed_promotion_decision(&harness.store.bootstrap,
                authorization, original_operation, original_selectors.clone(), exact_retry_input.clone()).await.is_err(),
                "retired-owner retry must independently require current native Creator and channel authority");
            assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, settled);
        }
        for foreign_scope in one_field_mismatches(&harness.scope) {
            let foreign = harness.store_for(foreign_scope);
            assert!(foreign.store.retry_committed_promotion_decision(&foreign.bootstrap,
                foreign.authorization.clone(), original_operation, original_selectors.clone(), exact_retry_input.clone()).await.is_err(),
                "every configured scope field is checked at the genuine production retry boundary");
            assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, settled);
        }
        harness.store.test_corrupt_scoped_authority("promotion_decision", &denied.decision_id,
            ModelLaneAuthorityTestCorruption::ReceiptPayloadHash).await
            .expect("existing owned exact-scope corruption changes only the actual committed decision receipt hash");
        let corrupt = promotion_settlement_sets(&harness.storage.test_inspector()).await;
        assert_ne!(corrupt, settled, "the negative genuinely changes canonical settlement evidence");
        let corrupt_retry = harness.store.store.retry_committed_promotion_decision(&harness.store.bootstrap,
            harness.store.authorization.clone(), original_operation, original_selectors.clone(), exact_retry_input.clone()).await;
        assert!(matches!(corrupt_retry,
            Err(handshake_core::swarm_orchestration::model_lane::ModelLaneError::Surreal(
                handshake_core::storage::surreal::SurrealStorageError::InvalidModelLaneRecord { reason }))
                if matches!(reason, "original committed promotion consumption unavailable"
                    | "original committed promotion decision unavailable"
                    | "model-lane authority row lacks one exact-scope EventLedger envelope"
                    | "model-lane authority/EventLedger envelope mismatch")),
            "corrupt committed evidence must fail canonical envelope integrity, not a native authority gate");
        assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, corrupt);
        let mut actual_read = harness.store.authorization.clone();
        actual_read.action = ResourceAction::Read;
        actual_read.capability_id = "fs.read".into();
        let read_grant = harness.storage.authorize_protected_resource(actual_read.clone()).await
            .expect("actual current Read authority before native revocation");
        let creator_grant = harness.storage.authorize_protected_resource(harness.store.authorization.clone()).await
            .expect("actual current Creator authority before native revocation");
        assert_eq!(read_grant.grant_id, creator_grant.grant_id,
            "the existing first-owner fixture uses one shared Read/Create grant; this is not isolated Read attenuation");
        harness.storage.revoke_grant(&read_grant.grant_id).await.expect("revoke the actual shared native grant");
        assert!(harness.storage.authorize_protected_resource(actual_read).await.is_err());
        assert!(harness.storage.authorize_protected_resource(harness.store.authorization.clone()).await.is_err());
        let grant_retry = harness.store.store.retry_committed_promotion_decision(&harness.store.bootstrap,
            harness.store.authorization.clone(), original_operation, original_selectors.clone(), exact_retry_input.clone()).await;
        assert!(matches!(grant_retry,
            Err(handshake_core::swarm_orchestration::model_lane::ModelLaneError::AuthorityDenied(ref reason))
                if reason == "resource authority denied"),
            "revoked shared Read/Create grant must fail native resource authorization, not earlier receipt corruption");
        assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, corrupt);
        harness.fixture.revoke_owned_session_for_retry_denial().await;
        let session_retry = harness.store.store.retry_committed_promotion_decision(&harness.store.bootstrap,
            harness.store.authorization.clone(), original_operation, original_selectors, exact_retry_input).await;
        assert!(matches!(session_retry,
            Err(handshake_core::swarm_orchestration::model_lane::ModelLaneError::Surreal(
                handshake_core::storage::surreal::SurrealStorageError::Database(ref error)))
                if matches!(error.details(), surrealdb::types::ErrorDetails::NotFound(None))
                    && error.message() == "No record was returned"),
            "revoked native session must fail SIGNIN before grant lookup, not earlier grant denial or receipt corruption");
        assert_eq!(promotion_settlement_sets(&harness.storage.test_inspector()).await, corrupt);
    }).catch_unwind().await;
    // The runtimes are gone already unless the body failed before the reopen.
    let roles = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(finish_cleanup(roles, harness.cleanup())).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promotion_projection_and_event_receipt_tamper_fail_every_consumer_closed() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("promotion-tamper").await;
    let result = std::panic::AssertUnwindSafe(async {
        for (index, corruption) in [
            ModelLaneAuthorityTestCorruption::ProjectionEventSequence,
            ModelLaneAuthorityTestCorruption::ProjectionScope,
            ModelLaneAuthorityTestCorruption::ReceiptPayloadHash,
            ModelLaneAuthorityTestCorruption::ReceiptScope,
        ]
        .into_iter()
        .enumerate()
        {
            let label = format!("promotion-tamper-{index}");
            let store = harness.iteration(&label).await;
            let result = std::panic::AssertUnwindSafe(async {
                let seeded = AC9_DESIGNATION_PROBE.scope((), seed_authority(&store, &label, true)).await;
                let decision_id = format!("decision-tamper-{index}");
                let decision = sample_decision(
                    &label,
                    &decision_id,
                    &format!("idem-tamper-{index}"),
                    seeded.proposal_version,
                );
                let stored = store
                    .record_promotion_decision(decision.clone())
                    .await
                    .expect("seed canonical promotion decision");
                let run_id = format!("run-mt004-{label}");
                // Each consumer reads the untouched decision or its run, so a later denial is due to the corruption.
                assert_eq!(store.record_promotion_decision(decision.clone()).await.expect("identical retry"), stored);
                assert_eq!(store.replay_promotion_decisions(&run_id).await.expect("replay decision"), vec![stored.clone()]);
                let intact_run = store.replay_run(&run_id).await.expect("replay the untouched run");
                let intact_navigation = store.navigation_by_run(&run_id).await.expect("navigate the untouched run");
                store
                    .test_corrupt_scoped_authority("promotion_decision", &decision_id, corruption)
                    .await
                    .expect("apply enumerated exact-scope corruption");

                assert!(store.record_promotion_decision(decision).await.is_err());
                assert!(store
                    .record_message(sample_promoted_message(&label, &decision_id, index))
                    .await
                    .is_err());
                // Run replay reads no decision unless a promoted message names it. Navigation does query the
                // decisions of the run, but the table permission never returns one to it. Both therefore return
                // the same intact run as before, without the tampered decision.
                assert_eq!(store.replay_run(&run_id).await.expect("the run itself is intact"), intact_run);
                assert_eq!(store.navigation_by_run(&run_id).await.expect("the run itself is intact"), intact_navigation);
                // By id: a returned row carries its own, possibly tampered, event sequence.
                let replayed = store.replay_promotion_decisions(&run_id).await;
                assert!(!replayed.as_ref().is_ok_and(|records| records.iter().any(|record| record.inner.decision_id == decision_id)),
                    "{corruption:?}: replay returned the tampered decision");
                assert!(
                    matches!(&replayed, Err(ModelLaneError::IntegrityViolation(reason)) if reason.contains("recorded promotion decision")),
                    "{corruption:?}: replay left the tampered decision out without saying so"
                );
            }).catch_unwind().await;
            finish_cleanup(result, async {
                store.drain_roles().await.expect("role runtimes drain under Create");
            }).await;
        }
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(harness.cleanup()).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn navigation_rejects_tampered_run_lane_and_message_origins_before_redirect() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("origin-matrix").await;
    let result = std::panic::AssertUnwindSafe(async {
        for (index, (origin, refusal)) in [
            ("run", Some("HSK-403-RUN-ATTACHMENT")),
            ("lane", Some("HSK-403-LANE-TRANSITION")),
            ("message", None),
        ].into_iter().enumerate() {
            let label = format!("origin-{origin}-{index}");
            let store = harness.iteration(&label).await;
            let result = std::panic::AssertUnwindSafe(async {
                AC9_DESIGNATION_PROBE.scope((), seed_authority(&store, &label, true)).await;
                let run_id = format!("run-mt004-{label}");
                let lane_id = format!("lane-mt004-{label}");
                let message_id = format!("message-mt004-{label}-proposal");
                let aggregate_id = match origin {
                    "run" => run_id.as_str(),
                    "lane" => lane_id.as_str(),
                    "message" => message_id.as_str(),
                    _ => unreachable!(),
                };
                let navigate = || async {
                    match origin {
                        "run" => store.navigation_by_run(&run_id).await,
                        "lane" => store.navigation_by_lane(&lane_id).await,
                        "message" => store.navigation_by_message(&message_id).await,
                        _ => unreachable!(),
                    }
                };
                navigate().await.expect("an untouched origin redirects");

                let inspector = harness.storage.test_inspector();
                let before = canonical_rows(&inspector, "model_lane_authority", "aggregate_id", aggregate_id).await;
                assert!(before.as_array().is_some_and(|rows| !rows.is_empty()), "{origin} origin is stored");
                let projection = store
                    .test_corrupt_scoped_authority(
                        origin,
                        aggregate_id,
                        ModelLaneAuthorityTestCorruption::ProjectionScope,
                    )
                    .await;
                match refusal {
                    // The table EVENT refuses to change a stored run or lane outside its own transition, even for
                    // the store owner. No navigation of a corrupted run or lane row can therefore be tested; its
                    // receipt can still leave the scope.
                    Some(code) => {
                        let refused = projection.expect_err("a stored run or lane row must not change");
                        assert!(refused.to_string().contains(code), "{origin}: {refused}");
                        assert_eq!(
                            canonical_rows(&inspector, "model_lane_authority", "aggregate_id", aggregate_id).await,
                            before,
                            "the refused {origin} corruption changes nothing"
                        );
                        store
                            .test_corrupt_scoped_authority(
                                origin,
                                aggregate_id,
                                ModelLaneAuthorityTestCorruption::ReceiptScope,
                            )
                            .await
                            .expect("retarget the typed origin receipt outside its projection scope");
                    }
                    None => projection.expect("retarget typed origin projection outside its receipt scope"),
                }

                let denied = navigate().await.expect_err("the origin must validate before run redirect");
                assert!(
                    matches!(denied, handshake_core::swarm_orchestration::model_lane::ModelLaneError::NotFound(_)),
                    "{origin} origin must validate before run redirect: {denied}"
                );
            }).catch_unwind().await;
            finish_cleanup(result, async {
                store.drain_roles().await.expect("role runtimes drain under Create");
            }).await;
        }
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(harness.cleanup()).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

/// Acceptance row 1 (all six coordinator routing policies reach a durable, EventLedger-backed
/// promotion decision) plus the two negative-proof classes the acceptance rows name that no other
/// case covers: mismatched expected aggregate version, and a duplicate idempotency key that
/// carries a different canonical decision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promotion_covers_every_routing_policy_and_denies_version_and_idempotency_conflicts() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("policy-matrix").await;
    let result = std::panic::AssertUnwindSafe(async {
        // The probe scope lets seed_authority produce the roles inside its Create operation.
        let seeded = AC9_DESIGNATION_PROBE
            .scope((), seed_authority(&harness.store, "policy-matrix", true)).await;

        let mut first_hash = None;
        for (index, policy) in ModelLaneRoutingPolicy::all().iter().copied().enumerate() {
            let mut decision = sample_decision(
                "policy-matrix",
                &format!("decision-policy-{index}"),
                &format!("idem-policy-{index}"),
                seeded.proposal_version,
            );
            decision.routing_policy = policy;
            // Each policy graph gates its stages on a different authority: the cloud stages need a
            // consent receipt, the validator lane needs a validator ref, the operator lane needs an
            // operator ref. Supply all three so the proof exercises the graph, not a missing field.
            decision.validator_authority_ref = Some("validator://mt004/policy-matrix".into());
            decision.diagnostic_payload = json!({
                "flight_recorder": "kernel_event_ledger",
                "operator_authority_ref": "operator://mt004/policy-matrix",
                "cloud_consent_receipt_ref": "consent://mt004/policy-matrix"
            });
            let stored = harness
                .store
                .record_promotion_decision(decision)
                .await
                .unwrap_or_else(|error| panic!("{policy:?} promotion decision: {error}"));
            assert_eq!(
                stored.outcome,
                ModelLanePromotionOutcome::Approved,
                "{policy:?} must reach an approved promotion"
            );
            assert_eq!(stored.inner.routing_policy, policy);
            assert_eq!(stored.final_state, ModelLanePromotionState::Executed);
            assert!(
                stored.event_ledger_seq > 0,
                "{policy:?} decision must be EventLedger-backed"
            );
            first_hash.get_or_insert(stored.canonical_decision_hash);
        }
        assert_eq!(
            harness
                .store
                .replay_promotion_decisions("run-mt004-policy-matrix")
                .await
                .expect("replay every policy decision")
                .len(),
            ModelLaneRoutingPolicy::all().len()
        );

        let version = harness
            .store
            .record_promotion_decision(sample_decision(
                "policy-matrix",
                "decision-version",
                "idem-version",
                seeded.proposal_version + 41,
            ))
            .await
            .expect("aggregate version mismatch is a durable denial");
        assert_eq!(version.outcome, ModelLanePromotionOutcome::Denied);
        assert_eq!(
            version.denial_reason,
            Some(ModelLanePromotionDenialReason::AggregateVersionMismatch)
        );

        // `idem-policy-0` already belongs to the LocalFirst decision recorded above. This reuse
        // carries a different canonical decision under a policy whose authority gate is satisfied,
        // so the conflict is proven on idempotency, not on input validation.
        let conflict = sample_decision(
            "policy-matrix",
            "decision-conflict",
            "idem-policy-0",
            seeded.proposal_version,
        );
        let inspector = harness.storage.test_inspector();
        let before = stored_rows(&inspector).await;
        let refused = harness.store.record_promotion_decision(conflict).await
            .expect_err("a reused idempotency key carrying a different canonical decision must conflict");
        assert_key_belongs_to(refused, "idem-policy-0", &first_hash.expect("the first policy is stored"));
        assert_eq!(stored_rows(&inspector).await, before, "the refused decision stores no row");
    }).catch_unwind().await;
    let roles = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(finish_cleanup(roles, harness.cleanup())).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

/// The forms that count as unreadable are in `routing_execution::stage_model_tests`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_promotion_stores_the_named_stage_models_and_refuses_an_incomplete_list() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("stage-models").await;
    let result = std::panic::AssertUnwindSafe(async {
        let seeded = AC9_DESIGNATION_PROBE
            .scope((), seed_authority(&harness.store, "stage-models", true)).await;
        let naming = |name: &str, models: serde_json::Value| {
            let mut decision = sample_decision("stage-models", &format!("decision-{name}"), &format!("idem-{name}"),
                seeded.proposal_version);
            decision.routing_policy = ModelLaneRoutingPolicy::LocalFirst;
            decision.diagnostic_payload["cloud_consent_receipt_ref"] = "consent://mt004/stage-models".into();
            decision.diagnostic_payload["routing_stage_models"] = models;
            decision
        };
        let local = json!({ "artifact_sha256": "a1".repeat(32) });
        let models = json!({ "local-attempt": &local,
            "cloud-escalation": { "official_cli_provider": "codex", "model": "model-a" } });
        let stored = harness.store.record_promotion_decision(naming("complete", models.clone())).await
            .expect("a decision that names both models");
        assert_eq!(stored.outcome, ModelLanePromotionOutcome::Approved);
        let replayed = harness.store.replay_promotion_decisions("run-mt004-stage-models").await.expect("replay the decision");
        assert_eq!(replayed, vec![stored.clone()]);
        assert_eq!(replayed[0].inner.diagnostic_payload["routing_stage_models"], models);

        let inspector = harness.storage.test_inspector();
        let events = promotion_event_count(&inspector).await;
        let refused = harness.store.record_promotion_decision(naming("incomplete", json!({ "local-attempt": &local }))).await
            .expect_err("a decision that leaves out the cloud stage");
        assert!(refused.to_string().contains("routing_stage_models has no readable entry for model stage cloud-escalation"),
            "{refused}");
        assert_eq!(promotion_event_count(&inspector).await, events);
        assert_eq!(harness.store.replay_promotion_decisions("run-mt004-stage-models").await.expect("replay again"),
            vec![stored]);
    }).catch_unwind().await;
    let roles = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(finish_cleanup(roles, harness.cleanup())).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

/// Ports the fenced `model_lane_promotion_pg_tests` advisory-input authority matrix
/// (`model_lane_promotion_durably_denies_tampered_advisory_eventledger_input` and the advisory
/// scope arm of `model_lane_exact_scope_authority_rejects_message_run_lane_and_navigation_tamper`)
/// onto the embedded substrate. The table permission or the exact-scope query hides an advisory input whose
/// durable projection or canonical EventLedger receipt has been tampered with, so the promotion does not find
/// it: every corruption stores exactly one denial for the input ref. Before the change the same input is approved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promotion_denies_tampered_advisory_input_on_projection_and_receipt_authority() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("advisory-tamper").await;
    let result = std::panic::AssertUnwindSafe(async {
        let inspector = harness.storage.test_inspector();
        for (index, corruption) in [
            ModelLaneAuthorityTestCorruption::ProjectionScope,
            ModelLaneAuthorityTestCorruption::IncompleteAttribution,
            ModelLaneAuthorityTestCorruption::ProjectionEventSequence,
            ModelLaneAuthorityTestCorruption::ReceiptPayloadHash,
            ModelLaneAuthorityTestCorruption::ReceiptScope,
        ]
        .into_iter()
        .enumerate()
        {
            let label = format!("advisory-tamper-{index}");
            let store = harness.iteration(&label).await;
            let result = std::panic::AssertUnwindSafe(Box::pin(async {
                let seeded = AC9_DESIGNATION_PROBE.scope((), seed_authority(&store, &label, true)).await;
                let proposal_id = format!("message-mt004-{label}-proposal");
                let run_id = format!("run-mt004-{label}");
                let holds_proposal = |replay: &ModelLaneReplay| {
                    replay.messages.iter().any(|message| message.message_id == proposal_id)
                };
                assert!(holds_proposal(&store.replay_run(&run_id).await.expect("signed-in replay")));
                assert!(holds_proposal(&store.replay_run_as_store_owner(&run_id).await.expect("owner replay")));
                let control = store
                    .record_promotion_decision(sample_decision(
                        &label,
                        &format!("decision-control-{index}"),
                        &format!("idem-control-{index}"),
                        seeded.proposal_version,
                    ))
                    .await
                    .expect("decide on the unchanged advisory input");
                assert_eq!(control.outcome, ModelLanePromotionOutcome::Approved);
                store
                    .test_corrupt_scoped_authority("message", &proposal_id, corruption)
                    .await
                    .expect("tamper the advisory input this decision will name");

                // A signed-in reader never receives the tampered message, because the table permission drops the
                // row. Its receipt or, when that is hidden too, its stored row still shows the gap, so replay refuses.
                let replay = store.replay_run(&run_id).await;
                assert!(
                    matches!(&replay, Err(ModelLaneError::IntegrityViolation(reason)) if reason.contains("recorded message")),
                    "{corruption:?}: replay left the tampered message out without saying so"
                );
                // A corruption that breaks the projection/receipt link leaves the row in scope, so the link
                // check MUST fail replay closed for a reader that sees the row.
                if !matches!(
                    corruption,
                    ModelLaneAuthorityTestCorruption::ProjectionScope
                        | ModelLaneAuthorityTestCorruption::IncompleteAttribution
                ) {
                    assert!(
                        store.replay_run_as_store_owner(&run_id).await.is_err(),
                        "{corruption:?}: run replay accepted a broken advisory receipt link"
                    );
                }

                let before = stored_rows(&inspector).await;
                let decision_id = format!("decision-advisory-{index}");
                let denied = store
                    .record_promotion_decision(sample_decision(
                        &label,
                        &decision_id,
                        &format!("idem-advisory-{index}"),
                        seeded.proposal_version,
                    ))
                    .await
                    .unwrap_or_else(|error| panic!("{corruption:?}: the denial must be stored: {error}"));
                assert_eq!(
                    (denied.outcome, denied.denial_reason),
                    (ModelLanePromotionOutcome::Denied, Some(ModelLanePromotionDenialReason::InputRefMismatch)),
                    "{corruption:?}"
                );
                let proposal_ref = format!("model-lane-message://{proposal_id}");
                assert!(
                    denied.input_refs.contains(&proposal_ref) && denied.selected_input_refs == [proposal_ref],
                    "{corruption:?}: the denial names the tampered input"
                );

                let after = stored_rows(&inspector).await;
                for rows in ["messages", "message_events"] {
                    assert_eq!(after[rows], before[rows], "{corruption:?}: a denial changes no {rows}");
                }
                for family in [
                    "model_lane_authority/promotion_decision",
                    "kernel_event_ledger/promotion_decision",
                    "model_lane_authority/role_evidence_consumption",
                    "kernel_event_ledger/role_evidence_consumption",
                ] {
                    let count = |rows: &serde_json::Value| rows["settlement"][family].as_array().expect("row set").len();
                    assert_eq!(count(&after), count(&before) + 1, "{corruption:?}: one denial adds one {family} row");
                }
                assert_eq!(
                    store.replay_promotion_decisions(&run_id).await.expect("the decisions stay readable"),
                    vec![control, denied.clone()],
                    "{corruption:?}"
                );

                // The receipt of the denial names the promotion operation and the role consumption it belongs to. Read as stored:
                // the reader of kernel events knows neither the event type nor the actor kind of model-lane rows.
                let operation_id = store.authorities.lock().await[&run_id].operations[&decision_id].to_string();
                let receipt = |kind: &str, id: &str| {
                    let rows = after["settlement"][format!("kernel_event_ledger/{kind}")].as_array().expect("row set")
                        .iter().filter(|row| row["values"]["aggregate_id"] == id).collect::<Vec<_>>();
                    assert_eq!(rows.len(), 1, "{corruption:?}: one {kind} receipt for {id}");
                    let values = &rows[0]["values"];
                    let body: serde_json::Value = serde_json::from_str(values["payload"]["event_payload_json"].as_str()
                        .expect("receipt body text")).expect("receipt body");
                    (values["event_id"].clone(), body)
                };
                let (decision_event, decision_body) = receipt("promotion_decision", &decision_id);
                let (consumption_event, consumption_body) = receipt("role_evidence_consumption", &operation_id);
                assert_eq!(decision_event, denied.event_ledger_event_id, "{corruption:?}");
                assert_eq!(decision_body["record"]["denial_reason"], "input_ref_mismatch", "{corruption:?}");
                assert_eq!(decision_body["promotion_consumption_operation_id"], operation_id, "{corruption:?}");
                assert_eq!(decision_body["promotion_consumption_event_id"], consumption_event, "{corruption:?}");
                assert_eq!(consumption_body["decision_id"], decision_id, "{corruption:?}");
            })).catch_unwind().await;
            finish_cleanup(result, async {
                store.drain_roles().await.expect("role runtimes drain under Create");
            }).await;
        }
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(harness.cleanup()).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

/// Ports the fenced pg
/// `model_lane_promotion_rejects_message_projection_and_scope_tamper_on_replay_and_retry`:
/// once a promoted message is durable, tampering its projection or canonical receipt must fail
/// both run replay and the idempotent message retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promoted_message_projection_and_receipt_tamper_deny_replay_and_retry() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut harness = Harness::create("promoted-tamper").await;
    let result = std::panic::AssertUnwindSafe(async {
        for (index, corruption) in [
            ModelLaneAuthorityTestCorruption::ProjectionEventSequence,
            ModelLaneAuthorityTestCorruption::ProjectionScope,
            ModelLaneAuthorityTestCorruption::ReceiptPayloadHash,
            ModelLaneAuthorityTestCorruption::ReceiptScope,
        ]
        .into_iter()
        .enumerate()
        {
            let label = format!("promoted-tamper-{index}");
            let store = harness.iteration(&label).await;
            let result = std::panic::AssertUnwindSafe(async {
                let seeded = AC9_DESIGNATION_PROBE.scope((), seed_authority(&store, &label, true)).await;
                let decision_id = format!("decision-promoted-{index}");
                store
                    .record_promotion_decision(sample_decision(
                        &label,
                        &decision_id,
                        &format!("idem-promoted-{index}"),
                        seeded.proposal_version,
                    ))
                    .await
                    .expect("seed canonical promotion decision");
                let promoted_input = sample_promoted_message(&label, &decision_id, index);
                let promoted = store
                    .record_message(promoted_input.clone())
                    .await
                    .expect("record promoted message before tamper");
                let run_id = format!("run-mt004-{label}");
                let holds_promoted = |replay: &ModelLaneReplay| {
                    replay.messages.iter().any(|message| message.message_id == promoted.message_id)
                };
                assert!(holds_promoted(&store.replay_run(&run_id).await.expect("signed-in replay")));
                assert!(holds_promoted(&store.replay_run_as_store_owner(&run_id).await.expect("owner replay")));
                store
                    .test_corrupt_scoped_authority("message", &promoted.message_id, corruption)
                    .await
                    .expect("tamper the durable promoted message");

                // Same split as the advisory matrix: a signed-in reader never receives the tampered message, and
                // the link check must fail replay closed for a reader that still sees the row.
                let replay = store.replay_run(&run_id).await;
                assert!(
                    matches!(&replay, Err(ModelLaneError::IntegrityViolation(reason)) if reason.contains("recorded message")),
                    "{corruption:?}: replay left the tampered promoted message out without saying so"
                );
                if corruption != ModelLaneAuthorityTestCorruption::ProjectionScope {
                    assert!(
                        store.replay_run_as_store_owner(&run_id).await.is_err(),
                        "{corruption:?}: run replay accepted a tampered promoted message"
                    );
                }
                // In every class the idempotent retry must refuse: it may neither silently re-create the
                // tampered promoted message nor return the corrupted row as a settled success.
                assert!(
                    store.record_message(promoted_input).await.is_err(),
                    "{corruption:?}: idempotent retry accepted a tampered promoted message"
                );
            }).catch_unwind().await;
            finish_cleanup(result, async {
                store.drain_roles().await.expect("role runtimes drain under Create");
            }).await;
        }
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(harness.cleanup()).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

/// One approved and one denied decision, equal but for the schema that denies the second one. The same promoted message is
/// refused with another artifact ref, hash or version, with a decision that does not exist and with the denied decision.
/// A refusal stores nothing, not even its idempotency key: the unchanged message is accepted afterwards.
///
/// It restores two checks that `model_lane_promotion_appends_eventledger_and_replays_decision` and
/// `model_lane_promotion_rejects_stale_base_schema_mismatch_and_direct_mutation` held at 98efa4d0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_promoted_message_needs_an_approved_decision_and_its_exact_artifact() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let label = "promoted-binding";
    let run_id = format!("run-mt004-{label}");
    let mut harness = Harness::create(label).await;
    let result = std::panic::AssertUnwindSafe(Box::pin(async {
        let store = &*harness.store;
        let seeded = AC9_DESIGNATION_PROBE.scope((), Box::pin(seed_authority(store, label, true))).await;
        let mut denied = sample_decision(label, "decision-denied", "idem-denied", seeded.proposal_version);
        denied.schema_id = "hsk.model_lane_message@999".into();
        let denied = store.record_promotion_decision(denied).await.expect("store the denial");
        assert_eq!((denied.outcome, denied.denial_reason),
            (ModelLanePromotionOutcome::Denied, Some(ModelLanePromotionDenialReason::SchemaMismatch)));
        let approved = store.record_promotion_decision(
            sample_decision(label, "decision-approved", "idem-approved", seeded.proposal_version))
            .await.expect("store the approval");
        assert_eq!(approved.outcome, ModelLanePromotionOutcome::Approved);

        let inspector = harness.storage.test_inspector();
        let before = stored_rows(&inspector).await;
        let count = |rows: &serde_json::Value| rows.as_array().expect("row set").len();
        assert_eq!(count(&before["settlement"]["model_lane_authority/promotion_decision"]), 2);
        for rows in ["messages", "message_events"] {
            assert_eq!(count(&before[rows]), 2, "the two advisory {rows} are compared");
        }

        let message = sample_promoted_message(label, "decision-approved", 0);
        let changed = |change: &dyn Fn(&mut NewModelLaneMessage)| {
            let mut message = message.clone();
            change(&mut message);
            message
        };
        let other_artifact = "Promoted ModelLaneMessage requires exact approved PromotionGate resolution and \
            artifact binding for promotion_decision_id decision-approved";
        // The table permission hides a denied decision from this write, so it gets the answer of an unknown one.
        let no_approval = "Promoted ModelLaneMessage requires approved PromotionGate resolution for promotion_decision_id";
        for (case, input, expected) in [
            ("another artifact ref", changed(&|message| message.promoted_artifact_ref =
                Some(format!("artifact://mt004/{label}/other"))), other_artifact.to_owned()),
            ("another artifact hash", changed(&|message| message.promoted_artifact_sha256 =
                Some(promoted_artifact_hash("another artifact"))), other_artifact.to_owned()),
            ("another artifact version", changed(&|message| message.promoted_artifact_version = Some("2".into())),
                other_artifact.to_owned()),
            ("an unknown decision", changed(&|message| message.promotion_decision_id = Some("decision-missing".into())),
                format!("{no_approval} decision-missing")),
            ("a denied decision", changed(&|message| message.promotion_decision_id = Some("decision-denied".into())),
                format!("{no_approval} decision-denied")),
        ] {
            let refused = store.record_message(input).await;
            assert!(matches!(&refused, Err(ModelLaneError::InvalidInput(reason)) if *reason == expected),
                "{case}: {refused:?}");
            assert_eq!(stored_rows(&inspector).await, before, "{case} must leave no row");
        }

        let promoted = store.record_message(message).await.expect("the unchanged message is accepted");
        assert_eq!((&promoted.authority, promoted.promotion_decision_id.as_deref()),
            (&ModelLaneAuthority::Promoted, Some("decision-approved")));
        let after = stored_rows(&inspector).await;
        for rows in ["messages", "message_events"] {
            assert_eq!(count(&after[rows]), 3, "only the accepted message adds to the {rows}");
        }
        assert_eq!(after["settlement"], before["settlement"], "no message changes a decision");
        assert!(store.replay_run(&run_id).await.expect("replay the run").messages.contains(&promoted));
    })).catch_unwind().await;
    let roles = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(finish_cleanup(roles, harness.cleanup())).catch_unwind().await;
    if result.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: cleanup.err(),
        }));
    }
}

/// Every read of a promoted message checks its decision again, so each reading operation must reach that decision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promoted_message_is_read_by_handoff_consume_recovery_and_diagnostics() {
    use handshake_core::swarm_orchestration::model_lane::{
        model_lane_context_bundle_id_for_handoff, ModelLaneDiagnosticTier, ModelLaneDiagnosticTierState,
        ModelLaneHandoffSelectionState, ModelLaneHandoffSourceKind, ModelLaneRecoveryStatus,
        NewModelLaneContextBundleHandoff, NewModelLaneDiagnosticTierStatus, NewModelLaneRecoveryCheckpoint,
    };
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let label = "promoted-readers";
    let run_id = format!("run-mt004-{label}");
    let lane_id = format!("lane-mt004-{label}");
    let work_packet_id = "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1";
    let mut harness = Harness::create_with_diagnostics().await;
    let result = std::panic::AssertUnwindSafe(Box::pin(async {
        let store = &*harness.store;
        let seeded = AC9_DESIGNATION_PROBE.scope((), Box::pin(seed_authority(store, label, true))).await;
        let create = store.operation(ResourceAction::Create).await.expect("current Create authority");
        for kind in ["proposal", "critique"] {
            create.run(Box::pin(store.store.record_context_bundle_artifact_binding(sample_message_binding(label, kind))))
                .await.expect("store the advisory payload");
        }
        store.record_promotion_decision(sample_decision(label, "decision-readers", "idem-readers", seeded.proposal_version))
            .await.expect("approve the promotion");
        let promoted = Box::pin(store.record_message(sample_promoted_message(label, "decision-readers", 0)))
            .await.expect("record the promoted message");

        let head = create.run(store.store.test_recovery_run_high_watermark(&run_id)).await.expect("read the run stream head");
        assert!(head >= promoted.event_ledger_seq, "the checkpoint covers the promoted message");
        create.run(Box::pin(store.store.record_recovery_checkpoint(NewModelLaneRecoveryCheckpoint {
            checkpoint_id: format!("checkpoint-mt004-{label}"),
            run_id: run_id.clone(),
            lane_id: Some(lane_id.clone()),
            session_id: format!("session-mt004-{label}"),
            model_session_id: format!("model-session-mt004-{label}"),
            lane_status: ModelLaneStatus::Ready,
            checkpoint_status: ModelLaneRecoveryStatus::Checkpointed,
            last_event_ledger_seq: head,
            last_message_id: Some(promoted.message_id.clone()),
            open_payload_refs: vec![promoted.payload_ref.clone()],
            lease_id: None,
            idempotency_scope: format!("recovery:{run_id}"),
            recovery_state: ModelLaneRecoveryState::Restartable,
            recovery_event_ref: None,
            event_ledger_stream_id: promoted.event_ledger_stream_id.clone(),
            work_packet_id: work_packet_id.into(),
            micro_task_id: "MT-004".into(),
            task_board_id: "task-board://wp-1".into(),
            owner_session: promoted.owner_session.clone(),
            idempotency_key: format!("checkpoint-mt004-{label}"),
            created_at_utc: "2026-09-02T00:03:00Z".into(),
            recovery_hint_ref: Some("usermanual://model-lane/recovery".into()),
            diagnostic_payload: json!({"flight_recorder": "kernel_event_ledger"}),
        }))).await.expect("record the checkpoint");

        let mut handoff = NewModelLaneContextBundleHandoff {
            handoff_id: format!("handoff-mt004-{label}"),
            context_bundle_id: "pending-derived-id".into(),
            run_id: run_id.clone(),
            trace_id: promoted.trace_id.clone(),
            handoff_span_id: format!("span-handoff-mt004-{label}"),
            parent_span_id: Some(promoted.message_span_id.clone()),
            linked_span_contexts: vec![promoted.trace_id.clone()],
            downstream_lane_id: lane_id.clone(),
            source_lane_id: lane_id.clone(),
            source_message_id: promoted.message_id.clone(),
            artifact_ref: promoted.payload_ref.clone(),
            artifact_sha256: promoted.payload_sha256.clone(),
            content_hash: promoted.payload_sha256.clone(),
            source_kind: ModelLaneHandoffSourceKind::PromotionRequest,
            authority_state: ModelLaneAuthority::Promoted,
            selection_state: ModelLaneHandoffSelectionState::Selected,
            reason_code: "mt004_promoted".into(),
            decision_ref: Some("decision://decision-readers".into()),
            reviewer_ref: Some(format!("reviewer://mt004/{label}")),
            replay_hint: "load the promoted artifact".into(),
            crdt_payload: None,
            loom_refs: Vec::new(),
            memory_pack_refs: Vec::new(),
            event_ledger_stream_id: promoted.event_ledger_stream_id.clone(),
            work_packet_id: work_packet_id.into(),
            micro_task_id: "MT-004".into(),
            task_board_id: "task-board://wp-1".into(),
            owner_session: promoted.owner_session.clone(),
            idempotency_key: format!("handoff-mt004-{label}"),
            replay_order_key: "0030-handoff".into(),
            created_at_utc: "2026-09-02T00:04:00Z".into(),
            diagnostic_payload: json!({"flight_recorder": "kernel_event_ledger"}),
        };
        handoff.context_bundle_id = model_lane_context_bundle_id_for_handoff(&handoff).expect("derive the bundle id");
        let bundle_id = handoff.context_bundle_id.clone();
        let handed_off = create.run(Box::pin(store.store.record_context_bundle_handoff(handoff)))
            .await.expect("hand off the promoted message");
        let consumed = store.run_as(ResourceAction::Read, "fs.read",
            Box::pin(store.store.replay_context_bundle_handoffs(&run_id, &bundle_id))).await.expect("consume the handoff");
        assert_eq!(consumed, vec![handed_off]);

        let recovered = store.run_as(ResourceAction::Update, "model_lane.recovery.execute",
            Box::pin(store.store.recover_run_after_restart(&run_id))).await.expect("recover the run");
        assert!(recovered.replay.messages.iter().any(|message| message.message_id == promoted.message_id));

        for tier in [ModelLaneDiagnosticTier::FlightRecorder, ModelLaneDiagnosticTier::InternalDiagnostics,
            ModelLaneDiagnosticTier::Palmistry] {
            let name = tier.as_str();
            create.run(Box::pin(store.store.record_diagnostic_tier_status(NewModelLaneDiagnosticTierStatus {
                diagnostic_status_id: format!("diagnostic-mt004-{label}-{name}"),
                behavior_id: "HBR-INT-009".into(),
                run_id: run_id.clone(),
                tier,
                state: ModelLaneDiagnosticTierState::Wired,
                reason: format!("{name} is wired"),
                evidence_ref: format!("eventledger://diagnostics/{run_id}/{name}"),
                follow_up_ref: None,
                event_ledger_stream_id: promoted.event_ledger_stream_id.clone(),
                work_packet_id: work_packet_id.into(),
                micro_task_id: "MT-004".into(),
                task_board_id: "task-board://wp-1".into(),
                owner_session: promoted.owner_session.clone(),
                idempotency_key: format!("diagnostic-mt004-{label}-{name}"),
                diagnostic_payload: json!({"tier": name}),
            }))).await.expect("record the diagnostic tier");
        }
        let diagnostics = store.run_as(ResourceAction::Read, "diagnostics.read",
            Box::pin(store.store.diagnostics_projection(&run_id))).await.expect("project the run diagnostics");
        assert!(diagnostics.messages.iter().any(|message| message.message_id == promoted.message_id));
    })).catch_unwind().await;
    let drained = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(harness.cleanup()).catch_unwind().await;
    if result.is_err() || drained.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: drained.err().or(cleanup.err()),
        }));
    }
}

/// The CRDT producers of the shared fixture, under the account, session and workspace of `store`.
async fn crdt_context(store: &AuthenticatedPromotionStore) -> AuthenticatedModelLaneFixture {
    let storage = &store.bootstrap.surreal;
    let exact = store.store.access().exact_read_scope().expect("complete configured scope").clone();
    let session_token = store.authorization.session_token.clone();
    let channel_binding_hash = store.authorization.channel_binding_hash.clone().expect("channel binding");
    let session = storage.authenticate_local_session(&session_token, &channel_binding_hash).await
        .expect("the signed-in session");
    AuthenticatedModelLaneFixture::attach(AuthenticatedModelLaneIdentity {
        scope: handshake_core::test_harness::crdt_workspace::diagnostics_owner::resource_scope(&exact),
        session_token,
        channel_binding_hash,
        account_id: exact.owner_account_id.to_string(),
        principal_id: exact.actor_principal_id.to_string(),
        access_space_id: exact.access_space_id.to_string(),
        session_id: exact.authenticated_session_id.to_string(),
        actor_kind: session.actor_kind,
        actor_id: session.actor_id,
        workspace_id: exact.workspace_id.as_str().to_owned(),
        exact,
    }, storage).await.expect("attach the CRDT producers")
}

/// Stores a proposal message whose CRDT binding names a real document, snapshot, update and lease.
async fn record_crdt_message(context: &AuthenticatedModelLaneFixture, label: &str)
    -> (SurrealAdmissibleCrdtPosture, ModelLaneMessageRecord) {
    let store = context.store();
    let document = context.create_document(label).await.expect("create the document");
    let create = context.workspace_create().await.expect("workspace Create");
    let update = context.document_update(&document).await.expect("document Update");
    let posture = handshake_core::test_harness::crdt_workspace::build_surreal_admissible_crdt_posture_authenticated(
        &store, &context.identity.workspace_id, label, "model://local/mt018", &document, &create, &update)
        .await.expect("store the CRDT sources");
    let message = create.run_with_configured_registry(context.capabilities.clone(),
        store.record_message(posture.message.clone())).await.expect("store the bound message");
    (posture, message)
}

/// The decision `id` that promotes `message` on the base and state vector of its own binding.
fn crdt_decision(label: &str, posture: &SurrealAdmissibleCrdtPosture, message: &ModelLaneMessageRecord, id: &str)
    -> NewModelLanePromotionDecision {
    let own_ref = format!("model-lane-message://{}", message.message_id);
    let mut input = sample_decision(label, id, &format!("idem-{id}"), message.event_stream_version);
    input.run_id = posture.run_id.clone();
    input.trace_id = posture.trace_id.clone();
    input.coordinator_session_id = message.coordinator_session_id.clone();
    input.event_ledger_stream_id = message.event_ledger_stream_id.clone();
    input.micro_task_id = Some("MT-018".into());
    input.owner_session = message.owner_session.clone();
    input.input_refs = vec![own_ref.clone()];
    input.selected_input_refs = vec![own_ref];
    input.rejected_input_refs = Vec::new();
    input.expected_event_ledger_aggregate_id = message.message_id.clone();
    input.base_snapshot_ref = posture.snapshot.snapshot_bytes_ref.clone();
    input.state_vector = posture.update.state_vector_after.clone();
    input
}

/// Stores the promoted artifact of the CRDT run and produces the two roles for its decisions.
async fn hold_crdt_roles(store: &AuthenticatedPromotionStore, label: &str, posture: &SurrealAdmissibleCrdtPosture,
    message: &ModelLaneMessageRecord) -> ModelLaneReplay {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let mut artifact = sample_artifact_binding(label);
    artifact.run_id = posture.run_id.clone();
    artifact.trace_id = posture.trace_id.clone();
    artifact.event_ledger_stream_id = message.event_ledger_stream_id.clone();
    artifact.micro_task_id = "MT-018".into();
    artifact.owner_session = message.owner_session.clone();
    let create = store.operation(ResourceAction::Create).await.expect("current Create authority");
    let artifact = create.run(store.store.record_context_bundle_artifact_binding(artifact))
        .await.expect("store the promoted artifact");
    let replay = store.replay_run(&posture.run_id).await.expect("read the run");
    AC9_DESIGNATION_PROBE.scope((), Box::pin(hold_roles(store, Some(create), label, &replay.run, &replay.lanes[0],
        &artifact, &crdt_decision(label, posture, message, "role-production-crdt")))).await;
    replay
}

/// A promotion reads the document sources of the message it names, up to the stored approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promotion_of_a_crdt_bound_message_is_approved_only_on_its_current_readable_base() {
    use handshake_core::storage::surreal::resource_authority::ResourceKind;

    let label = "crdt-promotion";
    let mut harness = Harness::create(label).await;
    let result = std::panic::AssertUnwindSafe(Box::pin(async {
        let store = &*harness.store;
        let context = crdt_context(store).await;
        let (posture, message) = Box::pin(record_crdt_message(&context, label)).await;
        let foreign_store = harness.iteration("crdt-promotion-foreign").await;
        let foreign_context = crdt_context(&foreign_store).await;
        let (_, foreign) = Box::pin(record_crdt_message(&foreign_context, "crdt-promotion-foreign")).await;

        let replay = Box::pin(hold_crdt_roles(store, label, &posture, &message)).await;
        let decision = |id: &str| crdt_decision(label, &posture, &message, id);

        let mut stale_base = decision("decision-stale-base");
        stale_base.base_snapshot_ref = "snapshot://stale".into();
        let mut stale_vector = decision("decision-stale-vector");
        stale_vector.state_vector = posture.update.state_vector_before.clone();
        assert_ne!(stale_vector.state_vector, posture.update.state_vector_after);
        // The same user owns this message and its document, but in another workspace.
        let mut foreign_document = decision("decision-foreign-document");
        foreign_document.input_refs.push(format!("model-lane-message://{}", foreign.message_id));
        let mut denials = Vec::new();
        for (input, reason) in [
            (stale_base, ModelLanePromotionDenialReason::StaleBase),
            (stale_vector, ModelLanePromotionDenialReason::StaleStateVector),
            (foreign_document, ModelLanePromotionDenialReason::InputRefMismatch),
        ] {
            let id = input.decision_id.clone();
            let denied = store.record_promotion_decision(input).await
                .unwrap_or_else(|error| panic!("{id} is a stored denial: {error}"));
            assert_eq!(denied.outcome, ModelLanePromotionOutcome::Denied, "{id}");
            assert_eq!(denied.denial_reason, Some(reason), "{id}");
            denials.push(denied);
        }

        let approved = store.record_promotion_decision(decision("decision-current")).await
            .expect("promote the message on its current base");
        assert_eq!(approved.denial_reason, None);
        assert_eq!(approved.outcome, ModelLanePromotionOutcome::Approved);
        assert_eq!(approved.final_state, ModelLanePromotionState::Executed);
        assert!(approved.event_ledger_seq > 0);
        let decisions = store.replay_promotion_decisions(&posture.run_id).await.expect("read the stored decisions");
        assert!(decisions.contains(&approved), "the approval is stored");
        for denied in &denials {
            assert!(decisions.contains(denied), "the denial {} is stored as it was returned", denied.decision_id);
        }

        // The lane that sent the message ends. Its message is still the same input.
        let lane = &replay.lanes[0];
        let end = store.operation(ResourceAction::Create).await.expect("current Create authority");
        let ended = end.run(store.store.record_lane_terminal_status(&lane.lane_id,
            handshake_core::swarm_orchestration::model_lane::ModelLaneStatus::Completed, "completed"))
            .await.expect("end the source lane");
        assert_ne!(ended.event_ledger_event_id, lane.event_ledger_event_id, "the ending has a receipt of its own");
        let after_end = store.record_promotion_decision(decision("decision-ended-lane")).await
            .expect("promote the message of the ended lane");
        assert_eq!(after_end.denial_reason, None);
        assert_eq!(after_end.outcome, ModelLanePromotionOutcome::Approved);

        // Same message, same base: without the right to read its document the message is no input.
        let mut read_document = store.authorization.clone();
        read_document.resource_kind = ResourceKind::RichDocument;
        read_document.external_resource_id = posture.document_id.clone();
        read_document.action = ResourceAction::Read;
        read_document.capability_id = "fs.read".into();
        let grant = harness.storage.authorize_protected_resource(read_document.clone()).await
            .expect("the document right of its creator");
        harness.storage.revoke_grant(&grant.grant_id).await.expect("withdraw the document right");
        assert!(harness.storage.authorize_protected_resource(read_document).await.is_err());
        let unreadable = store.record_promotion_decision(decision("decision-unreadable-document")).await
            .expect("the refusal is stored");
        assert_eq!(unreadable.denial_reason, Some(ModelLanePromotionDenialReason::InputRefMismatch));

        // A repeat of the approval from before the withdrawal is answered with that approval and decides nothing new.
        let inspector = harness.storage.test_inspector();
        let before = stored_rows(&inspector).await;
        let repeated = store.record_promotion_decision(decision("decision-current")).await
            .expect("the request was decided while the document right held");
        assert_eq!(repeated, approved);
        assert_eq!(stored_rows(&inspector).await, before, "the repeat stores no row");
    })).catch_unwind().await;
    let drained = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(harness.cleanup()).catch_unwind().await;
    if result.is_err() || drained.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: drained.err().or(cleanup.err()),
        }));
    }
}

/// The state vector after one more step of `actor_id` on the update that the message is bound to, and the actor's site.
fn next_crdt_step(context: &AuthenticatedModelLaneFixture, posture: &SurrealAdmissibleCrdtPosture, actor_id: &str)
    -> (handshake_core::kernel::crdt::actor_site::KnowledgeSiteIdV1, String) {
    use handshake_core::kernel::crdt::actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1};
    use handshake_core::kernel::crdt::state_vector::KnowledgeStateVectorV1;

    let actor = KnowledgeActorIdV1::parse(actor_id).expect("canonical CRDT actor");
    let site = derive_knowledge_site_id(&context.identity.workspace_id, &posture.crdt_document_id, &actor);
    let mut vector = KnowledgeStateVectorV1::parse(&posture.update.state_vector_after).expect("state vector");
    vector.increment(&site.site_id);
    let after = vector.encode();
    (site, after)
}

/// Stores one more update of the actor on the document, after the update that the message is bound to.
async fn append_later_update(context: &AuthenticatedModelLaneFixture, posture: &SurrealAdmissibleCrdtPosture, label: &str)
    -> handshake_core::swarm_orchestration::model_lane::ModelLaneCrdtUpdateRecord {
    use handshake_core::kernel::crdt::persistence::CRDT_UPDATE_RECORD_SCHEMA_ID;
    use handshake_core::swarm_orchestration::model_lane::{ModelLaneCrdtUpdateAppendOutcome, NewModelLaneCrdtUpdate};

    let (site, later_vector) = next_crdt_step(context, posture, &posture.actor_id);
    let on_document = context.document_update(&posture.document_id).await.expect("document Update");
    let later = on_document.run(context.store().append_crdt_update(NewModelLaneCrdtUpdate {
        schema_id: CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        update_id: format!("update-{label}-later"),
        update_seq: posture.update.update_seq + 1,
        update_bytes: posture.next_yjs_update_bytes("[later]").expect("the next Yjs update"),
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: posture.session_id.clone(),
        trace_id: posture.trace_id.clone(),
        state_vector_before: posture.update.state_vector_after.clone(),
        state_vector_after: later_vector,
        replay_order_key: format!("0003-{label}"),
        dependency_update_ids: vec![posture.update.update_id.clone()],
        site_id: site.site_id,
        kernel_task_run_id: posture.run_id.clone(),
        idempotency_key: format!("update-{label}-later"),
    })).await.expect("a later update of the document");
    match later {
        ModelLaneCrdtUpdateAppendOutcome::Stored(update) => update,
        other => panic!("another outcome than a new update: {other:?}"),
    }
}

/// Stores the denial of `input` and checks that it carries the state vector of the document head.
async fn deny_as_moved_on(store: &AuthenticatedPromotionStore, input: NewModelLanePromotionDecision, head_vector: &str)
    -> ModelLanePromotionDecisionRecord {
    let (id, base) = (input.decision_id.clone(), input.base_snapshot_ref.clone());
    let denied = store.record_promotion_decision(input).await
        .unwrap_or_else(|error| panic!("{id} is a stored denial: {error}"));
    assert_eq!(denied.outcome, ModelLanePromotionOutcome::Denied, "{id}");
    assert_eq!(denied.denial_reason, Some(ModelLanePromotionDenialReason::StaleStateVector), "{id}");
    assert_eq!(denied.inner.current_state_vector, head_vector, "{id} names the document head");
    assert_eq!(denied.inner.current_base_snapshot_ref, base, "{id}");
    denied
}

/// Ends a CRDT promotion test: the roles drain, the store closes, and the first failure is reported.
async fn finish_crdt_promotion(mut harness: Harness, result: std::thread::Result<()>) {
    let drained = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(harness.cleanup()).catch_unwind().await;
    if result.is_err() || drained.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: drained.err().or(cleanup.err()),
        }));
    }
}

/// A newer snapshot without a new update keeps a message promotable. A later update of the document does not, and
/// an answer from before that update stays the answer to its request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_document_update_makes_a_promotion_stale_and_a_repeat_keeps_the_first_answer() {
    use handshake_core::kernel::crdt::snapshot::CRDT_SNAPSHOT_RECORD_SCHEMA_ID;
    use handshake_core::swarm_orchestration::model_lane::NewModelLaneCrdtSnapshot;
    use yrs::updates::decoder::Decode;
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Update};

    let label = "crdt-moved";
    let harness = Harness::create(label).await;
    let result = std::panic::AssertUnwindSafe(Box::pin(async {
        let store = &*harness.store;
        let context = crdt_context(store).await;
        let (posture, message) = Box::pin(record_crdt_message(&context, label)).await;
        Box::pin(hold_crdt_roles(store, label, &posture, &message)).await;
        let decision = |id: &str| crdt_decision(label, &posture, &message, id);
        let on_document = context.document_update(&posture.document_id).await.expect("document Update");
        let (site, later_vector) = next_crdt_step(&context, &posture, &posture.actor_id);

        // The base text of the posture and its one change, as a snapshot of the same head.
        let state = Doc::with_client_id(u64::from(site.yjs_client_id));
        let text = state.get_or_insert_text("mt018-shared-document");
        text.insert(&mut state.transact_mut(), 0, &format!("[{label}-base]"));
        let change = Update::decode_v1(&posture.yjs_update_bytes).expect("stored Yjs update");
        state.transact_mut().apply_update(change).expect("apply the stored Yjs update");
        let snapshot_bytes = state.transact().encode_state_as_update_v1(&StateVector::default());
        on_document.run(context.store().append_crdt_snapshot(NewModelLaneCrdtSnapshot {
            schema_id: CRDT_SNAPSHOT_RECORD_SCHEMA_ID.into(),
            snapshot_id: format!("snapshot-{label}-head"),
            document_id: posture.document_id.clone(),
            crdt_document_id: posture.crdt_document_id.clone(),
            covered_update_seq: posture.update.update_seq,
            state_vector: posture.update.state_vector_after.clone(),
            snapshot_bytes,
            actor_id: posture.actor_id.clone(),
            actor_kind: posture.actor_kind.clone(),
            promotion_evidence_update_ids: vec![posture.update.update_id.clone()],
            session_id: posture.session_id.clone(),
            kernel_task_run_id: posture.run_id.clone(),
            idempotency_key: format!("snapshot-{label}-head"),
        })).await.expect("snapshot of the unchanged head");
        let approved = store.record_promotion_decision(decision("decision-before")).await
            .expect("promote the message on the document head");
        assert_eq!(approved.denial_reason, None);
        assert_eq!(approved.outcome, ModelLanePromotionOutcome::Approved);
        assert_eq!(approved.inner.current_state_vector, posture.update.state_vector_after);

        let later = append_later_update(&context, &posture, label).await;
        assert_eq!(later.state_vector_after, later_vector);

        let denied = deny_as_moved_on(store, decision("decision-after"), &later_vector).await;
        // The request knows the new state vector. Its message is still bound to the older update.
        let mut informed = decision("decision-informed");
        informed.state_vector = later_vector.clone();
        let informed = deny_as_moved_on(store, informed, &later_vector).await;

        let inspector = harness.storage.test_inspector();
        let before = stored_rows(&inspector).await;
        for first in [&approved, &denied] {
            let repeated = store.record_promotion_decision(decision(&first.decision_id)).await
                .unwrap_or_else(|error| panic!("repeat of {}: {error}", first.decision_id));
            assert_eq!(&repeated, first, "a repeat returns the first stored answer");
        }
        // Another request under the key of the approval is no repeat of it.
        let mut other = decision("decision-other");
        other.idempotency_key = approved.inner.idempotency_key.clone();
        other.state_vector = later_vector.clone();
        let refused = store.record_promotion_decision(other).await.expect_err("the key belongs to another request");
        assert_key_belongs_to(refused, &approved.inner.idempotency_key, &approved.canonical_decision_hash);
        assert_eq!(stored_rows(&inspector).await, before, "neither a repeat nor the refused request stores a row");

        let decisions = store.replay_promotion_decisions(&posture.run_id).await.expect("read the stored decisions");
        assert_eq!(decisions.len(), 3);
        for stored in [&approved, &denied, &informed] {
            assert!(decisions.contains(stored), "{} is stored as it was returned", stored.decision_id);
        }
    })).catch_unwind().await;
    finish_crdt_promotion(harness, result).await;
}

/// Two messages of one decision must be bound to the same state of their document. That the edit proposal behind
/// them is promoted in between changes nothing: it is the same change of the document.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_decision_takes_two_crdt_messages_only_on_one_state_of_their_document() {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneCrdtProposalDecision;

    let label = "crdt-two";
    let harness = Harness::create(label).await;
    let result = std::panic::AssertUnwindSafe(Box::pin(async {
        let store = &*harness.store;
        let context = crdt_context(store).await;
        let (posture, message) = Box::pin(record_crdt_message(&context, label)).await;
        let named = |id: &str| {
            let mut input = posture.message.clone();
            input.message_id = id.into();
            input.message_span_id = format!("span-{id}");
            input.idempotency_key = format!("idem-{id}");
            input.replay_order_key = format!("0004-{id}");
            input.promotion_gate_ref = Some(format!("promotion-gate://model-lane-message/{id}"));
            input
        };
        let create = context.workspace_create().await.expect("workspace Create");
        let twin = create.run_with_configured_registry(context.capabilities.clone(),
            context.store().record_message(named("message-crdt-twin"))).await.expect("a second message on the same update");
        assert!(twin.crdt_authority_binding.is_some());
        Box::pin(hold_crdt_roles(store, label, &posture, &message)).await;
        let with_both = |id: &str, other: &ModelLaneMessageRecord| {
            let mut input = crdt_decision(label, &posture, &message, id);
            input.input_refs.push(format!("model-lane-message://{}", other.message_id));
            input.selected_input_refs = input.input_refs.clone();
            input
        };

        let approved = store.record_promotion_decision(with_both("decision-both", &twin)).await
            .expect("promote two messages of one document state");
        assert_eq!((approved.denial_reason, approved.outcome), (None, ModelLanePromotionOutcome::Approved));
        assert_eq!(approved.selected_input_refs.len(), 2);
        assert_eq!(approved.inner.current_state_vector, posture.update.state_vector_after);

        let on_document = context.document_update(&posture.document_id).await.expect("document Update");
        let (reviewer, reviewer_session) = on_document.run(context.store().authenticated_crdt_proposal_reviewer()).await
            .expect("the signed-in reviewer");
        let promoted = on_document.run(context.store().decide_crdt_proposal(&posture.proposal.proposal_id,
            ModelLaneCrdtProposalDecision::Promoted, &reviewer, Some("reviewed".into()), &posture.run_id,
            &reviewer_session, "crdt-two-proposal-promoted")).await.expect("promote the proposal").expect("the stored proposal");
        assert_eq!(promoted.review_state, "promoted");
        let after_proposal = store.record_promotion_decision(with_both("decision-promoted-proposal", &twin)).await
            .expect("promote the messages of a promoted proposal");
        assert_eq!((after_proposal.denial_reason, after_proposal.outcome), (None, ModelLanePromotionOutcome::Approved));

        let later = append_later_update(&context, &posture, label).await;
        let mut on_later = named("message-crdt-later");
        on_later.kind = ModelLaneMessageKind::Status;
        on_later.crdt_proposal_ref = None;
        on_later.crdt_update_ref = Some(later.update_bytes_ref.clone());
        on_later.crdt_state_vector = Some(later.state_vector_after.clone());
        let on_later = create.run_with_configured_registry(context.capabilities.clone(),
            context.store().record_message(on_later)).await.expect("a message on the later update");
        let mixed = store.record_promotion_decision(with_both("decision-mixed", &on_later)).await
            .expect("the refusal is stored");
        assert_eq!(mixed.outcome, ModelLanePromotionOutcome::Denied);
        assert_eq!(mixed.denial_reason, Some(ModelLanePromotionDenialReason::InputRefMismatch));

        let decisions = store.replay_promotion_decisions(&posture.run_id).await.expect("read the stored decisions");
        assert_eq!(decisions.len(), 3);
        for stored in [&approved, &after_proposal, &mixed] {
            assert!(decisions.contains(stored), "{} is stored as it was returned", stored.decision_id);
        }
    })).catch_unwind().await;
    finish_crdt_promotion(harness, result).await;
}

/// The document head counts whoever wrote it. The store owner writes the later update here, through the kernel log
/// that the editor uses, so the row carries no session of the promoting user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_outside_the_promoting_session_also_makes_a_promotion_stale() {
    use base64::Engine;
    use handshake_core::kernel::crdt::yjs_bridge::{
        envelope_to_update_record, validate_yjs_update_envelope, YjsUpdateEnvelopeV1, YJS_UPDATE_ENCODING_V1,
        YJS_UPDATE_ENVELOPE_SCHEMA_ID,
    };
    use handshake_core::kernel::{KernelActor, KernelEventType, NewKernelEvent};
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact};

    let label = "crdt-moved-outside";
    let harness = Harness::create(label).await;
    let result = std::panic::AssertUnwindSafe(Box::pin(async {
        let store = &*harness.store;
        let context = crdt_context(store).await;
        let (posture, message) = Box::pin(record_crdt_message(&context, label)).await;
        Box::pin(hold_crdt_roles(store, label, &posture, &message)).await;
        let decision = |id: &str| crdt_decision(label, &posture, &message, id);
        let approved = store.record_promotion_decision(decision("decision-before")).await
            .expect("promote the message on the document head");
        assert_eq!(approved.outcome, ModelLanePromotionOutcome::Approved);

        let actor_id = "operator:editor-outside";
        let (site, later_vector) = next_crdt_step(&context, &posture, actor_id);
        let edit = Doc::with_client_id(u64::from(site.yjs_client_id));
        let text = edit.get_or_insert_text("mt018-shared-document");
        text.insert(&mut edit.transact_mut(), 0, "[outside]");
        let update_bytes = edit.transact().encode_state_as_update_v1(&StateVector::default());
        let envelope = YjsUpdateEnvelopeV1 {
            schema_id: YJS_UPDATE_ENVELOPE_SCHEMA_ID.into(),
            workspace_id: context.identity.workspace_id.clone(),
            document_id: posture.document_id.clone(),
            crdt_document_id: posture.crdt_document_id.clone(),
            update_id: format!("update-{label}"),
            actor_id: actor_id.into(),
            site_id: site.site_id.clone(),
            session_id: format!("session-{label}"),
            trace_id: format!("trace-{label}"),
            document_schema_id: "hsk.test_document@1".into(),
            update_b64: base64::engine::general_purpose::STANDARD.encode(&update_bytes),
            update_sha256: hex::encode(Sha256::digest(&update_bytes)),
            state_vector_before: posture.update.state_vector_after.clone(),
            state_vector_after: later_vector.clone(),
            encoding: YJS_UPDATE_ENCODING_V1.into(),
        };
        let validated = validate_yjs_update_envelope(&envelope).expect("a valid editor update");
        let update_seq = u64::try_from(posture.update.update_seq + 1).expect("the next sequence");
        let event = NewKernelEvent::builder(format!("task-{label}"), envelope.session_id.clone(),
                KernelEventType::KnowledgeCrdtUpdateRecorded, KernelActor::Operator("editor-outside".into()))
            .aggregate("knowledge_crdt_document", envelope.crdt_document_id.clone())
            .idempotency_key(format!("update-{label}"))
            .source_component("knowledge_crdt_yjs_bridge")
            .payload(json!({"workspace_id": envelope.workspace_id, "update_id": envelope.update_id}))
            .build().expect("the receipt of the update");
        SurrealDatabase::new((*harness.storage).clone()).append_kernel_crdt_update_with_event(
            envelope_to_update_record(&envelope, &validated, update_seq, ""), validated.update_bytes.clone(), event)
            .await.expect("store the update of the editor");

        let denied = deny_as_moved_on(store, decision("decision-after"), &later_vector).await;
        let decisions = store.replay_promotion_decisions(&posture.run_id).await.expect("read the stored decisions");
        assert_eq!(decisions.len(), 2);
        assert!(decisions.contains(&approved) && decisions.contains(&denied));
    })).catch_unwind().await;
    finish_crdt_promotion(harness, result).await;
}

/// `source_read` returns a decision only when it is approved, in the reader's scope and named by a promoted message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_read_hides_unnamed_denied_and_foreign_promotion_decisions() {
    use handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE;

    let label = "decision-source";
    let run_id = format!("run-mt004-{label}");
    let mut harness = Harness::create(label).await;
    let result = std::panic::AssertUnwindSafe(async {
        let store = &*harness.store;
        let seeded = AC9_DESIGNATION_PROBE.scope((), seed_authority(store, label, true)).await;
        let mut denied = sample_decision(label, "decision-denied", "idem-denied", seeded.proposal_version);
        denied.schema_id = "hsk.model_lane_message@999".into();
        let denied = store.record_promotion_decision(denied).await.expect("store the denial");
        assert_eq!(denied.outcome, ModelLanePromotionOutcome::Denied);
        let approved = store.record_promotion_decision(
            sample_decision(label, "decision-approved", "idem-approved", seeded.proposal_version))
            .await.expect("store the approval");
        assert_eq!(approved.outcome, ModelLanePromotionOutcome::Approved);
        assert!(store.decisions_readable_as_source(&run_id).await.expect("read as source").is_empty(),
            "no message names a decision yet");
        assert_eq!(store.decisions_readable_for_a_new_message(&run_id).await.expect("read for a new message"),
            ["decision-approved"], "a new message may name an approved decision, never a denied one");

        // These readers prepare the schema, so they come before the first rewrite, which redefines a field.
        let foreign = harness.iteration("decision-source-foreign").await;
        let reader = harness.other_reader("decision-source-reader").await;
        let second_session = harness.second_owner_session().await;

        // The product never stores a promoted message for a denied decision, so the store owner writes the name.
        // The approved decision proves first that such a name opens the read.
        name_decision_in_critique(&harness.storage, label, "decision-approved").await;
        assert_eq!(store.decisions_readable_as_source(&run_id).await.expect("read as source"), ["decision-approved"]);
        assert!(foreign.decisions_readable_as_source(&run_id).await.expect("read from another workspace").is_empty(),
            "another workspace of the same user reads no decision");
        assert!(reader.decisions_readable_as_source(&run_id).await.expect("read as another user").is_empty(),
            "another user with a read grant on the same workspace reads no decision");
        // The first `expect` proves that the owner's grant admits this session, so an empty result is no refusal.
        second_session.operation(ResourceAction::Read).await.expect("the owner's grant admits the second session");
        assert!(second_session.decisions_readable_as_source(&run_id).await.expect("read in a second session").is_empty(),
            "a second session of the owner reads no decision of the first session");

        name_decision_in_critique(&harness.storage, label, "decision-denied").await;
        assert!(store.decisions_readable_as_source(&run_id).await.expect("read as source").is_empty(),
            "a denied decision stays hidden although a message names it");
    }).catch_unwind().await;
    let drained = std::panic::AssertUnwindSafe(async {
        harness.store.drain_roles().await.expect("role runtimes drain under Create");
    }).catch_unwind().await;
    let cleanup = std::panic::AssertUnwindSafe(harness.cleanup()).catch_unwind().await;
    if result.is_err() || drained.is_err() || cleanup.is_err() {
        std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
            primary: result.err(), cleanup: drained.err().or(cleanup.err()),
        }));
    }
}

/// Rewrites the stored critique, as the store owner, into a promoted message that names `decision_id`.
async fn name_decision_in_critique(storage: &SurrealStorage, label: &str, decision_id: &str) {
    use handshake_core::storage::surreal::{TestFieldMutation, TestMutationValue};
    let inspector = storage.test_inspector();
    let table = inspector.table_selector("model_lane_authority").await.expect("authority table");
    let field = table.field("record_json").expect("record_json field");
    let rows = inspector.project(&table, &[field.clone()], RowFilter::FieldEquals {
        field: table.field("aggregate_id").expect("aggregate_id field"),
        value: ScalarValue::String(format!("message-mt004-{label}-critique")),
    }).await.expect("read the stored critique");
    assert_eq!(rows.len(), 1);
    let mut record: serde_json::Value = serde_json::from_str(rows[0].values["record_json"].as_str().expect("record text"))
        .expect("stored message record");
    assert!(record["inner"].is_object(), "a message record keeps its input under inner");
    record["inner"]["authority"] = json!("promoted");
    record["inner"]["promotion_decision_id"] = json!(decision_id);
    let key = rows[0].record_id.key_string().expect("string record key").to_owned();
    storage.test_mutator().corrupt_row_field(&table, key,
        &TestFieldMutation::new(field, TestMutationValue::string(record.to_string()))).await.expect("rewrite the critique");
}

/// Ports the substantive invariant of the fenced pg forged-projection arm of
/// `model_lane_exact_scope_authority_rejects_message_run_lane_and_navigation_tamper`: run/lane
/// authority held only in a foreign exact scope can never manufacture message-append authority
/// for the owner scope, and the denial must be non-disclosing and leave both the projection and
/// the EventLedger row counts unchanged.
#[tokio::test]
async fn foreign_scope_run_and_lane_cannot_manufacture_message_append_authority() {
    cross_account_append::run().await.expect("genuine cross-account append isolation and settled runtime");
}


/// The conflict names the key and the decision that already has it.
fn assert_key_belongs_to(refused: ModelLaneError, key: &str, canonical_decision_hash: &str) {
    match refused {
        ModelLaneError::IdempotencyConflict(reason) => assert_eq!(reason,
            format!("idempotency_key {key} already belongs to canonical_decision_hash {canonical_decision_hash}")),
        other => panic!("another refusal than the conflict of {key}: {other:?}"),
    }
}

/// Decisions, role consumptions and messages with their EventLedger rows.
async fn stored_rows(inspector: &SurrealTestInspector) -> serde_json::Value {
    json!({
        "settlement": promotion_settlement_sets(inspector).await,
        "messages": canonical_rows(inspector, "model_lane_authority", "record_kind", "message").await,
        "message_events": canonical_rows(inspector, "kernel_event_ledger", "aggregate_type", "message").await,
        "authority_rows": table_count(inspector, "model_lane_authority").await,
    })
}

async fn promotion_settlement_sets(inspector: &SurrealTestInspector) -> serde_json::Value {
    let mut sets = serde_json::Map::new();
    for (table_name, selector_name) in [
        ("model_lane_authority", "record_kind"), ("kernel_event_ledger", "aggregate_type"),
    ] {
        for family in ["promotion_decision", "role_evidence_consumption"] {
            sets.insert(format!("{table_name}/{family}"),
                canonical_rows(inspector, table_name, selector_name, family).await);
        }
    }
    serde_json::Value::Object(sets)
}

/// Every declared direct field of the rows whose `selector_name` equals `selected`.
async fn canonical_rows(inspector: &SurrealTestInspector, table_name: &str, selector_name: &str, selected: &str)
    -> serde_json::Value {
    let catalog = inspector.table_catalog(table_name).await.expect("actual canonical catalog");
    let table = inspector.table_selector(table_name).await.expect("actual canonical table");
    let fields = catalog.fields.iter().filter(|field| field.name != "id"
        && field.name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
        .map(|field| table.field(&field.name)).collect::<Result<Vec<_>, _>>()
        .expect("all declared direct fields are catalog-selected");
    assert!(!fields.is_empty());
    let mut rows = inspector.project(&table, &fields, RowFilter::FieldEquals {
        field: table.field(selector_name).expect("actual canonical selector"),
        value: ScalarValue::String(selected.into()),
    }).await.expect("independent canonical full row set");
    rows.sort_by_cached_key(|row| serde_json::to_string(&row.record_id).expect("canonical row identity"));
    serde_json::to_value(rows).expect("actual projected canonical rows")
}

async fn promotion_event_count(inspector: &SurrealTestInspector) -> u64 {
    let table = inspector.table_selector("kernel_event_ledger").await.unwrap();
    let field = table.field("aggregate_type").unwrap();
    inspector.row_count(&table, RowFilter::FieldEquals { field,
        value: ScalarValue::String("promotion_decision".into()) }).await.unwrap()
}

async fn table_count(inspector: &SurrealTestInspector, table: &str) -> u64 {
    let table = inspector
        .table_selector(table)
        .await
        .unwrap_or_else(|error| panic!("select {table}: {error}"));
    inspector
        .row_count(&table, RowFilter::All)
        .await
        .unwrap_or_else(|error| panic!("count {}: {error}", table.name()))
}

async fn seed_authority(store: &AuthenticatedPromotionStore, label: &str, include_messages: bool) -> Seeded {
    let operation = store.operation(ResourceAction::Create).await.expect("genuine current Create authority");
    let (run, lane, artifact, version) = operation.run(async {
        let run = store.store.record_run(sample_run(label)).await?;
        let lane = store.store.record_lane(sample_lane(label)).await?;
        let artifact = store.store.record_context_bundle_artifact_binding(sample_artifact_binding(label)).await?;
        let version = if include_messages {
            let proposal = store.store.record_message(sample_message(label, "proposal")).await?;
            store.store.record_message(sample_message(label, "critique")).await?;
            proposal.event_stream_version
        } else { 1 };
        Ok((run, lane, artifact, version))
    }).await.expect("persist original promotion inputs under real authenticated Create boundary");
    let probe_create = handshake_core::test_harness::ac9_role_authority::AC9_DESIGNATION_PROBE
        .try_with(|_| operation)
        .ok();
    if include_messages {
        let candidate = sample_decision(label, &format!("role-production-{label}"),
            &format!("role-production-{label}"), version);
        hold_roles(store, probe_create, label, &run, &lane, &artifact, &candidate).await;
    }
    Seeded { proposal_version: version }
}

/// Lets the genuine Operator and Validator approve `candidate` and holds them for the decisions of `run`.
async fn hold_roles(
    store: &AuthenticatedPromotionStore,
    probe_create: Option<AuthenticatedModelLaneTestOperation>,
    label: &str,
    run: &ModelLaneRunRecord,
    lane: &ModelLaneRecord,
    artifact: &ModelLaneContextBundleArtifactBindingRecord,
    candidate: &NewModelLanePromotionDecision,
) {
    let policy = ".GOV/task_packets/WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1/MT-017.json#/ac9_current_surreal_two_author_source_admission_20261015/pure_role_authority_five_new_path_source_admission_20261015/actual_closed_handoff/exact_full_contract";
    let retention = handshake_role_authority::domain::RetentionBinding {
        policy_ref: policy.into(), authority_class: "Owner".into(),
        replay_policy_ref: policy.into(), artifact_retention_ttl_days: None,
    };
    let task = json!({"format_version":1,"task_id":format!("mt004-promotion-{label}"),
        "claimed_revision":1,"operations":[
            {"tool":"delegate_workspace_read","resource_kind":"workspace",
             "external_resource_id":store.authorization.external_resource_id,
             "action":"read","capability_id":"fs.read"},
            {"tool":"delegate_workspace_create","resource_kind":"workspace",
             "external_resource_id":store.authorization.external_resource_id,
             "action":"create","capability_id":"fs.write"}
        ]});
    let mut authorities = store.authorities.lock().await;
    assert!(!authorities.contains_key(&run.run_id), "one original role producer per persisted run");
    let produce = Ac9RoleAuthorityFixture::produce(
        &store.bootstrap,
        store.store.clone(),
        store.authorization.clone(),
        run,
        lane,
        artifact,
        candidate,
        retention.clone(),
        retention,
        task,
    );
    let authority = match probe_create {
        Some(create) => {
            create
                .run_with_configured_registry(
                    store.bootstrap.capability_registry.clone(),
                    produce,
                )
                .await
        }
        None => produce.await,
    }
    .expect("actual registered Validator review and authenticated Operator approval");
    let selectors = authority.selectors();
    authorities.insert(run.run_id.clone(), HeldPromotionAuthority {
        operations: BTreeMap::new(), selectors, runtime: Some(authority),
    });
}

async fn seed_advisory_inputs(store: &ModelLaneStore, label: &str, include_messages: bool) -> Seeded {
    store
        .record_run(sample_run(label))
        .await
        .expect("seed promotion run");
    store
        .record_lane(sample_lane(label))
        .await
        .expect("seed promotion lane");
    store
        .record_context_bundle_artifact_binding(sample_artifact_binding(label))
        .await
        .expect("seed promoted artifact authority");
    if !include_messages {
        return Seeded {
            proposal_version: 1,
        };
    }
    let proposal = store
        .record_message(sample_message(label, "proposal"))
        .await
        .expect("seed proposal advisory");
    store
        .record_message(sample_message(label, "critique"))
        .await
        .expect("seed critique advisory");
    Seeded {
        proposal_version: proposal.event_stream_version,
    }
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

fn promoted_artifact_payload(label: &str) -> serde_json::Value {
    json!({
        "schema_id": "hsk.model_lane_promoted_artifact@1",
        "artifact_version": "1",
        "body": format!("deterministic promoted artifact {label}")
    })
}

fn promoted_artifact_hash(label: &str) -> String {
    hex::encode(Sha256::digest(
        serde_json::to_vec(&promoted_artifact_payload(label)).expect("serialize artifact"),
    ))
}

fn sample_run(label: &str) -> NewModelLaneRun {
    NewModelLaneRun {
        engine_profile: None,
        run_id: format!("run-mt004-{label}"),
        trace_id: format!("trace-mt004-{label}"),
        run_span_id: format!("span-run-mt004-{label}"),
        coordinator_session_id: format!("coordinator-mt004-{label}"),
        routing_policy: ModelLaneRoutingPolicy::OperatorLane.as_str().into(),
        context_bundle_id: format!("context-mt004-{label}"),
        lane_ids: vec![format!("lane-mt004-{label}")],
        event_ledger_stream_id: format!("model-lane://mt004/{label}"),
        artifact_namespace: format!("artifact://mt004/{label}"),
        projection_plan_ref: None,
        consent_receipt_ref: None,
        work_packet_id: Some("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into()),
        micro_task_id: Some("MT-004".into()),
        task_board_id: Some("task-board://wp-1".into()),
        owner_session: format!("owner-mt004-{label}"),
        idempotency_key: format!("run-mt004-{label}"),
        replay_order_key: format!("0001-{label}"),
        replay_after_event_ledger_seq: None,
        recovery_state: ModelLaneRecoveryState::Restartable,
        failstate_code: None,
        reason_ref: None,
        recovery_hint_ref: Some("usermanual://model-lane/promotion".into()),
        locus_binding: Some(sample_locus(label)),
        memory_pack_ref: format!("memory-pack://mt004/{label}"),
        memory_pack_hash: "a".repeat(64),
        determinism_mode: "strict".into(),
        budget_summary_ref: format!("budget://mt004/{label}"),
        selected_model_id: Some("model://local/mt004".into()),
        candidate_model_ids: vec!["model://local/mt004".into()],
        procedural_review_status: "approved".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: Vec::new(),
    }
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

fn sample_message_payload(label: &str, kind: &str) -> (serde_json::Value, String) {
    let payload = json!({"body": format!("{kind} advisory {label}")});
    let hash = hex::encode(Sha256::digest(serde_json::to_vec(&payload).expect("serialize message payload")));
    (payload, hash)
}

/// Stores the payload that `sample_message` names. Recovery refuses an advisory message without it.
fn sample_message_binding(label: &str, kind: &str) -> NewModelLaneContextBundleArtifactBinding {
    let message = sample_message(label, kind);
    let mut binding = sample_artifact_binding(label);
    binding.artifact_binding_id = format!("artifact-binding-{}", message.message_id);
    binding.idempotency_key = binding.artifact_binding_id.clone();
    binding.artifact_kind = "model_lane_message_payload".into();
    binding.artifact_manifest_ref = format!("artifact-manifest://mt004/{label}/{kind}");
    binding.artifact_ref = message.payload_ref.clone();
    binding.artifact_payload_ref = message.payload_ref;
    binding.artifact_sha256 = message.payload_sha256.clone();
    binding.content_hash = message.payload_sha256;
    binding.payload_json = sample_message_payload(label, kind).0;
    binding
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
        payload_sha256: sample_message_payload(label, kind).1,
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

fn sample_promoted_message(label: &str, decision_id: &str, index: usize) -> NewModelLaneMessage {
    let artifact_ref = format!("artifact://mt004/{label}/promoted");
    let mut message = sample_message(label, &format!("promoted-{index}"));
    message.kind = ModelLaneMessageKind::PromotionRequest;
    message.authority = ModelLaneAuthority::Promoted;
    message.payload_ref = artifact_ref.clone();
    message.payload_sha256 = promoted_artifact_hash(label);
    message.promotion_decision_id = Some(decision_id.into());
    message.promotion_gate_ref = Some(format!("promotion-gate://mt004/{label}"));
    message.promotion_receipt_ref = Some(format!("promotion-receipt://mt004/{label}"));
    message.validator_verdict_ref = Some(format!("validator://mt004/{label}"));
    message.operator_decision_ref = Some(format!("operator://mt004/{label}"));
    message.promoted_artifact_ref = Some(artifact_ref);
    message.promoted_artifact_sha256 = Some(promoted_artifact_hash(label));
    message.promoted_artifact_version = Some("1".into());
    message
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

fn one_field_mismatches(scope: &ResourceScope) -> Vec<ResourceScope> {
    let workspace = scope.workspace.clone().expect("exact workspace");
    let session = scope.authenticated_session.expect("exact session");
    let access_space = scope.access_space.expect("exact access space");
    vec![
        ResourceScope::new(OwnerAccountId::mint(), scope.actor_principal_id)
            .with_session(session)
            .with_access_space(access_space)
            .with_workspace(workspace.clone()),
        ResourceScope::new(scope.owner_account_id, ActorPrincipalId::mint())
            .with_session(session)
            .with_access_space(access_space)
            .with_workspace(workspace.clone()),
        ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
            .with_session(AuthenticatedSessionRef::mint())
            .with_access_space(access_space)
            .with_workspace(workspace.clone()),
        ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
            .with_session(session)
            .with_access_space(AccessSpaceRef::mint())
            .with_workspace(workspace),
        ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
            .with_session(session)
            .with_access_space(access_space)
            .with_workspace(
                WorkspaceScopeRef::new("workspace-mt004-foreign").expect("nonblank workspace"),
            ),
    ]
}

/// Public acquisition and cleanup shared by the promotion matrix and its independent prerequisite.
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
        pub(super) isolated: IsolatedSurrealTestStore,
        pub(super) bootstrap: Option<AccountBootstrapState>,
        channel: NativeChannel,
        session: Option<OwnedSession>,
        session_revoked_for_retry: bool,
        pub(super) diagnostics_read: bool,
        pub(super) scope: Option<ResourceScope>,
    }

    impl PublicPromotionFixture {
        pub(super) async fn create() -> Self {
            let root = surreal_test_store_support::canonical_artifacts_root_for_proof()
                .expect("verified promotion artifact root");
            // Short leaf: under the canonical artifacts root the embedded store path
            // (<leaf>/surreal-test-store-<65>/embedded/<RocksDB file>) must stay below Windows
            // MAX_PATH, or dunce keeps the \\?\ prefix that storage::surreal
            // validate_supported_storage_path refuses ("SDK-incompatible Windows verbatim drive
            // prefix"); the former 31-character leaf reached 260 characters on this host.
            let owner = root.join("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1")
                .join("MT-004").join("apf");
            assert!(owner.starts_with(&root));
            std::fs::create_dir_all(&owner).expect("create assigned promotion fixture descendant");
            Self::create_in(&owner).await
        }

        pub(super) async fn create_in(owner: &Path) -> Self {
            let isolated = IsolatedSurrealTestStore::create_in(owner)
                .await
                .expect("isolated promotion database");
            let channel = NativeChannel::create(owner);
            let registry = Arc::new(CapabilityRegistry::new());
            registry.profile_by_id("Operator").expect("actual loaded Operator profile");
            let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(isolated.storage().clone()));
            let bootstrap = AccountBootstrapState::new(database, isolated.storage().clone(), registry);
            Self { isolated, bootstrap: Some(bootstrap), channel, session: None, session_revoked_for_retry: false,
                diagnostics_read: false, scope: None }
        }

        fn router(&self) -> Router {
            let state = self.bootstrap.as_ref().expect("owned bootstrap").clone();
            let (activation, _receiver) = tokio::sync::mpsc::channel(1);
            authority::bootstrap_routes(state.clone(), activation).merge(workspaces::bootstrap_routes(state))
        }

        /// A setup or workspace request, with the diagnostics intent when this fixture asks for it.
        fn creation(&self, mut request: Value) -> Value {
            if self.diagnostics_read {
                request["diagnostics_read"] = json!({"enabled": true, "request_id": Uuid::now_v7().to_string()});
            }
            request
        }

        pub(super) async fn authenticate_workspace(&mut self) {
            assert!(self.session.is_none(), "one original session per fixture");
            let router = self.router();
            let (status, setup) = dispatch(&router, "GET", "/authority/setup", &self.channel.token, None, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "read canonical setup state");
            let credentials = json!({"account_name": "Synthetic isolated promotion operator",
                "password": "synthetic isolated promotion fixture password without egress"});
            if setup["setup_required"].as_bool().expect("typed setup state") {
                let (status, _) = dispatch(&router, "POST", "/authority/setup", &self.channel.token, None,
                    self.creation(credentials.clone())).await;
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
                self.creation(json!({"name": "Authenticated MT-004 promotion fixture"}))).await;
            assert_eq!(status, StatusCode::CREATED, "real workspace/resource/Create grant producer");
            self.scope = Some(ResourceScope::new(
                OwnerAccountId::from_uuid(id(&session.identity, "account_id")),
                ActorPrincipalId::from_uuid(id(&session.identity, "principal_id")),
            ).with_session(AuthenticatedSessionRef::from_uuid(id(&session.identity, "session_id")))
                .with_access_space(AccessSpaceRef::from_uuid(id(&session.identity, "access_space_id")))
                .with_workspace(WorkspaceScopeRef::new(field(&workspace, "id")).expect("returned workspace id")));
            Self::register_active_scope(self.isolated.storage(), self.scope.as_ref().expect("actual workspace scope")).await;
        }

        pub(super) async fn additional_workspace(&self, label: &str) -> ResourceScope {
            let session = self.session.as_ref().expect("original authenticated session");
            let (status, workspace) = dispatch(&self.router(), "POST", "/workspaces", &self.channel.token,
                Some(&session.token), self.creation(json!({"name":format!("Authenticated MT-004 {label}")}))).await;
            assert_eq!(status, StatusCode::CREATED, "canonical additional workspace and owning grant");
            let mut scope = self.scope.as_ref().expect("original canonical account/session tuple").clone();
            scope.workspace = Some(WorkspaceScopeRef::new(field(&workspace, "id")).expect("real returned workspace"));
            Self::register_active_scope(self.isolated.storage(), &scope).await;
            scope
        }

        /// The canonical shared fixture's schema and lifecycle path (CX-VERIFY-004, MT-172
        /// batch-14): this fixture's authority comes from the mounted HTTP setup/login/session/
        /// workspace producers (the surface under test), so only the module-schema composition
        /// (`AuthenticatedModelLaneFixture::compose_module_schemas`: the production module
        /// schemas) and the ACTIVE lifecycle
        /// registration (`register_active`; resource_scope.rs `exact_read_scope` -> `require_active`)
        /// are taken from the shared fixture.
        pub(super) async fn register_active_scope(storage: &SurrealStorage, scope: &ResourceScope) {
            handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture::compose_module_schemas(storage)
                .await
                .expect("compose the production module schemas through the shared fixture");
            handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture::register_active(storage, scope)
                .expect("register the authenticated workspace context active");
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

        pub(super) async fn revoke_owned_session_for_retry_denial(&mut self) {
            let scope = self.scope.as_ref().expect("actual owned scope until cleanup");
            let session = scope.authenticated_session.as_ref().expect("actual original session").to_string();
            self.isolated.storage().revoke_session(&session).await.expect("native revocation of the actual original session");
            self.session_revoked_for_retry = true;
        }

        async fn logout(&mut self) {
            if let Some(session) = self.session.as_ref() {
                let router = self.router();
                let (status, body) = dispatch(&router, "POST", "/authority/logout", &self.channel.token,
                    Some(&session.token), Value::Null).await;
                if self.session_revoked_for_retry {
                    assert_eq!(status, StatusCode::FORBIDDEN, "actual retired session invokes native secret retirement cleanup");
                    assert_eq!(body, json!({"error": "HSK-403-PROTECTED-RESOURCE"}));
                } else {
                    assert_eq!(status, StatusCode::OK, "revoke actual session and remove its vault secret");
                }
                drop(router);
                self.session.take();
            }
        }

        pub(super) async fn cleanup(&mut self) {
            let logout = std::panic::AssertUnwindSafe(self.logout())
                .catch_unwind()
                .await;
            drop(self.bootstrap.take());
            finish_cleanup(logout, async {
                self.isolated
                    .cleanup()
                    .await
                    .expect("close actual promotion fixture database");
            })
            .await;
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

    #[tokio::test]
    async fn promotion_fixture_creates_canonical_inputs_with_public_authenticated_authority() {
        let mut fixture = PublicPromotionFixture::create().await;
        let result = std::panic::AssertUnwindSafe(async {
            fixture.authenticate_workspace().await;
            let scope = ExactResourceScopeAttribution::try_from_resource_scope(fixture.scope.as_ref().unwrap()).unwrap();
            let operation = AuthenticatedModelLaneTestOperation::authorize(
                fixture.isolated.storage().clone(), fixture.authorization(), scope.clone(),
            ).await.expect("real original authenticated protected-resource Create authority");
            let store = fixture.scoped_store();
            let seeded = operation.run(async { Ok(seed_advisory_inputs(&store, "authenticated-inputs", true).await) })
                .await.expect("actual canonical Create batch under original operation");
            assert!(seeded.proposal_version > 0);
            drop(operation);
            let mut read_authorization = fixture.authorization();
            read_authorization.capability_id = "fs.read".into();
            read_authorization.action = ResourceAction::Read;
            let read = AuthenticatedModelLaneTestOperation::authorize(
                fixture.isolated.storage().clone(), read_authorization, scope.clone(),
            ).await.expect("independent current authenticated protected-resource Read authority");
            // The decision read checks the login against the configured capability registry.
            let registry = fixture.bootstrap.as_ref().expect("owned bootstrap").capability_registry.clone();
            read.run_with_configured_registry(registry, async {
                let replay = store.replay_run("run-mt004-authenticated-inputs").await?;
                assert_eq!(replay.run.run_id, "run-mt004-authenticated-inputs");
                assert_eq!(replay.messages.len(), 2);
                assert_eq!(store.access().exact_read_scope(), Some(&scope));
                assert!(store.replay_promotion_decisions("run-mt004-authenticated-inputs").await?.is_empty(),
                    "fixture acquisition must not issue promotion authority");
                Ok(())
            }).await.expect("independent canonical reread under actual Read grant");
            drop(read);
            drop(store);
        }).catch_unwind().await;
        fixture.cleanup().await;
        if let Err(panic) = result { std::panic::resume_unwind(panic); }
    }
}

mod cross_account_append {
    use super::*;
    use std::{cell::RefCell, time::Duration};
    use serde_json::Value;
    use handshake_core::backend_runtime::{RuntimeConsumer, RuntimeHandle, RuntimeOptions};
    use handshake_core::storage::{ControlPlaneStorageConfig, ControlPlaneStorageMode};
    use handshake_core::storage::surreal::resource_authority::{ProvisionedIdentity, ResourceGrantSpec, ResourceKind};
    use handshake_core::storage::surreal::TableSelector;

    type CaseResult<T> = Result<T, String>;
    type PanicPayload = Box<dyn std::any::Any + Send>;

    /// The entries that the runtime of this test leaves in the Windows credential store: they are named after its own
    /// store. It is dropped after the owner task of the runtime, so a panic that nothing catches removes them too.
    struct OwnedVault {
        #[cfg(windows)]
        data_dir: std::path::PathBuf,
        #[cfg(windows)]
        vault: owned_vault::FreshVault,
    }
    impl OwnedVault {
        /// Call it before the runtime starts, because the start already writes the recipient key.
        fn before_start(data_dir: &std::path::Path) -> CaseResult<Self> {
            std::fs::create_dir(data_dir).map_err(|e| e.to_string())?;
            Ok(Self {
                #[cfg(windows)]
                data_dir: data_dir.to_path_buf(),
                #[cfg(windows)]
                vault: owned_vault::FreshVault::before_open(&Self::store(data_dir),
                    owned_vault::OwnedVaultInstallation::of_data_dir(data_dir)?)?,
            })
        }
        #[cfg(windows)]
        fn store(data_dir: &std::path::Path) -> std::path::PathBuf {
            data_dir.join(handshake_core::storage::surreal::DEFAULT_STORE_DIRECTORY)
        }
        /// Removes the entries of this one store. Only after the store has closed.
        fn finish_after_close(&self) -> CaseResult<()> {
            #[cfg(windows)]
            {
                self.vault.verify(&Self::store(&self.data_dir),
                    &owned_vault::OwnedVaultInstallation::of_data_dir(&self.data_dir)?)?;
                self.vault.finish_after_close()?;
            }
            Ok(())
        }
    }
    impl Drop for OwnedVault {
        fn drop(&mut self) {
            if let Err(error) = self.finish_after_close() {
                eprintln!("the credential entries of the cross-account proof may remain: {error}");
            }
        }
    }

    struct Session { token: String, identity: Value, workspace: String }
    impl Session {
        fn scope(&self) -> CaseResult<ResourceScope> {
            let id = |key| Uuid::parse_str(field(&self.identity, key)?).map_err(|e| e.to_string());
            Ok(ResourceScope::new(OwnerAccountId::from_uuid(id("account_id")?),
                ActorPrincipalId::from_uuid(id("principal_id")?))
                .with_session(AuthenticatedSessionRef::from_uuid(id("session_id")?))
                .with_access_space(AccessSpaceRef::from_uuid(id("access_space_id")?))
                .with_workspace(WorkspaceScopeRef::new(&self.workspace).map_err(|e| e.to_string())?))
        }
        fn authorization(&self, channel: &str, action: ResourceAction) -> AuthorizationRequest {
            AuthorizationRequest { session_token: self.token.clone(),
                channel_binding_hash: Some(hex::encode(Sha256::digest(channel.as_bytes()))),
                capability_id: if action == ResourceAction::Read { "fs.read" } else { "fs.write" }.into(),
                resource_kind: ResourceKind::Workspace, external_resource_id: self.workspace.clone(), action }
        }
    }
    fn field<'a>(value: &'a Value, key: &str) -> CaseResult<&'a str> {
        value.get(key).and_then(Value::as_str).filter(|v| !v.is_empty())
            .ok_or_else(|| format!("canonical response lacks {key}"))
    }
    fn require(condition: bool, failure: &str) -> CaseResult<()> {
        if condition { Ok(()) } else { Err(failure.into()) }
    }

    struct Consumer {
        owner: RefCell<Option<tokio::sync::oneshot::Receiver<Session>>>,
        member: RefCell<Option<tokio::sync::oneshot::Receiver<Session>>>,
        selector: RefCell<Option<tokio::sync::oneshot::Sender<CaseResult<String>>>>,
        result: RefCell<Option<tokio::sync::oneshot::Sender<CaseResult<()>>>>,
        panic: RefCell<Option<PanicPayload>>,
        confirmation: Uuid,
        channel: String,
    }
    impl Consumer {
        async fn observe_administration_resource(&self, state: &handshake_core::AppState, owner: &Session)
            -> CaseResult<String> {
            let inspector = state.surreal.test_inspector();
            let table = inspector.table_selector("kernel_event_ledger").await.map_err(|e| e.to_string())?;
            let names = ["source_component", "event_type", "aggregate_id", "payload"];
            let fields = names.iter().map(|name| table.field(name)).collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            let rows = inspector.project(&table, &fields, RowFilter::FieldEquals {
                field: table.field("idempotency_key").map_err(|e| e.to_string())?,
                value: ScalarValue::String(format!("first-owner-confirmation:{}", self.confirmation)),
            }).await.map_err(|e| e.to_string())?;
            require(rows.len() == 1, "confirmation canonical event must be unique")?;
            let row = &rows[0].values;
            require(row.get("source_component").and_then(Value::as_str) == Some("local_account_authority")
                && row.get("event_type").and_then(Value::as_str) == Some("LOCAL_ACCOUNT_SETUP")
                && row.get("aggregate_id").and_then(Value::as_str) == Some(field(&owner.identity, "account_id")?),
                "confirmation event source/action/owner differs")?;
            let payload = row.get("payload").ok_or("canonical confirmation payload missing")?;
            require(field(payload, "phase")? == "confirmation" && field(payload, "result")? == "allow"
                && field(payload, "action")? == "LOCAL_ACCOUNT_SETUP"
                && field(payload, "operation_id")? == self.confirmation.to_string()
                && field(payload, "first_workspace_operation_id")? == owner.workspace,
                "confirmation payload does not identify the actual successful original operation")?;
            let actor = payload.get("actor_scope").ok_or("confirmation actor scope absent")?;
            for key in ["account_id", "principal_id", "session_id", "access_space_id"] {
                require(field(actor, key)? == field(&owner.identity, key)?, "confirmation actor provenance differs")?;
            }
            require(field(actor, "workspace_id")? == owner.workspace, "confirmation workspace differs")?;
            let resource = field(payload, "administration_resource_id")?;
            let refs = payload.get("resource_refs").and_then(Value::as_array).ok_or("confirmation refs absent")?;
            let actual: Vec<_> = refs.iter().filter(|r| r.get("kind").and_then(Value::as_str) == Some("account_administration")).collect();
            require(actual.len() == 1 && field(actual[0], "id")? == resource,
                "confirmation administration resource/ref disagree")?;
            Ok(resource.into()) // Selector only: the subsequent public issue still authenticates independently.
        }

        async fn observe_member_state(&self, state: &handshake_core::AppState, member: &Session,
            expected_sources: &BTreeMap<String, String>) -> CaseResult<(Vec<handshake_core::storage::surreal::ProjectedRow>, Vec<handshake_core::storage::surreal::ProjectedRow>)> {
            // Independent acceptance observation; this neither grants nor claims Member raw-content read access.
            let inspector = state.surreal.test_inspector();
            let owner = field(&member.identity, "account_id")?;
            let authority = inspector.table_selector("model_lane_authority").await.map_err(|e| e.to_string())?;
            let names = ["record_kind", "aggregate_id", "run_id", "idempotency_key", "record_json", "search_terms", "event_id", "event_ledger_event_id",
                "event_seq", "event_stream_version", "transaction_seq", "ordering_seq", "created_at", "owner_account_id", "actor_principal_id",
                "authenticated_session_id", "access_space_id", "workspace_id"];
            let fields = names.iter().map(|name| authority.field(name)).collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            let mut rows = inspector.project(&authority, &fields, RowFilter::FieldEquals {
                field: authority.field("owner_account_id").map_err(|e| e.to_string())?,
                value: ScalarValue::String(owner.into()),
            }).await.map_err(|e| e.to_string())?;
            rows.retain(|row| row.values.get("workspace_id").and_then(Value::as_str) == Some(member.workspace.as_str())
                && row.values.get("run_id").and_then(Value::as_str) == Some("run-mt004-foreign-append"));
            require(rows.len() == 3, "canonical Member run/lane/artifact row set is incomplete or ambiguous")?;
            let mut kinds = std::collections::BTreeSet::new();
            let mut event_ids = std::collections::BTreeSet::new();
            let mut row_ids = std::collections::BTreeSet::new();
            for row in &rows {
                require(row.record_id.table == "model_lane_authority"
                    && row_ids.insert(row.record_id.key_string().ok_or("foreign canonical record key is not a string")?.to_owned()),
                    "foreign canonical row identity is invalid or duplicated")?;
                let kind = row.values.get("record_kind").and_then(Value::as_str).ok_or("canonical record kind absent")?;
                require(expected_sources.get(kind).map(String::as_str)
                    == row.values.get("aggregate_id").and_then(Value::as_str),
                    "foreign canonical aggregate identity differs from actual Create output")?;
                for (actual, canonical) in [("owner_account_id", "account_id"), ("actor_principal_id", "principal_id"),
                    ("authenticated_session_id", "session_id"), ("access_space_id", "access_space_id")] {
                    require(row.values.get(actual).and_then(Value::as_str) == Some(field(&member.identity, canonical)?),
                        "observed foreign source differs from actual Member session provenance")?;
                }
                kinds.insert(row.values.get("record_kind").and_then(Value::as_str).ok_or("canonical record kind absent")?.to_owned());
                event_ids.insert(row.values.get("event_id").and_then(Value::as_str).ok_or("canonical event identity absent")?.to_owned());
            }
            require(kinds == ["run", "lane", "context_artifact"].into_iter().map(str::to_owned).collect(),
                "canonical foreign source record families differ")?;
            require(event_ids.len() == rows.len(), "foreign source event identities are not unique")?;
            rows.sort_by_key(|row| row.record_id.key_string().expect("validated canonical string key").to_owned());
            let ledger = inspector.table_selector("kernel_event_ledger").await.map_err(|e| e.to_string())?;
            let names = ["event_id", "aggregate_type", "aggregate_id", "event_type", "source_component",
                "payload_hash", "payload", "owner_account_id", "actor_principal_id", "authenticated_session_id",
                "access_space_id", "workspace_id"];
            let fields = names.iter().map(|name| ledger.field(name)).collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            let mut events = inspector.project(&ledger, &fields, RowFilter::FieldEquals {
                field: ledger.field("owner_account_id").map_err(|e| e.to_string())?,
                value: ScalarValue::String(owner.into()),
            }).await.map_err(|e| e.to_string())?;
            events.retain(|row| row.values.get("workspace_id").and_then(Value::as_str) == Some(member.workspace.as_str())
                && row.values.get("event_id").and_then(Value::as_str).is_some_and(|id| event_ids.contains(id)));
            require(events.len() == rows.len(), "canonical foreign source EventLedger row set differs")?;
            let observed: std::collections::BTreeSet<_> = events.iter().filter_map(|row|
                row.values.get("event_id").and_then(Value::as_str).map(str::to_owned)).collect();
            require(observed == event_ids, "canonical foreign source event identities disagree")?;
            let mut ledger_ids = std::collections::BTreeSet::new();
            for event in &events {
                let key = event.record_id.key_string().ok_or("foreign canonical event key is not a string")?;
                require(event.record_id.table == "kernel_event_ledger" && ledger_ids.insert(key.to_owned())
                    && event.values.get("event_id").and_then(Value::as_str) == Some(key),
                    "foreign canonical ledger identity is invalid or duplicated")?;
                require(event.values.get("source_component").and_then(Value::as_str) == Some("model_lane"),
                    "canonical foreign source EventLedger producer differs")?;
                let payload = event.values.get("payload").ok_or("foreign source event payload absent")?;
                require(field(payload, "run_id")? == "run-mt004-foreign-append", "foreign source event run differs")?;
            }
            events.sort_by_key(|row| row.record_id.key_string().expect("validated canonical event string key").to_owned());
            Ok((rows, events))
        }

        /// Asks the mounted navigation route for `run_id` with the login and the workspace of `session`. The running
        /// program has the workspace of the owner activated, so the route is served here with the scope of `session`.
        async fn navigate(&self, state: &handshake_core::AppState, session: &Session, run_id: &str)
            -> CaseResult<(reqwest::StatusCode, Value)> {
            let scope = ExactResourceScopeAttribution::try_from_resource_scope(&session.scope()?).map_err(|e| e.to_string())?;
            let scope = handshake_core::api::account_scope::ProductLocalResourceScope::from_exact(scope)
                .map_err(|e| e.to_string())?;
            let app = handshake_core::api::model_lane_navigation::routes(state.clone())
                .layer(axum::Extension(scope))
                .layer(axum::Extension(state.surreal.resource_access_lifecycle()));
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.map_err(|e| e.to_string())?;
            let address = listener.local_addr().map_err(|e| e.to_string())?;
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let answer = async {
                let response = reqwest::Client::new()
                    .get(format!("http://{address}/swarm/model-lanes/navigation/runs/{run_id}"))
                    .header("x-hsk-channel-binding-token", self.channel.as_str())
                    .header("x-hsk-session-token", session.token.as_str())
                    .timeout(Duration::from_secs(60)).send().await.map_err(|e| e.to_string())?;
                let status = response.status();
                Ok::<_, String>((status, response.json::<Value>().await.map_err(|e| e.to_string())?))
            }.await;
            server.abort();
            let _ = server.await;
            answer
        }

        /// The Member holds `fs.write` and the navigation right on its own workspace, but no `fs.read`. It finds its own
        /// run. The owner of the store gets the same answer for that run as for one that nobody stored.
        async fn navigation_case(&self, state: &handshake_core::AppState, owner: &Session, member: &Session, run_id: &str)
            -> CaseResult<()> {
            let scope = ExactResourceScopeAttribution::try_from_resource_scope(&member.scope()?).map_err(|e| e.to_string())?;
            require(AuthenticatedModelLaneTestOperation::authorize(state.surreal.clone(),
                member.authorization(&self.channel, ResourceAction::Read), scope).await.is_err(),
                "the enrolled Member holds fs.read, so this case proves nothing")?;
            let (status, own) = self.navigate(state, member, run_id).await?;
            if status != reqwest::StatusCode::OK || own["run"]["run_id"] != run_id {
                return Err(format!("the Member does not find its own run: {status} {own}"));
            }
            let never_stored = self.navigate(state, member, "run-mt004-never-stored").await?;
            require(never_stored.0 == reqwest::StatusCode::NOT_FOUND, "a run that nobody stored is not absent")?;
            let foreign = self.navigate(state, owner, run_id).await?;
            require(!foreign.1.to_string().contains(field(&member.identity, "account_id")?),
                "the answer to the owner names the Member account")?;
            if foreign != never_stored {
                return Err(format!("the run of the Member does not look absent to the owner: {} {}", foreign.0, foreign.1));
            }
            Ok(())
        }

        /// How many rows of `protected_resources` and of `resource_grants` belong to the Member account. The rows of
        /// the owner must be found the same way, so that a count of nought means something.
        async fn member_access_rows(&self, inspector: &SurrealTestInspector, tables: &[TableSelector; 2],
            owner: &Session, member: &Session) -> CaseResult<[usize; 2]> {
            let mut counts = [0; 2];
            for (count, (table, account)) in counts.iter_mut().zip(tables.iter().zip(["owner_account_id", "account_id"])) {
                let account = table.field(account).map_err(|e| e.to_string())?;
                let rows = inspector.project(table, &[account.clone()], RowFilter::All).await.map_err(|e| e.to_string())?;
                // A record link is shown as text that contains the id.
                let of = |id: &str| rows.iter().filter(|row| row.values.get(account.name())
                    .and_then(Value::as_str).is_some_and(|link| link.contains(id))).count();
                require(of(field(&owner.identity, "account_id")?) > 0, "the access rows of the owner are not found")?;
                *count = of(field(&member.identity, "account_id")?);
            }
            Ok(counts)
        }

        /// Gives the Member access to the workspace id in `member`.
        ///
        /// The product does not write these two rows for a Member today; the test writes them:
        /// * one `protected_resources` row, the workspace id as a resource of the Member account;
        /// * one `resource_grants` row, the Member's grant on that resource.
        ///
        /// Earlier the Member asked for its own workspace with `POST /workspaces` here, and the case expected success.
        /// The product refuses that request since commit 456dc63a: only an Owner may create a workspace. An own
        /// workspace for a Member is planned in MT-187 and still open. When MT-187 delivers it, replace this set-up by
        /// the request again.
        ///
        /// The append case needs a run, a lane and an artifact that another account really stored, so it needs both
        /// rows. They carry the classification, the actions and the two capabilities that the creation of a workspace
        /// would write for this login: `fs.write` and the navigation right, and no `fs.read`. The Member holds both;
        /// the database admits a capability only if the login and its principal hold it.
        ///
        /// This does not stand in for a created workspace. A real creation also writes a `workspaces` row, a
        /// `flight_recorder` resource with its grant and the memory surfaces with theirs, and its workspace resource
        /// names the creating session and the creator grant. So this case proves the isolation between accounts, not
        /// how a Member gets a workspace.
        ///
        /// Everything after the two rows goes the way of the product: the first permitted request to the navigation
        /// route activates the scope, as for anybody who is not the person who activated the runtime.
        async fn give_member_access(&self, state: &handshake_core::AppState, owner: &Session, member: &Session)
            -> CaseResult<()> {
            eprintln!("MT172_ROW3 member_access_rows");
            let inspector = state.surreal.test_inspector();
            // Each selection reads the whole catalog, so the two tables are selected once.
            let access = [inspector.table_selector("protected_resources").await.map_err(|e| e.to_string())?,
                inspector.table_selector("resource_grants").await.map_err(|e| e.to_string())?];
            require(self.member_access_rows(&inspector, &access, owner, member).await? == [0, 0],
                "the enrolled Member already has a resource or a grant before the set-up")?;
            let identity = ProvisionedIdentity {
                account_id: field(&member.identity, "account_id")?.into(),
                principal_id: field(&member.identity, "principal_id")?.into(),
                access_space_id: field(&member.identity, "access_space_id")?.into(),
            };
            let resource = state.surreal.register_protected_resource(&identity, ResourceKind::Workspace, &member.workspace,
                None, "account_private").await.map_err(|e| e.to_string())?;
            state.surreal.grant_resource(&identity.account_id, &identity.access_space_id, ResourceGrantSpec {
                principal_id: identity.principal_id.clone(),
                resource_id: resource.resource_id,
                actions: vec![ResourceAction::Create, ResourceAction::Read, ResourceAction::Update, ResourceAction::Delete],
                capability_ids: vec!["fs.write".into(), "model_lane.navigation.read".into()],
                expires_at: None,
                delegation_chain: Vec::new(), // Stored as the principal alone, like the chain of the login.
            }).await.map_err(|e| e.to_string())?;
            require(self.member_access_rows(&inspector, &access, owner, member).await? == [1, 1],
                "the Member has other access rows than the two of this set-up")?;

            eprintln!("MT172_ROW3 member_activation");
            let exact = ExactResourceScopeAttribution::try_from_resource_scope(&member.scope()?).map_err(|e| e.to_string())?;
            let lifecycle = state.surreal.resource_access_lifecycle();
            require(lifecycle.authorize(&exact).is_err(), "the Member scope was active before its first request")?;
            let (status, answer) = self.navigate(state, member, "run-mt004-never-stored").await?;
            if status != reqwest::StatusCode::NOT_FOUND || answer != json!({"error":"not_found"}) {
                return Err(format!("the first navigation request of the Member was not answered with absence: {status} {answer}"));
            }
            // A request without access gets the same 404, so only this shows that the route let the Member in.
            require(lifecycle.authorize(&exact).is_ok(), "the navigation route did not activate the Member scope")
        }

        async fn append_case(&self, state: &handshake_core::AppState, owner: &Session, member: &Session)
            -> CaseResult<()> {
            let foreign_owner = field(&member.identity, "account_id")?;
            require(foreign_owner != field(&owner.identity, "account_id")?, "Member must be a distinct canonical LocalAccount")?;
            let owner_scope = owner.scope()?;
            let member_scope = member.scope()?;
            let foreign = ModelLaneStore::new_scoped_with_lifecycle(state.surreal.clone(), member_scope.clone(),
                state.surreal.resource_access_lifecycle());
            let create_b = AuthenticatedModelLaneTestOperation::authorize(state.surreal.clone(),
                member.authorization(&self.channel, ResourceAction::Create),
                ExactResourceScopeAttribution::try_from_resource_scope(&member_scope).map_err(|e| e.to_string())?)
                .await.map_err(|e| e.to_string())?;
            let (run, lane, artifact) = create_b.run(async {
                let run = foreign.record_run(sample_run("foreign-append")).await?;
                let lane = foreign.record_lane(sample_lane("foreign-append")).await?;
                let artifact = foreign.record_context_bundle_artifact_binding(sample_artifact_binding("foreign-append")).await?;
                Ok((run, lane, artifact))
            }).await.map_err(|e| e.to_string())?;
            drop(create_b);
            let expected_sources = BTreeMap::from([
                ("run".into(), run.run_id.clone()), ("lane".into(), lane.lane_id.clone()),
                ("context_artifact".into(), artifact.artifact_binding_id.clone()),
            ]);
            let before = self.observe_member_state(state, member, &expected_sources).await?;
            self.navigation_case(state, owner, member, &run.run_id).await?;
            let store = ModelLaneStore::new_scoped_with_lifecycle(state.surreal.clone(), owner_scope.clone(),
                state.surreal.resource_access_lifecycle());
            let create_a = AuthenticatedModelLaneTestOperation::authorize(state.surreal.clone(),
                owner.authorization(&self.channel, ResourceAction::Create),
                ExactResourceScopeAttribution::try_from_resource_scope(&owner_scope).map_err(|e| e.to_string())?)
                .await.map_err(|e| e.to_string())?;
            let inspector = state.surreal.test_inspector();
            let authority_rows = table_count(&inspector, "model_lane_authority").await;
            let ledger = inspector.table_selector("kernel_event_ledger").await.map_err(|e| e.to_string())?;
            let model_events = || RowFilter::FieldEquals {
                field: ledger.field("event_type").expect("schema declares canonical event type"),
                value: ScalarValue::String("MODEL_LANE_AUTHORITY_RECORDED".into()) };
            let ledger_rows = inspector.row_count(&ledger, model_events()).await.map_err(|e| e.to_string())?;
            let total_ledger_rows = inspector.row_count(&ledger, RowFilter::All).await.map_err(|e| e.to_string())?;
            let error = create_a.run(store.record_message(sample_message("foreign-append", "proposal"))).await
                .expect_err("foreign-scope run/lane must not authorize an owner-scope message append");
            let total_ledger_after = inspector.row_count(&ledger, RowFilter::All).await.map_err(|e| e.to_string())?;
            require(total_ledger_after == total_ledger_rows, "denied append reached the canonical EventLedger")?;
            require(!error.to_string().contains(foreign_owner), "denial disclosed the foreign owner account")?;
            require(table_count(&inspector, "model_lane_authority").await == authority_rows,
                "denied append mutated model-lane authority")?;
            require(inspector.row_count(&ledger, model_events()).await.map_err(|e| e.to_string())? == ledger_rows,
                "denied append appended a canonical model-lane EventLedger event")?;
            require(self.observe_member_state(state, member, &expected_sources).await? == before,
                "denied append changed canonical foreign run/lane/artifact data or linked events")?;
            Ok(())
        }
    }
    impl RuntimeConsumer for Consumer {
        fn consume<'a>(&'a self, state: &'a handshake_core::AppState,
            mut cancelled: tokio::sync::watch::Receiver<bool>) -> handshake_core::backend_runtime::ConsumerFuture<'a> {
            Box::pin(async move {
                let owner_rx = self.owner.borrow_mut().take().ok_or("owner input already consumed")?;
                let member_rx = self.member.borrow_mut().take().ok_or("Member input already consumed")?;
                let result = std::panic::AssertUnwindSafe(async {
                    let owner = tokio::select! { result = owner_rx => result.map_err(|e| e.to_string())?,
                        _ = cancelled.changed() => return Ok(()) };
                    let resource = self.observe_administration_resource(state, &owner).await;
                    let resource_failed = resource.is_err();
                    if let Some(sender) = self.selector.borrow_mut().take() { let _ = sender.send(resource); }
                    if resource_failed { return Err("canonical administration selector observation failed".into()); }
                    let member = tokio::select! { result = member_rx => result.map_err(|e| e.to_string())?,
                        _ = cancelled.changed() => return Ok(()) };
                    self.give_member_access(state, &owner, &member).await?;
                    self.append_case(state, &owner, &member).await
                }).catch_unwind().await;
                let result = match result { Ok(result) => result, Err(payload) => {
                    self.panic.borrow_mut().replace(payload); Err("cross-account consumer assertion failed".into()) } };
                if let Some(sender) = self.result.borrow_mut().take() { let _ = sender.send(result.clone()); }
                // Keep the mounted owner available for real logout even when the proof failed.
                if !*cancelled.borrow() { let _ = cancelled.changed().await; }
                result
            })
        }
    }

    struct Http<'a> { client: reqwest::Client, base: String, channel: &'a str, deadline: tokio::time::Instant }
    impl Http<'_> {
        async fn request(&self, method: reqwest::Method, path: &str, token: Option<&str>, body: Value) -> CaseResult<Value> {
            let mut request = self.client.request(method, format!("{}{path}", self.base))
                .header("x-hsk-channel-binding-token", self.channel)
                .timeout(self.deadline.saturating_duration_since(tokio::time::Instant::now())).json(&body);
            if let Some(token) = token { request = request.header("x-hsk-session-token", token); }
            let issuing = path == "/authority/member-enrollments";
            let response = request.send().await.map_err(|error| {
                if issuing {
                    if error.is_timeout() {
                        eprintln!("MT172_ROW3 member_issue_send_timeout");
                    } else {
                        eprintln!("MT172_ROW3 member_issue_send_error");
                    }
                }
                error.to_string()
            })?;
            if issuing {
                match response.status() {
                    reqwest::StatusCode::OK => eprintln!("MT172_ROW3 member_issue_http_ok"),
                    reqwest::StatusCode::ACCEPTED => eprintln!("MT172_ROW3 member_issue_http_accepted"),
                    reqwest::StatusCode::FORBIDDEN => eprintln!("MT172_ROW3 member_issue_http_forbidden"),
                    status if status.is_client_error() => eprintln!("MT172_ROW3 member_issue_http_client_error"),
                    status if status.is_server_error() => eprintln!("MT172_ROW3 member_issue_http_server_error"),
                    _ => eprintln!("MT172_ROW3 member_issue_http_other"),
                }
            }
            if !response.status().is_success() { return Err(format!("public {path} denied with {}", response.status())); }
            response.json().await.map_err(|error| {
                if issuing { eprintln!("MT172_ROW3 member_issue_decode_error"); }
                error.to_string()
            })
        }
        async fn exchange(&self, credential: Value, tokens: &mut Vec<String>) -> CaseResult<(String, Value)> {
            let identity = self.request(reqwest::Method::POST, "/authority/session", None, json!({
                "account_id":field(&credential,"account_id")?,"principal_id":field(&credential,"principal_id")?,
                "access_space_id":field(&credential,"access_space_id")?,"authentication_token":field(&credential,"token")?
            })).await?;
            let token = field(&identity, "session_token")?.to_owned();
            tokens.push(token.clone()); // Install cleanup custody immediately after actual exchange.
            Ok((token, identity))
        }
    }

    pub(super) async fn run() -> CaseResult<()> {
        let root = surreal_test_store_support::canonical_artifacts_root_for_proof().map_err(|e| e.to_string())?;
        let directory = tempfile::tempdir_in(root).map_err(|e| e.to_string())?;
        let channel = authenticated_promotion_fixture::NativeChannel::create(directory.path());
        let data_dir = directory.path().join("cross-account-runtime");
        let config = ControlPlaneStorageConfig { mode: ControlPlaneStorageMode::SurrealEmbedded,
            data_dir: Some(data_dir.clone()) };
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.map_err(|e| e.to_string())?;
        let address = listener.local_addr().map_err(|e| e.to_string())?;
        require(address.ip().is_loopback(), "runtime proof listener is not owned loopback")?;
        let (owner_tx, owner_rx) = tokio::sync::oneshot::channel();
        let (member_tx, member_rx) = tokio::sync::oneshot::channel();
        let (selector_tx, selector_rx) = tokio::sync::oneshot::channel();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let confirmation = Uuid::now_v7();
        let consumer = Arc::new(Consumer { owner: RefCell::new(Some(owner_rx)), member: RefCell::new(Some(member_rx)),
            selector: RefCell::new(Some(selector_tx)), result: RefCell::new(Some(result_tx)), panic: RefCell::new(None),
            confirmation, channel: channel.token.clone() });
        let vault = OwnedVault::before_start(&data_dir)?;
        let local = tokio::task::LocalSet::new();
        local.run_until(async {
            let mut runtime = RuntimeHandle::start(RuntimeOptions { listener: Some(listener), storage: config }, Some(consumer.clone()));
            let mut tokens = Vec::new();
            // Readiness is bounded separately from the case (host-lead decision 2026-12-16, MT-172
            // batch-14): the fresh production schema bootstrap measured 234-269 s on this host
            // (batch-13 r1/l4-1 and r6/l3-4 stderr), longer than the whole 180 s case budget. The
            // runtime gets its own 900 s to serve /authority/setup; the unchanged 180 s case
            // deadline starts only after readiness.
            let readiness_deadline = tokio::time::Instant::now() + Duration::from_secs(900);
            let readiness_client = reqwest::Client::new();
            let readiness_base = format!("http://{address}");
            eprintln!("MT172_ROW3 readiness");
            let readiness = std::panic::AssertUnwindSafe(tokio::time::timeout_at(readiness_deadline, async {
                loop {
                    let response = readiness_client.get(format!("{readiness_base}/authority/setup"))
                        .header("x-hsk-channel-binding-token", channel.token.as_str())
                        .timeout(readiness_deadline.saturating_duration_since(tokio::time::Instant::now())).send().await;
                    match response {
                        Ok(response) if response.status().is_success() => {
                            let setup: Value = response.json().await.map_err(|e| e.to_string())?;
                            require(setup["setup_required"] == true, "fresh runtime must require actual one-time setup")?;
                            break;
                        }
                        Ok(response) if response.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE
                            && tokio::time::Instant::now() < readiness_deadline => {},
                        Ok(response) => return Err(format!("canonical setup readiness rejected with {}", response.status())),
                        Err(_) if tokio::time::Instant::now() < readiness_deadline => {},
                        Err(error) => return Err(error.to_string()),
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Ok::<(), String>(())
            })).catch_unwind().await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
            let http = Http { client: reqwest::Client::new(), base: format!("http://{address}"), channel: &channel.token, deadline };
            let case = match readiness {
                Err(panic) => Err(panic),
                Ok(Err(elapsed)) => Ok(Err(elapsed)),
                Ok(Ok(Err(error))) => Ok(Ok(Err(error))),
                Ok(Ok(Ok(()))) => std::panic::AssertUnwindSafe(tokio::time::timeout_at(deadline, async {
                use reqwest::Method;
                let name = "MT004 canonical cross-account owner";
                let password = "isolated actual cross-account operator password";
                let credentials = json!({"account_name":name,"password":password});
                eprintln!("MT172_ROW3 owner_setup");
                http.request(Method::POST, "/authority/setup", None, credentials.clone()).await?;
                eprintln!("MT172_ROW3 owner_login");
                let credential = http.request(Method::POST, "/authority/login", None, credentials.clone()).await?;
                eprintln!("MT172_ROW3 owner_exchange");
                let (owner_token, owner_identity) = http.exchange(credential, &mut tokens).await?;
                eprintln!("MT172_ROW3 owner_workspace");
                let workspace = http.request(Method::POST, "/workspaces", Some(&owner_token), json!({"name":"Actual cross-account Owner workspace"})).await?;
                let workspace_id = field(&workspace, "id")?.to_owned();
                Uuid::parse_str(&workspace_id).map_err(|e| e.to_string())?;
                eprintln!("MT172_ROW3 administrator_confirmation");
                http.request(Method::POST, "/authority/member-enrollment-administrator/confirmation", Some(&owner_token), json!({
                    "operation_id":confirmation,"first_workspace_operation_id":workspace_id,
                    "parent_workspace_external_id":workspace_id,"lifetime":{"mode":"no_expiry"},"password":password
                })).await?;
                // Publish only this genuinely authenticated owning workspace to activate the existing runtime.
                eprintln!("MT172_ROW3 owner_activation");
                let activation = http.request(Method::POST, "/authority/session", Some(&owner_token),
                    json!({"workspace_id":workspace_id,"operation_id":Uuid::now_v7()})).await?;
                for (key, expected) in [("owner_account_id","account_id"),("actor_principal_id","principal_id"),
                    ("authenticated_session_id","session_id"),("access_space_id","access_space_id")] {
                    require(field(&activation,key)? == field(&owner_identity,expected)?, "runtime activation differs from original Owner session")?;
                }
                require(field(&activation,"workspace_id")? == workspace_id, "runtime activated a different workspace")?;
                // MT-175: the mounted route connects a crash watcher and starts none. The older launch would refuse this
                // caller later with the same status, so the text tells the two apart.
                for mode in [None, Some("LEGACY")] {
                    let path = directory.path().join("watcher");
                    let mut start = json!({"session_id":Uuid::now_v7(),"launch_nonce":Uuid::now_v7(),"parent_pid":1,
                        "ring":path,"survivor_dir":path,"panic_signal":path,"panic_ack":path,"shutdown_signal":path,
                        "ready_signal":path,"transport_public_key":"11".repeat(32)});
                    if let Some(mode) = mode { start["mode"] = json!(mode); }
                    let answer = http.client.post(format!("{}/internal-diagnostics/palmistry/start", http.base))
                        .header("x-hsk-channel-binding-token", http.channel).header("x-hsk-session-token", &owner_token)
                        .timeout(deadline.saturating_duration_since(tokio::time::Instant::now())).json(&start)
                        .send().await.map_err(|e| e.to_string())?;
                    let status = answer.status();
                    let answer: Value = answer.json().await.map_err(|e| e.to_string())?;
                    require(status == reqwest::StatusCode::BAD_REQUEST
                        && field(&answer,"detail")?.starts_with("this route starts no crash watcher"),
                        "the mounted route took a request of the older watcher launch")?;
                }
                // The owner may confirm an administrator, but is not one: no id in the owner's own answer.
                let owner_session = http.request(Method::GET, "/authority/session", Some(&owner_token), Value::Null).await?;
                require(field(&owner_session,"session_id")? == field(&owner_identity,"session_id")?
                    && owner_session.get("administration_resource_id").is_none(),
                    "the Owner session was told the administration resource")?;
                eprintln!("MT172_ROW3 administrator_selector");
                owner_tx.send(Session { token: owner_token, identity: owner_identity, workspace: workspace_id.clone() })
                    .map_err(|_| "activated runtime Owner consumer unavailable".to_owned())?;
                let recorded_resource = selector_rx.await.map_err(|e| e.to_string())??;
                eprintln!("MT172_ROW3 administrator_login");
                let admin_credential = http.request(Method::POST, "/authority/login", None,
                    json!({"account_name":name,"password":password,"target":"member_enrollment_administrator"})).await?;
                eprintln!("MT172_ROW3 administrator_exchange");
                let (admin_token, admin_identity) = http.exchange(admin_credential, &mut tokens).await?;
                // The invitation below uses only what the answers gave; the event is just the comparison.
                eprintln!("MT172_ROW3 administrator_resource");
                let admin_session = http.request(Method::GET, "/authority/session", Some(&admin_token), Value::Null).await?;
                require(field(&admin_session,"principal_id")? == field(&admin_identity,"principal_id")?,
                    "administrator session answer names another principal")?;
                let administration_resource = field(&admin_session,"administration_resource_id")?.to_owned();
                require(administration_resource == recorded_resource,
                    "administrator was told another resource than the confirmation recorded")?;
                let without_login = http.client.get(format!("{}/authority/session", http.base))
                    .header("x-hsk-channel-binding-token", http.channel)
                    .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
                    .send().await.map_err(|e| e.to_string())?;
                require(without_login.status() == reqwest::StatusCode::FORBIDDEN,
                    "a caller without a login was not refused")?;
                require(!without_login.text().await.map_err(|e| e.to_string())?.contains(&administration_resource),
                    "the refusal names the administration resource")?;
                let member_name = "MT004 enrolled distinct Member";
                eprintln!("MT172_ROW3 member_issue");
                let issued = http.request(Method::POST, "/authority/member-enrollments", Some(&admin_token), json!({
                    "request_id":Uuid::now_v7(),"account_name":member_name,"workspace_id":workspace_id,
                    "administrator_resource":administration_resource,"current_password":password
                })).await?;
                let operation = field(&issued,"operation_id")
                    .inspect_err(|_| eprintln!("MT172_ROW3 member_issue_invalid_operation_id"))?;
                let member_password = "isolated actual enrolled Member password";
                eprintln!("MT172_ROW3 member_redeem");
                http.request(Method::POST, &format!("/authority/member-enrollments/{operation}/redeem"), None,
                    json!({"invitation_secret":field(&issued,"invitation_secret")?,"password":member_password})).await?;
                eprintln!("MT172_ROW3 member_login");
                let credential = http.request(Method::POST, "/authority/login", None,
                    json!({"account_name":member_name,"password":member_password})).await?;
                eprintln!("MT172_ROW3 member_exchange");
                let (member_token, member_identity) = http.exchange(credential, &mut tokens).await?;
                // Another account: the enrolled member signs in, but learns nothing about the administration.
                let member_session = http.request(Method::GET, "/authority/session", Some(&member_token), Value::Null).await?;
                require(field(&member_session,"account_id")? == field(&member_identity,"account_id")?
                    && field(&member_session,"account_id")? != field(&admin_session,"account_id")?
                    && !member_session.to_string().contains(&administration_resource)
                    && member_session.get("administration_resource_id").is_none(),
                    "the Member session was told the administration resource")?;
                eprintln!("MT172_ROW3 member_workspace");
                // A new workspace id of the test. `give_member_access` says which rows it gets and why this is no request.
                eprintln!("MT172_ROW3 member_append");
                member_tx.send(Session { token: member_token, identity: member_identity,
                    workspace: Uuid::now_v7().to_string() }).map_err(|_| "activated Member consumer unavailable".to_owned())?;
                result_rx.await.map_err(|e| e.to_string())?
            })).catch_unwind().await,
            };
            match &case {
                Err(_) => eprintln!("MT172_ROW3 case_panic"),
                Ok(Err(_)) => eprintln!("MT172_ROW3 deadline_elapsed"),
                Ok(Ok(Err(_))) => eprintln!("MT172_ROW3 case_error"),
                Ok(Ok(Ok(()))) => eprintln!("MT172_ROW3 case_ok"),
            }
            // Session/vault cleanup runs before the production owner is asked to retire.
            let mut cleanup = Vec::new();
            for token in tokens.iter().rev() {
                eprintln!("MT172_ROW3 logout");
                if let Err(error) = http.request(reqwest::Method::POST, "/authority/logout", Some(token), Value::Null).await {
                    cleanup.push(error);
                } else {
                    eprintln!("MT172_ROW3 verify_logout");
                    match http.client.get(format!("{}/authority/session", http.base))
                        .header("x-hsk-channel-binding-token", http.channel)
                        .header("x-hsk-session-token", token)
                        .timeout(deadline.saturating_duration_since(tokio::time::Instant::now())).send().await {
                        Ok(response) if response.status() == reqwest::StatusCode::FORBIDDEN => {},
                        Ok(_) => cleanup.push("logged-out cross-account session remained readable".into()),
                        Err(error) => cleanup.push(error.to_string()),
                    }
                }
            }
            if cleanup.is_empty() {
                eprintln!("MT172_ROW3 logout_complete");
            } else {
                eprintln!("MT172_ROW3 logout_error");
            }
            eprintln!("MT172_ROW3 shutdown");
            // The case and its logouts keep their 180 s. A failed shutdown may take 210 s until it gives its reason,
            // so it has a limit of its own; missing that limit is still a failure.
            let shutdown_deadline = tokio::time::Instant::now() + Duration::from_secs(240);
            let shutdown = runtime.shutdown_at(shutdown_deadline).await;
            match &shutdown {
                Ok(()) => eprintln!("MT172_ROW3 shutdown_ok"),
                Err(error) => {
                    eprintln!("MT172_ROW3 shutdown_error");
                    // The owner may prefix its retirement reason with arbitrary consumer errors.
                    if error.ends_with("member enrollment retirement remains unproven; backend owner retained") {
                        eprintln!("MT172_ROW3 shutdown_enrollment_unsettled");
                    } else if error.ends_with("member enrollment retirement missed its deadline; backend owner retained") {
                        eprintln!("MT172_ROW3 shutdown_enrollment_deadline");
                    } else if error.ends_with("production runtime retirement failed") {
                        eprintln!("MT172_ROW3 shutdown_runtime_unsettled");
                    } else if error.ends_with("embedded SurrealDB store did not close cleanly at shutdown") {
                        eprintln!("MT172_ROW3 shutdown_storage_unsettled");
                    } else if error == "account HTTP drain timed out" {
                        eprintln!("MT172_ROW3 shutdown_http_drain_timeout");
                    } else if error == "backend shutdown missed the caller deadline; owner retained" {
                        eprintln!("MT172_ROW3 shutdown_caller_deadline");
                    } else {
                        eprintln!("MT172_ROW3 shutdown_other");
                    }
                    if runtime.retirement_settled() {
                        eprintln!("MT172_ROW3 shutdown_owner_settled");
                    } else {
                        eprintln!("MT172_ROW3 shutdown_owner_unsettled");
                    }
                }
            }
            if shutdown.is_err() || !runtime.retirement_settled() {
                // Keep this exact owner and LocalSet alive; timeout/error never proves retirement.
                eprintln!("MT172_ROW3 join_retained_owner");
                if let Err(error) = runtime.join_retained_owner().await { cleanup.push(error); }
            }
            eprintln!("MT172_ROW3 owner_wait_returned");
            if let Err(error) = shutdown { cleanup.push(error); }
            if !runtime.retirement_settled() {
                eprintln!("cross-account proof retirement remains UNKNOWN; retaining the exact runtime, LocalSet and owned store");
                std::future::pending::<()>().await;
                unreachable!("unsettled production custody cannot be dropped");
            }
            if let Err(error) = vault.finish_after_close() { cleanup.push(error); }
            if let Some(primary) = consumer.panic.borrow_mut().take() {
                std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
                    primary: Some(primary), cleanup: if cleanup.is_empty() { None } else { Some(Box::new(cleanup)) },
                }));
            }
            match case {
                Err(primary) => std::panic::resume_unwind(Box::new(PromotionFixtureFailure {
                    primary: Some(primary), cleanup: if cleanup.is_empty() { None } else { Some(Box::new(cleanup)) },
                })),
                Ok(Err(error)) => Err(format!("cross-account proof deadline elapsed; operation settlement UNKNOWN: {error}; cleanup={cleanup:?}")),
                Ok(Ok(result)) => {
                    if cleanup.is_empty() { result } else { Err(format!("case={result:?}; cleanup={cleanup:?}")) }
                }
            }
        }).await
    }
}
