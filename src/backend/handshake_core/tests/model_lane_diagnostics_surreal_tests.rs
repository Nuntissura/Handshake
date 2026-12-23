//! WP-1 diagnostics projection, HBR posture, and exact-scope proof over embedded SurrealDB.

mod account_session_support;
mod surreal_test_store_support;

use handshake_core::storage::surreal::{
    RowFilter, SurrealStorage, TestFieldMutation, TestMutationValue,
};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneAuthorityTestCorruption, ModelLaneDiagnosticTier, ModelLaneDiagnosticTierState,
    ModelLaneError, ModelLaneResult, ModelLaneStore, NewModelLaneDiagnosticTierStatus,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceAccessLifecycleRegistry, ResourceScope, WorkspaceScopeRef,
};
use handshake_core::test_harness::crdt_workspace::{
    build_surreal_admissible_crdt_posture_authenticated, AuthenticatedModelLaneFixture,
    diagnostics_owner::{self, open_owner, owner_request, resource_scope, OwnerSessions},
    AuthenticatedModelLaneTestOperation,
    SurrealAdmissibleCrdtPosture,
};
use serde_json::json;
use surreal_test_store_support::IsolatedSurrealTestStore;

/// Authenticated diagnostics harness (MT-172 batch-13, CX-VERIFY-004). Current contract:
/// `ModelLaneStore::record_run` / `record_lane` / `record_message` require the original
/// authenticated Workspace Create record-user operation (swarm_orchestration/model_lane.rs
/// record_run: "ModelLane source creation requires its original authenticated Create operation"),
/// CRDT producers run under the authenticated RichDocument Update operation, and a store built
/// with the legacy `new_scoped` constructor stays fail-closed on lifecycle. Authority and the
/// rich document come from the canonical shared fixture
/// `test_harness::crdt_workspace::AuthenticatedModelLaneFixture` (real Owner session, real
/// workspace and document producers, module schemas, active lifecycle). Writes run under
/// Create, reads under Read; the posture comes from
/// `build_surreal_admissible_crdt_posture_authenticated`.
struct Harness {
    storage: SurrealStorage,
    exact: ExactResourceScopeAttribution,
    store: ModelLaneStore,
    posture: SurrealAdmissibleCrdtPosture,
    lifecycle: ResourceAccessLifecycleRegistry,
    create: AuthenticatedModelLaneTestOperation,
    read: AuthenticatedModelLaneTestOperation,
    document_update: AuthenticatedModelLaneTestOperation,
    document_id: String,
    fixture: AuthenticatedModelLaneFixture,
}

impl Harness {
    async fn create(label: &str, fixture: AuthenticatedModelLaneFixture) -> Self {
        Self::create_with_model(label, fixture, "model://local/mt018", None).await
    }

    async fn create_with_model(
        label: &str,
        fixture: AuthenticatedModelLaneFixture,
        model_id: &str,
        catalog: Option<Arc<handshake_core::model_runtime::ModelCatalog>>,
    ) -> Self {
        let storage = fixture.storage.clone();
        let document_id = fixture
            .create_document(&format!("Diagnostics {label}"))
            .await
            .expect("canonical rich document and creator grant");
        let exact = fixture.identity.exact.clone();
        let mut store = fixture.store();
        if let Some(catalog) = catalog {
            store = store.with_model_catalog(catalog);
        }
        let create = fixture.workspace_create().await.expect("authorize canonical workspace Create");
        let read = fixture.workspace_read().await.expect("authorize canonical workspace Read");
        let document_update = fixture
            .document_update(&document_id)
            .await
            .expect("authorize canonical document Update");
        let posture = build_surreal_admissible_crdt_posture_authenticated(
            &store,
            exact.workspace_id.as_str(),
            &format!("diagnostics-{label}"),
            model_id,
            &document_id,
            &create,
            &document_update,
        )
        .await
        .expect("seed canonical diagnostics run and lane");
        create
            .run(store.record_message(posture.message.clone()))
            .await
            .expect("record canonical diagnostics message");
        Self {
            storage,
            exact,
            store,
            posture,
            lifecycle: fixture.lifecycle.clone(),
            create,
            read,
            document_update,
            document_id,
            fixture,
        }
    }

    /// A store for this harness's exact scope on the same active lifecycle registry.
    fn scoped_store(&self) -> ModelLaneStore {
        ModelLaneStore::new_scoped_with_lifecycle(
            self.storage.clone(),
            resource_scope(&self.exact),
            self.lifecycle.clone(),
        )
    }

    async fn diagnostics<T>(
        &self,
        projection: impl std::future::Future<Output = ModelLaneResult<T>>,
    ) -> ModelLaneResult<T> {
        self.fixture
            .workspace_diagnostics_read()
            .await?
            .run_with_configured_registry(self.fixture.capabilities.clone(), projection)
            .await
    }
}

fn diagnostic_state(
    storage: &SurrealStorage,
    llm_client: Arc<dyn handshake_core::llm::LlmClient>,
) -> handshake_core::AppState {
    let recorder = Arc::new(NoopRecorder);
    handshake_core::AppState {
        storage: Arc::new(handshake_core::storage::surreal::SurrealDatabase::new(
            storage.clone(),
        )),
        surreal: storage.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder,
        llm_client,
        capability_registry: Arc::new(handshake_core::capabilities::CapabilityRegistry::new()),
        session_registry: Arc::new(handshake_core::workflows::SessionRegistry::new(
            handshake_core::workflows::SessionSchedulerConfig::default(),
        )),
    }
}

fn owner_state(storage: &SurrealStorage) -> handshake_core::AppState {
    diagnostic_state(
        storage,
        Arc::new(handshake_core::llm::InMemoryLlmClient::new(
            "diagnostics-owner".into(),
        )),
    )
}

async fn assert_owner_routes(harness: &Harness, channel: &str) {
    use handshake_core::api::{account_scope::ProductLocalResourceScope, diagnostics, workspaces};
    let state = owner_state(&harness.storage);
    let session = Some(harness.fixture.identity.session_token.as_str());
    let routes = |exact| {
        diagnostics::routes(state.clone()).layer(Extension(
            ProductLocalResourceScope::from_exact(exact).unwrap(),
        ))
    };
    let app = routes(harness.exact.clone());
    let latest = "/swarm/model-lanes/diagnostics/latest";
    let by_id = format!("/swarm/model-lanes/diagnostics/{}", harness.posture.run_id);
    owner_request(&app, latest, channel, None, None, StatusCode::FORBIDDEN).await;
    owner_request(
        &app,
        latest,
        &"a".repeat(64),
        session,
        None,
        StatusCode::FORBIDDEN,
    )
    .await;
    let ordinary = owner_request(
        &workspaces::routes(state.clone()),
        "/workspaces",
        channel,
        session,
        Some(json!({"name":"no-diagnostics-grant"})),
        StatusCode::CREATED,
    )
    .await;
    let mut ungranted = harness.exact.clone();
    ungranted.workspace_id = WorkspaceScopeRef::new(ordinary["id"].as_str().unwrap()).unwrap();
    let no_grant = routes(ungranted);
    for uri in [latest, by_id.as_str()] {
        owner_request(
            &no_grant,
            uri,
            channel,
            session,
            None,
            StatusCode::FORBIDDEN,
        )
        .await;
        let projection = owner_request(&app, uri, channel, session, None, StatusCode::OK).await;
        assert_eq!(projection["run"]["run_id"], harness.posture.run_id);
        assert_eq!(projection["diagnostic_tiers"].as_array().unwrap().len(), 3);
        let text = projection.to_string();
        let identity = &harness.fixture.identity;
        for raw in [
            &identity.account_id,
            &identity.principal_id,
            &identity.session_id,
            &identity.access_space_id,
            &identity.workspace_id,
        ] {
            assert!(
                !text.contains(raw),
                "public projection must redact scope identifiers"
            );
        }
    }
}

