//! MT-010 eight-surface navigation proof over exact-scope embedded SurrealDB.

mod surreal_test_store_support;
mod account_session_support;

use handshake_core::storage::surreal::{SurrealStorage};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneDiagnosticTier, ModelLaneDiagnosticTierState, ModelLaneNavigationLookup,
    ModelLaneRecoveryState, ModelLaneRecoveryStatus, ModelLaneStatus, ModelLaneStore,
    NewModelLaneDiagnosticTierStatus, NewModelLaneRecoveryCheckpoint,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId, ResourceScope,
    WorkspaceScopeRef,
};
use handshake_core::test_harness::crdt_workspace::{
    SurrealAdmissibleCrdtPosture,
};
use serde_json::json;
use std::sync::Arc;
use surreal_test_store_support::IsolatedSurrealTestStore;

#[tokio::test]
async fn all_eight_navigation_surfaces_replay_after_same_namespace_restart() {
    let mut isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("allocate navigation scope");
    let storage = isolated.storage().clone();
    let fixture = NavigationFixture::create(&storage, "navigation", None).await;
    let posture = fixture.posture("navigation", None).await;
    let message = fixture.create.run(fixture.store.record_message(posture.message.clone())).await.expect("record message");
    fixture.context("navigation", &posture, &message).await;
    let NavigationFixture { account, scope, lifecycle, store, create, read, nav, document_update,
        document_id: _, model_id: _, catalog } = fixture;
    // The context rows are later receipts of the same run stream. A checkpoint names the stream head directly before it.
    let head = create.run(store.test_recovery_run_high_watermark(&posture.run_id)).await.expect("read the run stream head");
    assert!(head > message.event_ledger_seq, "the context receipts follow the message");
    create.run(store.record_recovery_checkpoint(checkpoint(&posture, &message, head))).await.expect("record recovery checkpoint");
    // A locus that stands only in the free text of a payload resolves no run.
    let payload_locus = "locus://payload-only/navigation";
    let mut tier_status = diagnostic(&posture);
    tier_status.diagnostic_payload = json!({"authority": "kernel_event_ledger", "locus_ref": payload_locus});
    create.run(store.record_diagnostic_tier_status(tier_status)).await.expect("record diagnostic tier");
    let replay = read.run(store.replay_run(&posture.run_id)).await.expect("replay run");
    let context_bundle_id = replay.run.context_bundle_id.clone();

    let projections = vec![
        nav.run(store.navigation_by_run(&posture.run_id))
            .await
            .expect("run route"),
        nav.run(store.navigation_by_lane(&posture.lane_id))
            .await
            .expect("lane route"),
        nav.run(store.navigation_by_message(&message.message_id))
            .await
            .expect("message route"),
        nav.run(store.navigation_by_artifact_or_context(None, Some(&context_bundle_id), None))
            .await
            .expect("artifact/context route"),
        nav.run(store.navigation_by_trace(&posture.trace_id, None))
            .await
            .expect("trace route"),
        nav.run(store.navigation_by_diagnostics(
                &posture.run_id,
                Some("HBR-INT-009"),
                Some("flight_recorder"),
                None,
            ))
            .await
            .expect("diagnostics route"),
        nav.run(store.navigation_by_recovery(&posture.run_id))
            .await
            .expect("recovery route"),
        nav.run(store.navigation_by_lookup(ModelLaneNavigationLookup {
                model_session_id: Some(posture.model_session_id.clone()),
                ..Default::default()
            }))
            .await
            .expect("lookup route"),
    ];
    assert_eq!(projections.len(), 8);
    for projection in &projections {
        assert_eq!(projection.run.as_ref().expect("run").run_id, posture.run_id);
        assert!(!projection.event_ledger_refs.is_empty());
        assert!(projection
            .event_ledger_refs
            .iter()
            .all(|reference| reference.starts_with("eventledger://")));
        assert_eq!(projection.recovery_routes, [
            "GET /swarm/model-lanes/navigation/recovery/{run_id}",
            "GET /swarm/model-lanes/diagnostics/{run_id}",
            "ModelLaneStore::recover_run_after_restart",
            "ModelLaneStore::replay_run",
        ]);
    }
    // The trace and diagnostics answers name the narrowest value of the request.
    let header = |projection: &lane::ModelLaneNavigationProjection|
        (projection.lookup_kind.clone(), projection.lookup_ref.clone());
    assert_eq!(header(&projections[4]), ("trace_span".to_owned(), posture.trace_id.clone()));
    assert_eq!(header(&projections[5]), ("diagnostic_tier".to_owned(), "HBR-INT-009".to_owned()));
    let span = nav.run(store.navigation_by_trace(&posture.trace_id, Some(&message.message_span_id)))
        .await.expect("trace route with a span");
    assert_eq!(header(&span), ("trace_span".to_owned(), message.message_span_id.clone()));
    // An unknown span leaves no row that carries a span; the other rows of the run still answer, without the run.
    let unknown_span = nav.run(store.navigation_by_trace(&posture.trace_id, Some("span-unknown-navigation")))
        .await.expect("trace route with an unknown span");
    assert_eq!(header(&unknown_span), ("trace_span".to_owned(), "span-unknown-navigation".to_owned()));
    assert!(unknown_span.run.is_none() && unknown_span.lanes.is_empty() && unknown_span.messages.is_empty()
        && unknown_span.context_handoffs.is_empty() && unknown_span.recovery_events.is_empty());
    assert_eq!(unknown_span.recovery_checkpoints.len(), 1);
    let tier = nav.run(store.navigation_by_diagnostics(&posture.run_id, None, Some("flight_recorder"), None))
        .await.expect("diagnostics route by tier");
    assert_eq!(header(&tier), ("diagnostic_tier".to_owned(), "flight_recorder".to_owned()));
    let micro_task = nav.run(store.navigation_by_diagnostics(&posture.run_id, None, None, Some("MT-010")))
        .await.expect("diagnostics route by microtask");
    assert_eq!(header(&micro_task), ("diagnostic_tier".to_owned(), "MT-010".to_owned()));
    let whole_run = nav.run(store.navigation_by_diagnostics(&posture.run_id, None, None, None))
        .await.expect("diagnostics route by run");
    assert_eq!(header(&whole_run), ("diagnostic_tier".to_owned(), posture.run_id.clone()));
    // Locus: the stored binding of the run and its lane resolves, payload text does not.
    let bound_locus = replay.run.locus_binding.as_ref().expect("run locus binding").locus_binding_ref.clone();
    for kind in ["locus_ref", "locus_binding_ref"] {
        let found = nav.run(store.navigation_by_lookup(lookup(kind, &bound_locus))).await.expect("bound locus");
        assert_eq!(header(&found), (kind.to_owned(), bound_locus.clone()));
        assert_eq!(found.run.as_ref().expect("run of the locus").run_id, posture.run_id);
        assert_navigation_target_absent(
            nav.run(store.navigation_by_lookup(lookup(kind, payload_locus))).await, "payload-only locus");
    }
    // A second run stores the same locus; its lane stores one that no run stores.
    let lane_locus = "locus://lane-only/navigation";
    let mut second_run = replay.run.inner.clone();
    second_run.run_id = "run-second-locus".into();
    second_run.trace_id = "trace-second-locus".into();
    second_run.run_span_id = "run-span-second-locus".into();
    second_run.context_bundle_id = "context-bundle-second-locus".into();
    second_run.lane_ids = vec!["lane-second-locus".into()];
    second_run.event_ledger_stream_id = "model-lane://second-locus".into();
    second_run.idempotency_key = "run-second-locus".into();
    second_run.replay_order_key = "0001-second-locus".into();
    let mut second_lane = replay.lanes[0].inner.clone();
    second_lane.lane_id = "lane-second-locus".into();
    second_lane.run_id = second_run.run_id.clone();
    second_lane.trace_id = second_run.trace_id.clone();
    second_lane.lane_span_id = "lane-span-second-locus".into();
    second_lane.event_ledger_stream_id = second_run.event_ledger_stream_id.clone();
    second_lane.session_id = "session-second-locus".into();
    second_lane.model_session_id = "model-session-second-locus".into();
    let lane_binding = second_lane.locus_binding.as_mut().expect("lane locus binding");
    lane_binding.session_id = second_lane.session_id.clone();
    lane_binding.model_session_id = second_lane.model_session_id.clone();
    lane_binding.locus_binding_ref = lane_locus.into();
    let second_run_id = second_run.run_id.clone();
    create.run(store.record_run(second_run)).await.expect("record the second run");
    create.run(store.record_lane(second_lane)).await.expect("record the lane of the second run");
    for kind in ["locus_ref", "locus_binding_ref"] {
        assert!(matches!(nav.run(store.navigation_by_lookup(lookup(kind, &bound_locus))).await,
            Err(lane::ModelLaneError::AmbiguousLookup(_))), "two runs store the locus: {kind}");
        let found = nav.run(store.navigation_by_lookup(lookup(kind, lane_locus))).await.expect("lane-only locus");
        assert_eq!(found.run.as_ref().expect("run of the lane").run_id, second_run_id);
    }
    assert_eq!(projections[2].messages.len(), 1);
    assert_eq!(projections[5].diagnostic_tiers.len(), 1);
    assert_eq!(projections[6].recovery_checkpoints.len(), 1);

    drop(store); drop(create); drop(read); drop(nav); drop(document_update);
    drop(storage);
    isolated.reopen().await.expect("reopen same database");
    let storage = isolated.storage().clone();
    let reopened = ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope.clone(), lifecycle).with_model_catalog(catalog.clone());
    let nav = navigation_operation(&storage, &account, &scope, ResourceKind::Workspace,
        scope.workspace.as_ref().expect("same workspace").as_str(), ResourceAction::Read, "model_lane.navigation.read").await;
    assert_eq!(
        nav.run(reopened.navigation_by_message(&message.message_id))
            .await
            .expect("message route survives restart")
            .messages,
        projections[2].messages
    );
    drop(reopened); drop(nav); drop(catalog);
    drop(storage);
    isolated.cleanup().await.expect("cleanup navigation scope");
}

