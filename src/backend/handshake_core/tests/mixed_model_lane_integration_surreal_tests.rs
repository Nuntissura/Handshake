//! MT-018 mixed ModelLane/CRDT scope, restart, and atomic-denial proof.

mod cloud_model_lane_surreal_support;
#[allow(dead_code)]
mod large_stack_support;
mod surreal_test_store_support;

use cloud_model_lane_surreal_support as cloud_support;
use handshake_core::storage::surreal::resource_authority::{
    AuthorizationRequest, ResourceAction, ResourceKind,
};
use handshake_core::swarm_orchestration::model_lane::{
    LaunchAuthority, ModelLaneKind, ModelLaneLocusBinding, ModelLaneProviderKind,
    ModelLaneRecoveryState, NewModelLane, NewModelLaneRun, RuntimeBinding,
};
use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;

use handshake_core::kernel::crdt::{
    actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1},
    state_vector::KnowledgeStateVectorV1,
};
use handshake_core::storage::surreal::{
    bootstrap_production_schemas, RowFilter, SurrealStorage, SurrealStorageError,
};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneCrdtProposalDecision, ModelLaneCrdtUpdateAppendOutcome, ModelLaneError, ModelLaneStore,
    NewModelLaneCrdtProposal, NewModelLaneCrdtUpdate,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceAccessContext, ResourceAccessLifecycleRegistry, ResourceScope,
    ScopeDenied, WorkspaceScopeRef,
};
use handshake_core::test_harness::crdt_workspace::{
    build_surreal_admissible_crdt_posture_authenticated, SurrealAdmissibleCrdtPosture,
};
use serde_json::json;
use surreal_test_store_support::IsolatedSurrealTestStore;

/// MT-018 authenticated harness (MT-172 batch-12 item 2). Current contract:
/// `ModelLaneStore::record_run` / `record_message` require the original authenticated Workspace
/// Create operation and `append_crdt_update` the authenticated Document Update operation
/// (swarm_orchestration/model_lane.rs record_run, record_message, append_crdt_update: "ModelLane
/// source creation requires its original authenticated Create operation"); a store built with the
/// legacy `new_scoped` constructor stays fail-closed on lifecycle. Setup follows the CG-32 pattern
/// of 6c5c4c96 and 924c1f2d (and model_lane_context_bundle_surreal_tests.rs Harness): a real Owner
/// session on the live binding, a workspace from the canonical `POST /workspaces` producer, a
/// document from the canonical `POST /knowledge/documents` producer, the store bound to an active
/// lifecycle registry, and genuinely authorized Workspace Create (fs.write) and RichDocument Update
/// (fs.write) operations.
struct Harness {
    isolated: IsolatedSurrealTestStore,
    storage: SurrealStorage,
    scope: ResourceScope,
    store: ModelLaneStore,
    lifecycle: ResourceAccessLifecycleRegistry,
    workspace_create: AuthenticatedModelLaneTestOperation,
    document_update: AuthenticatedModelLaneTestOperation,
    document_id: String,
    /// Last: dropping it restores the binding env and releases the binding lock.
    account: cloud_support::account_session_support::AccountFixture,
}

impl Harness {
    async fn create(label: &str) -> Self {
        let isolated = IsolatedSurrealTestStore::create()
            .await.expect("allocate MT-018 mixed embedded store");
        let storage = isolated.storage().clone();
        bootstrap_production_schemas(&storage)
            .await
            .expect("bootstrap canonical production schemas");
        let account = cloud_support::account_session_support::AccountFixture::install(&storage).await;
        let recorder = std::sync::Arc::new(
            handshake_core::flight_recorder::surreal::SurrealFlightRecorder::new(storage.clone(), 7)
                .expect("create bounded MT-018 fixture recorder"),
        );
        let state = handshake_core::AppState {
            storage: std::sync::Arc::new(handshake_core::storage::surreal::SurrealDatabase::new(
                storage.clone(),
            )),
            surreal: storage.clone(),
            flight_recorder: recorder.clone(),
            diagnostics: recorder,
            llm_client: std::sync::Arc::new(handshake_core::llm::InMemoryLlmClient::new(
                "mt018-mixed".into(),
            )),
            capability_registry: std::sync::Arc::new(
                handshake_core::capabilities::CapabilityRegistry::new(),
            ),
            session_registry: std::sync::Arc::new(
                handshake_core::workflows::SessionRegistry::new_from_env(),
            ),
        };
        let workspace_id = account.create_workspace(&state).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind MT-018 document producer");
        let address = listener.local_addr().expect("MT-018 document producer address");
        let app = handshake_core::api::knowledge_documents::routes(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("MT-018 document producer server");
        });
        let response = account
            .apply(reqwest::Client::new().post(format!("http://{address}/knowledge/documents")))
            .header("x-hsk-actor-id", &account.actor_id)
            .header("x-hsk-actor-kind", "operator")
            .header("x-hsk-kernel-task-run-id", format!("mt018-fixture-{label}"))
            .header("x-hsk-session-run-id", &account.session_id)
            .json(&json!({"workspace_id": workspace_id, "title": format!("MT-018 {label}"),
                "content_json": {"type": "doc", "content": []}}))
            .send()
            .await
            .expect("authenticated document create");
        let status = response.status();
        let body: serde_json::Value = response.json().await.expect("canonical document response");
        server.abort();
        let _ = server.await;
        drop(state);
        // Current producer contract (api/knowledge_documents.rs create_document): 200 OK with
        // `created: true` (handshake_document::operations::create_document body).
        assert_eq!(status, reqwest::StatusCode::OK, "actual document producer failed: {body}");
        assert_eq!(body["created"], true, "document producer created the document: {body}");
        let document_id = body["document"]["rich_document_id"]
            .as_str()
            .expect("canonical document ID")
            .to_owned();
        let scope = ResourceScope::new(
            OwnerAccountId::from_uuid(
                uuid::Uuid::parse_str(&account.account_id).expect("actual account UUID"),
            ),
            ActorPrincipalId::from_uuid(
                uuid::Uuid::parse_str(&account.principal_id).expect("actual principal UUID"),
            ),
        )
        .with_session(AuthenticatedSessionRef::from_uuid(
            uuid::Uuid::parse_str(&account.session_id).expect("actual session UUID"),
        ))
        .with_access_space(AccessSpaceRef::from_uuid(
            uuid::Uuid::parse_str(&account.access_space_id).expect("actual Space UUID"),
        ))
        .with_workspace(WorkspaceScopeRef::new(workspace_id).expect("canonical workspace"));
        let lifecycle = ResourceAccessLifecycleRegistry::default();
        lifecycle
            .register_active(
                ExactResourceScopeAttribution::try_from_resource_scope(&scope)
                    .expect("actual complete attribution"),
            )
            .expect("register actual authenticated lifecycle");
        let (store, workspace_create, document_update) =
            authenticated_store(&storage, &account, &scope, &lifecycle, &document_id).await;
        Self {
            isolated,
            storage,
            scope,
            store,
            lifecycle,
            workspace_create,
            document_update,
            document_id,
            account,
        }
    }

    async fn posture(&self, label: &str) -> SurrealAdmissibleCrdtPosture {
        build_surreal_admissible_crdt_posture_authenticated(
            &self.store,
            self.scope
                .workspace
                .as_ref()
                .expect("exact workspace")
                .as_str(),
            label,
            "model://local/mt018",
            &self.document_id,
            &self.workspace_create,
            &self.document_update,
        )
        .await
        .expect("build production ModelLane/CRDT posture")
    }

    /// Close and reopen the same captured store configuration, then re-read the persisted
    /// grants for the same authenticated tuple on the reopened storage.
    async fn reopen(self) -> Self {
        let Self {
            mut isolated,
            storage,
            scope,
            store,
            lifecycle,
            workspace_create,
            document_update,
            document_id,
            account,
        } = self;
        drop(store);
        drop(workspace_create);
        drop(document_update);
        drop(storage);
        isolated
            .reopen()
            .await
            .expect("close and reopen same captured store configuration");
        let storage = isolated.storage().clone();
        bootstrap_production_schemas(&storage)
            .await
            .expect("reconcile canonical administrative schemas before authenticated reopen operations");
        let (store, workspace_create, document_update) =
            authenticated_store(&storage, &account, &scope, &lifecycle, &document_id).await;
        Self {
            isolated,
            storage,
            scope,
            store,
            lifecycle,
            workspace_create,
            document_update,
            document_id,
            account,
        }
    }

    /// A store for `scope` on the same active lifecycle registry. One-field mismatches are
    /// registered active so the denial under test is the exact-scope row predicate, not an
    /// unknown lifecycle.
    fn scoped_store(&self, scope: ResourceScope) -> ModelLaneStore {
        if let Ok(exact) = ExactResourceScopeAttribution::try_from_resource_scope(&scope) {
            self.lifecycle
                .register_active(exact)
                .expect("register active probe context");
        }
        ModelLaneStore::new_scoped_with_lifecycle(
            self.storage.clone(),
            scope,
            self.lifecycle.clone(),
        )
    }

    async fn cleanup(self) {
        let Self {
            isolated,
            storage,
            scope,
            store,
            lifecycle,
            workspace_create,
            document_update,
            document_id,
            account,
        } = self;
        drop((store, workspace_create, document_update, storage, scope, lifecycle, document_id));
        isolated
            .shutdown_and_cleanup()
            .await
            .expect("cleanup exact mixed embedded scope");
        drop(account);
    }
}

