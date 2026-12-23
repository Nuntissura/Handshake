mod surreal_test_store_support;
#[path = "swarm_outbox_surreal_tests.rs"]
mod swarm_outbox;
#[path = "user_manual_storage_tests.rs"]
mod manual_storage;
#[path = "mt_loop_control_tests.rs"]
mod mt_loop;
#[path = "kernel_crdt_snapshot_tests.rs"]
mod crdt_snapshot;
#[path = "loom_search_v2_tests.rs"]
mod loom_search;
#[path = "cloud_official_cli_bridge_tests.rs"]
mod official_cli;
#[path = "cloud_model_access_manual_coverage_tests.rs"]
mod cloud_access_manual;
#[path = "loom_graph_search_filters_tests.rs"]
mod loom_graph;
#[path = "process_ledger_writer_tests.rs"]
mod ledger_writer;
#[path = "llm_client_local_routing_tests.rs"]
mod llm_routing;
#[path = "cloud_byok_access_config_leak_tests.rs"]
mod byok_leak;
#[path = "process_runtime_owner_identity_surreal_tests.rs"]
mod runtime_owner;
#[path = "work_profile_provider_ref_tests.rs"]
mod provider_ref;
#[path = "user_manual_freshness_fixture_tests.rs"]
mod manual_freshness;
#[path = "mixed_model_lane_integration_pg_tests.rs"]
mod routing_graph;
#[path = "llm_default_boot_resolution_tests.rs"]
mod llm_boot;
#[path = "surreal_storage_lifecycle_tests.rs"]
mod storage_lifecycle;
#[path = "kernel_crdt_snapshot_surreal_tests.rs"]
mod crdt_account;
#[path = "process_ledger_reclaim_tests.rs"]
mod ledger_reclaim;
#[path = "wp1_console_stream_scope_surreal_tests.rs"]
mod console_scope;
#[path = "wp1_console_stream_sse_tests.rs"]
mod console_sse;
#[path = "surreal_workspace_crud_tests.rs"]
mod workspace_crud;
#[path = "surreal_document_crud_tests.rs"]
mod document_crud;
#[path = "mt152_fems_stage_guard_tests.rs"]
mod fems_guard;
#[path = "process_ledger_tests.rs"]
mod ledger_contract;
#[path = "model_runtime_process_ledger_tests.rs"]
mod model_ledger;
#[path = "cli_bridge_login_quiet_tests.rs"]
mod cli_login;
#[path = "cli_bridge_stream_drop_tests.rs"]
mod cli_stream_drop;
#[path = "cli_pipe_reader_cleanup_tests.rs"]
mod cli_pipe_cleanup;
#[path = "cli_bridge_model_allowlist_tests.rs"]
mod cli_allowlist;
#[path = "model_access_route_tests.rs"]
mod model_access;
#[path = "cloud_official_cli_bridge_live_tests.rs"]
mod cli_live;
#[path = "cloud_local_parity_smoke.rs"]
mod lane_parity;
#[path = "process_reclaim_real_lifecycle_surreal_tests.rs"]
mod reclaim_lifecycle;
#[path = "operator_chat_capture_tests.rs"]
mod chat_capture;
#[path = "knowledge_crdt_lease_recovery_tests.rs"]
mod lease_recovery;
#[path = "mt_cancellation_tests.rs"]
mod mt_cancel;
#[path = "knowledge_crdt_concurrency_tests.rs"]
mod crdt_concurrency;
#[path = "knowledge_crdt_proof_tests.rs"]
mod crdt_proof;
#[path = "knowledge_crdt_proposal_tests.rs"]
mod crdt_proposal;
#[path = "mt_executor_integration_tests.rs"]
mod mt_exec;
#[path = "knowledge_ingestion_hardening_tests.rs"]
mod ingestion_hardening;
#[path = "kernel_session_run_ledger_tests.rs"]
mod session_run_ledger;
#[path = "sandbox_adapter_trait_tests.rs"]
mod sandbox_adapter_trait;
#[path = "windows_native_jail_adapter_tests.rs"]
mod windows_native_jail_adapter;
#[path = "knowledge_ingestion_api_tests.rs"]
mod ingestion_api;
#[path = "knowledge_ingestion_fixture_tests.rs"]
mod ingestion_fixture;
#[path = "knowledge_ingestion_lifecycle_tests.rs"]
mod ingestion_lifecycle;
#[path = "knowledge_ingestion_policy_tests.rs"]
mod ingestion_policy;
#[path = "parallel_swarm_state_recovery_tests.rs"]
mod swarm_recovery;
#[path = "swarm_distillation_trace_tests.rs"]
mod distillation_trace;
#[path = "gvisor_adapter_tests.rs"]
mod gvisor_adapter;
#[path = "knowledge_crdt_bridge_api_tests.rs"]
mod crdt_bridge;
#[path = "loom_block_collection_views_tests.rs"]
mod block_views;
#[path = "loom_canvas_board_tests.rs"]
mod canvas_board;
#[path = "atelier_ckc_media_api_tests.rs"]
mod ckc_media;
#[path = "atelier_loom_projection_api_tests.rs"]
mod atelier_loom_projection;
#[path = "mt016_surreal_loom_search_tests.rs"]
mod mt016_loom_search;
#[path = "atelier_facial_api_tests.rs"]
mod facial_api;
#[path = "micro_task_executor_tests.rs"]
mod micro_task;
#[path = "observability_fr_integration_tests.rs"]
mod fr_events;
#[path = "operator_chat_route_tests.rs"]
mod chat_route;

