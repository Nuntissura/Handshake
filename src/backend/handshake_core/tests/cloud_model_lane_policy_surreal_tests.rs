// WP-1 MT-006 embedded-SurrealDB cloud authority and revocation proof.

mod cloud_model_lane_surreal_support;

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use async_trait::async_trait;
use axum::Extension;
use cloud_model_lane_surreal_support::{
    cloud_lane, exact_scope, expired_window, projection, receipt, valid_window, CloudContext,
    Harness,
};
use handshake_core::api::account_scope::ProductLocalResourceScope;
use handshake_core::api::operator_chat::{scoped_routes, OperatorChatState};
use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError,
};
use handshake_core::model_runtime::catalog::ModelCatalog;
use handshake_core::process_ledger::{LedgerBatcher, LedgerBatcherConfig, NoopOverflowSink};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneCloudConsentReceiptStatus, ModelLaneCloudConsentScope, ModelLaneError,
    ModelLaneRecord, ModelLaneStatus, ModelLaneStore,
};
use handshake_core::swarm_orchestration::operator_chat::{
    OperatorChatLaneKind, OperatorChatLaunchService, OperatorChatSelection,
    OperatorChatSingleRunCloudConsentGrant, OperatorChatSingleRunCloudLaunchRequest,
};
use handshake_core::swarm_orchestration::resource_scope::{
    ExactResourceScopeAttribution, OwnerAccountId,
};
use handshake_core::swarm_orchestration::{
    LiveSession, ModelSessionFactory, RecordingSwarmSink, RunBudget, SpawnRequest, SwarmConfig,
    SwarmCoordinator, SwarmError,
};
use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;

async fn prepared_cloud_lane(
    harness: &Harness,
    run: &str,
    lane: &str,
    (from, until): (String, String),
) -> ModelLaneRecord {
    let plan = harness
        .as_create(harness.store.record_cloud_projection_plan(projection(
            run,
            lane,
            &harness.scope,
        )))
        .await
        .expect("record projection");
    harness
        .as_create(harness.store.record_cloud_consent_receipt(receipt(
            run,
            lane,
            &plan.projection_plan_hash,
            &harness.scope,
            &from,
            &until,
        )))
        .await
        .expect("record consent");
    let (_, ready) = harness
        .as_create(
            harness
                .store
                .record_prepared_launch((currency_cloud_run(run, lane), cloud_lane(run, lane))),
        )
        .await
        .expect("launch through authenticated cloud and ordinary stores");
    assert_eq!(ready.status, ModelLaneStatus::Ready);
    assert_eq!(ready.restart_generation, 0);
    ready
}

async fn owner_read(harness: &Harness) -> AuthenticatedModelLaneTestOperation {
    use handshake_core::storage::surreal::resource_authority::{
        AuthorizationRequest, ResourceAction, ResourceKind,
    };
    use sha2::{Digest, Sha256};

    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope).unwrap();
    let owner = &harness.account.owner;
    AuthenticatedModelLaneTestOperation::authorize(
        harness.storage.clone(),
        AuthorizationRequest {
            session_token: owner.session_token.clone(),
            channel_binding_hash: Some(hex::encode(Sha256::digest(
                owner.channel_binding_token.as_bytes(),
            ))),
            capability_id: "fs.read".into(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: exact.workspace_id.to_string(),
            action: ResourceAction::Read,
        },
        exact,
    )
    .await
    .expect("authenticate owner Workspace Read")
}