async fn authenticated_store(
    storage: &SurrealStorage,
    account: &cloud_support::account_session_support::OwnerSession,
    scope: &ResourceScope,
    lifecycle: &ResourceAccessLifecycleRegistry,
    document_id: &str,
) -> (
    ModelLaneStore,
    AuthenticatedModelLaneTestOperation,
    AuthenticatedModelLaneTestOperation,
) {
    use sha2::{Digest, Sha256};
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope)
        .expect("actual complete attribution");
    let workspace_id = scope
        .workspace
        .as_ref()
        .expect("canonical workspace")
        .as_str()
        .to_owned();
    let store =
        ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope.clone(), lifecycle.clone());
    let request = |kind, external_resource_id: String, action, capability: &str| {
        AuthorizationRequest {
            session_token: account.session_token.clone(),
            channel_binding_hash: Some(hex::encode(Sha256::digest(
                account.channel_binding_token.as_bytes(),
            ))),
            capability_id: capability.into(),
            resource_kind: kind,
            external_resource_id,
            action,
        }
    };
    let workspace_create = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        request(ResourceKind::Workspace, workspace_id, ResourceAction::Create, "fs.write"),
        exact.clone(),
    )
    .await
    .expect("original workspace producer authorization");
    let document_update = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        request(
            ResourceKind::RichDocument,
            document_id.to_owned(),
            ResourceAction::Update,
            "fs.write",
        ),
        exact,
    )
    .await
    .expect("original document editing authorization");
    bootstrap_production_schemas(storage)
        .await
        .expect("administratively prepare canonical metadata before business operations");
    (store, workspace_create, document_update)
}

#[tokio::test]
async fn mt018_distinct_diff_and_yjs_hashes_are_replay_stable() {
    let harness = Harness::create("mixed-restart").await;
    let posture = harness.posture("mixed-restart").await;
    assert_ne!(posture.approved_diff_sha256, posture.yjs_update_sha256);
    let message = harness
        .workspace_create
        .run(harness.store.record_message(posture.message.clone()))
        .await
        .expect("admit mixed ModelLane/CRDT proposal");

    let harness = harness.reopen().await;
    let store = &harness.store;
    let proposal = store
        .crdt_proposal(&posture.proposal.proposal_id)
        .await
        .expect("replay proposal")
        .expect("proposal survives reopen");
    assert_eq!(proposal.diff_sha256, posture.approved_diff_sha256);
    assert_eq!(
        harness
            .workspace_create
            .run(store.record_message(posture.message))
            .await
            .expect("idempotent message replay after reopen"),
        message
    );
    harness.cleanup().await;
}

#[tokio::test]
async fn mt018_scope_stale_revoked_mixed_and_incomplete_rows_deny_without_mutation_or_leakage() {
    let harness = Harness::create("scope-denials").await;
    let posture = harness.posture("scope-denials").await;
    let baseline = harness
        .store
        .test_crdt_authority_counts()
        .await
        .expect("capture exact authority watermark");
    assert_eq!(message_rows(&harness.storage).await, (0, 0), "no message exists before the refusals");
    // The same message under another id and idempotency key, so that no refusal can come from a retry.
    let renamed = |suffix: &str| {
        let mut message = posture.message.clone();
        message.message_id = format!("{}-{suffix}", message.message_id);
        message.idempotency_key = format!("{}-{suffix}", message.idempotency_key);
        message
    };

    for (dimension, denied_scope) in one_field_mismatches(&harness.scope) {
        let denied = harness.scoped_store(denied_scope);
        assert!(
            denied
                .crdt_proposal(&posture.proposal.proposal_id)
                .await
                .expect("foreign exact read is non-leaking")
                .is_none(),
            "{dimension} mismatch must not reveal proposal metadata"
        );
        assert_eq!(
            denied
                .test_crdt_authority_counts()
                .await
                .expect("foreign scoped count"),
            Default::default(),
            "{dimension} mismatch must expose zero exact rows"
        );
        // The workspace fence compares the scope of the store with the signed-in decision.
        let refused = harness
            .workspace_create
            .run(denied.record_message(renamed(dimension)))
            .await;
        assert!(
            matches!(&refused, Err(ModelLaneError::Surreal(SurrealStorageError::TransactionAuthorityRequired))),
            "{dimension} mismatch must deny before mutation: {refused:?}"
        );
        assert_eq!(message_rows(&harness.storage).await, (0, 0), "{dimension} mismatch stored a message");
    }

    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope)
        .expect("complete exact scope");
    // The signed-in operation stays valid; only the lifecycle of the store has ended.
    for (state, expected) in [("stale", ScopeDenied::LifecycleStale), ("revoked", ScopeDenied::LifecycleRevoked)] {
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        lifecycle.register_active(exact.clone()).expect("register the full scope");
        let ended = ModelLaneStore::new_scoped_with_lifecycle(
            harness.storage.clone(),
            harness.scope.clone(),
            lifecycle.clone(),
        );
        assert!(ended
            .crdt_proposal(&posture.proposal.proposal_id)
            .await
            .expect("the active store reads its proposal")
            .is_some());
        if state == "stale" {
            lifecycle.mark_stale(&exact).expect("mark the scope stale");
        } else {
            lifecycle.revoke(&exact).expect("revoke the scope");
        }
        let refused = harness
            .workspace_create
            .run(ended.record_message(renamed(state)))
            .await;
        assert!(
            matches!(&refused, Err(ModelLaneError::ScopeDenied(denied)) if *denied == expected),
            "a {state} store must not write a message: {refused:?}"
        );
        assert_eq!(message_rows(&harness.storage).await, (0, 0), "a {state} store stored a message");
    }

    let read_only = ModelLaneStore::new(
        harness.storage.clone(),
        ResourceAccessContext::for_exact_reader_with_lifecycle(exact, harness.lifecycle.clone()),
    );
    assert!(read_only
        .crdt_proposal(&posture.proposal.proposal_id)
        .await
        .expect("a read-only context keeps exact read")
        .is_some());
    let refused = harness
        .workspace_create
        .run(read_only.record_message(renamed("read-only")))
        .await;
    assert!(
        matches!(&refused, Err(ModelLaneError::AuthorityDenied(reason))
            if reason == "ModelLaneMessage CRDT admission requires scoped write authority"),
        "a read-only context must not regain write authority: {refused:?}"
    );
    assert_eq!(message_rows(&harness.storage).await, (0, 0), "a read-only context stored a message");

    let incomplete = ResourceScope::new(
        harness.scope.owner_account_id,
        harness.scope.actor_principal_id,
    );
    let incomplete_store = ModelLaneStore::new_scoped(harness.storage.clone(), incomplete);
    let refused = incomplete_store.crdt_proposal(&posture.proposal.proposal_id).await;
    assert!(
        matches!(&refused, Err(ModelLaneError::AuthorityDenied(reason)) if reason == "read CRDT proposal requires \
            exact owner, Principal, authenticated session, AccessSpace, and workspace authority"),
        "incomplete attribution must fail before querying: {refused:?}"
    );
    assert_eq!(
        harness
            .store
            .test_crdt_authority_counts()
            .await
            .expect("verify original watermark after all denials"),
        baseline
    );

    // Control: with the full scope the renamed message is accepted, so only the scope refused the others.
    let accepted = harness
        .workspace_create
        .run(harness.store.record_message(renamed("accepted")))
        .await
        .expect("the owner store accepts the renamed message");
    assert_eq!(accepted.message_id, renamed("accepted").message_id);
    assert_eq!(message_rows(&harness.storage).await, (1, 1), "one message with one receipt");
    harness.cleanup().await;
}