/// A context row stores only its own content; the handoffs and messages it depends on are read through
/// their own navigation inputs. So it is found as soon as it is recorded, without a refresh, and it is
/// hidden while any row it depends on is hidden or was changed.
#[tokio::test]
async fn context_rows_are_found_when_recorded_and_hidden_with_the_rows_they_depend_on() {
    use handshake_core::storage::surreal::{refresh_model_lane_derived_inputs_for_test, TestModelLaneField};
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate navigation scope");
    let storage = isolated.storage().clone();
    let label = "context-rows";
    let fixture = NavigationFixture::create(&storage, label, None).await;
    let posture = fixture.posture(label, None).await;
    let message = fixture.create.run(fixture.store.record_message(posture.message.clone())).await.expect("record message");
    fixture.context(label, &posture, &message).await;
    let first = NavigationFixture::handoff(label, &posture, &message);

    // Just recorded: found by the bundle and by the artifact, with no refresh in between.
    let by_bundle = fixture.by_context(None, Some(&first.context_bundle_id)).await.expect("the recorded bundle is found");
    assert_eq!((by_bundle.context_handoffs.len(), by_bundle.artifacts.len(), by_bundle.messages.len()), (1, 1, 1));
    assert_eq!(by_bundle.context_handoffs[0].aggregate_id, first.handoff_id);
    let by_artifact = fixture.by_context(Some(&first.artifact_ref), None).await.expect("the recorded artifact is found");
    assert_eq!((by_artifact.context_handoffs.len(), by_artifact.artifacts.len()), (1, 1));

    // A changed stored value hides the handoff and the artifact that depends on it; the statement of the upgrade derives it again.
    let wrong_hash = "0".repeat(64);
    let hash = storage.test_swap_model_lane_field(TestModelLaneField::ContextArtifactHash, "context_handoff", &first.handoff_id, &wrong_hash)
        .await.expect("change the stored handoff input");
    assert_eq!(hash, first.artifact_sha256, "the handoff stores its own artifact hash");
    fixture.assert_context_hidden(&first).await;
    refresh_model_lane_derived_inputs_for_test(&storage).await.expect("refresh the derived inputs");
    assert_eq!(fixture.by_context(None, Some(&first.context_bundle_id)).await.expect("repaired bundle"), by_bundle);

    // The stored input of the message itself was changed. The context rows are unchanged and stay readable; only
    // the reader, which needs the input of every message they depend on, hides them. The same statement derives it again.
    let sender = storage.test_swap_model_lane_field(TestModelLaneField::MessageSenderLane, "message", &message.message_id, "another-lane")
        .await.expect("change the stored message input");
    assert_eq!(sender, message.from_lane_id, "the message stores its own sending lane");
    fixture.assert_context_hidden(&first).await;
    refresh_model_lane_derived_inputs_for_test(&storage).await.expect("refresh the derived message input");
    assert_eq!(fixture.by_context(None, Some(&first.context_bundle_id)).await.expect("repaired message"), by_bundle);

    // A message the reader may not see hides both context rows; the run itself stays visible.
    let other_session = uuid::Uuid::now_v7().to_string();
    let session = storage.test_swap_model_lane_field(TestModelLaneField::SessionId, "message", &message.message_id, &other_session)
        .await.expect("give the message to another session");
    fixture.assert_context_hidden(&first).await;
    let run = fixture.nav.run(fixture.store.navigation_by_run(&posture.run_id)).await.expect("the run stays visible");
    assert_eq!(run.run.as_ref().expect("run").run_id, posture.run_id);
    assert!(run.context_handoffs.is_empty() && run.artifacts.is_empty() && run.messages.is_empty());
    storage.test_swap_model_lane_field(TestModelLaneField::SessionId, "message", &message.message_id, &session)
        .await.expect("return the message");
    assert_eq!(fixture.by_context(None, Some(&first.context_bundle_id)).await.expect("message visible again"), by_bundle);

    // A second handoff of the same artifact is found at once, and the artifact now depends on both.
    let mut second = first.clone();
    second.handoff_id = format!("{}-second", first.handoff_id);
    second.handoff_span_id = format!("{}-second", first.handoff_span_id);
    second.idempotency_key = format!("{}-second", first.idempotency_key);
    second.replay_order_key = format!("{}-second", first.replay_order_key);
    fixture.create.run(fixture.store.record_context_bundle_handoff(second.clone())).await.expect("record the second handoff");
    let both = fixture.by_context(Some(&first.artifact_ref), None).await.expect("both handoffs of the artifact");
    let mut handoffs: Vec<_> = both.context_handoffs.iter().map(|row| row.aggregate_id.as_str()).collect();
    handoffs.sort_unstable();
    assert_eq!(handoffs, [first.handoff_id.as_str(), second.handoff_id.as_str()]);
    assert_eq!(both.artifacts.len(), 1);
    let hash = storage.test_swap_model_lane_field(TestModelLaneField::ContextArtifactHash, "context_handoff", &second.handoff_id, &wrong_hash)
        .await.expect("change the second handoff only");
    let partial = fixture.by_context(Some(&first.artifact_ref), None).await.expect("the first handoff stays visible");
    assert_eq!(partial.context_handoffs.iter().map(|row| row.aggregate_id.as_str()).collect::<Vec<_>>(), [first.handoff_id.as_str()]);
    assert!(partial.artifacts.is_empty(), "an artifact is not shown with only a part of its handoffs");
    storage.test_swap_model_lane_field(TestModelLaneField::ContextArtifactHash, "context_handoff", &second.handoff_id, &hash)
        .await.expect("restore the second handoff");
    assert_eq!(fixture.by_context(Some(&first.artifact_ref), None).await.expect("both handoffs again"), both);

    drop(fixture);
    drop(storage);
    isolated.cleanup().await.expect("cleanup navigation scope");
}

/// DX-172-CRDT-OWN-LEDGER-READ-01 (WP012-P2-AUTH-R2-007): a model_lane_crdt EventLedger row is readable
/// under a CRDT/proposal read purpose only to the exact record user its own stored five-ID tuple names;
/// a foreign account, the same account's other session, another access space and another purpose see
/// nothing, and the denial is absence (0 rows), never an error.
#[tokio::test]
async fn crdt_ledger_rows_read_only_by_their_own_exact_tuple_under_a_crdt_read_purpose() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate crdt ledger scope");
    let storage = isolated.storage().clone();
    // The kernel_event_ledger field permissions call production model-lane functions.
    handshake_core::storage::surreal::bootstrap_production_schemas(&storage).await.expect("bootstrap production schemas");
    let binding = "crdt-own-ledger-binding";
    let capabilities = vec!["fs.read".to_owned(), "fs.write".to_owned(), "model_lane.navigation.read".to_owned()];
    let provision = |key: &'static str| {
        let storage = storage.clone(); let capabilities = capabilities.clone();
        async move {
            storage.provision_principal(key, key, "human_account", key, "Operator", &capabilities, key,
                Some(binding), std::time::Duration::from_secs(3600)).await.expect("provision principal")
        }
    };
    let owner = provision("crdt-own-ledger-owner").await;
    let foreign = provision("crdt-own-ledger-foreign").await;
    let workspace = uuid::Uuid::now_v7().to_string();
    let resource = storage.register_workspace_resource(&owner.identity, &workspace).await.expect("register workspace");
    let grant = storage.grant_resource(&owner.identity.account_id, &owner.identity.access_space_id, ResourceGrantSpec {
        principal_id: owner.identity.principal_id.clone(), resource_id: resource.resource_id.clone(),
        actions: vec![ResourceAction::Read], capability_ids: capabilities.clone(),
        expires_at: Some(owner.session.expires_at), delegation_chain: vec![],
    }).await.expect("owner workspace grant");
    let foreign_workspace = uuid::Uuid::now_v7().to_string();
    let foreign_resource = storage.register_workspace_resource(&foreign.identity, &foreign_workspace).await.expect("register foreign workspace");
    let foreign_grant = storage.grant_resource(&foreign.identity.account_id, &foreign.identity.access_space_id, ResourceGrantSpec {
        principal_id: foreign.identity.principal_id.clone(), resource_id: foreign_resource.resource_id.clone(),
        actions: vec![ResourceAction::Read], capability_ids: capabilities.clone(),
        expires_at: Some(foreign.session.expires_at), delegation_chain: vec![],
    }).await.expect("foreign workspace grant");
    let other_session = storage.issue_authenticated_session(&owner.identity.account_id, &owner.identity.principal_id,
        &owner.identity.access_space_id, Some(binding), std::time::Duration::from_secs(3600)).await.expect("same account, other session");
    let row = |space: &str, ws: &str| json!({
        "event_version": "kernel_event_v1", "kernel_task_run_id": "run-crdt-own-ledger", "session_run_id": "run-crdt-own-ledger",
        "aggregate_type": "knowledge_crdt_ai_edit_proposal", "aggregate_id": "proposal-crdt-own-ledger",
        "event_type": "AI_EDIT_PROPOSAL_RECORDED", "actor_kind": "model_adapter", "actor_id": "local_model:crdt-own-ledger",
        "correlation_id": "trace-crdt-own-ledger", "payload_hash": "0".repeat(64), "source_component": "model_lane_crdt",
        "payload": {"proposal_id": "proposal-crdt-own-ledger", "document_id": "KRD-crdt-own-ledger"},
        "wsids": [ws], "owner_account_id": owner.identity.account_id, "actor_principal_id": owner.identity.principal_id,
        "authenticated_session_id": owner.session.session_id, "access_space_id": space, "workspace_id": ws,
    });
    let own = storage.test_admin_create_crdt_ledger_row(row(&owner.identity.access_space_id, &workspace)).await.expect("own-tuple crdt ledger row");
    let other_space = storage.test_admin_create_crdt_ledger_row(row(&foreign.identity.access_space_id, &workspace)).await.expect("other-space crdt ledger row");
    let other_workspace_id = uuid::Uuid::now_v7().to_string();
    let other_workspace = storage.test_admin_create_crdt_ledger_row(row(&owner.identity.access_space_id, &other_workspace_id)).await.expect("other-workspace crdt ledger row");
    let visible = |token: String, session: String, grant_id: String, ws: String, res: String, purpose: &'static str, event: String| {
        let storage = storage.clone();
        async move {
            storage.test_record_user_ledger_visible(&token, binding, &session, &grant_id, &ws, &res, "fs.read", purpose, &event)
                .await.expect("record-user ledger read returns absence, never an error")
        }
    };
    let as_owner = |purpose: &'static str, event: &String| visible(owner.session.token.clone(), owner.session.session_id.clone(),
        grant.grant_id.clone(), workspace.clone(), resource.resource_id.clone(), purpose, event.clone());
    assert_eq!(as_owner("navigation_read", &own).await, 1, "the exact own tuple reads its CRDT ledger row");
    assert_eq!(as_owner("source_read", &own).await, 0, "another purpose cannot read the CRDT ledger row");
    assert_eq!(as_owner("navigation_read", &other_space).await, 0, "a row stored for another access space stays invisible");
    assert_eq!(as_owner("navigation_read", &other_workspace).await, 0, "the same session's row in another workspace stays invisible");
    assert_eq!(visible(other_session.token.clone(), other_session.session_id.clone(), grant.grant_id.clone(), workspace.clone(),
        resource.resource_id.clone(), "navigation_read", own.clone()).await, 0, "the same account's other session cannot read it");
    // DX-172-NAV-PAYLOAD-HASH-01: under navigation_read the own-tuple row exposes its payload hash, never its payload.
    let fields = |token: String, session: String, grant_id: String, ws: String, res: String, event: String| {
        let storage = storage.clone();
        async move {
            storage.test_record_user_ledger_fields(&token, binding, &session, &grant_id, &ws, &res, "fs.read", "navigation_read", &event)
                .await.expect("record-user ledger field read returns absence, never an error")
        }
    };
    let hash_of = |rows: &Vec<serde_json::Value>| rows.first().map(|row| row["payload_hash"].clone()).unwrap_or(serde_json::Value::Null);
    let owner_fields = fields(owner.session.token.clone(), owner.session.session_id.clone(), grant.grant_id.clone(), workspace.clone(),
        resource.resource_id.clone(), own.clone()).await;
    assert_eq!(hash_of(&owner_fields), json!("0".repeat(64)), "the own-tuple row's payload hash is selectable under navigation_read");
    assert!(owner_fields[0]["payload"].is_null(), "payload stays hidden from the owner under navigation_read");
    assert!(owner_fields[0]["payload_document_id"].is_null(), "payload.* stays hidden from the owner under navigation_read");
    assert!(hash_of(&fields(other_session.token.clone(), other_session.session_id.clone(), grant.grant_id.clone(), workspace.clone(),
        resource.resource_id.clone(), own.clone()).await).is_null(), "another session reads no payload hash");
    assert!(hash_of(&fields(owner.session.token.clone(), owner.session.session_id.clone(), grant.grant_id.clone(), workspace.clone(),
        resource.resource_id.clone(), other_workspace.clone()).await).is_null(), "a row in another workspace exposes no payload hash");
    assert!(hash_of(&fields(foreign.session.token.clone(), foreign.session.session_id.clone(), foreign_grant.grant_id.clone(),
        foreign_workspace.clone(), foreign_resource.resource_id.clone(), own.clone()).await).is_null(), "a foreign account reads no payload hash");
    assert_eq!(visible(foreign.session.token.clone(), foreign.session.session_id.clone(), foreign_grant.grant_id.clone(),
        foreign_workspace.clone(), foreign_resource.resource_id.clone(), "navigation_read", own.clone()).await, 0,
        "a foreign account cannot read it");
    isolated.cleanup().await.expect("cleanup crdt ledger scope");
}

/// Provision one principal on the shared grant-holder binding (third argument is the principal kind).
async fn ledger_principal(storage: &SurrealStorage, account: &str, principal: &str, kind: &str, space: &str)
    -> handshake_core::storage::surreal::resource_authority::ProvisionedPrincipal {
    let capabilities = vec!["fs.read".to_owned(), "fs.write".to_owned(), "model_lane.navigation.read".to_owned()];
    storage.provision_principal(account, principal, kind, principal, "Operator", &capabilities, space,
        Some(LEDGER_NEGATIVE_BINDING), std::time::Duration::from_secs(3600)).await.expect("provision principal")
}
const LEDGER_NEGATIVE_BINDING: &str = "ledger-negative-binding";