use handshake_core::storage::surreal::{
    bootstrap_production_schemas, RowFilter, SurrealUserManualKnowledgeStore,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceScope, WorkspaceScopeRef,
};
use serde_json::{json, Value};
use surreal_test_store_support::IsolatedSurrealTestStore;

const ENTITY_KEY: &str = "manual/runtime-recovery";

fn exact_scope(workspace_id: &str) -> ExactResourceScopeAttribution {
    ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::mint(),
        actor_principal_id: ActorPrincipalId::mint(),
        authenticated_session_id: AuthenticatedSessionRef::mint(),
        access_space_id: AccessSpaceRef::mint(),
        workspace_id: WorkspaceScopeRef::new(workspace_id).expect("valid workspace scope"),
    }
}

fn as_resource_scope(scope: &ExactResourceScopeAttribution) -> ResourceScope {
    ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
        .with_session(scope.authenticated_session_id)
        .with_access_space(scope.access_space_id)
        .with_workspace(scope.workspace_id.clone())
}

fn provenance(revision: &str) -> Value {
    json!({
        "source": "user_manual",
        "manual_revision": revision,
        "route": "/usermanual/pages/runtime-recovery"
    })
}

async fn open_fixture() -> (
    IsolatedSurrealTestStore,
    SurrealUserManualKnowledgeStore,
    ExactResourceScopeAttribution,
) {
    let isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("allocate isolated embedded store");
    bootstrap_production_schemas(isolated.storage())
        .await
        .expect("bootstrap production schema composition");
    let store = SurrealUserManualKnowledgeStore::new(isolated.storage().clone());
    let scope = exact_scope("mt022-knowledge-workspace");
    store
        .ensure_workspace_fixture(scope.workspace_id.as_str())
        .await
        .expect("create scoped workspace fixture");
    (isolated, store, scope)
}

async fn durable_counts(store: &SurrealUserManualKnowledgeStore) -> (u64, u64) {
    let inspector = store.storage().test_inspector();
    let entities = inspector
        .table_selector("knowledge_entities")
        .await
        .expect("select knowledge entity table");
    let events = inspector
        .table_selector("kernel_event_ledger")
        .await
        .expect("select canonical event table");
    (
        inspector
            .row_count(&entities, RowFilter::All)
            .await
            .expect("count knowledge entities"),
        inspector
            .row_count(&events, RowFilter::All)
            .await
            .expect("count canonical events"),
    )
}