/// All message rows and all message receipts in the store, counted without a signed-in user.
async fn message_rows(storage: &SurrealStorage) -> (u64, u64) {
    let inspector = storage.test_inspector();
    let mut counts = Vec::new();
    for (table, field) in [("model_lane_authority", "record_kind"), ("kernel_event_ledger", "aggregate_type")] {
        let table = inspector.table_selector(table).await.expect("inspect table");
        let filter = RowFilter::FieldEquals {
            field: table.field(field).expect("inspect field"),
            value: "message".into(),
        };
        counts.push(inspector.row_count(&table, filter).await.expect("count message rows"));
    }
    (counts[0], counts[1])
}

#[tokio::test]
async fn mt018_duplicate_conflict_and_binding_to_another_real_update_are_atomic_denials() {
    let harness = Harness::create("atomic-denials").await;
    let posture = harness.posture("atomic-denials").await;
    let actor = KnowledgeActorIdV1::parse(&posture.actor_id).expect("canonical CRDT actor");
    let workspace_id = harness
        .scope
        .workspace
        .as_ref()
        .expect("exact workspace")
        .as_str();
    let site = derive_knowledge_site_id(workspace_id, &posture.crdt_document_id, &actor);
    let mut vector = KnowledgeStateVectorV1::parse(&posture.update.state_vector_after)
        .expect("parse current state vector");
    let before = vector.encode();
    vector.increment(&site.site_id);
    let other_update = match harness
        .document_update
        .run(harness.store.append_crdt_update(NewModelLaneCrdtUpdate {
            // Current contract (model_lane.rs append_crdt_update validation): the canonical
            // CRDT update record schema id, as the posture producer uses.
            schema_id: handshake_core::kernel::crdt::persistence::CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
            document_id: posture.document_id.clone(),
            crdt_document_id: posture.crdt_document_id.clone(),
            update_id: "update-mt018-another-real".into(),
            update_seq: 3,
            update_bytes: posture
                .next_yjs_update_bytes("[mt018-another-real]")
                .expect("generate causally new real Yjs update"),
            actor_id: posture.actor_id.clone(),
            actor_kind: posture.actor_kind.clone(),
            session_id: posture.session_id.clone(),
            trace_id: posture.trace_id.clone(),
            state_vector_before: before,
            state_vector_after: vector.encode(),
            replay_order_key: "0003-another-real".into(),
            dependency_update_ids: vec![posture.update.update_id.clone()],
            site_id: site.site_id,
            kernel_task_run_id: posture.run_id.clone(),
            idempotency_key: "mt018-another-real-update".into(),
        }))
        .await
        .expect("append another real Yjs row through production API")
    {
        ModelLaneCrdtUpdateAppendOutcome::Stored(row) => row,
        other => panic!("expected stored third update, got {other:?}"),
    };

    let proposal_input = NewModelLaneCrdtProposal {
        proposal_id: "proposal-mt018-other-binding".into(),
        document_id: posture.document_id.clone(),
        crdt_document_id: posture.crdt_document_id.clone(),
        base_update_seq: 1,
        base_state_vector: posture.update.state_vector_before.clone(),
        proposed_diff: json!({"op": "append_text", "value": "approved-other"}),
        source_span_citations: vec!["span://mt018/other-binding".into()],
        actor_id: posture.actor_id.clone(),
        actor_kind: posture.actor_kind.clone(),
        session_id: posture.session_id.clone(),
        correlation_id: posture.trace_id.clone(),
        lease_id: posture.lease.lease_id.clone(),
        kernel_task_run_id: posture.run_id.clone(),
        idempotency_key: "mt018-other-binding-record".into(),
    };
    let proposal = harness
        .document_update
        .run(harness.store.record_crdt_proposal(proposal_input.clone()))
        .await
        .expect("record second proposal");
    // Current contract (model_lane.rs decide_crdt_proposal): the reviewer and review session
    // must be the current canonical authenticated reviewer, not fixture literals.
    let (reviewer, reviewer_session) = harness
        .document_update
        .run(harness.store.authenticated_crdt_proposal_reviewer())
        .await
        .expect("current authenticated proposal reviewer");
    harness
        .document_update
        .run(harness.store.decide_crdt_proposal(
            &proposal.proposal_id,
            ModelLaneCrdtProposalDecision::Approved,
            &reviewer,
            None,
            &posture.run_id,
            &reviewer_session,
            "mt018-other-binding-approve",
        ))
        .await
        .expect("approve second proposal");
    let before_denial = harness
        .store
        .test_crdt_authority_counts()
        .await
        .expect("watermark before atomic denial");
    assert!(
        harness
            .document_update
            .run(harness.store.bind_crdt_proposal_update(
                &proposal.proposal_id,
                &other_update.update_id,
                &posture.run_id,
                "mt018-other-binding-apply",
            ))
            .await
            .is_err(),
        "a proposal based at seq 1 cannot bind a different real seq 3 update"
    );
    assert_eq!(
        harness
            .store
            .test_crdt_authority_counts()
            .await
            .expect("watermark after denied binding"),
        before_denial
    );

    let mut conflicting = proposal_input;
    conflicting.proposed_diff = json!({"op": "replace", "value": "conflict"});
    assert!(
        harness
            .document_update
            .run(harness.store.record_crdt_proposal(conflicting))
            .await
            .is_err(),
        "duplicate proposal identity with different immutable diff must fail"
    );
    assert_eq!(
        harness
            .store
            .test_crdt_authority_counts()
            .await
            .expect("watermark after duplicate conflict"),
        before_denial
    );
    harness.cleanup().await;
}

fn one_field_mismatches(scope: &ResourceScope) -> Vec<(&'static str, ResourceScope)> {
    let mut owner = scope.clone();
    owner.owner_account_id = OwnerAccountId::mint();
    let mut actor = scope.clone();
    actor.actor_principal_id = ActorPrincipalId::mint();
    let mut session = scope.clone();
    session.authenticated_session = Some(AuthenticatedSessionRef::mint());
    let mut access_space = scope.clone();
    access_space.access_space = Some(AccessSpaceRef::mint());
    let mut workspace = scope.clone();
    workspace.workspace = Some(
        WorkspaceScopeRef::new("workspace-mt018-foreign").expect("nonblank foreign workspace"),
    );
    vec![
        ("owner_account_id", owner),
        ("actor_principal_id", actor),
        ("authenticated_session_id", session),
        ("access_space_id", access_space),
        ("workspace_id", workspace),
    ]
}

// ---------------------------------------------------------------------------
// MT-172 batch-11 item 10: WP-1 packet row 7 validation cases on SurrealDB.
// Row 7: "Validation covers local-only, cloud-only, mixed cloud/local, subagent,
// disagreement, consent-block, orphan, restart, and missing-payload cases."
// These tests add the local-only and mixed cloud/local cases over the
// authenticated embedded-SurrealDB support harness
// (tests/cloud_model_lane_surreal_support): a real Owner session, a workspace
// from the canonical producer, Workspace Create for writes and Workspace Read
// for replay.
// ---------------------------------------------------------------------------

const ROW7_OWNER: &str = "KERNEL_BUILDER-MT006";
const ROW7_TASK_BOARD: &str = "task-board://wp-1";

fn row7_run(run_id: &str, lane_ids: Vec<String>, routing_policy: &str) -> NewModelLaneRun {
    NewModelLaneRun {
        engine_profile: None,
        run_id: run_id.into(),
        trace_id: format!("trace-{run_id}"),
        run_span_id: format!("span-{run_id}"),
        coordinator_session_id: format!("coordinator-session-{run_id}"),
        routing_policy: routing_policy.into(),
        context_bundle_id: format!("ctx-{run_id}"),
        lane_ids,
        event_ledger_stream_id: format!("mlane-stream-{run_id}"),
        artifact_namespace: format!("artifact://model-lane/{run_id}"),
        projection_plan_ref: None,
        consent_receipt_ref: None,
        work_packet_id: Some(cloud_support::WP_ID.into()),
        micro_task_id: Some(cloud_support::MT_ID.into()),
        task_board_id: Some(ROW7_TASK_BOARD.into()),
        owner_session: ROW7_OWNER.into(),
        idempotency_key: format!("idem-{run_id}"),
        replay_order_key: "00000001/run".into(),
        replay_after_event_ledger_seq: None,
        recovery_state: ModelLaneRecoveryState::Restartable,
        failstate_code: None,
        reason_ref: None,
        recovery_hint_ref: Some("usermanual://model-lane-cloud-projection-consent#recovery".into()),
        locus_binding: Some(ModelLaneLocusBinding {
            work_packet_id: cloud_support::WP_ID.into(),
            micro_task_id: cloud_support::MT_ID.into(),
            task_board_id: Some(ROW7_TASK_BOARD.into()),
            coordinator_session_id: format!("coordinator-session-{run_id}"),
            session_id: format!("session-{run_id}"),
            model_session_id: format!("model-session-{run_id}"),
            owner_session: ROW7_OWNER.into(),
            locus_binding_ref: format!("locus://wp1/row7/{run_id}"),
        }),
        memory_pack_ref: format!("memory-pack://fems/{run_id}"),
        memory_pack_hash: "a1".repeat(32),
        determinism_mode: "deterministic_replay".into(),
        budget_summary_ref: "budget://row7".into(),
        selected_model_id: Some("model://row7/local".into()),
        candidate_model_ids: vec!["model://row7/local".into()],
        procedural_review_status: "reviewed_by_kernel_builder".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: vec![],
    }
}