async fn assert_lane_history(
    harness: &Harness,
    read: &AuthenticatedModelLaneTestOperation,
    ready: &ModelLaneRecord,
    completed: Option<&ModelLaneRecord>,
) {
    use handshake_core::storage::surreal::RowFilter;

    let replay = read
        .run_source_read_with_configured_registry(
            harness.capabilities.clone(),
            harness.store.replay_run(&ready.run_id),
        )
        .await
        .expect("owner reads the canonical ordinary lane");
    assert_eq!(
        replay.lanes.as_slice(),
        std::slice::from_ref(completed.unwrap_or(ready))
    );

    // Count even orphaned events that authenticated head replay would not expose.
    let inspector = harness.storage.test_inspector();
    let ledger = inspector
        .table_selector("kernel_event_ledger")
        .await
        .unwrap();
    let fields =
        ["event_type", "event_sequence", "payload"].map(|field| ledger.field(field).unwrap());
    let mut events = inspector
        .project(
            &ledger,
            &fields,
            RowFilter::FieldEquals {
                field: ledger.field("aggregate_id").unwrap(),
                value: ready.lane_id.as_str().into(),
            },
        )
        .await
        .expect("inspect all events for the unique lane id");
    events.sort_by_key(|row| row.values["event_sequence"].as_i64().unwrap());
    assert_eq!(events.len(), if completed.is_some() { 2 } else { 1 });
    for (index, record) in std::iter::once(ready).chain(completed).enumerate() {
        let row = &events[index];
        assert_eq!(row.record_id.key, record.event_ledger_event_id);
        assert_eq!(row.values["event_sequence"], record.event_ledger_seq);
        let payload = &row.values["payload"];
        assert_eq!(payload["event_stream_version"], index + 1);
        let event: serde_json::Value =
            serde_json::from_str(payload["event_payload_json"].as_str().unwrap()).unwrap();
        assert_eq!(
            event["record"],
            serde_json::to_value(&record.inner).unwrap()
        );
        if index == 0 {
            assert_eq!(row.values["event_type"], "MODEL_LANE_AUTHORITY_RECORDED");
        } else {
            assert_eq!(row.values["event_type"], "MODEL_LANE_AUTHORITY_REPLACED");
            assert_eq!(
                event["previous_event_ledger_event_id"],
                ready.event_ledger_event_id
            );
            assert_eq!(event["previous_event_ledger_seq"], ready.event_ledger_seq);
            assert_eq!(event["reason"], "completed");
        }
    }
}

async fn complete_cloud(
    ctx: &CloudContext,
    lane: &str,
    reason: &str,
) -> Result<ModelLaneRecord, ModelLaneError> {
    ctx.as_create(async {
        Ok(ctx
            .store
            .record_lane_terminal_status(lane, ModelLaneStatus::Completed, reason)
            .await)
    })
    .await
    .expect("authenticate the original Workspace Create before attempting completion")
}

async fn check_cloud_completion(
    harness: &Harness,
    foreign: &CloudContext,
    read: &AuthenticatedModelLaneTestOperation,
) {
    let revoked = prepared_cloud_lane(
        harness,
        "run-revoke-first",
        "lane-revoke-first",
        valid_window(),
    )
    .await;
    assert_lane_history(harness, read, &revoked, None).await;
    let cancelled = harness
        .as_update(harness.store.test_commit_cloud_consent_revocation(
            revoked.consent_receipt_ref.as_deref().unwrap(),
            "operator-action://mt006/revoke-first",
            "withdraw consent before completion",
        ))
        .await
        .expect("revoke an admitted lane");
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0].lane_id, revoked.lane_id);
    assert_eq!(cancelled[0].status, ModelLaneStatus::Cancelled);
    assert_eq!(cancelled[0].failstate_code.as_deref(), Some("CX-MM-007"));
    complete_cloud(&harness.ctx, &revoked.lane_id, "completed")
        .await
        .expect_err("cannot complete after revocation");
    assert_lane_history(harness, read, &revoked, None).await;

    let ready = prepared_cloud_lane(harness, "run-complete", "lane-complete", valid_window()).await;
    let lane = &ready.lane_id;
    assert_lane_history(harness, read, &ready, None).await;
    complete_cloud(foreign, lane, "completed")
        .await
        .expect_err("another authenticated workspace cannot complete this lane");
    assert_lane_history(harness, read, &ready, None).await;
    complete_cloud(&harness.ctx, lane, "cancelled")
        .await
        .expect_err("completion reason must match the terminal transition");
    assert_lane_history(harness, read, &ready, None).await;

    let (injected, attempted) = harness
        .as_create(async {
            Ok(harness
                .store
                .test_complete_cloud_lane_without_workspace_fence(lane)
                .await)
        })
        .await
        .expect("authenticate the publication counterfactual");
    assert!(
        injected,
        "workspace proof must be removed at the terminal CAS"
    );
    attempted.expect_err("run and lane fences alone cannot publish Cloud completion");
    assert_lane_history(harness, read, &ready, None).await;

    let completed = complete_cloud(&harness.ctx, lane, "completed")
        .await
        .expect("finish live cloud turn");
    assert_eq!(completed.status, ModelLaneStatus::Completed);
    assert_eq!(completed.restart_generation, 0);
    assert_lane_history(harness, read, &ready, Some(&completed)).await;
    assert_eq!(
        complete_cloud(&harness.ctx, lane, "completed")
            .await
            .unwrap(),
        completed
    );
    assert_lane_history(harness, read, &ready, Some(&completed)).await;

    let cancelled = harness
        .as_update(harness.store.test_commit_cloud_consent_revocation(
            ready.consent_receipt_ref.as_deref().unwrap(),
            "operator-action://mt006/revoke-completed",
            "withdraw consent after completion",
        ))
        .await
        .expect("revocation still takes effect after completion");
    assert!(cancelled.is_empty());
    let authority = read
        .run_source_read_with_configured_registry(
            harness.capabilities.clone(),
            harness.store.replay_cloud_consent_authority(&ready.run_id),
        )
        .await
        .expect("read the revoked consent");
    assert_eq!(authority.consent_receipts.len(), 1);
    assert_eq!(
        authority.consent_receipts[0].status,
        ModelLaneCloudConsentReceiptStatus::Revoked
    );
    assert!(!authority.consent_receipts[0].approved);
    let kinds = currency_kinds(
        &harness.storage.test_inspector(),
        "model_lane_cloud_event_ledger",
        "aggregate_kind",
        &ready.run_id,
    )
    .await;
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| *kind == "consent_revocation")
            .count(),
        1
    );
    assert!(!kinds.iter().any(|kind| kind == "lane_terminal"));
    assert_lane_history(harness, read, &ready, Some(&completed)).await;
}

