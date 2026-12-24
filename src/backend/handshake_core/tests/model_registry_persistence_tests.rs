//! Embedded-SurrealDB behavioral proof for the exact-scope ModelRuntime registry.
//!
//! The suite uses one cloned product-store handle and canonical
//! `kernel_event_ledger` receipts. It tests behavior rather than mechanisms
//! belonging to another database engine.

#[path = "account_session_support/mod.rs"]
mod account_session_support;
#[path = "large_stack_support/mod.rs"]
#[allow(dead_code)]
mod large_stack_support;

use std::{path::PathBuf, sync::{Arc, Mutex}};
use account_session_support::{NativeBindingEnv, OwnerSession, NATIVE_BINDING_ENV_LOCK};
use large_stack_support::{run_on_large_stack, Flavor};
use handshake_core::{AccountBootstrapState, capabilities::CapabilityRegistry};
use handshake_core::storage::surreal::SurrealDatabase;
use handshake_core::test_harness::model_runtime_selection::{
    with_issued_registry_initializer, with_issued_registry_selection_update, with_issued_registry_lifecycle_counterfactual,
};

use chrono::Utc;
use handshake_core::{
    kernel::KernelActor,
    model_runtime::{
        BaseModelTag, ExplicitModelRuntimeRebind, ModelCapabilities, ModelId, ModelRegistration,
        ModelRegistryLifecycleState, ModelRegistryPersistenceError, ModelRegistryStore,
        ModelRuntimeRole, ModelRuntimeSelection, ModelRuntimeSelectionPurpose, OperatorId,
        ProviderKind, RoleBoundModelRegistration, RuntimeBinding,
        MODEL_RUNTIME_CAPABILITIES_SCHEMA_ID, MODEL_RUNTIME_REGISTRY_SCHEMA_ID,
    },
    storage::surreal::{
        bootstrap_loom_search_schema, bootstrap_production_schemas,
        local_accounts::password_verifier,
        SurrealStorage, SurrealStorageConfig, DEFAULT_SHUTDOWN_WAIT,
    },
    swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
        OwnerAccountId, WorkspaceScopeRef,
    },
};
use tempfile::TempDir;

fn exact_scope(workspace: &str) -> ExactResourceScopeAttribution {
    ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::mint(),
        actor_principal_id: ActorPrincipalId::mint(),
        authenticated_session_id: AuthenticatedSessionRef::mint(),
        access_space_id: AccessSpaceRef::mint(),
        workspace_id: WorkspaceScopeRef::new(workspace).expect("valid workspace id"),
    }
}

fn with_workspace(
    source: &ExactResourceScopeAttribution,
    workspace: &str,
) -> ExactResourceScopeAttribution {
    ExactResourceScopeAttribution {
        owner_account_id: source.owner_account_id,
        actor_principal_id: source.actor_principal_id,
        authenticated_session_id: source.authenticated_session_id,
        access_space_id: source.access_space_id,
        workspace_id: WorkspaceScopeRef::new(workspace).expect("valid workspace id"),
    }
}

fn capabilities(role: ModelRuntimeRole, binding: RuntimeBinding) -> ModelCapabilities {
    ModelCapabilities {
        supports_lora: role == ModelRuntimeRole::Completion,
        supports_activation_steering: role == ModelRuntimeRole::Completion
            && binding == RuntimeBinding::Candle,
        supports_embedding: role == ModelRuntimeRole::Embedding,
        embedding_dimension: (role == ModelRuntimeRole::Embedding).then_some(768),
        ..ModelCapabilities::default()
    }
}

fn registration(
    artifact_byte: u8,
    role: ModelRuntimeRole,
    binding: RuntimeBinding,
    label: &str,
) -> RoleBoundModelRegistration {
    let registration = ModelRegistration {
        model_id: ModelId::new_v7(),
        artifact_path: PathBuf::from(format!("fixtures/models/{label}.safetensors")),
        sha256: [artifact_byte; 32],
        runtime_binding: binding,
        declared_capabilities: capabilities(role, binding),
        base_model_tag: BaseModelTag::new(label),
        registered_at_utc: Utc::now(),
        registered_by: OperatorId::new("model-registry-surreal-proof"),
        provider: ProviderKind::Local,
    };
    match role {
        ModelRuntimeRole::Completion => RoleBoundModelRegistration::completion(registration),
        ModelRuntimeRole::Embedding => RoleBoundModelRegistration::embedding(registration),
    }
}

fn selection(registration: &RoleBoundModelRegistration) -> ModelRuntimeSelection {
    ModelRuntimeSelection {
        artifact_sha256: registration.registration.sha256,
        runtime_binding: registration.registration.runtime_binding,
        runtime_role: registration.runtime_role,
        declared_capabilities: registration.registration.declared_capabilities.clone(),
        provider: registration.registration.provider,
    }
}

#[derive(Clone)]
struct PreparedAuthority {
    template: ExactResourceScopeAttribution,
    exact: ExactResourceScopeAttribution,
    account: OwnerSession,
}

struct IssuedAuthoritySet {
    prepared: Mutex<Vec<PreparedAuthority>>,
    binding: NativeBindingEnv,
    _binding_guard: tokio::sync::MutexGuard<'static, ()>,
}

#[derive(Clone)]
struct IssuedRegistryStore {
    inner: ModelRegistryStore,
    bootstrap: AccountBootstrapState,
    authority: Arc<IssuedAuthoritySet>,
}

impl std::ops::Deref for IssuedRegistryStore {
    type Target = ModelRegistryStore;
    fn deref(&self) -> &Self::Target { &self.inner }
}

impl IssuedRegistryStore {
    fn account(&self, scope: &ExactResourceScopeAttribution) -> OwnerSession {
        self.authority.prepared.lock().expect("prepared authority lock").iter()
            .find(|prepared| &prepared.exact == scope)
            .expect("scope must come from issued prepare_scope").account.clone()
    }

    async fn persist_role_bound_boot_set_and_read_back(
        &self, scope: &ExactResourceScopeAttribution, rows: &[RoleBoundModelRegistration],
    ) -> Result<Vec<handshake_core::model_runtime::PersistedModelRegistration>, ModelRegistryPersistenceError> {
        let account = self.account(scope);
        with_issued_registry_initializer(&self.bootstrap, &account.headers(), scope,
            self.inner.persist_role_bound_boot_set_and_read_back(scope, rows),
        ).await.map_err(|_| ModelRegistryPersistenceError::Audit("issued registry Create denied".into()))?
    }

    async fn ensure_active_defaults(
        &self, scope: &ExactResourceScopeAttribution,
        candidates: &[(ModelRuntimeSelectionPurpose, [u8; 32])],
    ) -> Result<Vec<handshake_core::model_runtime::PersistedActiveModelSelection>, ModelRegistryPersistenceError> {
        let account = self.account(scope);
        with_issued_registry_initializer(&self.bootstrap, &account.headers(), scope,
            self.inner.ensure_active_defaults(scope, candidates),
        ).await.map_err(|_| ModelRegistryPersistenceError::Audit("issued registry default Create denied".into()))?
    }