async fn with_owner(
    label: &str,
    check: impl std::ops::AsyncFnOnce(Harness, &mut IsolatedSurrealTestStore, &str),
) {
    with_owner_sessions(label, async move |fixture, isolated, channel, _sessions| {
        let harness = Box::pin(Harness::create(label, fixture)).await;
        Box::pin(check(harness, isolated, channel)).await;
    })
    .await;
}

async fn with_owner_sessions(
    label: &str,
    check: impl std::ops::AsyncFnOnce(
        AuthenticatedModelLaneFixture,
        &mut IsolatedSurrealTestStore,
        &str,
        &mut OwnerSessions,
    ),
) {
    let _lock = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel = binding.token();
    diagnostics_owner::with_owner_sessions(
        label,
        channel,
        async |storage: &SurrealStorage| owner_state(storage),
        check,
    )
    .await;
}

fn anchor_catalog(
    model_id: handshake_core::model_runtime::ModelId,
    sha: [u8; 32],
    loaded: bool,
) -> std::sync::Arc<handshake_core::model_runtime::ModelCatalog> {
    let mut registry = handshake_core::model_runtime::ModelRegistry::default();
    registry
        .register(handshake_core::model_runtime::ModelRegistration {
            model_id: model_id.clone(),
            artifact_path: "models/diagnostics-fixture.gguf".into(),
            sha256: sha,
            runtime_binding: handshake_core::model_runtime::RuntimeBinding::LlamaCpp,
            declared_capabilities: handshake_core::model_runtime::ModelCapabilities::default(),
            base_model_tag: handshake_core::model_runtime::BaseModelTag::new(
                "diagnostics-catalog-fixture",
            ),
            registered_at_utc: chrono::Utc::now(),
            registered_by: handshake_core::model_runtime::OperatorId::new("diagnostics-fixture"),
            provider: handshake_core::model_runtime::ProviderKind::Local,
        })
        .unwrap();
    if loaded {
        registry.mark_loaded(model_id).unwrap();
    }
    handshake_core::model_runtime::ModelCatalog::from_registry(std::sync::Arc::new(registry))
}

/// The values that a launch gives its lane: worker, process and lease times.
fn start_worker(
    lane: &mut handshake_core::swarm_orchestration::model_lane::NewModelLane,
    planned_model: &handshake_core::model_runtime::ModelId,
    instance: u32,
) {
    let session = format!("swarm-session:{planned_model}#{instance}");
    let locus = lane.locus_binding.as_mut().expect("lane locus");
    locus.session_id = session.clone();
    locus.model_session_id = session.clone();
    lane.session_id = session.clone();
    lane.model_session_id = session;
    let process = format!("process-ledger://{}", uuid::Uuid::now_v7());
    lane.process_ownership_ref = Some(process.clone());
    lane.last_runtime_status_ref = Some(process);
    let now = chrono::Utc::now();
    lane.heartbeat_at_utc = Some(now.to_rfc3339());
    lane.lease_expires_at_utc = Some((now + chrono::Duration::minutes(5)).to_rfc3339());
    lane.reclaim_after_utc = Some((now + chrono::Duration::minutes(6)).to_rfc3339());
}

async fn assert_original_lane_anchor(
    storage: &SurrealStorage,
    exact: &ExactResourceScopeAttribution,
    lane_id: &str,
    anchor: Option<&str>,
) {
    use surrealdb::types::SurrealValue;
    #[derive(SurrealValue)]
    struct ReadScope {
        lane_id: String,
        owner_account_id: String,
        actor_principal_id: String,
        authenticated_session_id: String,
        access_space_id: String,
        workspace_id: String,
    }
    #[derive(SurrealValue)]
    struct Row {
        record_json: String,
        event_id: String,
        event_seq: i64,
        event_payload_json: String,
        event_sequence: i64,
    }
    let bindings = ReadScope {
        lane_id: lane_id.into(),
        owner_account_id: exact.owner_account_id.to_string(),
        actor_principal_id: exact.actor_principal_id.to_string(),
        authenticated_session_id: exact.authenticated_session_id.to_string(),
        access_space_id: exact.access_space_id.to_string(),
        workspace_id: exact.workspace_id.to_string(),
    };
    let rows = storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database.query_values::<Row, _>(
                    "SELECT record_json, event_id, event_seq, event_ledger_event_id.payload.event_payload_json AS event_payload_json, event_ledger_event_id.event_sequence AS event_sequence FROM model_lane_authority WHERE record_kind = 'lane' AND aggregate_id = $lane_id AND owner_account_id = $owner_account_id AND actor_principal_id = $actor_principal_id AND authenticated_session_id = $authenticated_session_id AND access_space_id = $access_space_id AND workspace_id = $workspace_id;",
                    bindings,
                ).await
            })
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert!(!row.event_id.is_empty());
    assert_eq!(row.event_seq, row.event_sequence);
    let lane: serde_json::Value = serde_json::from_str(&row.record_json).unwrap();
    let event: serde_json::Value = serde_json::from_str(&row.event_payload_json).unwrap();
    assert_eq!(lane["model_stable_anchor"].as_str(), anchor);
    assert_eq!(event["record"]["model_stable_anchor"].as_str(), anchor);
    assert_eq!(event["record"]["lane_id"], lane_id);
}

#[tokio::test]
async fn diagnostics_require_complete_hbr_posture_and_project_canonical_receipts() {
    with_owner("hbr", check_hbr).await;
}