#[derive(Default)]
struct NoEgressRecorder;

#[async_trait]
impl FlightRecorder for NoEgressRecorder {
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

struct NoEgressFactory {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ModelSessionFactory for NoEgressFactory {
    async fn create(&self, _request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(SwarmError::FactoryFailed(
            "MT-006 deterministic no-egress provider recorder".into(),
        ))
    }
}

async fn start_scoped_server(
    state: OperatorChatState,
    scope: ExactResourceScopeAttribution,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind isolated MT-006 loopback server");
    let address = listener.local_addr().expect("read loopback address");
    let product_scope =
        ProductLocalResourceScope::from_exact(scope).expect("install exact server scope");
    let app = scoped_routes(state).layer(Extension(product_scope));
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve scoped MT-006 route");
    });
    (format!("http://{address}"), server)
}

fn cloud_selection(provider: &str, model_id: &str, suffix: &str) -> OperatorChatSelection {
    OperatorChatSelection {
        engine_profile: None,
        engine_profile_session: None,
        lane_kind: OperatorChatLaneKind::Cloud,
        model_id: model_id.into(),
        cloud_provider: Some(provider.into()),
        cli_provider: None,
        working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        worktree_id: Some(format!("worktree-mt006-{suffix}")),
        prompt: "deterministic no-egress MT-006 proof".into(),
        owner_session: "KERNEL_BUILDER-MT006".into(),
        parent_session_id: "coordinator-session-mt006".into(),
        work_packet_id: Some("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into()),
        micro_task_id: Some("MT-006".into()),
    }
}

#[tokio::test]
async fn cloud_projection_and_consent_receipts_persist_and_replay() {
    let harness = Harness::create("persist-replay").await;
    assert_eq!(
        harness
            .store
            .test_cloud_schema_state()
            .await
            .expect("read versioned MT-006 SurrealDB schema state"),
        ("mt006-cloud-authority-v1".into(), 1, "complete".into())
    );
    let (valid_from, valid_until) = valid_window();
    let plan = harness
        .as_create(harness.store.record_cloud_projection_plan(projection(
            "run-surreal-ok",
            "lane-surreal-ok",
            &harness.scope,
        )))
        .await
        .expect("persist projection in embedded SurrealDB");
    let receipt = harness
        .as_create(harness.store.record_cloud_consent_receipt(receipt(
            "run-surreal-ok",
            "lane-surreal-ok",
            &plan.projection_plan_hash,
            &harness.scope,
            &valid_from,
            &valid_until,
        )))
        .await
        .expect("persist consent in embedded SurrealDB");
    assert!(!plan.event_ledger_event_id.is_empty());
    assert!(!receipt.event_ledger_event_id.is_empty());
    assert!(receipt.event_ledger_seq > plan.event_ledger_seq);

    let replay = harness
        .store
        .replay_cloud_consent_authority("run-surreal-ok")
        .await
        .expect("replay exact-scope SurrealDB authority");
    assert_eq!(replay.projection_plans, vec![plan]);
    assert_eq!(replay.consent_receipts, vec![receipt]);
    harness.close().await;
}

#[tokio::test]
async fn cloud_consent_revocation_and_context_switch_cancel_covered_lanes_with_eventledger_evidence(
) {
    let harness = Harness::create("revoke").await;
    let (valid_from, valid_until) = valid_window();
    let plan = harness
        .as_create(harness.store.record_cloud_projection_plan(projection("run-revoke", "lane-revoke", &harness.scope)))
        .await
        .expect("persist projection");
    harness
        .as_create(harness.store.record_cloud_consent_receipt(receipt(
            "run-revoke",
            "lane-revoke",
            &plan.projection_plan_hash,
            &harness.scope,
            &valid_from,
            &valid_until,
        )))
        .await
        .expect("persist consent");
    harness
        .as_create(harness.store.record_lane(cloud_lane("run-revoke", "lane-revoke")))
        .await
        .expect("valid cloud lane uses embedded SurrealDB without a relational fallback");

    let cancelled = harness
        .as_update(harness.store.test_commit_cloud_consent_revocation(
            "cloud-consent-receipt://run-revoke/lane-revoke",
            "operator-action://mt006/revoke",
            "operator withdrew cloud export",
        ))
        .await
        .expect("revoke and terminate cloud lane in embedded SurrealDB");
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0].status, ModelLaneStatus::Cancelled);
    assert_eq!(cancelled[0].failstate_code.as_deref(), Some("CX-MM-007"));

    let replay = harness
        .store
        .replay_cloud_consent_authority("run-revoke")
        .await
        .expect("replay revoked receipt");
    assert_eq!(
        replay.consent_receipts[0].status,
        ModelLaneCloudConsentReceiptStatus::Revoked
    );
    assert!(!replay.consent_receipts[0].approved);
    let error = harness
        .as_create(harness.store.record_lane(cloud_lane("run-revoke", "lane-revoke")))
        .await
        .expect_err("revoked authority cannot relaunch");
    assert!(error.to_string().contains("CX-MM-007"));

    let switched = harness.switched_context("revoke-context-switch").await;
    let switched_store = &switched.store;
    let switched_replay = switched_store
        .replay_cloud_consent_authority("run-revoke")
        .await
        .expect("a context switch observes no foreign authority rows");
    assert!(switched_replay.projection_plans.is_empty());
    assert!(switched_replay.consent_receipts.is_empty());
    let switched_revoke = switched
        .as_update(switched_store.test_commit_cloud_consent_revocation(
            "cloud-consent-receipt://run-revoke/lane-revoke",
            "operator-action://mt006/cross-scope-revoke",
            "cross-scope revocation attempt",
        ))
        .await
        .expect_err("a switched resource scope cannot revoke another account's receipt");
    assert!(
        switched_revoke.to_string().contains("CX-MM-007"),
        "{switched_revoke}"
    );
    let read = owner_read(&harness).await;
    check_cloud_completion(&harness, &switched, &read).await;
    drop(read);
    drop(switched);
    harness.close().await;
}

