//! MT-018 mixed ModelLane/CRDT scope, restart, and atomic-denial proof.

mod cloud_model_lane_surreal_support;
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
use handshake_core::storage::surreal::{bootstrap_production_schemas, SurrealStorage};
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneCrdtProposalDecision, ModelLaneCrdtUpdateAppendOutcome, ModelLaneStore,
    NewModelLaneCrdtProposal, NewModelLaneCrdtUpdate,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceAccessContext, ResourceAccessLifecycleRegistry, ResourceScope,
    WorkspaceScopeRef,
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
            handshake_core::flight_recorder::duckdb::DuckDbFlightRecorder::new_in_memory(7)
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
        let mut message = posture.message.clone();
        message.message_id = format!("{}-{dimension}", message.message_id);
        message.idempotency_key = format!("{}-{dimension}", message.idempotency_key);
        assert!(
            harness
                .workspace_create
                .run(denied.record_message(message))
                .await
                .is_err(),
            "{dimension} mismatch must deny before mutation"
        );
    }

    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&harness.scope)
        .expect("complete exact scope");
    let revoked_writer = ModelLaneStore::new(
        harness.storage.clone(),
        ResourceAccessContext::for_exact_reader_with_lifecycle(exact, harness.lifecycle.clone()),
    );
    assert!(revoked_writer
        .crdt_proposal(&posture.proposal.proposal_id)
        .await
        .expect("revoked write context keeps exact read")
        .is_some());
    let mut revoked_message = posture.message.clone();
    revoked_message.message_id.push_str("-revoked");
    revoked_message.idempotency_key.push_str("-revoked");
    assert!(
        harness
            .workspace_create
            .run(revoked_writer.record_message(revoked_message))
            .await
            .is_err(),
        "read-only/revoked context must not regain write authority"
    );

    let incomplete = ResourceScope::new(
        harness.scope.owner_account_id,
        harness.scope.actor_principal_id,
    );
    let incomplete_store = ModelLaneStore::new_scoped(harness.storage.clone(), incomplete);
    assert!(
        incomplete_store
            .crdt_proposal(&posture.proposal.proposal_id)
            .await
            .is_err(),
        "incomplete attribution must fail before querying"
    );
    assert_eq!(
        harness
            .store
            .test_crdt_authority_counts()
            .await
            .expect("verify original watermark after all denials"),
        baseline
    );
    harness.cleanup().await;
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