async fn ledger_grant(storage: &SurrealStorage, principal: &handshake_core::storage::surreal::resource_authority::ProvisionedPrincipal,
    resource_id: &str, action: handshake_core::storage::surreal::resource_authority::ResourceAction,
    expires_at: Option<chrono::DateTime<chrono::Utc>>) -> String {
    storage.grant_resource(&principal.identity.account_id, &principal.identity.access_space_id,
        handshake_core::storage::surreal::resource_authority::ResourceGrantSpec {
            principal_id: principal.identity.principal_id.clone(), resource_id: resource_id.to_owned(),
            actions: vec![action], capability_ids: vec!["fs.read".to_owned(), "fs.write".to_owned(), "model_lane.navigation.read".to_owned()],
            expires_at: expires_at.or(Some(principal.session.expires_at)), delegation_chain: vec![],
        }).await.expect("grant").grant_id
}

/// DX-172-ROLE-CREATE-READBACK-01 (CG-27, R2-007): during a role-evidence creation the writer reads back only
/// the ledger row it just allocated; without the creation context, from another session, or for a different
/// event id under the same creation context the row reads 0.
#[tokio::test]
async fn role_create_readback_reads_only_the_created_row_in_its_create_context() {
    use handshake_core::storage::surreal::resource_authority::ResourceAction;
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate role readback scope");
    let storage = isolated.storage().clone();
    handshake_core::storage::surreal::bootstrap_production_schemas(&storage).await.expect("bootstrap production schemas");
    let owner = ledger_principal(&storage, "role-readback-owner", "role-readback-owner", "human_account", "role-readback-owner").await;
    let workspace = uuid::Uuid::now_v7().to_string();
    let resource = storage.register_workspace_resource(&owner.identity, &workspace).await.expect("register workspace");
    let grant = ledger_grant(&storage, &owner, &resource.resource_id, ResourceAction::Read, None).await;
    let other_session = storage.issue_authenticated_session(&owner.identity.account_id, &owner.identity.principal_id,
        &owner.identity.access_space_id, Some(LEDGER_NEGATIVE_BINDING), std::time::Duration::from_secs(3600)).await.expect("other session");
    let operation = uuid::Uuid::now_v7().to_string();
    let role_row = |ws: &str| json!({
        "event_version": "kernel_event_v1", "kernel_task_run_id": "run-role-readback", "session_run_id": "role-authority:run-role-readback",
        "aggregate_type": "role_evidence", "aggregate_id": "action-role-readback", "event_type": "MODEL_LANE_AUTHORITY_RECORDED",
        "actor_kind": "principal", "actor_id": owner.identity.principal_id, "payload_hash": "0".repeat(64), "source_component": "model_lane",
        "payload": {"record_kind": "role_evidence", "run_id": "run-role-readback", "event_stream_version": 1, "event_payload_json": "{}", "issuance_operation_id": operation},
        "wsids": [ws], "owner_account_id": owner.identity.account_id, "actor_principal_id": owner.identity.principal_id,
        "authenticated_session_id": owner.session.session_id, "access_space_id": owner.identity.access_space_id, "workspace_id": ws,
        "authority_session_key": owner.session.session_id,
    });
    let event = storage.test_admin_create_crdt_ledger_row(role_row(&workspace)).await.expect("created role-evidence ledger row");
    let other_workspace = uuid::Uuid::now_v7().to_string();
    let other_workspace_event = storage.test_admin_create_crdt_ledger_row(role_row(&other_workspace)).await
        .expect("created role-evidence ledger row in another workspace");
    let read_event = |token: &str, session: &str, create: Option<(&str, &str, &str)>, event: &str| {
        let storage = storage.clone(); let (token, session) = (token.to_owned(), session.to_owned());
        let create = create.map(|(a, b, c)| (a.to_owned(), b.to_owned(), c.to_owned()));
        let (grant, workspace, resource, event) = (grant.clone(), workspace.clone(), resource.resource_id.clone(), event.to_owned());
        async move {
            storage.test_role_create_readback_visible(&token, LEDGER_NEGATIVE_BINDING, &session, &grant, &workspace, &resource,
                create.as_ref().map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str())), &event)
                .await.expect("record-user ledger read returns absence, never an error")
        }
    };
    let read = |token: &str, session: &str, create: Option<(&str, &str, &str)>| read_event(token, session, create, &event);
    assert_eq!(read(&owner.session.token, &owner.session.session_id, Some(("role_evidence", &event, &operation))).await, 1,
        "the writer reads back the row its creation just allocated");
    assert_eq!(read(&owner.session.token, &owner.session.session_id, None).await, 0,
        "without the creation context (another purpose) the row stays invisible");
    assert_eq!(read(&other_session.token, &other_session.session_id, Some(("role_evidence", &event, &operation))).await, 0,
        "another session cannot read the created row");
    assert_eq!(read(&owner.session.token, &owner.session.session_id, Some(("role_evidence", "evt-model-lane-other", &operation))).await, 0,
        "a creation context for a different event id cannot read the row");
    assert_eq!(read_event(&owner.session.token, &owner.session.session_id, Some(("role_evidence", &other_workspace_event, &operation)),
        &other_workspace_event).await, 0, "a created row in another workspace than the creation context reads 0");
    isolated.cleanup().await.expect("cleanup role readback scope");
}

/// DX-172-GRANT-HOLDER-RESOURCE-READ-01 (WP012-P2-AUTH-R2-003, R2-007): the canonical workspace
/// external_resource_id is readable only to the exact live holder of an active fs.read grant on that
/// resource; a revoked grant and a foreign account's grant read nothing.
#[tokio::test]
async fn resource_external_id_reads_only_for_an_active_exact_grant_holder() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate grant-holder scope");
    let storage = isolated.storage().clone();
    let capabilities = vec!["fs.read".to_owned(), "fs.write".to_owned()];
    let provision = |key: &'static str| {
        let storage = storage.clone(); let capabilities = capabilities.clone();
        async move {
            storage.provision_principal(key, key, "human_account", key, "Operator", &capabilities, key,
                Some("grant-holder-binding"), std::time::Duration::from_secs(3600)).await.expect("provision principal")
        }
    };
    let owner = provision("grant-holder-owner").await;
    let foreign = provision("grant-holder-foreign").await;
    let workspace = uuid::Uuid::now_v7().to_string();
    let resource = storage.register_workspace_resource(&owner.identity, &workspace).await.expect("register workspace");
    let foreign_workspace = uuid::Uuid::now_v7().to_string();
    let foreign_resource = storage.register_workspace_resource(&foreign.identity, &foreign_workspace).await.expect("register foreign workspace");
    let grant = |principal: &handshake_core::storage::surreal::resource_authority::ProvisionedPrincipal, resource_id: String| {
        let storage = storage.clone(); let principal = principal.clone(); let capabilities = capabilities.clone();
        async move {
            storage.grant_resource(&principal.identity.account_id, &principal.identity.access_space_id, ResourceGrantSpec {
                principal_id: principal.identity.principal_id.clone(), resource_id,
                actions: vec![ResourceAction::Read], capability_ids: capabilities,
                expires_at: Some(principal.session.expires_at), delegation_chain: vec![],
            }).await.expect("grant workspace read")
        }
    };
    let owner_grant = grant(&owner, resource.resource_id.clone()).await;
    let foreign_grant = grant(&foreign, foreign_resource.resource_id.clone()).await;
    // (session token, session id, grant id, workspace, grant resource) of one exact record-user scope.
    type Scope = (String, String, String, String, String);
    let scope = |principal: &handshake_core::storage::surreal::resource_authority::ProvisionedPrincipal, grant_id: String, workspace: String, resource_id: String| -> Scope {
        (principal.session.token.clone(), principal.session.session_id.clone(), grant_id, workspace, resource_id)
    };
    let owner_scope = scope(&owner, owner_grant.grant_id.clone(), workspace.clone(), resource.resource_id.clone());
    let read_as = |scope: Scope, resource_id: String| {
        let storage = storage.clone();
        async move {
            storage.test_record_user_resource_external_id(&scope.0, "grant-holder-binding", &scope.1, &scope.2, &scope.3, &scope.4, &resource_id)
                .await.expect("record-user read")
        }
    };
    assert_eq!(read_as(owner_scope.clone(), resource.resource_id.clone()).await, vec![json!(workspace)],
        "the active exact grant holder reads the canonical external id");
    let foreign_scope = scope(&foreign, foreign_grant.grant_id.clone(), foreign_workspace.clone(), foreign_resource.resource_id.clone());
    assert!(!read_as(foreign_scope, resource.resource_id.clone()).await.contains(&json!(workspace)),
        "a foreign account's grant must not reveal another account's external id");
    storage.revoke_grant(&owner_grant.grant_id).await.expect("revoke owner grant");
    assert!(!read_as(owner_scope, resource.resource_id.clone()).await.contains(&json!(workspace)),
        "a revoked grant must not reveal the external id");
    isolated.cleanup().await.expect("cleanup grant-holder scope");
}

#[tokio::test]
async fn navigation_denials_are_non_leaking_and_non_mutating_for_every_scope_field() {
    let observer = ledger_put_observer::Observer::start();
    let mut isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("allocate navigation denial scope");
    let storage = isolated.storage().clone();
    let fixture = NavigationFixture::create(&storage, "navigation-denial", observer.as_ref()).await;
    let posture = fixture.posture("navigation-denial", observer.as_ref()).await;
    let message = fixture.create.run(fixture.store.record_message(posture.message.clone())).await.expect("record message");
    let NavigationFixture { account, scope, lifecycle, store: owner, create, read, nav, document_update,
        document_id: _, model_id: _, catalog } = fixture;
    let before = read.run(owner.test_scoped_authority_receipts(&posture.run_id, 64))
        .await
        .expect("baseline receipts");

    for foreign_scope in one_field_mismatches(&scope) {
        let foreign = ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), foreign_scope, lifecycle.clone());
        assert!(nav.run(foreign.navigation_by_run(&posture.run_id)).await.is_err());
        assert!(nav.run(foreign.navigation_by_lane(&posture.lane_id)).await.is_err());
        assert!(nav.run(foreign.navigation_by_message(&message.message_id))
            .await
            .is_err());
        assert!(nav.run(foreign.navigation_by_lookup(ModelLaneNavigationLookup {
                trace_id: Some(posture.trace_id.clone()),
                ..Default::default()
            }))
            .await
            .is_err());
    }
    let stale = ModelLaneStore::new_test_stale_access(storage.clone(), scope.clone());
    let revoked = ModelLaneStore::new_test_revoked_access(storage.clone(), scope.clone());
    assert!(nav.run(stale.navigation_by_run(&posture.run_id)).await.is_err());
    assert!(nav.run(revoked.navigation_by_run(&posture.run_id)).await.is_err());
    assert!(nav.run(owner.navigation_by_run("absent-run")).await.is_err());
    assert_eq!(
        read.run(owner.test_scoped_authority_receipts(&posture.run_id, 64))
            .await
            .expect("denials preserve canonical rows"),
        before
    );
    assert_eq!(
        nav.run(owner.navigation_by_message(&message.message_id))
            .await
            .expect("owner remains authorized")
            .messages
            .len(),
        1
    );
    drop(owner); drop(create); drop(read); drop(nav); drop(document_update); drop(catalog);
    drop(stale); drop(revoked);
    drop(storage);
    isolated
        .cleanup()
        .await
        .expect("cleanup navigation denial scope");
}

async fn admission_rows(
    inspector: &handshake_core::storage::surreal::SurrealTestInspector,
    table: &str,
    filter: Option<(&str, &str)>,
) -> u64 {
    use handshake_core::storage::surreal::RowFilter;
    let selector = inspector.table_selector(table).await.expect("inspect table");
    let filter = match filter {
        Some((field, value)) => RowFilter::FieldEquals {
            field: selector.field(field).expect("inspect field"),
            value: value.into(),
        },
        None => RowFilter::All,
    };
    inspector.row_count(&selector, filter).await.expect("count rows as admin")
}