/// A process-backed local lane: the support harness' cloud lane re-bound to the local
/// runtime contract (validate_lane_runtime_contract: Local => LocalModel/ModelRuntime/
/// LocalRuntime) with no ProjectionPlan or ConsentReceipt.
fn row7_local_lane(run_id: &str, lane_id: &str) -> NewModelLane {
    let mut lane = cloud_support::cloud_lane(run_id, lane_id);
    lane.kind = ModelLaneKind::LocalModel;
    lane.role = "local-candidate-lane".into();
    lane.backend = "local_runtime".into();
    lane.model_id = Some("model://row7/local".into());
    lane.adapter_id = "llama_cpp".into();
    lane.runtime_binding = RuntimeBinding::Local;
    lane.launch_authority = LaunchAuthority::ModelRuntime;
    lane.provider_kind = ModelLaneProviderKind::LocalRuntime;
    lane.capability_token_ids = vec!["capability://dexterity/local-generate".into()];
    lane.provider_feature_profile_ref = Some("provider-profile://row7/local".into());
    lane.projection_plan_ref = None;
    lane.consent_receipt_ref = None;
    lane.tool_gate_decision_refs = vec!["toolgate://row7/local-read-context".into()];
    lane.reclaim_policy_ref = Some("reclaim-policy://row7/local".into());
    lane.terminal_status_mapping_ref = Some("terminal-status://row7/local".into());
    lane.last_runtime_status_ref = Some("runtime-status://local-ready".into());
    lane
}

async fn row7_read_operation(harness: &cloud_support::Harness) -> AuthenticatedModelLaneTestOperation {
    use sha2::{Digest, Sha256};
    let workspace_id = harness
        .scope
        .workspace
        .as_ref()
        .expect("harness workspace")
        .as_str()
        .to_owned();
    AuthenticatedModelLaneTestOperation::authorize(
        harness.storage.clone(),
        AuthorizationRequest {
            session_token: harness.account.session_token.clone(),
            channel_binding_hash: Some(hex::encode(Sha256::digest(
                harness.account.binding_token().as_bytes(),
            ))),
            capability_id: "fs.read".into(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: workspace_id,
            action: ResourceAction::Read,
        },
        ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope)
            .expect("exact harness scope"),
    )
    .await
    .expect("authorize canonical workspace Read")
}

#[tokio::test]
async fn row7_local_only_run_persists_and_replays_without_cloud_authority() {
    let harness = cloud_support::Harness::create("row7-local-only").await;
    let run_id = "run-row7-local-only";
    let lane_id = "lane-row7-local-only";
    harness
        .as_create(harness.store.record_run(row7_run(run_id, vec![lane_id.into()], "local_only")))
        .await
        .expect("record local-only ModelLaneRun");
    let lane = harness
        .as_create(harness.store.record_lane(row7_local_lane(run_id, lane_id)))
        .await
        .expect("a local lane needs no ProjectionPlan or ConsentReceipt");
    assert_eq!(lane.kind, ModelLaneKind::LocalModel);

    let read = row7_read_operation(&harness).await;
    let replay = read
        .run(harness.store.replay_run(run_id))
        .await
        .expect("replay local-only run");
    assert_eq!(replay.run.run_id, run_id);
    assert_eq!(replay.run.lane_ids, vec![lane_id.to_string()]);
    assert_eq!(replay.lanes.len(), 1);
    let replayed = &replay.lanes[0];
    assert_eq!(replayed.lane_id, lane_id);
    assert_eq!(replayed.kind, ModelLaneKind::LocalModel);
    assert_eq!(replayed.runtime_binding, RuntimeBinding::Local);
    assert_eq!(replayed.launch_authority, LaunchAuthority::ModelRuntime);
    assert_eq!(replayed.provider_kind, ModelLaneProviderKind::LocalRuntime);
    assert!(replayed.projection_plan_ref.is_none());
    assert!(replayed.consent_receipt_ref.is_none());
    assert!(replay
        .lanes
        .iter()
        .all(|lane| lane.runtime_binding != RuntimeBinding::Cloud));
    let cloud_authority = harness
        .store
        .replay_cloud_consent_authority(run_id)
        .await
        .expect("replay cloud authority of the local-only run");
    assert!(cloud_authority.projection_plans.is_empty());
    assert!(cloud_authority.consent_receipts.is_empty());
    drop(read);
    harness.close().await;
}

#[tokio::test]
async fn row7_mixed_cloud_local_run_persists_both_lanes_with_cloud_only_authority() {
    let harness = cloud_support::Harness::create("row7-mixed").await;
    let run_id = "run-row7-mixed";
    let local_lane_id = "lane-row7-mixed-local";
    let cloud_lane_id = "lane-row7-mixed-cloud";
    harness
        .as_create(harness.store.record_run(row7_run(
            run_id,
            vec![local_lane_id.into(), cloud_lane_id.into()],
            "mixed_local_cloud",
        )))
        .await
        .expect("record mixed cloud/local ModelLaneRun");
    harness
        .as_create(harness.store.record_lane(row7_local_lane(run_id, local_lane_id)))
        .await
        .expect("record the local lane of the mixed run");

    // The cloud lane of the same run is admitted with its own ProjectionPlan and ConsentReceipt.
    let (valid_from, valid_until) = cloud_support::valid_window();
    let plan = harness
        .as_create(harness.store.record_cloud_projection_plan(cloud_support::projection(
            run_id,
            cloud_lane_id,
            &harness.scope,
        )))
        .await
        .expect("persist the cloud lane ProjectionPlan");
    harness
        .as_create(harness.store.record_cloud_consent_receipt(cloud_support::receipt(
            run_id,
            cloud_lane_id,
            &plan.projection_plan_hash,
            &harness.scope,
            &valid_from,
            &valid_until,
        )))
        .await
        .expect("persist the cloud lane ConsentReceipt");
    harness
        .as_create(
            harness
                .store
                .record_lane(cloud_support::cloud_lane(run_id, cloud_lane_id)),
        )
        .await
        .expect("record the consented cloud lane of the mixed run");

    let read = row7_read_operation(&harness).await;
    let replay = read
        .run(harness.store.replay_run(run_id))
        .await
        .expect("replay mixed cloud/local run");
    assert_eq!(
        replay.run.lane_ids,
        vec![local_lane_id.to_string(), cloud_lane_id.to_string()]
    );
    assert_eq!(replay.lanes.len(), 2, "both lanes replay under one run");
    let local = replay
        .lanes
        .iter()
        .find(|lane| lane.lane_id == local_lane_id)
        .expect("local lane replays");
    let cloud = replay
        .lanes
        .iter()
        .find(|lane| lane.lane_id == cloud_lane_id)
        .expect("cloud lane replays");
    assert_eq!(local.runtime_binding, RuntimeBinding::Local);
    assert_eq!(local.kind, ModelLaneKind::LocalModel);
    assert!(local.projection_plan_ref.is_none());
    assert!(local.consent_receipt_ref.is_none());
    assert_eq!(cloud.runtime_binding, RuntimeBinding::Cloud);
    assert_eq!(cloud.kind, ModelLaneKind::CloudModel);
    assert_eq!(
        cloud.projection_plan_ref.as_deref(),
        Some(plan.projection_plan_id.as_str())
    );
    assert!(cloud.consent_receipt_ref.is_some());

    let authority = harness
        .store
        .replay_cloud_consent_authority(run_id)
        .await
        .expect("replay mixed run cloud authority");
    assert_eq!(authority.projection_plans.len(), 1);
    assert_eq!(authority.consent_receipts.len(), 1);
    assert_eq!(
        authority.projection_plans[0].lane_id.as_deref(),
        Some(cloud_lane_id),
        "cloud authority covers only the cloud lane of the mixed run"
    );
    drop(read);
    harness.close().await;
}