    async fn select_active_model(
        &self, scope: &ExactResourceScopeAttribution, purpose: ModelRuntimeSelectionPurpose,
        target: [u8; 32], revision: u64, actor: KernelActor, reason: &str,
    ) -> Result<handshake_core::model_runtime::PersistedActiveModelSelection, ModelRegistryPersistenceError> {
        let account = self.account(scope);
        with_issued_registry_selection_update(&self.bootstrap, &account.headers(), scope,
            self.inner.select_active_model(scope, purpose, target, revision, actor, reason),
        ).await.map_err(|_| ModelRegistryPersistenceError::Audit("issued registry CAS Update denied".into()))?
    }

    async fn rebind_selection_for_tests(
        &self, scope: &ExactResourceScopeAttribution, target: &ModelRuntimeSelection,
        request: ExplicitModelRuntimeRebind,
    ) -> Result<handshake_core::model_runtime::PersistedModelRegistration, ModelRegistryPersistenceError> {
        let account = self.account(scope);
        with_issued_registry_selection_update(&self.bootstrap, &account.headers(), scope,
            self.inner.rebind_selection_for_tests(scope, target, request),
        ).await.map_err(|_| ModelRegistryPersistenceError::Audit("issued registry rebind Update denied".into()))?
    }

    async fn recover_configured_selection(
        &self, scope: &ExactResourceScopeAttribution, configured: &ModelRuntimeSelection,
    ) -> Result<Option<handshake_core::model_runtime::PersistedModelRegistration>, ModelRegistryPersistenceError> {
        let account = self.account(scope);
        with_issued_registry_lifecycle_counterfactual(&self.bootstrap, &account.headers(), scope,
            self.inner.recover_configured_selection(scope, configured),
        ).await.map_err(|_| ModelRegistryPersistenceError::Audit("issued registry recovery Read denied".into()))?
    }

    async fn recover_configured_runtime_binding_set(
        &self, scope: &ExactResourceScopeAttribution, configured: &[ModelRuntimeSelection],
    ) -> Result<Vec<Option<handshake_core::model_runtime::PersistedModelRegistration>>, ModelRegistryPersistenceError> {
        let account = self.account(scope);
        with_issued_registry_lifecycle_counterfactual(&self.bootstrap, &account.headers(), scope,
            self.inner.recover_configured_runtime_binding_set(scope, configured),
        ).await.map_err(|_| ModelRegistryPersistenceError::Audit("issued registry binding recovery Read denied".into()))?
    }
    async fn set_registration_lifecycle_for_tests(
        &self, scope: &ExactResourceScopeAttribution, artifact_sha256: &[u8; 32],
        state: ModelRegistryLifecycleState,
    ) -> Result<(), ModelRegistryPersistenceError> {
        let account = self.account(scope);
        with_issued_registry_lifecycle_counterfactual(&self.bootstrap, &account.headers(), scope,
            self.inner.set_registration_lifecycle_for_tests(scope, artifact_sha256, state),
        ).await.map_err(|_| ModelRegistryPersistenceError::Audit("issued lifecycle counterfactual Read denied".into()))?
    }
    async fn inject_orphan_initial_receipt_for_tests(
        &self, scope: &ExactResourceScopeAttribution, row: &RoleBoundModelRegistration,
    ) -> Result<String, ModelRegistryPersistenceError> {
        let account = self.account(scope);
        with_issued_registry_initializer(&self.bootstrap, &account.headers(), scope,
            self.inner.inject_orphan_initial_receipt_for_tests(scope, row),
        ).await.map_err(|_| ModelRegistryPersistenceError::Audit("issued orphan receipt Create denied".into()))?
    }
}

async fn open_store(config: SurrealStorageConfig) -> (SurrealStorage, IssuedRegistryStore) {
    let guard = NATIVE_BINDING_ENV_LOCK.lock().await;
    let authority = Arc::new(IssuedAuthoritySet {
        prepared: Mutex::new(Vec::new()), binding: NativeBindingEnv::install(), _binding_guard: guard,
    });
    open_store_with_authority(config, authority).await
}

async fn open_store_with_authority(
    config: SurrealStorageConfig, authority: Arc<IssuedAuthoritySet>,
) -> (SurrealStorage, IssuedRegistryStore) {
    let storage = SurrealStorage::open(config).await.expect("open embedded SurrealDB registry authority");
    // The same composition as the product. The read permission of `kernel_event_ledger` names tables of
    // other modules (for example `palmistry_watcher_custodian`), so the registry schema alone is not enough.
    bootstrap_production_schemas(&storage).await.expect("bootstrap the production schemas");
    let bootstrap = AccountBootstrapState::new(
        Arc::new(SurrealDatabase::new(storage.clone())), storage.clone(), Arc::new(CapabilityRegistry::new()),
    );
    (storage.clone(), IssuedRegistryStore { inner: ModelRegistryStore::new(storage), bootstrap, authority })
}

// Template IDs only retain the original test's identity/workspace grouping. They are never
// request authority: every product scope below comes from an issued session and owned workspace.
async fn prepare_scope(
    store: &IssuedRegistryStore, template: &ExactResourceScopeAttribution,
) -> ExactResourceScopeAttribution {
    let existing = store.authority.prepared.lock().expect("prepared authority lock").iter()
        .find(|prepared| prepared.template.owner_account_id == template.owner_account_id
            && prepared.template.actor_principal_id == template.actor_principal_id
            && prepared.template.authenticated_session_id == template.authenticated_session_id
            && prepared.template.access_space_id == template.access_space_id)
        .map(|prepared| prepared.account.clone());
    let account = match existing {
        Some(account) => account,
        None => OwnerSession::provision(store.storage(), store.authority.binding.token()).await,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("workspace fixture listener");
    let base = format!("http://{}", listener.local_addr().expect("workspace fixture address"));
    let router = handshake_core::api::workspaces::bootstrap_routes(store.bootstrap.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.expect("workspace fixture server"); });
    let response = account.client().post(format!("{base}/workspaces"))
        .json(&serde_json::json!({"name": template.workspace_id.as_str()}))
        .send().await.expect("issued workspace creation");
    let status = response.status();
    let body: serde_json::Value = response.json().await.expect("workspace creation body");
    server.abort();
    let _ = server.await;
    assert_eq!(status, reqwest::StatusCode::CREATED, "{body}");
    let parse = |value: &str| uuid::Uuid::parse_str(value).expect("issued identifier UUID");
    let exact = ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::from_uuid(parse(&account.account_id)),
        actor_principal_id: ActorPrincipalId::from_uuid(parse(&account.principal_id)),
        authenticated_session_id: AuthenticatedSessionRef::from_uuid(parse(&account.session_id)),
        access_space_id: AccessSpaceRef::from_uuid(parse(&account.access_space_id)),
        workspace_id: WorkspaceScopeRef::new(body["id"].as_str().expect("issued workspace id")).expect("valid issued workspace"),
    };
    store.authority.prepared.lock().expect("prepared authority lock").push(PreparedAuthority {
        template: template.clone(), exact: exact.clone(), account,
    });
    exact
}
#[test]
fn loom_schema_does_not_redefine_canonical_model_registry_authority() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let loom =
        std::fs::read_to_string(manifest.join("src/storage/surreal/loom_search_schema.surql"))
            .expect("read Loom extension schema");
    let canonical =
        std::fs::read_to_string(manifest.join("src/storage/surreal/model_registry_schema.surql"))
            .expect("read canonical model registry schema");

    assert!(!loom.contains("DEFINE TABLE OVERWRITE model_runtime_registry"));
    assert!(!loom.contains(" ON TABLE model_runtime_registry "));
    assert!(canonical.contains("DEFINE TABLE OVERWRITE model_runtime_registry"));
    assert!(canonical.contains("DEFINE TABLE OVERWRITE model_runtime_active_selection"));
}