/// sec-review-01 N1 / C4: after the record-user query gate was replaced by the
/// unmasked create permission (option B with C1-C3), each single admission defect is
/// denied by the database and writes no message, ledger or other authority row. The
/// positive control in the same harness proves the denial is not a masked false negative.
#[tokio::test]
async fn crdt_admission_single_defects_are_denied_by_the_database_without_rows() {
    use handshake_core::storage::surreal::MessageAdmissionTamper as Tamper;
    let mut isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("allocate admission defect scope");
    let storage = isolated.storage().clone();
    let fixture = NavigationFixture::create(&storage, "admission-defect", None).await;
    let posture = fixture.posture("admission-defect", None).await;
    let message_id = posture.message.message_id.clone();
    let inspector = storage.test_inspector();
    let authority_before = admission_rows(&inspector, "model_lane_authority", None).await;
    let ledger_before = admission_rows(&inspector, "kernel_event_ledger", None).await;
    for tamper in [
        Tamper::AdmittedAtPlusOneMs,
        Tamper::BindingLane,
        Tamper::BindingRun,
        Tamper::FenceToken,
        Tamper::FenceRevision,
        Tamper::WrongPurpose,
    ] {
        fixture.store.test_install_message_admission_tamper(&message_id, Some(tamper));
        let denied = fixture.create.run(fixture.store.record_message(posture.message.clone())).await;
        fixture.store.test_install_message_admission_tamper(&message_id, None);
        let error = denied.expect_err(&format!("{tamper:?} must be denied"));
        eprintln!("N1 {tamper:?} denied: {error}");
        // sec-review-02 SR2-07: each defect is refused by its owning layer. Binding and
        // admission-time defects are refused by the ledger receipt permission (the receipt
        // CREATE is skipped, so the message row cannot link a receipt); fence defects by the
        // query precondition; a wrong purpose by the C2 gate.
        let expected = match tamper {
            Tamper::AdmittedAtPlusOneMs | Tamper::BindingLane | Tamper::BindingRun =>
                "for field `event_ledger_event_id`",
            Tamper::FenceToken | Tamper::FenceRevision => "model-lane message authority changed before admission",
            Tamper::WrongPurpose => "model-lane CRDT admission requires the original authenticated guarded message create",
        };
        assert!(error.to_string().contains(expected), "{tamper:?} refused by an unexpected layer: {error}");
        assert_eq!(admission_rows(&inspector, "model_lane_authority", Some(("aggregate_id", &message_id))).await, 0,
            "{tamper:?} wrote a message row");
        assert_eq!(admission_rows(&inspector, "kernel_event_ledger", Some(("aggregate_id", &message_id))).await, 0,
            "{tamper:?} wrote a message ledger row");
        assert_eq!(admission_rows(&inspector, "model_lane_authority", None).await, authority_before,
            "{tamper:?} wrote another authority row");
        assert_eq!(admission_rows(&inspector, "kernel_event_ledger", None).await, ledger_before,
            "{tamper:?} wrote another ledger row");
    }
    let message = fixture.create.run(fixture.store.record_message(posture.message.clone()))
        .await
        .expect("positive control: the untampered CRDT message is admitted");
    assert_eq!(message.message_id, message_id);
    assert!(message.crdt_authority_binding.is_some(), "the admitted message carries its CRDT binding");
    assert_eq!(admission_rows(&inspector, "model_lane_authority", Some(("aggregate_id", &message_id))).await, 1);
    assert_eq!(admission_rows(&inspector, "kernel_event_ledger", Some(("aggregate_id", &message_id))).await, 1);
    let NavigationFixture { account, scope, lifecycle, store, create, read, nav, document_update,
        document_id: _, model_id: _, catalog } = fixture;
    drop((scope, lifecycle, store, create, read, nav, document_update, catalog, inspector));
    drop(storage);
    isolated.cleanup().await.expect("cleanup admission defect scope");
    drop(account);
}

/// A MemoryPack reference (also asked for as `fems_ref`) or hash resolves only runs whose own stored pack was
/// verified for a caller with `memory.read`. Everything else, an ambiguity included, is the answer for an unknown value.
#[tokio::test]
async fn memory_pack_lookup_resolves_only_runs_with_a_pack_the_caller_may_read() {
    use handshake_core::storage::surreal::{TestFieldMutation, TestMutationValue};
    use handshake_core::test_harness::crdt_workspace::AUTHENTICATED_FIXTURE_OWNER_CAPABILITIES;
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate memory pack scope");
    let storage = isolated.storage().clone();
    let capabilities = ["model_lane.navigation.read", "memory.commit"];
    let owner = AuthenticatedModelLaneFixture::create(&storage, "memory-lookup-owner", &capabilities)
        .await.expect("owner fixture");
    let foreign = AuthenticatedModelLaneFixture::create(&storage, "memory-lookup-foreign", &capabilities)
        .await.expect("second account fixture");
    for fixture in [&owner, &foreign] {
        fixture.grant_workspace(ResourceAction::Read, "model_lane.navigation.read").await.expect("navigation grant");
    }
    let recorded = owner.record_memory_pack("lookup", 1).await.expect("stored MemoryPack");
    let (reference, hash) = (recorded.pack.pack_id.as_str(), recorded.pack.memory_pack_hash.as_str());
    let other_hash = "2".repeat(64);
    let other_reference = "memory-pack://memory-lookup/not-stored";
    assert_ne!(hash, other_hash);

    record_memory_run(&owner, "visible", reference, hash).await;
    // Neither run has a verified pack: one stores another hash, one stores another reference.
    record_memory_run(&owner, "other-hash", reference, &other_hash).await;
    record_memory_run(&owner, "other-reference", other_reference, hash).await;
    // The second account names the same pack, which it cannot read.
    record_memory_run(&foreign, "foreign", reference, hash).await;

    let pack_lookups = [("memory_pack_ref", reference), ("memory_pack_hash", hash), ("fems_ref", reference)];
    for (kind, value) in pack_lookups {
        let found = memory_lookup(&owner, kind, value).await.expect("the one run with a readable pack");
        assert_eq!((found.lookup_kind.as_str(), found.lookup_ref.as_str()), (kind, value));
        let run = found.run.as_ref().expect("run of the pack");
        assert_eq!(run.run_id, "run-memory-lookup-visible");
        let pack = run.memory_pack.as_ref().expect("readable pack");
        assert_eq!((pack.reference.as_str(), pack.hash.as_str()), (reference, hash));
        assert_navigation_target_absent(memory_lookup(&foreign, kind, value).await, "foreign account");
    }
    for (kind, value) in [
        ("memory_pack_hash", other_hash.as_str()), ("memory_pack_ref", other_reference),
        ("memory_pack_hash", "not-a-hash"), ("memory_pack_ref", "memory-pack://memory-lookup/unknown"),
        ("fems_ref", other_reference), ("fems_ref", "memory-pack://memory-lookup/unknown"),
        ("fems_ref", hash), ("fems_ref", "fems://source/memory-lookup"),
    ] {
        assert_navigation_target_absent(memory_lookup(&owner, kind, value).await, "no verified pack");
    }

    // The locus of the owner's run is the owner's alone.
    for kind in ["locus_ref", "locus_binding_ref"] {
        let locus = "locus://memory-lookup/visible";
        let found = memory_lookup(&owner, kind, locus).await.expect("the owner's locus");
        assert_eq!(found.run.as_ref().expect("run of the locus").run_id, "run-memory-lookup-visible");
        assert_navigation_target_absent(memory_lookup(&foreign, kind, locus).await, "locus of another account");
    }

    // This run has no other rows, so a span that none of them carries leaves no target.
    let navigation = owner.operation(ResourceKind::Workspace, &owner.identity.workspace_id, ResourceAction::Read,
        "model_lane.navigation.read").await.expect("authorize the trace reads");
    let store = owner.store();
    let trace = |span: &'static str| navigation.run_with_configured_registry(owner.capabilities.clone(),
        store.navigation_by_trace("trace-memory-lookup-visible", Some(span)));
    assert_eq!(trace("run-span-memory-lookup-visible").await.expect("the span of the run").lookup_ref,
        "run-span-memory-lookup-visible");
    assert_navigation_target_absent(trace("span-memory-lookup-unknown").await, "unknown span");
    drop(store); drop(navigation);

    record_memory_run(&owner, "second-visible", reference, hash).await;
    for (kind, value) in pack_lookups {
        assert!(matches!(memory_lookup(&owner, kind, value).await,
            Err(lane::ModelLaneError::AmbiguousLookup(_))), "two runs with a readable pack: {kind}");
    }

    // Without memory.read not even the ambiguity is visible, while the run itself stays readable.
    let memory_read = || AuthorizationRequest {
        session_token: owner.identity.session_token.clone(),
        channel_binding_hash: Some(owner.identity.channel_binding_hash.clone()),
        capability_id: "memory.read".into(), resource_kind: ResourceKind::MemoryPack,
        external_resource_id: owner.identity.workspace_id.clone(), action: ResourceAction::Read,
    };
    let grant = storage.authorize_protected_resource(memory_read()).await.expect("the owner's memory.read grant");
    storage.revoke_grant(&grant.grant_id).await.expect("withdraw memory.read");
    assert!(storage.authorize_protected_resource(memory_read()).await.is_err(), "no other memory.read grant remains");
    for (kind, value) in pack_lookups {
        assert_navigation_target_absent(memory_lookup(&owner, kind, value).await, "withdrawn grant");
    }
    let run = memory_lookup(&owner, "run_id", "run-memory-lookup-visible").await.expect("the run stays readable");
    assert!(run.run.as_ref().expect("run").memory_pack.is_none());
    let regrant = |capability: &str| ResourceGrantSpec {
        principal_id: owner.identity.principal_id.clone(), resource_id: grant.resource_id.clone(),
        actions: vec![ResourceAction::Read], capability_ids: vec![capability.to_owned()],
        expires_at: None, delegation_chain: grant.delegation_chain.clone(),
    };
    storage.grant_resource(&owner.identity.account_id, &owner.identity.access_space_id, regrant("memory.propose"))
        .await.expect("a pack grant without memory.read");
    for (kind, value) in pack_lookups {
        assert_navigation_target_absent(memory_lookup(&owner, kind, value).await, "grant without memory.read");
    }
    let memory_grant = storage.grant_resource(&owner.identity.account_id, &owner.identity.access_space_id, regrant("memory.read"))
        .await.expect("memory.read again");
    for (kind, value) in pack_lookups {
        assert!(matches!(memory_lookup(&owner, kind, value).await,
            Err(lane::ModelLaneError::AmbiguousLookup(_))), "the withdrawn grant alone hid the runs: {kind}");
    }

    // The holder reads the pack although the external id of the pack resource stays hidden from it.
    let files = storage.authorize_protected_resource(AuthorizationRequest {
        capability_id: "fs.read".into(), resource_kind: ResourceKind::Workspace, ..memory_read()
    }).await.expect("the owner's workspace grant");
    let external_id = || async {
        storage.test_record_user_resource_external_id(&owner.identity.session_token, &owner.identity.channel_binding_hash,
            &owner.identity.session_id, &files.grant_id, &owner.identity.workspace_id, &files.resource_id, &grant.resource_id)
            .await.expect("read the pack resource as the owner")
    };
    let pack_shown = || async {
        memory_lookup(&owner, "run_id", "run-memory-lookup-visible").await.expect("the run stays readable")
            .run.expect("run").memory_pack.is_some()
    };
    let workspace_id = json!(owner.identity.workspace_id);
    assert!(!external_id().await.contains(&workspace_id), "memory.read alone does not show the external id");
    assert!(pack_shown().await, "a live memory.read grant");

    // Each case takes away one condition of the same live grant and puts it back.
    storage.test_set_grant_expiry(&memory_grant.grant_id, Some(chrono::Utc::now() - chrono::Duration::minutes(1)))
        .await.expect("expire the grant");
    assert!(!pack_shown().await, "an expired grant");
    storage.test_set_grant_expiry(&memory_grant.grant_id, None).await.expect("restore the expiry");
    assert!(pack_shown().await, "the restored expiry");

    let inspector = storage.test_inspector();
    let resources = inspector.table_selector("protected_resources").await.expect("select the resources");
    for (version, shown) in [(2, false), (1, true)] {
        storage.test_mutator().update_row(&resources, grant.resource_id.as_str(), &[TestFieldMutation::new(
            resources.field("policy_version").expect("cataloged field"), TestMutationValue::i64(version))])
            .await.expect("store the policy version of the pack resource");
        assert_eq!(pack_shown().await, shown, "the grant has policy version 1, the resource {version}");
    }

    // The grant itself stays untouched here. The principal case is decided by the store alone.
    for (table, id) in [("principals", &owner.identity.principal_id), ("authenticated_sessions", &owner.identity.session_id)] {
        let selected = inspector.table_selector(table).await.expect("select the holder");
        for shown in [false, true] {
            let delegated = AUTHENTICATED_FIXTURE_OWNER_CAPABILITIES.into_iter().chain(capabilities)
                .filter(|capability| shown || *capability != "memory.read").map(TestMutationValue::string);
            storage.test_mutator().update_row(&selected, id.as_str(), &[TestFieldMutation::new(
                selected.field("delegated_capabilities").expect("cataloged field"), TestMutationValue::array(delegated))])
                .await.expect("store the capabilities of the holder");
            assert_eq!(pack_shown().await, shown, "memory.read delegated to {table}: {shown}");
        }
    }
    drop(inspector);

    storage.revoke_grant(&memory_grant.grant_id).await.expect("withdraw memory.read again");
    assert!(!pack_shown().await, "the withdrawn grant");
    storage.grant_resource(&owner.identity.account_id, &owner.identity.access_space_id,
        ResourceGrantSpec { resource_id: files.resource_id.clone(), ..regrant("memory.read") })
        .await.expect("memory.read on the workspace");
    storage.authorize_protected_resource(AuthorizationRequest { resource_kind: ResourceKind::Workspace, ..memory_read() })
        .await.expect("the grant on the workspace is accepted");
    assert!(!pack_shown().await, "memory.read on another resource kind");
    storage.grant_resource(&owner.identity.account_id, &owner.identity.access_space_id, regrant("fs.read"))
        .await.expect("fs.read on the pack");
    assert!(external_id().await.contains(&workspace_id), "fs.read on the pack shows its external id");
    assert!(!pack_shown().await, "fs.read on the pack");

    drop(owner); drop(foreign); drop(storage);
    isolated.cleanup().await.expect("cleanup memory pack scope");
}