// ---------------------------------------------------------------------------
// MT-172 batch-12 item 1: WP-1 packet row 7 "disagreement" case on SurrealDB.
// A ParallelDebate run with a local and a consented cloud lane whose routing
// outputs disagree. Each lane output is persisted as the canonical routing-output
// pair (Proposal message + payload artifact binding); the debate-join envelope is
// built from those persisted outputs exactly as the routing executor builds its
// stage input (routing_execution.rs stage input `predecessor_outputs`), adjudicated
// by the production `deterministic_debate_adjudication` through its test-utils seam
// (routing_execution.rs test_parallel_debate_adjudication), and the adjudication is
// recorded as the join's routing-output artifact binding (CoordinatorJoin records
// no message). Writes run under Workspace Create, replay under Workspace Read.
// ---------------------------------------------------------------------------

const ROW7_DEBATE_EXECUTION: &str = "exec-row7-debate";

fn row7_canonical_sha256(value: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(
        handshake_storage_support::canonical_json::canonical_json_bytes(value),
    ))
}

fn row7_routing_output_payload(
    run_id: &str,
    stage_id: &str,
    input_refs: Vec<String>,
    typed_output: serde_json::Value,
) -> serde_json::Value {
    json!({
        "schema_id": "hsk.model_lane_routing_output@1",
        "artifact_version": "1",
        "execution_id": ROW7_DEBATE_EXECUTION,
        "run_id": run_id,
        "trace_id": format!("trace-{run_id}"),
        "locus_ref": format!("locus://wp1/row7/{run_id}"),
        "stage_id": stage_id,
        "input_refs": input_refs,
        "typed_output": typed_output,
    })
}

fn row7_output_ref(stage_id: &str, sha: &str) -> String {
    format!("artifact://model-lane-routing/{ROW7_DEBATE_EXECUTION}/{stage_id}/1/{sha}")
}

fn row7_output_binding(
    run_id: &str,
    stage_id: &str,
    payload: &serde_json::Value,
) -> handshake_core::swarm_orchestration::model_lane::NewModelLaneContextBundleArtifactBinding {
    let sha = row7_canonical_sha256(payload);
    let output_ref = row7_output_ref(stage_id, &sha);
    handshake_core::swarm_orchestration::model_lane::NewModelLaneContextBundleArtifactBinding {
        artifact_binding_id: format!("routing-output-binding:{ROW7_DEBATE_EXECUTION}:{stage_id}:1"),
        run_id: run_id.into(),
        trace_id: format!("trace-{run_id}"),
        artifact_ref: output_ref.clone(),
        artifact_sha256: sha.clone(),
        content_hash: sha,
        artifact_kind: "model_lane_routing_output".into(),
        artifact_manifest_ref: format!(
            "manifest://model-lane-routing/{ROW7_DEBATE_EXECUTION}/{stage_id}/1"
        ),
        artifact_payload_ref: output_ref,
        payload_json: payload.clone(),
        event_ledger_stream_id: format!("mlane-stream-{run_id}"),
        work_packet_id: cloud_support::WP_ID.into(),
        micro_task_id: cloud_support::MT_ID.into(),
        task_board_id: ROW7_TASK_BOARD.into(),
        owner_session: ROW7_OWNER.into(),
        idempotency_key: format!("routing-output-binding:{ROW7_DEBATE_EXECUTION}:{stage_id}:1"),
        created_at_utc: "2026-08-30T12:02:00Z".into(),
        diagnostic_payload: json!({
            "execution_id": ROW7_DEBATE_EXECUTION,
            "stage_id": stage_id,
            "attempt": 1,
        }),
    }
}

/// The advisory Proposal message a debate lane emits for its routing output
/// (field shape of routing_execution.rs record_generated_output_source).
fn row7_lane_output_message(
    run_id: &str,
    lane: &NewModelLane,
    stage_id: &str,
    binding: &handshake_core::swarm_orchestration::model_lane::NewModelLaneContextBundleArtifactBinding,
) -> handshake_core::swarm_orchestration::model_lane::NewModelLaneMessage {
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneAuthority, ModelLaneMessageKind, ModelLaneRoutingMetadata, ModelLaneTarget,
        NewModelLaneMessage,
    };
    let coordinator_session_id = format!("coordinator-session-{run_id}");
    NewModelLaneMessage {
        message_id: format!("routing-output:{ROW7_DEBATE_EXECUTION}:{stage_id}:1"),
        run_id: run_id.into(),
        trace_id: format!("trace-{run_id}"),
        message_span_id: format!("routing-output-span:{ROW7_DEBATE_EXECUTION}:{stage_id}:1"),
        parent_span_id: Some(format!("span-{run_id}")),
        linked_span_contexts: vec![lane.lane_span_id.clone()],
        from_lane_id: lane.lane_id.clone(),
        to_lane: ModelLaneTarget::Coordinator,
        routing: Some(ModelLaneRoutingMetadata {
            target_role: "coordinator".into(),
            target_session: coordinator_session_id.clone(),
            correlation_id: format!("routing:{ROW7_DEBATE_EXECUTION}:{stage_id}"),
            requires_ack: false,
            ack_for: None,
        }),
        kind: ModelLaneMessageKind::Proposal,
        payload_ref: binding.artifact_ref.clone(),
        payload_sha256: binding.artifact_sha256.clone(),
        event_ledger_stream_id: lane.event_ledger_stream_id.clone(),
        summary: format!("canonical routing output for {stage_id}"),
        authority: ModelLaneAuthority::Advisory,
        promotion_decision_id: None,
        promotion_gate_ref: None,
        promotion_receipt_ref: None,
        validator_verdict_ref: None,
        operator_decision_ref: None,
        promoted_artifact_ref: None,
        promoted_artifact_sha256: None,
        promoted_artifact_version: None,
        tool_gate_decision_refs: Vec::new(),
        coordinator_session_id: coordinator_session_id.clone(),
        work_packet_id: Some(cloud_support::WP_ID.into()),
        micro_task_id: Some(cloud_support::MT_ID.into()),
        task_board_id: Some(ROW7_TASK_BOARD.into()),
        owner_session: ROW7_OWNER.into(),
        locus_binding: Some(ModelLaneLocusBinding {
            work_packet_id: cloud_support::WP_ID.into(),
            micro_task_id: cloud_support::MT_ID.into(),
            task_board_id: Some(ROW7_TASK_BOARD.into()),
            coordinator_session_id,
            session_id: lane.session_id.clone(),
            model_session_id: lane.model_session_id.clone(),
            owner_session: ROW7_OWNER.into(),
            locus_binding_ref: format!("locus://wp1/row7/{run_id}"),
        }),
        idempotency_key: format!("routing-output:{ROW7_DEBATE_EXECUTION}:{stage_id}:1"),
        replay_order_key: format!("routing/{ROW7_DEBATE_EXECUTION}/{stage_id}/output/0001"),
        replay_after_event_ledger_seq: None,
        proposal_ref: None,
        crdt_update_ref: None,
        crdt_base_snapshot_ref: None,
        crdt_state_vector: None,
        crdt_proposal_ref: None,
        crdt_stale_base_ref: None,
        failstate_code: None,
        reason_ref: None,
        recovery_hint_ref: None,
        created_at_utc: "2026-08-30T12:02:00Z".into(),
        diagnostic_payload: binding.payload_json.clone(),
    }
}

/// The debate-join stage input envelope (routing_execution.rs stage input:
/// `predecessor_outputs` carry each predecessor's output_ref, sha and artifact payload).
fn row7_debate_join_envelope(run_id: &str, predecessors: &[(&str, &serde_json::Value)]) -> String {
    let outputs: Vec<serde_json::Value> = predecessors
        .iter()
        .map(|(stage_id, payload)| {
            let sha = row7_canonical_sha256(payload);
            json!({
                "stage_id": stage_id,
                "output_ref": row7_output_ref(stage_id, &sha),
                "output_sha256": sha,
                "payload": payload,
            })
        })
        .collect();
    json!({
        "schema_id": "hsk.model_lane_routing_stage_input@1",
        "execution_id": ROW7_DEBATE_EXECUTION,
        "run_id": run_id,
        "trace_id": format!("trace-{run_id}"),
        "stage_id": "debate-join",
        "predecessor_outputs": outputs,
    })
    .to_string()
}