#[test]
fn registry_schema_survives_loom_bootstrap_after_canonical_registry() {
    run_on_large_stack("registry_schema_survives_loom_bootstrap_after_canonical_registry", Flavor::CurrentThread, registry_schema_survives_loom_bootstrap_after_canonical_registry_body);
}

async fn registry_schema_survives_loom_bootstrap_after_canonical_registry_body() {
    let temp = TempDir::new().expect("tempdir");
    let namespace = format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", uuid::Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (storage, store) = open_store(config).await;
    bootstrap_loom_search_schema(&storage)
        .await
        .expect("bootstrap Loom-owned extensions after canonical registry");
    let scope = exact_scope("WS-MODEL-REGISTRY-SCHEMA");
    let scope = prepare_scope(&store, &scope).await;
    let rows = store
        .persist_role_bound_boot_set_and_read_back(
            &scope,
            &[
                registration(
                    0x10,
                    ModelRuntimeRole::Completion,
                    RuntimeBinding::Candle,
                    "schema-completion",
                ),
                registration(
                    0x11,
                    ModelRuntimeRole::Embedding,
                    RuntimeBinding::Candle,
                    "schema-embedding",
                ),
            ],
        )
        .await
        .expect("Loom bootstrap must not narrow registry authority");
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|row| row.runtime_role == ModelRuntimeRole::Completion));
    assert!(rows
        .iter()
        .any(|row| row.runtime_role == ModelRuntimeRole::Embedding));
}

#[test]
fn registry_restart_recovers_configured_set_defaults_and_stable_receipts() {
    run_on_large_stack("registry_restart_recovers_configured_set_defaults_and_stable_receipts", Flavor::CurrentThread, registry_restart_recovers_configured_set_defaults_and_stable_receipts_body);
}

async fn registry_restart_recovers_configured_set_defaults_and_stable_receipts_body() {
    let temp = TempDir::new().expect("tempdir");
    let namespace = format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", uuid::Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let scope = exact_scope("WS-MODEL-REGISTRY-RESTART");
    let (storage, store) = open_store(config.clone()).await;
    let scope = prepare_scope(&store, &scope).await;
    let completion = registration(
        0x20,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "restart-completion",
    );
    let embedding = registration(
        0x21,
        ModelRuntimeRole::Embedding,
        RuntimeBinding::Candle,
        "restart-embedding",
    );
    let configured = [selection(&completion), selection(&embedding)];
    let first = store
        .persist_role_bound_boot_set_and_read_back(&scope, &[completion.clone(), embedding.clone()])
        .await
        .expect("persist boot set");
    store
        .ensure_active_defaults(
            &scope,
            &[
                (
                    ModelRuntimeSelectionPurpose::ApplicationDefault,
                    completion.registration.sha256,
                ),
                (
                    ModelRuntimeSelectionPurpose::EmbeddingsDefault,
                    embedding.registration.sha256,
                ),
            ],
        )
        .await
        .expect("persist active defaults");
    let receipt_ids = first
        .iter()
        .map(|row| row.selection_updated_event_id.clone())
        .collect::<Vec<_>>();

    storage.shutdown().await.expect("close embedded store");
    let issued_authority = store.authority.clone();
    drop(store);
    let (_reopened, reopened_store) = open_store_with_authority(config, issued_authority).await;
    let recovered = reopened_store
        .recover_configured_runtime_binding_set(&scope, &configured)
        .await
        .expect("recover configured set after restart");
    assert_eq!(recovered.len(), 2);
    for (index, recovered) in recovered.into_iter().enumerate() {
        let recovered = recovered.expect("configured row survives restart");
        assert_eq!(recovered.schema_id, MODEL_RUNTIME_REGISTRY_SCHEMA_ID);
        assert_eq!(
            recovered.capabilities_schema_id,
            MODEL_RUNTIME_CAPABILITIES_SCHEMA_ID
        );
        assert_eq!(recovered.selection_revision, 1);
        assert_eq!(recovered.selection_updated_event_id, receipt_ids[index]);
    }
    let defaults = reopened_store
        .list_active_selections(&scope)
        .await
        .expect("recover defaults");
    assert_eq!(defaults.len(), 2);
    assert!(defaults.iter().all(|row| row.selection_revision == 1));
}

#[test]
fn exact_scope_and_runtime_role_never_widen() {
    run_on_large_stack("exact_scope_and_runtime_role_never_widen", Flavor::CurrentThread, exact_scope_and_runtime_role_never_widen_body);
}

async fn exact_scope_and_runtime_role_never_widen_body() {
    let temp = TempDir::new().expect("tempdir");
    let namespace = format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", uuid::Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (_storage, store) = open_store(config).await;
    let owner_scope = exact_scope("WS-MODEL-REGISTRY-OWNER");
    let foreign_scope = with_workspace(&owner_scope, "WS-MODEL-REGISTRY-FOREIGN");
    let owner_scope = prepare_scope(&store, &owner_scope).await;
    let foreign_scope = prepare_scope(&store, &foreign_scope).await;
    let completion = registration(
        0x30,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "scope-completion",
    );
    let embedding = registration(
        0x31,
        ModelRuntimeRole::Embedding,
        RuntimeBinding::Candle,
        "scope-embedding",
    );
    store
        .persist_role_bound_boot_set_and_read_back(&owner_scope, &[completion.clone(), embedding])
        .await
        .expect("persist owner rows");
    assert!(store
        .load_by_artifact_sha256(&foreign_scope, &completion.registration.sha256)
        .await
        .expect("foreign read is a closed absence")
        .is_none());

    let foreign = store
        .persist_role_bound_boot_set_and_read_back(
            &foreign_scope,
            &[registration(
                0x30,
                ModelRuntimeRole::Completion,
                RuntimeBinding::Candle,
                "foreign-same-hash",
            )],
        )
        .await
        .expect("same artifact is isolated by exact scope");
    let owner = store
        .load_by_artifact_sha256(&owner_scope, &completion.registration.sha256)
        .await
        .expect("owner read")
        .expect("owner row");
    assert_ne!(owner.registry_row_id, foreign[0].registry_row_id);
    assert!(store
        .ensure_active_defaults(
            &owner_scope,
            &[(
                ModelRuntimeSelectionPurpose::EmbeddingsDefault,
                completion.registration.sha256
            )],
        )
        .await
        .is_err());
}