#[tokio::test]
async fn cloud_lane_rejects_missing_expired_mismatched_revoked_and_unscoped_consent_before_provider_call(
) {
    let harness = Harness::create("fail-closed").await;
    let missing = harness
        .as_create(harness.store.record_lane(cloud_lane("run-missing", "lane-missing")))
        .await
        .expect_err("synthetic refs cannot authorize a cloud lane");
    assert!(missing.to_string().contains("CX-MM-007"));

    let (expired_from, expired_until) = expired_window();
    let plan = harness
        .as_create(harness.store.record_cloud_projection_plan(projection("run-expired", "lane-expired", &harness.scope)))
        .await
        .expect("persist expired fixture projection");
    harness
        .as_create(harness.store.record_cloud_consent_receipt(receipt(
            "run-expired",
            "lane-expired",
            &plan.projection_plan_hash,
            &harness.scope,
            &expired_from,
            &expired_until,
        )))
        .await
        .expect("expired receipt remains durable evidence");
    let expired = harness
        .as_create(harness.store.record_lane(cloud_lane("run-expired", "lane-expired")))
        .await
        .expect_err("expired receipt fails closed");
    assert!(expired.to_string().contains("CX-MM-007"));

    let (valid_from, valid_until) = valid_window();
    let mismatch_plan = harness
        .as_create(harness.store.record_cloud_projection_plan(projection("run-mismatch", "lane-mismatch", &harness.scope)))
        .await
        .expect("persist mismatch fixture projection");
    harness
        .as_create(harness.store.record_cloud_consent_receipt(receipt(
            "run-mismatch",
            "lane-mismatch",
            &mismatch_plan.projection_plan_hash,
            &harness.scope,
            &valid_from,
            &valid_until,
        )))
        .await
        .expect("persist mismatch fixture consent");
    let mut mismatched = cloud_lane("run-mismatch", "lane-mismatch");
    mismatched.model_id = Some("model://dexterity/byok_cloud/other".into());
    let mismatch = harness
        .as_create(harness.store.record_lane(mismatched))
        .await
        .expect_err("model mismatch fails closed");
    assert!(
        mismatch.to_string().contains("CX-MM-007"),
        "mismatched cloud authority must use CX-MM-007: {mismatch}"
    );

    let revoke_plan = harness
        .as_create(harness.store.record_cloud_projection_plan(projection("run-revoked", "lane-revoked", &harness.scope)))
        .await
        .expect("persist revocation fixture projection");
    harness
        .as_create(harness.store.record_cloud_consent_receipt(receipt(
            "run-revoked",
            "lane-revoked",
            &revoke_plan.projection_plan_hash,
            &harness.scope,
            &valid_from,
            &valid_until,
        )))
        .await
        .expect("persist revocation fixture consent");
    harness
        .as_update(harness.store.test_commit_cloud_consent_revocation(
            "cloud-consent-receipt://run-revoked/lane-revoked",
            "operator-action://mt006/fail-closed-revoke",
            "revoked before launch",
        ))
        .await
        .expect("revoke before cloud launch");
    let revoked = harness
        .as_create(harness.store.record_lane(cloud_lane("run-revoked", "lane-revoked")))
        .await
        .expect_err("revoked receipt fails closed");
    assert!(revoked.to_string().contains("CX-MM-007"));

    let unscoped_scope = exact_scope("unscoped-before-provider");
    // A reader-only access context carries no exact write scope, so the cloud
    // authority must deny the projection plan before any provider is reached.
    let unscoped_store = ModelLaneStore::new(
        harness.storage.clone(),
        handshake_core::swarm_orchestration::resource_scope::ResourceAccessContext::for_reader(
            handshake_core::swarm_orchestration::resource_scope::ResourceScopeQuery::for_owner(
                unscoped_scope.owner_account_id,
            ),
        ),
    );
    let unscoped = unscoped_store
        .record_cloud_projection_plan(projection("run-unscoped", "lane-unscoped", &unscoped_scope))
        .await
        .expect_err("unscoped cloud authority fails before opening storage or calling a provider");
    assert!(matches!(&unscoped, ModelLaneError::AuthorityDenied(_)));
    // Master Spec 4.3.9 binds CX-MM-007 to a cloud lane launched without a valid
    // ProjectionPlan/ConsentReceipt; this is the earlier write-scope denial of the
    // ProjectionPlan record itself, so it carries the exact-scope authority reason.
    assert!(
        unscoped.to_string().contains(
            "requires exact owner, Principal, authenticated session, AccessSpace, and workspace authority"
        ),
        "{unscoped}"
    );
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloud_http_launch_enforces_cross_account_and_delegated_audience_scope() {
    let harness = Harness::create("http-scope").await;
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope)
        .expect("complete five-dimensional test scope");
    let calls = Arc::new(AtomicUsize::new(0));
    let (ledger, _drain) =
        LedgerBatcher::manual_for_tests(LedgerBatcherConfig::default(), Arc::new(NoopOverflowSink))
            .expect("manual no-egress process ledger");
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(2)),
        Arc::new(NoEgressFactory {
            calls: calls.clone(),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    );
    let service = Arc::new(OperatorChatLaunchService::new(
        Arc::new(coordinator),
        ModelCatalog::empty(),
        Arc::new(NoEgressRecorder),
    ));
    let state = OperatorChatState::production()
        .with_launch_service(service)
        .with_account_bootstrap(harness.bootstrap.clone());
    let (base, server) = start_scoped_server(state, exact).await;

    let (valid_from, valid_until) = valid_window();
    let mut plan = projection("run-http-scope", "lane-template", &harness.scope);
    plan.projection_plan_id = "cloud-projection-plan://run-http-scope/broadcast".into();
    plan.lane_id = None;
    plan.model_session_id = None;
    plan.provider_kind = None;
    plan.requested_model_id = None;
    plan.consent_scope = ModelLaneCloudConsentScope::SingleRun;
    plan.target_bindings.clear();
    plan.fan_out_targets = vec!["provider-endpoint://caller-injected".into()];
    plan.export_delegation.audience_refs = vec!["provider-endpoint://attacker".into()];
    plan.idempotency_key = "idem-projection-run-http-scope-broadcast".into();
    let request = OperatorChatSingleRunCloudLaunchRequest {
        grant: OperatorChatSingleRunCloudConsentGrant {
            projection_plan: plan,
            consent_receipt_id: "cloud-consent-receipt://run-http-scope/broadcast".into(),
            approved_by_ref: "operator-action://mt006/http-proof".into(),
            approved_at_utc: valid_from.clone(),
            valid_from_utc: valid_from,
            valid_until_utc: valid_until,
            consent_idempotency_key: "idem-consent-run-http-scope-broadcast".into(),
            diagnostic_payload: serde_json::json!({"provider_call_attempted": false}),
        },
        selections: vec![
            cloud_selection("openai", "gpt-4o-mini", "openai"),
            cloud_selection("anthropic", "claude-3-5-haiku", "anthropic"),
        ],
    };
    let client = reqwest::Client::new();
    let cross_account = client
        .post(format!(
            "{base}/operator-chat/cloud/single-run/grant-launch"
        ))
        .header(
            "x-handshake-owner-account",
            OwnerAccountId::mint().to_string(),
        )
        .json(&request)
        .send()
        .await
        .expect("send cross-account assertion");
    assert_eq!(cross_account.status().as_u16(), 403);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let empty = harness
        .store
        .replay_cloud_consent_authority("run-http-scope")
        .await
        .expect("cross-account HTTP denial leaves no authority rows");
    assert!(empty.projection_plans.is_empty());
    assert!(empty.consent_receipts.is_empty());

    let matching_scope = harness
        .account
        .apply(client.post(format!(
            "{base}/operator-chat/cloud/single-run/grant-launch"
        )))
        .json(&request)
        .send()
        .await
        .expect("send server-scoped launch to deterministic no-egress factory");
    assert_eq!(matching_scope.status().as_u16(), 500);
    assert!(calls.load(Ordering::SeqCst) > 0);

    let replay = harness
        .store
        .replay_cloud_consent_authority("run-http-scope")
        .await
        .expect("replay server-derived HTTP grant");
    assert_eq!(replay.projection_plans.len(), 1);
    assert_eq!(replay.consent_receipts.len(), 1);
    let stored_plan = &replay.projection_plans[0];
    assert_eq!(
        stored_plan.export_delegation.audience_refs,
        stored_plan.fan_out_targets
    );
    assert_eq!(stored_plan.fan_out_targets.len(), 2);
    assert!(!stored_plan
        .fan_out_targets
        .iter()
        .any(|target| target.contains("attacker") || target.contains("caller-injected")));
    assert_eq!(
        stored_plan.export_delegation.source_scope,
        handshake_core::swarm_orchestration::resource_scope::AccountBoundAuthority::from_scope(
            &harness.scope
        )
    );

    server.abort();
    harness.close().await;
}

