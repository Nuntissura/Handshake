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
use handshake_core::storage::surreal::SurrealStorageError;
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
        std::slice::from_ref(ended.unwrap_or(ready))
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
    assert_lane_history(harness, read, &revoked, None).await;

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