#[test]
fn active_selection_cas_has_one_winner_stable_retry_and_no_failed_mutation() {
    run_on_large_stack("active_selection_cas_has_one_winner_stable_retry_and_no_failed_mutation", Flavor::CurrentThread, active_selection_cas_has_one_winner_stable_retry_and_no_failed_mutation_body);
}

async fn active_selection_cas_has_one_winner_stable_retry_and_no_failed_mutation_body() {
    let temp = TempDir::new().expect("tempdir");
    let namespace = format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", uuid::Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (_storage, store) = open_store(config).await;
    let scope = exact_scope("WS-MODEL-REGISTRY-CAS");
    let scope = prepare_scope(&store, &scope).await;
    let initial = registration(
        0x40,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "cas-a",
    );
    let left = registration(
        0x41,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "cas-b",
    );
    let right = registration(
        0x42,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "cas-c",
    );
    store
        .persist_role_bound_boot_set_and_read_back(
            &scope,
            &[initial.clone(), left.clone(), right.clone()],
        )
        .await
        .expect("persist CAS candidates");
    store
        .ensure_active_defaults(
            &scope,
            &[(
                ModelRuntimeSelectionPurpose::ApplicationDefault,
                initial.registration.sha256,
            )],
        )
        .await
        .expect("initial default");

    let left_store = store.clone();
    let left_scope = scope.clone();
    let right_store = store.clone();
    let right_scope = scope.clone();
    let (left_result, right_result) = tokio::join!(
        left_store.select_active_model(
            &left_scope,
            ModelRuntimeSelectionPurpose::ApplicationDefault,
            left.registration.sha256,
            1,
            KernelActor::Operator("cas-left".to_owned()),
            "verified left selection",
        ),
        right_store.select_active_model(
            &right_scope,
            ModelRuntimeSelectionPurpose::ApplicationDefault,
            right.registration.sha256,
            1,
            KernelActor::Operator("cas-right".to_owned()),
            "verified right selection",
        )
    );
    assert_ne!(
        left_result.is_ok(),
        right_result.is_ok(),
        "exactly one CAS wins"
    );
    let (winner, actor, reason) = match (left_result, right_result) {
        (Ok(row), Err(_)) => (row, "cas-left", "verified left selection"),
        (Err(_), Ok(row)) => (row, "cas-right", "verified right selection"),
        _ => unreachable!("winner cardinality asserted"),
    };
    assert_eq!(winner.selection_revision, 2);
    let retry = store
        .select_active_model(
            &scope,
            ModelRuntimeSelectionPurpose::ApplicationDefault,
            winner.artifact_sha256,
            1,
            KernelActor::Operator(actor.to_owned()),
            reason,
        )
        .await
        .expect("identical committed retry is stable");
    assert_eq!(retry.selection_revision, winner.selection_revision);
    assert_eq!(
        retry.selection_updated_event_id,
        winner.selection_updated_event_id
    );

    let failed = store
        .select_active_model(
            &scope,
            ModelRuntimeSelectionPurpose::ApplicationDefault,
            initial.registration.sha256,
            1,
            KernelActor::Operator("stale-cas".to_owned()),
            "stale revision must fail",
        )
        .await;
    assert!(matches!(
        failed,
        Err(ModelRegistryPersistenceError::SelectionRevisionMismatch { .. })
    ));
    let after = store
        .list_active_selections(&scope)
        .await
        .expect("read after failed CAS")
        .into_iter()
        .find(|row| row.purpose == ModelRuntimeSelectionPurpose::ApplicationDefault)
        .expect("application default");
    assert_eq!(after.selection_revision, winner.selection_revision);
    assert_eq!(
        after.selection_updated_event_id,
        winner.selection_updated_event_id
    );
}

#[test]
fn verified_unload_rebind_increments_once_and_identical_retry_is_stable() {
    run_on_large_stack("verified_unload_rebind_increments_once_and_identical_retry_is_stable", Flavor::CurrentThread, verified_unload_rebind_increments_once_and_identical_retry_is_stable_body);
}

async fn verified_unload_rebind_increments_once_and_identical_retry_is_stable_body() {
    let temp = TempDir::new().expect("tempdir");
    let namespace = format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", uuid::Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (_storage, store) = open_store(config).await;
    let scope = exact_scope("WS-MODEL-REGISTRY-REBIND");
    let scope = prepare_scope(&store, &scope).await;
    let original = registration(
        0x50,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "rebind-model",
    );
    store
        .persist_role_bound_boot_set_and_read_back(&scope, &[original.clone()])
        .await
        .expect("persist original binding");
    let target = ModelRuntimeSelection {
        artifact_sha256: original.registration.sha256,
        runtime_binding: RuntimeBinding::LlamaCpp,
        runtime_role: ModelRuntimeRole::Completion,
        declared_capabilities: capabilities(ModelRuntimeRole::Completion, RuntimeBinding::LlamaCpp),
        provider: ProviderKind::Local,
    };
    let request = ExplicitModelRuntimeRebind::new(
        KernelActor::Operator("verified-unload-operator".to_owned()),
        "runtime owner verified old adapter unload",
        1,
    )
    .expect("valid rebind request");
    let rebound = store
        .rebind_selection_for_tests(&scope, &target, request.clone())
        .await
        .expect("rebind after verified unload");
    let retry = store
        .rebind_selection_for_tests(&scope, &target, request)
        .await
        .expect("identical rebind retry");
    assert_eq!(rebound.runtime_role, ModelRuntimeRole::Completion);
    assert_eq!(rebound.selection_revision, 2);
    assert_eq!(retry.selection_revision, 2);
    assert_eq!(
        retry.selection_updated_event_id,
        rebound.selection_updated_event_id
    );
    assert_eq!(
        retry.last_rebind_request_fingerprint,
        rebound.last_rebind_request_fingerprint
    );
    // Another operator who still knows revision 1 wants the first adapter back.
    let before = store
        .load_by_artifact_sha256(&scope, &original.registration.sha256)
        .await
        .expect("read the rebound selection")
        .expect("the rebound selection is stored");
    assert_eq!(before.selection_revision, 2);
    let stale = ExplicitModelRuntimeRebind::new(
        KernelActor::Operator("second-operator".to_owned()),
        "rebind from the revision before the last change",
        1,
    )
    .expect("a well-formed request");
    let refused = store
        .rebind_selection_for_tests(&scope, &selection(&original), stale)
        .await
        .expect_err("a different rebind at an old revision");
    assert!(
        matches!(
            refused,
            ModelRegistryPersistenceError::SelectionRevisionMismatch { expected: 1, actual: 2 }
        ),
        "{refused:?}"
    );
    let unnamed = ExplicitModelRuntimeRebind::new(
        KernelActor::Operator(String::new()),
        "a valid reason from nobody",
        2,
    );
    assert!(
        matches!(unnamed, Err(ModelRegistryPersistenceError::InvalidRebind(_))),
        "a rebind without an operator: {unnamed:?}"
    );
    assert_eq!(
        store
            .load_by_artifact_sha256(&scope, &original.registration.sha256)
            .await
            .expect("read the selection after the refusal"),
        Some(before),
        "the refused rebind changes nothing"
    );
    for reason in ["", "   "] {
        let unexplained = ExplicitModelRuntimeRebind::new(
            KernelActor::Operator("verified-unload-operator".to_owned()),
            reason,
            2,
        );
        assert!(
            matches!(unexplained, Err(ModelRegistryPersistenceError::InvalidRebind(_))),
            "a rebind without a reason: {unexplained:?}"
        );
    }
}