/// The reader checks the caller's grants itself: with the select permission of the stored pack open, a pack is
/// still hidden without a `memory.read` grant that the caller may see. In the last step both field permissions
/// are open and only the withdrawn grant is missing, so this test fails if the reader does not check it.
#[tokio::test]
async fn the_reader_hides_a_pack_without_a_grant_even_when_the_stored_pack_is_open() {
    use handshake_core::storage::surreal::{TestFieldMutation, TestMutationValue};
    use handshake_core::test_harness::crdt_workspace::AUTHENTICATED_FIXTURE_OWNER_CAPABILITIES;
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate memory barrier scope");
    let storage = isolated.storage().clone();
    let capabilities = ["model_lane.navigation.read", "memory.commit"];
    let owner = AuthenticatedModelLaneFixture::create(&storage, "memory-barrier", &capabilities).await.expect("owner fixture");
    owner.grant_workspace(ResourceAction::Read, "model_lane.navigation.read").await.expect("navigation grant");
    let recorded = owner.record_memory_pack("barrier", 1).await.expect("stored MemoryPack");
    record_memory_run(&owner, "barrier", &recorded.pack.pack_id, &recorded.pack.memory_pack_hash).await;
    let pack_shown = || async {
        memory_lookup(&owner, "run_id", "run-memory-lookup-barrier").await.expect("the run stays readable")
            .run.expect("run").memory_pack.is_some()
    };
    assert!(pack_shown().await, "a live memory.read grant");
    let grant = storage.authorize_protected_resource(AuthorizationRequest {
        session_token: owner.identity.session_token.clone(),
        channel_binding_hash: Some(owner.identity.channel_binding_hash.clone()),
        capability_id: "memory.read".into(), resource_kind: ResourceKind::MemoryPack,
        external_resource_id: owner.identity.workspace_id.clone(), action: ResourceAction::Read,
    }).await.expect("the owner's memory.read grant");

    storage.test_open_memory_pack_select().await.expect("open the stored pack");
    let inspector = storage.test_inspector();
    let sessions = inspector.table_selector("authenticated_sessions").await.expect("select the session");
    let delegated = AUTHENTICATED_FIXTURE_OWNER_CAPABILITIES.into_iter().chain(capabilities)
        .filter(|capability| *capability != "memory.read").map(TestMutationValue::string);
    storage.test_mutator().update_row(&sessions, owner.identity.session_id.as_str(), &[TestFieldMutation::new(
        sessions.field("delegated_capabilities").expect("cataloged field"), TestMutationValue::array(delegated))])
        .await.expect("take memory.read from the session");
    drop(inspector);
    assert!(!pack_shown().await, "the open pack alone: the session may not see the grant");

    // Control: with the grant visible too, nothing in the store hides this pack any more.
    storage.test_open_grant_version_select().await.expect("open the grant version");
    assert!(pack_shown().await, "both field permissions are open");
    storage.revoke_grant(&grant.grant_id).await.expect("withdraw memory.read");
    assert!(!pack_shown().await, "both field permissions are open, but the grant is withdrawn");

    drop(owner); drop(storage);
    isolated.cleanup().await.expect("cleanup memory barrier scope");
}

/// A Loom lookup finds the run whose stored handoff names a block that the caller may read. Everything else,
/// two runs that name an unreadable block included, is the answer for an unknown block. The handoffs come from the
/// real writer, which does not check the named block; no product code calls that writer yet.
#[tokio::test]
async fn loom_lookups_find_only_runs_whose_handoff_names_a_block_the_caller_may_read() {
    use handshake_core::storage::{surreal::SurrealDatabase, Database, WriteContext};
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate Loom lookup scope");
    let storage = isolated.storage().clone();
    let label = "loom-lookup";
    let fixture = NavigationFixture::create(&storage, label, None).await;
    let foreign = AuthenticatedModelLaneFixture::create(&storage, "loom-lookup-foreign", &["model_lane.navigation.read"])
        .await.expect("second account fixture");
    foreign.grant_workspace(ResourceAction::Read, "model_lane.navigation.read").await.expect("navigation grant");
    let workspace_id = fixture.scope.workspace.as_ref().expect("workspace").as_str().to_owned();
    let find = |kind: &'static str, value: String| {
        let (nav, store) = (&fixture.nav, &fixture.store);
        async move { nav.run(store.navigation_by_lookup(lookup(kind, &value))).await }
    };
    // Every way to ask for one block.
    let forms = |block: &str| [("loom_block_id", block.to_owned()), ("loom_ref", block.to_owned()),
        ("loom_ref", format!("loom://{block}"))];

    let mut notes = Vec::new();
    for title in ["read", "withdrawn", "deleted", "other workspace", "payload only", "never named"] {
        notes.push(fixture.create.create_loom_note(&format!("Loom lookup {title}")).await.expect("a note of the caller"));
    }
    let [note, withdrawn, deleted, elsewhere, payload_only, unnamed] = <[String; 6]>::try_from(notes).expect("six notes");
    let foreign_note = foreign.workspace_create().await.expect("the second account's Workspace Create")
        .create_loom_note("Loom lookup foreign").await.expect("a note of the second account");
    // The block of a rich document has the id of the document.
    let (base, server) = document_server(navigation_app_state(&storage)).await;
    let created = signed_document_request(&fixture.account, reqwest::Client::new().post(format!("{base}/knowledge/documents")), label)
        .json(&json!({"workspace_id": workspace_id, "title": "Loom lookup deleted document",
            "content_json": {"type": "doc", "content": []}})).send().await.expect("create a second document");
    assert_eq!(created.status(), reqwest::StatusCode::OK);
    let created: serde_json::Value = created.json().await.expect("document response");
    let document = created["document"]["rich_document_id"].as_str().expect("document id").to_owned();

    let posture = fixture.posture(label, None).await;
    let message = fixture.create.run(fixture.store.record_message(posture.message.clone())).await.expect("record message");
    fixture.context(label, &posture, &message).await;
    let plain = NavigationFixture::handoff(label, &posture, &message);
    for (name, workspace, block) in [
        ("note", &workspace_id, note.as_str()), ("own-document", &workspace_id, fixture.document_id.as_str()),
        ("withdrawn", &workspace_id, withdrawn.as_str()), ("deleted", &workspace_id, deleted.as_str()),
        ("document", &workspace_id, document.as_str()), ("foreign", &workspace_id, foreign_note.as_str()),
        ("unknown", &workspace_id, "loom-lookup-no-such-block"),
        ("elsewhere", &foreign.identity.workspace_id, elsewhere.as_str()),
    ] {
        fixture.record_loom_handoff(&plain, name, workspace, block).await;
    }
    let mut payload = named_handoff(&plain, "payload");
    payload.diagnostic_payload = json!({"loom_block_id": payload_only, "loom_ref": format!("loom://{payload_only}")});
    fixture.create.run(fixture.store.record_context_bundle_handoff(payload)).await.expect("a handoff with ids in its payload");

    for (name, block) in [("note", &note), ("own-document", &fixture.document_id), ("withdrawn", &withdrawn),
        ("deleted", &deleted), ("document", &document)] {
        for (kind, value) in forms(block) {
            let found = find(kind, value.clone()).await.unwrap_or_else(|error| panic!("{name} by {kind}: {error}"));
            assert_eq!((found.lookup_kind.as_str(), found.lookup_ref.as_str()), (kind, value.as_str()));
            assert_eq!(found.run.as_ref().expect("run").run_id, posture.run_id);
            assert_eq!(found.context_handoffs.iter().map(|row| row.aggregate_id.clone()).collect::<Vec<_>>(),
                [named_handoff(&plain, name).handoff_id], "only the handoff that names the block: {name}");
            assert_eq!((found.artifacts.len(), found.messages.len()), (1, 1));
        }
    }

    // Each of these blocks was found above. Now the grant, the block or the document goes.
    let block_read = || navigation_request(&fixture.account, ResourceKind::LoomBlock, &withdrawn, ResourceAction::Read, "fs.read");
    let grant = storage.authorize_protected_resource(block_read()).await.expect("the creator's grant on the note");
    storage.revoke_grant(&grant.grant_id).await.expect("withdraw the grant on the note");
    assert!(storage.authorize_protected_resource(block_read()).await.is_err(), "no other grant on the note remains");
    // The store owner deletes the block; the handoff that names it stays.
    SurrealDatabase::new(storage.clone()).delete_loom_block(&WriteContext::human(None), &workspace_id, &deleted)
        .await.expect("delete the note");
    let removed = signed_document_request(&fixture.account,
        reqwest::Client::new().delete(format!("{base}/knowledge/documents/{document}")), label).send().await.expect("delete the document");
    assert_eq!(removed.status(), reqwest::StatusCode::OK, "the product deletes the document");
    server.abort(); let _ = server.await;

    for (case, block) in [
        ("foreign block", foreign_note.as_str()), ("unknown block", "loom-lookup-no-such-block"),
        ("withdrawn grant", withdrawn.as_str()), ("deleted block", deleted.as_str()), ("deleted document", document.as_str()),
        ("entry of another workspace", elsewhere.as_str()), ("id only in the payload", payload_only.as_str()),
        ("block that no handoff names", unnamed.as_str()),
    ] {
        for (kind, value) in forms(block) {
            assert_navigation_target_absent(find(kind, value).await, case);
        }
    }
    // One prefix is taken off a `loom_ref`, none off a `loom_block_id`.
    for (kind, value) in [("loom_ref", format!("loom://loom://{note}")), ("loom_block_id", format!("loom://{note}")),
        ("loom_ref", "loom://".to_owned())] {
        assert_navigation_target_absent(find(kind, value).await, "another written form");
    }
    // The block and the handoff belong to the caller alone.
    for (kind, value) in forms(&note) {
        assert_navigation_target_absent(memory_lookup(&foreign, kind, &value).await, "handoff of another account");
    }

    // A second run of the caller names a readable and an unreadable block of the first.
    let second_label = "loom-lookup-second";
    let second = fixture.posture(second_label, None).await;
    let message = fixture.create.run(fixture.store.record_message(second.message.clone())).await.expect("record the second message");
    fixture.context(second_label, &second, &message).await;
    let plain = NavigationFixture::handoff(second_label, &second, &message);
    fixture.record_loom_handoff(&plain, "note", &workspace_id, &note).await;
    fixture.record_loom_handoff(&plain, "foreign", &workspace_id, &foreign_note).await;
    for (kind, value) in forms(&note) {
        assert!(matches!(find(kind, value).await, Err(lane::ModelLaneError::AmbiguousLookup(_))), "two runs name the note: {kind}");
    }
    for (kind, value) in forms(&foreign_note) {
        assert_navigation_target_absent(find(kind, value).await, "two runs name a block of another account");
    }
    // A lookup takes one selector, so the run id itself tells the two runs apart.
    for run_id in [&posture.run_id, &second.run_id] {
        let run = find("run_id", run_id.clone()).await.expect("one of the two runs");
        assert_eq!(&run.run.as_ref().expect("run").run_id, run_id);
        assert!(run.context_handoffs.iter().any(|row| row.aggregate_id.ends_with("-note")), "the handoff that names the note");
    }

    drop(fixture); drop(foreign); drop(storage);
    isolated.cleanup().await.expect("cleanup Loom lookup scope");
}