async fn check_hbr(harness: Harness, isolated: &mut IsolatedSurrealTestStore, channel: &str) {
    harness
        .create
        .run(harness.store.record_diagnostic_tier_status(tier_status(
            &harness.posture,
            ModelLaneDiagnosticTier::FlightRecorder,
        )))
        .await
        .expect("record FlightRecorder tier");
    let flight_only = harness
        .diagnostics(
            harness
                .store
                .diagnostics_projection(&harness.posture.run_id),
        )
        .await
        .expect_err("FlightRecorder-only posture must fail HBR-INT-009");
    assert!(
        flight_only.to_string().contains("internal_diagnostics")
            || flight_only.to_string().contains("palmistry")
    );

    for tier in [
        ModelLaneDiagnosticTier::InternalDiagnostics,
        ModelLaneDiagnosticTier::Palmistry,
    ] {
        harness
            .create
            .run(harness.store.record_diagnostic_tier_status(tier_status(&harness.posture, tier)))
            .await
            .expect("complete HBR tier posture");
    }
    let projection = harness
        .diagnostics(
            harness
                .store
                .diagnostics_projection(&harness.posture.run_id),
        )
        .await
        .expect("project canonical diagnostics");
    assert_eq!(projection.run.run_id, harness.posture.run_id);
    assert_eq!(projection.diagnostic_tiers.len(), 3);
    assert!(
        harness
            .read
            .run_with_configured_registry(
                harness.fixture.capabilities.clone(),
                harness
                    .store
                    .diagnostics_projection(&harness.posture.run_id),
            )
            .await
            .is_err(),
        "source replay authority cannot admit diagnostics"
    );
    let diagnostics = harness
        .fixture
        .workspace_diagnostics_read()
        .await
        .expect("admitted diagnostics grant");
    assert!(
        matches!(
            diagnostics
                .run_with_configured_registry(
                    harness.fixture.capabilities.clone(),
                    harness.store.replay_run(&harness.posture.run_id)
                )
                .await,
            Err(ModelLaneError::NotFound(_) | ModelLaneError::AuthorityDenied(_))
        ),
        "diagnostics authority cannot admit generic source replay"
    );
    drop(diagnostics);
    Box::pin(assert_owner_routes(&harness, channel)).await;
    assert_eq!(
        harness
            .diagnostics(harness.store.latest_diagnostics_projection())
            .await
            .expect("resolve latest diagnostics inside owner scope"),
        projection
    );
    assert!(projection
        .diagnostic_tiers
        .iter()
        .all(|tier| tier.evidence_ref.starts_with("eventledger://")));
    let model_id = handshake_core::model_runtime::ModelId::new_v7();
    let catalog = anchor_catalog(model_id.clone(), [0x5a; 32], true);
    let bound = harness.scoped_store().with_model_catalog(catalog.clone());
    let legacy = harness
        .read
        .run(bound.replay_run(&harness.posture.run_id))
        .await
        .unwrap()
        .lanes
        .into_iter()
        .find(|lane| lane.lane_id == harness.posture.lane_id)
        .unwrap();
    harness.create.run(bound.record_lane(legacy.inner)).await.unwrap();
    assert_original_lane_anchor(
        &harness.storage,
        &harness.exact,
        &harness.posture.lane_id,
        None,
    )
    .await;
    let missing = harness
        .diagnostics(
            bound
                .diagnostics_projection_with_model_catalog(&harness.posture.run_id, Some(&catalog)),
        )
        .await
        .unwrap();
    let legacy_lane = missing
        .lanes
        .iter()
        .find(|lane| lane.lane_id == harness.posture.lane_id)
        .unwrap();
    assert!(legacy_lane.model_stable_anchor.is_none());
    assert_eq!(
        legacy_lane.model_display_name,
        handshake_core::model_runtime::UNKNOWN_MODEL_LABEL
    );
    assert!(legacy_lane
        .model_anchor_unavailable_reason
        .as_ref()
        .unwrap()
        .contains("persisted artifact"));

    let unknown = build_surreal_admissible_crdt_posture_authenticated(
        &bound,
        harness.exact.workspace_id.as_str(),
        "diagnostics-unknown-registered-origin",
        "model://local/mt018",
        &harness.document_id,
        &harness.create,
        &harness.document_update,
    )
    .await
    .unwrap();
    assert_original_lane_anchor(&harness.storage, &harness.exact, &unknown.lane_id, None).await;

    let registered = build_surreal_admissible_crdt_posture_authenticated(
        &bound,
        harness.exact.workspace_id.as_str(),
        "diagnostics-original-anchor",
        &model_id.to_string(),
        &harness.document_id,
        &harness.create,
        &harness.document_update,
    )
    .await
    .unwrap();
    harness
        .create
        .run(bound.record_message(registered.message.clone()))
        .await
        .unwrap();
    for tier in [
        ModelLaneDiagnosticTier::FlightRecorder,
        ModelLaneDiagnosticTier::InternalDiagnostics,
        ModelLaneDiagnosticTier::Palmistry,
    ] {
        harness
            .create
            .run(bound.record_diagnostic_tier_status(tier_status(&registered, tier)))
            .await
            .unwrap();
    }
    assert_original_lane_anchor(
        &harness.storage,
        &harness.exact,
        &registered.lane_id,
        Some(&"5a".repeat(32)),
    )
    .await;
    let replay = harness.read.run(bound.replay_run(&registered.run_id)).await.unwrap();
    let lane = replay
        .lanes
        .into_iter()
        .find(|lane| lane.lane_id == registered.lane_id)
        .unwrap();
    let retried = harness.create.run(bound.record_lane(lane.inner.clone())).await.unwrap();
    assert_eq!(retried.event_ledger_event_id, lane.event_ledger_event_id);
    let different_id = handshake_core::model_runtime::ModelId::new_v7();
    assert_ne!(different_id.to_string(), model_id.to_string());
    let reminted_catalog = anchor_catalog(different_id, [0x5a; 32], true);
    for current in [&catalog, &reminted_catalog] {
        let projected = harness
            .diagnostics(
                bound.diagnostics_projection_with_model_catalog(&registered.run_id, Some(current)),
            )
            .await
            .unwrap();
        let projected_lane = projected
            .lanes
            .iter()
            .find(|item| item.lane_id == registered.lane_id)
            .unwrap();
        assert_eq!(
            projected_lane.model_stable_anchor.as_deref(),
            Some("5a".repeat(32).as_str())
        );
        assert_eq!(
            projected_lane.model_display_name,
            "diagnostics-catalog-fixture"
        );
        assert!(projected_lane.model_anchor_unavailable_reason.is_none());
    }
    let unloaded = anchor_catalog(model_id.clone(), [0x5a; 32], false);
    let deleted = handshake_core::model_runtime::ModelCatalog::from_registry(std::sync::Arc::new(
        handshake_core::model_runtime::ModelRegistry::default(),
    ));
    for current in [Some(unloaded.as_ref()), Some(deleted.as_ref()), None] {
        let projected = harness
            .diagnostics(
                bound.diagnostics_projection_with_model_catalog(&registered.run_id, current),
            )
            .await
            .unwrap();
        let projected_lane = projected
            .lanes
            .iter()
            .find(|item| item.lane_id == registered.lane_id)
            .unwrap();
        assert_eq!(
            projected_lane.model_display_name,
            handshake_core::model_runtime::UNKNOWN_MODEL_LABEL
        );
        assert!(projected_lane.model_anchor_unavailable_reason.is_some());
        assert_eq!(
            projected_lane.model_stable_anchor.as_deref(),
            Some("5a".repeat(32).as_str())
        );
    }
    let drifted = harness
        .scoped_store()
        .with_model_catalog(anchor_catalog(model_id, [0x6b; 32], true));
    assert!(matches!(
        harness.create.run(drifted.record_lane(lane.inner.clone())).await,
        Err(ModelLaneError::IdempotencyConflict(_))
    ));
    let mut changed_model = lane.inner.clone();
    changed_model.model_id = Some(handshake_core::model_runtime::ModelId::new_v7().to_string());
    assert!(matches!(
        harness.create.run(bound.record_lane(changed_model)).await,
        Err(ModelLaneError::IdempotencyConflict(_))
    ));
    harness
        .create
        .run(bound.record_lane_terminal_status(
            &registered.lane_id,
            handshake_core::swarm_orchestration::model_lane::ModelLaneStatus::Failed,
            "anchor-restart-proof",
        ))
        .await
        .unwrap();
    assert_original_lane_anchor(
        &harness.storage,
        &harness.exact,
        &registered.lane_id,
        Some(&"5a".repeat(32)),
    )
    .await;
    // A lane as a launch stores it: the worker of the planned model, and the id of its load as model.
    let load = |catalog_sha: [u8; 32]| {
        let id = handshake_core::model_runtime::ModelId::new_v7();
        (id.clone(), harness.scoped_store().with_model_catalog(anchor_catalog(id, catalog_sha, true)))
    };
    let (first_load, first_store) = load([0x5a; 32]);
    let mut launched_run = replay.run.inner.clone();
    launched_run.run_id = "run-anchor-restart".into();
    launched_run.lane_ids = vec!["lane-anchor-restart".into()];
    launched_run.idempotency_key = "run-anchor-restart".into();
    harness.create.run(first_store.record_run(launched_run.clone())).await.unwrap();
    let mut launched = lane.inner;
    launched.run_id = launched_run.run_id;
    launched.lane_id = "lane-anchor-restart".into();
    launched.lane_span_id = "span-lane-anchor-restart".into();
    launched.model_id = Some(first_load.to_string());
    let planned = handshake_core::model_runtime::ModelId::new_v7();
    start_worker(&mut launched, &planned, 1);
    harness.create.run(first_store.record_lane(launched.clone())).await.unwrap();
    harness
        .create
        .run(first_store.record_lane_terminal_status(
            &launched.lane_id,
            handshake_core::swarm_orchestration::model_lane::ModelLaneStatus::Failed,
            "anchor-restart-proof",
        ))
        .await
        .unwrap();
    let mut restart = launched.clone();
    restart.restart_generation += 1;
    start_worker(&mut restart, &planned, 2);
    let (other_load, other_store) = load([0x6b; 32]);
    restart.model_id = Some(other_load.to_string());
    assert!(matches!(
        harness.create.run(other_store.record_lane(restart.clone())).await,
        Err(ModelLaneError::IdempotencyConflict(_))
    ), "a load of another artifact");
    let (second_load, second_store) = load([0x5a; 32]);
    restart.model_id = Some(second_load.to_string());
    let restarted = harness.create.run(second_store.record_lane(restart.clone())).await.unwrap();
    assert_eq!(restarted.inner, restart);
    assert_original_lane_anchor(
        &harness.storage,
        &harness.exact,
        &launched.lane_id,
        Some(&"5a".repeat(32)),
    )
    .await;
    drop((first_store, other_store, second_store));
    for (kind, binding, provider) in [
        ("human_operator", "human", "human"),
        ("cloud_model", "cloud", "openai"),
    ] {
        let (label, reason) =
            handshake_core::swarm_orchestration::model_lane::diagnostics_model_identity_label(
                kind,
                binding,
                provider,
                Some("unchanged-provider-id"),
                None,
                Some(&catalog),
            );
        assert!(label.contains("unchanged-provider-id"));
        assert!(reason.is_none());
    }
    let original_lane = harness
        .read
        .run(bound.replay_run(&registered.run_id))
        .await
        .unwrap()
        .lanes
        .into_iter()
        .find(|item| item.lane_id == registered.lane_id)
        .unwrap();
    drop(drifted);
    drop(bound);
    let Harness {
        storage,
        store,
        exact,
        posture,
        lifecycle: _,
        create,
        read,
        document_update,
        document_id: _,
        fixture,
    } = harness;
    let identity = fixture.identity.clone();
    let original_scope_path = isolated.scope_path().to_owned();
    let original_marker_path = isolated.owner_marker_path_for_proof().to_owned();
    let original_marker = std::fs::read(&original_marker_path).unwrap();
    let original_config = storage.config().clone();
    drop(store);
    drop(create);
    drop(read);
    drop(document_update);
    drop(fixture);
    drop(storage);
    isolated
        .reopen()
        .await
        .expect("same owner closes and reopens exact storage config");
    assert_eq!(isolated.scope_path(), original_scope_path);
    assert_eq!(isolated.owner_marker_path_for_proof(), original_marker_path);
    assert_eq!(
        std::fs::read(&original_marker_path).unwrap(),
        original_marker
    );
    let reopened_storage = isolated.storage().clone();
    assert_eq!(reopened_storage.config(), &original_config);
    // The canonical fixture re-attaches the same authenticated tuple to the reopened storage
    // (module schemas reconciled, tuple re-registered ACTIVE); the new Read re-reads the grants.
    let reopened_fixture = AuthenticatedModelLaneFixture::attach(identity, &reopened_storage)
        .await
        .expect("canonical authenticated fixture on the reopened storage");
    let reopened_read = reopened_fixture
        .workspace_read()
        .await
        .expect("reauthorize canonical workspace Read after reopen");
    let reopened = ModelLaneStore::new_scoped_with_lifecycle(
        reopened_storage.clone(),
        resource_scope(&exact),
        // The reopened storage owns a new lifecycle registry; the diagnostics read refuses the old one.
        reopened_fixture.lifecycle.clone(),
    )
    .with_model_catalog(reminted_catalog.clone());
    assert_original_lane_anchor(
        &reopened_storage,
        &exact,
        &registered.lane_id,
        Some(&"5a".repeat(32)),
    )
    .await;
    assert_original_lane_anchor(&reopened_storage, &exact, &posture.lane_id, None).await;
    let reopened_lane = reopened_read
        .run(reopened.replay_run(&registered.run_id))
        .await
        .unwrap()
        .lanes
        .into_iter()
        .find(|item| item.lane_id == registered.lane_id)
        .unwrap();
    assert_eq!(reopened_lane.inner, original_lane.inner);
    assert_eq!(
        reopened_lane.event_ledger_event_id,
        original_lane.event_ledger_event_id
    );
    assert_eq!(
        reopened_lane.event_ledger_seq,
        original_lane.event_ledger_seq
    );
    let reopened_projection = reopened_fixture
        .workspace_diagnostics_read()
        .await
        .expect("reauthorize diagnostics after reopen")
        .run_with_configured_registry(
            reopened_fixture.capabilities.clone(),
            reopened.diagnostics_projection_with_model_catalog(
                &registered.run_id,
                Some(&reminted_catalog),
            ),
        )
        .await
        .unwrap();
    let reopened_projected_lane = reopened_projection
        .lanes
        .iter()
        .find(|item| item.lane_id == registered.lane_id)
        .unwrap();
    assert_eq!(
        reopened_projected_lane.model_stable_anchor.as_deref(),
        Some("5a".repeat(32).as_str())
    );
    assert_eq!(
        reopened_projected_lane.model_display_name,
        "diagnostics-catalog-fixture"
    );
    assert_eq!(
        reopened_lane.model_id, original_lane.model_id,
        "reopen retains original model UUID despite new catalog UUID"
    );
    // One field of the scope differs. The owner has just read the run and its diagnostics by id; its latest
    // diagnostics are not read again after the reopen.
    let foreign_read = reopened_fixture
        .workspace_diagnostics_read()
        .await
        .expect("diagnostics grant for the foreign reads");
    for (field, foreign_exact) in ["owner", "actor", "session", "access space", "workspace"]
        .into_iter()
        .zip(one_field_mismatches(&exact))
    {
        let foreign = reopened_fixture
            .store_for(resource_scope(&foreign_exact))
            .expect("store of a foreign scope on the reopened database");
        for (what, answer) in [
            (
                "by id",
                foreign_read
                    .run_with_configured_registry(
                        reopened_fixture.capabilities.clone(),
                        foreign.diagnostics_projection(&registered.run_id),
                    )
                    .await,
            ),
            (
                "latest",
                foreign_read
                    .run_with_configured_registry(
                        reopened_fixture.capabilities.clone(),
                        foreign.latest_diagnostics_projection(),
                    )
                    .await,
            ),
        ] {
            assert!(
                matches!(&answer, Err(ModelLaneError::NotFound(_))),
                "another {field} reads nothing after the reopen, {what}: {answer:?}"
            );
        }
    }
    drop(foreign_read);
    drop(reopened);
    drop(reopened_read);
    drop(reopened_fixture);
    drop(reopened_storage);
}