#[tokio::test]
async fn exact_scope_retry_and_predecessor_chain_survive_shutdown_and_reopen() {
    let (mut isolated, store, scope) = open_fixture().await;
    let namespace = isolated.namespace().to_owned();
    let database = isolated.database().to_owned();
    assert_eq!(store.storage().config().namespace(), namespace);
    assert_eq!(store.storage().config().database(), database);

    let first_a = store
        .upsert_user_manual_page_entity(&scope, ENTITY_KEY, "Runtime recovery A", provenance("A"))
        .await
        .expect("record first A");
    assert!(first_a.changed);
    assert_eq!(first_a.entity.workspace_id, scope.workspace_id.as_str());
    assert_eq!(first_a.entity.detection_provenance, provenance("A"));

    let first_a_retry = store
        .upsert_user_manual_page_entity(&scope, ENTITY_KEY, "Runtime recovery A", provenance("A"))
        .await
        .expect("retry first A");
    assert!(!first_a_retry.changed);
    assert_eq!(first_a_retry.entity, first_a.entity);
    assert_eq!(
        first_a_retry.event_ledger_event_id,
        first_a.event_ledger_event_id
    );

    let b = store
        .upsert_user_manual_page_entity(&scope, ENTITY_KEY, "Runtime recovery B", provenance("B"))
        .await
        .expect("record B after A");
    assert!(b.changed);
    assert_eq!(b.entity.entity_id, first_a.entity.entity_id);
    assert_eq!(b.entity.detection_provenance, provenance("B"));
    assert_ne!(b.event_ledger_event_id, first_a.event_ledger_event_id);

    let second_a = store
        .upsert_user_manual_page_entity(&scope, ENTITY_KEY, "Runtime recovery A", provenance("A"))
        .await
        .expect("record predecessor-bound second A");
    assert!(second_a.changed);
    assert_eq!(second_a.entity.entity_id, first_a.entity.entity_id);
    assert_eq!(second_a.entity.detection_provenance, provenance("A"));
    assert_ne!(
        second_a.event_ledger_event_id,
        first_a.event_ledger_event_id
    );
    assert_ne!(second_a.event_ledger_event_id, b.event_ledger_event_id);

    drop(store);
    isolated
        .reopen()
        .await
        .expect("reopen exact allocated scope");
    let reopened_storage = isolated.storage().clone();
    assert_eq!(isolated.namespace(), namespace);
    assert_eq!(isolated.database(), database);
    assert_eq!(reopened_storage.config().namespace(), namespace);
    assert_eq!(reopened_storage.config().database(), database);
    let reopened = SurrealUserManualKnowledgeStore::new(reopened_storage);

    let persisted = reopened
        .get_user_manual_page_entity_by_identity(&scope, ENTITY_KEY)
        .await
        .expect("read persisted entity")
        .expect("entity survived restart");
    assert_eq!(persisted.entity, second_a.entity);
    assert_eq!(persisted.entity.detection_provenance, provenance("A"));
    assert_eq!(
        persisted.event_ledger_event_id,
        second_a.event_ledger_event_id
    );

    let retry_after_reopen = reopened
        .upsert_user_manual_page_entity(&scope, ENTITY_KEY, "Runtime recovery A", provenance("A"))
        .await
        .expect("retry after reopen");
    assert!(!retry_after_reopen.changed);
    assert_eq!(retry_after_reopen.entity, second_a.entity);
    assert_eq!(
        retry_after_reopen.event_ledger_event_id,
        second_a.event_ledger_event_id
    );

    drop(reopened);
    isolated.cleanup().await.expect("clean exact test scope");
}