fn currency_cloud_run(run_id: &str, lane_id: &str) -> handshake_core::swarm_orchestration::model_lane::NewModelLaneRun {
    let lane = cloud_lane(run_id, lane_id);
    let locus = lane.locus_binding.clone().expect("fixture lane locus");
    handshake_core::swarm_orchestration::model_lane::NewModelLaneRun {
        engine_profile: None,
        run_id: run_id.into(),
        trace_id: lane.trace_id.clone(),
        run_span_id: format!("span-run-{run_id}"),
        coordinator_session_id: locus.coordinator_session_id.clone(),
        routing_policy: "mixed_local_cloud_subagent".into(),
        context_bundle_id: format!("context-{run_id}"),
        lane_ids: vec![lane_id.into()],
        event_ledger_stream_id: lane.event_ledger_stream_id.clone(),
        artifact_namespace: format!("artifact://mt006/{run_id}"),
        projection_plan_ref: lane.projection_plan_ref.clone(),
        consent_receipt_ref: lane.consent_receipt_ref.clone(),
        work_packet_id: lane.work_packet_id.clone(),
        micro_task_id: lane.micro_task_id.clone(),
        task_board_id: lane.task_board_id.clone(),
        owner_session: lane.owner_session.clone(),
        idempotency_key: format!("idem-run-{run_id}"),
        replay_order_key: format!("0001-{run_id}"),
        replay_after_event_ledger_seq: None,
        recovery_state: lane.recovery_state,
        failstate_code: None,
        reason_ref: None,
        recovery_hint_ref: lane.recovery_hint_ref.clone(),
        locus_binding: Some(locus),
        memory_pack_ref: format!("memory-pack://mt006/{run_id}"),
        memory_pack_hash: "a".repeat(64),
        determinism_mode: "strict".into(),
        budget_summary_ref: format!("budget://mt006/{run_id}"),
        selected_model_id: lane.model_id.clone(),
        candidate_model_ids: vec![lane.model_id.clone().expect("fixture model")],
        procedural_review_status: "approved".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: Vec::new(),
    }
}