/// The pack of a run is shown while every source document is readable and the stored run is intact. A run row
/// that lacks its record is an error, not the answer for a hidden run. A record that names another run is not shown.
#[tokio::test]
async fn memory_pack_of_a_run_needs_an_intact_run_row_and_every_source_document() {
    use handshake_core::storage::surreal::TestModelLaneField;
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate memory run scope");
    let storage = isolated.storage().clone();
    let owner = AuthenticatedModelLaneFixture::create(&storage, "memory-run", &["model_lane.navigation.read", "memory.commit"])
        .await.expect("owner fixture");
    owner.grant_workspace(ResourceAction::Read, "model_lane.navigation.read").await.expect("navigation grant");
    let recorded = owner.record_memory_pack("run-row", 2).await.expect("stored MemoryPack with two sources");
    let (reference, hash) = (recorded.pack.pack_id.as_str(), recorded.pack.memory_pack_hash.as_str());
    let run_id = "run-memory-lookup-intact";
    record_memory_run(&owner, "intact", reference, hash).await;

    // Only this pack tests the read of the run row for the pack. In the two steps with a damaged record below,
    // the checks on the stored run row itself refuse first, so they say nothing about how narrow that read is.
    let intact = memory_lookup(&owner, "run_id", run_id).await.expect("the intact run");
    let pack = intact.run.as_ref().expect("run").memory_pack.as_ref().expect("both sources are readable");
    assert_eq!((pack.reference.as_str(), pack.hash.as_str()), (reference, hash));

    let stored = storage.test_swap_model_lane_field(TestModelLaneField::RecordJson, "run", run_id, "")
        .await.expect("remove the record of the run row");
    match memory_lookup(&owner, "run_id", run_id).await {
        Err(lane::ModelLaneError::NotFound(_)) => panic!("a run row without its record is taken for a hidden run"),
        Err(_) => {}
        Ok(_) => panic!("a run row without its record resolved a run"),
    }
    let mut other: serde_json::Value = serde_json::from_str(&stored).expect("the stored record");
    assert_eq!(other["run_id"], json!(run_id));
    other["run_id"] = json!("run-memory-lookup-other");
    storage.test_swap_model_lane_field(TestModelLaneField::RecordJson, "run", run_id, &other.to_string())
        .await.expect("store a record that names another run");
    assert_navigation_target_absent(memory_lookup(&owner, "run_id", run_id).await, "a record that names another run");
    storage.test_swap_model_lane_field(TestModelLaneField::RecordJson, "run", run_id, &stored)
        .await.expect("restore the record");
    assert_eq!(memory_lookup(&owner, "run_id", run_id).await.expect("the restored run"), intact);

    storage.revoke_grant(&recorded.source_grant_ids[1]).await.expect("withdraw one source document");
    let partial = memory_lookup(&owner, "run_id", run_id).await.expect("the run stays readable");
    assert!(partial.run.as_ref().expect("run").memory_pack.is_none(), "one source document is not readable");

    drop(owner); drop(storage);
    isolated.cleanup().await.expect("cleanup memory run scope");
}

fn lookup(kind: &str, value: &str) -> ModelLaneNavigationLookup {
    ModelLaneNavigationLookup {
        lookup_kind: Some(kind.to_owned()), lookup_ref: Some(value.to_owned()), ..Default::default()
    }
}

fn assert_navigation_target_absent(
    result: lane::ModelLaneResult<lane::ModelLaneNavigationProjection>, case: &str,
) {
    match result {
        Err(lane::ModelLaneError::NotFound(target)) => assert_eq!(target, "navigation target", "{case}"),
        Err(_) => panic!("{case}: another refusal than an unknown target"),
        Ok(_) => panic!("{case}: resolved a run"),
    }
}

/// One lookup under a newly authorized navigation read.
async fn memory_lookup(fixture: &AuthenticatedModelLaneFixture, kind: &str, value: &str)
    -> lane::ModelLaneResult<lane::ModelLaneNavigationProjection> {
    let store = fixture.store();
    fixture.operation(ResourceKind::Workspace, &fixture.identity.workspace_id, ResourceAction::Read,
        "model_lane.navigation.read").await.expect("authorize the navigation read")
        .run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_lookup(lookup(kind, value))).await
}

async fn record_memory_run(fixture: &AuthenticatedModelLaneFixture, name: &str, reference: &str, hash: &str) {
    let locus = lane::ModelLaneLocusBinding {
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(), micro_task_id: "MT-010".into(),
        task_board_id: Some("task-board://wp-1".into()),
        coordinator_session_id: format!("coordinator-memory-lookup-{name}"),
        session_id: format!("session-memory-lookup-{name}"),
        model_session_id: format!("model-session-memory-lookup-{name}"),
        owner_session: format!("owner-memory-lookup-{name}"),
        locus_binding_ref: format!("locus://memory-lookup/{name}"),
    };
    let run = lane::NewModelLaneRun {
        engine_profile: None,
        run_id: format!("run-memory-lookup-{name}"), trace_id: format!("trace-memory-lookup-{name}"),
        run_span_id: format!("run-span-memory-lookup-{name}"),
        coordinator_session_id: locus.coordinator_session_id.clone(), routing_policy: "local_first".into(),
        context_bundle_id: format!("context-bundle-memory-lookup-{name}"),
        lane_ids: vec![format!("lane-memory-lookup-{name}")],
        event_ledger_stream_id: format!("model-lane://memory-lookup/{name}"),
        artifact_namespace: format!("artifact://memory-lookup/{name}"),
        projection_plan_ref: None, consent_receipt_ref: None,
        work_packet_id: Some(locus.work_packet_id.clone()), micro_task_id: Some(locus.micro_task_id.clone()),
        task_board_id: locus.task_board_id.clone(), owner_session: locus.owner_session.clone(),
        idempotency_key: format!("run-memory-lookup-{name}"), replay_order_key: format!("0001-{name}"),
        replay_after_event_ledger_seq: None, recovery_state: ModelLaneRecoveryState::Restartable,
        failstate_code: None, reason_ref: None, recovery_hint_ref: None, locus_binding: Some(locus),
        memory_pack_ref: reference.to_owned(), memory_pack_hash: hash.to_owned(),
        determinism_mode: "strict".into(), budget_summary_ref: format!("budget://memory-lookup/{name}"),
        selected_model_id: None, candidate_model_ids: vec!["memory-lookup-model".into()],
        procedural_review_status: "approved".into(), truncation_warning_ref: None, rejection_reason_refs: Vec::new(),
    };
    let store = fixture.store();
    fixture.workspace_create().await.expect("authorize the run")
        .run_with_configured_registry(fixture.capabilities.clone(), store.record_run(run)).await.expect("record run");
}

fn checkpoint(
    posture: &SurrealAdmissibleCrdtPosture,
    message: &handshake_core::swarm_orchestration::model_lane::ModelLaneMessageRecord,
    last_event_ledger_seq: i64,
) -> NewModelLaneRecoveryCheckpoint {
    NewModelLaneRecoveryCheckpoint {
        checkpoint_id: format!("checkpoint-{}", posture.run_id),
        run_id: posture.run_id.clone(),
        lane_id: Some(posture.lane_id.clone()),
        session_id: posture.session_id.clone(),
        model_session_id: posture.model_session_id.clone(),
        lane_status: ModelLaneStatus::Ready,
        checkpoint_status: ModelLaneRecoveryStatus::Checkpointed,
        last_event_ledger_seq,
        last_message_id: Some(message.message_id.clone()),
        open_payload_refs: vec![message.payload_ref.clone()],
        lease_id: None,
        idempotency_scope: format!("navigation:{}:checkpoint", posture.run_id),
        recovery_state: ModelLaneRecoveryState::Restartable,
        recovery_event_ref: Some(format!("recovery-event://{}", posture.run_id)),
        event_ledger_stream_id: message.event_ledger_stream_id.clone(),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-010".into(),
        task_board_id: "task-board://wp-1".into(),
        owner_session: message.owner_session.clone(),
        idempotency_key: format!("idem-checkpoint-{}", posture.run_id),
        created_at_utc: "2026-09-02T00:20:00Z".into(),
        recovery_hint_ref: Some("usermanual://model-lane/navigation".into()),
        diagnostic_payload: json!({"authority": "kernel_event_ledger"}),
    }
}

fn diagnostic(posture: &SurrealAdmissibleCrdtPosture) -> NewModelLaneDiagnosticTierStatus {
    NewModelLaneDiagnosticTierStatus {
        diagnostic_status_id: format!("diag-{}-flight", posture.run_id),
        behavior_id: "HBR-INT-009".into(),
        run_id: posture.run_id.clone(),
        tier: ModelLaneDiagnosticTier::FlightRecorder,
        state: ModelLaneDiagnosticTierState::Wired,
        reason: "canonical receipt navigation is wired".into(),
        evidence_ref: format!("eventledger://{}/diagnostics", posture.run_id),
        follow_up_ref: Some("usermanual://model-lane/navigation".into()),
        event_ledger_stream_id: posture.message.event_ledger_stream_id.clone(),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-010".into(),
        task_board_id: "task-board://wp-1".into(),
        owner_session: posture.message.owner_session.clone(),
        idempotency_key: format!("diag-{}-flight", posture.run_id),
        diagnostic_payload: json!({"authority": "kernel_event_ledger"}),
    }
}

fn exact_scope(label: &str) -> ResourceScope {
    ResourceScope {
        owner_account_id: OwnerAccountId::from_uuid(label_uuid(&(format!("account-{label}")))),
        actor_principal_id: ActorPrincipalId::from_uuid(label_uuid(&(format!("actor-{label}")))),
        authenticated_session: Some(AuthenticatedSessionRef::from_uuid(label_uuid(&(format!("session-{label}"))))),
        access_space: Some(AccessSpaceRef::from_uuid(label_uuid(&(format!("access-{label}"))))),
        workspace: Some(WorkspaceScopeRef::new(format!("workspace-{label}")).expect("workspace")),
    }
}