#[tokio::test]
async fn row7_parallel_debate_disagreement_is_adjudicated_and_recorded() {
    use handshake_core::swarm_orchestration::model_lane::{ModelLaneError, ModelLaneRoutingPolicy};
    use handshake_core::swarm_orchestration::routing_execution::test_parallel_debate_adjudication;

    let harness = cloud_support::Harness::create("row7-debate").await;
    let run_id = "run-row7-debate";
    let local_lane_id = "lane-row7-debate-local";
    let cloud_lane_id = "lane-row7-debate-cloud";
    harness
        .as_create(harness.store.record_run(row7_run(
            run_id,
            vec![local_lane_id.into(), cloud_lane_id.into()],
            ModelLaneRoutingPolicy::ParallelDebate.as_str(),
        )))
        .await
        .expect("record ParallelDebate ModelLaneRun");
    let local_lane = row7_local_lane(run_id, local_lane_id);
    harness
        .as_create(harness.store.record_lane(local_lane.clone()))
        .await
        .expect("record the debate-local lane");
    let (valid_from, valid_until) = cloud_support::valid_window();
    let plan = harness
        .as_create(harness.store.record_cloud_projection_plan(cloud_support::projection(
            run_id,
            cloud_lane_id,
            &harness.scope,
        )))
        .await
        .expect("persist the debate-cloud ProjectionPlan");
    harness
        .as_create(harness.store.record_cloud_consent_receipt(cloud_support::receipt(
            run_id,
            cloud_lane_id,
            &plan.projection_plan_hash,
            &harness.scope,
            &valid_from,
            &valid_until,
        )))
        .await
        .expect("persist the debate-cloud ConsentReceipt");
    let cloud_lane = cloud_support::cloud_lane(run_id, cloud_lane_id);
    harness
        .as_create(harness.store.record_lane(cloud_lane.clone()))
        .await
        .expect("record the consented debate-cloud lane");

    // Disagreeing lane outputs.
    let local_proposal = "Keep the sidebar collapsed by default.";
    let cloud_proposal = "Expand the sidebar on first launch.";
    let local_payload = row7_routing_output_payload(
        run_id,
        "debate-local",
        vec![],
        json!({"schema_id": "hsk.model_lane_routing_proposal@1", "proposal": local_proposal}),
    );
    let cloud_payload = row7_routing_output_payload(
        run_id,
        "debate-cloud",
        vec![],
        json!({"schema_id": "hsk.model_lane_routing_proposal@1", "proposal": cloud_proposal}),
    );
    let mut lane_messages = Vec::new();
    for (lane, stage_id, payload) in [
        (&local_lane, "debate-local", &local_payload),
        (&cloud_lane, "debate-cloud", &cloud_payload),
    ] {
        let binding = row7_output_binding(run_id, stage_id, payload);
        let message = row7_lane_output_message(run_id, lane, stage_id, &binding);
        let stored = harness
            .as_create(harness.store.record_message_with_payload_binding(message, binding))
            .await
            .unwrap_or_else(|error| panic!("persist {stage_id} routing output pair: {error:?}"));
        lane_messages.push(stored);
    }
    let local_ref = lane_messages[0].payload_ref.clone();
    let cloud_ref = lane_messages[1].payload_ref.clone();
    assert_ne!(
        lane_messages[0].payload_sha256, lane_messages[1].payload_sha256,
        "the two debate outputs disagree"
    );

    // Adjudicate through the production debate-join function.
    let predecessor_refs = vec![local_ref.clone(), cloud_ref.clone()];
    let envelope = row7_debate_join_envelope(
        run_id,
        &[("debate-local", &local_payload), ("debate-cloud", &cloud_payload)],
    );
    let adjudication = test_parallel_debate_adjudication(&envelope, &predecessor_refs)
        .expect("ParallelDebate adjudication over disagreeing outputs");
    let (expected_ref, expected_output) = {
        let mut candidates = vec![
            (
                row7_canonical_sha256(&serde_json::Value::String(local_proposal.into())),
                local_ref.clone(),
                local_proposal,
            ),
            (
                row7_canonical_sha256(&serde_json::Value::String(cloud_proposal.into())),
                cloud_ref.clone(),
                cloud_proposal,
            ),
        ];
        candidates.sort();
        (candidates[0].1.clone(), candidates[0].2)
    };
    assert_eq!(
        adjudication["schema_id"],
        "hsk.model_lane_parallel_debate_adjudication@1"
    );
    assert_eq!(adjudication["decision"], "selected_canonical_candidate");
    assert_eq!(
        adjudication["rationale"],
        "proposals conflict; selected the lowest canonical SHA-256 with artifact-ref tie-break"
    );
    assert_eq!(adjudication["selected_output_ref"], expected_ref.as_str());
    assert_eq!(adjudication["selected_output"], expected_output);
    assert_eq!(adjudication["predecessor_refs"], json!(predecessor_refs));
    // Order-independent: the same disagreement presented in the other order selects the same output.
    let reversed = test_parallel_debate_adjudication(
        &row7_debate_join_envelope(
            run_id,
            &[("debate-cloud", &cloud_payload), ("debate-local", &local_payload)],
        ),
        &predecessor_refs,
    )
    .expect("reversed-order adjudication");
    assert_eq!(reversed["decision"], adjudication["decision"]);
    assert_eq!(reversed["selected_output_ref"], adjudication["selected_output_ref"]);
    // Control: equivalent outputs are consensus, so the disagreement above is what drove selection.
    let agreeing_payload = row7_routing_output_payload(
        run_id,
        "debate-cloud",
        vec![],
        json!({"schema_id": "hsk.model_lane_routing_proposal@1",
            "proposal": local_proposal.to_uppercase()}),
    );
    let consensus = test_parallel_debate_adjudication(
        &row7_debate_join_envelope(
            run_id,
            &[("debate-local", &local_payload), ("debate-cloud", &agreeing_payload)],
        ),
        &predecessor_refs,
    )
    .expect("consensus adjudication");
    assert_eq!(consensus["decision"], "consensus");

    // Record the adjudication as the join's routing-output artifact binding.
    let join_payload = row7_routing_output_payload(
        run_id,
        "debate-join",
        predecessor_refs.clone(),
        adjudication.clone(),
    );
    let join_binding = row7_output_binding(run_id, "debate-join", &join_payload);
    let recorded = harness
        .as_create(harness.store.record_context_bundle_artifact_binding(join_binding.clone()))
        .await
        .expect("record debate-join adjudication artifact");
    assert_eq!(recorded.artifact_kind, "model_lane_routing_output");
    assert_eq!(recorded.artifact_sha256, row7_canonical_sha256(&recorded.payload_json));
    assert_eq!(recorded.payload_json["typed_output"], adjudication);
    assert_eq!(recorded.payload_json["input_refs"], json!(predecessor_refs));
    assert!(!recorded.event_ledger_event_id.is_empty(), "adjudication is EventLedger-linked");
    // The recorded evidence is immutable: an identical retry rereads the stored row, a
    // different decision under the same identity is rejected.
    let reread = harness
        .as_create(harness.store.record_context_bundle_artifact_binding(join_binding))
        .await
        .expect("idempotent reread of the recorded adjudication");
    assert_eq!(reread, recorded);
    let mut flipped = adjudication.clone();
    let other_ref = if expected_ref == local_ref { &cloud_ref } else { &local_ref };
    flipped["selected_output_ref"] = json!(other_ref);
    let mut tampered = row7_output_binding(
        run_id,
        "debate-join",
        &row7_routing_output_payload(run_id, "debate-join", predecessor_refs.clone(), flipped),
    );
    tampered.artifact_binding_id = recorded.artifact_binding_id.clone();
    tampered.idempotency_key = recorded.idempotency_key.clone();
    assert!(
        matches!(
            harness
                .as_create(harness.store.record_context_bundle_artifact_binding(tampered))
                .await,
            Err(ModelLaneError::IdempotencyConflict(_))
        ),
        "a different adjudication cannot replace the recorded one"
    );

    // Replay: both disagreeing lane outputs are durable and bind the adjudication inputs.
    let read = row7_read_operation(&harness).await;
    let replay = read
        .run(harness.store.replay_run(run_id))
        .await
        .expect("replay ParallelDebate run");
    assert_eq!(replay.run.routing_policy, "parallel_debate");
    assert_eq!(replay.lanes.len(), 2);
    for (input_ref, lane_id, payload) in [
        (&local_ref, local_lane_id, &local_payload),
        (&cloud_ref, cloud_lane_id, &cloud_payload),
    ] {
        let message = replay
            .messages
            .iter()
            .find(|message| &message.payload_ref == input_ref)
            .unwrap_or_else(|| panic!("debate input {input_ref} has a durable lane message"));
        assert_eq!(message.from_lane_id, lane_id);
        assert_eq!(message.payload_sha256, row7_canonical_sha256(payload));
    }
    drop(read);
    harness.close().await;
}