/// Admin (unmasked) counts of the rows a cloud launch would write for one run:
/// (cloud_run, cloud_lane, cloud ledger cloud_run/cloud_lane receipts, model-lane run/lane rows).
async fn currency_kinds(
    inspector: &handshake_core::storage::surreal::SurrealTestInspector,
    table: &str,
    kind_field: &str,
    run_id: &str,
) -> Vec<String> {
    use handshake_core::storage::surreal::RowFilter;
    let selector = inspector.table_selector(table).await.expect("inspect table");
    let rows = inspector
        .project(&selector, &[selector.field(kind_field).expect("kind field")], RowFilter::FieldEquals {
            field: selector.field("run_id").expect("run_id field"),
            value: run_id.into(),
        })
        .await
        .expect("project rows as admin");
    rows.into_iter()
        .filter_map(|row| row.values.get(kind_field).and_then(|value| value.as_str().map(str::to_owned)))
        .collect()
}

async fn currency_rows(harness: &Harness, run_id: &str) -> (usize, usize, usize, usize) {
    let inspector = harness.storage.test_inspector();
    let authority = currency_kinds(&inspector, "model_lane_cloud_authority", "kind", run_id).await;
    let ledger = currency_kinds(&inspector, "model_lane_cloud_event_ledger", "aggregate_kind", run_id).await;
    let lane_rows = currency_kinds(&inspector, "model_lane_authority", "record_kind", run_id).await;
    let count = |rows: &[String], wanted: &[&str]| rows.iter().filter(|kind| wanted.contains(&kind.as_str())).count();
    (
        count(&authority, &["cloud_run"]),
        count(&authority, &["cloud_lane"]),
        count(&ledger, &["cloud_run", "cloud_lane"]),
        count(&lane_rows, &["run", "lane"]),
    )
}

