// WP-1 MT-006 embedded-SurrealDB cloud authority and revocation proof.

mod cloud_model_lane_surreal_support;
mod large_stack_support;
#[path = "model_lane_launch_tests.rs"]
mod lane_launch;
#[allow(dead_code)]
mod user_manual_support;

use std::future::Future;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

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
use handshake_core::model_runtime::{
    CancellationToken, Embedding, GenerateRequest, KvCacheHandle, LoraStackHandle,
    ModelCapabilities, ModelId, ModelRuntime, ModelRuntimeError, ProviderKind, Score,
    SteeringHookHandle, TokenStream,
};
use handshake_core::process_ledger::{
    LedgerBatcher, LedgerBatcherConfig, LedgerDrainJoinOutcome, LedgerEvent, LedgerEventKind,
    NoopOverflowSink, ProcessEngineKind, ProcessLedgerError, ProcessLedgerStore,
    ProcessOwnershipRecordId, ProcessStart, ProcessStop, RowAdmissionCheck,
};
use handshake_core::storage::surreal::resource_authority::{
    AuthorizationRequest, ResourceAction, ResourceGrantSpec, ResourceKind,
};
use handshake_core::storage::surreal::{
    RowFilter, SurrealProcessLedgerStore, SurrealStorage, SurrealStorageError,
};
use handshake_core::swarm_orchestration::coordinator::LaneSaveFaultForTest;
use handshake_core::swarm_orchestration::model_lane::{
    dexterity_spawn_model_session_id, DexterityLaunchContract, LaunchAuthority,
    ModelLaneCloudConsentReceiptStatus, ModelLaneCloudConsentScope,
    ModelLaneCloudConsentTargetBinding, ModelLaneError, ModelLaneKind,
    ModelLaneProviderKind, ModelLaneRecord, ModelLaneRecoveryState, ModelLaneRecoveryStatus,
    ModelLaneReplay, ModelLaneStatus, ModelLaneStore, NewModelLane,
    NewModelLaneCloudConsentReceipt, NewModelLaneCloudProjectionPlan,
    NewModelLaneRecoveryCheckpoint, RuntimeBinding,
};
use handshake_core::swarm_orchestration::operator_chat::{
    OperatorChatError, OperatorChatLaneKind, OperatorChatLaunchService,
    OperatorChatRoutingLifecycleRequest, OperatorChatRoutingStageRequest, OperatorChatSelection,
    OperatorChatSingleRunCloudConsentGrant, OperatorChatSingleRunCloudLaunchRequest,
    OperatorChatSingleRunCloudLaunched, OPERATOR_CHAT_FAILED_SINGLE_RUN_REVOKED_BY,
};
use handshake_core::swarm_orchestration::resource_scope::{
    ExactResourceScopeAttribution, OwnerAccountId, ResourceScope,
};
use handshake_core::swarm_orchestration::routing::ModelLaneRoutingAuthority;
use handshake_core::swarm_orchestration::routing_execution::ModelLaneRoutingExecutionContext;
use handshake_core::swarm_orchestration::{
    ByokCloudProvider, LiveSession, ModelInstanceId, ModelSessionFactory, ModelSessionState,
    RecordingSwarmSink, RunBudget, SessionTeardown, SpawnRequest, SwarmConfig, SwarmCoordinator, SwarmError,
};
use handshake_core::test_harness::crdt_workspace::{
    AuthenticatedModelLaneFixture, AuthenticatedModelLaneTestOperation,
};
use handshake_core::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;
use serde_json::json;
use uuid::Uuid;

async fn prepared_cloud_lane(
    harness: &Harness,
    run: &str,
    lane: &str,
    window: (String, String),
) -> ModelLaneRecord {
    prepared_cloud_lane_at(harness, run, lane, window, 0).await
}

async fn prepared_cloud_lane_at(
    harness: &Harness,
    run: &str,
    lane: &str,
    (from, until): (String, String),
    restart_generation: i64,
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
    let mut input = cloud_lane(run, lane);
    input.restart_generation = restart_generation;
    let (_, ready) = harness
        .as_create(
            harness
                .store
                .record_prepared_launch((currency_cloud_run(run, lane), input)),
        )
        .await
        .expect("launch through authenticated cloud and ordinary stores");
    assert_eq!(ready.status, ModelLaneStatus::Ready);
    assert_eq!(ready.restart_generation, restart_generation);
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
    ended: Option<&ModelLaneRecord>,
) {
    let replay = read
        .run_source_read_with_configured_registry(
            harness.capabilities.clone(),
            harness.store.replay_run(&ready.run_id),
        )
        .await
        .expect("owner reads the canonical ordinary lane");
    assert_eq!(
        replay.lanes.as_slice(),
        std::slice::from_ref(ended.unwrap_or(ready))
    );
    assert_lane_ledger(harness, ready, ended).await;
}

async fn assert_lane_ledger(harness: &Harness, ready: &ModelLaneRecord, ended: Option<&ModelLaneRecord>) {
    use handshake_core::storage::surreal::RowFilter;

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
    assert_eq!(events.len(), if ended.is_some() { 2 } else { 1 });
    for (index, record) in std::iter::once(ready).chain(ended).enumerate() {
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
            // The ledger keeps the ending, never the reason text that was given.
            assert_eq!(event["status"], record.status.as_str());
            assert_eq!(event["reason"], record.status.as_str());
        }
    }
}

/// Text a provider could return. It must never reach the ledger.
const PROVIDER_REASON: &str = "provider said: key sk-raw-text was rejected";

fn ordinary_reason(status: &ModelLaneStatus) -> &'static str {
    if *status == ModelLaneStatus::Completed {
        "completed"
    } else {
        PROVIDER_REASON
    }
}

async fn end_cloud(
    ctx: &CloudContext,
    lane: &str,
    status: ModelLaneStatus,
    reason: &str,
) -> Result<ModelLaneRecord, ModelLaneError> {
    ctx.as_create(async {
        Ok(ctx
            .store
            .record_lane_terminal_status(lane, status, reason)
            .await)
    })
    .await
    .expect("authenticate the original Workspace Create before attempting the ending")
}

async fn complete_cloud(
    ctx: &CloudContext,
    lane: &str,
    reason: &str,
) -> Result<ModelLaneRecord, ModelLaneError> {
    end_cloud(ctx, lane, ModelLaneStatus::Completed, reason).await
}

async fn revoke_cloud(
    harness: &Harness,
    lane: &ModelLaneRecord,
) -> Result<Vec<ModelLaneRecord>, ModelLaneError> {
    harness
        .as_update(harness.store.test_commit_cloud_consent_revocation(
            lane.consent_receipt_ref.as_deref().unwrap(),
            "operator-action://mt006/revoke-lane",
            "withdraw consent",
        ))
        .await
}

async fn cloud_ledger_kinds(harness: &Harness, run: &str) -> Vec<String> {
    let mut kinds = currency_kinds(
        &harness.storage.test_inspector(),
        "model_lane_cloud_event_ledger",
        "aggregate_kind",
        run,
    )
    .await;
    kinds.sort();
    kinds
}

fn count_kind(kinds: &[String], wanted: &str) -> usize {
    kinds.iter().filter(|kind| *kind == wanted).count()
}

/// One ending of a cloud lane, `status`, on its own two lanes: what refuses it, what commits it, and
/// what a later consent revocation does.
async fn check_cloud_completion(
    harness: &Harness,
    foreign: &CloudContext,
    read: &AuthenticatedModelLaneTestOperation,
    status: ModelLaneStatus,
) {
    let name = status.as_str();
    let reason = ordinary_reason(&status);
    let revoked = prepared_cloud_lane(
        harness,
        &format!("run-revoke-first-{name}"),
        &format!("lane-revoke-first-{name}"),
        valid_window(),
    )
    .await;
    assert_lane_history(harness, read, &revoked, None).await;
    let cancelled = revoke_cloud(harness, &revoked)
        .await
        .expect("revoke an admitted lane");
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0].lane_id, revoked.lane_id);
    assert_eq!(cancelled[0].status, ModelLaneStatus::Cancelled);
    assert_eq!(cancelled[0].failstate_code.as_deref(), Some("CX-MM-007"));
    let refused = end_cloud(&harness.ctx, &revoked.lane_id, status.clone(), reason)
        .await
        .expect_err("cannot end a lane after revocation");
    assert!(
        !refused.to_string().contains("HSK-CLOUD-CONSENT-EXPIRED"),
        "a revoked consent is not an expired one: {refused}"
    );
    // The replay shows the end that the revocation stored beside the lane; the lane keeps its only event.
    let replay = read
        .run_source_read_with_configured_registry(
            harness.capabilities.clone(),
            harness.store.replay_run(&revoked.run_id),
        )
        .await
        .expect("owner reads the revoked lane");
    assert_eq!(
        replay.lanes,
        [ModelLaneRecord { inner: cancelled[0].inner.clone(), ..revoked.clone() }]
    );
    assert_lane_ledger(harness, &revoked, None).await;

    let ready = prepared_cloud_lane(
        harness,
        &format!("run-end-{name}"),
        &format!("lane-end-{name}"),
        valid_window(),
    )
    .await;
    let lane = &ready.lane_id;
    assert_lane_history(harness, read, &ready, None).await;
    end_cloud(foreign, lane, status.clone(), reason)
        .await
        .expect_err("another authenticated workspace cannot end this lane");
    assert_lane_history(harness, read, &ready, None).await;
    let update = harness
        .as_update(async {
            Ok(harness
                .store
                .record_lane_terminal_status(lane, status.clone(), reason)
                .await)
        })
        .await
        .expect("authenticate the Workspace Update")
        .expect_err("an Update operation cannot end a lane");
    assert!(matches!(update, ModelLaneError::AuthorityDenied(_)), "{update}");
    assert_lane_history(harness, read, &ready, None).await;
    if status == ModelLaneStatus::Completed {
        complete_cloud(&harness.ctx, lane, "cancelled")
            .await
            .expect_err("completion reason must match the terminal transition");
        assert_lane_history(harness, read, &ready, None).await;
    }

    let (injected, attempted) = harness
        .as_create(async {
            Ok(harness
                .store
                .test_end_cloud_lane_without_workspace_fence(lane, status.clone(), reason)
                .await)
        })
        .await
        .expect("authenticate the publication counterfactual");
    assert!(
        injected,
        "workspace proof must be removed at the terminal CAS"
    );
    attempted.expect_err("run and lane fences alone cannot publish a Cloud ending");
    assert_lane_history(harness, read, &ready, None).await;

    let ended = end_cloud(&harness.ctx, lane, status.clone(), reason)
        .await
        .expect("end the live cloud lane");
    assert_eq!(ended.status, status);
    assert_eq!(ended.restart_generation, 0);
    assert_lane_history(harness, read, &ready, Some(&ended)).await;
    assert_eq!(
        end_cloud(&harness.ctx, lane, status.clone(), reason)
            .await
            .unwrap(),
        ended
    );
    let other = if status == ModelLaneStatus::Failed {
        ModelLaneStatus::Completed
    } else {
        ModelLaneStatus::Failed
    };
    let conflict = end_cloud(&harness.ctx, lane, other.clone(), ordinary_reason(&other))
        .await
        .expect_err("an ended lane cannot end differently");
    assert!(
        matches!(conflict, ModelLaneError::IdempotencyConflict(_)),
        "{conflict}"
    );
    assert_lane_history(harness, read, &ready, Some(&ended)).await;

    if status == ModelLaneStatus::Failed {
        // The consent is still valid, so only the replacement guard stops this restart.
        let mut restart = cloud_lane(&ready.run_id, lane);
        restart.restart_generation = 1;
        let refused = harness
            .as_create(harness.store.record_lane(restart))
            .await
            .expect_err("a failed cloud lane does not restart in place");
        assert!(
            refused.to_string().contains("Cloud replacement requires"),
            "{refused}"
        );
        assert_lane_history(harness, read, &ready, Some(&ended)).await;
    }

    let cancelled = revoke_cloud(harness, &ready)
        .await
        .expect("revocation still takes effect after the ending");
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
    let kinds = cloud_ledger_kinds(harness, &ready.run_id).await;
    assert_eq!(count_kind(&kinds, "consent_revocation"), 1);
    assert_eq!(count_kind(&kinds, "lane_terminal"), 0);
    assert_lane_history(harness, read, &ready, Some(&ended)).await;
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

/// The role that asks for the consent cannot also be named as its approver.
#[tokio::test]
async fn a_self_issued_role_label_approver_is_refused_at_write_time() {
    let harness = Harness::create("self-issued-consent").await;
    let (run, lane) = ("run-self-issued", "lane-self-issued");
    let plan = harness
        .as_create(harness.store.record_cloud_projection_plan(projection(
            run,
            lane,
            &harness.scope,
        )))
        .await
        .expect("persist projection");
    let (from, until) = valid_window();
    let rightful = receipt(
        run,
        lane,
        &plan.projection_plan_hash,
        &harness.scope,
        &from,
        &until,
    );
    // Only the named approver differs; the approving account stays the rightful one.
    let mut self_issued = rightful.clone();
    self_issued.approved_by_ref = format!("operator://{}/approval", self_issued.owner_session);

    let inspector = harness.storage.test_inspector();
    let authority = ("model_lane_cloud_authority", "kind");
    let ledger = ("model_lane_cloud_event_ledger", "aggregate_kind");
    let authority_before = currency_kinds(&inspector, authority.0, authority.1, run).await;
    let ledger_before = currency_kinds(&inspector, ledger.0, ledger.1, run).await;
    let refused = harness
        .as_create(harness.store.record_cloud_consent_receipt(self_issued))
        .await
        .expect_err("a self-issued approval is refused");
    assert!(refused.to_string().contains("is self-issued"), "{refused}");
    assert_eq!(
        currency_kinds(&inspector, authority.0, authority.1, run).await,
        authority_before
    );
    assert_eq!(
        currency_kinds(&inspector, ledger.0, ledger.1, run).await,
        ledger_before
    );
    let replay = harness
        .store
        .replay_cloud_consent_authority(run)
        .await
        .expect("replay after the refusal");
    assert!(replay.consent_receipts.is_empty());

    // The same receipt id and idempotency key are still free for the rightful approver.
    let accepted = harness
        .as_create(harness.store.record_cloud_consent_receipt(rightful))
        .await
        .expect("the rightful approver is accepted");
    let replay = harness
        .store
        .replay_cloud_consent_authority(run)
        .await
        .expect("replay the accepted consent");
    assert_eq!(replay.consent_receipts, vec![accepted]);
    harness.close().await;
}

/// A plan that delegates to a target it does not disclose is not stored. A plan that names its receipt admits no
/// launch with another receipt.
#[tokio::test]
async fn a_wider_audience_is_not_stored_and_a_receipt_the_plan_does_not_name_launches_nothing() {
    let harness = Harness::create("wider-audience").await;
    let inspector = harness.storage.test_inspector();
    let (run, lane) = ("run-wider-audience", "lane-wider-audience");
    let mut wider = projection(run, lane, &harness.scope);
    wider.export_delegation.audience_refs.push("provider://undisclosed/byok".into());
    let refused = harness.as_create(harness.store.record_cloud_projection_plan(wider)).await
        .expect_err("the audience is wider than the targets");
    assert!(matches!(&refused, ModelLaneError::InvalidInput(reason) if reason
        == "export_delegation.audience_refs must not widen beyond fan_out_targets: provider://undisclosed/byok is not a disclosed fan-out target"),
        "{refused:?}");
    for (table, kind) in [("model_lane_cloud_authority", "kind"), ("model_lane_cloud_event_ledger", "aggregate_kind")] {
        assert!(currency_kinds(&inspector, table, kind, run).await.is_empty(), "{table}");
    }

    let (from, until) = valid_window();
    for (run, lane, named) in [("run-other-receipt", "lane-other-receipt", false),
        ("run-named-receipt", "lane-named-receipt", true)] {
        let mut plan = projection(run, lane, &harness.scope);
        let rightful = receipt(run, lane, "", &harness.scope, &from, &until).consent_receipt_id;
        let authorized_by = if named { rightful.clone() } else { format!("{rightful}/other") };
        plan.export_delegation.authorization_receipt_ref = Some(authorized_by.clone());
        let plan = harness.as_create(harness.store.record_cloud_projection_plan(plan)).await.expect("store the plan");
        harness.as_create(harness.store.record_cloud_consent_receipt(receipt(
            run, lane, &plan.projection_plan_hash, &harness.scope, &from, &until,
        ))).await.expect("a receipt is stored as evidence");
        let launched = harness.as_create(harness.store.record_prepared_launch(
            (currency_cloud_run(run, lane), cloud_lane(run, lane)))).await;
        if named {
            assert_eq!(launched.expect("the plan names this receipt").1.status, ModelLaneStatus::Ready);
            continue;
        }
        let refused = launched.expect_err("the plan names another receipt");
        let expected = format!("CX-MM-007 cloud lane launch denied for run_id {run} lane_id {lane}: final cloud launch \
            insertion fence denied: model lane authority denied: CX-MM-007 ProjectionPlan {} is authorized by \
            {authorized_by}, not by ConsentReceipt {rightful}", plan.projection_plan_id);
        assert!(matches!(&refused, ModelLaneError::InvalidInput(reason) if *reason == expected), "{refused:?}");
        assert_eq!(currency_rows(&harness, run).await, (0, 0, 0, 0), "no run and no lane is stored");
    }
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
    check_cloud_completion(&harness, &switched, &read, ModelLaneStatus::Completed).await;
    drop(read);
    drop(switched);
    harness.close().await;
}

#[tokio::test]
async fn cloud_lane_ends_as_failed_or_cancelled_under_the_completion_rules() {
    let harness = Harness::create("end-lane").await;
    let foreign = harness.switched_context("end-lane-foreign").await;
    let read = owner_read(&harness).await;
    for status in [ModelLaneStatus::Failed, ModelLaneStatus::Cancelled] {
        Box::pin(check_cloud_completion(&harness, &foreign, &read, status)).await;
    }
    drop(read);
    drop(foreign);
    harness.close().await;
}

/// The stored v2 head names an event that no longer belongs to its lane's owner, so the database cannot
/// verify how the lane ended. A failed head is then cancelled like a live lane; a completed one still
/// stops the revocation.
#[tokio::test]
async fn cloud_revocation_cancels_an_unverifiable_failed_head_and_stops_at_a_completed_one() {
    let harness = Harness::create("unverifiable-head").await;
    for status in [ModelLaneStatus::Failed, ModelLaneStatus::Completed] {
        let name = status.as_str();
        let ready = prepared_cloud_lane(
            &harness,
            &format!("run-unverifiable-{name}"),
            &format!("lane-unverifiable-{name}"),
            valid_window(),
        )
        .await;
        let ended = end_cloud(&harness.ctx, &ready.lane_id, status.clone(), ordinary_reason(&status))
            .await
            .expect("end the live cloud lane");
        harness
            .storage
            .test_set_receipt_principal(&ended.event_ledger_event_id, &uuid::Uuid::now_v7().to_string())
            .await
            .expect("give the ending event another principal");
        let revocation = revoke_cloud(&harness, &ready).await;
        let kinds = cloud_ledger_kinds(&harness, &ready.run_id).await;
        if status == ModelLaneStatus::Failed {
            let cancelled = revocation.expect("an unverifiable failed head does not stop the revocation");
            assert_eq!(cancelled.len(), 1);
            assert_eq!(cancelled[0].lane_id, ready.lane_id);
            assert_eq!(cancelled[0].status, ModelLaneStatus::Cancelled);
            assert_eq!(cancelled[0].failstate_code.as_deref(), Some("CX-MM-007"));
            assert_eq!(count_kind(&kinds, "consent_revocation"), 1);
            assert_eq!(count_kind(&kinds, "lane_terminal"), 1);
        } else {
            let stopped = revocation.expect_err("an unverifiable completed head stops the revocation");
            assert!(
                stopped
                    .to_string()
                    .contains("HSK-CLOUD-COMPLETION-PROVENANCE-UNVERIFIABLE"),
                "{stopped}"
            );
            assert_eq!(count_kind(&kinds, "consent_revocation"), 0);
            assert_eq!(count_kind(&kinds, "lane_terminal"), 0);
        }
    }
    harness.close().await;
}

/// The Rust terminal guard is bypassed here, so the database alone decides. Each refusal is followed by a
/// valid ending of the same lane through the same path. The first pair differs only in the reason. The
/// lane record is a JSON string without a field rule on its status, so the lane receipt function is what
/// refuses the unknown status; its cloud rule and its general ending rule both list the allowed ones.
#[tokio::test]
async fn cloud_ending_rules_hold_in_the_database_without_the_rust_check() {
    let harness = Harness::create("raw-ending").await;
    let read = owner_read(&harness).await;
    let raw = |lane: String, status: &'static str, reason: &'static str| {
        let harness = &harness;
        async move {
            harness
                .as_create(async {
                    Ok(harness
                        .store
                        .test_end_cloud_lane_without_rust_check(&lane, status, reason)
                        .await)
                })
                .await
                .expect("authenticate the original Workspace Create")
        }
    };
    for (name, refused, accepted) in [
        ("reason", ("completed", "stopped"), ("completed", "completed", ModelLaneStatus::Completed)),
        ("status", ("abandoned", "abandoned"), ("failed", "failed", ModelLaneStatus::Failed)),
    ] {
        let ready = prepared_cloud_lane(
            &harness,
            &format!("run-raw-{name}"),
            &format!("lane-raw-{name}"),
            valid_window(),
        )
        .await;
        let kinds = cloud_ledger_kinds(&harness, &ready.run_id).await;
        let refusal = raw(ready.lane_id.clone(), refused.0, refused.1)
            .await
            .expect_err("the database refuses this ending");
        // The database either writes no row or reports an error. A Rust check would be another variant.
        assert!(
            matches!(&refusal, ModelLaneError::IdempotencyConflict(text) if text == "the raw ending was not stored")
                || matches!(&refusal, ModelLaneError::Surreal(SurrealStorageError::Database(_))),
            "{name}: {refusal:?}"
        );
        assert_lane_history(&harness, &read, &ready, None).await;
        assert_eq!(cloud_ledger_kinds(&harness, &ready.run_id).await, kinds);

        let (status, reason, stored) = accepted;
        raw(ready.lane_id.clone(), status, reason)
            .await
            .expect("the same path commits a valid ending");
        let ended = end_cloud(&harness.ctx, &ready.lane_id, stored.clone(), ordinary_reason(&stored))
            .await
            .expect("the production path reads the committed ending back");
        assert_eq!(ended.status, stored);
        assert_lane_history(&harness, &read, &ready, Some(&ended)).await;
        assert_eq!(cloud_ledger_kinds(&harness, &ready.run_id).await, kinds);
    }
    drop(read);
    harness.close().await;
}