#[tokio::test]
async fn each_scope_dimension_mismatch_and_mixed_or_incomplete_scope_fail_closed() {
    let (mut isolated, store, scope) = open_fixture().await;
    let created = store
        .upsert_user_manual_page_entity(
            &scope,
            ENTITY_KEY,
            "Runtime recovery",
            provenance("scope-baseline"),
        )
        .await
        .expect("record baseline entity");

    let mut owner_mismatch = scope.clone();
    owner_mismatch.owner_account_id = OwnerAccountId::mint();
    let mut actor_mismatch = scope.clone();
    actor_mismatch.actor_principal_id = ActorPrincipalId::mint();
    let mut session_mismatch = scope.clone();
    session_mismatch.authenticated_session_id = AuthenticatedSessionRef::mint();
    let mut access_mismatch = scope.clone();
    access_mismatch.access_space_id = AccessSpaceRef::mint();
    let mut workspace_mismatch = scope.clone();
    workspace_mismatch.workspace_id =
        WorkspaceScopeRef::new("mt022-other-workspace").expect("valid alternate workspace");

    for (dimension, denied_scope) in [
        ("owner_account_id", owner_mismatch),
        ("actor_principal_id", actor_mismatch),
        ("authenticated_session_id", session_mismatch),
        ("access_space_id", access_mismatch),
        ("workspace_id", workspace_mismatch),
    ] {
        let denied = store
            .get_user_manual_page_entity_by_identity(&denied_scope, ENTITY_KEY)
            .await
            .unwrap_or_else(|error| {
                panic!("{dimension} mismatch query failed unexpectedly: {error}")
            });
        assert!(denied.is_none(), "{dimension} mismatch leaked the entity");
    }

    let source = as_resource_scope(&scope);
    let mut mixed = source.clone();
    mixed.authenticated_session = Some(AuthenticatedSessionRef::mint());
    let mixed_error =
        ResourceScope::derive_from_sources([&source, &mixed], scope.actor_principal_id)
            .expect_err("mixed source attribution must not derive a wider scope");
    assert!(mixed_error.to_string().contains("session"));

    for incomplete in [
        ResourceScope::new(scope.owner_account_id, scope.actor_principal_id),
        ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
            .with_session(scope.authenticated_session_id),
        ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
            .with_session(scope.authenticated_session_id)
            .with_access_space(scope.access_space_id),
    ] {
        ExactResourceScopeAttribution::try_from_resource_scope(&incomplete)
            .expect_err("incomplete scope must not become durable attribution");
    }

    let unchanged = store
        .get_user_manual_page_entity_by_identity(&scope, ENTITY_KEY)
        .await
        .expect("read baseline after denials")
        .expect("baseline remains visible to exact scope");
    assert_eq!(unchanged.entity, created.entity);
    assert_eq!(
        unchanged.event_ledger_event_id,
        created.event_ledger_event_id
    );

    drop(store);
    isolated.cleanup().await.expect("clean exact test scope");
}

#[tokio::test]
async fn orphan_receipt_blocks_entity_mutation_without_disclosure() {
    let (mut isolated, store, scope) = open_fixture().await;
    let orphan_event_id = store
        .insert_orphan_receipt_fixture(&scope, ENTITY_KEY, "Runtime recovery", provenance("orphan"))
        .await
        .expect("insert controlled orphan receipt");
    assert!(!orphan_event_id.is_empty());

    for attempt in 0..2 {
        let error = store
            .upsert_user_manual_page_entity(
                &scope,
                ENTITY_KEY,
                "Runtime recovery",
                provenance("orphan"),
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("receipt exists without its entity mutation"),
            "attempt {attempt} returned the wrong fail-closed error: {error}"
        );
        assert!(
            store
                .get_user_manual_page_entity_by_identity(&scope, ENTITY_KEY)
                .await
                .expect("read after denied orphan mutation")
                .is_none(),
            "attempt {attempt} materialized or disclosed an entity"
        );
    }

    drop(store);
    isolated.cleanup().await.expect("clean exact test scope");
}

#[tokio::test]
async fn stale_predecessor_race_rejects_changed_and_identical_targets_without_mutation() {
    let (mut isolated, store, scope) = open_fixture().await;
    let first = store
        .upsert_user_manual_page_entity(&scope, ENTITY_KEY, "Runtime recovery A", provenance("A"))
        .await
        .expect("record predecessor A");
    let current = store
        .upsert_user_manual_page_entity(&scope, ENTITY_KEY, "Runtime recovery B", provenance("B"))
        .await
        .expect("advance canonical predecessor to B");
    let before = durable_counts(&store).await;

    for (display_name, target) in [
        ("Runtime recovery C", provenance("C")),
        ("Runtime recovery B", provenance("B")),
    ] {
        let error = store
            .upsert_user_manual_page_entity_with_expected_predecessor(
                &scope,
                ENTITY_KEY,
                display_name,
                target,
                Some(&first.event_ledger_event_id),
            )
            .await
            .expect_err("stale predecessor must fail even for an otherwise identical retry");
        assert!(error.to_string().contains("predecessor changed"));
        assert!(!error
            .to_string()
            .contains(first.event_ledger_event_id.as_str()));
        assert_eq!(durable_counts(&store).await, before);
    }

    let persisted = store
        .get_user_manual_page_entity_by_identity(&scope, ENTITY_KEY)
        .await
        .expect("read canonical entity after stale denials")
        .expect("canonical entity remains present");
    assert_eq!(persisted.entity, current.entity);
    assert_eq!(
        persisted.event_ledger_event_id,
        current.event_ledger_event_id
    );

    let exact_retry = store
        .upsert_user_manual_page_entity_with_expected_predecessor(
            &scope,
            ENTITY_KEY,
            "Runtime recovery B",
            provenance("B"),
            Some(&current.event_ledger_event_id),
        )
        .await
        .expect("current predecessor permits identical retry");
    assert!(!exact_retry.changed);
    assert_eq!(
        exact_retry.event_ledger_event_id,
        current.event_ledger_event_id
    );
    assert_eq!(durable_counts(&store).await, before);

    drop(store);
    isolated.cleanup().await.expect("clean exact test scope");
}