#[tokio::test]
async fn diagnostics_by_id_and_latest_are_absent_shaped_for_every_foreign_scope_field() {
    with_owner("owner-filter", check_foreign_scopes).await;
}

async fn check_foreign_scopes(
    harness: Harness,
    _isolated: &mut IsolatedSurrealTestStore,
    _channel: &str,
) {
    for tier in [
        ModelLaneDiagnosticTier::FlightRecorder,
        ModelLaneDiagnosticTier::InternalDiagnostics,
        ModelLaneDiagnosticTier::Palmistry,
    ] {
        harness
            .create
            .run(
                harness
                    .store
                    .record_diagnostic_tier_status(tier_status(&harness.posture, tier)),
            )
            .await
            .expect("record complete owner diagnostics");
    }
    let owner_projection = harness
        .diagnostics(
            harness
                .store
                .diagnostics_projection(&harness.posture.run_id),
        )
        .await
        .expect("positive owner projection");
    let owner_receipts = harness
        .store
        .test_scoped_authority_receipts(&harness.posture.run_id, 128)
        .await
        .expect("owner authority watermark");

    for foreign_exact in one_field_mismatches(&harness.exact) {
        let foreign = harness
            .fixture
            .store_for(resource_scope(&foreign_exact))
            .unwrap();
        assert!(matches!(
            harness
                .diagnostics(foreign.diagnostics_projection(&harness.posture.run_id))
                .await,
            Err(ModelLaneError::NotFound(_))
        ));
        assert!(matches!(
            harness
                .diagnostics(foreign.latest_diagnostics_projection())
                .await,
            Err(ModelLaneError::NotFound(_))
        ));
    }
    assert_eq!(
        harness
            .diagnostics(
                harness
                    .store
                    .diagnostics_projection(&harness.posture.run_id)
            )
            .await
            .expect("owner projection remains available"),
        owner_projection
    );
    assert_eq!(
        harness
            .store
            .test_scoped_authority_receipts(&harness.posture.run_id, 128)
            .await
            .expect("foreign denials are non-mutating"),
        owner_receipts
    );
}