/// Replaces `mt004_every_routing_policy_stage_output_routes_through_shared_crdt_admission_boundary`. The output of
/// every stage of every routing policy goes through the one CRDT admission: with an update reference that is not
/// stored it is refused and nothing is written, and the same output without CRDT references is stored.
///
/// Not proven here: the routing executor itself, which sends no CRDT references today, and the checks after the
/// update reference (state vector, snapshot, proposal). Every output comes from a local lane.
#[tokio::test]
async fn every_routing_stage_output_with_an_unknown_crdt_update_is_refused_and_stores_nothing() {
    use handshake_core::storage::surreal::RowFilter;
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneError, ModelLaneMessageKind, ModelLaneRoutingPolicy,
    };
    use handshake_core::swarm_orchestration::routing::{
        ModelLaneRoutingDispatchTarget, ModelLaneRoutingGraph,
    };

    let policies = ModelLaneRoutingPolicy::all();
    assert_eq!(
        policies.iter().map(ModelLaneRoutingPolicy::as_str).collect::<Vec<_>>(),
        [
            "local_first",
            "cloud_review",
            "cloud_plan_local_execute",
            "parallel_debate",
            "validator_lane",
            "operator_lane",
        ]
    );
    let harness = cloud_support::Harness::create("routing-crdt-admission").await;
    let inspector = harness.storage.test_inspector();
    let authority = inspector
        .table_selector("model_lane_authority")
        .await
        .expect("select the authority table");
    let ledger = inspector
        .table_selector("kernel_event_ledger")
        .await
        .expect("select the ledger table");
    let stored = async |run_id: &str| {
        let mut counts = Vec::new();
        for (table, column) in [(&authority, "run_id"), (&ledger, "kernel_task_run_id")] {
            let filter = RowFilter::FieldEquals {
                field: table.field(column).expect("select the run column"),
                value: run_id.into(),
            };
            counts.push(inspector.row_count(table, filter).await.expect("count the rows of the run"));
        }
        counts
    };

    let mut stages = 0;
    for policy in policies {
        let policy_name = policy.as_str();
        let run_id = format!("run-routing-crdt-{policy_name}");
        let lane_id = format!("lane-routing-crdt-{policy_name}");
        harness
            .as_create(harness.store.record_run(row7_run(&run_id, vec![lane_id.clone()], policy_name)))
            .await
            .expect("record the run of the policy");
        let lane = row7_local_lane(&run_id, &lane_id);
        harness
            .as_create(harness.store.record_lane(lane.clone()))
            .await
            .expect("record the lane of the policy");

        for stage in ModelLaneRoutingGraph::for_policy(*policy).stages {
            let stage_id = stage.stage_id.as_str();
            let payload = row7_routing_output_payload(
                &run_id,
                stage_id,
                vec![],
                json!({"schema_id": "hsk.model_lane_routing_proposal@1", "proposal": stage_id}),
            );
            let binding = row7_output_binding(&run_id, stage_id, &payload);
            let mut output = row7_lane_output_message(&run_id, &lane, stage_id, &binding);
            // The kinds of routing_execution.rs record_generated_output_source.
            output.kind = if stage_id == "cloud-review" {
                ModelLaneMessageKind::Critique
            } else if stage.target == ModelLaneRoutingDispatchTarget::CoordinatorJoin {
                ModelLaneMessageKind::Status
            } else {
                ModelLaneMessageKind::Proposal
            };
            let update_ref = format!("surreal://kernel_crdt_updates/{policy_name}-{stage_id}-unknown");
            let mut claimed = output.clone();
            claimed.proposal_ref = Some(format!("proposal://{policy_name}/{stage_id}"));
            claimed.crdt_update_ref = Some(update_ref.clone());
            claimed.crdt_base_snapshot_ref =
                Some(format!("surreal://kernel_crdt_snapshots/{policy_name}-{stage_id}-unknown"));
            claimed.crdt_state_vector = Some(format!("hsk-sv1:{policy_name}-{stage_id}"));
            claimed.crdt_proposal_ref = Some(format!("crdt-proposal://{policy_name}/{stage_id}"));

            let before = stored(&run_id).await;
            let refused = harness
                .as_create(harness.store.record_message_with_payload_binding(claimed, binding.clone()))
                .await;
            assert!(
                matches!(&refused, Err(ModelLaneError::AuthorityDenied(reason))
                    if reason.contains("CX-MM-006") && reason.contains(&format!(
                        "crdt_update_ref {update_ref} does not resolve to scoped embedded SurrealDB authority"
                    ))),
                "{policy_name}/{stage_id}: {refused:?}"
            );
            assert_eq!(stored(&run_id).await, before, "{policy_name}/{stage_id}: nothing is written");

            harness
                .as_create(harness.store.record_message_with_payload_binding(output, binding))
                .await
                .unwrap_or_else(|error| {
                    panic!("{policy_name}/{stage_id}: the output without CRDT references: {error:?}")
                });
            assert_ne!(stored(&run_id).await, before, "{policy_name}/{stage_id}: the counts see a stored output");
            stages += 1;
        }
    }
    assert_eq!(stages, 13, "a changed set of stages needs a new look at this test");
    harness.close().await;
}

// ---------------------------------------------------------------------------
// WP-1 packet row 7 "subagent" and "cancellation" cases: the output of a
// SubagentManager enters through the coordinator, with the receipt of its lane.
// ---------------------------------------------------------------------------

/// The launch of a subagent lane whose run fits `row7_output_binding` and `row7_lane_output_message`.
fn row7_subagent_launch(
    run_id: &str,
) -> handshake_core::swarm_orchestration::model_lane::DexterityLaunchAdapterRequest {
    use handshake_core::swarm_orchestration::model_lane::{
        DexterityLaunchAdapterKind, DexterityLaunchAdapterRequest, ModelLaneStatus,
    };
    DexterityLaunchAdapterRequest {
        adapter_kind: DexterityLaunchAdapterKind::Subagent,
        run_id: run_id.into(),
        lane_id: format!("lane-{run_id}"),
        trace_id: format!("trace-{run_id}"),
        run_span_id: format!("span-{run_id}"),
        lane_span_id: format!("span-lane-{run_id}"),
        coordinator_session_id: format!("coordinator-session-{run_id}"),
        routing_policy: "dexterity_registry_normalized".into(),
        context_bundle_id: format!("ctx-{run_id}"),
        event_ledger_stream_id: format!("mlane-stream-{run_id}"),
        artifact_namespace: format!("artifact://model-lane/{run_id}"),
        work_packet_id: Some(cloud_support::WP_ID.into()),
        micro_task_id: Some(cloud_support::MT_ID.into()),
        task_board_id: Some(ROW7_TASK_BOARD.into()),
        owner_session: ROW7_OWNER.into(),
        locus_binding_ref: format!("locus://wp1/row7/{run_id}"),
        role: "subagent-lane".into(),
        backend: None,
        adapter_id: None,
        model_id: Some("model://row7/subagent".into()),
        session_id: format!("session-{run_id}"),
        model_session_id: format!("model-session-{run_id}"),
        extra_capability_token_ids: vec![],
        requested_tool_capability_tokens: vec!["tool-capability://read-context".into()],
        effective_capability_snapshot_ref: None,
        capability_negotiation_ref: None,
        provider_feature_profile_ref: None,
        requested_execution_policy_ref: None,
        effective_execution_policy_ref: None,
        projection_plan_ref: None,
        consent_receipt_ref: None,
        tool_gate_decision_refs: vec!["toolgate://row7/subagent-read-context".into()],
        status: Some(ModelLaneStatus::Ready),
        heartbeat_at_utc: Some("2026-08-30T12:00:00Z".into()),
        lease_expires_at_utc: Some("2026-08-30T12:05:00Z".into()),
        reclaim_after_utc: Some("2026-08-30T12:06:00Z".into()),
        restart_generation: 0,
        cancellation_ref: None,
        reclaim_policy_ref: None,
        terminal_status_mapping_ref: None,
        process_ownership_ref: None,
        no_os_process_reason_ref: None,
        backpressure_ref: None,
        loop_counter_ref: Some(format!("loop-counter://row7/{run_id}")),
        last_runtime_status_ref: Some(format!("runtime-status://row7/{run_id}")),
        last_recovery_event_ref: Some(format!("recovery://row7/{run_id}")),
        startup_failure_code: None,
        startup_failure_ref: None,
        reason_ref: None,
        run_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#run".into()),
        lane_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#lane".into()),
        memory_pack_ref: format!("memory-pack://fems/{run_id}"),
        memory_pack_hash: "a1".repeat(32),
        determinism_mode: "deterministic_replay".into(),
        budget_summary_ref: "budget://row7".into(),
        selected_model_id: None,
        candidate_model_ids: vec!["model://row7/subagent".into()],
        procedural_review_status: "reviewed_by_kernel_builder".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: vec![],
    }
}