/// sec-review-01 N5 (76ae79a4): consent receipts stay storable outside their validity
/// window as evidence, but a cloud_run / cloud_lane is created only under a currently valid
/// consent. The database create identity enforces it on its own (writers that skip the Rust
/// launch check), the product launch path denies it, and a consent that expires between the
/// launch check and the write leaves no cloud_run, cloud_lane, ledger or lane row.
#[tokio::test]
async fn cloud_run_and_lane_require_a_currently_valid_consent_without_rows() {
    let harness = Harness::create("consent-currency").await;
    let now = chrono::Utc::now();
    let future = (
        (now + chrono::Duration::hours(12)).to_rfc3339(),
        (now + chrono::Duration::hours(24)).to_rfc3339(),
    );
    for (label, (valid_from, valid_until)) in [("expired", expired_window()), ("future", future)] {
        let run_id = format!("run-currency-{label}");
        let lane_id = format!("lane-currency-{label}");
        let plan = harness
            .as_create(harness.store.record_cloud_projection_plan(projection(&run_id, &lane_id, &harness.scope)))
            .await
            .expect("persist projection");
        harness
            .as_create(harness.store.record_cloud_consent_receipt(receipt(
                &run_id, &lane_id, &plan.projection_plan_hash, &harness.scope, &valid_from, &valid_until,
            )))
            .await
            .expect("a consent outside its window remains storable evidence");
        let run = harness
            .as_create(harness.store.test_record_cloud_run_without_launch_check(currency_cloud_run(&run_id, &lane_id)))
            .await
            .expect_err("the database refuses a cloud_run under a non-current consent");
        let lane = harness
            .as_create(harness.store.test_record_cloud_lane_without_launch_check(cloud_lane(&run_id, &lane_id)))
            .await
            .expect_err("the database refuses a cloud_lane under a non-current consent");
        let launch = harness
            .as_create(harness.store.record_lane(cloud_lane(&run_id, &lane_id)))
            .await
            .expect_err("the launch path refuses a non-current consent");
        eprintln!("N5 {label}: run={run}; lane={lane}; launch={launch}");
        assert!(launch.to_string().contains("CX-MM-007"), "{launch}");
        assert_eq!(currency_rows(&harness, &run_id).await, (0, 0, 0, 0), "{label} consent wrote launch rows");
    }

    // Positive control in the same harness: a current consent admits both writes.
    let (valid_from, valid_until) = valid_window();
    let plan = harness
        .as_create(harness.store.record_cloud_projection_plan(projection("run-currency-ok", "lane-currency-ok", &harness.scope)))
        .await
        .expect("persist projection");
    harness
        .as_create(harness.store.record_cloud_consent_receipt(receipt(
            "run-currency-ok", "lane-currency-ok", &plan.projection_plan_hash, &harness.scope, &valid_from, &valid_until,
        )))
        .await
        .expect("persist current consent");
    harness
        .as_create(harness.store.test_record_cloud_run_without_launch_check(currency_cloud_run("run-currency-ok", "lane-currency-ok")))
        .await
        .expect("positive control: cloud_run under a current consent");
    harness
        .as_create(harness.store.test_record_cloud_lane_without_launch_check(cloud_lane("run-currency-ok", "lane-currency-ok")))
        .await
        .expect("positive control: cloud_lane under a current consent");
    assert_eq!(currency_rows(&harness, "run-currency-ok").await, (1, 1, 2, 0));

    async fn record_brief_consent(
        harness: &Harness,
        run: &str,
        lane: &str,
    ) -> chrono::DateTime<chrono::Utc> {
        let plan = harness
            .as_create(harness.store.record_cloud_projection_plan(projection(
                run,
                lane,
                &harness.scope,
            )))
            .await
            .expect("persist projection");
        let from = valid_window().0;
        harness
            .as_create(async {
                let until = chrono::Utc::now() + chrono::Duration::seconds(20);
                harness
                    .store
                    .record_cloud_consent_receipt(receipt(
                        run,
                        lane,
                        &plan.projection_plan_hash,
                        &harness.scope,
                        &from,
                        &until.to_rfc3339(),
                    ))
                    .await?;
                Ok(until)
            })
            .await
            .expect("persist briefly valid consent")
    }

    // Share the existing launch race's wait with a live lane that expires before completion.
    let read = owner_read(&harness).await;
    let (run, lane) = ("run-completion-expiry", "lane-completion-expiry");
    let records = (currency_cloud_run(run, lane), cloud_lane(run, lane));
    let expires = record_brief_consent(&harness, run, lane).await;
    let (_, expiring) = harness
        .as_create(harness.store.record_prepared_launch(records))
        .await
        .expect("launch through authenticated cloud and ordinary stores");
    assert_eq!(expiring.status, ModelLaneStatus::Ready);
    assert_eq!(expiring.restart_generation, 0);
    assert!(chrono::Utc::now() < expires, "consent expired before Ready");
    assert_lane_history(&harness, &read, &expiring, None).await;

    // Expiry between the launch check and the write.
    let (run, lane) = ("run-currency-race", "lane-currency-race");
    let records = (currency_cloud_run(run, lane), cloud_lane(run, lane));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let launch = harness
        .store
        .test_record_prepared_launch_holding_receipt_fence(
            records,
            entered.clone(),
            release.clone(),
        );
    let mut launch = Box::pin(harness.as_create(launch));
    let race_until = record_brief_consent(&harness, run, lane).await;
    tokio::select! {
        _ = entered.notified() => {},
        _ = &mut launch => panic!("launch returned before receipt fence"),
        _ = tokio::time::sleep(std::time::Duration::from_secs(120)) => panic!("receipt fence timeout"),
    }
    let now = chrono::Utc::now();
    assert!(now < race_until, "consent expired before receipt fence");
    let wait = (race_until - now).to_std().unwrap() + std::time::Duration::from_secs(1);
    tokio::time::sleep(wait).await;
    assert!(
        chrono::Utc::now() >= race_until,
        "receipt still valid at release"
    );
    release.notify_one();
    let raced = launch
        .await
        .expect_err("a consent that expired after the launch check cannot authorize the write");
    eprintln!("N5 race: {raced}");
    assert_eq!(currency_rows(&harness, "run-currency-race").await, (0, 0, 0, 0), "expiry race wrote launch rows");
    assert!(chrono::Utc::now() >= expires);
    complete_cloud(&harness.ctx, &expiring.lane_id, "completed")
        .await
        .expect_err("expired consent cannot complete an already admitted lane");
    assert_lane_history(&harness, &read, &expiring, None).await;
    drop(read);
    harness.close().await;
}