fn one_field_mismatches(scope: &ResourceScope) -> Vec<ResourceScope> {
    let mut owner = scope.clone();
    owner.owner_account_id = OwnerAccountId::from_uuid(label_uuid(&("account-foreign")));
    let mut actor = scope.clone();
    actor.actor_principal_id = ActorPrincipalId::from_uuid(label_uuid(&("actor-foreign")));
    let mut session = scope.clone();
    session.authenticated_session =
        Some(AuthenticatedSessionRef::from_uuid(label_uuid(&("session-foreign"))));
    let mut access = scope.clone();
    access.access_space = Some(AccessSpaceRef::from_uuid(label_uuid(&("access-foreign"))));
    let mut workspace = scope.clone();
    workspace.workspace = Some(WorkspaceScopeRef::new("workspace-foreign").expect("workspace"));
    vec![owner, actor, session, access, workspace]
}

/// Deterministic identifier for a test label so the same label resolves to the
/// same exact scope across reopen phases of one proof.
fn label_uuid(label: &str) -> uuid::Uuid {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(label.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Uuid::from_bytes(bytes)
}

use handshake_core::storage::surreal::{bootstrap_production_schemas};
use handshake_core::storage::surreal::resource_authority::{AuthorizationRequest, ResourceKind, ResourceAction, ResourceGrantSpec};
use handshake_core::swarm_orchestration::resource_scope::{ResourceAccessLifecycleRegistry};
use handshake_core::test_harness::crdt_workspace::{AuthenticatedModelLaneFixture, AuthenticatedModelLaneTestOperation,
    build_surreal_admissible_crdt_posture_authenticated_with_context};
use handshake_core::swarm_orchestration::model_lane as lane;

fn navigation_app_state(storage: &SurrealStorage) -> handshake_core::AppState {
    let recorder = std::sync::Arc::new(handshake_core::flight_recorder::duckdb::DuckDbFlightRecorder::new_in_memory(7).expect("bounded navigation fixture recorder"));
    handshake_core::AppState {
        storage: std::sync::Arc::new(handshake_core::storage::surreal::SurrealDatabase::new(storage.clone())),
        surreal: storage.clone(), flight_recorder: recorder.clone(), diagnostics: recorder,
        llm_client: std::sync::Arc::new(handshake_core::llm::DisabledLlmClient::new("navigation-component".into(), "no model invocation asserted".into())),
        capability_registry: std::sync::Arc::new(handshake_core::capabilities::CapabilityRegistry::new()),
        session_registry: std::sync::Arc::new(handshake_core::workflows::SessionRegistry::new_from_env()),
    }
}

/// The document routes on a server of this test; the caller stops it.
async fn document_server(state: handshake_core::AppState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("owned document fixture listener");
    let address = listener.local_addr().expect("document fixture address");
    let app = handshake_core::api::knowledge_documents::routes(state);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("owned document fixture server"); });
    (format!("http://{address}"), server)
}

/// `request` to the document routes as the signed-in owner of `account`.
fn signed_document_request(account: &account_session_support::AccountFixture, request: reqwest::RequestBuilder, label: &str)
    -> reqwest::RequestBuilder {
    account.apply(request)
        .header("x-hsk-actor-id", &account.actor_id).header("x-hsk-actor-kind", "operator")
        .header("x-hsk-kernel-task-run-id", format!("navigation-fixture-{label}"))
        .header("x-hsk-session-run-id", &account.session_id)
}

/// `plain` as another handoff of the same message, told apart by `name`.
fn named_handoff(plain: &lane::NewModelLaneContextBundleHandoff, name: &str) -> lane::NewModelLaneContextBundleHandoff {
    let mut handoff = plain.clone();
    for field in [&mut handoff.handoff_id, &mut handoff.handoff_span_id, &mut handoff.idempotency_key, &mut handoff.replay_order_key] {
        field.push('-');
        field.push_str(name);
    }
    handoff
}

struct NavigationFixture {
    account: account_session_support::AccountFixture, scope: ResourceScope,
    lifecycle: ResourceAccessLifecycleRegistry, store: ModelLaneStore,
    create: AuthenticatedModelLaneTestOperation, read: AuthenticatedModelLaneTestOperation,
    nav: AuthenticatedModelLaneTestOperation, document_update: AuthenticatedModelLaneTestOperation,
    document_id: String, model_id: String, catalog: std::sync::Arc<handshake_core::model_runtime::ModelCatalog>,
}
impl NavigationFixture {
    async fn create(
        storage: &SurrealStorage,
        label: &str,
        observer: Option<&ledger_put_observer::Observer>,
    ) -> Self {
        bootstrap_production_schemas(storage).await.expect("bootstrap canonical navigation producers");
        let mut account = account_session_support::AccountFixture::install(storage).await;
        account.owner = account_session_support::OwnerSession::provision_with_capabilities(storage,
            account.binding_token(), &["model_lane.navigation.read"]).await;
        let state = navigation_app_state(storage);
        let workspace_id = account.create_workspace(&state).await;
        let (base, server) = document_server(state).await;
        let response = signed_document_request(&account, reqwest::Client::new().post(format!("{base}/knowledge/documents")), label)
            .json(&json!({"workspace_id": workspace_id, "title": format!("Navigation {label}"),
                "content_json": {"type": "doc", "content": []}})).send().await.expect("real authenticated document producer");
        let status = response.status(); let body: serde_json::Value = response.json().await.expect("canonical document response");
        server.abort(); let _ = server.await;
        if let Some(observer) = observer {
            assert_eq!(status, reqwest::StatusCode::OK, "document producer failed");
            observer.document_receipt(body["save_receipt_event_id"].as_str());
        } else {
            assert_eq!(status, reqwest::StatusCode::OK, "document producer: {body}");
        }
        assert_eq!(
            body.get("created").and_then(serde_json::Value::as_bool),
            Some(true),
            "document producer must create a fresh document"
        );
        let document_id = body["document"]["rich_document_id"].as_str().expect("actual document ID").to_owned();
        let scope = ResourceScope::new(OwnerAccountId::from_uuid(uuid::Uuid::parse_str(&account.account_id).expect("actual account")),
            ActorPrincipalId::from_uuid(uuid::Uuid::parse_str(&account.principal_id).expect("actual principal")))
            .with_session(AuthenticatedSessionRef::from_uuid(uuid::Uuid::parse_str(&account.session_id).expect("actual session")))
            .with_access_space(AccessSpaceRef::from_uuid(uuid::Uuid::parse_str(&account.access_space_id).expect("actual Space")))
            .with_workspace(WorkspaceScopeRef::new(workspace_id.clone()).expect("actual workspace"));
        let exact = handshake_core::swarm_orchestration::resource_scope::ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("actual exact tuple");
        let lifecycle = ResourceAccessLifecycleRegistry::default(); lifecycle.register_active(exact.clone()).expect("register actual fixture lifecycle");
        let request = navigation_request(&account, ResourceKind::Workspace, &workspace_id, ResourceAction::Read, "fs.read");
        let actual = storage.authorize_protected_resource(request).await.expect("resolve canonical owning workspace grant");
        storage.grant_resource(&account.account_id, &account.access_space_id, ResourceGrantSpec {
            principal_id: account.principal_id.clone(), resource_id: actual.resource_id,
            actions: vec![ResourceAction::Read], capability_ids: vec!["model_lane.navigation.read".into()],
            expires_at: None, delegation_chain: actual.delegation_chain,
        }).await.expect("canonical exact navigation grant producer");
        // Component catalog input only: no artifact loading, readiness, or model invocation proof.
        let model = handshake_core::model_runtime::ModelId::new_v7();
        let model_id = model.to_string();
        let mut registry = handshake_core::model_runtime::ModelRegistry::default();
        registry.register(handshake_core::model_runtime::ModelRegistration {
            model_id: model.clone(), artifact_path: "models/navigation-component-fixture.gguf".into(), sha256: [0x5a; 32],
            runtime_binding: handshake_core::model_runtime::RuntimeBinding::LlamaCpp,
            declared_capabilities: handshake_core::model_runtime::ModelCapabilities::default(),
            base_model_tag: handshake_core::model_runtime::BaseModelTag::new("navigation-component-fixture"),
            registered_at_utc: chrono::Utc::now(),
            registered_by: handshake_core::model_runtime::OperatorId::new("navigation-component-fixture"),
            provider: handshake_core::model_runtime::ProviderKind::Local,
        }).expect("register component catalog identity");
        registry.mark_loaded(model).expect("mark component catalog identity loaded");
        let catalog = handshake_core::model_runtime::ModelCatalog::from_registry(Arc::new(registry));

        let store = ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope.clone(), lifecycle.clone()).with_model_catalog(catalog.clone());
        let create = navigation_operation(storage, &account, &scope, ResourceKind::Workspace, &workspace_id, ResourceAction::Create, "fs.write").await;
        let read = navigation_operation(storage, &account, &scope, ResourceKind::Workspace, &workspace_id, ResourceAction::Read, "fs.read").await;
        let nav = navigation_operation(storage, &account, &scope, ResourceKind::Workspace, &workspace_id, ResourceAction::Read, "model_lane.navigation.read").await;
        let document_update = navigation_operation(storage, &account, &scope, ResourceKind::RichDocument, &document_id, ResourceAction::Update, "fs.write").await;
        bootstrap_production_schemas(storage).await.expect("administratively reconcile exact actual fixture metadata");
        handshake_core::storage::surreal::reconcile_model_lane_schema_registry_for_test(storage).await
            .expect("seed the schema registry for the fixture workspace (exact-current bootstrap does not)");
        Self { account, scope, lifecycle, store, create, read, nav, document_update, document_id, model_id, catalog }
    }
    async fn posture(
        &self,
        label: &str,
        observer: Option<&ledger_put_observer::Observer>,
    ) -> SurrealAdmissibleCrdtPosture {
        // Draft producer input: only its known canonical run/locus/session identity
        // participates in the production context-ID derivation before record_run.
        let draft = navigation_handoff_draft(label);
        let context_id = lane::model_lane_context_bundle_id_for_handoff(&draft).expect("production context identity before run creation");
        let result = build_surreal_admissible_crdt_posture_authenticated_with_context(&self.store,
            self.scope.workspace.as_ref().expect("workspace").as_str(), label, &self.model_id, &self.document_id,
            &self.create, &self.document_update, &context_id).await;
        if let Some(observer) = observer {
            observer.report(result.as_ref().err());
            assert!(result.is_ok(), "actual authenticated CRDT producer chain failed in G02 observation");
        }
        let mut posture = result.expect("actual authenticated CRDT producer chain");
        use sha2::{Digest, Sha256};
        let payload = json!({"schema_id": "hsk.model_lane_context_payload@1", "message_id": posture.message.message_id, "summary": posture.message.summary});
        posture.message.payload_sha256 = hex::encode(Sha256::digest(handshake_storage_support::canonical_json::canonical_json_bytes(&payload)));
        posture
    }
    async fn by_context(&self, artifact_ref: Option<&str>, context_bundle_id: Option<&str>) -> lane::ModelLaneResult<lane::ModelLaneNavigationProjection> {
        self.nav.run(self.store.navigation_by_artifact_or_context(artifact_ref, context_bundle_id, None)).await
    }
    /// Another handoff of the message of `plain` that names one Loom block.
    async fn record_loom_handoff(&self, plain: &lane::NewModelLaneContextBundleHandoff, name: &str, workspace_id: &str, block_id: &str) {
        let mut handoff = named_handoff(plain, name);
        handoff.loom_refs = vec![lane::ModelLaneLoomHandoffRef {
            workspace_id: workspace_id.to_owned(), block_id: block_id.to_owned(), source_block_id: None, target_block_id: None,
            artifact_ref: None, content_hash: "3".repeat(64), version: "1".into(),
            event_ledger_evidence_ref: format!("eventledger://loom-lookup/{name}"),
            flight_recorder_evidence_ref: format!("flight-recorder://loom-lookup/{name}"),
        }];
        self.create.run(self.store.record_context_bundle_handoff(handoff)).await
            .unwrap_or_else(|error| panic!("record the handoff {name}: {error}"));
    }
    async fn assert_context_hidden(&self, handoff: &lane::NewModelLaneContextBundleHandoff) {
        for (artifact_ref, context_bundle_id) in [(None, Some(handoff.context_bundle_id.as_str())), (Some(handoff.artifact_ref.as_str()), None)] {
            let result = self.by_context(artifact_ref, context_bundle_id).await;
            assert!(matches!(result, Err(lane::ModelLaneError::NotFound(_))), "a hidden context row must not be found");
        }
    }
    async fn context(&self, label: &str, posture: &SurrealAdmissibleCrdtPosture, source: &lane::ModelLaneMessageRecord) {
        let artifact = lane::NewModelLaneContextBundleArtifactBinding {
            artifact_binding_id: format!("navigation-artifact-{}", source.message_id), run_id: source.run_id.clone(), trace_id: source.trace_id.clone(),
            artifact_ref: source.payload_ref.clone(), artifact_sha256: source.payload_sha256.clone(), content_hash: source.payload_sha256.clone(),
            artifact_kind: "model_lane_message_payload".into(), artifact_manifest_ref: format!("artifact-manifest://{}", source.message_id),
            artifact_payload_ref: source.payload_ref.clone(), payload_json: json!({"schema_id":"hsk.model_lane_context_payload@1", "message_id":source.message_id,"summary":source.summary}),
            event_ledger_stream_id: source.event_ledger_stream_id.clone(), work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
            micro_task_id: "MT-018".into(), task_board_id: "task-board://wp-1".into(), owner_session: source.owner_session.clone(),
            idempotency_key: format!("navigation-artifact-{}", source.message_id), created_at_utc: "2026-09-02T00:03:00Z".into(), diagnostic_payload: json!({}),
        };
        self.create.run(self.store.record_context_bundle_artifact_binding(artifact)).await.expect("canonical artifact producer");
        self.create.run(self.store.record_context_bundle_handoff(Self::handoff(label, posture, source))).await.expect("actual authorized canonical handoff producer");
    }
    fn handoff(label: &str, posture: &SurrealAdmissibleCrdtPosture, source: &lane::ModelLaneMessageRecord) -> lane::NewModelLaneContextBundleHandoff {
        let binding = source.crdt_authority_binding.as_ref().expect("canonical CRDT message binding");
        let mut input = navigation_handoff_draft(label);
        input.context_bundle_id = lane::model_lane_context_bundle_id_for_handoff(&input).expect("independent actual context identity");
        input.source_message_id = source.message_id.clone(); input.source_lane_id = source.from_lane_id.clone();
        input.artifact_ref = source.payload_ref.clone(); input.artifact_sha256 = source.payload_sha256.clone(); input.content_hash = source.payload_sha256.clone();
        input.parent_span_id = Some(source.message_span_id.clone()); input.linked_span_contexts = vec![source.trace_id.clone()];
        input.crdt_payload = Some(lane::ModelLaneCrdtHandoffMetadata {
            schema_id: "hsk.model_lane_crdt_payload@1".into(), document_id: binding.document_id.clone(), workspace_id: binding.workspace_id.clone(),
            actor_id: binding.actor_id.clone(), actor_kind: binding.actor_kind.clone(), lane_id: binding.lane_id.clone(), crdt_site_id: binding.crdt_site_id.clone(),
            update_seq: binding.update_seq, update_bytes_ref: binding.update_bytes_ref.clone(), update_sha256: posture.update.update_sha256.clone(),
            state_vector: binding.state_vector.clone(), base_snapshot_ref: binding.base_snapshot_ref.clone(), materialized_projection_hash: binding.materialized_projection_hash.clone(),
            replay_metadata: json!({"format":"yjs_update_v1", "yjs_compatible":true,"replay_order_key":posture.update.replay_order_key,
                "dependency_update_ids":posture.update.dependency_update_ids,"schema_version":posture.update.replay_schema_version}),
            promotion_gate_ref: format!("promotion-gate://model-lane-message/{}",source.message_id), promotion_receipt_ref: None,
            validation_runner_ref: format!("eventledger://{}",posture.update.event_ledger_event_id), authority_effect: "advisory_only".into(),
        });
        input
    }
}