/// Counts the starts that the coordinator asks for. A subagent lane asks for none.
struct Row7CountingFactory(std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[async_trait::async_trait]
impl handshake_core::swarm_orchestration::ModelSessionFactory for Row7CountingFactory {
    async fn create(
        &self,
        _request: &handshake_core::swarm_orchestration::SpawnRequest,
    ) -> Result<
        handshake_core::swarm_orchestration::LiveSession,
        handshake_core::swarm_orchestration::SwarmError,
    > {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(handshake_core::swarm_orchestration::SwarmError::FactoryFailed(
            "a subagent lane starts no model session".into(),
        ))
    }
}

/// The stored messages and payload bindings of every run.
async fn row7_message_and_binding_rows(storage: &SurrealStorage) -> [u64; 2] {
    use handshake_core::storage::surreal::RowFilter;
    let inspector = storage.test_inspector();
    let authority = inspector
        .table_selector("model_lane_authority")
        .await
        .expect("lane authority table");
    let mut counts = [0; 2];
    for (count, kind) in counts.iter_mut().zip(["message", "context_artifact"]) {
        let of_kind = RowFilter::FieldEquals {
            field: authority.field("record_kind").expect("record_kind"),
            value: kind.to_owned().into(),
        };
        *count = inspector
            .row_count(&authority, of_kind)
            .await
            .expect("count the stored rows");
    }
    counts
}

#[test]
fn row7_subagent_output_needs_the_receipt_of_its_live_lane() {
    large_stack_support::run_on_large_stack(
        "row7_subagent_output_needs_the_receipt_of_its_live_lane",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        row7_subagent_output_needs_the_receipt_of_its_live_lane_body,
    );
}

async fn row7_subagent_output_needs_the_receipt_of_its_live_lane_body() {
    use handshake_core::process_ledger::{
        LedgerBatcher, LedgerBatcherConfig, NoopOverflowSink, PumpedProcessLedgerDrain,
    };
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneAuthority, ModelLaneStatus, NewModelLaneContextBundleArtifactBinding,
        NewModelLaneMessage,
    };
    use handshake_core::swarm_orchestration::{
        RecordingSwarmSink, RunBudget, SwarmConfig, SwarmCoordinator, SwarmError,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let harness = cloud_support::Harness::create("row7-subagent").await;
    let (ledger, drain) =
        LedgerBatcher::manual_for_tests(LedgerBatcherConfig::default(), Arc::new(NoopOverflowSink))
            .expect("manual process ledger");
    let drain = PumpedProcessLedgerDrain::start(drain);
    let factory_calls = Arc::new(AtomicUsize::new(0));
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(1)),
        Arc::new(Row7CountingFactory(factory_calls.clone())),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    );
    let (run_id, other_run_id) = ("run-row7-subagent", "run-row7-subagent-other");
    let (_, lane, receipt) = harness
        .as_create(async {
            Ok(coordinator
                .launch_operator_subagent_model_lane(row7_subagent_launch(run_id))
                .await)
        })
        .await
        .expect("sign in for the launch")
        .expect("launch the subagent lane");
    let (_, other_lane, other_receipt) = harness
        .as_create(async {
            Ok(coordinator
                .launch_operator_subagent_model_lane(row7_subagent_launch(other_run_id))
                .await)
        })
        .await
        .expect("sign in for the other launch")
        .expect("launch the other subagent lane");
    let output = |stage_id: &str| {
        let payload = row7_routing_output_payload(
            run_id,
            stage_id,
            vec![],
            json!({"schema_id": "hsk.model_lane_routing_proposal@1", "proposal": stage_id}),
        );
        let binding = row7_output_binding(run_id, stage_id, &payload);
        (row7_lane_output_message(run_id, &lane, stage_id, &binding), binding)
    };
    let submit = |receipt, (message, binding): (NewModelLaneMessage, NewModelLaneContextBundleArtifactBinding)| {
        let submitted = coordinator.record_operator_subagent_manager_output(receipt, message, binding);
        harness.as_create(async move { Ok(submitted.await) })
    };

    // Each refused output differs from the accepted one below in the named value alone.
    const NOT_OF_THE_RECEIPT: &str =
        "SubagentManager output does not match its coordinator-issued lane receipt";
    type Change = fn(&mut NewModelLaneMessage, &mut NewModelLaneContextBundleArtifactBinding);
    let other_lane_id = other_lane.lane_id.clone();
    let changes: [(&str, Change, &str); 7] = [
        ("the run of the message", |message, _| message.run_id = "run-row7-subagent-other".into(), NOT_OF_THE_RECEIPT),
        ("the owner of the message", |message, _| message.owner_session = "ANOTHER-OWNER".into(), NOT_OF_THE_RECEIPT),
        ("the run of the binding", |_, binding| binding.run_id = "run-row7-subagent-other".into(), NOT_OF_THE_RECEIPT),
        ("the owner of the binding", |_, binding| binding.owner_session = "ANOTHER-OWNER".into(), NOT_OF_THE_RECEIPT),
        ("the diagnostic payload", |message, _| message.diagnostic_payload = json!("text"),
            "SubagentManager output diagnostic_payload must be an object"),
        ("an operator decision with its reference text", |message, _| {
            message.authority = ModelLaneAuthority::OperatorDecision;
            message.operator_decision_ref = Some("operator-decision://row7/claimed".into());
        }, "SubagentManager output persistence failed: invalid model lane input: ModelLaneMessage authority \
            operator_decision is not allowed for source lane kind subagent"),
        ("a validator verdict with its reference text", |message, _| {
            message.authority = ModelLaneAuthority::ValidatorVerdict;
            message.validator_verdict_ref = Some("validator-verdict://row7/claimed".into());
        }, "SubagentManager output persistence failed: invalid model lane input: ModelLaneMessage authority \
            validator_verdict is not allowed for source lane kind subagent"),
    ];
    let mut refused = Vec::new();
    for (label, change, reason) in changes {
        let (mut message, mut binding) = output("subagent");
        change(&mut message, &mut binding);
        refused.push((label, submit(&receipt, (message, binding)).await, reason));
    }
    let (mut message, binding) = output("subagent");
    message.from_lane_id = other_lane_id;
    refused.push(("the lane", submit(&receipt, (message, binding)).await, NOT_OF_THE_RECEIPT));
    refused.push((
        "the receipt of another lane",
        submit(&other_receipt, output("subagent")).await,
        NOT_OF_THE_RECEIPT,
    ));
    for (label, answer, reason) in refused {
        let answer = answer.expect("sign in for the output");
        assert!(
            matches!(&answer, Err(SwarmError::LedgerFailed(text)) if text == reason),
            "{label}: {answer:?}"
        );
    }
    assert_eq!(row7_message_and_binding_rows(&harness.storage).await, [0, 0]);

    let (message, binding) = output("subagent");
    let stored = submit(&receipt, (message.clone(), binding.clone()))
        .await
        .expect("sign in for the output")
        .expect("store the output of the live lane");
    assert_eq!(stored.from_lane_id, lane.lane_id);
    assert_eq!(stored.payload_ref, binding.artifact_payload_ref);
    let receipt_ref = stored.diagnostic_payload["subagent_manager_receipt_ref"]
        .as_str()
        .expect("the message names the receipt");
    assert!(
        receipt_ref.starts_with(&format!(
            "subagent-manager-receipt://{run_id}/{}/",
            lane.lane_id
        )),
        "{receipt_ref}"
    );
    assert_eq!(row7_message_and_binding_rows(&harness.storage).await, [1, 1]);
    let again = submit(&receipt, (message, binding))
        .await
        .expect("sign in for the retry")
        .expect("the same output again");
    assert_eq!(again, stored, "a retry reads the stored output");
    assert_eq!(row7_message_and_binding_rows(&harness.storage).await, [1, 1]);

    harness
        .as_create(harness.store.record_lane_terminal_status(
            &lane.lane_id,
            ModelLaneStatus::Cancelled,
            "the operator cancelled the subagent",
        ))
        .await
        .expect("cancel the lane");
    let late = submit(&receipt, output("subagent-late"))
        .await
        .expect("sign in for the late output");
    assert!(
        matches!(&late, Err(SwarmError::LedgerFailed(text))
            if text.contains("cannot append ModelLaneMessage for terminal source lane")),
        "{late:?}"
    );
    assert_eq!(row7_message_and_binding_rows(&harness.storage).await, [1, 1]);

    let read = row7_read_operation(&harness).await;
    let replay = read
        .run(harness.store.replay_run(run_id))
        .await
        .expect("replay the subagent run");
    assert_eq!(replay.messages, [stored]);
    assert_eq!(replay.lanes[0].status, ModelLaneStatus::Cancelled);
    assert_eq!(factory_calls.load(Ordering::SeqCst), 0, "no model session was started");
    drop(read);
    drop(coordinator);
    drop(drain);
    harness.close().await;
}