#[test]
fn a_reason_with_colour_codes_is_stored_with_the_changed_selection() {
    run_on_large_stack("a_reason_with_colour_codes_is_stored_with_the_changed_selection", Flavor::CurrentThread, a_reason_with_colour_codes_is_stored_with_the_changed_selection_body);
}

/// The database computes the payload hash of these receipts itself, from a text with escaped control characters.
/// Red when `scoped_receipt_write` keeps the hash of the event builder, which writes them raw.
async fn a_reason_with_colour_codes_is_stored_with_the_changed_selection_body() {
    const REASON: &str = "\u{1b}[32mverified\u{1b}[0m \u{c}\u{8}by hand";
    let temp = TempDir::new().expect("tempdir");
    let namespace = format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", uuid::Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (_storage, store) = open_store(config).await;
    let scope = exact_scope("WS-MODEL-REGISTRY-COLOUR");
    let scope = prepare_scope(&store, &scope).await;
    let first = registration(0x60, ModelRuntimeRole::Completion, RuntimeBinding::Candle, "colour-a");
    let second = registration(0x61, ModelRuntimeRole::Completion, RuntimeBinding::Candle, "colour-b");
    store
        .persist_role_bound_boot_set_and_read_back(&scope, &[first.clone(), second.clone()])
        .await
        .expect("persist both models");
    store
        .ensure_active_defaults(
            &scope,
            &[(ModelRuntimeSelectionPurpose::ApplicationDefault, first.registration.sha256)],
        )
        .await
        .expect("initial default");
    let operator = || KernelActor::Operator("colour-operator".to_owned());
    for attempt in ["selection", "identical retry"] {
        let selected = store
            .select_active_model(
                &scope,
                ModelRuntimeSelectionPurpose::ApplicationDefault,
                second.registration.sha256,
                1,
                operator(),
                REASON,
            )
            .await
            .expect(attempt);
        assert_eq!(selected.selection_revision, 2, "{attempt}");
        assert_eq!(selected.artifact_sha256, second.registration.sha256, "{attempt}");
    }

    let target = ModelRuntimeSelection {
        artifact_sha256: first.registration.sha256,
        runtime_binding: RuntimeBinding::LlamaCpp,
        runtime_role: ModelRuntimeRole::Completion,
        declared_capabilities: capabilities(ModelRuntimeRole::Completion, RuntimeBinding::LlamaCpp),
        provider: ProviderKind::Local,
    };
    let request = ExplicitModelRuntimeRebind::new(operator(), REASON, 1).expect("a well-formed request");
    let rebound = store
        .rebind_selection_for_tests(&scope, &target, request)
        .await
        .expect("rebind with a coloured reason");
    assert_eq!(rebound.selection_revision, 2);
    let read = store
        .load_by_artifact_sha256(&scope, &first.registration.sha256)
        .await
        .expect("read the rebound selection")
        .expect("the rebound selection is stored");
    assert_eq!(read, rebound);
}

#[test]
fn boot_set_conflict_rolls_back_every_earlier_row_in_the_transaction() {
    run_on_large_stack("boot_set_conflict_rolls_back_every_earlier_row_in_the_transaction", Flavor::CurrentThread, boot_set_conflict_rolls_back_every_earlier_row_in_the_transaction_body);
}

async fn boot_set_conflict_rolls_back_every_earlier_row_in_the_transaction_body() {
    let temp = TempDir::new().expect("tempdir");
    let namespace = format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", uuid::Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (_storage, store) = open_store(config).await;
    let scope = exact_scope("WS-MODEL-REGISTRY-ATOMIC");
    let scope = prepare_scope(&store, &scope).await;
    let existing = registration(
        0x60,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "atomic-existing",
    );
    store
        .persist_role_bound_boot_set_and_read_back(&scope, &[existing.clone()])
        .await
        .expect("persist conflict predecessor");
    let new_row = registration(
        0x61,
        ModelRuntimeRole::Embedding,
        RuntimeBinding::Candle,
        "atomic-new",
    );
    let conflict = registration(
        0x60,
        ModelRuntimeRole::Completion,
        RuntimeBinding::LlamaCpp,
        "atomic-conflict",
    );
    let refused = store
        .persist_role_bound_boot_set_and_read_back(&scope, &[new_row.clone(), conflict])
        .await
        .expect_err("another runtime for a stored artifact");
    assert_eq!(
        refused.to_string(),
        "model registry embedded SurrealDB error: embedded database error: An error occurred: model registry boot-set immutable selection conflict"
    );
    assert!(store
        .load_by_artifact_sha256(&scope, &new_row.registration.sha256)
        .await
        .expect("read rolled-back artifact")
        .is_none());
    let preserved = store
        .load_by_artifact_sha256(&scope, &existing.registration.sha256)
        .await
        .expect("read original")
        .expect("original remains");
    assert_eq!(preserved.runtime_binding, RuntimeBinding::Candle);
    assert_eq!(preserved.selection_revision, 1);
    // Without the conflict the same embedding model is stored.
    let stored = store
        .persist_role_bound_boot_set_and_read_back(&scope, &[new_row.clone()])
        .await
        .expect("the embedding model alone");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].artifact_sha256, new_row.registration.sha256);
    assert_eq!(stored[0].runtime_role, ModelRuntimeRole::Embedding);
}

#[test]
fn receipt_and_projection_tampering_fail_closed() {
    run_on_large_stack("receipt_and_projection_tampering_fail_closed", Flavor::CurrentThread, receipt_and_projection_tampering_fail_closed_body);
}