#[tokio::test]
async fn diagnostics_projection_rejects_tampered_projection_event_link() {
    with_owner("tamper", check_tamper).await;
}

async fn check_tamper(harness: Harness, _isolated: &mut IsolatedSurrealTestStore, _channel: &str) {
    let mut records = Vec::new();
    for tier in [
        ModelLaneDiagnosticTier::FlightRecorder,
        ModelLaneDiagnosticTier::InternalDiagnostics,
        ModelLaneDiagnosticTier::Palmistry,
    ] {
        records.push(
            harness
                .create
                .run(
                    harness
                        .store
                        .record_diagnostic_tier_status(tier_status(&harness.posture, tier)),
                )
                .await
                .expect("record canonical diagnostic tier"),
        );
    }
    harness
        .diagnostics(
            harness
                .store
                .diagnostics_projection(&harness.posture.run_id),
        )
        .await
        .expect("positive projection before corruption");

    // Each ledger column of the row is changed alone, as the store owner. The table permission hides the row then, and
    // the read refuses the run because the receipt of the tier is still there. Without that comparison the answer is
    // that the tier is missing. This does not prove that a row whose content differs from its receipt is refused.
    let inspector = harness.storage.test_inspector();
    let table = inspector
        .table_selector("model_lane_authority")
        .await
        .expect("select the authority table");
    let columns = ["event_seq", "event_stream_version", "transaction_seq"];
    let field = |name: &str| table.field(name).expect("select the ledger column");
    let rows = inspector
        .project(
            &table,
            &columns.map(field),
            RowFilter::FieldEquals {
                field: field("aggregate_id"),
                value: records[1].diagnostic_status_id.as_str().into(),
            },
        )
        .await
        .expect("read the diagnostic tier row");
    let [row] = rows.as_slice() else {
        panic!("one diagnostic tier row: {rows:?}");
    };
    let record_id = row.record_id.key_string().expect("text key");
    for column in columns {
        let stored = row.values[column].as_i64().expect("ledger column");
        let set = async |value: i64| {
            harness
                .storage
                .test_mutator()
                .update_row(
                    &table,
                    record_id,
                    &[TestFieldMutation::new(field(column), TestMutationValue::i64(value))],
                )
                .await
                .expect("write the ledger column as the store owner");
        };
        let read = async || {
            harness
                .diagnostics(harness.store.diagnostics_projection(&harness.posture.run_id))
                .await
        };
        set(stored + 1).await;
        let refused = read().await;
        assert!(
            matches!(
                &refused,
                Err(ModelLaneError::IntegrityViolation(reason)) if *reason == format!(
                    "a recorded diagnostic tier of this run is not readable or damaged (run {})",
                    harness.posture.run_id
                )
            ),
            "{column}: {refused:?}"
        );
        set(stored).await;
        read()
            .await
            .unwrap_or_else(|error| panic!("{column}: the restored row is read again: {error}"));
    }

    harness
        .store
        .test_corrupt_scoped_authority(
            "diagnostic_tier",
            &records[1].diagnostic_status_id,
            ModelLaneAuthorityTestCorruption::ReceiptPayloadHash,
        )
        .await
        .expect("inject deterministic receipt corruption");
    assert!(harness
        .diagnostics(
            harness
                .store
                .diagnostics_projection(&harness.posture.run_id)
        )
        .await
        .is_err());
}

fn tier_status(
    posture: &SurrealAdmissibleCrdtPosture,
    tier: ModelLaneDiagnosticTier,
) -> NewModelLaneDiagnosticTierStatus {
    let tier_name = tier.as_str();
    NewModelLaneDiagnosticTierStatus {
        diagnostic_status_id: format!("diagnostic-{}-{tier_name}", posture.run_id),
        behavior_id: "HBR-INT-009".into(),
        run_id: posture.run_id.clone(),
        tier,
        state: ModelLaneDiagnosticTierState::Wired,
        reason: format!("{tier_name} is wired to canonical authority"),
        evidence_ref: format!("eventledger://diagnostics/{}/{tier_name}", posture.run_id),
        follow_up_ref: Some("usermanual://model-lane/diagnostics".into()),
        event_ledger_stream_id: posture.message.event_ledger_stream_id.clone(),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-008".into(),
        task_board_id: "task-board://wp-1".into(),
        owner_session: posture.message.owner_session.clone(),
        idempotency_key: format!("idem-diagnostic-{}-{tier_name}", posture.run_id),
        diagnostic_payload: json!({"tier": tier_name, "private": "diagnostic-secret"}),
    }
}

fn exact_scope(label: &str) -> ExactResourceScopeAttribution {
    ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::mint(),
        actor_principal_id: ActorPrincipalId::mint(),
        authenticated_session_id: AuthenticatedSessionRef::mint(),
        access_space_id: AccessSpaceRef::mint(),
        workspace_id: WorkspaceScopeRef::new(format!("workspace-diagnostics-{label}"))
            .expect("workspace"),
    }
}