#[tokio::test]
async fn ambiguous_or_mismatched_citations_fail_closed_without_mutation_or_leakage() {
    let (mut isolated, store, scope) = open_fixture().await;
    let primary = store
        .upsert_user_manual_page_entity(
            &scope,
            ENTITY_KEY,
            "Runtime recovery",
            provenance("primary"),
        )
        .await
        .expect("record primary citation target");
    let other_key = "manual/runtime-diagnostics";
    let secondary = store
        .upsert_user_manual_page_entity(
            &scope,
            other_key,
            "Runtime diagnostics",
            provenance("secondary"),
        )
        .await
        .expect("record independent citation target");

    let resolved = store
        .resolve_user_manual_page_entity_citation(
            &scope,
            &[ENTITY_KEY],
            &[&primary.event_ledger_event_id],
        )
        .await
        .expect("one exact entity and canonical receipt resolve");
    assert_eq!(resolved.entity, primary.entity);
    let before = durable_counts(&store).await;

    let errors = [
        store
            .resolve_user_manual_page_entity_citation(
                &scope,
                &[ENTITY_KEY, other_key],
                &[&primary.event_ledger_event_id],
            )
            .await
            .expect_err("multiple entity candidates must be ambiguous"),
        store
            .resolve_user_manual_page_entity_citation(
                &scope,
                &[ENTITY_KEY],
                &[
                    &primary.event_ledger_event_id,
                    &secondary.event_ledger_event_id,
                ],
            )
            .await
            .expect_err("multiple receipt candidates must be ambiguous"),
        store
            .resolve_user_manual_page_entity_citation(
                &scope,
                &[ENTITY_KEY],
                &[&secondary.event_ledger_event_id],
            )
            .await
            .expect_err("foreign canonical receipt must not bind to the primary entity"),
        store
            .resolve_user_manual_page_entity_citation(&scope, &[], &[])
            .await
            .expect_err("incomplete citation must fail closed"),
    ];
    for error in errors {
        let message = error.to_string();
        assert!(
            message.contains("ambiguous")
                || message.contains("requires one")
                || message.contains("does not match")
        );
        assert!(!message.contains(ENTITY_KEY));
        assert!(!message.contains(other_key));
        assert!(!message.contains(primary.event_ledger_event_id.as_str()));
        assert!(!message.contains(secondary.event_ledger_event_id.as_str()));
        assert_eq!(durable_counts(&store).await, before);
    }

    let canonical = store
        .get_user_manual_page_entity_by_identity(&scope, ENTITY_KEY)
        .await
        .expect("read primary after citation denials")
        .expect("primary remains present");
    assert_eq!(canonical.entity, primary.entity);
    assert_eq!(
        canonical.event_ledger_event_id,
        primary.event_ledger_event_id
    );

    drop(store);
    isolated.cleanup().await.expect("clean exact test scope");
}