async fn receipt_and_projection_tampering_fail_closed_body() {
    async fn owner_query(storage: &SurrealStorage, statement: &'static str) -> Vec<surrealdb::types::Value> {
        storage.with_data_operation(|db| Box::pin(async move {
            db.query_values::<surrealdb::types::Value, _>(statement, ()).await
        })).await.expect("query as the database owner")
    }
    const ROWS: &str = "SELECT * FROM model_runtime_registry ORDER BY id;";
    let temp = TempDir::new().expect("tempdir");
    let namespace = format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", uuid::Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (storage, store) = open_store(config).await;
    let receipt_scope = exact_scope("WS-MODEL-REGISTRY-RECEIPT-TAMPER");
    let projection_scope = exact_scope("WS-MODEL-REGISTRY-PROJECTION-TAMPER");
    let receipt_scope = prepare_scope(&store, &receipt_scope).await;
    let projection_scope = prepare_scope(&store, &projection_scope).await;
    let receipt_row = registration(
        0x70,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "receipt-tamper",
    );
    let projection_row = registration(
        0x71,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "projection-tamper",
    );
    store
        .persist_role_bound_boot_set_and_read_back(&receipt_scope, &[receipt_row.clone()])
        .await
        .expect("persist receipt-tamper row");
    store
        .persist_role_bound_boot_set_and_read_back(&projection_scope, &[projection_row.clone()])
        .await
        .expect("persist projection-tamper row");
    // Both rows are readable before the tampering, so each refusal below comes from that tampering.
    for (scope, row) in [(&receipt_scope, &receipt_row), (&projection_scope, &projection_row)] {
        store.load_by_artifact_sha256(scope, &row.registration.sha256).await
            .expect("read the intact row").expect("intact row exists");
    }
    store
        .corrupt_latest_receipt_for_tests(&receipt_scope, &receipt_row.registration.sha256)
        .await
        .expect("corrupt receipt semantics");
    let refused = store
        .load_by_artifact_sha256(&receipt_scope, &receipt_row.registration.sha256)
        .await
        .expect_err("the read refuses a tampered receipt");
    assert!(refused.to_string().contains("without canonical latest receipt"), "{refused}");
    // First barrier: the transition guard of the table refuses the change without a receipt, also for the owner.
    let before = owner_query(&storage, ROWS).await;
    let refused = store
        .advance_projection_without_receipt_for_tests(&projection_scope, &projection_row.registration.sha256)
        .await
        .expect_err("the transition guard refuses a projection without a receipt");
    assert!(refused.to_string().contains("MODEL_RUNTIME_REGISTRY_RECEIPT_INVALID"), "{refused}");
    assert_eq!(owner_query(&storage, ROWS).await, before);
    // Second barrier: a tampered projection that is stored all the same is refused by the read. Only the owner
    // of this test's own store can take the guard away to store one.
    owner_query(&storage, "REMOVE EVENT model_runtime_registry_transition_guard ON TABLE model_runtime_registry;").await;
    store
        .advance_projection_without_receipt_for_tests(
            &projection_scope,
            &projection_row.registration.sha256,
        )
        .await
        .expect("advance projection without receipt");
    let refused = store
        .load_by_artifact_sha256(&projection_scope, &projection_row.registration.sha256)
        .await
        .expect_err("the read refuses a tampered projection");
    assert!(refused.to_string().contains("without canonical latest receipt"), "{refused}");
}

#[test]
fn orphan_receipt_stale_and_revoked_authority_are_rejected() {
    run_on_large_stack("orphan_receipt_stale_and_revoked_authority_are_rejected", Flavor::CurrentThread, orphan_receipt_stale_and_revoked_authority_are_rejected_body);
}

async fn orphan_receipt_stale_and_revoked_authority_are_rejected_body() {
    let temp = TempDir::new().expect("tempdir");
    let namespace = format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple());
    let database = format!("hs_test_db_{}", uuid::Uuid::now_v7().simple());
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &namespace,
        &database,
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (_storage, store) = open_store(config).await;
    let orphan_scope = exact_scope("WS-MODEL-REGISTRY-ORPHAN");
    let lifecycle_scope = exact_scope("WS-MODEL-REGISTRY-LIFECYCLE");
    let orphan_scope = prepare_scope(&store, &orphan_scope).await;
    let lifecycle_scope = prepare_scope(&store, &lifecycle_scope).await;
    let orphan = registration(
        0x80,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "orphan-receipt",
    );
    let orphan_event = store
        .inject_orphan_initial_receipt_for_tests(&orphan_scope, &orphan)
        .await
        .expect("inject receipt without mutation");
    assert!(!orphan_event.is_empty());
    assert!(store
        .persist_role_bound_boot_set_and_read_back(&orphan_scope, &[orphan])
        .await
        .is_err());
    assert!(store
        .list_recoverable(&orphan_scope)
        .await
        .expect("orphan scope has no mutation")
        .is_empty());

    let lifecycle = registration(
        0x81,
        ModelRuntimeRole::Completion,
        RuntimeBinding::Candle,
        "lifecycle",
    );
    let configured = selection(&lifecycle);
    store
        .persist_role_bound_boot_set_and_read_back(&lifecycle_scope, &[lifecycle.clone()])
        .await
        .expect("persist lifecycle row");
    store
        .set_registration_lifecycle_for_tests(
            &lifecycle_scope,
            &lifecycle.registration.sha256,
            ModelRegistryLifecycleState::Stale,
        )
        .await
        .expect("mark stale");
    assert!(matches!(
        store
            .recover_configured_selection(&lifecycle_scope, &configured)
            .await,
        Err(ModelRegistryPersistenceError::SelectionInactive { .. })
    ));
    store
        .set_registration_lifecycle_for_tests(
            &lifecycle_scope,
            &lifecycle.registration.sha256,
            ModelRegistryLifecycleState::Revoked,
        )
        .await
        .expect("mark revoked");
    assert!(matches!(
        store
            .recover_configured_runtime_binding_set(&lifecycle_scope, &[configured])
            .await,
        Err(ModelRegistryPersistenceError::SelectionInactive { .. })
    ));
    assert!(store
        .persist_role_bound_boot_set_and_read_back(&lifecycle_scope, &[lifecycle])
        .await
        .is_err());
}

#[test]
fn lifecycle_counterfactual_is_component_only_and_unreceipted_engine_update_is_rejected() {
    run_on_large_stack("lifecycle_counterfactual_is_component_only_and_unreceipted_engine_update_is_rejected", Flavor::CurrentThread, lifecycle_counterfactual_is_component_only_and_unreceipted_engine_update_is_rejected_body);
}