fn one_field_mismatches(
    exact: &ExactResourceScopeAttribution,
) -> Vec<ExactResourceScopeAttribution> {
    let mut owner = exact.clone();
    owner.owner_account_id = OwnerAccountId::mint();
    let mut actor = exact.clone();
    actor.actor_principal_id = ActorPrincipalId::mint();
    let mut session = exact.clone();
    session.authenticated_session_id = AuthenticatedSessionRef::mint();
    let mut access = exact.clone();
    access.access_space_id = AccessSpaceRef::mint();
    let mut workspace = exact.clone();
    workspace.workspace_id =
        WorkspaceScopeRef::new("workspace-diagnostics-foreign").expect("workspace");
    vec![owner, actor, session, access, workspace]
}

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Extension,
};
use handshake_core::diagnostics::{DiagFilter, Diagnostic, DiagnosticsStore, ProblemGroup};
use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError,
};
use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Default)]
struct NoopRecorder;

#[async_trait]
impl FlightRecorder for NoopRecorder {
    async fn record_event(&self, _event: FlightRecorderEvent) -> Result<(), RecorderError> {
        Ok(())
    }

    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        Ok(0)
    }

    async fn list_events(
        &self,
        _filter: EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl DiagnosticsStore for NoopRecorder {
    async fn record_diagnostic(
        &self,
        _diag: Diagnostic,
    ) -> Result<(), handshake_core::storage::StorageError> {
        Ok(())
    }

    async fn list_problems(
        &self,
        _filter: DiagFilter,
    ) -> Result<Vec<ProblemGroup>, handshake_core::storage::StorageError> {
        Ok(Vec::new())
    }

    async fn get_diagnostic(
        &self,
        _id: Uuid,
    ) -> Result<Diagnostic, handshake_core::storage::StorageError> {
        Err(handshake_core::storage::StorageError::NotFound(
            "diagnostic",
        ))
    }

    async fn list_diagnostics(
        &self,
        _filter: DiagFilter,
    ) -> Result<Vec<Diagnostic>, handshake_core::storage::StorageError> {
        Ok(Vec::new())
    }
}

struct DiagnosticsCatalogGate {
    armed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    released: std::sync::Mutex<bool>,
    resume: std::sync::Condvar,
}

impl DiagnosticsCatalogGate {
    fn new() -> Self {
        Self {
            armed: std::sync::atomic::AtomicBool::new(false),
            entered: tokio::sync::Notify::new(),
            released: std::sync::Mutex::new(false),
            resume: std::sync::Condvar::new(),
        }
    }
}

struct DiagnosticsCatalogClient {
    inner: handshake_core::llm::InMemoryLlmClient,
    catalog: Arc<handshake_core::model_runtime::ModelCatalog>,
    calls: std::sync::atomic::AtomicUsize,
    gate: DiagnosticsCatalogGate,
}

#[async_trait]
impl handshake_core::llm::LlmClient for DiagnosticsCatalogClient {
    async fn completion(
        &self,
        request: handshake_core::llm::CompletionRequest,
    ) -> Result<handshake_core::llm::CompletionResponse, handshake_core::llm::LlmError> {
        handshake_core::llm::LlmClient::completion(&self.inner, request).await
    }
    fn profile(&self) -> &handshake_core::llm::ModelProfile {
        handshake_core::llm::LlmClient::profile(&self.inner)
    }
    fn model_catalog(&self) -> Option<Arc<handshake_core::model_runtime::ModelCatalog>> {
        use std::sync::atomic::Ordering;
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.gate.armed.swap(false, Ordering::SeqCst) {
            // This hook is reached inside the admitted handler, before its real store read.
            self.gate.entered.notify_one();
            let released = self.gate.released.lock().expect("catalog gate lock");
            let (released, deadline) = self
                .gate
                .resume
                .wait_timeout_while(released, std::time::Duration::from_secs(5), |released| {
                    !*released
                })
                .expect("bounded catalog gate");
            assert!(
                *released && !deadline.timed_out(),
                "fixture must release admitted store-read gate"
            );
        }
        Some(self.catalog.clone())
    }
}

fn mounted_diagnostics(
    state: &handshake_core::AppState,
    selection: ExactResourceScopeAttribution,
) -> axum::Router {
    handshake_core::api::diagnostics::routes(state.clone()).layer(Extension(
        handshake_core::api::account_scope::ProductLocalResourceScope::from_exact(selection)
            .expect("validated host workspace selection"),
    ))
}

async fn check_analyst_controls(
    harness: &Harness,
    state: &handshake_core::AppState,
    binding_token: &str,
) -> ExactResourceScopeAttribution {
    let token_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding_token.as_bytes()))
    };
    let key = format!("diagnostics-analyst-{}", Uuid::now_v7());
    let principal = harness
        .storage
        .provision_principal(
            &key,
            &key,
            "human_account",
            &key,
            "Analyst",
            &["diagnostics.read".to_owned()],
            &key,
            Some(&token_hash),
            std::time::Duration::from_secs(3600),
        )
        .await
        .expect("persist diagnostics Analyst session");
    let analyst_workspace = Uuid::now_v7().to_string();
    assert_ne!(analyst_workspace, harness.fixture.identity.workspace_id);
    let resource = harness
        .storage
        .register_workspace_resource(&principal.identity, &analyst_workspace)
        .await
        .expect("register distinct Analyst workspace");
    // All four identity dimensions come from the persisted session, never the host.
    let mut selection = harness.exact.clone();
    selection.workspace_id = WorkspaceScopeRef::new(analyst_workspace.clone()).unwrap();
    let app = mounted_diagnostics(state, selection);
    let send = |token: Option<String>,
                channel: Option<String>,
                owner: Option<String>,
                method: &str,
                uri: &str| {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header(account_session_support::SESSION_TOKEN_HEADER, token);
        }
        if let Some(channel) = channel {
            request = request.header(
                account_session_support::CHANNEL_BINDING_TOKEN_HEADER,
                channel,
            );
        }
        if let Some(owner) = owner {
            request = request.header("x-handshake-owner-account", owner);
        }
        app.clone()
            .oneshot(request.body(Body::empty()).expect("diagnostics request"))
    };
    let path = "/swarm/model-lanes/diagnostics/latest";
    for (token, channel) in [
        (None, None),
        (Some("malformed".into()), Some(binding_token.to_owned())),
        (None, Some(binding_token.to_owned())),
    ] {
        assert_eq!(
            send(token, channel, None, "GET", path)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    for (profile, delegated) in [("Analyst", "fs.read"), ("Operator", "diagnostics.read")] {
        let key = format!("diagnostics-negative-{profile}-{}", Uuid::now_v7());
        let negative = harness
            .storage
            .provision_principal(
                &key,
                &key,
                "human_account",
                &key,
                profile,
                &[delegated.to_owned()],
                &key,
                Some(&token_hash),
                std::time::Duration::from_secs(3600),
            )
            .await
            .expect("persist exact negative authority principal");
        let workspace = format!("diagnostics-negative-workspace-{}", Uuid::now_v7());
        let resource = harness
            .storage
            .register_workspace_resource(&negative.identity, &workspace)
            .await
            .expect("register negative principal workspace");
        harness
            .storage
            .grant_resource(
                &negative.identity.account_id,
                &negative.identity.access_space_id,
                ResourceGrantSpec {
                    principal_id: negative.identity.principal_id.clone(),
                    resource_id: resource.resource_id,
                    actions: vec![ResourceAction::Read],
                    capability_ids: vec!["diagnostics.read".into()],
                    expires_at: None,
                    delegation_chain: vec![],
                },
            )
            .await
            .expect("persist negative exact read grant");
        let mut host_selection = harness.exact.clone();
        host_selection.workspace_id = WorkspaceScopeRef::new(workspace).unwrap();
        let negative_app = mounted_diagnostics(state, host_selection);
        let response = negative_app
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(
                        account_session_support::SESSION_TOKEN_HEADER,
                        &negative.session.token,
                    )
                    .header(
                        account_session_support::CHANNEL_BINDING_TOKEN_HEADER,
                        binding_token,
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN,
            "actual session plus grant must not bypass missing delegated capability or profile admission");
    }
    let credentials = || {
        (
            Some(principal.session.token.clone()),
            Some(binding_token.to_owned()),
        )
    };
    let (token, channel) = credentials();
    assert_eq!(
        send(token, channel, None, "GET", path)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "persisted session and profile cannot substitute for a workspace grant"
    );
    harness
        .storage
        .grant_resource(
            &principal.identity.account_id,
            &principal.identity.access_space_id,
            ResourceGrantSpec {
                principal_id: principal.identity.principal_id.clone(),
                resource_id: resource.resource_id,
                actions: vec![ResourceAction::Read],
                capability_ids: vec!["diagnostics.read".into()],
                expires_at: None,
                delegation_chain: vec![],
            },
        )
        .await
        .expect("grant diagnostics read");
    let admitted_exact: ExactResourceScopeAttribution = serde_json::from_value(json!({
        "owner_account_id": principal.identity.account_id,
        "actor_principal_id": principal.identity.principal_id,
        "authenticated_session_id": principal.session.session_id,
        "access_space_id": principal.identity.access_space_id,
        "workspace_id": analyst_workspace,
    }))
    .expect("persisted Analyst scope");
    AuthenticatedModelLaneFixture::register_active(
        &harness.storage,
        &resource_scope(&admitted_exact),
    )
    .unwrap();
    let (token, channel) = credentials();
    assert_eq!(
        send(
            token,
            channel,
            Some(principal.identity.account_id.clone()),
            "GET",
            path
        )
        .await
        .unwrap()
        .status(),
        StatusCode::NOT_FOUND,
        "foreign host identity must not select its seeded diagnostics run"
    );
    let (token, channel) = credentials();
    assert_eq!(
        send(
            token,
            channel,
            Some(harness.exact.owner_account_id.as_uuid().to_string()),
            "GET",
            path
        )
        .await
        .unwrap()
        .status(),
        StatusCode::FORBIDDEN,
        "host owner assertion cannot replace persisted owner"
    );
    for (method, uri) in [
        ("GET", "/diagnostics"),
        ("GET", "/diagnostics/problems"),
        ("GET", "/diagnostics/00000000-0000-0000-0000-000000000001"),
        ("POST", "/diagnostics"),
    ] {
        let (token, channel) = credentials();
        assert_eq!(
            send(token, channel, None, method, uri)
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN,
            "legacy contents and mutation are not admitted by a read grant"
        );
    }
    let rotated = harness
        .storage
        .issue_authenticated_session(
            &principal.identity.account_id,
            &principal.identity.principal_id,
            &principal.identity.access_space_id,
            Some(&token_hash),
            std::time::Duration::from_secs(3600),
        )
        .await
        .expect("issue real second authenticated session");
    assert_ne!(rotated.session_id, principal.session.session_id);
    let mut rotated_exact = admitted_exact.clone();
    rotated_exact.authenticated_session_id =
        AuthenticatedSessionRef::from_uuid(Uuid::parse_str(&rotated.session_id).unwrap());
    AuthenticatedModelLaneFixture::register_active(
        &harness.storage,
        &resource_scope(&rotated_exact),
    )
    .unwrap();
    let foreign = format!("/swarm/model-lanes/diagnostics/{}", harness.posture.run_id);
    for credential in [&principal.session.token, &rotated.token] {
        for uri in [path, foreign.as_str()] {
            let (body, text) =
                mounted_response(&app, uri, binding_token, credential, StatusCode::NOT_FOUND).await;
            assert_eq!(body["error"], "MODEL_LANE_DIAGNOSTICS_NOT_FOUND");
            assert!(!text.contains(&harness.posture.run_id));
        }
    }
    check_assertion_headers(
        &app,
        binding_token,
        &principal.session.token,
        &admitted_exact,
        StatusCode::NOT_FOUND,
    )
    .await;
    harness
        .storage
        .revoke_session(&principal.session.session_id)
        .await
        .expect("revoke actual persisted session");
    let (token, channel) = credentials();
    assert_eq!(
        send(token, channel, None, "GET", path)
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "revoked persisted credentials are denied before projection lookup"
    );
    admitted_exact
}

async fn mounted_owner(
    label: &str,
    fixture: AuthenticatedModelLaneFixture,
    model_id: &str,
    catalog: Arc<handshake_core::model_runtime::ModelCatalog>,
) -> Harness {
    let harness = Box::pin(Harness::create_with_model(
        label,
        fixture,
        model_id,
        Some(catalog),
    ))
    .await;
    for tier in [
        ModelLaneDiagnosticTier::FlightRecorder,
        ModelLaneDiagnosticTier::InternalDiagnostics,
        ModelLaneDiagnosticTier::Palmistry,
    ] {
        harness
            .create
            .run(
                harness
                    .store
                    .record_diagnostic_tier_status(tier_status(&harness.posture, tier)),
            )
            .await
            .expect("complete admitted HBR posture");
    }
    harness
}

async fn mounted_response(
    app: &axum::Router,
    uri: &str,
    channel: &str,
    token: &str,
    expected: StatusCode,
) -> (serde_json::Value, String) {
    let request = Request::builder()
        .uri(uri)
        .header(account_session_support::SESSION_TOKEN_HEADER, token)
        .header(
            account_session_support::CHANNEL_BINDING_TOKEN_HEADER,
            channel,
        )
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    (serde_json::from_str(&text).unwrap(), text)
}

async fn check_mounted_pair(
    harness: &Harness,
    app: &axum::Router,
    binding_token: &str,
    catalog_client: &DiagnosticsCatalogClient,
) {
    let identity = &harness.fixture.identity;
    let path = "/swarm/model-lanes/diagnostics/latest";
    let admitted_posture = &harness.posture;
    let before = catalog_client
        .calls
        .load(std::sync::atomic::Ordering::SeqCst);
    for uri in [
        path.to_owned(),
        format!("/swarm/model-lanes/diagnostics/{}", admitted_posture.run_id),
    ] {
        let (projection, text) = mounted_response(
            app,
            &uri,
            binding_token,
            &identity.session_token,
            StatusCode::OK,
        )
        .await;
        assert_eq!(projection["run"]["run_id"], admitted_posture.run_id);
        let lane = projection["lanes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|lane| lane["lane_id"] == admitted_posture.lane_id)
            .expect("mounted local lane");
        assert_eq!(
            lane["model_stable_anchor"],
            "5a".repeat(32),
            "original registered producer persisted artifact anchor"
        );
        assert_eq!(lane["model_display_name"], "diagnostics-catalog-fixture");
        assert!(lane["model_anchor_unavailable_reason"].is_null());

        for field in [
            "owner_account_fingerprint",
            "actor_principal_fingerprint",
            "authenticated_session_fingerprint",
            "access_space_fingerprint",
            "workspace_fingerprint",
        ] {
            assert_eq!(
                projection["resource_scope"][field].as_str().unwrap().len(),
                64
            );
        }
        for raw in [
            &identity.account_id,
            &identity.principal_id,
            &identity.session_id,
            &identity.access_space_id,
            &identity.workspace_id,
        ] {
            assert!(
                !text.contains(raw),
                "diagnostics must not disclose raw authority identity"
            );
        }
    }
    assert!(
        catalog_client
            .calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= before + 2,
        "both admitted endpoint handlers consume the actual mounted catalog"
    );
    check_assertion_headers(
        app,
        binding_token,
        &identity.session_token,
        &harness.exact,
        StatusCode::OK,
    )
    .await;
}

async fn check_assertion_headers(
    app: &axum::Router,
    binding_token: &str,
    session_token: &str,
    exact: &ExactResourceScopeAttribution,
    matching: StatusCode,
) {
    let path = "/swarm/model-lanes/diagnostics/latest";
    for (owner_assertion, workspace_assertion, expected) in [
        (None, Some(exact.workspace_id.as_str()), matching),
        (None, Some("another-workspace"), StatusCode::FORBIDDEN),
        (None, Some(" "), StatusCode::FORBIDDEN),
        (Some("not-a-uuid"), None, StatusCode::FORBIDDEN),
        (Some(" "), None, StatusCode::FORBIDDEN),
    ] {
        let mut request = Request::builder()
            .uri(path)
            .header(account_session_support::SESSION_TOKEN_HEADER, session_token)
            .header(
                account_session_support::CHANNEL_BINDING_TOKEN_HEADER,
                binding_token,
            );
        if let Some(owner) = owner_assertion {
            request = request.header("x-handshake-owner-account", owner);
        }
        if let Some(workspace) = workspace_assertion {
            request = request.header("x-handshake-workspace", workspace);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::FORBIDDEN {
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({"error": "HSK-403-PROTECTED-RESOURCE"}),
                "{owner_assertion:?} {workspace_assertion:?}"
            );
        }
    }
}

// The mounted route uses real persisted credentials and grants. Host scope supplies only workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_route_requires_persisted_session_capability_and_workspace_grant() {
    with_owner_sessions("route-admission", check_mounted_rotation).await;
}

async fn check_mounted_rotation(
    fixture: AuthenticatedModelLaneFixture,
    isolated: &mut IsolatedSurrealTestStore,
    channel: &str,
    sessions: &mut OwnerSessions,
) {
    let catalog_model_id = handshake_core::model_runtime::ModelId::new_v7();
    let catalog = anchor_catalog(catalog_model_id.clone(), [0x5a; 32], true);
    assert_eq!(
        catalog
            .entry_for_stable_anchor(&"5a".repeat(32))
            .unwrap()
            .display_name,
        "diagnostics-catalog-fixture",
        "actual current catalog has a loaded stable anchor"
    );
    let catalog_client = Arc::new(DiagnosticsCatalogClient {
        inner: handshake_core::llm::InMemoryLlmClient::new("diagnostics-admission".into()),
        catalog: Arc::clone(&catalog),
        calls: std::sync::atomic::AtomicUsize::new(0),
        gate: DiagnosticsCatalogGate::new(),
    });
    let model_id = catalog_model_id.to_string();
    let harness = Box::pin(mounted_owner(
        "admitted-route",
        fixture,
        &model_id,
        catalog.clone(),
    ))
    .await;
    let state = diagnostic_state(&harness.storage, catalog_client.clone());
    let mut selection = Box::pin(check_analyst_controls(&harness, &state, channel)).await;
    // The Analyst host selection cannot replace the signed-in owner's identity.
    selection.workspace_id = harness.exact.workspace_id.clone();
    let app = mounted_diagnostics(&state, selection.clone());
    Box::pin(check_mounted_pair(&harness, &app, channel, &catalog_client)).await;
    let rotated_fixture = Box::pin(open_owner(
        owner_state(isolated.storage()),
        channel,
        "rotated-route",
        sessions,
    ))
    .await;
    let first = &harness.fixture.identity;
    let second = &rotated_fixture.identity;
    assert_eq!(first.account_id, second.account_id);
    assert_eq!(first.access_space_id, second.access_space_id);
    assert_eq!(first.principal_id, second.principal_id);
    assert_ne!(first.session_id, second.session_id);
    assert_ne!(first.workspace_id, second.workspace_id);
    let path = "/swarm/model-lanes/diagnostics/latest";
    let prior = format!("/swarm/model-lanes/diagnostics/{}", harness.posture.run_id);
    for uri in [path, prior.as_str()] {
        owner_request(
            &app,
            uri,
            channel,
            Some(&second.session_token),
            None,
            StatusCode::FORBIDDEN,
        )
        .await;
    }

    // Keep the first grant and change only the requested session.
    let mut session_only = harness.exact.clone();
    session_only.authenticated_session_id = second.exact.authenticated_session_id;
    let foreign = harness
        .fixture
        .store_for(resource_scope(&session_only))
        .unwrap();
    assert!(matches!(
        harness
            .diagnostics(foreign.diagnostics_projection(&harness.posture.run_id))
            .await,
        Err(ModelLaneError::NotFound(_))
    ));
    assert!(matches!(
        harness
            .diagnostics(foreign.latest_diagnostics_projection())
            .await,
        Err(ModelLaneError::NotFound(_))
    ));

    let rotated = Box::pin(mounted_owner(
        "rotated-route",
        rotated_fixture,
        &model_id,
        catalog,
    ))
    .await;
    selection.workspace_id = rotated.exact.workspace_id.clone();
    let rotated_app = mounted_diagnostics(&state, selection);
    Box::pin(check_mounted_pair(
        &rotated,
        &rotated_app,
        channel,
        &catalog_client,
    ))
    .await;
    let rotated_token = &rotated.fixture.identity.session_token;
    let (absent, text) = mounted_response(
        &rotated_app,
        &prior,
        channel,
        rotated_token,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(absent["error"], "MODEL_LANE_DIAGNOSTICS_NOT_FOUND");
    assert!(!text.contains(&harness.posture.run_id));

    sessions
        .logout(owner_state(&harness.storage), channel, first)
        .await;
    owner_request(
        &app,
        path,
        channel,
        Some(&first.session_token),
        None,
        StatusCode::FORBIDDEN,
    )
    .await;
    catalog_client
        .gate
        .armed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let outage_request = Request::builder()
        .uri(path)
        .header(account_session_support::SESSION_TOKEN_HEADER, rotated_token)
        .header(
            account_session_support::CHANNEL_BINDING_TOKEN_HEADER,
            channel,
        )
        .body(Body::empty())
        .unwrap();
    let after_outage = rotated_app.clone();
    let request_task = tokio::spawn(async move { rotated_app.oneshot(outage_request).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        catalog_client.gate.entered.notified(),
    )
    .await
    .expect("wait for post-admission handler store-read barrier");
    let shutdown = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        harness.storage.shutdown(),
    )
    .await;
    *catalog_client.gate.released.lock().unwrap() = true;
    catalog_client.gate.resume.notify_one();
    shutdown
        .expect("bounded owned storage shutdown")
        .expect("close only fixture-owned storage");
    let outage_response = request_task
        .await
        .expect("join owned route request")
        .expect("outage route response");
    assert_eq!(
        outage_response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "actual post-admission embedded store outage keeps authority-unavailable 503"
    );
    let body = axum::body::to_bytes(outage_response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"],
        "MODEL_LANE_DIAGNOSTICS_AUTHORITY_UNAVAILABLE"
    );
    // The store is closed now, so the next request already fails at its login: unavailable, not denied.
    let (unavailable, _) = mounted_response(
        &after_outage,
        path,
        channel,
        rotated_token,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(unavailable, serde_json::json!({"error": "store_unavailable"}));
}