#[tokio::test]
async fn mismatched_canonical_receipt_fails_closed_after_legitimate_entity_creation() {
    let (mut isolated, store, scope) = open_fixture().await;
    let created = store
        .upsert_user_manual_page_entity(
            &scope,
            ENTITY_KEY,
            "Runtime recovery",
            provenance("canonical-receipt"),
        )
        .await
        .expect("create legitimate entity and canonical receipt atomically");
    let before = durable_counts(&store).await;
    let mismatched_event_id = store
        .mismatch_canonical_receipt_fixture(&scope, ENTITY_KEY, "Tampered receipt display name")
        .await
        .expect("apply bounded negative receipt corruption");
    assert_eq!(mismatched_event_id, created.event_ledger_event_id);
    assert_eq!(durable_counts(&store).await, before);

    for error in [
        store
            .get_user_manual_page_entity_by_identity(&scope, ENTITY_KEY)
            .await
            .expect_err("mismatched canonical receipt must block direct read"),
        store
            .resolve_user_manual_page_entity_citation(
                &scope,
                &[ENTITY_KEY],
                &[&created.event_ledger_event_id],
            )
            .await
            .expect_err("mismatched canonical receipt must block citation resolution"),
    ] {
        let message = error.to_string();
        assert!(message.contains("inconsistent receipt evidence"));
        assert!(!message.contains(ENTITY_KEY));
        assert!(!message.contains(created.event_ledger_event_id.as_str()));
        assert_eq!(durable_counts(&store).await, before);
    }

    drop(store);
    isolated.cleanup().await.expect("clean exact test scope");
}

#[tokio::test]
async fn same_workspace_manual_entity_collision_is_denied_without_disclosure() {
    use handshake_core::storage::StorageError;

    let (mut isolated, store, owner_scope) = open_fixture().await;
    let original = store
        .upsert_user_manual_page_entity(
            &owner_scope,
            ENTITY_KEY,
            "Owner's runtime recovery",
            provenance("owner"),
        )
        .await
        .expect("create the owner entity and its receipt");
    assert!(original.changed);
    let mut other_scope = owner_scope.clone();
    other_scope.authenticated_session_id = AuthenticatedSessionRef::mint();
    let counts_before = durable_counts(&store).await;

    let attempt = {
        let inspector = store.storage().test_inspector();
        let ledger = inspector
            .table_selector("kernel_event_ledger")
            .await
            .expect("select canonical event table");
        let receipt_fields = [
            ledger.field("payload").expect("select receipt payload"),
            ledger
                .field("payload_hash")
                .expect("select receipt payload hash"),
        ];
        let read_receipt = || {
            inspector.project(
                &ledger,
                &receipt_fields,
                RowFilter::IdEquals(original.event_ledger_event_id.clone()),
            )
        };
        let receipt_before = read_receipt().await.expect("read the owner's receipt");
        assert_eq!(receipt_before.len(), 1, "the owner's receipt must exist");

        let attempt = store
            .upsert_user_manual_page_entity(
                &other_scope,
                ENTITY_KEY,
                "Other session's runtime recovery",
                provenance("other-session"),
            )
            .await;

        assert_eq!(durable_counts(&store).await, counts_before);
        let persisted = store
            .get_user_manual_page_entity_by_identity(&owner_scope, ENTITY_KEY)
            .await
            .expect("read the owner entity after the collision")
            .expect("the owner entity remains visible to its exact scope");
        assert_eq!(persisted.entity, original.entity);
        assert_eq!(
            persisted.event_ledger_event_id,
            original.event_ledger_event_id
        );
        assert_eq!(
            read_receipt()
                .await
                .expect("read the receipt after the collision"),
            receipt_before
        );
        assert!(store
            .get_user_manual_page_entity_by_identity(&other_scope, ENTITY_KEY)
            .await
            .expect("read the entity from the other exact scope")
            .is_none());

        attempt
    };
    drop(store);
    isolated.cleanup().await.expect("clean exact test scope");

    let denial = attempt.expect_err("the competing session must be denied");
    let message = denial.to_string();
    let owner_session = owner_scope.authenticated_session_id.to_string();
    assert!(
        ![
            original.entity.entity_id.as_str(),
            original.entity.display_name.as_str(),
            original.event_ledger_event_id.as_str(),
            owner_session.as_str(),
            ENTITY_KEY,
        ]
        .into_iter()
        .any(|protected| message.contains(protected)),
        "the collision denial disclosed the owner entity, session, or receipt"
    );
    assert!(
        matches!(denial, StorageError::Conflict(_)),
        "the collision must return a typed storage conflict"
    );
}