mod ledger_put_observer {
    use super::lane::ModelLaneError;
    use handshake_core::storage::surreal::SurrealStorageError;
    use sha2::{Digest, Sha256};
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::span::Attributes;
    use tracing::Subscriber;
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::Layer;

    type Fingerprint = [u8; 32];

    #[derive(Default)]
    struct Capture {
        puts: Vec<(Fingerprint, Fingerprint)>,
        receipt: Option<Fingerprint>,
        incomplete: bool,
    }

    #[derive(Default)]
    pub(super) struct Observer(Arc<Mutex<Capture>>);

    impl Observer {
        pub(super) fn start() -> Option<Self> {
            if !matches!(
                std::env::var("HSK_R172_G02_LEDGER_PUT_OBSERVE").as_deref(),
                Ok("1")
            ) {
                return None;
            }
            let observer = Self::default();
            let layer = PutLayer(Arc::clone(&observer.0)).with_filter(
                tracing_subscriber::filter::filter_fn(|meta| {
                    meta.is_span()
                        && meta.target() == "surrealdb::core::kvs::api"
                        && meta.name() == "put"
                }),
            );
            let subscriber = tracing_subscriber::registry().with(layer);
            if tracing::subscriber::set_global_default(subscriber).is_err() {
                observer.report(None);
                panic!("G02 ledger put observer could not subscribe");
            }
            Some(observer)
        }

        pub(super) fn document_receipt(&self, receipt: Option<&str>) {
            self.0.lock().expect("G02 capture lock").receipt =
                receipt.filter(|id| !id.is_empty()).map(fingerprint);
        }

        pub(super) fn report(&self, error: Option<&ModelLaneError>) {
            let event = error.and_then(pointer_event);
            let capture = self.0.lock().expect("G02 capture lock");
            let mut controls = capture
                .puts
                .iter()
                .filter(|(_, id)| Some(*id) == capture.receipt);
            let scope = controls
                .next()
                .filter(|_| controls.next().is_none())
                .map(|(scope, _)| *scope);
            let control_ok = !capture.incomplete && scope.is_some();
            let attempt_seen = control_ok
                && scope
                    .zip(event)
                    .is_some_and(|entry| capture.puts.contains(&entry));
            eprintln!(
                "r172_g02_ledger_put_observation observer_control_ok={control_ok} exact_failing_ledger_put_attempt_seen={attempt_seen} expected_pointer_error={}",
                event.is_some()
            );
        }
    }

    struct PutLayer(Arc<Mutex<Capture>>);

    impl<S: Subscriber> Layer<S> for PutLayer {
        fn on_new_span(&self, attrs: &Attributes<'_>, _: &tracing::Id, _: Context<'_, S>) {
            // RocksDB creates this span before polling the write future.
            attrs.record(&mut PutKey(&self.0));
        }
    }

    struct PutKey<'a>(&'a Mutex<Capture>);

    impl Visit for PutKey<'_> {
        fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}

        fn record_str(&mut self, field: &Field, key: &str) {
            if field.name() != "key" || !key.contains(r"*kernel_event_ledger\x00*\x03") {
                return;
            }
            let mut capture = self.0.lock().expect("G02 capture lock");
            match record_key(key) {
                Some(entry) if capture.puts.contains(&entry) => {}
                Some(entry) if capture.puts.len() < 128 => capture.puts.push(entry),
                _ => capture.incomplete = true,
            }
        }
    }

    fn record_key(key: &str) -> Option<(Fingerprint, Fingerprint)> {
        if key.len() > 512 {
            return None;
        }
        let mut escaped = key.bytes();
        let mut bytes = Vec::with_capacity(key.len());
        while let Some(byte) = escaped.next() {
            let byte = if byte == b'\\' {
                match escaped.next()? {
                    b'x' => {
                        let mut decoded = [0];
                        hex::decode_to_slice([escaped.next()?, escaped.next()?], &mut decoded)
                            .ok()?;
                        decoded[0]
                    }
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    escaped @ (b'\\' | b'\'' | b'"') => escaped,
                    _ => return None,
                }
            } else {
                byte
            };
            bytes.push(byte);
        }
        let scope = bytes.get(..11)?;
        if !scope.starts_with(b"/*") || scope[6] != b'*' {
            return None;
        }
        let id = bytes[11..]
            .strip_prefix(b"*kernel_event_ledger\0*\x03")?
            .strip_suffix(b"\0")?;
        if id.is_empty() || id.contains(&0) {
            return None;
        }
        Some((Sha256::digest(scope).into(), Sha256::digest(id).into()))
    }

    fn pointer_event(error: &ModelLaneError) -> Option<Fingerprint> {
        let ModelLaneError::Surreal(SurrealStorageError::Database(error)) = error else {
            return None;
        };
        if !error.is_internal() {
            return None;
        }
        let (event, authority) = error
            .message()
            .strip_prefix("Found kernel_event_ledger:`")?
            .split_once(
                "` for field `event_ledger_event_id`, with record `model_lane_authority:",
            )?;
        let authority =
            authority.strip_suffix("`, but field must conform to: record::exists($value)")?;
        let authority = authority
            .strip_prefix('`')
            .and_then(|id| id.strip_suffix('`'))
            .unwrap_or(authority);
        if authority.len() != 64 || !authority.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        uuid::Uuid::parse_str(event.strip_prefix("evt-model-lane-")?).ok()?;
        Some(fingerprint(event))
    }

    fn fingerprint(id: &str) -> Fingerprint {
        Sha256::digest(id.as_bytes()).into()
    }
}

fn navigation_request(account: &account_session_support::AccountFixture, kind: ResourceKind, id: &str, action: ResourceAction, capability: &str) -> AuthorizationRequest {
    use sha2::{Digest, Sha256};
    AuthorizationRequest { session_token: account.session_token.clone(), channel_binding_hash: Some(hex::encode(Sha256::digest(account.channel_binding_token.as_bytes()))),
        capability_id: capability.into(), resource_kind: kind, external_resource_id: id.into(), action }
}
async fn navigation_operation(storage: &SurrealStorage, account: &account_session_support::AccountFixture, scope: &ResourceScope,
    kind: ResourceKind, id: &str, action: ResourceAction, capability: &str) -> AuthenticatedModelLaneTestOperation {
    AuthenticatedModelLaneTestOperation::authorize(storage.clone(), navigation_request(account, kind, id, action, capability),
        handshake_core::swarm_orchestration::resource_scope::ExactResourceScopeAttribution::try_from_resource_scope(scope).expect("same real tuple"))
        .await.expect("actual canonical fixture operation")
}
fn navigation_handoff_draft(label: &str) -> lane::NewModelLaneContextBundleHandoff {
    lane::NewModelLaneContextBundleHandoff {
        handoff_id: format!("navigation-handoff-{label}"), context_bundle_id: String::new(), run_id: format!("run-mt018-{label}"), trace_id: format!("trace-mt018-{label}"),
        handoff_span_id: format!("navigation-handoff-span-{label}"), parent_span_id: None, linked_span_contexts: Vec::new(),
        downstream_lane_id: format!("lane-mt018-{label}"), source_lane_id: String::new(), source_message_id: String::new(),
        artifact_ref: String::new(), artifact_sha256: String::new(), content_hash: String::new(), source_kind: lane::ModelLaneHandoffSourceKind::Proposal,
        authority_state: lane::ModelLaneAuthority::PromotionCandidate, selection_state: lane::ModelLaneHandoffSelectionState::Selected,
        // A Selected handoff names its decision and reviewer (validate_context_bundle_handoff);
        // neither participates in the context-bundle identity derivation.
        reason_code: "navigation_source_selected".into(), decision_ref: Some(format!("decision://mt018/navigation/{label}")),
        reviewer_ref: Some(format!("reviewer://mt018/navigation/{label}")), replay_hint: "read canonical authorized source".into(),
        crdt_payload: None, loom_refs: Vec::new(), memory_pack_refs: Vec::new(), event_ledger_stream_id: format!("model-lane://mt018/{label}"),
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(), micro_task_id: "MT-018".into(), task_board_id: "task-board://wp-1".into(),
        owner_session: format!("owner-mt018-{label}"), idempotency_key: format!("navigation-handoff-{label}"), replay_order_key: format!("0040-{label}"),
        created_at_utc: "2026-09-02T00:04:00Z".into(), diagnostic_payload: json!({}),
    }
}