/// Rust refuses the negative generation before the database sees it. The lower bound on
/// restart_generation in the schema therefore has no direct test.
#[tokio::test]
async fn cloud_lane_first_recorded_at_generation_one_can_end_and_a_negative_one_is_refused() {
    let harness = Harness::create("generation").await;
    let read = owner_read(&harness).await;
    for status in [
        ModelLaneStatus::Completed,
        ModelLaneStatus::Failed,
        ModelLaneStatus::Cancelled,
    ] {
        let name = status.as_str();
        let ready = prepared_cloud_lane_at(
            &harness,
            &format!("run-generation-{name}"),
            &format!("lane-generation-{name}"),
            valid_window(),
            1,
        )
        .await;
        let ended = end_cloud(&harness.ctx, &ready.lane_id, status.clone(), ordinary_reason(&status))
            .await
            .expect("end a lane first recorded at generation one");
        assert_eq!(ended.status, status);
        assert_eq!(ended.restart_generation, 1);
        assert_lane_history(&harness, &read, &ready, Some(&ended)).await;
    }
    let (run, lane) = ("run-generation-negative", "lane-generation-negative");
    let mut negative = cloud_lane(run, lane);
    negative.restart_generation = -1;
    let refused = harness
        .as_create(
            harness
                .store
                .record_prepared_launch((currency_cloud_run(run, lane), negative)),
        )
        .await
        .expect_err("a negative generation cannot launch");
    assert!(
        refused.to_string().contains("restart_generation must be non-negative"),
        "{refused}"
    );
    assert_eq!(currency_rows(&harness, run).await, (0, 0, 0, 0));
    drop(read);
    harness.close().await;
}

#[tokio::test]
async fn cloud_lane_ends_as_failed_or_cancelled_but_not_completed_after_its_consent_expired() {
    let harness = Harness::create("end-after-expiry").await;
    let read = owner_read(&harness).await;
    let mut lanes = Vec::new();
    for status in [ModelLaneStatus::Failed, ModelLaneStatus::Cancelled] {
        let name = status.as_str();
        let expires = chrono::Utc::now() + chrono::Duration::seconds(40);
        let ready = prepared_cloud_lane(
            &harness,
            &format!("run-expired-{name}"),
            &format!("lane-expired-{name}"),
            (valid_window().0, expires.to_rfc3339()),
        )
        .await;
        lanes.push((status, ready, expires));
    }
    for (status, ready, expires) in lanes {
        let wait = (expires - chrono::Utc::now()).to_std().unwrap_or_default();
        tokio::time::sleep(wait + std::time::Duration::from_secs(1)).await;
        assert!(chrono::Utc::now() > expires);
        let expired = complete_cloud(&harness.ctx, &ready.lane_id, "completed")
            .await
            .expect_err("an expired consent cannot complete a lane");
        assert!(
            matches!(&expired, ModelLaneError::AuthorityDenied(code) if code == "HSK-CLOUD-CONSENT-EXPIRED"),
            "{expired}"
        );
        assert_lane_history(&harness, &read, &ready, None).await;
        let ended = end_cloud(&harness.ctx, &ready.lane_id, status.clone(), PROVIDER_REASON)
            .await
            .expect("an expired consent does not keep a stopped lane open");
        assert_eq!(ended.status, status);
        assert_lane_history(&harness, &read, &ready, Some(&ended)).await;
    }
    drop(read);
    harness.close().await;
}

/// The completion is committed, but releasing its lane fence fails, so the caller gets an unsettled
/// write instead of the record. The consent has expired by then. Naming it expired would make the caller
/// record a failure for a completed lane.
#[tokio::test]
async fn cloud_completion_stored_without_an_answer_is_not_reported_as_an_expired_consent() {
    use handshake_core::storage::surreal::RowFilter;
    let harness = Harness::create("unanswered-completion").await;
    let read = owner_read(&harness).await;
    let expires = chrono::Utc::now() + chrono::Duration::seconds(40);
    let ready = prepared_cloud_lane(
        &harness,
        "run-unanswered",
        "lane-unanswered",
        (valid_window().0, expires.to_rfc3339()),
    )
    .await;
    let lane = &ready.lane_id;
    let control = harness
        .store
        .context_completion_test_control()
        .await
        .expect("completion control");
    let (committed, resume) = control.pause_next().expect("pause after the commit");
    let interrupt = async {
        tokio::time::timeout(std::time::Duration::from_secs(60), committed)
            .await
            .expect("the completion commits")
            .expect("the commit is observed");
        assert!(chrono::Utc::now() < expires, "consent expired before the commit");
        // Without its row the lane fence cannot be released. The login and its grant stay valid.
        let fences = harness
            .storage
            .test_inspector()
            .table_selector("model_lane_context_coordination")
            .await
            .expect("inspect the fences");
        let rows = harness
            .storage
            .test_inspector()
            .project(
                &fences,
                &[fences.field("state").expect("state field")],
                RowFilter::FieldEquals {
                    field: fences.field("domain_id").expect("domain_id field"),
                    value: lane.as_str().into(),
                },
            )
            .await
            .expect("read the lane fence");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values["state"], "held");
        harness
            .storage
            .test_mutator()
            .delete_row(&fences, rows[0].record_id.key_string().expect("fence key"))
            .await
            .expect("remove the lane fence");
        let wait = (expires - chrono::Utc::now()).to_std().unwrap_or_default();
        tokio::time::sleep(wait + std::time::Duration::from_secs(1)).await;
        assert!(chrono::Utc::now() > expires);
        resume.send(()).expect("resume the completion");
    };
    let (answer, ()) = tokio::join!(
        Box::pin(complete_cloud(&harness.ctx, lane, "completed")),
        Box::pin(interrupt)
    );
    let error = answer.expect_err("an unsettled completion has no answer");
    assert!(
        matches!(
            &error,
            ModelLaneError::Surreal(SurrealStorageError::TransactionSettlementPending { .. })
        ),
        "{error:?}"
    );
    let stored = complete_cloud(&harness.ctx, lane, "completed")
        .await
        .expect("a retry returns the stored completion");
    assert_eq!(stored.status, ModelLaneStatus::Completed);
    assert_lane_history(&harness, &read, &ready, Some(&stored)).await;
    drop(read);
    harness.close().await;
}

/// Two callers end one ready lane at the same time. The second must answer from the stored ending
/// instead of waiting for a workspace fence that an ended lane never gets, which took the whole
/// statement timeout and held the run fence against every other lane of the run.
#[tokio::test]
async fn concurrent_cloud_endings_of_one_lane_answer_at_once_and_free_the_run() {
    use handshake_core::storage::surreal::{observe_context_coordination_busy_for_test, RowFilter};
    // Well below the statement timeout of 300 seconds.
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

    let harness = Harness::create("concurrent-endings").await;
    let control = harness
        .store
        .context_completion_test_control()
        .await
        .expect("completion control");
    for (first, second) in [
        (ModelLaneStatus::Completed, ModelLaneStatus::Completed),
        (ModelLaneStatus::Failed, ModelLaneStatus::Failed),
        (ModelLaneStatus::Cancelled, ModelLaneStatus::Cancelled),
        (ModelLaneStatus::Completed, ModelLaneStatus::Failed),
        (ModelLaneStatus::Failed, ModelLaneStatus::Completed),
    ] {
        let case = format!("{}-{}", first.as_str(), second.as_str());
        let run = format!("run-both-{case}");
        let (lane, sibling) = (format!("lane-both-{case}"), format!("lane-sibling-{case}"));
        let (from, until) = valid_window();
        for id in [&lane, &sibling] {
            let plan = harness
                .as_create(
                    harness
                        .store
                        .record_cloud_projection_plan(projection(&run, id, &harness.scope)),
                )
                .await
                .expect("record projection");
            harness
                .as_create(harness.store.record_cloud_consent_receipt(receipt(
                    &run,
                    id,
                    &plan.projection_plan_hash,
                    &harness.scope,
                    &from,
                    &until,
                )))
                .await
                .expect("record consent");
        }
        let mut declared = currency_cloud_run(&run, &lane);
        declared.lane_ids.push(sibling.clone());
        harness
            .as_create(
                harness
                    .store
                    .record_prepared_launch((declared, cloud_lane(&run, &lane))),
            )
            .await
            .expect("launch the lane");
        harness
            .as_create(harness.store.record_lane(cloud_lane(&run, &sibling)))
            .await
            .expect("launch another lane of the same run");

        // The first ending holds the run and lane fences and stops before it commits its workspace fence.
        // The second is then seen waiting for the run fence, so it has already read the lane as ready.
        let (paused, resume) = control
            .pause_acquisition_after(2)
            .expect("pause at the workspace fence");
        let (start_second, second_may_start) = tokio::sync::oneshot::channel::<()>();
        let (busy_seen, mut busy) = tokio::sync::mpsc::unbounded_channel();
        let first_ending = end_cloud(&harness.ctx, &lane, first.clone(), ordinary_reason(&first));
        let second_ending = async {
            second_may_start.await.expect("the first ending is paused");
            observe_context_coordination_busy_for_test(
                busy_seen,
                end_cloud(&harness.ctx, &lane, second.clone(), ordinary_reason(&second)),
            )
            .await
        };
        let interleave = async {
            paused.await.expect("the first ending reaches the workspace fence");
            start_second.send(()).expect("start the second ending");
            let waiting = busy.recv().await.expect("the second ending waits");
            assert_eq!(waiting.domain_kind, "run", "{case}");
            assert_eq!(waiting.domain_id, run, "{case}");
            resume.send(()).expect("resume the first ending");
        };
        let (stored, answer, ()) = tokio::time::timeout(LIMIT, async {
            tokio::join!(
                Box::pin(first_ending),
                Box::pin(second_ending),
                Box::pin(interleave)
            )
        })
        .await
        .unwrap_or_else(|_| panic!("{case}: both endings answer well below the timeout"));
        let stored = stored.expect("the first ending is stored");
        assert_eq!(stored.status, first, "{case}");
        if first == second {
            assert_eq!(answer.expect("the same ending returns the stored record"), stored);
        } else {
            let conflict = answer.expect_err("an ended lane cannot end differently");
            assert!(
                matches!(conflict, ModelLaneError::IdempotencyConflict(_)),
                "{case}: {conflict}"
            );
        }

        let inspector = harness.storage.test_inspector();
        let fences = inspector
            .table_selector("model_lane_context_coordination")
            .await
            .expect("inspect the fences");
        let states = inspector
            .project(
                &fences,
                &[
                    fences.field("state").expect("state field"),
                    fences.field("domain_kind").expect("domain_kind field"),
                ],
                RowFilter::All,
            )
            .await
            .expect("read the fences");
        for kind in ["run", "lane", "workspace"] {
            assert!(
                states.iter().any(|row| row.values["domain_kind"] == kind),
                "{case}: no {kind} fence"
            );
        }
        assert!(
            states.iter().all(|row| row.values["state"] == "released"),
            "{case}: {states:?}"
        );

        let ended = tokio::time::timeout(
            LIMIT,
            end_cloud(
                &harness.ctx,
                &sibling,
                ModelLaneStatus::Completed,
                "completed",
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("{case}: another lane of the run is not delayed"))
        .expect("end another lane of the same run");
        assert_eq!(ended.status, ModelLaneStatus::Completed);

        let ledger = inspector
            .table_selector("kernel_event_ledger")
            .await
            .expect("inspect the ledger");
        for (id, head) in [(&lane, &stored), (&sibling, &ended)] {
            let events = inspector
                .project(
                    &ledger,
                    &[ledger.field("event_sequence").expect("event_sequence field")],
                    RowFilter::FieldEquals {
                        field: ledger.field("aggregate_id").expect("aggregate_id field"),
                        value: id.as_str().into(),
                    },
                )
                .await
                .expect("read the lane events");
            assert_eq!(events.len(), 2, "{case}: one launch and one ending of {id}");
            assert_eq!(
                end_cloud(&harness.ctx, id, head.status.clone(), ordinary_reason(&head.status))
                    .await
                    .expect("a repeated ending returns the stored record"),
                *head
            );
        }
    }
    harness.close().await;
}

/// Cloud endings of different runs share only the workspace fence. The first takes the free fence but has
/// not committed it when the second takes, uses and releases the same fence. The commit of the first is
/// then a write conflict, which must read as a busy fence and not as a write with an unknown outcome.
#[tokio::test]
async fn cloud_endings_of_two_runs_that_conflict_on_the_workspace_fence_both_end() {
    use handshake_core::storage::surreal::{observe_context_coordination_busy_for_test, RowFilter};
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

    let harness = Harness::create("workspace-conflict").await;
    let read = owner_read(&harness).await;
    let slow = prepared_cloud_lane(&harness, "run-slow", "lane-slow", valid_window()).await;
    let fast = prepared_cloud_lane(&harness, "run-fast", "lane-fast", valid_window()).await;
    let control = harness
        .store
        .context_completion_test_control()
        .await
        .expect("completion control");
    let (paused, resume) = control
        .pause_acquisition_after(2)
        .expect("pause at the workspace fence");
    let (busy_seen, mut busy) = tokio::sync::mpsc::unbounded_channel();
    let slow_ending = observe_context_coordination_busy_for_test(
        busy_seen,
        complete_cloud(&harness.ctx, &slow.lane_id, "completed"),
    );
    let overtake = async {
        paused.await.expect("the first ending reaches the workspace fence");
        let ended = complete_cloud(&harness.ctx, &fast.lane_id, "completed").await;
        resume.send(()).expect("resume the first ending");
        ended
    };
    let (slow_ended, fast_ended) = tokio::time::timeout(LIMIT, async {
        tokio::join!(Box::pin(slow_ending), Box::pin(overtake))
    })
    .await
    .expect("both endings answer well below the timeout");
    let fast_ended = fast_ended.expect("the second ending is stored");
    let slow_ended = slow_ended.expect("the conflicted ending is stored after another attempt");

    // The second ending had released the fence before the first went on, so only the conflict was busy.
    let mut waits = Vec::new();
    while let Ok(wait) = busy.try_recv() {
        waits.push(wait.domain_kind);
    }
    assert_eq!(waits, ["workspace"]);
    assert_lane_history(&harness, &read, &slow, Some(&slow_ended)).await;
    assert_lane_history(&harness, &read, &fast, Some(&fast_ended)).await;

    let inspector = harness.storage.test_inspector();
    let fences = inspector
        .table_selector("model_lane_context_coordination")
        .await
        .expect("inspect the fences");
    let states = inspector
        .project(
            &fences,
            &[fences.field("state").expect("state field")],
            RowFilter::All,
        )
        .await
        .expect("read the fences");
    // A run and a lane fence for each ending, and the shared workspace fence.
    assert!(states.len() >= 5, "{states:?}");
    assert!(
        states.iter().all(|row| row.values["state"] == "released"),
        "{states:?}"
    );
    drop(read);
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
            cloud_selection("anthropic", "claude-3-5-haiku", "openai"),
        ],
    };
    let client = reqwest::Client::new();
    // With a valid login: without one the route answers 403 too, whatever the header says.
    let cross_account = harness
        .account
        .apply(client.post(format!(
            "{base}/operator-chat/cloud/single-run/grant-launch"
        )))
        .header(
            "x-handshake-owner-account",
            OwnerAccountId::mint().to_string(),
        )
        .json(&request)
        .send()
        .await
        .expect("send cross-account assertion");
    assert_eq!(cross_account.status().as_u16(), 403);
    let refusal: serde_json::Value = cross_account.json().await.expect("scope refusal JSON");
    assert_eq!(refusal["error"], "RESOURCE_SCOPE_MISMATCH", "{refusal}");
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

// ---------------------------------------------------------------------------------------------
// One approved consent for several cloud lanes (SingleRun).
// ---------------------------------------------------------------------------------------------

const BATCH_FACTORY_FAILURE: &str = "deterministic batch factory failure";
const BATCH_TEARDOWN_FAILURE: &str = "deterministic batch teardown failure";
const BATCH_REVOKER: &str = "operator-action://mt006/revoke-batch";
const BATCH_REVOKE_REASON: &str = "withdraw the batch";

/// Runs a launch test with the stack that the unoptimized launch path needs.
fn run_batch_test<F, Fut>(name: &str, body: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()>,
{
    large_stack_support::run_on_large_stack(
        name,
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        body,
    );
}

#[derive(Clone, Debug)]
struct StartedLane {
    instance: ModelInstanceId,
    lane_id: String,
    process: Uuid,
}

/// Holds the teardown of every lane.
const ANY_CALL: usize = usize::MAX;

/// The factory calls are counted from 1. A number of 0 switches the behaviour off.
#[derive(Default)]
struct BatchProbe {
    calls: AtomicUsize,
    started: Mutex<Vec<StartedLane>>,
    failing_create: AtomicUsize,
    held_create: AtomicUsize,
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
    failing_teardown: AtomicUsize,
    held_teardown: AtomicUsize,
    teardown_arrived: tokio::sync::Notify,
}

impl BatchProbe {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn started(&self) -> Vec<StartedLane> {
        self.started.lock().expect("started lanes").clone()
    }
}

/// Stands in for the provider: it writes the real START, but no request leaves the test.
struct BatchFactory {
    ledger: LedgerBatcher,
    scope: ExactResourceScopeAttribution,
    probe: Arc<BatchProbe>,
}

#[async_trait]
impl ModelSessionFactory for BatchFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        let call = self.probe.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.probe.held_create.load(Ordering::SeqCst) == call {
            self.probe.arrived.notify_one();
            self.probe.release.notified().await;
        }
        if self.probe.failing_create.load(Ordering::SeqCst) == call {
            return Err(SwarmError::FactoryFailed(BATCH_FACTORY_FAILURE.into()));
        }
        let engine = match request.provider {
            Some(ProviderKind::OfficialCli) => ProcessEngineKind::OfficialCliBridge,
            _ => ProcessEngineKind::HelperSubprocess,
        };
        let process_id = ProcessOwnershipRecordId::new_v7();
        let os_pid = 62_000 + call as u32;
        let start = ProcessStart::new(engine, request.owner_role.clone(), request.owner_wp.clone())
            .with_process_uuid(process_id.as_uuid())
            .with_os_pid(os_pid)
            .with_parent_session_id(request.parent_session_id.clone())
            .with_wp_id(request.wp_id.clone().expect("batch request names its WP"))
            .with_mt_id(request.mt_id.clone().expect("batch request names its MT"))
            .with_metadata_jsonb(json!({
                "owner_account_id": self.scope.owner_account_id.to_string(),
                "actor_principal_id": self.scope.actor_principal_id.to_string(),
                "authenticated_session_id": self.scope.authenticated_session_id.to_string(),
                "access_space_id": self.scope.access_space_id.to_string(),
                "workspace_id": self.scope.workspace_id.to_string(),
            }));
        self.ledger
            .record_start(start)
            .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
        self.probe.started.lock().expect("started lanes").push(StartedLane {
            instance: request.instance_id,
            lane_id: request
                .dexterity_launch
                .as_ref()
                .expect("batch request has a launch contract")
                .lane_id
                .clone(),
            process: process_id.as_uuid(),
        });
        let probe = self.probe.clone();
        let teardown: SessionTeardown = Arc::new(move || {
            let probe = probe.clone();
            Box::pin(async move {
                let held = || [call, ANY_CALL].contains(&probe.held_teardown.load(Ordering::SeqCst));
                if held() {
                    probe.teardown_arrived.notify_one();
                    while held() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
                if probe.failing_teardown.load(Ordering::SeqCst) == call {
                    return Err(SwarmError::LedgerFailed(BATCH_TEARDOWN_FAILURE.into()));
                }
                Ok(())
            })
        });
        Ok(LiveSession::new(
            Arc::new(IdleRuntime::new()),
            ModelId::new_v7(),
            CancellationToken::new(),
            teardown,
            process_id,
            os_pid,
        ))
    }
}

/// A loaded model that answers nothing. These tests are about starting and ending lanes.
struct IdleRuntime {
    capabilities: ModelCapabilities,
    kv: KvCacheHandle,
    lora: LoraStackHandle,
    steering: SteeringHookHandle,
}

impl IdleRuntime {
    fn new() -> Self {
        Self {
            capabilities: ModelCapabilities::default(),
            kv: KvCacheHandle::new("mt006-batch-kv"),
            lora: LoraStackHandle::new("mt006-batch-lora"),
            steering: SteeringHookHandle::new("mt006-batch-steering"),
        }
    }
}

#[async_trait]
impl ModelRuntime for IdleRuntime {
    async fn load(
        &mut self,
        _spec: handshake_core::model_runtime::LoadSpec,
    ) -> Result<ModelId, ModelRuntimeError> {
        Ok(ModelId::new_v7())
    }

    async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> {
        Ok(())
    }

    fn generate(&self, _request: GenerateRequest) -> TokenStream {
        Box::pin(futures::stream::empty())
    }