async fn lifecycle_counterfactual_is_component_only_and_unreceipted_engine_update_is_rejected_body() {
    use surrealdb::types::SurrealValue;
    #[derive(surrealdb::types::SurrealValue)]
    struct Attempt { target: surrealdb::types::RecordId }
    async fn canonical_state(storage: &SurrealStorage) -> (Vec<surrealdb::types::Value>, Vec<surrealdb::types::Value>) {
        let rows = storage.with_data_operation(|db| Box::pin(async move {
            db.query_values::<surrealdb::types::Value, _>("SELECT * FROM model_runtime_registry ORDER BY id;", ()).await
        })).await.expect("independent canonical registration rows");
        let receipts = storage.with_data_operation(|db| Box::pin(async move {
            db.query_values::<surrealdb::types::Value, _>("SELECT * FROM kernel_event_ledger WHERE source_component = 'model_runtime_registry' ORDER BY event_sequence;", ()).await
        })).await.expect("independent canonical registry ledger");
        (rows, receipts)
    }
    let temp = TempDir::new().expect("tempdir");
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"), &format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple()),
        &format!("hs_test_db_{}", uuid::Uuid::now_v7().simple()), DEFAULT_SHUTDOWN_WAIT,
    ).expect("config");
    let (storage, store) = open_store(config).await;
    let scope = prepare_scope(&store, &exact_scope("WS-MODEL-REGISTRY-LIFECYCLE-COMPONENT")).await;
    let row = registration(0x82, ModelRuntimeRole::Completion, RuntimeBinding::Candle, "lifecycle-component");
    let configured = selection(&row);
    let selected = store.persist_role_bound_boot_set_and_read_back(&scope, &[row.clone()])
        .await.expect("genuine issued fixture seed").remove(0);
    let before = canonical_state(&storage).await;
    let account = store.account(&scope);
    let target = surrealdb::types::RecordId::new("model_runtime_registry", selected.registry_row_id.clone());
    let attempted = with_issued_registry_selection_update(&store.bootstrap, &account.headers(), &scope,
        storage.with_data_operation(|db| Box::pin(async move {
            db.query_values::<surrealdb::types::Value, _>(
                "UPDATE $target SET lifecycle_state = 'stale' RETURN AFTER;", Attempt { target },
            ).await
        })),
    ).await.expect("real current Update grant");
    assert!(attempted.as_ref().map_or(true, |rows| rows.is_empty()),
        "unreceipted lifecycle UPDATE must be rejected by actual engine permissions/transition guard");
    assert_eq!(canonical_state(&storage).await, before);
    store.set_registration_lifecycle_for_tests(&scope, &row.registration.sha256, ModelRegistryLifecycleState::Stale)
        .await.expect("arm owned finite component Stale counterfactual");
    assert!(matches!(store.recover_configured_selection(&scope, &configured).await,
        Err(ModelRegistryPersistenceError::SelectionInactive { state, .. }) if state == "stale"));
    assert!(store.persist_role_bound_boot_set_and_read_back(&scope, &[row.clone()]).await.is_err());
    assert_eq!(canonical_state(&storage).await, before);
    store.set_registration_lifecycle_for_tests(&scope, &row.registration.sha256, ModelRegistryLifecycleState::Revoked)
        .await.expect("replace with owned finite component Revoked counterfactual");
    assert!(matches!(store.recover_configured_runtime_binding_set(&scope, &[configured.clone()]).await,
        Err(ModelRegistryPersistenceError::SelectionInactive { state, .. }) if state == "revoked"));
    assert_eq!(canonical_state(&storage).await, before);
    let independent_store = ModelRegistryStore::new(storage.clone());
    let actual = independent_store.recover_configured_selection(&scope, &configured).await
        .expect("independent canonical store unaffected").expect("actual row exists");
    assert_eq!(actual, selected);
    assert_eq!(actual.lifecycle_state, ModelRegistryLifecycleState::Active);
}

/// A real local Owner who can sign in again and again. Every sign-in is a new login of the same account,
/// principal and access space.
struct LocalOwner {
    name: String,
    password: String,
}

impl LocalOwner {
    /// Must run before any other Owner is provisioned: the setup accepts only the first one.
    async fn set_up(storage: &SurrealStorage) -> Self {
        let name = format!("registry-owner-{}", uuid::Uuid::now_v7());
        let password = format!("registry-password-{}", uuid::Uuid::now_v7());
        let verified = password.clone();
        let verifier = tokio::task::spawn_blocking(move || password_verifier(&verified))
            .await.expect("password worker").expect("password verifier");
        let capabilities = CapabilityRegistry::new().profile_by_id("Operator")
            .expect("production Operator profile").allowed.clone();
        storage.setup_local_owner(&name, verifier, capabilities).await.expect("first Owner setup");
        // As in the setup of the app: a workspace cannot be created without this service account.
        storage.provision_reconciliation_principal(&[], None).await.expect("reconciliation principal");
        Self { name, password }
    }

    async fn sign_in(&self, store: &IssuedRegistryStore) -> OwnerSession {
        use sha2::{Digest, Sha256};
        let storage = store.storage();
        let channel_token = store.authority.binding.token();
        let channel_hash = hex::encode(Sha256::digest(channel_token.as_bytes()));
        let credential = storage.login_local_owner(&self.name, self.password.clone())
            .await.expect("password login");
        let session = storage.exchange_session_credential(
            &credential.account_id, &credential.principal_id, &credential.access_space_id,
            &credential.token, &channel_hash, std::time::Duration::from_secs(3600),
        ).await.expect("session of the login");
        let context = storage.authenticate_local_session(&session.token, &channel_hash)
            .await.expect("authenticate the new session");
        OwnerSession {
            session_token: session.token,
            channel_binding_token: channel_token.to_owned(),
            account_id: credential.account_id,
            principal_id: credential.principal_id,
            access_space_id: credential.access_space_id,
            session_id: session.session_id,
            actor_id: context.actor_id,
        }
    }
}

/// The scope of a login that creates a workspace of its own.
async fn scope_in_a_new_workspace(
    store: &IssuedRegistryStore, account: &OwnerSession, name: &str,
) -> ExactResourceScopeAttribution {
    let template = exact_scope(name);
    store.authority.prepared.lock().expect("prepared authority lock").push(PreparedAuthority {
        template: template.clone(), exact: template.clone(), account: account.clone(),
    });
    prepare_scope(store, &template).await
}

/// The scope of a later login in the workspace of `earlier`.
fn scope_of_a_later_login(
    store: &IssuedRegistryStore, account: &OwnerSession, earlier: &ExactResourceScopeAttribution,
) -> ExactResourceScopeAttribution {
    let mut exact = earlier.clone();
    exact.authenticated_session_id = AuthenticatedSessionRef::from_uuid(
        uuid::Uuid::parse_str(&account.session_id).expect("issued session UUID"));
    assert_ne!(exact.authenticated_session_id, earlier.authenticated_session_id);
    assert_eq!(exact.owner_account_id.as_uuid().to_string(), account.account_id);
    assert_eq!(exact.actor_principal_id.as_uuid().to_string(), account.principal_id);
    assert_eq!(exact.access_space_id.as_uuid().to_string(), account.access_space_id);
    store.authority.prepared.lock().expect("prepared authority lock").push(PreparedAuthority {
        template: exact.clone(), exact: exact.clone(), account: account.clone(),
    });
    exact
}

/// A backend start: registers the boot set and asks for the default with the first model as candidate.
/// The candidate of every start is the same, so another answer can only come from an earlier login.
async fn start_with(
    store: &IssuedRegistryStore, scope: &ExactResourceScopeAttribution, models: &[RoleBoundModelRegistration],
) -> handshake_core::model_runtime::PersistedActiveModelSelection {
    store.persist_role_bound_boot_set_and_read_back(scope, models).await.expect("register the boot set");
    let mut rows = store.ensure_active_defaults(scope, &[(
        ModelRuntimeSelectionPurpose::ApplicationDefault, models[0].registration.sha256,
    )]).await.expect("the start succeeds");
    assert_eq!(rows.len(), 1);
    rows.remove(0)
}

async fn choose(
    store: &IssuedRegistryStore, scope: &ExactResourceScopeAttribution, model: &RoleBoundModelRegistration,
) {
    let row = store.select_active_model(scope, ModelRuntimeSelectionPurpose::ApplicationDefault,
        model.registration.sha256, 1, KernelActor::Operator("registry-owner".to_owned()), "chosen by the person",
    ).await.expect("select the model");
    assert_eq!((row.artifact_sha256, row.selection_revision), (model.registration.sha256, 2));
}