    async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        Ok(Score {
            token_logprobs: Vec::new(),
            mean_logprob: 0.0,
        })
    }

    async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
        Ok(Embedding { vector: Vec::new() })
    }

    fn capabilities(&self, _id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> {
        Ok(&self.capabilities)
    }

    fn kv_cache(&self, _id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> {
        Ok(self.kv.clone())
    }

    fn lora_stack(&self, _id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> {
        Ok(self.lora.clone())
    }

    fn steering_hooks(&self, _id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> {
        Ok(self.steering.clone())
    }

    fn cancel(&self, token: CancellationToken) {
        token.cancel();
    }
}

/// The production process store, which can refuse the STOP of one process as an outage would.
struct StopOutageStore {
    inner: SurrealProcessLedgerStore,
    refused_stop: Arc<Mutex<Option<Uuid>>>,
}

#[async_trait]
impl ProcessLedgerStore for StopOutageStore {
    async fn preflight(&self) -> Result<(), ProcessLedgerError> {
        self.inner.preflight().await
    }

    fn row_admission(&self) -> RowAdmissionCheck {
        self.inner.row_admission()
    }

    async fn write_batch(&self, events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
        let refused = *self.refused_stop.lock().expect("refused STOP");
        if events.iter().any(|event| {
            event.kind() == LedgerEventKind::Stop && Some(event.process_uuid()) == refused
        }) {
            return Err(ProcessLedgerError::Store(
                "deterministic STOP outage".to_owned(),
            ));
        }
        self.inner.write_batch(events).await
    }
}

/// The product service over the production ledger writer, with only the provider replaced.
struct BatchRig {
    service: Arc<OperatorChatLaunchService>,
    coordinator: Arc<SwarmCoordinator>,
    probe: Arc<BatchProbe>,
    refused_stop: Arc<Mutex<Option<Uuid>>>,
    ledger: LedgerBatcher,
    writer: tokio::task::JoinHandle<Result<(), ProcessLedgerError>>,
}

impl BatchRig {
    async fn new(
        storage: &SurrealStorage,
        store: ModelLaneStore,
        scope: &ResourceScope,
        max_lanes: usize,
    ) -> Self {
        Self::with_config(
            storage,
            store,
            scope,
            SwarmConfig::new(RunBudget::defaulted(max_lanes).with_concurrency(max_lanes)),
        )
        .await
    }

    async fn with_config(
        storage: &SurrealStorage,
        store: ModelLaneStore,
        scope: &ResourceScope,
        config: SwarmConfig,
    ) -> Self {
        let refused_stop = Arc::new(Mutex::new(None));
        let (ledger, writer) = LedgerBatcher::spawn(
            Arc::new(StopOutageStore {
                inner: SurrealProcessLedgerStore::open(storage.clone())
                    .await
                    .expect("open the production process ledger"),
                refused_stop: refused_stop.clone(),
            }),
            Arc::new(NoopOverflowSink),
            LedgerBatcherConfig::default(),
        );
        let probe = Arc::new(BatchProbe::default());
        let coordinator = Arc::new(SwarmCoordinator::new_with_model_lane_store(
            config.with_teardown_timeout(Duration::from_secs(60)),
            Arc::new(BatchFactory {
                ledger: ledger.clone(),
                scope: ExactResourceScopeAttribution::try_from_resource_scope(scope)
                    .expect("exact batch scope"),
                probe: probe.clone(),
            }),
            Arc::new(RecordingSwarmSink::new()),
            ledger.clone(),
            store,
        ));
        let service = Arc::new(OperatorChatLaunchService::new(
            coordinator.clone(),
            ModelCatalog::empty(),
            Arc::new(NoEgressRecorder),
        ));
        Self {
            service,
            coordinator,
            probe,
            refused_stop,
            ledger,
            writer,
        }
    }

    async fn of(harness: &Harness) -> Self {
        Self::new(&harness.storage, harness.store.clone(), &harness.scope, 4).await
    }

    async fn close(self) {
        let outcome = handshake_core::process_ledger::drain_and_join_ledger_writer(
            &self.ledger,
            self.writer,
            Duration::from_secs(5),
        )
        .await;
        assert!(
            matches!(outcome, LedgerDrainJoinOutcome::Flushed),
            "flush the batch process ledger"
        );
    }
}

/// A checkout of its own: the locks are machine-wide, so no two tests may share one.
struct BatchCheckout {
    dir: PathBuf,
    worktree: String,
}

impl BatchCheckout {
    fn new() -> Self {
        let id = Uuid::now_v7();
        let dir = std::env::temp_dir().join(format!("handshake-mt006-batch-{id}"));
        std::fs::create_dir_all(dir.join(".git")).expect("create batch checkout marker");
        Self {
            dir,
            worktree: format!("wt-mt006-batch-{id}"),
        }
    }

    fn cloud(&self, provider: &str, model: &str) -> OperatorChatSelection {
        OperatorChatSelection {
            working_dir: self.dir.to_string_lossy().into_owned(),
            worktree_id: Some(self.worktree.clone()),
            ..cloud_selection(provider, model, "batch")
        }
    }

    fn two_providers(&self) -> Vec<OperatorChatSelection> {
        vec![
            self.cloud("openai", "gpt-4o-mini"),
            self.cloud("anthropic", "claude-3-5-haiku"),
        ]
    }

    fn three_lanes(&self) -> Vec<OperatorChatSelection> {
        let mut selections = self.two_providers();
        selections.push(self.cloud("openai", "gpt-4o"));
        selections
    }

    fn cli(&self) -> OperatorChatSelection {
        OperatorChatSelection {
            lane_kind: OperatorChatLaneKind::Cli,
            cloud_provider: None,
            cli_provider: Some("codex".into()),
            ..self.cloud("openai", "gpt-5-codex")
        }
    }
}

impl Drop for BatchCheckout {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs a service or coordinator call under the login's workspace Create.
async fn create_as<T>(harness: &Harness, operation: impl Future<Output = T>) -> T {
    harness
        .as_create(async { Ok(operation.await) })
        .await
        .expect("authenticate the workspace Create")
}

/// As [`create_as`], under the login's workspace Update.
async fn update_as<T>(harness: &Harness, operation: impl Future<Output = T>) -> T {
    harness
        .as_update(async { Ok(operation.await) })
        .await
        .expect("authenticate the workspace Update")
}

fn batch_consent_id(run: &str) -> String {
    format!("cloud-consent-receipt://{run}/single-run")
}

/// What the Operator approves for a whole run. The service or [`bind_grant`] adds the lanes.
fn batch_grant(scope: &ResourceScope, run: &str) -> OperatorChatSingleRunCloudConsentGrant {
    let (valid_from_utc, valid_until_utc) = valid_window();
    let mut projection_plan = projection(run, "lane-template", scope);
    projection_plan.projection_plan_id = format!("cloud-projection-plan://{run}/single-run");
    projection_plan.idempotency_key = format!("idem-projection-{run}-single-run");
    without_lane_identity(&mut projection_plan);
    OperatorChatSingleRunCloudConsentGrant {
        projection_plan,
        consent_receipt_id: batch_consent_id(run),
        approved_by_ref: "operator-action://mt006/batch-approval".into(),
        approved_at_utc: valid_from_utc.clone(),
        valid_from_utc,
        valid_until_utc,
        consent_idempotency_key: format!("idem-consent-{run}-single-run"),
        diagnostic_payload: json!({"provider_call_attempted": false}),
    }
}

fn without_lane_identity(plan: &mut NewModelLaneCloudProjectionPlan) {
    plan.consent_scope = ModelLaneCloudConsentScope::SingleRun;
    plan.lane_id = None;
    plan.model_session_id = None;
    plan.provider_kind = None;
    plan.requested_model_id = None;
}

fn batch_request(
    scope: &ResourceScope,
    run: &str,
    selections: Vec<OperatorChatSelection>,
) -> OperatorChatSingleRunCloudLaunchRequest {
    OperatorChatSingleRunCloudLaunchRequest {
        grant: batch_grant(scope, run),
        selections,
    }
}

async fn launch_batch(
    harness: &Harness,
    rig: &BatchRig,
    request: OperatorChatSingleRunCloudLaunchRequest,
) -> Result<OperatorChatSingleRunCloudLaunched, OperatorChatError> {
    create_as(harness, rig.service.launch_single_run_cloud_consent(request)).await
}

fn contract(request: &mut SpawnRequest) -> &mut DexterityLaunchContract {
    request
        .dexterity_launch
        .as_mut()
        .expect("batch request has a launch contract")
}

/// The six values of a launch that its consent must name.
fn binding_of(request: &SpawnRequest) -> ModelLaneCloudConsentTargetBinding {
    let contract = request
        .dexterity_launch
        .as_ref()
        .expect("batch request has a launch contract");
    ModelLaneCloudConsentTargetBinding {
        lane_id: contract.lane_id.clone(),
        model_session_id: dexterity_spawn_model_session_id(request),
        provider_kind: match request.byok_cloud_provider {
            Some(ByokCloudProvider::OpenAi) => "openai".into(),
            Some(ByokCloudProvider::Anthropic) => "anthropic".into(),
            None => panic!("batch request without a cloud provider"),
        },
        requested_model_id: format!(
            "model://dexterity/byok_cloud/{}",
            request.cloud_model_name.as_deref().expect("cloud model")
        ),
        capability_snapshot_ref: contract.effective_capability_snapshot_ref.clone(),
        provider_endpoint_ref: contract.adapter_id.clone(),
    }
}

fn endpoints(bindings: &[ModelLaneCloudConsentTargetBinding]) -> Vec<String> {
    bindings
        .iter()
        .map(|binding| format!("provider-endpoint://{}", binding.provider_endpoint_ref))
        .collect()
}

fn bind_grant(
    grant: &mut OperatorChatSingleRunCloudConsentGrant,
    bindings: Vec<ModelLaneCloudConsentTargetBinding>,
) {
    let plan = &mut grant.projection_plan;
    plan.fan_out_targets = endpoints(&bindings);
    plan.export_delegation.audience_refs = plan.fan_out_targets.clone();
    plan.target_bindings = bindings;
}

/// The launch requests that the service would build for this grant.
fn batch_spawns(
    rig: &BatchRig,
    grant: &OperatorChatSingleRunCloudConsentGrant,
    selections: &[OperatorChatSelection],
) -> Vec<SpawnRequest> {
    let plan = &grant.projection_plan;
    let run = plan.run_id.as_str();
    selections
        .iter()
        .map(|selection| {
            let mut request = rig
                .service
                .build_spawn_request(selection)
                .expect("build a cloud launch");
            let contract = contract(&mut request);
            contract.run_id = run.to_owned();
            contract.trace_id = plan.trace_id.clone();
            contract.run_span_id = format!("span-{run}-run");
            contract.event_ledger_stream_id = plan.event_ledger_stream_id.clone();
            contract.artifact_namespace = format!("artifact://operator-chat/{run}");
            contract.memory_pack_ref = format!("memory-pack://operator-chat/{run}");
            contract.memory_pack_hash = plan.payload_sha256.clone();
            contract.budget_summary_ref = format!("budget://operator-chat/{run}");
            contract.projection_plan_ref = Some(plan.projection_plan_id.clone());
            contract.consent_receipt_ref = Some(grant.consent_receipt_id.clone());
            request
        })
        .collect()
}

/// Stores the consent for exactly these lanes and returns their launches, so that a test can change one of them.
async fn approved_batch(
    harness: &Harness,
    rig: &BatchRig,
    mut grant: OperatorChatSingleRunCloudConsentGrant,
    selections: &[OperatorChatSelection],
) -> Vec<SpawnRequest> {
    let requests = batch_spawns(rig, &grant, selections);
    bind_grant(&mut grant, requests.iter().map(binding_of).collect());
    create_as(harness, rig.service.grant_single_run_cloud_consent(grant))
        .await
        .expect("store the approved consent");
    requests
}

/// Runs `act` while the held factory call waits, then lets it go on.
async fn while_a_create_is_held<T, R>(
    rig: &BatchRig,
    launch: impl Future<Output = T>,
    act: impl Future<Output = R>,
) -> (T, R) {
    let act = async {
        tokio::time::timeout(Duration::from_secs(60), rig.probe.arrived.notified())
            .await
            .expect("the held factory call is reached");
        let result = act.await;
        rig.probe.release.notify_one();
        result
    };
    tokio::join!(launch, act)
}

async fn wait_until<F, Fut>(what: &str, mut ready: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(30), async {
        while !ready().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

async fn serve_batch(harness: &Harness, rig: &BatchRig) -> (String, tokio::task::JoinHandle<()>) {
    let state = OperatorChatState::production()
        .with_launch_service(rig.service.clone())
        .with_account_bootstrap(harness.bootstrap.clone());
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope)
        .expect("exact server scope");
    start_scoped_server(state, exact).await
}

async fn post_batch(
    harness: &Harness,
    base: &str,
    action: &str,
    body: &impl serde::Serialize,
) -> (u16, serde_json::Value) {
    let response = harness
        .account
        .apply(reqwest::Client::new().post(format!("{base}/operator-chat/cloud/single-run/{action}")))
        .json(body)
        .send()
        .await
        .expect("send the single-run request");
    let status = response.status().as_u16();
    (status, response.json().await.expect("single-run JSON answer"))
}

/// A launch by somebody else in the same checkout, through a command line program.
async fn foreign_launch(
    harness: &Harness,
    rig: &BatchRig,
    checkout: &BatchCheckout,
) -> Result<ModelInstanceId, SwarmError> {
    let request = rig
        .service
        .build_spawn_request(&checkout.cli())
        .expect("build the foreign launch");
    create_as(harness, rig.coordinator.spawn_session(request)).await
}

fn is_checkout_conflict<T>(result: &Result<T, SwarmError>) -> bool {
    matches!(result, Err(SwarmError::CheckoutLeaseConflict { .. }))
}

async fn end_session(harness: &Harness, rig: &BatchRig, instance: ModelInstanceId) {
    create_as(harness, rig.coordinator.cancel_session(instance, "batch test ends the lane"))
        .await
        .expect("end the session");
}

async fn stop_count(harness: &Harness, process: Uuid) -> usize {
    let inspector = harness.storage.test_inspector();
    let ledger = inspector
        .table_selector("kernel_event_ledger")
        .await
        .expect("inspect the event ledger");
    inspector
        .project(
            &ledger,
            &[ledger.field("event_type").expect("event_type field")],
            RowFilter::FieldEquals {
                field: ledger.field("aggregate_id").expect("aggregate_id field"),
                value: process.to_string().as_str().into(),
            },
        )
        .await
        .expect("project the events of one process")
        .into_iter()
        .filter(|row| row.values["event_type"] == "PROCESS_STOP")
        .count()
}

/// The lane is gone, with exactly one STOP and one cleanup receipt.
async fn assert_ended_once(harness: &Harness, rig: &BatchRig, lane: &StartedLane) {
    assert!(
        rig.coordinator.session_state(lane.instance).is_none(),
        "{lane:?} is still registered"
    );
    assert_eq!(stop_count(harness, lane.process).await, 1, "STOPs of {lane:?}");
    // Read as the store itself: no login may read a cleanup receipt as an ordinary source.
    let receipts = harness
        .store
        .test_cleanup_receipts_bounded(64)
        .await
        .expect("read the cleanup receipts");
    assert_eq!(
        receipts
            .iter()
            .filter(|receipt| receipt.instance_id == lane.instance.to_string())
            .count(),
        1,
        "cleanup receipts of {lane:?}"
    );
}

async fn replay_batch(harness: &Harness, run: &str) -> ModelLaneReplay {
    owner_read(harness)
        .await
        .run_source_read_with_configured_registry(
            harness.capabilities.clone(),
            harness.store.replay_run(run),
        )
        .await
        .expect("read the run of the batch")
}

fn status_of(replay: &ModelLaneReplay, lane_id: &str) -> Option<ModelLaneStatus> {
    replay
        .lanes
        .iter()
        .find(|lane| lane.lane_id == lane_id)
        .map(|lane| lane.status.clone())
}

/// (cloud_run rows, cloud_lane rows, their ledger entries).
async fn cloud_rows(harness: &Harness, run: &str) -> (usize, usize, usize) {
    let (runs, lanes, ledger, _) = currency_rows(harness, run).await;
    (runs, lanes, ledger)
}

async fn authority_kinds(harness: &Harness, run: &str) -> Vec<String> {
    let mut kinds = currency_kinds(
        &harness.storage.test_inspector(),
        "model_lane_cloud_authority",
        "kind",
        run,
    )
    .await;
    kinds.sort();
    kinds
}

async fn assert_nothing_stored(harness: &Harness, run: &str) {
    assert_eq!(authority_kinds(harness, run).await, Vec::<String>::new());
    assert_eq!(currency_rows(harness, run).await, (0, 0, 0, 0));
}

async fn consent_status(harness: &Harness, run: &str) -> (ModelLaneCloudConsentReceiptStatus, Option<String>) {
    let replay = harness
        .store
        .replay_cloud_consent_authority(run)
        .await
        .expect("read the consent of the batch");
    assert_eq!(replay.projection_plans.len(), 1);
    assert_eq!(replay.consent_receipts.len(), 1);
    let consent = &replay.consent_receipts[0];
    (consent.status.clone(), consent.revocation_ref.clone())
}

/// The error of the launch itself, also when its clean-up is reported with it.
fn launch_error(error: &OperatorChatError) -> String {
    match error {
        OperatorChatError::SingleRunCleanupIncomplete { launch, .. } => launch.to_string(),
        other => other.to_string(),
    }
}

/// The database refused the row. A Rust check would be another variant. The accepted neighbour of every case shows
/// that the named difference caused the refusal.
fn assert_database_refused<T: std::fmt::Debug>(case: &str, result: Result<T, ModelLaneError>) {
    let error = result.expect_err(case);
    assert!(
        matches!(
            &error,
            ModelLaneError::Surreal(
                SurrealStorageError::Database(_)
                    | SurrealStorageError::TransactionCommit(_)
                    | SurrealStorageError::InvalidCloudModelLaneRecord {
                        reason: "authority write returned no unique row"
                    }
            )
        ),
        "{case}: {error:?}"
    );
}

/// Red when the SingleRun branch of `ensure_cloud_target_binding` or of `fn::wp012_cloud_record_identity` refuses
/// a listed lane, when `write_cloud_run_record` refuses the second lane of a run, or when the lanes lock the
/// checkout one by one instead of sharing the lock of their batch. Red too when the first ending of a lane frees it.
#[test]
fn one_consent_launches_two_cloud_lanes_of_two_providers_over_http() {
    run_batch_test("batch-two-lanes", || async {
        let run = "run-batch-two";
        let harness = Harness::create("batch-two").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let (base, server) = serve_batch(&harness, &rig).await;

        // What the caller claims about lanes and endpoints is replaced by what the server built.
        let mut request = batch_request(&harness.scope, run, checkout.two_providers());
        request.grant.projection_plan.target_bindings = vec![ModelLaneCloudConsentTargetBinding {
            lane_id: "lane-caller-injected".into(),
            model_session_id: "session-caller-injected".into(),
            provider_kind: "openai".into(),
            requested_model_id: "model-caller-injected".into(),
            capability_snapshot_ref: "capability-caller-injected".into(),
            provider_endpoint_ref: "endpoint-caller-injected".into(),
        }];
        request.grant.projection_plan.fan_out_targets =
            vec!["provider-endpoint://caller-injected".into()];
        let (status, body) = post_batch(&harness, &base, "grant-launch", &request).await;
        assert_eq!(status, 200, "{body}");
        let launched: OperatorChatSingleRunCloudLaunched =
            serde_json::from_value(body).expect("launch answer");

        let started = rig.probe.started();
        assert_eq!((rig.probe.calls(), started.len()), (2, 2));
        assert_eq!(
            launched.instance_ids,
            started.iter().map(|lane| lane.instance.to_string()).collect::<Vec<_>>()
        );
        let mut bound: Vec<_> = launched.target_bindings.iter().map(|b| b.lane_id.clone()).collect();
        let mut lanes: Vec<_> = started.iter().map(|lane| lane.lane_id.clone()).collect();
        bound.sort();
        lanes.sort();
        assert_eq!(bound, lanes);
        let mut providers: Vec<_> =
            launched.target_bindings.iter().map(|b| b.provider_kind.as_str()).collect();
        providers.sort();
        assert_eq!(providers, ["anthropic", "openai"]);

        let stored = harness
            .store
            .replay_cloud_consent_authority(run)
            .await
            .expect("read the stored consent");
        assert_eq!((stored.projection_plans.len(), stored.consent_receipts.len()), (1, 1));
        assert_eq!(stored.projection_plans[0].target_bindings, launched.target_bindings);
        assert_eq!(stored.consent_receipts[0].target_bindings, launched.target_bindings);
        assert_eq!(cloud_rows(&harness, run).await, (1, 2, 3));
        let replay = replay_batch(&harness, run).await;
        let mut named = replay.run.lane_ids.clone();
        named.sort();
        assert_eq!(named, lanes);
        for lane in &lanes {
            assert_eq!(status_of(&replay, lane), Some(ModelLaneStatus::Ready));
        }

        assert!(is_checkout_conflict(&foreign_launch(&harness, &rig, &checkout).await));
        end_session(&harness, &rig, started[0].instance).await;
        assert_ended_once(&harness, &rig, &started[0]).await;
        assert!(rig.coordinator.session_state(started[1].instance).is_some());
        assert_eq!(stop_count(&harness, started[1].process).await, 0);
        assert!(is_checkout_conflict(&foreign_launch(&harness, &rig, &checkout).await));
        end_session(&harness, &rig, started[1].instance).await;
        assert_ended_once(&harness, &rig, &started[1]).await;
        let foreign = foreign_launch(&harness, &rig, &checkout)
            .await
            .expect("the checkout is free after the last STOP");
        end_session(&harness, &rig, foreign).await;

        server.abort();
        let _ = server.await;
        rig.close().await;
        harness.close().await;
    });
}

/// Red when `single_run_endpoints` or the bindings merge two lanes of one provider, when only the first two lanes
/// can join the run, or when the revocation misses a lane.
#[test]
fn one_consent_launches_three_cloud_lanes_over_http() {
    run_batch_test("batch-three-lanes", || async {
        let run = "run-batch-three";
        let harness = Harness::create("batch-three").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let (base, server) = serve_batch(&harness, &rig).await;

        let request = batch_request(&harness.scope, run, checkout.three_lanes());
        let (status, body) = post_batch(&harness, &base, "grant-launch", &request).await;
        assert_eq!(status, 200, "{body}");
        let launched: OperatorChatSingleRunCloudLaunched =
            serde_json::from_value(body).expect("launch answer");
        let started = rig.probe.started();
        assert_eq!((rig.probe.calls(), started.len(), launched.target_bindings.len()), (3, 3, 3));
        let models: std::collections::BTreeSet<_> = launched
            .target_bindings
            .iter()
            .map(|binding| binding.requested_model_id.as_str())
            .collect();
        assert_eq!(models.len(), 3);

        let stored = harness
            .store
            .replay_cloud_consent_authority(run)
            .await
            .expect("read the stored consent");
        let mut disclosed = stored.consent_receipts[0].fan_out_targets.clone();
        disclosed.sort();
        assert_eq!(
            disclosed,
            [
                "provider-endpoint://anthropic_byok",
                "provider-endpoint://openai_byok",
                "provider-endpoint://openai_byok",
            ]
        );
        assert_eq!(cloud_rows(&harness, run).await, (1, 3, 4));
        let replay = replay_batch(&harness, run).await;
        assert_eq!((replay.run.lane_ids.len(), replay.lanes.len()), (3, 3));

        let (status, body) = post_batch(
            &harness,
            &base,
            "revoke",
            &json!({
                "consent_receipt_id": launched.consent_receipt_id,
                "revoked_by_ref": BATCH_REVOKER,
                "reason": BATCH_REVOKE_REASON,
            }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["cancelled_lanes"].as_array().map(Vec::len), Some(3), "{body}");
        for lane in &started {
            assert_ended_once(&harness, &rig, lane).await;
        }
        assert_eq!(
            consent_status(&harness, run).await,
            (ModelLaneCloudConsentReceiptStatus::Revoked, Some(BATCH_REVOKER.into()))
        );

        server.abort();
        let _ = server.await;
        rig.close().await;
        harness.close().await;
    });
}

/// The caller's hash, summary and content are wrong on purpose. Red when `launch_single_run_cloud_consent_for_scope`
/// stores one of them, when the hash does not cover the stored content, when the entries are not in the order sent, or
/// when an entry holds more than the content of a single lane, such as the prompt.
#[test]
fn the_content_of_several_cloud_lanes_and_its_hash_come_from_the_server() {
    use handshake_core::swarm_orchestration::operator_chat::OPERATOR_CHAT_SURFACE_ID;
    use handshake_storage_support::canonical_json::canonical_json_bytes;
    use sha2::{Digest, Sha256};
    run_batch_test("batch-content-hash", || async {
        let run = "run-batch-content-hash";
        let harness = Harness::create("batch-content-hash").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let (base, server) = serve_batch(&harness, &rig).await;

        let mut selections = checkout.three_lanes();
        for (index, selection) in selections.iter_mut().enumerate() {
            selection.prompt = format!("prompt that is not stored {index}");
        }
        let mut request = batch_request(&harness.scope, run, selections.clone());
        let callers_hash = "f".repeat(64);
        let plan = &mut request.grant.projection_plan;
        plan.payload_sha256 = callers_hash.clone();
        plan.redaction_summary = "summary of the caller".into();
        plan.diagnostic_payload = json!({"payload": "content of the caller", "note": "kept"});
        let (status, body) = post_batch(&harness, &base, "grant-launch", &request).await;
        assert_eq!(status, 200, "{body}");
        let launched: OperatorChatSingleRunCloudLaunched =
            serde_json::from_value(body).expect("launch answer");

        let stored = harness
            .store
            .replay_cloud_consent_authority(run)
            .await
            .expect("read the stored consent");
        assert_eq!(stored.projection_plans.len(), 1);
        let plan = &stored.projection_plans[0];
        let expected: Vec<_> = selections
            .iter()
            .map(|selection| {
                let model = format!("model://dexterity/byok_cloud/{}", selection.model_id);
                let binding = launched
                    .target_bindings
                    .iter()
                    .find(|binding| binding.requested_model_id == model)
                    .expect("the binding of the lane");
                json!({
                    "schema_id": "hsk.operator_chat_cloud_projection@1",
                    "surface": OPERATOR_CHAT_SURFACE_ID,
                    "run_id": run,
                    "lane_id": binding.lane_id,
                    "trace_id": plan.trace_id,
                    "model_session_id": binding.model_session_id,
                    "provider_kind": selection.cloud_provider,
                    "requested_model_id": model,
                    "prompt_sha256": format!("{:x}", Sha256::digest(selection.prompt.as_bytes())),
                    "working_dir": selection.working_dir,
                    "worktree_id": selection.worktree_id,
                    "context_bundle_id":
                        format!("context-bundle://dexterity/{}", selection.parent_session_id),
                })
            })
            .collect();
        assert_eq!(plan.diagnostic_payload, json!({"payload": expected, "note": "kept"}));
        let hash = format!(
            "{:x}",
            Sha256::digest(canonical_json_bytes(&plan.diagnostic_payload["payload"]))
        );
        assert_ne!(hash, callers_hash);
        assert_eq!(plan.payload_sha256, hash);
        assert_eq!(launched.payload_sha256, hash);
        assert_eq!(
            plan.redaction_summary,
            "operator-chat launch of several cloud lanes starts the sessions and sends no prompt"
        );
        let text = serde_json::to_string(plan).expect("plan text");
        assert!(!text.contains("prompt that is not stored"), "{text}");
        assert_eq!(replay_batch(&harness, run).await.run.memory_pack_hash, hash);

        for lane in rig.probe.started() {
            end_session(&harness, &rig, lane.instance).await;
        }
        server.abort();
        let _ = server.await;
        rig.close().await;
        harness.close().await;
    });
}

/// The database computes the hashes of plan, consent and withdrawal itself, from a text with escaped control characters.
/// Red when `cloud_projection_plan_hash` or `cloud_consent_receipt_hash` writes control characters raw. Red at the
/// reading of the withdrawn consent when only `consent_overlay_matches_base` still does so.
#[test]
fn a_withdrawal_with_colour_codes_in_its_reason_ends_the_lanes() {
    use handshake_storage_support::canonical_json::canonical_json_bytes;
    use sha2::{Digest, Sha256};
    const COLOURED: &str = "\u{1b}[31mwithdraw\u{1b}[0m \u{c}\u{8} the batch";
    run_batch_test("batch-coloured-withdrawal", || async {
        for (name, text) in [("plain", BATCH_REVOKE_REASON), ("coloured", COLOURED)] {
            let run = format!("run-batch-withdrawal-{name}");
            let harness = Harness::create(&format!("batch-withdrawal-{name}")).await;
            let rig = BatchRig::of(&harness).await;
            let checkout = BatchCheckout::new();
            let (base, server) = serve_batch(&harness, &rig).await;

            let mut request = batch_request(&harness.scope, &run, checkout.two_providers());
            request.grant.projection_plan.diagnostic_payload["note"] = text.into();
            request.grant.diagnostic_payload = json!({"provider_call_attempted": false, "note": text});
            let (status, body) = post_batch(&harness, &base, "grant-launch", &request).await;
            assert_eq!(status, 200, "{name}: {body}");
            let started = rig.probe.started();
            assert_eq!(started.len(), 2, "{name}");

            let (status, body) = post_batch(
                &harness,
                &base,
                "revoke",
                &json!({
                    "consent_receipt_id": batch_consent_id(&run),
                    "revoked_by_ref": BATCH_REVOKER,
                    "reason": text,
                }),
            )
            .await;
            assert_eq!(status, 200, "{name}: {body}");
            assert_eq!(body["cancelled_lanes"].as_array().map(Vec::len), Some(2), "{name}: {body}");
            for lane in &started {
                assert_ended_once(&harness, &rig, lane).await;
            }

            let stored = harness
                .store
                .replay_cloud_consent_authority(&run)
                .await
                .expect("read the withdrawn consent");
            assert_eq!((stored.projection_plans.len(), stored.consent_receipts.len()), (1, 1), "{name}");
            let (plan, consent) = (&stored.projection_plans[0], &stored.consent_receipts[0]);
            assert_eq!(consent.status, ModelLaneCloudConsentReceiptStatus::Revoked, "{name}");
            assert_eq!(consent.revocation_ref.as_deref(), Some(BATCH_REVOKER), "{name}");
            assert_eq!(plan.diagnostic_payload["note"], text);
            assert_eq!(consent.diagnostic_payload["note"], text);
            assert_eq!(consent.diagnostic_payload["revocation_reason"], text);
            // Without control characters the hashes are the ones that were always stored.
            let earlier = |value: serde_json::Value| format!("{:x}", Sha256::digest(canonical_json_bytes(&value)));
            let plan_body = serde_json::to_value(&plan.inner).expect("plan body");
            let consent_body = serde_json::to_value(&consent.inner).expect("consent body");
            assert_eq!(plan.projection_plan_hash == earlier(plan_body), name == "plain", "{name}");
            assert_eq!(consent.consent_receipt_hash == earlier(consent_body), name == "plain", "{name}");

            server.abort();
            let _ = server.await;
            rig.close().await;
            harness.close().await;
        }
    });
}

/// Each case differs from an approved batch in one point and starts nothing. Cases a and b in Rust, and the refusals
/// of the design. Red, for the cases that name a field, when `ensure_cloud_target_binding` compares the six fields
/// one by one against the whole list, or leaves out that field; for the others when
/// `validate_cloud_launch_pair` or `validate_cloud_authority_pair` leaves out the named check.
#[test]
fn a_launch_outside_the_approved_lanes_calls_no_provider() {
    run_batch_test("batch-refusals", || async {
        type Change = fn(&mut Vec<SpawnRequest>);
        const NOT_NAMED: &str = "target_bindings do not name lane";
        let harness = Harness::create("batch-refusals").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let cases: [(&str, Change, &str); 9] = [
            // Case a: every value is approved, but for two different lanes.
            ("mixed", |batch| {
                let first = batch[0].clone();
                let mut mixed = batch[1].clone();
                mixed.instance_id = first.instance_id;
                let own = first.dexterity_launch.as_ref().expect("contract");
                let contract = contract(&mut mixed);
                contract.lane_id = own.lane_id.clone();
                contract.lane_span_id = own.lane_span_id.clone();
                contract.locus_binding_ref = own.locus_binding_ref.clone();
                contract.effective_capability_snapshot_ref =
                    own.effective_capability_snapshot_ref.clone();
                batch[0] = mixed;
            }, NOT_NAMED),
            // Case b, one field each.
            ("capability", |batch| {
                contract(&mut batch[0]).effective_capability_snapshot_ref =
                    "capability-snapshot://not-approved".into();
            }, NOT_NAMED),
            ("session", |batch| {
                batch[0].instance_id = ModelInstanceId::new(ModelId::new_v7(), 977);
            }, NOT_NAMED),
            ("endpoint", |batch| {
                contract(&mut batch[0]).adapter_id = "endpoint_not_approved".into();
            }, NOT_NAMED),
            ("provider", |batch| {
                batch[0].byok_cloud_provider = Some(ByokCloudProvider::Anthropic);
            }, NOT_NAMED),
            ("model", |batch| {
                batch[0].cloud_model_name = Some("gpt-4o".into());
            }, NOT_NAMED),
            ("lane", |batch| {
                contract(&mut batch[0]).lane_id = "lane-not-approved".into();
            }, NOT_NAMED),
            ("run", |batch| {
                for request in batch {
                    contract(request).run_id = "run-batch-refused-foreign".into();
                }
            }, "ProjectionPlan.run_id"),
            ("plan", |batch| {
                for request in batch {
                    contract(request).projection_plan_ref =
                        Some("cloud-projection-plan://run-batch-other/single-run".into());
                }
            }, "is not fully coherent with ProjectionPlan"),
        ];
        // The plan of another approved run, for the last case.
        approved_batch(
            &harness,
            &rig,
            batch_grant(&harness.scope, "run-batch-other"),
            &checkout.two_providers(),
        )
        .await;
        let refused = |requests: Vec<SpawnRequest>| {
            create_as(&harness, rig.coordinator.spawn_cloud_consent_batch(requests))
        };
        let assert_only_a_denial = |case: String, run: String| {
            let (harness, rig) = (&harness, &rig);
            async move {
                assert_eq!(rig.probe.calls(), 0, "{case}");
                assert_eq!(currency_rows(harness, &run).await, (0, 0, 0, 0), "{case}");
                assert_eq!(
                    count_kind(&authority_kinds(harness, &run).await, "consent_denial"),
                    1,
                    "{case}"
                );
            }
        };
        for (case, change, expected) in cases {
            let run = format!("run-batch-refused-{case}");
            let mut requests = approved_batch(
                &harness,
                &rig,
                batch_grant(&harness.scope, &run),
                &checkout.two_providers(),
            )
            .await;
            change(&mut requests);
            let asked = contract(&mut requests[0]).run_id.clone();
            let error = refused(requests).await.expect_err(case).to_string();
            assert!(error.contains("CX-MM-007") && error.contains(expected), "{case}: {error}");
            assert_only_a_denial(case.to_owned(), asked).await;
        }

        let mut expired = batch_grant(&harness.scope, "run-batch-refused-expired");
        (expired.valid_from_utc, expired.valid_until_utc) = expired_window();
        let requests = approved_batch(&harness, &rig, expired, &checkout.two_providers()).await;
        let error = refused(requests).await.expect_err("expired").to_string();
        assert!(error.contains("validity window is not current"), "{error}");
        assert_only_a_denial("expired".into(), "run-batch-refused-expired".into()).await;

        let run = "run-batch-refused-revoked";
        let requests = approved_batch(
            &harness,
            &rig,
            batch_grant(&harness.scope, run),
            &checkout.two_providers(),
        )
        .await;
        update_as(
            &harness,
            rig.service.revoke_single_run_cloud_consent(
                &batch_consent_id(run),
                BATCH_REVOKER,
                BATCH_REVOKE_REASON,
            ),
        )
        .await
        .expect("revoke before the launch");
        let error = refused(requests).await.expect_err("revoked").to_string();
        assert!(error.contains("CX-MM-007") && error.contains("revoked"), "{error}");
        assert_only_a_denial("revoked".into(), run.into()).await;

        // Another account cannot use the consent, even with the exact launch that it approves.
        let run = "run-batch-refused-account";
        let requests = approved_batch(
            &harness,
            &rig,
            batch_grant(&harness.scope, run),
            &checkout.two_providers(),
        )
        .await;
        let other = harness.second_account_context("batch-other-account").await;
        let other_rig = BatchRig::new(&harness.storage, other.store.clone(), &other.scope, 4).await;
        let error = other
            .as_create(async { Ok(other_rig.coordinator.spawn_cloud_consent_batch(requests).await) })
            .await
            .expect("authenticate the other account")
            .expect_err("the consent belongs to another account")
            .to_string();
        // The plan is read first, and this account finds none.
        assert!(
            error.contains("CX-MM-007")
                && error.contains("ProjectionPlan")
                && error.contains("is not durable"),
            "{error}"
        );
        assert_eq!(other_rig.probe.calls(), 0);
        assert_eq!(currency_rows(&harness, run).await, (0, 0, 0, 0));

        other_rig.close().await;
        drop(other);
        rig.close().await;
        harness.close().await;
    });
}

/// The consent of a run for the fixture lanes `lanes`, stored without the launch service. The first lane also names
/// the plan and the receipt.
fn fixture_batch(
    scope: &ResourceScope,
    run: &str,
    lanes: &[NewModelLane],
) -> (NewModelLaneCloudProjectionPlan, NewModelLaneCloudConsentReceipt) {
    let (from, until) = valid_window();
    let first = lanes[0].lane_id.as_str();
    let mut plan = projection(run, first, scope);
    without_lane_identity(&mut plan);
    plan.target_bindings = lanes.iter().map(fixture_binding).collect();
    let mut consent = receipt(run, first, &"0".repeat(64), scope, &from, &until);
    consent.consent_scope = ModelLaneCloudConsentScope::SingleRun;
    consent.lane_id = None;
    consent.model_session_id = None;
    consent.provider_kind = None;
    consent.requested_model_id = None;
    consent.target_bindings = plan.target_bindings.clone();
    (plan, consent)
}

fn fixture_binding(lane: &NewModelLane) -> ModelLaneCloudConsentTargetBinding {
    ModelLaneCloudConsentTargetBinding {
        lane_id: lane.lane_id.clone(),
        model_session_id: lane.model_session_id.clone(),
        provider_kind: match lane.provider_kind {
            ModelLaneProviderKind::Anthropic => "anthropic".into(),
            _ => "openai".into(),
        },
        requested_model_id: lane.model_id.clone().expect("fixture model"),
        capability_snapshot_ref: lane
            .effective_capability_snapshot_ref
            .clone()
            .expect("fixture capability snapshot"),
        provider_endpoint_ref: lane.adapter_id.clone(),
    }
}

/// A fixture lane under the plan and consent that `first` names.
fn fixture_lane(run: &str, first: &str, lane: &str) -> NewModelLane {
    let named = cloud_lane(run, first);
    NewModelLane {
        projection_plan_ref: named.projection_plan_ref,
        consent_receipt_ref: named.consent_receipt_ref,
        ..cloud_lane(run, lane)
    }
}

async fn store_fixture_batch(
    store: &ModelLaneStore,
    (plan, mut consent): (NewModelLaneCloudProjectionPlan, NewModelLaneCloudConsentReceipt),
) -> Result<(), ModelLaneError> {
    consent.projection_plan_hash = store.record_cloud_projection_plan(plan).await?.projection_plan_hash;
    store.record_cloud_consent_receipt(consent).await.map(|_| ())
}

/// Cases b and c for the database alone, and the six fields of design case 15. Rust checks nothing here.
/// Red in `fn::wp012_cloud_record_identity`: for the runs when "every lane" becomes "any lane"; for each lane when
/// that one field leaves the filter over `$consent.target_bindings`.
///
/// The empty lane list of design case 14 cannot be tried here: `validate_run` refuses it before the database does.
#[test]
fn the_database_alone_binds_a_single_run_consent_to_its_lanes() {
    run_batch_test("batch-database", || async {
        let run = "run-batch-database";
        let harness = Harness::create("batch-database").await;
        let first = fixture_lane(run, "lane-db-a", "lane-db-a");
        let mut second = fixture_lane(run, "lane-db-a", "lane-db-b");
        second.provider_kind = ModelLaneProviderKind::Anthropic;
        second.adapter_id = "anthropic_byok".into();
        second.backend = "cloud_lane_anthropic".into();
        second.model_id = Some("model://dexterity/byok_cloud/claude-3-5-haiku".into());
        let lanes = [first.clone(), second.clone()];
        harness
            .as_create(store_fixture_batch(
                &harness.store,
                fixture_batch(&harness.scope, run, &lanes),
            ))
            .await
            .expect("store the consent");

        let mut wide = currency_cloud_run(run, "lane-db-a");
        wide.lane_ids.push("lane-db-unlisted".into());
        let mut foreign = currency_cloud_run(run, "lane-db-a");
        foreign.lane_ids = vec!["lane-db-unlisted".into()];
        for (case, input) in [("one unlisted lane", wide), ("only an unlisted lane", foreign)] {
            assert_database_refused(
                case,
                harness
                    .as_create(harness.store.test_record_cloud_run_without_launch_check(input))
                    .await,
            );
        }
        assert_eq!(currency_rows(&harness, run).await, (0, 0, 0, 0));

        type Change = fn(&mut NewModelLane);
        let cases: [(&str, Change); 7] = [
            ("lane", |lane| lane.lane_id = "lane-db-unlisted".into()),
            ("session", |lane| {
                lane.model_session_id = "model-session-not-approved".into();
                if let Some(locus) = lane.locus_binding.as_mut() {
                    locus.model_session_id = lane.model_session_id.clone();
                }
            }),
            ("provider", |lane| lane.provider_kind = ModelLaneProviderKind::Anthropic),
            ("model", |lane| lane.model_id = Some("model://dexterity/byok_cloud/gpt-4o".into())),
            ("capability", |lane| {
                lane.effective_capability_snapshot_ref = Some("capability-snapshot://other".into());
            }),
            ("endpoint", |lane| lane.adapter_id = "endpoint_not_approved".into()),
            ("values of the other lane", |lane| {
                lane.provider_kind = ModelLaneProviderKind::Anthropic;
                lane.adapter_id = "anthropic_byok".into();
                lane.backend = "cloud_lane_anthropic".into();
                lane.model_id = Some("model://dexterity/byok_cloud/claude-3-5-haiku".into());
            }),
        ];
        for (case, change) in cases {
            let mut lane = first.clone();
            change(&mut lane);
            assert_database_refused(
                case,
                harness
                    .as_create(harness.store.test_record_cloud_lane_without_launch_check(lane))
                    .await,
            );
        }
        assert_eq!(currency_rows(&harness, run).await, (0, 0, 0, 0));

        let mut approved = currency_cloud_run(run, "lane-db-a");
        approved.lane_ids.push("lane-db-b".into());
        harness
            .as_create(harness.store.test_record_cloud_run_without_launch_check(approved))
            .await
            .expect("a run of approved lanes");
        for lane in lanes {
            harness
                .as_create(harness.store.test_record_cloud_lane_without_launch_check(lane))
                .await
                .expect("an approved lane");
        }
        assert_eq!(cloud_rows(&harness, run).await, (1, 2, 3));
        harness.close().await;
    });
}

/// Cases d and the old consent of the design. Red in the database when the cloud_lane part of
/// `fn::wp012_cloud_record_identity` no longer compares the lane with the bindings, or when the cloud_run part loses
/// both its array and length check and its comparison of the lanes. Red in Rust when the SingleRun
/// branch of `ensure_cloud_target_binding` admits an empty list. The array and length checks of the database turn
/// nothing red here: without them an empty list still approves no lane, and a missing one still ends in an error.
#[test]
fn a_single_run_consent_without_bindings_starts_nothing_and_stays_revocable() {
    run_batch_test("batch-old-consent", || async {
        let harness = Harness::create("batch-old-consent").await;
        for (name, empty_list) in [("absent", false), ("empty", true)] {
            let (run, lane) = (format!("run-batch-old-{name}"), format!("lane-batch-old-{name}"));
            let (mut plan, mut consent) =
                fixture_batch(&harness.scope, &run, &[cloud_lane(&run, &lane)]);
            plan.target_bindings.clear();
            consent.target_bindings.clear();
            let error = harness
                .as_create(store_fixture_batch(&harness.store, (plan.clone(), consent.clone())))
                .await
                .expect_err("the product writes no such consent any more");
            assert!(
                matches!(&error, ModelLaneError::InvalidInput(text)
                    if text == "single_run cloud consent requires target_bindings"),
                "{error:?}"
            );
            harness
                .as_create(harness.store.test_record_faulty_cloud_consent_without_bindings(
                    plan, consent, empty_list,
                ))
                .await
                .expect("store the old consent");

            assert_database_refused(
                name,
                harness
                    .as_create(harness.store.test_record_cloud_run_without_launch_check(
                        currency_cloud_run(&run, &lane),
                    ))
                    .await,
            );
            assert_database_refused(
                name,
                harness
                    .as_create(harness.store.test_record_cloud_lane_without_launch_check(
                        cloud_lane(&run, &lane),
                    ))
                    .await,
            );
            // An empty list in the stored text differs from what Rust writes for it, so only the consent without the
            // key is a genuine old one that Rust still reads.
            if !empty_list {
                let error = harness
                    .as_create(harness.store.record_prepared_launch((
                        currency_cloud_run(&run, &lane),
                        cloud_lane(&run, &lane),
                    )))
                    .await
                    .expect_err("an old consent starts nothing");
                assert!(
                    error.to_string().contains("target_bindings do not name lane"),
                    "{error}"
                );
                assert_eq!(
                    consent_status(&harness, &run).await,
                    (ModelLaneCloudConsentReceiptStatus::Approved, None)
                );
                let consent = cloud_lane(&run, &lane).consent_receipt_ref.expect("fixture consent");
                harness
                    .as_update(harness.store.test_commit_cloud_consent_revocation(
                        &consent,
                        BATCH_REVOKER,
                        BATCH_REVOKE_REASON,
                    ))
                    .await
                    .expect("an old consent can still be revoked");
                assert_eq!(
                    consent_status(&harness, &run).await,
                    (ModelLaneCloudConsentReceiptStatus::Revoked, Some(BATCH_REVOKER.into()))
                );
            }
            assert_eq!(currency_rows(&harness, &run).await, (0, 0, 0, 0), "{name}");
        }
        harness.close().await;
    });
}

/// Cases e and j, a grant without lanes, and the working-day limit. Red when `bind_single_run_plan` compares sets
/// instead of lists or loses one of its checks, when `require_consent_ends_within_a_working_day` is not called, when
/// `validate_cloud_consent_scope_bindings` admits a lane or a session twice, or when the database no longer compares
/// the bindings of consent and plan.
#[test]
fn an_inconsistent_single_run_grant_is_refused_without_a_row() {
    run_batch_test("batch-grants", || async {
        type Change = fn(&mut OperatorChatSingleRunCloudConsentGrant);
        let harness = Harness::create("batch-grants").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let cases: [(&str, Change, &str); 7] = [
            ("no-lanes", |grant| bind_grant(grant, Vec::new()), "requires target_bindings for every lane"),
            // Two lanes use openai_byok. As a set the endpoints would still be equal.
            ("endpoint-missing", |grant| {
                let targets = &mut grant.projection_plan.fan_out_targets;
                let double = targets
                    .iter()
                    .position(|target| target.ends_with("openai_byok"))
                    .expect("a lane of openai");
                targets.remove(double);
            }, "fan_out_targets must name the endpoint"),
            ("endpoint-added", |grant| {
                grant.projection_plan.fan_out_targets.push("provider-endpoint://other".into());
            }, "fan_out_targets must name the endpoint"),
            ("audience", |grant| {
                grant.projection_plan.export_delegation.audience_refs.pop();
            }, "audience_refs must name the endpoint"),
            ("lane-twice", |grant| {
                let bindings = &mut grant.projection_plan.target_bindings;
                bindings[1].lane_id = bindings[0].lane_id.clone();
            }, "require unique lane_id and model_session_id"),
            ("session-twice", |grant| {
                let bindings = &mut grant.projection_plan.target_bindings;
                bindings[1].model_session_id = bindings[0].model_session_id.clone();
            }, "require unique lane_id and model_session_id"),
            ("window", |grant| {
                grant.valid_until_utc = (chrono::Utc::now() + chrono::Duration::hours(13)).to_rfc3339();
            }, "must end within 12 hours"),
        ];
        for (case, change, expected) in cases {
            let run = format!("run-batch-grant-{case}");
            let mut grant = batch_grant(&harness.scope, &run);
            let spawns = batch_spawns(&rig, &grant, &checkout.three_lanes());
            bind_grant(&mut grant, spawns.iter().map(binding_of).collect());
            change(&mut grant);
            let error = create_as(&harness, rig.service.grant_single_run_cloud_consent(grant))
                .await
                .expect_err(case)
                .to_string();
            assert!(error.contains(expected), "{case}: {error}");
            assert_nothing_stored(&harness, &run).await;
        }

        // Plan and receipt name different lanes: the plan alone approves nothing.
        let run = "run-batch-grant-pair";
        let lanes = [
            fixture_lane(run, "lane-pair-a", "lane-pair-a"),
            fixture_lane(run, "lane-pair-a", "lane-pair-b"),
        ];
        let (plan, mut consent) = fixture_batch(&harness.scope, run, &lanes);
        consent.target_bindings.pop();
        assert_database_refused(
            "pair",
            harness.as_create(store_fixture_batch(&harness.store, (plan.clone(), consent))).await,
        );
        assert_eq!(authority_kinds(&harness, run).await, ["projection_plan"]);
        harness
            .as_create(store_fixture_batch(
                &harness.store,
                fixture_batch_with_plan(&harness.scope, run, &lanes, plan),
            ))
            .await
            .expect("the same consent with equal bindings");
        assert_eq!(authority_kinds(&harness, run).await, ["consent_receipt", "projection_plan"]);

        // The lanes of one run must agree on what the run is.
        let run = "run-batch-grant-shared-run";
        let mut selections = checkout.two_providers();
        selections[1].parent_session_id = "coordinator-session-other".into();
        let error = launch_batch(&harness, &rig, batch_request(&harness.scope, run, selections))
            .await
            .expect_err("two lanes of different coordinator sessions")
            .to_string();
        assert!(error.contains("different immutable run identity"), "{error}");
        assert_nothing_stored(&harness, run).await;

        assert_eq!(rig.probe.calls(), 0);
        rig.close().await;
        harness.close().await;
    });
}

/// Two grants at once. Equal ones get the same stored answer. Of two that differ under the same ids, one is refused and
/// the stored one stays. Red when the grants no longer take turns and the later one ends in a write conflict.
#[test]
fn two_grants_at_once_store_one_plan_and_one_consent() {
    run_batch_test("batch-grants-at-once", || async {
        let harness = Harness::create("batch-grants-at-once").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        for differ in [false, true] {
            let run = format!("run-batch-at-once-{differ}");
            let mut first = batch_grant(&harness.scope, &run);
            let spawns = batch_spawns(&rig, &first, &checkout.two_providers());
            bind_grant(&mut first, spawns.iter().map(binding_of).collect());
            let mut second = first.clone();
            if differ {
                second.approved_by_ref = "operator-action://mt006/another-approval".into();
            }
            let (first, second) = tokio::join!(
                create_as(&harness, rig.service.grant_single_run_cloud_consent(first)),
                create_as(&harness, rig.service.grant_single_run_cloud_consent(second)),
            );
            let stored = if differ {
                let (stored, refused) = match (first, second) {
                    (Ok(stored), Err(refused)) | (Err(refused), Ok(stored)) => (stored, refused),
                    (first, second) => panic!("one of two different grants is stored: {first:?}, {second:?}"),
                };
                assert!(refused.to_string().contains("cloud immutable identity conflict"), "{refused}");
                stored
            } else {
                let first = first.expect("the first of two equal grants");
                assert_eq!(second.expect("the second of two equal grants"), first);
                first
            };
            assert_eq!(authority_kinds(&harness, &run).await, ["consent_receipt", "projection_plan"]);
            let replay = harness
                .store
                .replay_cloud_consent_authority(&run)
                .await
                .expect("read the stored consent");
            assert_eq!((replay.projection_plans, replay.consent_receipts), (vec![stored.0], vec![stored.1]));
        }
        assert_eq!(rig.probe.calls(), 0);
        rig.close().await;
        harness.close().await;
    });
}

fn fixture_batch_with_plan(
    scope: &ResourceScope,
    run: &str,
    lanes: &[NewModelLane],
    plan: NewModelLaneCloudProjectionPlan,
) -> (NewModelLaneCloudProjectionPlan, NewModelLaneCloudConsentReceipt) {
    (plan, fixture_batch(scope, run, lanes).1)
}

/// Case g. Red when `require_joinable_cloud_run` does not compare both references.
#[test]
fn a_second_consent_cannot_join_the_cloud_run_of_the_first() {
    run_batch_test("batch-second-consent", || async {
        let run = "run-batch-second-consent";
        let harness = Harness::create("batch-second-consent").await;
        let (first, second) = (cloud_lane(run, "lane-join-a"), cloud_lane(run, "lane-join-b"));
        for lane in [&first, &second] {
            let batch = fixture_batch(&harness.scope, run, std::slice::from_ref(lane));
            harness
                .as_create(store_fixture_batch(&harness.store, batch))
                .await
                .expect("store a consent for this lane");
        }
        // Only the cloud row exists. With a stored run as well, the run itself would refuse first.
        harness
            .as_create(harness.store.test_record_cloud_run_without_launch_check(
                currency_cloud_run(run, "lane-join-a"),
            ))
            .await
            .expect("the first consent owns the cloud run");
        let stored = || async {
            let inspector = harness.storage.test_inspector();
            let mut rows =
                currency_kinds(&inspector, "model_lane_cloud_authority", "record_json", run).await;
            rows.sort();
            rows
        };
        let before = stored().await;
        let error = harness
            .as_create(
                harness
                    .store
                    .record_prepared_launch((currency_cloud_run(run, "lane-join-b"), second)),
            )
            .await
            .expect_err("a second consent for the same run");
        assert!(
            matches!(&error, ModelLaneError::IdempotencyConflict(text)
                if text.contains("already belongs to another plan, consent or engine profile")),
            "{error:?}"
        );
        assert_eq!(stored().await, before);
        assert_eq!(currency_rows(&harness, run).await, (1, 0, 1, 0));
        harness.close().await;
    });
}

/// Case f, expiry. Red when `record_lane_authorized` no longer checks the consent again before the lane is stored.
#[test]
fn a_consent_that_expires_between_two_lanes_ends_the_batch() {
    run_batch_test("batch-expiry", || async {
        let run = "run-batch-expiry";
        let harness = Harness::create("batch-expiry").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        rig.probe.held_create.store(2, Ordering::SeqCst);
        let mut request = batch_request(&harness.scope, run, checkout.two_providers());
        let until = chrono::Utc::now() + chrono::Duration::seconds(50);
        request.grant.valid_until_utc = until.to_rfc3339();
        let (result, ()) = while_a_create_is_held(&rig, launch_batch(&harness, &rig, request), async {
            let left = (until - chrono::Utc::now())
                .to_std()
                .expect("the first lane started while the consent was valid");
            tokio::time::sleep(left + Duration::from_secs(1)).await;
        })
        .await;
        let error = result.expect_err("the second lane has no valid consent");
        assert!(
            matches!(&error, OperatorChatError::Swarm(_))
                && error.to_string().contains("validity window is not current"),
            "{error}"
        );
        let started = rig.probe.started();
        assert_eq!(started.len(), 2);
        for lane in &started {
            assert_eq!(stop_count(&harness, lane.process).await, 1, "{lane:?}");
            assert!(rig.coordinator.session_state(lane.instance).is_none());
        }
        assert_eq!(cloud_rows(&harness, run).await.1, 1, "only the first lane was stored");
        assert_eq!(
            consent_status(&harness, run).await,
            (
                ModelLaneCloudConsentReceiptStatus::Revoked,
                Some(OPERATOR_CHAT_FAILED_SINGLE_RUN_REVOKED_BY.into())
            )
        );
        rig.close().await;
        harness.close().await;
    });
}

/// Case f, revocation. Red as the expiry case, and when the clean-up hides the error of the launch.
///
/// The consent is revoked in the database only, as another process would do it. Its lane then accepts no ordinary
/// ending and keeps its checkout; repeating the same revocation here ends it and frees the checkout. Red for that
/// part when a repeated revocation skips the lanes that it finds revoked.
#[test]
fn a_consent_revoked_elsewhere_between_two_lanes_ends_the_batch() {
    run_batch_test("batch-revoked-elsewhere", || async {
        let run = "run-batch-revoked-elsewhere";
        let consent = batch_consent_id(run);
        let harness = Harness::create("batch-revoked-elsewhere").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        rig.probe.held_create.store(2, Ordering::SeqCst);
        let request = batch_request(&harness.scope, run, checkout.two_providers());
        let (result, revoked) = while_a_create_is_held(
            &rig,
            launch_batch(&harness, &rig, request),
            harness.as_update(harness.store.test_commit_cloud_consent_revocation(
                &consent,
                BATCH_REVOKER,
                BATCH_REVOKE_REASON,
            )),
        )
        .await;
        revoked.expect("revoke in the database only");
        let error = result.expect_err("the second lane has no valid consent");
        assert!(
            launch_error(&error).contains("Dexterity launch record failed")
                && launch_error(&error).contains("revoked"),
            "{error}"
        );
        let started = rig.probe.started();
        assert_eq!(started.len(), 2);
        assert_eq!(stop_count(&harness, started[1].process).await, 1);
        assert_eq!(cloud_rows(&harness, run).await.1, 1, "only the first lane was stored");
        assert!(is_checkout_conflict(&foreign_launch(&harness, &rig, &checkout).await));
        update_as(
            &harness,
            rig.service.revoke_single_run_cloud_consent(&consent, BATCH_REVOKER, BATCH_REVOKE_REASON),
        )
        .await
        .expect("repeat the revocation that stands");
        assert_ended_once(&harness, &rig, &started[0]).await;
        let foreign = foreign_launch(&harness, &rig, &checkout)
            .await
            .expect("the repeated revocation frees the checkout");
        end_session(&harness, &rig, foreign).await;
        assert_eq!(
            consent_status(&harness, run).await,
            (ModelLaneCloudConsentReceiptStatus::Revoked, Some(BATCH_REVOKER.into()))
        );
        rig.close().await;
        harness.close().await;
    });
}

/// Two lanes run when the third fails, over HTTP with the real Create login. Red when the revocation runs under the
/// Create of the launch instead of the Update (the consent stays approved), when
/// `spawn_reserved_cloud_consent_batch` cancels only the last started lane, or when the failed lane is not stored.
#[test]
fn a_failed_third_lane_ends_the_other_two_and_revokes_the_consent_over_http() {
    run_batch_test("batch-third-fails", || async {
        let run = "run-batch-third-fails";
        let harness = Harness::create("batch-third-fails").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let (base, server) = serve_batch(&harness, &rig).await;
        rig.probe.failing_create.store(3, Ordering::SeqCst);
        let request = batch_request(&harness.scope, run, checkout.three_lanes());
        let (status, body) = post_batch(&harness, &base, "grant-launch", &request).await;
        assert_eq!((status, &body), (500, &json!({"error": "launch_failed_closed"})));

        let started = rig.probe.started();
        assert_eq!((rig.probe.calls(), started.len()), (3, 2));
        let replay = replay_batch(&harness, run).await;
        assert_eq!(replay.lanes.len(), 3);
        for lane in &started {
            assert_ended_once(&harness, &rig, lane).await;
            assert_eq!(status_of(&replay, &lane.lane_id), Some(ModelLaneStatus::Cancelled));
        }
        let failed = replay
            .lanes
            .iter()
            .find(|lane| started.iter().all(|started| started.lane_id != lane.lane_id))
            .expect("the third lane is stored");
        assert_eq!(failed.status, ModelLaneStatus::Failed);
        assert_eq!(failed.failstate_code.as_deref(), Some("factory_failed"));
        assert_eq!(
            consent_status(&harness, run).await,
            (
                ModelLaneCloudConsentReceiptStatus::Revoked,
                Some(OPERATOR_CHAT_FAILED_SINGLE_RUN_REVOKED_BY.into())
            )
        );

        // Neither the checkout nor the workspace is left blocked.
        let next = batch_request(&harness.scope, "run-batch-after-failure", checkout.two_providers());
        let (status, body) = post_batch(&harness, &base, "grant-launch", &next).await;
        assert_eq!(status, 200, "{body}");
        for lane in &rig.probe.started()[2..] {
            end_session(&harness, &rig, lane.instance).await;
        }
        server.abort();
        let _ = server.await;
        rig.close().await;
        harness.close().await;
    });
}

/// Red when `launch_single_run_cloud_consent_for_scope` asks for the revocation authority only after the first
/// factory call, or not at all.
#[test]
fn a_login_that_may_not_revoke_the_consent_starts_nothing() {
    run_batch_test("batch-no-update", || async {
        let run = "run-batch-no-update";
        let harness = Harness::create("batch-no-update").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let owner = &harness.account.owner;
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope).unwrap();
        let ask = |action: ResourceAction, capability: &str| {
            use sha2::{Digest, Sha256};
            harness.storage.authorize_protected_resource(AuthorizationRequest {
                session_token: owner.session_token.clone(),
                channel_binding_hash: Some(hex::encode(Sha256::digest(
                    owner.channel_binding_token.as_bytes(),
                ))),
                capability_id: capability.to_owned(),
                resource_kind: ResourceKind::Workspace,
                external_resource_id: exact.workspace_id.to_string(),
                action,
            })
        };
        // The same login keeps Create and Read, and loses every grant that includes Update.
        let own = ask(ResourceAction::Read, "fs.read").await.expect("own workspace");
        for (action, capability) in
            [(ResourceAction::Create, "fs.write"), (ResourceAction::Read, "fs.read")]
        {
            harness
                .storage
                .grant_resource(
                    &owner.account_id,
                    &owner.access_space_id,
                    ResourceGrantSpec {
                        principal_id: owner.principal_id.clone(),
                        resource_id: own.resource_id.clone(),
                        actions: vec![action],
                        capability_ids: vec![capability.to_owned()],
                        expires_at: None,
                        delegation_chain: own.delegation_chain.clone(),
                    },
                )
                .await
                .expect("grant one action");
        }
        let mut removed = 0;
        while let Ok(decision) = ask(ResourceAction::Update, "fs.write").await {
            harness
                .storage
                .revoke_grant(&decision.grant_id)
                .await
                .expect("take the Update away");
            removed += 1;
            assert!(removed < 8, "the Update never goes away");
        }
        assert!(removed > 0);

        let (base, server) = serve_batch(&harness, &rig).await;
        let request = batch_request(&harness.scope, run, checkout.two_providers());
        let (status, body) = post_batch(&harness, &base, "grant-launch", &request).await;
        assert_eq!(
            (status, &body),
            (403, &json!({"error": "single_run_revocation_authority_required"}))
        );
        assert_eq!(rig.probe.calls(), 0);
        assert_nothing_stored(&harness, run).await;

        server.abort();
        let _ = server.await;
        rig.close().await;
        harness.close().await;
    });
}

/// The caller goes away between the lanes, then during the clean-up. A dropped HTTP request drops the same future.
/// Red when `launch_single_run_cloud_consent_for_scope` runs the batch in the future of its caller instead of its
/// own task.
#[test]
fn a_dropped_launch_still_settles_every_lane() {
    run_batch_test("batch-dropped", || async {
        let harness = Harness::create("batch-dropped").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();

        let run = "run-batch-dropped-between";
        rig.probe.held_create.store(2, Ordering::SeqCst);
        {
            let request = batch_request(&harness.scope, run, checkout.two_providers());
            let launch = launch_batch(&harness, &rig, request);
            tokio::select! {
                result = launch => panic!("the launch ended before it was dropped: {result:?}"),
                _ = rig.probe.arrived.notified() => {}
            }
        }
        rig.probe.release.notify_one();
        wait_until("the second lane is stored and ready", || async {
            let ready = rig.probe.started().last().is_some_and(|lane| {
                rig.coordinator.session_state(lane.instance) == Some(ModelSessionState::Ready)
            });
            ready && rig.probe.started().len() == 2 && cloud_rows(&harness, run).await == (1, 2, 3)
        })
        .await;
        let started = rig.probe.started();
        assert_eq!(started.len(), 2);
        assert_eq!(
            consent_status(&harness, run).await,
            (ModelLaneCloudConsentReceiptStatus::Approved, None)
        );
        // Both lanes are live under a consent that still ends them.
        update_as(
            &harness,
            rig.service.revoke_single_run_cloud_consent(
                &batch_consent_id(run),
                BATCH_REVOKER,
                BATCH_REVOKE_REASON,
            ),
        )
        .await
        .expect("revoke the batch without its caller");
        for lane in &started {
            assert_ended_once(&harness, &rig, lane).await;
        }

        let run = "run-batch-dropped-cleanup";
        rig.probe.held_create.store(0, Ordering::SeqCst);
        rig.probe.failing_create.store(4, Ordering::SeqCst);
        rig.probe.held_teardown.store(3, Ordering::SeqCst);
        {
            let request = batch_request(&harness.scope, run, checkout.two_providers());
            let launch = launch_batch(&harness, &rig, request);
            tokio::select! {
                result = launch => panic!("the launch ended before it was dropped: {result:?}"),
                _ = rig.probe.teardown_arrived.notified() => {}
            }
        }
        rig.probe.held_teardown.store(0, Ordering::SeqCst);
        wait_until("the consent of the failed batch is revoked", || async {
            consent_status(&harness, run).await.0 == ModelLaneCloudConsentReceiptStatus::Revoked
        })
        .await;
        let started = rig.probe.started();
        assert_eq!(started.len(), 3);
        wait_until("the started lane has ended", || async {
            rig.coordinator.session_state(started[2].instance).is_none()
        })
        .await;
        assert_ended_once(&harness, &rig, &started[2]).await;

        rig.close().await;
        harness.close().await;
    });
}

/// Red when `spawn_reserved_cloud_consent_batch` drops the error of a failed cancel, when `launch_api_error` leaves
/// out the field `cleanup`, or when a retry writes a second STOP.
#[test]
fn a_failed_cleanup_reaches_the_caller_and_a_retry_ends_the_lane_once() {
    run_batch_test("batch-cleanup-fails", || async {
        let run = "run-batch-cleanup-fails";
        let harness = Harness::create("batch-cleanup-fails").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let (base, server) = serve_batch(&harness, &rig).await;
        rig.probe.failing_create.store(2, Ordering::SeqCst);
        rig.probe.failing_teardown.store(1, Ordering::SeqCst);
        let request = batch_request(&harness.scope, run, checkout.two_providers());
        let (status, body) = post_batch(&harness, &base, "grant-launch", &request).await;
        let started = rig.probe.started();
        assert_eq!(started.len(), 1);
        assert_eq!((status, &body["error"]), (500, &json!("launch_failed_closed")), "{body}");
        let cleanup = &body["cleanup"];
        assert_eq!(cleanup["code"], "single_run_cleanup_incomplete", "{body}");
        assert_eq!(cleanup["consent_revoked"], true, "{body}");
        assert_eq!(
            cleanup["uncancelled_instance_ids"],
            json!([started[0].instance.to_string()]),
            "{body}"
        );
        assert!(!body.to_string().contains(BATCH_TEARDOWN_FAILURE), "{body}");
        assert_eq!(stop_count(&harness, started[0].process).await, 0);
        assert!(rig.coordinator.session_state(started[0].instance).is_some());

        rig.probe.failing_teardown.store(0, Ordering::SeqCst);
        let (status, body) =
            post_batch(&harness, &base, "revoke", &cleanup["retry_revocation"]).await;
        assert_eq!(status, 200, "{body}");
        assert_ended_once(&harness, &rig, &started[0]).await;

        server.abort();
        let _ = server.await;
        rig.close().await;
        harness.close().await;
    });
}

/// Red when the lane panel shows a lane that a consent revocation ended as if it still ran.
#[test]
fn the_lane_panel_shows_the_end_of_a_revoked_lane() {
    use cloud_model_lane_surreal_support::account_session_support::{NativeBindingEnv, NATIVE_BINDING_ENV_LOCK};
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneDiagnosticTier, ModelLaneDiagnosticTierState, NewModelLaneDiagnosticTierStatus,
    };
    use handshake_core::test_harness::crdt_workspace::{
        build_surreal_admissible_crdt_posture_authenticated, diagnostics_owner,
    };
    const LABEL: &str = "revoked-lane-panel";
    const LANE: &str = "lane-revoked-panel";
    const CONSENT: &str = "cloud-consent-receipt://lane-revoked-panel";
    run_batch_test(LABEL, || async {
        let _lock = NATIVE_BINDING_ENV_LOCK.lock().await;
        let binding = NativeBindingEnv::install();
        diagnostics_owner::with_owner_sessions(
            LABEL,
            binding.token(),
            async |storage: &SurrealStorage| {
                let db = handshake_core::storage::surreal::SurrealDatabase::new(storage.clone());
                user_manual_support::app_state_for(&db).await
            },
            async move |fixture, _, _, _| {
                let store = fixture.store();
                let workspace = fixture.identity.workspace_id.clone();
                let registry = || fixture.capabilities.clone();
                let document = fixture.create_document(LABEL).await.expect("document");
                let create = fixture.workspace_create().await.expect("workspace Create");
                let document_update = fixture.document_update(&document).await.expect("document Update");
                let posture = build_surreal_admissible_crdt_posture_authenticated(
                    &store, &workspace, LABEL, "model://local/mt172", &document, &create, &document_update,
                )
                .await
                .expect("a run with one local lane");
                for tier in [
                    ModelLaneDiagnosticTier::FlightRecorder,
                    ModelLaneDiagnosticTier::InternalDiagnostics,
                    ModelLaneDiagnosticTier::Palmistry,
                ] {
                    let name = tier.as_str();
                    create
                        .run(store.record_diagnostic_tier_status(NewModelLaneDiagnosticTierStatus {
                            diagnostic_status_id: format!("diagnostic-{}-{name}", posture.run_id),
                            behavior_id: "HBR-INT-009".into(),
                            run_id: posture.run_id.clone(),
                            tier,
                            state: ModelLaneDiagnosticTierState::Wired,
                            reason: format!("{name} is wired"),
                            evidence_ref: format!("eventledger://diagnostics/{}/{name}", posture.run_id),
                            follow_up_ref: Some("usermanual://model-lane/diagnostics".into()),
                            event_ledger_stream_id: posture.message.event_ledger_stream_id.clone(),
                            work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
                            micro_task_id: "MT-008".into(),
                            task_board_id: "task-board://wp-1".into(),
                            owner_session: posture.message.owner_session.clone(),
                            idempotency_key: format!("idem-diagnostic-{}-{name}", posture.run_id),
                            diagnostic_payload: json!({}),
                        }))
                        .await
                        .expect("a diagnostic tier of the run");
                }

                let replay = fixture
                    .workspace_read()
                    .await
                    .expect("workspace Read")
                    .run_source_read_with_configured_registry(registry(), store.replay_run(&posture.run_id))
                    .await
                    .expect("the run");
                let mut lane = replay.lanes[0].inner.clone();
                let session = format!("swarm-session:{}#1", ModelId::new_v7());
                lane.lane_id = LANE.into();
                lane.lane_span_id = format!("span-{LANE}");
                lane.session_id = session.clone();
                lane.model_session_id = session.clone();
                let locus = lane.locus_binding.as_mut().expect("lane locus");
                locus.session_id = session.clone();
                locus.model_session_id = session;
                lane.kind = ModelLaneKind::CloudModel;
                lane.runtime_binding = RuntimeBinding::Cloud;
                lane.launch_authority = LaunchAuthority::CloudLane;
                lane.provider_kind = ModelLaneProviderKind::OpenAi;
                lane.backend = "cloud_lane_openai".into();
                lane.adapter_id = "openai_byok".into();
                lane.model_id = Some("consented-cloud-model".into());
                lane.projection_plan_ref = Some(format!("projection-plan://{LANE}"));
                lane.consent_receipt_ref = Some(CONSENT.into());
                lane.process_ownership_ref = Some(format!("process-ledger://{}", Uuid::now_v7()));
                lane.last_runtime_status_ref = lane.process_ownership_ref.clone();
                fixture.record_consent_for(&lane).await.expect("store the consent");
                create
                    .run_with_configured_registry(registry(), store.record_lane(lane))
                    .await
                    .expect("store the cloud lane");
                fixture
                    .operation(ResourceKind::Workspace, &workspace, ResourceAction::Update, "fs.write")
                    .await
                    .expect("workspace Update")
                    .run_with_configured_registry(
                        registry(),
                        store.test_commit_cloud_consent_revocation(CONSENT, BATCH_REVOKER, BATCH_REVOKE_REASON),
                    )
                    .await
                    .expect("revoke the consent");

                let panel = fixture
                    .workspace_diagnostics_read()
                    .await
                    .expect("diagnostics Read")
                    .run_with_configured_registry(registry(), store.diagnostics_projection(&posture.run_id))
                    .await
                    .expect("the lane panel");
                let shown = panel.lanes.iter().find(|lane| lane.lane_id == LANE).expect("the revoked lane");
                assert_eq!(
                    (shown.status.as_str(), shown.failstate_code.as_deref()),
                    ("cancelled", Some("CX-MM-007"))
                );
            },
        )
        .await;
    });
}

/// Lane A runs. Lane B was cancelled, but its clean-up failed. Red when `revoke_cloud_consent_receipt` leaves out a
/// session whose lane has ended while nobody runs its clean-up (the first revocation then succeeds), or when it returns
/// the error of B before the lane of A is stored as cancelled. The last part is red when a lane that was cancelled is
/// named in the answer of a failed launch.
#[test]
fn a_failed_cleanup_of_an_ended_lane_does_not_keep_another_lane_open() {
    run_batch_test("batch-ended-and-live", || async {
        let run = "run-batch-ended-and-live";
        let harness = Harness::create("batch-ended-and-live").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        launch_batch(&harness, &rig, batch_request(&harness.scope, run, checkout.two_providers()))
            .await
            .expect("launch two lanes");
        let started = rig.probe.started();
        let (live, ended) = (&started[0], &started[1]);
        rig.probe.failing_teardown.store(2, Ordering::SeqCst);
        create_as(&harness, rig.coordinator.cancel_session(ended.instance, "cancel one lane"))
            .await
            .expect_err("the program of this lane does not end");
        assert_eq!(
            status_of(&replay_batch(&harness, run).await, &ended.lane_id),
            Some(ModelLaneStatus::Cancelled)
        );

        let consent = batch_consent_id(run);
        let revoke = || {
            rig.service.revoke_single_run_cloud_consent(&consent, BATCH_REVOKER, BATCH_REVOKE_REASON)
        };
        let error = update_as(&harness, revoke())
            .await
            .expect_err("one program still runs")
            .to_string();
        assert!(error.contains("Retry the revocation"), "{error}");
        assert!(error.contains(&ended.instance.to_string()), "{error}");
        assert!(!error.contains(&live.instance.to_string()), "{error}");
        assert_ended_once(&harness, &rig, live).await;
        assert!(rig.coordinator.session_state(ended.instance).is_some());
        assert_eq!(stop_count(&harness, ended.process).await, 0);
        assert_eq!(
            consent_status(&harness, run).await,
            (ModelLaneCloudConsentReceiptStatus::Revoked, Some(BATCH_REVOKER.into()))
        );
        assert_eq!(
            status_of(&replay_batch(&harness, run).await, &live.lane_id),
            Some(ModelLaneStatus::Cancelled)
        );
        assert_eq!(
            revoked_ends(&harness, run).await,
            std::collections::BTreeMap::from([(live.lane_id.clone(), json!(true))])
        );

        rig.probe.failing_teardown.store(0, Ordering::SeqCst);
        let cancelled = update_as(&harness, revoke()).await.expect("repeat the revocation");
        assert_eq!(
            cancelled.iter().map(|lane| lane.lane_id.as_str()).collect::<Vec<_>>(),
            [live.lane_id.as_str()],
            "the lane that was cancelled before keeps its own end"
        );
        for lane in &started {
            assert_ended_once(&harness, &rig, lane).await;
        }

        // The factory calls go on: 3 and 4 start, 5 fails, and the clean-up of 4 fails.
        let run = "run-batch-one-of-two-cleaned";
        rig.probe.failing_create.store(5, Ordering::SeqCst);
        rig.probe.failing_teardown.store(4, Ordering::SeqCst);
        let (base, server) = serve_batch(&harness, &rig).await;
        let request = batch_request(&harness.scope, run, checkout.three_lanes());
        let (status, body) = post_batch(&harness, &base, "grant-launch", &request).await;
        let started = rig.probe.started();
        assert_eq!((status, started.len()), (500, 4), "{body}");
        let cleanup = &body["cleanup"];
        assert_eq!(
            cleanup["uncancelled_instance_ids"],
            json!([started[3].instance.to_string()]),
            "{body}"
        );
        assert_ended_once(&harness, &rig, &started[2]).await;
        rig.probe.failing_teardown.store(0, Ordering::SeqCst);
        let (status, body) =
            post_batch(&harness, &base, "revoke", &cleanup["retry_revocation"]).await;
        assert_eq!(status, 200, "{body}");
        assert_ended_once(&harness, &rig, &started[3]).await;

        server.abort();
        let _ = server.await;
        rig.close().await;
        harness.close().await;
    });
}

/// Every JSON text in `field` of the rows of one run, read as the database owner.
async fn stored_json(harness: &Harness, table: &str, field: &str, run: &str) -> Vec<serde_json::Value> {
    currency_kinds(&harness.storage.test_inspector(), table, field, run)
        .await
        .iter()
        .map(|text| serde_json::from_str(text).expect("stored JSON"))
        .collect()
}

/// The cleanup receipts of one program.
async fn cleanup_receipts(harness: &Harness, run: &str, lane: &StartedLane) -> Vec<serde_json::Value> {
    stored_json(harness, "model_lane_authority", "record_json", run)
        .await
        .into_iter()
        .filter(|record| {
            record["process_uuid"] == json!(lane.process) && record.get("resource_evicted_event_id").is_some()
        })
        .collect()
}

/// The phase of the cleanup receipt of one program.
async fn cleanup_phase(harness: &Harness, run: &str, lane: &StartedLane) -> serde_json::Value {
    let receipts = cleanup_receipts(harness, run, lane).await;
    assert_eq!(receipts.len(), 1, "cleanup receipts of {lane:?}");
    receipts[0]["status"].clone()
}

/// The ends that a revocation stored: lane id and `provider_call_cancelled`.
async fn revoked_ends(harness: &Harness, run: &str) -> std::collections::BTreeMap<String, serde_json::Value> {
    stored_json(harness, "model_lane_cloud_event_ledger", "payload_json", run)
        .await
        .into_iter()
        .filter(|payload| payload["schema_id"] == "hsk.model_lane_terminal@1")
        .map(|payload| {
            let lane = payload["lane_id"].as_str().expect("lane of the end").to_owned();
            (lane, payload["provider_call_cancelled"].clone())
        })
        .collect()
}

async fn revoke_batch(
    harness: &Harness,
    rig: &BatchRig,
    run: &str,
) -> Result<Vec<ModelLaneRecord>, OperatorChatError> {
    let consent = batch_consent_id(run);
    update_as(
        harness,
        rig.service.revoke_single_run_cloud_consent(&consent, BATCH_REVOKER, BATCH_REVOKE_REASON),
    )
    .await
}

/// Two lanes run and the consent is revoked, but the program of the first lane does not end. It can end from now on.
async fn revoke_while_the_first_program_stays(
    harness: &Harness,
    rig: &BatchRig,
    checkout: &BatchCheckout,
    run: &str,
) -> Vec<StartedLane> {
    launch_batch(harness, rig, batch_request(&harness.scope, run, checkout.two_providers()))
        .await
        .expect("launch two lanes");
    let started = rig.probe.started();
    rig.probe.failing_teardown.store(1, Ordering::SeqCst);
    revoke_batch(harness, rig, run)
        .await
        .expect_err("the program of the first lane does not end");
    rig.probe.failing_teardown.store(0, Ordering::SeqCst);
    assert_eq!(started.len(), 2);
    assert!(rig.coordinator.session_state(started[0].instance).is_some());
    assert_eq!(stop_count(harness, started[0].process).await, 0);
    assert_eq!(cleanup_phase(harness, run, &started[0]).await, "cleanup_pending");
    assert_eq!(cleanup_phase(harness, run, &started[1]).await, "completed");
    started
}

/// The program is gone with one STOP, but what belongs to the revocation is still open.
async fn assert_ended_for_an_open_revocation(harness: &Harness, rig: &BatchRig, run: &str, lane: &StartedLane) {
    assert!(rig.coordinator.session_state(lane.instance).is_none(), "{lane:?} is still registered");
    assert_eq!(stop_count(harness, lane.process).await, 1, "STOPs of {lane:?}");
    assert_eq!(cleanup_phase(harness, run, lane).await, "cleanup_pending");
    assert!(revoked_ends(harness, run).await.is_empty());
}

/// Nobody holds the operation of the revocation any more. Red when `claim_cleanup` refuses an owner without that
/// operation, or when `record_cleanup_receipt` asks such an owner for it: the session and its checkout then stay.
#[test]
fn the_reaper_ends_the_program_of_a_failed_revocation_after_its_login_ended() {
    run_batch_test("batch-revoked-reaped", || async {
        let run = "run-batch-revoked-reaped";
        let harness = Harness::create("batch-revoked-reaped").await;
        // The leases are over at once, but the reaper only starts below and scans once.
        let rig = BatchRig::with_config(
            &harness.storage,
            harness.store.clone(),
            &harness.scope,
            SwarmConfig::new(RunBudget::defaulted(4).with_concurrency(4))
                .with_lease_ttl(Duration::from_millis(1))
                .with_reaper_scan_interval(Duration::from_secs(3600)),
        )
        .await;
        let checkout = BatchCheckout::new();
        let started = revoke_while_the_first_program_stays(&harness, &rig, &checkout, run).await;

        let other = harness.second_account_context("batch-revoked-reaped-other").await;
        let other_rig = BatchRig::new(&harness.storage, other.store.clone(), &other.scope, 4).await;
        let launch = || async {
            let request = other_rig
                .service
                .build_spawn_request(&checkout.cli())
                .expect("build the launch of the other account");
            other
                .as_create(async { Ok(other_rig.coordinator.spawn_session(request).await) })
                .await
                .expect("authenticate the other account")
        };
        assert!(is_checkout_conflict(&launch().await));

        harness
            .storage
            .revoke_session(&harness.account.owner.session_id)
            .await
            .expect("end the login of the revocation");
        rig.coordinator.start_reaper();
        tokio::time::timeout(Duration::from_secs(30), async {
            while rig.coordinator.session_state(started[0].instance).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the reaper ends the program");
        rig.coordinator.stop_reaper();
        assert_ended_for_an_open_revocation(&harness, &rig, run, &started[0]).await;

        let instance = launch().await.expect("the checkout is free");
        other
            .as_create(async { Ok(other_rig.coordinator.cancel_session(instance, "end the test").await) })
            .await
            .expect("authenticate the other account")
            .expect("end the launch of the other account");
        other_rig.close().await;
        rig.close().await;
        harness.close().await;
    });
}

/// Ends the program that a revocation left running, starts the service again and repeats the revocation.
fn a_repeated_revocation_after(name: &'static str, shutdown: bool) {
    run_batch_test(name, move || async move {
        let run = format!("run-{name}");
        let harness = Harness::create(name).await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let started = revoke_while_the_first_program_stays(&harness, &rig, &checkout, &run).await;
        if shutdown {
            rig.coordinator.drain_all().await.expect("an orderly shutdown ends every program");
        } else {
            end_session(&harness, &rig, started[0].instance).await;
            let foreign = foreign_launch(&harness, &rig, &checkout)
                .await
                .expect("the cancel frees the checkout");
            end_session(&harness, &rig, foreign).await;
        }
        assert_ended_for_an_open_revocation(&harness, &rig, &run, &started[0]).await;
        rig.close().await;

        let rig = BatchRig::of(&harness).await;
        let cancelled = revoke_batch(&harness, &rig, &run).await.expect("repeat the revocation");
        assert_eq!(cancelled.len(), 2);
        let ends = revoked_ends(&harness, &run).await;
        assert_eq!(ends.len(), 2);
        for lane in &started {
            assert_eq!(ends[&lane.lane_id], json!(true), "{lane:?}");
            assert_eq!(cleanup_phase(&harness, &run, lane).await, "completed");
            assert_ended_once(&harness, &rig, lane).await;
        }
        rig.close().await;
        harness.close().await;
    });
}

/// Red at the cancel when `claim_cleanup` or `record_cleanup_receipt` refuses an owner without the operation of the
/// revocation. Red at the claim when `settle_cloud_revocation_cleanup` does not read the stored STOP.
#[test]
fn a_cancel_ends_the_program_of_a_failed_revocation_and_its_repeat_proves_the_end() {
    a_repeated_revocation_after("batch-revoked-cancelled", false);
}

/// Red at `drain_all` for the same two lines as the cancel: the shutdown then reports an error.
#[test]
fn a_shutdown_ends_the_program_of_a_failed_revocation_and_its_repeat_proves_the_end() {
    a_repeated_revocation_after("batch-revoked-drained", true);
}

/// Red when `process_stopped_as` does not compare the reason: the STOP of somebody else then counts as a provider call
/// that this revocation cancelled.
#[test]
fn a_repeated_revocation_claims_no_cancelled_call_for_the_stop_of_somebody_else() {
    run_batch_test("batch-revoked-foreign-stop", || async {
        let run = "run-batch-revoked-foreign-stop";
        let harness = Harness::create("batch-revoked-foreign-stop").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let started = revoke_while_the_first_program_stays(&harness, &rig, &checkout, run).await;
        let start = rig
            .ledger
            .recorded_start(started[0].process)
            .expect("START of the first program");
        // Same process, scope and exit code as the STOP of the revocation.
        rig.ledger
            .record_stop(ProcessStop::from_start(&start, Some(-1)).with_stop_reason("ended by somebody else"))
            .expect("queue the STOP of somebody else");
        rig.close().await;
        assert_eq!(stop_count(&harness, started[0].process).await, 1);

        let rig = BatchRig::of(&harness).await;
        let cancelled = revoke_batch(&harness, &rig, run).await.expect("repeat the revocation");
        assert_eq!(cancelled.len(), 2);
        let ends = revoked_ends(&harness, run).await;
        assert_eq!(ends[&started[0].lane_id], json!(false));
        assert_eq!(ends[&started[1].lane_id], json!(true));
        assert_eq!(cleanup_phase(&harness, run, &started[0]).await, "cleanup_pending");
        assert_eq!(stop_count(&harness, started[0].process).await, 1);
        rig.close().await;
        harness.close().await;
    });
}

/// Two lanes run and their revocation is dropped while it ends the first program, as when the client of the HTTP route
/// disconnects. That end goes on. Returns the lane that had its turn and the one that did not, whose program still runs.
/// The coordinator takes the lanes in no fixed order; the lane at its turn is the one that has a receipt.
async fn drop_the_revocation_in_its_first_teardown(
    harness: &Harness,
    rig: &BatchRig,
    checkout: &BatchCheckout,
    run: &str,
) -> (StartedLane, StartedLane) {
    launch_batch(harness, rig, batch_request(&harness.scope, run, checkout.two_providers()))
        .await
        .expect("launch two lanes");
    rig.probe.held_teardown.store(ANY_CALL, Ordering::SeqCst);
    tokio::select! {
        result = revoke_batch(harness, rig, run) => {
            panic!("the revocation ended before it was dropped: {:?}", result.map(|lanes| lanes.len()))
        }
        _ = rig.probe.teardown_arrived.notified() => {}
    }
    let started = rig.probe.started();
    assert_eq!(started.len(), 2);
    let (mut ended, mut waiting) = (Vec::new(), Vec::new());
    for lane in started {
        if cleanup_receipts(harness, run, &lane).await.is_empty() {
            waiting.push(lane);
        } else {
            ended.push(lane);
        }
    }
    assert_eq!((ended.len(), waiting.len()), (1, 1), "one lane had its turn");
    let (ended, waiting) = (ended.remove(0), waiting.remove(0));
    rig.probe.held_teardown.store(0, Ordering::SeqCst);
    wait_until("the program at its turn has ended", || async {
        rig.coordinator.session_state(ended.instance).is_none()
    })
    .await;
    assert_eq!(cleanup_phase(harness, run, &ended).await, "completed");
    assert!(rig.coordinator.session_state(waiting.instance).is_some());
    assert_eq!(stop_count(harness, waiting.process).await, 0);
    assert!(cleanup_receipts(harness, run, &waiting).await.is_empty());
    assert!(revoked_ends(harness, run).await.is_empty());
    (ended, waiting)
}

/// Red at the claim for the second lane when `settle_cloud_revocation_cleanup` does not read the stored STOP of a lane
/// without a receipt.
#[test]
fn the_reaper_ends_a_lane_that_a_dropped_revocation_did_not_reach_and_the_repeat_proves_the_end() {
    run_batch_test("batch-revoked-dropped", || async {
        let run = "run-batch-revoked-dropped";
        let harness = Harness::create("batch-revoked-dropped").await;
        // The leases are over at once, but the reaper only starts below and scans once.
        let rig = BatchRig::with_config(
            &harness.storage,
            harness.store.clone(),
            &harness.scope,
            SwarmConfig::new(RunBudget::defaulted(4).with_concurrency(4))
                .with_lease_ttl(Duration::from_millis(1))
                .with_reaper_scan_interval(Duration::from_secs(3600)),
        )
        .await;
        let checkout = BatchCheckout::new();
        let (ended, waiting) =
            drop_the_revocation_in_its_first_teardown(&harness, &rig, &checkout, run).await;
        rig.coordinator.start_reaper();
        wait_until("the reaper ends the other program", || async {
            rig.coordinator.session_state(waiting.instance).is_none()
        })
        .await;
        rig.coordinator.stop_reaper();
        assert_eq!(stop_count(&harness, waiting.process).await, 1);
        assert!(cleanup_receipts(&harness, run, &waiting).await.is_empty());

        let cancelled = revoke_batch(&harness, &rig, run).await.expect("repeat the revocation");
        assert_eq!(cancelled.len(), 2);
        let ends = revoked_ends(&harness, run).await;
        assert_eq!(ends.len(), 2);
        for lane in [&ended, &waiting] {
            assert_eq!(ends[&lane.lane_id], json!(true), "{lane:?}");
            assert_eq!(stop_count(&harness, lane.process).await, 1, "{lane:?}");
        }
        rig.close().await;
        harness.close().await;
    });
}

/// Red when a lane without a receipt is claimed for any stored STOP, whatever its reason is.
#[test]
fn a_lane_without_a_receipt_is_not_claimed_for_the_stop_of_somebody_else() {
    run_batch_test("batch-dropped-foreign-stop", || async {
        let run = "run-batch-dropped-foreign-stop";
        let harness = Harness::create("batch-dropped-foreign-stop").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let (ended, waiting) =
            drop_the_revocation_in_its_first_teardown(&harness, &rig, &checkout, run).await;
        let start = rig
            .ledger
            .recorded_start(waiting.process)
            .expect("START of the other program");
        // Same process, scope and exit code as the STOP of the revocation.
        rig.ledger
            .record_stop(ProcessStop::from_start(&start, Some(-1)).with_stop_reason("ended by somebody else"))
            .expect("queue the STOP of somebody else");
        rig.close().await;
        assert_eq!(stop_count(&harness, waiting.process).await, 1);

        let rig = BatchRig::of(&harness).await;
        let cancelled = revoke_batch(&harness, &rig, run).await.expect("repeat the revocation");
        assert_eq!(cancelled.len(), 2);
        let ends = revoked_ends(&harness, run).await;
        assert_eq!(ends[&ended.lane_id], json!(true));
        assert_eq!(ends[&waiting.lane_id], json!(false));
        assert!(cleanup_receipts(&harness, run, &waiting).await.is_empty());
        rig.close().await;
        harness.close().await;
    });
}

/// The factory of the second lane succeeds, but its lane is not stored. Red when `spawn_session_with_run` does not
/// end the loaded session of a refused lane.
#[test]
fn a_second_lane_that_cannot_be_stored_ends_both_programs() {
    run_batch_test("batch-save-fails", || async {
        let run = "run-batch-save-fails";
        let harness = Harness::create("batch-save-fails").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        rig.probe.held_create.store(2, Ordering::SeqCst);
        let request = batch_request(&harness.scope, run, checkout.two_providers());
        let (result, ()) = while_a_create_is_held(&rig, launch_batch(&harness, &rig, request), async {
            rig.coordinator.set_lane_save_fault_for_test(LaneSaveFaultForTest::NotApplied);
        })
        .await;
        let error = result.expect_err("the second lane is not stored");
        assert!(launch_error(&error).contains("Dexterity launch record failed"), "{error}");
        let started = rig.probe.started();
        assert_eq!(started.len(), 2);
        for lane in &started {
            assert!(rig.coordinator.session_state(lane.instance).is_none(), "{lane:?}");
            assert_eq!(stop_count(&harness, lane.process).await, 1, "{lane:?}");
        }
        assert_eq!(
            status_of(&replay_batch(&harness, run).await, &started[0].lane_id),
            Some(ModelLaneStatus::Cancelled)
        );
        assert_eq!(
            consent_status(&harness, run).await.0,
            ModelLaneCloudConsentReceiptStatus::Revoked
        );
        rig.close().await;
        harness.close().await;
    });
}

/// Red when `reserve_cloud_consent_batch` does not call `require_room_for_batch`: then the first lane starts and the
/// consent is stored before the limit refuses the batch.
#[test]
fn a_batch_larger_than_the_free_capacity_is_refused_before_its_consent_is_stored() {
    run_batch_test("batch-capacity", || async {
        let run = "run-batch-capacity";
        let harness = Harness::create("batch-capacity").await;
        let rig = BatchRig::new(&harness.storage, harness.store.clone(), &harness.scope, 2).await;
        let checkout = BatchCheckout::new();
        let error = launch_batch(
            &harness,
            &rig,
            batch_request(&harness.scope, run, checkout.three_lanes()),
        )
        .await
        .expect_err("three lanes do not fit into two places");
        assert!(
            matches!(
                &error,
                OperatorChatError::Swarm(SwarmError::ConcurrencyCapReached { in_flight: 0, cap: 2 })
            ),
            "{error}"
        );
        assert_eq!(rig.probe.calls(), 0);
        assert_nothing_stored(&harness, run).await;
        rig.close().await;
        harness.close().await;
    });
}

/// Red when `revoke_cloud_consent_receipt` leaves out the lanes that are still starting and
/// `record_lane_authorized` no longer checks the consent again; either of them alone still refuses the lane.
#[test]
fn a_revocation_while_the_second_lane_starts_ends_both_lanes() {
    run_batch_test("batch-revoked-midflight", || async {
        let run = "run-batch-revoked-midflight";
        let consent = batch_consent_id(run);
        let harness = Harness::create("batch-revoked-midflight").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        rig.probe.held_create.store(2, Ordering::SeqCst);
        let request = batch_request(&harness.scope, run, checkout.two_providers());
        let (result, revoked) = while_a_create_is_held(
            &rig,
            launch_batch(&harness, &rig, request),
            async {
                let revocation = update_as(
                    &harness,
                    rig.service.revoke_single_run_cloud_consent(
                        &consent,
                        BATCH_REVOKER,
                        BATCH_REVOKE_REASON,
                    ),
                );
                // The factory call goes on as soon as the revocation is stored: the coordinator waits for it only
                // within its teardown limit, and the clean-up of the first lane belongs to the same revocation.
                let go_on = async {
                    wait_until("the revocation is stored", || async {
                        consent_status(&harness, run).await.0
                            == ModelLaneCloudConsentReceiptStatus::Revoked
                    })
                    .await;
                    rig.probe.release.notify_one();
                };
                tokio::join!(revocation, go_on).0
            },
        )
        .await;
        revoked.expect("revoke during the launch");
        let error = result.expect_err("the consent is gone");
        // The other revocation stands and has ended its lane, so nothing is left to clean up.
        assert!(
            matches!(&error, OperatorChatError::Swarm(_)) && error.to_string().contains("CX-MM-007"),
            "{error}"
        );
        let started = rig.probe.started();
        assert_ended_once(&harness, &rig, &started[0]).await;
        assert_eq!(started.len(), 2);
        assert!(rig.coordinator.session_state(started[1].instance).is_none());
        wait_until("the second program has its STOP", || async {
            stop_count(&harness, started[1].process).await > 0
        })
        .await;
        assert_eq!(stop_count(&harness, started[1].process).await, 1);
        assert_eq!(cloud_rows(&harness, run).await.1, 1, "only the first lane was stored");
        assert_eq!(
            consent_status(&harness, run).await,
            (ModelLaneCloudConsentReceiptStatus::Revoked, Some(BATCH_REVOKER.into()))
        );
        rig.close().await;
        harness.close().await;
    });
}

/// Case i, and the revocation of a running batch over HTTP. Red when a refused reservation or a refused grant is
/// followed by a launch or a revocation.
#[test]
fn a_repeated_launch_request_leaves_the_running_batch_alone() {
    run_batch_test("batch-repeated", || async {
        let run = "run-batch-repeated";
        let harness = Harness::create("batch-repeated").await;
        let rig = BatchRig::of(&harness).await;
        let (checkout, elsewhere) = (BatchCheckout::new(), BatchCheckout::new());
        let (base, server) = serve_batch(&harness, &rig).await;
        let request = batch_request(&harness.scope, run, checkout.two_providers());
        let (status, body) = post_batch(&harness, &base, "grant-launch", &request).await;
        assert_eq!(status, 200, "{body}");
        let started = rig.probe.started();
        let kinds = authority_kinds(&harness, run).await;

        // The running batch holds the checkout. In another checkout and for another run nothing refuses the reservation,
        // so the grant is refused: its plan and its consent are already stored for the first run.
        let mut moved = OperatorChatSingleRunCloudLaunchRequest {
            grant: request.grant.clone(),
            selections: elsewhere.two_providers(),
        };
        moved.grant.projection_plan.run_id = "run-batch-repeated-elsewhere".into();
        for (repeat, expected) in
            [(&request, (409, "folder_in_use")), (&moved, (500, "model_lane_error"))]
        {
            let (status, body) = post_batch(&harness, &base, "grant-launch", repeat).await;
            assert_eq!((status, &body), (expected.0, &json!({ "error": expected.1 })));
            assert_eq!(rig.probe.calls(), 2);
            assert_eq!(authority_kinds(&harness, run).await, kinds);
            assert_eq!(
                consent_status(&harness, run).await,
                (ModelLaneCloudConsentReceiptStatus::Approved, None)
            );
            for lane in &started {
                assert!(rig.coordinator.session_state(lane.instance).is_some());
                assert_eq!(stop_count(&harness, lane.process).await, 0);
            }
        }

        let revoke = json!({
            "consent_receipt_id": batch_consent_id(run),
            "revoked_by_ref": BATCH_REVOKER,
            "reason": BATCH_REVOKE_REASON,
        });
        let (status, body) = post_batch(&harness, &base, "revoke", &revoke).await;
        assert_eq!(status, 200, "{body}");
        for lane in &started {
            assert_ended_once(&harness, &rig, lane).await;
        }
        server.abort();
        let _ = server.await;
        rig.close().await;
        harness.close().await;
    });
}

/// Case h. Red when `execute_routing_lifecycle` or `recover_routing_lifecycle` does not call
/// `refuse_single_run_consent_in_routing` first. The consent is refused because of the BYOK stage.
#[test]
fn a_routing_stage_refuses_a_consent_for_a_whole_run() {
    run_batch_test("batch-routing", || async {
        let run = "run-batch-routing";
        let harness = Harness::create("batch-routing").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let grant = batch_grant(&harness.scope, run);
        let plan = grant.projection_plan.clone();
        approved_batch(&harness, &rig, grant, &checkout.two_providers()).await;
        let request = OperatorChatRoutingLifecycleRequest {
            execution_id: "routing-execution-batch".into(),
            selecting_decision_id: "selecting-decision-batch".into(),
            authority: ModelLaneRoutingAuthority {
                cloud_consent_receipt_ref: Some(batch_consent_id(run)),
                validator_authority_ref: None,
                operator_authority_ref: None,
            },
            context: ModelLaneRoutingExecutionContext {
                run_id: run.into(),
                trace_id: plan.trace_id,
                run_span_id: format!("span-{run}-run"),
                coordinator_session_id: "coordinator-session-mt006".into(),
                locus_ref: "locus://mt006/batch-routing".into(),
                work_packet_id: plan.work_packet_id,
                micro_task_id: Some(plan.micro_task_id),
                task_board_id: plan.task_board_id,
                owner_session: plan.owner_session,
                initial_input_ref: "artifact://mt006/batch-routing/input".into(),
                initial_input_sha256: "c".repeat(64),
            },
            stages: vec![OperatorChatRoutingStageRequest {
                stage_id: "cloud-review".into(),
                lane_id: Some("lane-batch-routing".into()),
                selection: Some(checkout.cloud("openai", "gpt-4o-mini")),
                authority_lane_id: None,
            }],
        };
        let executed =
            create_as(&harness, rig.service.execute_routing_lifecycle(request.clone())).await;
        let recovered = update_as(&harness, rig.service.recover_routing_lifecycle(request)).await;
        for (case, error) in [
            ("execute", executed.err().expect("no routing under this consent")),
            ("recover", recovered.err().expect("no recovery under this consent")),
        ] {
            assert!(matches!(error, OperatorChatError::SingleRunConsentInRouting), "{case}: {error}");
        }
        assert_eq!(rig.probe.calls(), 0);
        assert_eq!(currency_rows(&harness, run).await, (0, 0, 0, 0));
        rig.close().await;
        harness.close().await;
    });
}

/// Case m. Red when the coordinator releases the checkout share of a lane whose STOP is not stored.
#[test]
fn a_checkout_stays_closed_until_the_last_stop_is_stored() {
    run_batch_test("batch-stop-outage", || async {
        let run = "run-batch-stop-outage";
        let harness = Harness::create("batch-stop-outage").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        launch_batch(&harness, &rig, batch_request(&harness.scope, run, checkout.two_providers()))
            .await
            .expect("launch two lanes");
        let started = rig.probe.started();
        end_session(&harness, &rig, started[1].instance).await;
        *rig.refused_stop.lock().expect("refused STOP") = Some(started[0].process);
        create_as(&harness, rig.coordinator.cancel_session(started[0].instance, "during the outage"))
            .await
            .expect_err("the STOP cannot be stored");
        assert_eq!(stop_count(&harness, started[0].process).await, 0);
        assert!(is_checkout_conflict(&foreign_launch(&harness, &rig, &checkout).await));

        *rig.refused_stop.lock().expect("refused STOP") = None;
        match create_as(&harness, rig.coordinator.cancel_session(started[0].instance, "after the outage")).await {
            // The background retry may have been faster.
            Ok(()) | Err(SwarmError::UnknownInstance(_)) => {}
            Err(error) => panic!("retry the clean-up: {error}"),
        }
        assert_ended_once(&harness, &rig, &started[0]).await;
        let foreign = foreign_launch(&harness, &rig, &checkout)
            .await
            .expect("the checkout is free after the last STOP");
        end_session(&harness, &rig, foreign).await;
        rig.close().await;
        harness.close().await;
    });
}

/// Cases k, n and o. Red, for n and o, when the checkout is locked only after the grant or compared by its path
/// alone; for k, when any launch gets a share because it names the run and the consent of the batch.
#[test]
fn a_checkout_conflict_refuses_the_batch_before_its_consent_is_stored() {
    run_batch_test("batch-checkout", || async {
        let harness = Harness::create("batch-checkout").await;
        let rig = BatchRig::of(&harness).await;
        let checkout = BatchCheckout::new();
        let is_conflict = |error: &OperatorChatError| {
            matches!(error, OperatorChatError::Swarm(SwarmError::CheckoutLeaseConflict { .. }))
        };

        let run = "run-batch-two-worktrees";
        let mut selections = checkout.two_providers();
        selections[1].worktree_id = Some(format!("{}-other", checkout.worktree));
        let error = launch_batch(&harness, &rig, batch_request(&harness.scope, run, selections))
            .await
            .expect_err("one directory under two worktree ids");
        assert!(is_conflict(&error), "{error}");
        assert_eq!(rig.probe.calls(), 0);
        assert_nothing_stored(&harness, run).await;

        let run = "run-batch-checkout-held";
        let foreign = foreign_launch(&harness, &rig, &checkout).await.expect("hold the checkout");
        let error = launch_batch(
            &harness,
            &rig,
            batch_request(&harness.scope, run, checkout.two_providers()),
        )
        .await
        .expect_err("somebody else works in this checkout");
        assert!(is_conflict(&error), "{error}");
        assert_eq!(rig.probe.calls(), 1, "only the foreign launch");
        assert_nothing_stored(&harness, run).await;
        end_session(&harness, &rig, foreign).await;

        // A second coordinator asks for a lane of the live batch: the same run, consent and lane.
        let run = "run-batch-same-ids";
        let requests = approved_batch(
            &harness,
            &rig,
            batch_grant(&harness.scope, run),
            &checkout.two_providers(),
        )
        .await;
        let instances = create_as(
            &harness,
            rig.coordinator.spawn_cloud_consent_batch(requests.clone()),
        )
        .await
        .expect("launch the approved batch");
        let other = BatchRig::of(&harness).await;
        let result =
            create_as(&harness, other.coordinator.spawn_session(requests[0].clone())).await;
        assert!(is_checkout_conflict(&result), "{result:?}");
        assert_eq!(other.probe.calls(), 0);
        for instance in instances {
            end_session(&harness, &rig, instance).await;
        }
        other.close().await;
        rig.close().await;
        harness.close().await;
    });
}

/// A single cloud lane with its own consent joins a run that a local lane started. Red when
/// `record_prepared_launch` wraps the cloud writes of a joining lane into the transaction of the run attachment, or
/// when `publish_cloud_run_of_launch` or `ensure_cloud_target_binding` lets another model or an expired consent pass.
#[test]
fn a_single_cloud_lane_joins_a_local_run_only_under_its_own_consent() {
    run_batch_test("single-lane-joins", || async {
        let harness = Harness::create("single-lane-joins").await;
        for (case, refusal) in [
            ("approved", None),
            ("other-model", Some("requested_model_id")),
            ("expired", Some("validity window is not current")),
        ] {
            let run = format!("run-single-joins-{case}");
            let (local_id, cloud_id) = (format!("lane-local-{case}"), format!("lane-cloud-{case}"));
            let local = local_lane(&run, &local_id);
            let mut local_run = currency_cloud_run(&run, &local_id);
            local_run.projection_plan_ref = None;
            local_run.consent_receipt_ref = None;
            local_run.selected_model_id = local.model_id.clone();
            local_run.candidate_model_ids = local.model_id.iter().cloned().collect();
            harness
                .as_create(harness.store.record_prepared_launch((local_run, local)))
                .await
                .expect("the local lane starts the run");

            let (from, until) = if case == "expired" { expired_window() } else { valid_window() };
            harness
                .as_create(async {
                    let plan = harness
                        .store
                        .record_cloud_projection_plan(projection(&run, &cloud_id, &harness.scope))
                        .await?;
                    harness
                        .store
                        .record_cloud_consent_receipt(receipt(
                            &run,
                            &cloud_id,
                            &plan.projection_plan_hash,
                            &harness.scope,
                            &from,
                            &until,
                        ))
                        .await
                })
                .await
                .expect("store the consent of the single lane");
            let mut lane = cloud_lane(&run, &cloud_id);
            let mut joining = currency_cloud_run(&run, &cloud_id);
            if case == "other-model" {
                lane.model_id = Some("model://dexterity/byok_cloud/gpt-4o".into());
                joining.selected_model_id = lane.model_id.clone();
                joining.candidate_model_ids = lane.model_id.iter().cloned().collect();
            }
            let result = harness
                .as_create(harness.store.record_prepared_launch((joining, lane)))
                .await;
            let mut named = replay_batch(&harness, &run).await.run.lane_ids.clone();
            named.sort();
            match refusal {
                None => {
                    let (_, stored) = result.expect("the approved lane joins the run");
                    assert_eq!(named, [cloud_id, local_id]);
                    assert_eq!(currency_rows(&harness, &run).await, (1, 1, 2, 3));
                    let covered = revoke_cloud(&harness, &stored).await.expect("revoke its consent");
                    assert_eq!(covered.len(), 1);
                    assert_eq!(covered[0].lane_id, stored.lane_id);
                }
                Some(expected) => {
                    let error = result.expect_err(case).to_string();
                    assert!(error.contains("CX-MM-007") && error.contains(expected), "{case}: {error}");
                    assert_eq!(named, [local_id], "{case}: the run is unchanged");
                    assert_eq!(currency_rows(&harness, &run).await, (0, 0, 0, 2), "{case}");
                }
            }
        }
        harness.close().await;
    });
}

/// The fixture lane, bound to the local runtime and without a consent.
fn local_lane(run: &str, lane: &str) -> NewModelLane {
    NewModelLane {
        kind: ModelLaneKind::LocalModel,
        role: "local-candidate-lane".into(),
        backend: "local_runtime".into(),
        model_id: Some("model://mt006/local".into()),
        adapter_id: "llama_cpp".into(),
        runtime_binding: RuntimeBinding::Local,
        launch_authority: LaunchAuthority::ModelRuntime,
        provider_kind: ModelLaneProviderKind::LocalRuntime,
        capability_token_ids: vec!["capability://dexterity/local-generate".into()],
        projection_plan_ref: None,
        consent_receipt_ref: None,
        ..cloud_lane(run, lane)
    }
}

/// A checkpoint of the run at one of its lanes.
fn batch_checkpoint(
    live: &ModelLaneRecord,
    checkpoint_id: &str,
    last_event_ledger_seq: i64,
) -> NewModelLaneRecoveryCheckpoint {
    NewModelLaneRecoveryCheckpoint {
        checkpoint_id: checkpoint_id.into(),
        run_id: live.run_id.clone(),
        lane_id: Some(live.lane_id.clone()),
        session_id: live.session_id.clone(),
        model_session_id: live.model_session_id.clone(),
        lane_status: ModelLaneStatus::Ready,
        checkpoint_status: ModelLaneRecoveryStatus::Checkpointed,
        last_event_ledger_seq,
        last_message_id: None,
        open_payload_refs: Vec::new(),
        lease_id: None,
        idempotency_scope: format!("recovery:{}:{checkpoint_id}", live.run_id),
        recovery_state: ModelLaneRecoveryState::Restartable,
        recovery_event_ref: Some(format!("recovery-event://{checkpoint_id}")),
        event_ledger_stream_id: live.event_ledger_stream_id.clone(),
        work_packet_id: live.work_packet_id.clone().expect("lane WP"),
        micro_task_id: live.micro_task_id.clone().expect("lane MT"),
        task_board_id: live.task_board_id.clone().expect("lane board"),
        owner_session: live.owner_session.clone(),
        idempotency_key: format!("idem-{checkpoint_id}"),
        created_at_utc: chrono::Utc::now().to_rfc3339(),
        recovery_hint_ref: Some("usermanual://model-lane/recovery".into()),
        diagnostic_payload: json!({"authority": "kernel_event_ledger"}),
    }
}

/// The writer stops after the `cloud_lane` row and before the lane, and the next try is refused. The row names the
/// document of the lane. Red when the checkpoint demands the lane, when recovery leaves the refusal out, or when
/// either of them ignores a document that the login may not read.
#[test]
fn a_prepared_lane_whose_next_try_is_refused_does_not_block_the_checkpoint() {
    use handshake_core::storage::surreal::{TestFieldMutation, TestMutationValue};
    run_batch_test("batch-prepared-refused", || async {
        let (run, first, prepared) = ("run-batch-prepared", "lane-prepared-a", "lane-prepared-b");
        let isolated = IsolatedSurrealTestStore::create().await.expect("isolated store");
        let fixture = AuthenticatedModelLaneFixture::create(
            isolated.storage(),
            "batch-prepared",
            &["model_lane.recovery.execute"],
        )
        .await
        .expect("authenticated fixture");
        let store = fixture.store();
        let create = fixture.workspace_create().await.expect("workspace Create");
        let registry = || fixture.capabilities.clone();
        let lanes = [fixture_lane(run, first, first), fixture_lane(run, first, prepared)];
        let mut planned = currency_cloud_run(run, first);
        planned.projection_plan_ref = lanes[0].projection_plan_ref.clone();
        planned.consent_receipt_ref = lanes[0].consent_receipt_ref.clone();
        let (_, live) = create
            .run_with_configured_registry(registry(), async {
                store_fixture_batch(&store, fixture_batch(&fixture.identity.scope, run, &lanes)).await?;
                store.record_prepared_launch((planned, lanes[0].clone())).await
            })
            .await
            .expect("the first lane starts the run");
        create
            .run_with_configured_registry(
                registry(),
                store.test_record_cloud_lane_without_launch_check(lanes[1].clone()),
            )
            .await
            .expect("only the cloud_lane row of the second lane is stored");
        let mut unbacked = lanes[1].clone();
        unbacked.projection_plan_ref = Some("cloud-projection-plan://never-stored".into());
        let refused = create
            .run_with_configured_registry(registry(), store.record_lane(unbacked))
            .await
            .expect_err("the next try names a plan that is not stored");
        assert!(refused.to_string().contains("CX-MM-007"), "{refused}");
        let kinds = currency_kinds(&fixture.storage.test_inspector(), "model_lane_cloud_authority", "kind", run).await;
        assert_eq!((count_kind(&kinds, "cloud_lane"), count_kind(&kinds, "consent_denial")), (2, 1));

        let save = async |checkpoint_id: &str| {
            create
                .run_with_configured_registry(registry(), async {
                    let head = store.test_recovery_run_high_watermark(run).await?;
                    store.record_recovery_checkpoint(batch_checkpoint(&live, checkpoint_id, head)).await
                })
                .await
                .map(|_| ())
        };
        let recover = async || {
            let recovered = fixture
                .operation(
                    ResourceKind::Workspace,
                    &fixture.identity.workspace_id,
                    ResourceAction::Update,
                    "model_lane.recovery.execute",
                )
                .await
                .expect("recovery authority")
                .run_with_configured_registry(registry(), store.recover_run_after_restart(run))
                .await?;
            assert_eq!(recovered.replay.lanes.len(), 1);
            let denials = recovered.cloud_consent_denials.into_iter();
            Ok::<_, ModelLaneError>(denials.map(|denial| denial.lane_id).collect::<Vec<_>>())
        };
        save("checkpoint-prepared").await.expect("checkpoint with a prepared lane");
        assert_eq!(recover().await.expect("recover the run"), [prepared]);

        let inspector = fixture.storage.test_inspector();
        let table = inspector.table_selector("model_lane_cloud_authority").await.expect("cloud catalog");
        let field = |name: &str| table.field(name).expect("cloud field");
        let rows = inspector
            .project(
                &table,
                &[field("kind"), field("record_json")],
                RowFilter::FieldEquals { field: field("aggregate_id"), value: prepared.to_owned().into() },
            )
            .await
            .expect("read the rows of the prepared lane");
        // Replaces `assert_denial_event`: the stored refusal and its event say that no provider was called.
        let refusals = inspector
            .project(
                &table,
                &[field("record_json"), field("event_payload_json")],
                RowFilter::FieldEquals { field: field("kind"), value: "consent_denial".into() },
            )
            .await
            .expect("read the stored refusal");
        let [refusal] = refusals.as_slice() else {
            panic!("one stored refusal: {refusals:?}");
        };
        for column in ["record_json", "event_payload_json"] {
            let text = refusal.values[column].as_str().expect("refusal JSON");
            let stored: serde_json::Value = serde_json::from_str(text).expect("stored refusal");
            assert_eq!((&stored["run_id"], &stored["lane_id"]), (&json!(run), &json!(prepared)), "{column}");
            assert_eq!(stored["reason_code"], "CX-MM-007", "{column}");
            assert_eq!(stored["provider_call_attempted"], false, "{column}");
            assert_eq!(stored["partial_authority_state_created"], false, "{column}");
        }
        let row = rows.iter().find(|row| row.values["kind"] == "cloud_lane").expect("the cloud_lane row");
        let id = row.record_id.key_string().expect("text key");
        let original = row.values["record_json"].as_str().expect("record JSON");
        let set = async |record: &str| {
            fixture
                .storage
                .test_mutator()
                .update_row(&table, id, &[TestFieldMutation::new(field("record_json"), TestMutationValue::string(record))])
                .await
                .expect("write the cloud_lane row as root");
        };
        let mut closed: serde_json::Value = serde_json::from_str(original).expect("cloud_lane record");
        closed["document_id"] = json!("a-document-without-access");
        set(&closed.to_string()).await;
        for (operation, answer) in [
            ("checkpoint", save("checkpoint-prepared-closed").await),
            ("recovery", recover().await.map(|_| ())),
        ] {
            assert!(
                matches!(answer, Err(ModelLaneError::RecoveryProvenanceUnverifiable)),
                "{operation}: {answer:?}"
            );
        }
        set(original).await;
        save("checkpoint-prepared-open").await.expect("checkpoint with the restored row");
        assert_eq!(recover().await.expect("recover the run again"), [prepared]);

        drop((create, store, fixture));
        isolated.shutdown_and_cleanup().await.expect("remove the isolated store");
    });
}

/// Replaces a failure between the second and the third commit of a joining lane (run extended, lane not stored),
/// which no test can cause from outside: the lane id of the second lane already belongs to another run, so the
/// product stores the run extension and then refuses the lane. One row with that lane id therefore exists, in the
/// other run only.
///
/// This proves that the state is durable and workable. No single product line turns it red, except for the last
/// refusal: red when the lane of the other run counts for it, or when recovery leaves it out.
#[test]
fn a_run_that_names_a_lane_that_was_never_stored_stays_usable() {
    run_batch_test("batch-between-commits", || async {
        let (run, other_run) = ("run-batch-gap", "run-batch-gap-other");
        let (first, lost) = ("lane-gap-a", "lane-gap-b");
        let isolated = IsolatedSurrealTestStore::create().await.expect("isolated store");
        let fixture = AuthenticatedModelLaneFixture::create(
            isolated.storage(),
            "batch-gap",
            &["model_lane.recovery.execute"],
        )
        .await
        .expect("authenticated fixture");
        let store = fixture.store();
        let scope = fixture.identity.scope.clone();
        let create = fixture.workspace_create().await.expect("workspace Create");
        let read = fixture.workspace_read().await.expect("workspace Read");
        let update = |capability: &'static str| {
            fixture.operation(
                ResourceKind::Workspace,
                &fixture.identity.workspace_id,
                ResourceAction::Update,
                capability,
            )
        };
        let registry = || fixture.capabilities.clone();

        let (from, until) = valid_window();
        let single = async {
            let plan = store
                .record_cloud_projection_plan(projection(other_run, lost, &scope))
                .await?;
            store
                .record_cloud_consent_receipt(receipt(
                    other_run,
                    lost,
                    &plan.projection_plan_hash,
                    &scope,
                    &from,
                    &until,
                ))
                .await?;
            store
                .record_prepared_launch((
                    currency_cloud_run(other_run, lost),
                    cloud_lane(other_run, lost),
                ))
                .await
        };
        create
            .run_with_configured_registry(registry(), single)
            .await
            .expect("the lane id belongs to another run");

        let lanes = [fixture_lane(run, first, first), fixture_lane(run, first, lost)];
        let joining_run = |lane: &NewModelLane| {
            let mut joining = currency_cloud_run(run, &lane.lane_id);
            joining.projection_plan_ref = lane.projection_plan_ref.clone();
            joining.consent_receipt_ref = lane.consent_receipt_ref.clone();
            joining
        };
        let (_, live) = create
            .run_with_configured_registry(registry(), async {
                store_fixture_batch(&store, fixture_batch(&scope, run, &lanes)).await?;
                store.record_prepared_launch((joining_run(&lanes[0]), lanes[0].clone())).await
            })
            .await
            .expect("the first lane starts the run");
        create
            .run_with_configured_registry(
                registry(),
                store.record_prepared_launch((joining_run(&lanes[1]), lanes[1].clone())),
            )
            .await
            .expect_err("the second lane is not stored");

        let assert_gap = || async {
            let replay = read
                .run_source_read_with_configured_registry(registry(), store.replay_run(run))
                .await
                .expect("the run stays readable");
            let mut named = replay.run.lane_ids.clone();
            named.sort();
            assert_eq!(named, [first, lost], "the extension is stored");
            assert_eq!(
                replay.lanes.iter().map(|lane| lane.lane_id.as_str()).collect::<Vec<_>>(),
                [first],
                "the lane is not"
            );
        };
        assert_gap().await;
        let kinds = currency_kinds(
            &fixture.storage.test_inspector(),
            "model_lane_cloud_authority",
            "kind",
            run,
        )
        .await;
        assert_eq!((count_kind(&kinds, "cloud_run"), count_kind(&kinds, "cloud_lane")), (1, 1));

        let mut unbacked = lanes[1].clone();
        unbacked.projection_plan_ref = Some("cloud-projection-plan://never-stored".into());
        let denied = create
            .run_with_configured_registry(registry(), store.record_lane(unbacked))
            .await
            .expect_err("the next try names a plan that is not stored");
        assert!(denied.to_string().contains("CX-MM-007"), "{denied}");
        assert_gap().await;

        create
            .run_with_configured_registry(registry(), async {
                let last_event_ledger_seq = store.test_recovery_run_high_watermark(run).await?;
                store
                    .record_recovery_checkpoint(batch_checkpoint(&live, "checkpoint-batch-gap", last_event_ledger_seq))
                    .await
            })
            .await
            .expect("checkpoint the run");
        let recovered = update("model_lane.recovery.execute")
            .await
            .expect("recovery authority")
            .run_with_configured_registry(registry(), store.recover_run_after_restart(run))
            .await
            .expect("recover the run");
        assert_eq!(recovered.replay.lanes.len(), 1);
        assert_eq!(
            recovered.cloud_consent_denials.iter().map(|denial| denial.lane_id.as_str()).collect::<Vec<_>>(),
            [lost]
        );
        assert_gap().await;

        let covered = update("fs.write")
            .await
            .expect("revocation authority")
            .run_with_configured_registry(
                registry(),
                store.test_commit_cloud_consent_revocation(
                    lanes[0].consent_receipt_ref.as_deref().expect("consent"),
                    BATCH_REVOKER,
                    BATCH_REVOKE_REASON,
                ),
            )
            .await
            .expect("revoke the consent");
        assert_eq!(
            covered.iter().map(|lane| lane.lane_id.as_str()).collect::<Vec<_>>(),
            [first]
        );

        drop((create, read, store, fixture));
        isolated.shutdown_and_cleanup().await.expect("remove the isolated store");
    });
}

/// The programs that the official CLI bridge started in this store: process id and reason of the end. The row of the
/// session itself names this process, because the bridge runs in it.
#[cfg(all(windows, feature = "test-utils"))]
async fn cli_programs(harness: &Harness) -> Vec<(u32, Option<String>)> {
    let inspector = harness.storage.test_inspector();
    let table = inspector
        .table_selector("kernel_process_lifecycle")
        .await
        .expect("inspect the process ledger");
    let field = |name: &str| table.field(name).expect("process ledger field");
    inspector
        .project(
            &table,
            &[field("os_pid"), field("stop_reason")],
            RowFilter::All,
        )
        .await
        .expect("read the process ledger")
        .into_iter()
        .filter_map(|row| {
            let pid = u32::try_from(row.values.get("os_pid")?.as_u64()?).ok()?;
            let reason = row
                .values
                .get("stop_reason")
                .and_then(|reason| reason.as_str())
                .map(str::to_owned);
            (pid != std::process::id()).then_some((pid, reason))
        })
        .collect()
}

/// Opens the program behind a process id, only to wait for its end. The held handle keeps the id from being given
/// to another process.
#[cfg(all(windows, feature = "test-utils"))]
fn open_program(pid: u32, executable: &str) -> std::os::windows::io::OwnedHandle {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE,
    };
    // SAFETY: the rights allow only waiting and reading the name; the handle is checked before it gets its one owner.
    let program = unsafe {
        let handle = OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        );
        assert!(
            !handle.is_null(),
            "open program {pid}: {}",
            std::io::Error::last_os_error()
        );
        OwnedHandle::from_raw_handle(handle)
    };
    let mut name = [0_u16; 1024];
    let mut length = name.len() as u32;
    // SAFETY: the buffer and its length belong together and outlive the call.
    let read = unsafe {
        QueryFullProcessImageNameW(program.as_raw_handle(), 0, name.as_mut_ptr(), &mut length)
    };
    assert_ne!(
        read,
        0,
        "name of program {pid}: {}",
        std::io::Error::last_os_error()
    );
    let name = PathBuf::from(String::from_utf16_lossy(&name[..length as usize]));
    assert_eq!(
        name.file_name(),
        std::path::Path::new(executable).file_name(),
        "process {pid} is not the program of this test"
    );
    program
}

/// Whether the program has ended, after a wait of at most `limit`.
#[cfg(all(windows, feature = "test-utils"))]
fn program_has_ended(program: &std::os::windows::io::OwnedHandle, limit: Duration) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    // SAFETY: the owned handle is open and has the right to wait.
    match unsafe {
        windows_sys::Win32::System::Threading::WaitForSingleObject(
            program.as_raw_handle(),
            limit.as_millis() as u32,
        )
    } {
        WAIT_OBJECT_0 => true,
        WAIT_TIMEOUT => false,
        other => panic!(
            "wait for a program: {other:#x}, {}",
            std::io::Error::last_os_error()
        ),
    }
}

/// A withdrawn consent ends a real program of an official CLI session that names it: the production factory and
/// spawner start `cli-bridge-sleep-fixture` in the Windows sandbox, and Windows itself reports its end. Red when the
/// withdrawal does not cancel such a session. A lane of a cloud provider has no program, so the repeat of a failed
/// withdrawal is proven only with the stand-in provider of this file.
#[cfg(all(windows, feature = "test-utils"))]
#[test]
#[ignore = "starts a real program in the Windows sandbox; run with -- --ignored"]
fn live_a_withdrawn_consent_ends_the_running_program_of_an_official_cli() {
    use futures::StreamExt;
    use handshake_core::model_runtime::cloud::{
        AllowlistedCliBridgeConfig, CliBridgeConfig, CliKind, CliModelAllowlist, CliOutputFormat,
        LiveCliSpawner,
    };
    use handshake_core::model_runtime::{FinishReason, GenPrompt, SamplingParams};
    use handshake_core::process_ledger::{
        ProductionSandboxKill, ReclaimResourceScope, ScopedReclaim,
    };
    use handshake_core::swarm_orchestration::{
        CloudLaneFactoryConfig, ProductionModelSessionFactory,
    };

    /// The fixture ends by itself after 30 seconds.
    const LIFETIME: Duration = Duration::from_secs(30);

    run_batch_test("live-cli-withdrawn", || async {
        let run = "run-live-cli-withdrawn";
        let harness = Harness::create("live-cli-withdrawn").await;
        let checkout = BatchCheckout::new();
        let executable = env!("CARGO_BIN_EXE_cli-bridge-sleep-fixture");

        let process_store = Arc::new(
            SurrealProcessLedgerStore::open(harness.storage.clone())
                .await
                .expect("open the production process ledger"),
        );
        let (ledger, writer) = LedgerBatcher::spawn(
            process_store.clone(),
            Arc::new(NoopOverflowSink),
            LedgerBatcherConfig::default(),
        );
        let scope = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope)
            .expect("exact scope of the login");
        let registry = LiveCliSpawner::native_cli_registry();
        let reclaim = ScopedReclaim::new(
            process_store,
            Arc::new(ProductionSandboxKill::with_registry(
                harness.storage.clone(),
                registry.clone(),
            )),
            Arc::new(ledger.clone()),
        );
        let spawner = LiveCliSpawner::new(Arc::new(ledger.clone()), registry).with_reclaim(
            Arc::new(reclaim),
            ReclaimResourceScope::from_exact(&scope).expect("reclaim scope of the login"),
        );
        let config = CliBridgeConfig {
            cli_kind: CliKind::Other,
            executable_path: executable.into(),
            args_template: ["--model", "{model}", "{prompt}"]
                .map(str::to_owned)
                .to_vec(),
            output_format: CliOutputFormat::RawText,
            env_vars: std::collections::HashMap::new(),
            working_dir: None,
            timeout_seconds: 120,
        };
        let models = CliModelAllowlist::new(["gpt-5-codex".to_owned()]).expect("one CLI model");
        let cloud = CloudLaneFactoryConfig::unconfigured().with_official_cli_provider_observed(
            "codex",
            Arc::new(spawner),
            AllowlistedCliBridgeConfig::new(config, models),
            None,
        );
        let coordinator = Arc::new(SwarmCoordinator::new_with_model_lane_store(
            SwarmConfig::new(RunBudget::defaulted(4).with_concurrency(4))
                .with_teardown_timeout(Duration::from_secs(60)),
            Arc::new(
                ProductionModelSessionFactory::new(ledger.clone(), cloud, None)
                    .with_durable_worktree_vm_store(&harness.store),
            ),
            Arc::new(RecordingSwarmSink::new()),
            ledger.clone(),
            harness.store.clone(),
        ));
        let rig = BatchRig {
            service: Arc::new(OperatorChatLaunchService::new(
                coordinator.clone(),
                ModelCatalog::empty(),
                Arc::new(NoEgressRecorder),
            )),
            coordinator,
            probe: Arc::new(BatchProbe::default()),
            refused_stop: Arc::new(Mutex::new(None)),
            ledger,
            writer,
        };

        let grant = batch_grant(&harness.scope, run);
        let plan_id = grant.projection_plan.projection_plan_id.clone();
        approved_batch(&harness, &rig, grant, &checkout.two_providers()).await;
        let mut request = rig
            .service
            .build_spawn_request(&checkout.cli())
            .expect("build the CLI launch");
        let launch = contract(&mut request);
        launch.projection_plan_ref = Some(plan_id);
        launch.consent_receipt_ref = Some(batch_consent_id(run));
        let instance = create_as(&harness, rig.coordinator.spawn_session(request))
            .await
            .expect("start the CLI session");

        let begun = std::time::Instant::now();
        let stream = rig
            .coordinator
            .generate_session(
                instance,
                GenerateRequest {
                    id: instance.model_id,
                    prompt: GenPrompt::new("sleep"),
                    sampling: SamplingParams::default(),
                    lora_overrides: vec![],
                    steering_overrides: vec![],
                    kv_prefix_handle: None,
                    cancel: CancellationToken::new(),
                    max_tokens: 64,
                    stop_sequences: vec![],
                    speculative_mode: None,
                    structured_decoding: None,
                },
            )
            .expect("send the prompt to the program");
        let answer = tokio::spawn(stream.collect::<Vec<_>>());
        wait_until("the START of the program is stored", || async {
            assert!(
                !answer.is_finished(),
                "the call ended before its program was stored"
            );
            !cli_programs(&harness).await.is_empty()
        })
        .await;
        let programs = cli_programs(&harness).await;
        let [(pid, None)] = programs[..] else {
            panic!("exactly one program runs: {programs:?}");
        };
        let program = open_program(pid, executable);
        assert!(
            !program_has_ended(&program, Duration::ZERO),
            "the program runs before the withdrawal"
        );

        revoke_batch(&harness, &rig, run)
            .await
            .expect("withdraw the consent");
        let ended = tokio::task::spawn_blocking(move || {
            program_has_ended(&program, Duration::from_secs(15))
        })
        .await
        .expect("wait for the program");
        assert!(ended, "program {pid} still runs after the withdrawal");
        assert!(
            begun.elapsed() < LIFETIME,
            "too slow to tell: the program may have ended by itself"
        );
        let answer = tokio::time::timeout(Duration::from_secs(30), answer)
            .await
            .expect("the call ends with its program")
            .expect("read the answer");
        assert!(
            matches!(answer.last(), Some(Ok(token)) if token.finish_reason == Some(FinishReason::Cancelled)),
            "{answer:?}"
        );

        end_session(&harness, &rig, instance).await;
        rig.close().await;
        assert_eq!(
            cli_programs(&harness).await,
            [(pid, Some("official_cli_bridge_cancel_kill".to_owned()))]
        );
        harness.close().await;
    });
}