#[test]
fn a_new_login_starts_with_the_model_that_the_same_person_chose_last() {
    run_on_large_stack("a_new_login_starts_with_the_model_that_the_same_person_chose_last", Flavor::CurrentThread,
        a_new_login_starts_with_the_model_that_the_same_person_chose_last_body);
}

async fn a_new_login_starts_with_the_model_that_the_same_person_chose_last_body() {
    let temp = TempDir::new().expect("tempdir");
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple()),
        &format!("hs_test_db_{}", uuid::Uuid::now_v7().simple()),
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (storage, store) = open_store(config).await;
    let owner = LocalOwner::set_up(&storage).await;
    let model = |byte, label| registration(byte, ModelRuntimeRole::Completion, RuntimeBinding::Candle, label);
    let (a, b, c) = (model(0xa1, "choice-a"), model(0xb2, "choice-b"), model(0xc3, "choice-c"));
    let all = [a.clone(), b.clone(), c.clone()];

    // The first login has no predecessor: the candidate, then the choice of the person.
    let login_1 = owner.sign_in(&store).await;
    let scope_1 = scope_in_a_new_workspace(&store, &login_1, "choice of the earlier login").await;
    let first = start_with(&store, &scope_1, &all).await;
    assert_eq!((first.artifact_sha256, first.selection_revision), (a.registration.sha256, 1));
    choose(&store, &scope_1, &b).await;

    // The next login starts with that choice, as a first row of its own. A second start changes nothing.
    let login_2 = owner.sign_in(&store).await;
    let scope_2 = scope_of_a_later_login(&store, &login_2, &scope_1);
    let second = start_with(&store, &scope_2, &all).await;
    assert_eq!((second.artifact_sha256, second.selection_revision), (b.registration.sha256, 1));
    assert_ne!(second.selection_created_event_id, first.selection_created_event_id);
    assert_eq!(start_with(&store, &scope_2, &all).await, second);
    choose(&store, &scope_2, &c).await;

    // Of two earlier logins the newest choice wins, and the rows of the earlier logins stay as they were.
    let login_3 = owner.sign_in(&store).await;
    let scope_3 = scope_of_a_later_login(&store, &login_3, &scope_1);
    assert_eq!(start_with(&store, &scope_3, &all).await.artifact_sha256, c.registration.sha256);
    for (scope, chosen) in [(&scope_1, &b), (&scope_2, &c)] {
        let rows = store.list_active_selections(scope).await.expect("rows of the earlier login");
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].artifact_sha256, rows[0].selection_revision), (chosen.registration.sha256, 2));
    }

    // Another workspace of the same login takes nothing over.
    let elsewhere = scope_in_a_new_workspace(&store, &login_3, "another workspace").await;
    assert_eq!(start_with(&store, &elsewhere, &all).await.artifact_sha256, a.registration.sha256);

    // The chosen model is not registered in this login: the candidate, and the start succeeds.
    let login_4 = owner.sign_in(&store).await;
    let scope_4 = scope_of_a_later_login(&store, &login_4, &scope_1);
    assert_eq!(start_with(&store, &scope_4, &[a.clone(), b.clone()]).await.artifact_sha256, a.registration.sha256);

    // The start of login 4 chose nothing, so with every model registered the choice of login 2 is back. Login 3
    // carried it over without a change. Red when the newest row of any earlier login counts as a choice.
    let login_5 = owner.sign_in(&store).await;
    let scope_5 = scope_of_a_later_login(&store, &login_5, &scope_1);
    let fifth = start_with(&store, &scope_5, &all).await;
    assert_eq!((fifth.artifact_sha256, fifth.selection_revision), (c.registration.sha256, 1));

    // Another person with an account and an access space of their own takes nothing over.
    let stranger = prepare_scope(&store, &exact_scope("workspace of another person")).await;
    assert_ne!(stranger.owner_account_id, scope_1.owner_account_id);
    assert_eq!(start_with(&store, &stranger, &all).await.artifact_sha256, a.registration.sha256);
}

#[test]
fn a_damaged_choice_of_an_earlier_login_is_ignored_and_the_start_succeeds() {
    run_on_large_stack("a_damaged_choice_of_an_earlier_login_is_ignored_and_the_start_succeeds", Flavor::CurrentThread,
        a_damaged_choice_of_an_earlier_login_is_ignored_and_the_start_succeeds_body);
}

async fn a_damaged_choice_of_an_earlier_login_is_ignored_and_the_start_succeeds_body() {
    async fn as_database_owner(storage: &SurrealStorage, statement: &'static str) -> usize {
        storage.with_data_operation(|db| Box::pin(async move {
            db.query_values::<surrealdb::types::Value, _>(statement, ()).await
        })).await.expect("query as the database owner").len()
    }
    let temp = TempDir::new().expect("tempdir");
    let config = SurrealStorageConfig::for_test_scope(
        temp.path().join("store"),
        &format!("hs_test_ns_{}", uuid::Uuid::now_v7().simple()),
        &format!("hs_test_db_{}", uuid::Uuid::now_v7().simple()),
        DEFAULT_SHUTDOWN_WAIT,
    )
    .expect("config");
    let (storage, store) = open_store(config).await;
    let owner = LocalOwner::set_up(&storage).await;
    let model = |byte, label| registration(byte, ModelRuntimeRole::Completion, RuntimeBinding::Candle, label);
    let all = [model(0xa4, "damage-a"), model(0xb5, "damage-b")];

    let login_1 = owner.sign_in(&store).await;
    let damaged = scope_in_a_new_workspace(&store, &login_1, "damaged choice").await;
    let intact = scope_in_a_new_workspace(&store, &login_1, "intact choice").await;
    for scope in [&damaged, &intact] {
        start_with(&store, scope, &all).await;
        choose(&store, scope, &all[1]).await;
    }
    let login_2 = owner.sign_in(&store).await;
    // Control: the same choice, not damaged, is carried over.
    let after_intact = scope_of_a_later_login(&store, &login_2, &intact);
    assert_eq!(start_with(&store, &after_intact, &all).await.artifact_sha256, all[1].registration.sha256);

    // The guard of the table refuses such a row, so only the owner of this test's own store can make one.
    as_database_owner(&storage,
        "REMOVE EVENT model_runtime_active_selection_transition_guard ON TABLE model_runtime_active_selection;").await;
    // The rows of login 1 are the only ones with revision 2. The intact workspace is not used again.
    assert_eq!(as_database_owner(&storage,
        "UPDATE model_runtime_active_selection SET latest_mutation_fingerprint = string::repeat('f', 64)
         WHERE selection_revision = 2 RETURN AFTER;").await, 2);
    let after_damage = scope_of_a_later_login(&store, &login_2, &damaged);
    let started = start_with(&store, &after_damage, &all).await;
    assert_eq!((started.artifact_sha256, started.selection_revision), (all[0].registration.sha256, 1));
}
