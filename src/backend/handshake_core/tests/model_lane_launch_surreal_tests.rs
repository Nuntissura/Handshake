//! WP-1 MT-003: launch-adapter normalization and launched-resource privacy
//! proof on embedded SurrealDB.
//!
//! This is the embedded-SurrealDB/EventLedger replacement for the superseded
//! PostgreSQL-era `model_lane_launch_tests` suite. The operator storage
//! correction of 2026-09-01 makes embedded SurrealDB the only permitted
//! MT-003 production and proof database [CX-503R], so the launch proof runs
//! against one exclusive embedded namespace/database per test and drives the
//! production `SwarmCoordinator` -> `ModelLaneStore` launch path. There is no
//! PostgreSQL, SQLite, mock-store, or in-memory authority fallback here.
//!
//! BYOK posture follows the operator correction of 2026-08-30: no
//! operator-provisioned or paid-provider credential is required. Cloud lanes
//! use a generated inert credential in an isolated in-process vault plus a
//! controlled no-egress recording provider, so "zero provider calls" is
//! observable rather than asserted.

mod account_session_support;
#[allow(dead_code)]
mod large_stack_support;
mod surreal_test_store_support;

use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream;
use futures::StreamExt;
use handshake_core::model_runtime::cloud::{InMemorySecretsVault, SecretsVault};
use handshake_core::model_runtime::registry::RuntimeBinding as RuntimeAdapterBinding;
use handshake_core::model_runtime::{
    CancellationToken, Embedding, GenPrompt, GenerateRequest, KvCacheHandle, KvCachePolicy,
    LoadSpec, LoraStackHandle, ModelCapabilities, ModelId, ModelRuntime, ModelRuntimeError,
    ProviderKind, RuntimeKind, SamplingParams, Score, SteeringHookHandle, TokenStream,
};
use handshake_core::process_ledger::{
    LedgerBatcher, LedgerBatcherConfig, NoopOverflowSink, ProcessEngineKind,
    ProcessOwnershipRecordId, ProcessStart,
};
use handshake_core::storage::surreal::{
    RowFilter, SurrealStorage, SurrealTestInspector,
};
use handshake_core::swarm_orchestration::model_lane::{
    dexterity_spawn_model_session_id, CloudExportDelegation, DexterityLaunchAdapterKind,
    DexterityLaunchAdapterRegistry, DexterityLaunchAdapterRequest, DexterityLaunchContract,
    DexterityNormalizedLaunch, ModelLaneCloudConsentReceiptStatus, ModelLaneCloudConsentScope,
    ModelLaneCloudExportPosture, ModelLaneCloudProjectionPlanStatus, ModelLaneCloudRetentionPolicy,
    ModelLaneError, ModelLaneNavigationLookup, ModelLaneRecord, ModelLaneRecoveryFailureKind,
    ModelLaneRecoveryState, ModelLaneRunRecord, ModelLaneStatus, ModelLaneStore, NewModelLaneCloudConsentReceipt,
    NewModelLaneCloudProjectionPlan, RuntimeBinding,
};
use handshake_core::swarm_orchestration::production_factory::{
    build_production_swarm_coordinator, CloudLaneFactoryConfig, CloudLiveRuntime,
    CloudRuntimeBuilder,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, AccountBoundAuthority, ActorPrincipalId, AuthenticatedSessionRef,
    ExactResourceScopeAttribution, OwnerAccountId, ResourceAccessContext,
    ResourceAccessLifecycleRegistry, ResourceScope, WorkspaceScopeRef,
};
use handshake_core::swarm_orchestration::{
    ByokCloudProvider, LiveSession, ModelInstanceId, ModelSessionFactory, RecordingSwarmSink,
    RunBudget, SpawnRequest, SwarmConfig, SwarmCoordinator, SwarmError,
};
use serde_json::json;
use surreal_test_store_support::IsolatedSurrealTestStore;

const WP_ID: &str = "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1";
const MT_ID: &str = "MT-003";
const OWNER_SESSION: &str = "KERNEL_BUILDER-MT003";
/// Canonical embedded ModelLane EventLedger receipt prefix. The PostgreSQL-era
/// `KE-` prefix is superseded together with its database.
const MODEL_LANE_EVENT_ID_PREFIX: &str = "evt-model-lane-";
/// The five exact attribution columns, in canonical order, as stamped on both
/// `model_lane_authority` rows and their canonical `kernel_event_ledger` rows.
const SCOPE_FIELDS: [&str; 5] = [
    "owner_account_id",
    "actor_principal_id",
    "authenticated_session_id",
    "access_space_id",
    "workspace_id",
];

// ---------------------------------------------------------------------------
// Embedded harness
// ---------------------------------------------------------------------------

struct Harness {
    isolated: IsolatedSurrealTestStore,
    storage: SurrealStorage,
    scope: ResourceScope,
    exact: ExactResourceScopeAttribution,
    lifecycle: ResourceAccessLifecycleRegistry,
    store: ModelLaneStore,
}

impl Harness {
    /// The checkpoints of a run in their order, read as the store owner.
    async fn checkpoints(&self, run_id: &str) -> Vec<String> {
        let receipts = self.store.test_scoped_authority_receipts(run_id, 64).await.expect("receipts as the store owner");
        receipts
            .into_iter()
            .filter(|receipt| receipt.record_kind == "recovery_checkpoint")
            .map(|receipt| receipt.aggregate_id)
            .collect()
    }

    /// The same, once the first is there: a launch stores its checkpoint behind itself if that takes long.
    async fn first_checkpoints(&self, run_id: &str) -> Vec<String> {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let checkpoints = self.checkpoints(run_id).await;
                if !checkpoints.is_empty() {
                    return checkpoints;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the checkpoint of the launch is stored")
    }

    /// Every test owns an exclusive embedded store: sharing one database across
    /// concurrent tests was measured to fail with key-value commit conflicts.
    async fn create(label: &str) -> Self {
        let mut isolated = IsolatedSurrealTestStore::create()
            .await
            .expect("allocate exact MT-003 launch embedded scope");
        let storage = isolated.storage().clone();
        let scope = exact_scope(label);
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
            .expect("launch proof scope carries all five exact attribution fields");
        let lifecycle = ResourceAccessLifecycleRegistry::new();
        register_active_context(&lifecycle, &scope);
        let store = ModelLaneStore::new_scoped_with_lifecycle(
            storage.clone(),
            scope.clone(),
            lifecycle.clone(),
        );
        Self {
            isolated,
            storage,
            scope,
            exact,
            lifecycle,
            store,
        }
    }

    /// Read-only store for the exact launch owner.
    fn exact_reader(&self) -> ModelLaneStore {
        self.reader_for(self.exact.clone())
    }

    /// Registers `exact` ACTIVE before building its reader, so a denial proves
    /// five-field ResourceScope isolation rather than an unregistered lifecycle.
    fn reader_for(&self, exact: ExactResourceScopeAttribution) -> ModelLaneStore {
        self.lifecycle
            .register_active(exact.clone())
            .expect("register active foreign read context");
        ModelLaneStore::new(
            self.storage.clone(),
            ResourceAccessContext::for_exact_reader_with_lifecycle(exact, self.lifecycle.clone()),
        )
    }

    /// Writable store for a switched (foreign) exact context.
    fn writer_for(&self, exact: &ExactResourceScopeAttribution) -> ModelLaneStore {
        let scope = scope_from_exact(exact);
        register_active_context(&self.lifecycle, &scope);
        ModelLaneStore::new_scoped_with_lifecycle(
            self.storage.clone(),
            scope,
            self.lifecycle.clone(),
        )
    }

    fn inspector(&self) -> SurrealTestInspector {
        self.storage.test_inspector()
    }

    /// The five durably stamped attribution values for one authority aggregate.
    async fn persisted_scope(&self, aggregate_id: &str) -> Vec<String> {
        let inspector = self.inspector();
        let authority = inspector
            .table_selector("model_lane_authority")
            .await
            .expect("model_lane_authority is in the embedded catalog");
        let fields = SCOPE_FIELDS
            .iter()
            .map(|field| authority.field(field).expect("scope field selector"))
            .collect::<Vec<_>>();
        let rows = inspector
            .project(
                &authority,
                &fields,
                RowFilter::FieldEquals {
                    field: authority.field("aggregate_id").expect("aggregate_id"),
                    value: aggregate_id.to_owned().into(),
                },
            )
            .await
            .expect("project the launched authority row");
        assert_eq!(
            rows.len(),
            1,
            "exactly one durable authority row exists for {aggregate_id}"
        );
        SCOPE_FIELDS
            .iter()
            .map(|field| {
                rows[0].values[*field]
                    .as_str()
                    .unwrap_or_else(|| panic!("{field} is a durable string on {aggregate_id}"))
                    .to_owned()
            })
            .collect()
    }

    /// The five attribution values on the canonical EventLedger row that the
    /// authority aggregate references. A missing row is a hard failure: the
    /// reference is `ASSERT record::exists`, so an authority row cannot commit
    /// without its atomically appended kernel EventLedger event.
    async fn ledger_event_scope(&self, event_id: &str) -> Vec<String> {
        let inspector = self.inspector();
        let ledger = inspector
            .table_selector("kernel_event_ledger")
            .await
            .expect("kernel_event_ledger is in the embedded catalog");
        let fields = SCOPE_FIELDS
            .iter()
            .map(|field| ledger.field(field).expect("ledger scope field selector"))
            .collect::<Vec<_>>();
        let rows = inspector
            .project(
                &ledger,
                &fields,
                RowFilter::FieldEquals {
                    field: ledger.field("event_id").expect("event_id"),
                    value: event_id.to_owned().into(),
                },
            )
            .await
            .expect("project the canonical launch EventLedger row");
        assert_eq!(
            rows.len(),
            1,
            "the launch authority row references exactly one canonical EventLedger event"
        );
        SCOPE_FIELDS
            .iter()
            .map(|field| {
                rows[0].values[*field]
                    .as_str()
                    .unwrap_or_else(|| panic!("EventLedger {event_id} lost attribution {field}"))
                    .to_owned()
            })
            .collect()
    }

    async fn cleanup(mut self) {
        drop(self.store);
        drop(self.storage);
        self.isolated
            .cleanup()
            .await
            .expect("clean exact MT-003 launch embedded scope");
    }
}

/// The authenticated launch setup of R172-24/R172-25 (MT-172 batch-02 CG-32): a real native
/// account session, a workspace from the canonical producer, the store bound to the storage's own
/// lifecycle registry, and genuinely authorized Workspace Create and Read operations. The module
/// schemas are composed by the account provisioning, and every ModelLane write runs under a
/// record user (storage/surreal/model_lane.rs record_cloud_projection_plan requires one).
struct AuthenticatedLaunch {
    account: account_session_support::AccountFixture,
    bootstrap: handshake_core::AccountBootstrapState,
    capabilities: Arc<handshake_core::capabilities::CapabilityRegistry>,
    create: handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation,
}

fn workspace_authorization(
    account: &account_session_support::OwnerSession,
    binding_token: &str,
    workspace_id: &str,
    action: handshake_core::storage::surreal::resource_authority::ResourceAction,
    capability: &str,
) -> handshake_core::storage::surreal::resource_authority::AuthorizationRequest {
    use sha2::{Digest, Sha256};
    handshake_core::storage::surreal::resource_authority::AuthorizationRequest {
        session_token: account.session_token.clone(),
        channel_binding_hash: Some(hex::encode(Sha256::digest(binding_token.as_bytes()))),
        capability_id: capability.to_owned(),
        resource_kind: handshake_core::storage::surreal::resource_authority::ResourceKind::Workspace,
        external_resource_id: workspace_id.to_owned(),
        action,
    }
}

impl AuthenticatedLaunch {
    /// A freshly authorized Workspace Read operation on `storage` (also after a reopen).
    async fn read_on(
        &self,
        storage: &SurrealStorage,
        exact: &ExactResourceScopeAttribution,
    ) -> handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation {
        handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation::authorize(
            storage.clone(),
            workspace_authorization(
                &self.account,
                self.account.binding_token(),
                exact.workspace_id.as_str(),
                handshake_core::storage::surreal::resource_authority::ResourceAction::Read,
                "fs.read",
            ),
            exact.clone(),
        )
        .await
        .expect("authorize canonical workspace Read")
    }

    /// A Workspace Read operation under the navigation capability. ModelLane navigation admits
    /// only `model_lane.navigation.read` with a grant (storage model_lane.rs
    /// with_navigation_read_transaction), as the production navigation route requires.
    async fn navigation_on(
        &self,
        storage: &SurrealStorage,
        exact: &ExactResourceScopeAttribution,
    ) -> handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation {
        handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation::authorize(
            storage.clone(),
            workspace_authorization(
                &self.account,
                self.account.binding_token(),
                exact.workspace_id.as_str(),
                handshake_core::storage::surreal::resource_authority::ResourceAction::Read,
                "model_lane.navigation.read",
            ),
            exact.clone(),
        )
        .await
        .expect("authorize canonical workspace navigation Read")
    }
}

async fn authenticated_launch_harness(name: &str) -> (Harness, AuthenticatedLaunch) {
    use handshake_core::api::workspaces;
    use handshake_core::capabilities::CapabilityRegistry;
    use handshake_core::storage::surreal::{resource_authority::ResourceAction, SurrealDatabase};
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
    use handshake_core::AccountBootstrapState;
    use uuid::Uuid;

    let isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("own authenticated MT-003 launch store");
    let storage = isolated.storage().clone();
    let mut account = account_session_support::AccountFixture::install(&storage).await;
    // The owner session carries the navigation capability, as in the navigation fixture.
    account.owner = account_session_support::OwnerSession::provision_with_capabilities(
        &storage,
        account.binding_token(),
        &["model_lane.navigation.read"],
    )
    .await;
    let capabilities = Arc::new(CapabilityRegistry::new());
    let bootstrap = AccountBootstrapState::new(
        Arc::new(SurrealDatabase::new(storage.clone())),
        storage.clone(),
        capabilities.clone(),
    );
    let workspace = cancellation_proof_post(
        &workspaces::bootstrap_routes(bootstrap.clone()),
        &account,
        "/workspaces",
        json!({"name": format!("Isolated MT-003 {name}")}),
        axum::http::StatusCode::CREATED,
    )
    .await;
    let workspace_id = workspace["id"]
        .as_str()
        .expect("workspace producer returned canonical ID");
    // Compose the production module schemas and seed the new workspace's registry rows (the
    // revocation proof gets the same from SurrealSwarmOutboxStore::prepare).
    handshake_core::storage::surreal::bootstrap_production_schemas(&storage)
        .await
        .expect("compose the production module schemas");
    let scope = ResourceScope::new(
        OwnerAccountId::from_uuid(Uuid::parse_str(&account.account_id).expect("owner UUID")),
        ActorPrincipalId::from_uuid(Uuid::parse_str(&account.principal_id).expect("actor UUID")),
    )
    .with_session(AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&account.session_id).expect("session UUID"),
    ))
    .with_access_space(AccessSpaceRef::from_uuid(
        Uuid::parse_str(&account.access_space_id).expect("access space UUID"),
    ))
    .with_workspace(WorkspaceScopeRef::new(workspace_id).expect("created workspace"));
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
        .expect("complete native account workspace scope");
    // Canonical exact navigation grant on the owning workspace (navigation fixture producer).
    let owning = storage
        .authorize_protected_resource(workspace_authorization(
            &account,
            account.binding_token(),
            workspace_id,
            ResourceAction::Read,
            "fs.read",
        ))
        .await
        .expect("resolve canonical owning workspace grant");
    storage
        .grant_resource(
            &account.account_id,
            &account.access_space_id,
            handshake_core::storage::surreal::resource_authority::ResourceGrantSpec {
                principal_id: account.principal_id.clone(),
                resource_id: owning.resource_id,
                actions: vec![ResourceAction::Read],
                capability_ids: vec!["model_lane.navigation.read".into()],
                expires_at: None,
                delegation_chain: owning.delegation_chain,
            },
        )
        .await
        .expect("canonical exact navigation grant producer");
    let lifecycle = storage.resource_access_lifecycle();
    register_active_context(&lifecycle, &scope);
    let store =
        ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope.clone(), lifecycle.clone());
    let create = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        workspace_authorization(
            &account,
            account.binding_token(),
            workspace_id,
            ResourceAction::Create,
            "fs.write",
        ),
        exact.clone(),
    )
    .await
    .expect("authorize canonical workspace Create");
    let harness = Harness {
        isolated,
        storage,
        scope,
        exact,
        lifecycle,
        store,
    };
    (
        harness,
        AuthenticatedLaunch {
            account,
            bootstrap,
            capabilities,
            create,
        },
    )
}

/// CG-32 HBR-PRIV-005: a real authenticated record-user context of another account (its own
/// Owner session on the live binding, its own canonical workspace and grants) on the same store.
struct ForeignAccountContext {
    store: ModelLaneStore,
    read: handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation,
    nav: handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation,
}

async fn real_foreign_account_context(
    harness: &Harness,
    auth: &AuthenticatedLaunch,
    name: &str,
) -> ForeignAccountContext {
    use handshake_core::api::workspaces;
    use handshake_core::storage::surreal::resource_authority::ResourceAction;
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
    use uuid::Uuid;
    let binding = auth.account.binding_token();
    let foreign = account_session_support::OwnerSession::provision_with_capabilities(
        &harness.storage,
        binding,
        &["model_lane.navigation.read"],
    )
    .await;
    let workspace = cancellation_proof_post(
        &workspaces::bootstrap_routes(auth.bootstrap.clone()),
        &foreign,
        "/workspaces",
        json!({"name": format!("Foreign MT-003 {name}")}),
        axum::http::StatusCode::CREATED,
    )
    .await;
    let workspace_id = workspace["id"].as_str().expect("foreign workspace producer returned canonical ID");
    let scope = ResourceScope::new(
        OwnerAccountId::from_uuid(Uuid::parse_str(&foreign.account_id).expect("foreign owner UUID")),
        ActorPrincipalId::from_uuid(Uuid::parse_str(&foreign.principal_id).expect("foreign actor UUID")),
    )
    .with_session(AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&foreign.session_id).expect("foreign session UUID"),
    ))
    .with_access_space(AccessSpaceRef::from_uuid(
        Uuid::parse_str(&foreign.access_space_id).expect("foreign access space UUID"),
    ))
    .with_workspace(WorkspaceScopeRef::new(workspace_id).expect("foreign workspace"));
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
        .expect("complete foreign account workspace scope");
    let owning = harness
        .storage
        .authorize_protected_resource(workspace_authorization(&foreign, binding, workspace_id, ResourceAction::Read, "fs.read"))
        .await
        .expect("resolve the foreign account's own workspace grant");
    harness
        .storage
        .grant_resource(
            &foreign.account_id,
            &foreign.access_space_id,
            handshake_core::storage::surreal::resource_authority::ResourceGrantSpec {
                principal_id: foreign.principal_id.clone(),
                resource_id: owning.resource_id,
                actions: vec![ResourceAction::Read],
                capability_ids: vec!["model_lane.navigation.read".into()],
                expires_at: None,
                delegation_chain: owning.delegation_chain,
            },
        )
        .await
        .expect("foreign account navigation grant");
    register_active_context(&harness.lifecycle, &scope);
    let store = ModelLaneStore::new_scoped_with_lifecycle(harness.storage.clone(), scope, harness.lifecycle.clone());
    let read = AuthenticatedModelLaneTestOperation::authorize(
        harness.storage.clone(),
        workspace_authorization(&foreign, binding, workspace_id, ResourceAction::Read, "fs.read"),
        exact.clone(),
    )
    .await
    .expect("authorize the foreign account's workspace Read");
    let nav = AuthenticatedModelLaneTestOperation::authorize(
        harness.storage.clone(),
        workspace_authorization(&foreign, binding, workspace_id, ResourceAction::Read, "model_lane.navigation.read"),
        exact,
    )
    .await
    .expect("authorize the foreign account's workspace navigation Read");
    ForeignAccountContext { store, read, nav }
}

/// The record-user store and Workspace Read operations (fs.read and model_lane.navigation.read) of
/// `session` on `workspace_id`. `AuthenticatedModelLaneTestOperation::authorize` requires the live
/// authorization decision to name this session's account, principal, session and AccessSpace, so
/// the context is a real authenticated one, never a synthetic tuple.
async fn authenticated_probe_context(
    harness: &Harness,
    session: &account_session_support::OwnerSession,
    binding: &str,
    workspace_id: &str,
) -> ForeignAccountContext {
    use handshake_core::storage::surreal::resource_authority::ResourceAction;
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
    use uuid::Uuid;
    let scope = ResourceScope::new(
        OwnerAccountId::from_uuid(Uuid::parse_str(&session.account_id).expect("probe owner UUID")),
        ActorPrincipalId::from_uuid(Uuid::parse_str(&session.principal_id).expect("probe actor UUID")),
    )
    .with_session(AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&session.session_id).expect("probe session UUID"),
    ))
    .with_access_space(AccessSpaceRef::from_uuid(
        Uuid::parse_str(&session.access_space_id).expect("probe access space UUID"),
    ))
    .with_workspace(WorkspaceScopeRef::new(workspace_id).expect("probe workspace"));
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
        .expect("complete probe five-field scope");
    register_active_context(&harness.lifecycle, &scope);
    let store = ModelLaneStore::new_scoped_with_lifecycle(harness.storage.clone(), scope, harness.lifecycle.clone());
    let read = AuthenticatedModelLaneTestOperation::authorize(
        harness.storage.clone(),
        workspace_authorization(session, binding, workspace_id, ResourceAction::Read, "fs.read"),
        exact.clone(),
    )
    .await
    .expect("authorize the probe context's workspace Read");
    let nav = AuthenticatedModelLaneTestOperation::authorize(
        harness.storage.clone(),
        workspace_authorization(session, binding, workspace_id, ResourceAction::Read, "model_lane.navigation.read"),
        exact,
    )
    .await
    .expect("authorize the probe context's workspace navigation Read");
    ForeignAccountContext { store, read, nav }
}

/// The canonical navigation grant producer (as in `authenticated_launch_harness`) for `session` on a
/// workspace it already reads through its own fs.read grant.
async fn grant_workspace_navigation(
    harness: &Harness,
    session: &account_session_support::OwnerSession,
    binding: &str,
    workspace_id: &str,
) {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};
    let owning = harness
        .storage
        .authorize_protected_resource(workspace_authorization(session, binding, workspace_id, ResourceAction::Read, "fs.read"))
        .await
        .expect("resolve the probe session's own workspace grant");
    harness
        .storage
        .grant_resource(
            &session.account_id,
            &session.access_space_id,
            ResourceGrantSpec {
                principal_id: session.principal_id.clone(),
                resource_id: owning.resource_id,
                actions: vec![ResourceAction::Read],
                capability_ids: vec!["model_lane.navigation.read".into()],
                expires_at: None,
                delegation_chain: owning.delegation_chain,
            },
        )
        .await
        .expect("probe workspace navigation grant");
}

/// MT-172 validator FAIL_V1 B5 (HBR-PRIV-005): the four foreign dimensions the CG-32 rewrite
/// (6c5c4c96) dropped, each as a real authenticated record-user context on the launch's store:
/// * actor principal: a second enabled principal of the same account in the same AccessSpace,
///   holding a real fs.read + navigation grant on the launch workspace (a principal cannot hold
///   another principal's session, so its own session differs too);
/// * authenticated session: a second session issued to the same account, principal and AccessSpace,
///   on the launch workspace (exactly one field differs);
/// * AccessSpace: the same account and principal in a second AccessSpace, through a session issued
///   in that space (grants and protected resources are AccessSpace-bound, so its workspace is the
///   one it created there);
/// * workspace: the launch owner's own session on a second workspace it created (exactly one field
///   differs).
/// A synthetic tuple (`foreign_exact_scopes`) is rejected before the scope predicate because the
/// record user's authorization decision must name the store's tuple; these contexts reach it.
async fn real_one_dimension_foreign_contexts(
    harness: &Harness,
    auth: &AuthenticatedLaunch,
    name: &str,
) -> Vec<(&'static str, ForeignAccountContext)> {
    use handshake_core::api::workspaces;
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};
    use sha2::{Digest, Sha256};
    let ttl = Duration::from_secs(3600);
    let binding = auth.account.binding_token();
    let binding_hash = hex::encode(Sha256::digest(binding.as_bytes()));
    let owner: &account_session_support::OwnerSession = &auth.account.owner;
    // OwnerSession::provision_with_capabilities uses one key as account, principal and AccessSpace key.
    let owner_key = owner.actor_id.as_str();
    let launch_workspace = harness.exact.workspace_id.as_str().to_owned();
    let as_session = |token: String, session_id: String, principal_id: String, access_space_id: String, actor_id: String| {
        account_session_support::OwnerSession {
            session_token: token,
            channel_binding_token: binding.to_owned(),
            account_id: owner.account_id.clone(),
            principal_id,
            access_space_id,
            session_id,
            actor_id,
        }
    };
    let create_workspace = |session: account_session_support::OwnerSession, label: &'static str| {
        let routes = workspaces::bootstrap_routes(auth.bootstrap.clone());
        async move {
            let created = cancellation_proof_post(
                &routes,
                &session,
                "/workspaces",
                json!({"name": format!("B5 {label} MT-003 {name}")}),
                axum::http::StatusCode::CREATED,
            )
            .await;
            created["id"].as_str().expect("canonical workspace producer returned an ID").to_owned()
        }
    };

    // actor principal
    let principal_key = format!("{owner_key}-b5-principal");
    let principal = harness
        .storage
        .provision_principal(
            owner_key,
            &principal_key,
            "human_account",
            &principal_key,
            "Operator",
            &["fs.read".to_owned(), "model_lane.navigation.read".to_owned()],
            owner_key,
            Some(&binding_hash),
            ttl,
        )
        .await
        .expect("provision a second principal in the launch owner's account and AccessSpace");
    assert_eq!(principal.identity.account_id, owner.account_id, "same account");
    assert_eq!(principal.identity.access_space_id, owner.access_space_id, "same AccessSpace");
    assert_ne!(principal.identity.principal_id, owner.principal_id, "another principal");
    let launch_resource = harness
        .storage
        .authorize_protected_resource(workspace_authorization(owner, binding, &launch_workspace, ResourceAction::Read, "fs.read"))
        .await
        .expect("resolve the launch workspace resource");
    harness
        .storage
        .grant_resource(
            &owner.account_id,
            &owner.access_space_id,
            ResourceGrantSpec {
                principal_id: principal.identity.principal_id.clone(),
                resource_id: launch_resource.resource_id,
                actions: vec![ResourceAction::Read],
                capability_ids: vec!["fs.read".into(), "model_lane.navigation.read".into()],
                expires_at: None,
                // A session's delegation chain is its own principal (issue_authenticated_session).
                delegation_chain: vec![principal.identity.principal_id.clone()],
            },
        )
        .await
        .expect("grant the second principal Read on the launch workspace");
    let principal_session = as_session(
        principal.session.token.clone(),
        principal.session.session_id.clone(),
        principal.identity.principal_id.clone(),
        principal.identity.access_space_id.clone(),
        principal_key.clone(),
    );
    let principal_context = authenticated_probe_context(harness, &principal_session, binding, &launch_workspace).await;

    // authenticated session
    let other_session = harness
        .storage
        .issue_authenticated_session(&owner.account_id, &owner.principal_id, &owner.access_space_id, Some(&binding_hash), ttl)
        .await
        .expect("issue a second session to the launch owner");
    assert_ne!(other_session.session_id, owner.session_id, "another session");
    let session_session = as_session(
        other_session.token.clone(),
        other_session.session_id.clone(),
        owner.principal_id.clone(),
        owner.access_space_id.clone(),
        owner.actor_id.clone(),
    );
    let session_context = authenticated_probe_context(harness, &session_session, binding, &launch_workspace).await;

    // AccessSpace
    let space_key = format!("{owner_key}-b5-space");
    let space = harness
        .storage
        .provision_principal(
            owner_key,
            owner_key,
            "human_account",
            owner_key,
            "Operator",
            &["fs.read".to_owned(), "model_lane.navigation.read".to_owned()],
            &space_key,
            Some(&binding_hash),
            ttl,
        )
        .await
        .expect("provision a second AccessSpace for the launch owner's account and principal");
    assert_eq!(space.identity.account_id, owner.account_id, "same account");
    assert_eq!(space.identity.principal_id, owner.principal_id, "same principal");
    assert_ne!(space.identity.access_space_id, owner.access_space_id, "another AccessSpace");
    let space_session = as_session(
        space.session.token.clone(),
        space.session.session_id.clone(),
        owner.principal_id.clone(),
        space.identity.access_space_id.clone(),
        owner.actor_id.clone(),
    );
    let space_workspace = create_workspace(space_session.clone(), "access-space").await;
    grant_workspace_navigation(harness, &space_session, binding, &space_workspace).await;
    let space_context = authenticated_probe_context(harness, &space_session, binding, &space_workspace).await;

    // workspace
    let second_workspace = create_workspace(owner.clone(), "workspace").await;
    assert_ne!(second_workspace, launch_workspace, "another workspace");
    grant_workspace_navigation(harness, owner, binding, &second_workspace).await;
    let workspace_context = authenticated_probe_context(harness, owner, binding, &second_workspace).await;

    vec![
        ("actor principal", principal_context),
        ("authenticated session", session_context),
        ("AccessSpace", space_context),
        ("workspace", workspace_context),
    ]
}

fn exact_scope(label: &str) -> ResourceScope {
    ResourceScope::new(OwnerAccountId::mint(), ActorPrincipalId::mint())
        .with_session(AuthenticatedSessionRef::mint())
        .with_access_space(AccessSpaceRef::mint())
        .with_workspace(
            WorkspaceScopeRef::new(format!("workspace-mt003-{label}")).expect("nonblank workspace"),
        )
}

fn scope_from_exact(exact: &ExactResourceScopeAttribution) -> ResourceScope {
    ResourceScope::new(exact.owner_account_id, exact.actor_principal_id)
        .with_session(exact.authenticated_session_id)
        .with_access_space(exact.access_space_id)
        .with_workspace(exact.workspace_id.clone())
}

fn register_active_context(lifecycle: &ResourceAccessLifecycleRegistry, scope: &ResourceScope) {
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope)
        .expect("proof scope must carry all five exact attribution fields");
    lifecycle
        .register_active(exact)
        .expect("register active authenticated resource-access context");
}

fn expected_scope_values(exact: &ExactResourceScopeAttribution) -> Vec<String> {
    vec![
        exact.owner_account_id.as_uuid().to_string(),
        exact.actor_principal_id.as_uuid().to_string(),
        exact.authenticated_session_id.as_uuid().to_string(),
        exact.access_space_id.as_uuid().to_string(),
        exact.workspace_id.as_str().to_string(),
    ]
}

/// One foreign context per attribution dimension. Each differs from `exact` in
/// exactly one field, so a denial proves the full five-field predicate rather
/// than an owner-only check.
fn foreign_exact_scopes(
    exact: &ExactResourceScopeAttribution,
) -> Vec<(&'static str, ExactResourceScopeAttribution)> {
    let mut owner = exact.clone();
    owner.owner_account_id = OwnerAccountId::mint();
    let mut principal = exact.clone();
    principal.actor_principal_id = ActorPrincipalId::mint();
    let mut session = exact.clone();
    session.authenticated_session_id = AuthenticatedSessionRef::mint();
    let mut access_space = exact.clone();
    access_space.access_space_id = AccessSpaceRef::mint();
    let mut workspace = exact.clone();
    workspace.workspace_id =
        WorkspaceScopeRef::new("workspace-mt003-foreign").expect("nonblank foreign workspace");
    vec![
        ("owner account", owner),
        ("actor principal", principal),
        ("authenticated session", session),
        ("AccessSpace", access_space),
        ("workspace", workspace),
    ]
}

fn assert_absent_without_scope_leak<T: std::fmt::Debug>(
    result: Result<T, ModelLaneError>,
    changed_dimension: &str,
    restricted: &ExactResourceScopeAttribution,
) -> String {
    let denied = result.expect_err("a one-dimension foreign scope must observe absence");
    assert!(
        matches!(&denied, ModelLaneError::NotFound(_)),
        "foreign {changed_dimension} denial must be indistinguishable from absence: {denied}"
    );
    let rendered = denied.to_string();
    for identifier in expected_scope_values(restricted) {
        assert!(
            !rendered.contains(&identifier),
            "foreign {changed_dimension} denial leaked restricted scope identifier {identifier}: {rendered}"
        );
    }
    rendered
}

// ---------------------------------------------------------------------------
// MT-003 acceptance: deterministic no-egress fail-closed cloud launch
// ---------------------------------------------------------------------------

/// AC: "Required BYOK proof MUST NOT require Operator-provisioned or
/// paid-provider credentials ... prove zero provider calls when provider
/// configuration or ProjectionPlan/ConsentReceipt authority is absent".
#[tokio::test]
async fn model_lane_cloud_launch_is_no_egress_and_fail_closed_without_authority() {
    // CG-32: the R172-24 authenticated setup (real account, canonical workspace, record-user
    // Create for every ModelLane write); assertions unchanged.
    let (mut harness, auth) = authenticated_launch_harness("cloud-no-egress").await;
    let (ledger, drain) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig {
            capacity: 128,
            ..LedgerBatcherConfig::default()
        },
        Arc::new(NoopOverflowSink),
    )
    .expect("manual process ledger");
    // The production coordinator awaits the durable START ACK; an undrained manual drain can
    // never produce it (PROCESS_LEDGER_DURABILITY_ACK_TIMEOUT), so pump it through the real
    // drain path (process_ledger::writer::PumpedProcessLedgerDrain).
    let _pumped_drain = handshake_core::process_ledger::PumpedProcessLedgerDrain::start(drain);

    // Generated inert credential in an isolated in-process vault. No operator
    // secret, no OS keychain entry, and no paid provider is involved.
    let vault: Arc<dyn SecretsVault> = Arc::new(InMemorySecretsVault::default());
    vault
        .put("mt003-inert-openai", "mt003-inert-openai-credential")
        .expect("store generated inert credential in isolated test vault");
    let cloud_builds = Arc::new(AtomicUsize::new(0));
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let cloud = CloudLaneFactoryConfig {
        openai: Some(Arc::new(NoEgressCloudBuilder::new(
            ProviderKind::ByokCloud,
            vault.clone(),
            "mt003-inert-openai",
            cloud_builds.clone(),
            provider_calls.clone(),
        ))),
        anthropic: None,
        official_cli: None,
        official_cli_by_provider: HashMap::new(),
    };
    let coordinator = Arc::new(build_production_swarm_coordinator(
        ledger,
        cloud,
        harness.store.clone(),
        Some(2),
        uuid::Uuid::now_v7(),
        |_event| Ok(()),
    ));
    let read = auth.read_on(&harness.storage, &harness.exact).await;
    // The owner revokes through the scoped product route under its own Workspace Update
    // authority (as R172-24/R172-25), the only production revocation path.
    let recorder = Arc::new(
        handshake_core::flight_recorder::surreal::SurrealFlightRecorder::new_for_test(7).await
            .expect("own test recorder"),
    );
    let service = Arc::new(handshake_core::swarm_orchestration::operator_chat::OperatorChatLaunchService::new(
        coordinator.clone(),
        None::<Arc<handshake_core::model_runtime::ModelCatalog>>,
        recorder.clone(),
    ));
    let router = handshake_core::api::operator_chat::scoped_routes(
        handshake_core::api::operator_chat::OperatorChatState::production()
            .with_account_bootstrap(auth.bootstrap.clone())
            .with_launch_service(service.clone())
            .with_recorder(recorder.clone()),
    )
    .layer(axum::Extension(
        handshake_core::api::account_scope::ProductLocalResourceScope::from_exact(harness.exact.clone())
            .expect("mount the exact owner context"),
    ))
    .layer(axum::Extension(harness.lifecycle.clone()));

    // 1. No ProjectionPlan / ConsentReceipt authority at all: fail closed with
    //    denial evidence and zero provider contact.
    let missing_normalized = DexterityLaunchAdapterRegistry::standard()
        .normalize(launch_request(
            DexterityLaunchAdapterKind::ByokCloudOpenAi,
            0,
            ModelLaneStatus::Ready,
        ))
        .expect("missing-authority cloud launch normalizes before durable preflight");
    let missing_error = auth
        .create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator
                .spawn_session(spawn_request_for_adapter(
                    DexterityLaunchAdapterKind::ByokCloudOpenAi,
                    0,
                    spawn_contract_from_normalized(&missing_normalized),
                ))
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("cloud launch without ProjectionPlan/ConsentReceipt must fail closed");
    assert!(
        missing_error.to_string().contains("CX-MM-007"),
        "missing cloud authority must be a consent denial: {missing_error}"
    );
    assert_eq!(
        cloud_builds.load(Ordering::SeqCst),
        0,
        "missing cloud authority must reject before the cloud builder opens a runtime"
    );
    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        0,
        "missing cloud authority must make zero provider calls"
    );
    assert!(
        read.run(harness.store.replay_run("run-mt003-0"))
            .await
            .is_err(),
        "a fail-closed cloud launch must leave no durable launch authority behind"
    );

    // 2. Revoked authority is equally fail-closed and equally silent.
    let revoked_normalized = DexterityLaunchAdapterRegistry::standard()
        .normalize(launch_request(
            DexterityLaunchAdapterKind::ByokCloudOpenAi,
            1,
            ModelLaneStatus::Ready,
        ))
        .expect("revoked-authority cloud launch normalizes");
    let revoked_spawn = spawn_request_for_adapter(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        1,
        spawn_contract_from_normalized(&revoked_normalized),
    );
    let revoked_receipt = revoked_spawn
        .dexterity_launch
        .as_ref()
        .and_then(|contract| contract.consent_receipt_ref.clone())
        .expect("cloud launch has a consent receipt");
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            seed_cloud_launch_authority(
                &harness.store,
                &revoked_spawn,
                &DexterityLaunchAdapterKind::ByokCloudOpenAi,
                1,
            )
            .await;
            Ok(())
        })
        .await
        .expect("seed the consent under Workspace Create");
    cancellation_proof_post(
        &router,
        &auth.account,
        "/operator-chat/cloud/single-run/revoke",
        json!({
            "consent_receipt_id": revoked_receipt,
            "revoked_by_ref": "operator://mt003/no-egress-revoke",
            "reason": "revoked before any launch attempt",
        }),
        axum::http::StatusCode::OK,
    )
    .await;
    let revoked_error = auth
        .create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.spawn_session(revoked_spawn).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("revoked consent must fail the cloud launch closed");
    assert!(
        revoked_error.to_string().contains("CX-MM-007"),
        "revoked cloud authority must be a consent denial: {revoked_error}"
    );
    assert_eq!(
        cloud_builds.load(Ordering::SeqCst),
        0,
        "revoked cloud authority must reject before the cloud builder opens a runtime"
    );
    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        0,
        "revoked cloud authority must make zero provider calls"
    );

    // 3. Configured inert credential plus valid authority: exactly one build and
    //    one recorded provider call through the no-egress recording provider.
    let valid_normalized = DexterityLaunchAdapterRegistry::standard()
        .normalize(launch_request(
            DexterityLaunchAdapterKind::ByokCloudOpenAi,
            2,
            ModelLaneStatus::Ready,
        ))
        .expect("valid cloud launch normalizes through the registry");
    let valid_spawn = spawn_request_for_adapter(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        2,
        spawn_contract_from_normalized(&valid_normalized),
    );
    let expected_model_session = dexterity_spawn_model_session_id(&valid_spawn);
    let valid_run_id = valid_spawn
        .dexterity_launch
        .as_ref()
        .expect("valid launch retains its Dexterity contract")
        .run_id
        .clone();
    let instance_id = valid_spawn.instance_id;
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            seed_cloud_launch_authority(
                &harness.store,
                &valid_spawn,
                &DexterityLaunchAdapterKind::ByokCloudOpenAi,
                2,
            )
            .await;
            Ok(coordinator.spawn_session(valid_spawn).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("valid inert-vault cloud launch uses the Rust registry");
    prove_generation(&coordinator, instance_id, "ByokCloudOpenAi").await;
    assert_eq!(cloud_builds.load(Ordering::SeqCst), 1);
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

    // 4. The launch authority is durable: it survives a real component restart
    //    of the same embedded namespace/database, not just a process-local map.
    coordinator
        .drain_all()
        .await
        .expect("drain the no-egress cloud proof");
    drop(router);
    drop(service);
    drop(coordinator);
    drop(read);
    drop(harness.store);
    drop(harness.storage);
    harness
        .isolated
        .reopen()
        .await
        .expect("close the embedded store for a component restart");
    let storage = harness.isolated.storage().clone();
    harness.storage = storage.clone();
    // The reopened storage owns a fresh lifecycle registry; the owner re-registers its tuple.
    harness.lifecycle = storage.resource_access_lifecycle();
    register_active_context(&harness.lifecycle, &harness.scope);
    harness.store = ModelLaneStore::new_scoped_with_lifecycle(
        storage.clone(),
        harness.scope.clone(),
        harness.lifecycle.clone(),
    );
    let read = auth.read_on(&storage, &harness.exact).await;
    let replay = read
        .run(harness.store.replay_cloud_consent_authority(&valid_run_id))
        .await
        .expect("replay durable MT-003 cloud authority after restart");
    assert_eq!(replay.projection_plans.len(), 1);
    assert_eq!(replay.consent_receipts.len(), 1);
    assert_eq!(
        replay.projection_plans[0].model_session_id.as_deref(),
        Some(expected_model_session.as_str()),
        "the restarted store must rebind the launched model session identity"
    );
    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        1,
        "restart replay must read durable authority without contacting a provider"
    );
    drop(read);
    drop(auth);
    harness.cleanup().await;
}

// ---------------------------------------------------------------------------
// MT-003 acceptance: a first launch whose factory fails
// ---------------------------------------------------------------------------

/// A first launch has no stored run, so the coordinator stores the run together with its failed lane
/// (`ModelLaneStore::record_prepared_launch`). Both have to say why the launch failed, no process and no session
/// may be left, and a later recovery has nothing to start.
#[test]
fn model_lane_first_launch_with_failed_factory_stores_run_and_failed_lane() {
    large_stack_support::run_on_large_stack(
        "model_lane_first_launch_with_failed_factory_stores_run_and_failed_lane",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        model_lane_first_launch_with_failed_factory_stores_run_and_failed_lane_body,
    );
}

async fn model_lane_first_launch_with_failed_factory_stores_run_and_failed_lane_body() {
    use handshake_core::process_ledger::{drain_and_join_ledger_writer, LedgerDrainJoinOutcome};
    use handshake_core::storage::surreal::{
        resource_authority::{ResourceAction, ResourceKind},
        SurrealProcessLedgerStore,
    };
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;

    let mut isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("own store of the failed first launch");
    let storage = isolated.storage().clone();
    let fixture = AuthenticatedModelLaneFixture::create(
        &storage,
        "failed-first-launch",
        &["model_lane.recovery.execute"],
    )
    .await
    .expect("signed-in account that may also recover");
    let store = fixture.store();
    let create = fixture.workspace_create().await.expect("authorize Workspace Create");
    let read = fixture.workspace_read().await.expect("authorize Workspace Read");
    let recover = fixture
        .operation(
            ResourceKind::Workspace,
            &fixture.identity.workspace_id,
            ResourceAction::Update,
            "model_lane.recovery.execute",
        )
        .await
        .expect("authorize the recovery");
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        Arc::new(SurrealProcessLedgerStore::new(storage.clone())),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let creates = Arc::new(AtomicUsize::new(0));
    let compensations = Arc::new(AtomicUsize::new(0));
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600)),
        Arc::new(FailingFactory {
            creates: creates.clone(),
            compensations: compensations.clone(),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger.clone(),
        store.clone(),
    );

    let adapters = [
        DexterityLaunchAdapterKind::LocalModelRuntime,
        DexterityLaunchAdapterKind::OfficialCliBridge,
    ];
    let mut stored = Vec::new();
    for (idx, adapter_kind) in adapters.into_iter().enumerate() {
        let launch = DexterityLaunchAdapterRegistry::standard()
            .normalize(launch_request(adapter_kind.clone(), idx, ModelLaneStatus::Ready))
            .expect("the launch normalizes");
        let (run_id, lane_id) = (launch.run_id.clone(), launch.lane_id.clone());
        let spawn = spawn_request_for_adapter(
            adapter_kind.clone(),
            idx,
            spawn_contract_from_normalized(&launch),
        );
        let instance_id = spawn.instance_id;
        let error = create
            .run_with_configured_registry(fixture.capabilities.clone(), async {
                Ok(coordinator.spawn_session(spawn).await)
            })
            .await
            .expect("authenticate Workspace Create")
            .expect_err("the factory refuses the launch");
        // The exact text: the coordinator appends to it when it could not store the failed lane.
        assert!(
            matches!(&error, SwarmError::FactoryFailed(text) if text == FAILING_FACTORY_TEXT),
            "adapter {adapter_kind:?}: {error:?}"
        );
        assert_eq!(
            (creates.load(Ordering::SeqCst), compensations.load(Ordering::SeqCst)),
            (idx + 1, idx + 1),
            "adapter {adapter_kind:?}: one attempt and one compensation"
        );
        assert!(coordinator.session_runtime(instance_id).is_none());
        assert_eq!(
            (coordinator.live_session_count(), coordinator.slot_occupancy()),
            (0, 0),
            "adapter {adapter_kind:?}: no session and no slot is left"
        );

        let replay = read
            .run(store.replay_run(&run_id))
            .await
            .expect("the run of the failed launch is stored");
        let reason = format!("reason://dexterity/{run_id}/{lane_id}/factory_failed");
        assert_eq!(replay.run.run_id, run_id);
        assert_eq!(replay.run.lane_ids, vec![lane_id.clone()]);
        assert_eq!(replay.run.recovery_state, ModelLaneRecoveryState::Reclaimable);
        assert_eq!(replay.run.failstate_code.as_deref(), Some("factory_failed"));
        assert_eq!(replay.run.reason_ref.as_deref(), Some(reason.as_str()));
        assert!(replay.messages.is_empty());
        let [lane] = replay.lanes.as_slice() else {
            panic!("adapter {adapter_kind:?}: one lane, found {}", replay.lanes.len());
        };
        assert_eq!((&lane.lane_id, &lane.run_id), (&lane_id, &run_id));
        assert_eq!(lane.status, ModelLaneStatus::Failed);
        assert_eq!(lane.recovery_state, ModelLaneRecoveryState::Reclaimable);
        assert_eq!(lane.restart_generation, 0);
        assert_eq!(lane.failstate_code.as_deref(), Some("factory_failed"));
        assert_eq!(lane.reason_ref.as_deref(), Some(reason.as_str()));
        assert_eq!(
            lane.startup_failure_ref,
            Some(format!("startup-failure://dexterity/{run_id}/{lane_id}/factory_failed"))
        );
        assert_eq!(lane.process_ownership_ref, None);
        assert_eq!(
            lane.no_os_process_reason_ref,
            Some(format!("no-os-process://factory-create-failed/{lane_id}"))
        );
        assert_eq!(lane.session_id, format!("swarm-session:{instance_id}"));
        assert_eq!(lane.model_session_id, format!("failed-model-session:{instance_id}"));
        let receipts = read
            .run(store.test_scoped_authority_receipts(&run_id, 16))
            .await
            .expect("receipts of the failed launch");
        assert_eq!(
            receipts
                .iter()
                .map(|receipt| (receipt.record_kind.as_str(), receipt.aggregate_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("run", run_id.as_str()), ("lane", lane_id.as_str())]
        );
        stored.push((run_id, replay, receipts));
    }

    let recovered = recover
        .run_with_configured_registry(
            fixture.capabilities.clone(),
            store.recover_restartable_runs_at_boot(),
        )
        .await
        .expect("the owner may recover");
    assert!(recovered.is_empty(), "no failed launch is recovered at boot");
    for (run_id, replay, receipts) in &stored {
        let refused = recover
            .run_with_configured_registry(
                fixture.capabilities.clone(),
                store.recover_run_after_restart(run_id),
            )
            .await
            .expect_err("a failed first launch has no checkpoint to recover from");
        assert!(
            matches!(&refused, ModelLaneError::NotFound(text)
                if text.contains(ModelLaneRecoveryFailureKind::MissingCheckpoint.as_str())),
            "{refused:?}"
        );
        assert_eq!(
            &read.run(store.replay_run(run_id)).await.expect("the run after the recovery"),
            replay
        );
        assert_eq!(
            &read
                .run(store.test_scoped_authority_receipts(run_id, 16))
                .await
                .expect("receipts after the recovery"),
            receipts
        );
    }
    assert_eq!(creates.load(Ordering::SeqCst), stored.len(), "the recovery starts nothing");
    assert_eq!((coordinator.live_session_count(), coordinator.slot_occupancy()), (0, 0));

    // Everything the coordinator sent to the process ledger is written before the rows are counted.
    drop(coordinator);
    assert!(matches!(
        drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(5)).await,
        LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained,
    ));
    let inspector = storage.test_inspector();
    let processes = inspector
        .table_selector("kernel_process_lifecycle")
        .await
        .expect("process lifecycle table");
    assert_eq!(
        inspector
            .row_count(&processes, RowFilter::All)
            .await
            .expect("count the processes"),
        0,
        "a launch that failed in the factory records no process"
    );
    drop(inspector);
    drop(ledger);
    drop(create);
    drop(read);
    drop(recover);
    drop(store);
    drop(fixture);
    drop(storage);
    isolated
        .cleanup()
        .await
        .expect("clean the store of the failed first launch");
}

/// The coordinator as the product builds it, with its own factory. The model file does not exist, so the load
/// itself fails. The failed lane is read back from the store.
#[test]
fn a_production_coordinator_stores_the_failed_lane_of_a_launch_without_a_model_file() {
    large_stack_support::run_on_large_stack(
        "a_production_coordinator_stores_the_failed_lane_of_a_launch_without_a_model_file",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        a_production_coordinator_stores_the_failed_lane_of_a_launch_without_a_model_file_body,
    );
}

async fn a_production_coordinator_stores_the_failed_lane_of_a_launch_without_a_model_file_body() {
    use handshake_core::process_ledger::{drain_and_join_ledger_writer, LedgerDrainJoinOutcome};
    use handshake_core::storage::surreal::SurrealProcessLedgerStore;
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;

    let mut isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("own store of the launch without a model file");
    let storage = isolated.storage().clone();
    let fixture = AuthenticatedModelLaneFixture::create(&storage, "missing-model-file", &[])
        .await
        .expect("signed-in account");
    let store = fixture.store();
    let create = fixture.workspace_create().await.expect("authorize Workspace Create");
    let read = fixture.workspace_read().await.expect("authorize Workspace Read");
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        Arc::new(SurrealProcessLedgerStore::new(storage.clone())),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let coordinator = build_production_swarm_coordinator(
        ledger.clone(),
        CloudLaneFactoryConfig::unconfigured(),
        store.clone(),
        Some(2),
        uuid::Uuid::now_v7(),
        |_event| Ok(()),
    );
    let launch = DexterityLaunchAdapterRegistry::standard()
        .normalize(launch_request(DexterityLaunchAdapterKind::LocalModelRuntime, 0, ModelLaneStatus::Ready))
        .expect("the launch normalizes");
    let (run_id, lane_id) = (launch.run_id.clone(), launch.lane_id.clone());
    let spawn = spawn_request_for_adapter(
        DexterityLaunchAdapterKind::LocalModelRuntime,
        0,
        spawn_contract_from_normalized(&launch),
    )
    .with_local_artifact("no-such-folder/no-such-model.gguf", "ab".repeat(32));
    let error = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(coordinator.spawn_session(spawn).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("a model file that does not exist cannot be loaded");
    assert!(
        matches!(&error, SwarmError::FactoryFailed(text)
            if text.contains("llama.cpp artifact") && text.contains("no-such-model.gguf")),
        "the load of the file fails, no check before it: {error:?}"
    );
    assert_eq!((coordinator.live_session_count(), coordinator.slot_occupancy()), (0, 0));

    let replay = read
        .run(store.replay_run(&run_id))
        .await
        .expect("the run of the failed launch is stored");
    let reason = format!("reason://dexterity/{run_id}/{lane_id}/factory_failed");
    assert_eq!(replay.run.failstate_code.as_deref(), Some("factory_failed"));
    assert_eq!(replay.run.reason_ref.as_deref(), Some(reason.as_str()));
    let [lane] = replay.lanes.as_slice() else {
        panic!("one lane, found {}", replay.lanes.len());
    };
    assert_eq!((&lane.lane_id, &lane.run_id), (&lane_id, &run_id));
    assert_eq!(lane.status, ModelLaneStatus::Failed);
    assert_eq!(lane.recovery_state, ModelLaneRecoveryState::Reclaimable);
    assert_eq!(lane.failstate_code.as_deref(), Some("factory_failed"));
    assert_eq!(lane.reason_ref.as_deref(), Some(reason.as_str()));
    assert_eq!(lane.process_ownership_ref, None);

    drop(coordinator);
    assert!(matches!(
        drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(5)).await,
        LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained,
    ));
    let inspector = storage.test_inspector();
    let processes = inspector
        .table_selector("kernel_process_lifecycle")
        .await
        .expect("process lifecycle table");
    assert_eq!(
        inspector
            .row_count(&processes, RowFilter::All)
            .await
            .expect("count the processes"),
        0,
        "a load that failed records no process"
    );
    drop(inspector);
    drop(ledger);
    drop(create);
    drop(read);
    drop(store);
    drop(fixture);
    drop(storage);
    isolated
        .cleanup()
        .await
        .expect("clean the store of the launch without a model file");
}

/// The same for BYOK, launched by the operator chat, which stores the consent itself. The consent names one
/// session and one model, so the failed run and lane have to carry both, or the store refuses them and
/// writes a denial although nobody denied anything.
#[test]
fn model_lane_first_byok_launch_with_failed_factory_stores_the_consented_lane() {
    large_stack_support::run_on_large_stack(
        "model_lane_first_byok_launch_with_failed_factory_stores_the_consented_lane",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        model_lane_first_byok_launch_with_failed_factory_stores_the_consented_lane_body,
    );
}

async fn model_lane_first_byok_launch_with_failed_factory_stores_the_consented_lane_body() {
    use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
    use handshake_core::process_ledger::{drain_and_join_ledger_writer, LedgerDrainJoinOutcome};
    use handshake_core::storage::surreal::{
        resource_authority::{ResourceAction, ResourceKind},
        SurrealProcessLedgerStore,
    };
    use handshake_core::swarm_orchestration::operator_chat::{
        OperatorChatError, OperatorChatLaneKind, OperatorChatLaunchService, OperatorChatSelection,
    };
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;

    const REVOKED_BY: &str = "operator-action://failed-byok-launch";
    const REVOKED_WHY: &str = "the operator withdraws the export";

    let mut isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("own store of the failed BYOK launch");
    let storage = isolated.storage().clone();
    let fixture = AuthenticatedModelLaneFixture::create(&storage, "failed-byok-launch", &[])
        .await
        .expect("signed-in account");
    let store = fixture.store();
    let create = fixture.workspace_create().await.expect("authorize Workspace Create");
    let read = fixture.workspace_read().await.expect("authorize Workspace Read");
    let update = fixture
        .operation(
            ResourceKind::Workspace,
            &fixture.identity.workspace_id,
            ResourceAction::Update,
            "fs.write",
        )
        .await
        .expect("authorize Workspace Update");
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        Arc::new(SurrealProcessLedgerStore::new(storage.clone())),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let factory = Arc::new(ObservedFailingFactory::default());
    let coordinator = Arc::new(SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600)),
        factory.clone(),
        Arc::new(RecordingSwarmSink::new()),
        ledger.clone(),
        store.clone(),
    ));
    let service = OperatorChatLaunchService::new(
        coordinator.clone(),
        None::<Arc<handshake_core::model_runtime::ModelCatalog>>,
        Arc::new(SurrealFlightRecorder::new_for_test(7).await.expect("own test recorder")),
    );
    let selection = |provider: &str, model: &str| OperatorChatSelection {
        engine_profile_session: None,
        engine_profile: None,
        lane_kind: OperatorChatLaneKind::Cloud,
        model_id: model.into(),
        cloud_provider: Some(provider.into()),
        cli_provider: None,
        working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        worktree_id: None,
        prompt: "a launch that never reaches its provider".into(),
        owner_session: OWNER_SESSION.into(),
        parent_session_id: "coordinator-session-failed-byok".into(),
        work_packet_id: Some(WP_ID.into()),
        micro_task_id: Some(MT_ID.into()),
    };
    let inspector = storage.test_inspector();

    for (idx, (provider, model)) in [("openai", "gpt-4o-mini"), ("anthropic", "claude-3-5-haiku")]
        .into_iter()
        .enumerate()
    {
        let selected = selection(provider, model);
        let error = create
            .run_with_configured_registry(fixture.capabilities.clone(), async {
                Ok(service.launch_scoped(&selected, &fixture.identity.exact).await)
            })
            .await
            .expect("authenticate Workspace Create")
            .expect_err("the factory refuses the launch");
        // The exact text: the coordinator appends to it when it could not store the failed lane.
        assert!(
            matches!(&error, OperatorChatError::Swarm(SwarmError::FactoryFailed(text))
                if text == FAILING_FACTORY_TEXT),
            "{provider}: {error:?}"
        );
        let request = factory.last_request();
        assert_eq!(factory.counts(), (idx + 1, idx + 1), "{provider}: one attempt and one compensation");
        assert_eq!((coordinator.live_session_count(), coordinator.slot_occupancy()), (0, 0));
        let contract = request.dexterity_launch.as_ref().expect("launch contract");
        let (run_id, lane_id) = (&contract.run_id, &contract.lane_id);
        let consent_id = contract.consent_receipt_ref.clone().expect("consent of the launch");

        // What the operator chat stored before the factory ran.
        let authority = read
            .run(store.replay_cloud_consent_authority(run_id))
            .await
            .expect("the consent of the launch");
        let [consent] = authority.consent_receipts.as_slice() else {
            panic!("{provider}: one consent, found {}", authority.consent_receipts.len());
        };
        assert_eq!(consent.consent_receipt_id, consent_id);
        let session = consent.model_session_id.clone().expect("the consent names a session");
        let consented_model = consent.requested_model_id.clone().expect("the consent names a model");
        assert_eq!(session, format!("swarm-session:{}", request.instance_id));
        assert_eq!(consented_model, format!("model://dexterity/byok_cloud/{model}"));

        let replay = read
            .run_source_read_with_configured_registry(
                fixture.capabilities.clone(),
                store.replay_run(run_id),
            )
            .await
            .expect("the run of the failed launch is stored");
        assert_eq!(replay.run.selected_model_id.as_deref(), Some(consented_model.as_str()));
        assert_eq!(replay.run.failstate_code.as_deref(), Some("factory_failed"));
        assert_eq!(
            replay.run.locus_binding.as_ref().expect("run locus").model_session_id,
            session
        );
        let [lane] = replay.lanes.as_slice() else {
            panic!("{provider}: one lane, found {}", replay.lanes.len());
        };
        assert_eq!((&lane.lane_id, lane.status.clone()), (lane_id, ModelLaneStatus::Failed));
        assert_eq!(lane.restart_generation, 0);
        assert_eq!(lane.model_session_id, session);
        assert_eq!(lane.model_id.as_deref(), Some(consented_model.as_str()));
        assert_eq!(
            lane.locus_binding.as_ref().expect("lane locus").model_session_id,
            session
        );
        assert_eq!(lane.failstate_code.as_deref(), Some("factory_failed"));
        assert_eq!(
            lane.startup_failure_ref,
            Some(format!("startup-failure://dexterity/{run_id}/{lane_id}/factory_failed"))
        );
        assert_eq!(lane.process_ownership_ref, None);
        assert_eq!(
            lane.no_os_process_reason_ref,
            Some(format!("no-os-process://factory-create-failed/{lane_id}"))
        );
        let lanes = stored_kinds(&inspector, "model_lane_authority", "record_kind", run_id).await;
        assert_eq!(lanes, ["lane", "run"], "{provider}");
        assert_eq!(
            stored_kinds(&inspector, "model_lane_cloud_authority", "kind", run_id).await,
            ["cloud_lane", "cloud_run", "consent_receipt", "projection_plan"],
            "{provider}: one binding and no denial"
        );

        let cancelled = update
            .run_with_configured_registry(fixture.capabilities.clone(), async {
                Ok(service
                    .revoke_single_run_cloud_consent_scoped(
                        &consent_id,
                        REVOKED_BY,
                        REVOKED_WHY,
                        &fixture.identity.exact,
                    )
                    .await)
            })
            .await
            .expect("authenticate Workspace Update")
            .expect("the consent of a failed lane can be revoked");
        assert!(cancelled.is_empty(), "{provider}: the lane had ended before: {cancelled:?}");
        let after = read
            .run_source_read_with_configured_registry(
                fixture.capabilities.clone(),
                store.replay_run(run_id),
            )
            .await
            .expect("the run after the revocation");
        assert_eq!(after.lanes, replay.lanes, "{provider}: the lane stays failed");
        assert_eq!(
            stored_kinds(&inspector, "model_lane_cloud_authority", "kind", run_id).await,
            ["cloud_lane", "cloud_run", "consent_receipt", "consent_revocation", "projection_plan"],
            "{provider}"
        );
    }

    // A consent that is withdrawn while the factory works is a true denial. The revocation goes to the store:
    // the one of the coordinator also cancels the pending launch, which then never comes to store a lane.
    let (entered, release) = factory.hold_next();
    let selected = selection("openai", "gpt-4o-mini");
    let launch = create.run_with_configured_registry(fixture.capabilities.clone(), async {
        Ok(service.launch_scoped(&selected, &fixture.identity.exact).await)
    });
    let revoke = async {
        tokio::time::timeout(Duration::from_secs(60), entered.notified())
            .await
            .expect("the launch reaches its factory");
        let consent_id = factory
            .last_request()
            .dexterity_launch
            .and_then(|contract| contract.consent_receipt_ref)
            .expect("consent of the held launch");
        let cancelled = update
            .run_with_configured_registry(
                fixture.capabilities.clone(),
                store.test_commit_cloud_consent_revocation(&consent_id, REVOKED_BY, REVOKED_WHY),
            )
            .await
            .expect("revoke while the factory works");
        assert!(cancelled.is_empty(), "no lane is stored yet: {cancelled:?}");
        release.notify_one();
    };
    let (launched, ()) = tokio::join!(launch, revoke);
    let error = launched
        .expect("authenticate Workspace Create")
        .expect_err("the factory refuses the held launch");
    let contract = factory.last_request().dexterity_launch.expect("launch contract");
    let (run_id, lane_id) = (&contract.run_id, &contract.lane_id);
    let OperatorChatError::Swarm(SwarmError::FactoryFailed(text)) = &error else {
        panic!("the factory failure keeps its class: {error:?}");
    };
    assert!(
        text.starts_with(&format!("{FAILING_FACTORY_TEXT}; its failed lane was not recorded: ")),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "CX-MM-007 cloud lane launch denied for run_id {run_id} lane_id {lane_id}: final cloud launch insertion fence denied: "
        )) && text.contains("ConsentReceipt is revoked"),
        "{text}"
    );
    let lanes = stored_kinds(&inspector, "model_lane_authority", "record_kind", run_id).await;
    assert!(lanes.is_empty(), "a denied launch stores no run and no lane: {lanes:?}");
    assert_eq!(
        stored_kinds(&inspector, "model_lane_cloud_authority", "kind", run_id).await,
        ["consent_denial", "consent_receipt", "consent_revocation", "projection_plan"]
    );
    assert_eq!(factory.counts(), (3, 3));
    assert_eq!((coordinator.live_session_count(), coordinator.slot_occupancy()), (0, 0));

    drop(service);
    drop(coordinator);
    assert!(matches!(
        drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(5)).await,
        LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained,
    ));
    drop(inspector);
    drop(ledger);
    drop(create);
    drop(read);
    drop(update);
    drop(store);
    drop(fixture);
    drop(storage);
    isolated
        .cleanup()
        .await
        .expect("clean the store of the failed BYOK launch");
}

/// The sorted values of `kind_field` in all rows of one run, read as root.
async fn stored_kinds(
    inspector: &SurrealTestInspector,
    table: &str,
    kind_field: &str,
    run_id: &str,
) -> Vec<String> {
    let table = inspector.table_selector(table).await.expect("stored table");
    let of_run = RowFilter::FieldEquals {
        field: table.field("run_id").expect("run id field"),
        value: run_id.into(),
    };
    let mut kinds = inspector
        .project(&table, &[table.field(kind_field).expect("kind field")], of_run)
        .await
        .expect("rows of the run")
        .iter()
        .map(|row| row.values[kind_field].as_str().expect("row kind").to_owned())
        .collect::<Vec<_>>();
    kinds.sort();
    kinds
}

/// Fails every launch like `FailingFactory`, keeps the requests, and can hold one launch before it fails.
#[derive(Default)]
struct ObservedFailingFactory {
    requests: std::sync::Mutex<Vec<SpawnRequest>>,
    compensations: AtomicUsize,
    hold: std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

impl ObservedFailingFactory {
    fn last_request(&self) -> SpawnRequest {
        self.requests
            .lock()
            .expect("request probe")
            .last()
            .cloned()
            .expect("the factory was called")
    }

    /// Attempts and compensations.
    fn counts(&self) -> (usize, usize) {
        (
            self.requests.lock().expect("request probe").len(),
            self.compensations.load(Ordering::SeqCst),
        )
    }

    /// The next launch signals the first value and waits for the second one.
    fn hold_next(&self) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let pair = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        *self.hold.lock().expect("hold probe") = Some(pair.clone());
        pair
    }
}

#[async_trait]
impl ModelSessionFactory for ObservedFailingFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        self.requests.lock().expect("request probe").push(request.clone());
        let held = self.hold.lock().expect("hold probe").take();
        if let Some((entered, release)) = held {
            entered.notify_one();
            release.notified().await;
        }
        Err(SwarmError::FactoryFailed(FAILING_FACTORY_TEXT.into()))
    }

    async fn cancel_pending_create(&self, _request: &SpawnRequest) -> Result<(), SwarmError> {
        self.compensations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// MT-003 acceptance: every lane kind carries owner + exact five-field scope
// ---------------------------------------------------------------------------

/// AC: "All local/cloud/CLI/human/subagent/validator lane launches MUST resolve
/// through the Rust backend SwarmCoordinator/ModelRuntime adapter registry" and
/// HBR-PRIV-001/002/005: every launched model/session resource carries its owner
/// and exact five-field scope, and no foreign context can observe it.
#[tokio::test]
async fn model_lane_launch_all_lane_kinds_carry_owner_and_exact_scope() {
    // CG-32: the R172-24 authenticated setup (real account, canonical workspace, record-user
    // Create for launches, Workspace Read for reads); assertions unchanged.
    let (harness, auth) = authenticated_launch_harness("all-lane-kinds").await;
    let read = auth.read_on(&harness.storage, &harness.exact).await;
    let nav = auth.navigation_on(&harness.storage, &harness.exact).await;
    let foreign = real_foreign_account_context(&harness, &auth, "all-lane-kinds").await;
    // MT-172 validator FAIL_V1 B5: every HBR-PRIV-005 dimension, each a real authenticated context.
    let mut foreign_contexts = vec![("owner account", foreign)];
    foreign_contexts.extend(real_one_dimension_foreign_contexts(&harness, &auth, "all-lane-kinds").await);
    let registry = DexterityLaunchAdapterRegistry::standard();
    let (ledger, drain) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig {
            capacity: 256,
            ..LedgerBatcherConfig::default()
        },
        Arc::new(NoopOverflowSink),
    )
    .expect("manual process ledger");
    // The coordinator awaits durable process-ledger ACKs (START/STOP); an undrained manual drain
    // can never produce them (PROCESS_LEDGER_DURABILITY_ACK_TIMEOUT), so pump the real drain path.
    let _pumped_drain = handshake_core::process_ledger::PumpedProcessLedgerDrain::start(drain);
    let loads = Arc::new(AtomicUsize::new(0));
    let unloads = Arc::new(AtomicUsize::new(0));
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        // The default 5-minute lease is shorter than this test body. Each case allocates its
        // own embedded store (~177s to bootstrap) and then walks every adapter kind, so the
        // no-OS authority session was expiring mid-test and failing with "lease is expired"
        // before the assertions ran. Lease expiry has its own dedicated coverage; what this
        // test proves is that every lane kind carries owner and exact five-field scope, so the
        // lease is widened here rather than weakening the product default.
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600)),
        Arc::new(DexterityLaunchProofFactory {
            ledger: ledger.clone(),
            loads: loads.clone(),
            unloads: unloads.clone(),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    );

    let expected_scope = expected_scope_values(&harness.exact);
    let exact_reader = harness.exact_reader();
    let mut authority_instance_id = None;
    let mut covered = Vec::new();

    for (idx, adapter_kind) in supported_adapters().into_iter().enumerate() {
        let raw_launch = launch_request(adapter_kind.clone(), idx, ModelLaneStatus::Ready);
        let launch = registry
            .normalize(raw_launch.clone())
            .expect("registered Dexterity adapter normalizes");

        let (run, lane): (ModelLaneRunRecord, ModelLaneRecord) =
            if adapter_uses_no_os_runtime(&adapter_kind) {
                let caller = coordinator
                    .authorize_no_os_model_lane(
                        &raw_launch,
                        authority_instance_id.expect("a process-backed authority session is live"),
                    )
                    .expect("live Dexterity authority session issues the no-OS caller receipt");
                auth.create
                    .run_with_configured_registry(auth.capabilities.clone(), async {
                        Ok(coordinator.launch_no_os_model_lane(raw_launch, caller).await)
                    })
                    .await
                    .expect("authenticate Workspace Create")
                    .expect("no-OS Dexterity lane launches through SwarmCoordinator")
            } else {
                let spawn = spawn_request_for_adapter(
                    adapter_kind.clone(),
                    idx,
                    spawn_contract_from_normalized(&launch),
                );
                let instance_id = spawn.instance_id;
                let spawned = auth
                    .create
                    .run_with_configured_registry(auth.capabilities.clone(), async {
                        seed_cloud_launch_authority(&harness.store, &spawn, &adapter_kind, idx)
                            .await;
                        Ok(coordinator.spawn_session(spawn).await)
                    })
                    .await
                    .expect("authenticate Workspace Create")
                    .expect("process-backed Dexterity lane launches through SwarmCoordinator");
                assert_eq!(spawned, instance_id);
                assert!(
                    coordinator.session_runtime(instance_id).is_some(),
                    "the launched runtime is exposed only after the launch record commits"
                );
                authority_instance_id.get_or_insert(instance_id);
                let replay = read
                    .run(harness.store.replay_run(&launch.run_id))
                    .await
                    .expect("spawn_session launch replay exists");
                assert_eq!(replay.lanes.len(), 1);
                (replay.run, replay.lanes.into_iter().next().unwrap())
            };

        // --- normalized launch-adapter output contract, every lane kind ---
        assert!(
            lane.event_ledger_event_id
                .starts_with(MODEL_LANE_EVENT_ID_PREFIX),
            "adapter {adapter_kind:?} lane must carry a canonical embedded EventLedger receipt: {}",
            lane.event_ledger_event_id
        );
        assert!(lane.event_ledger_seq > 0);
        assert_eq!(run.event_ledger_stream_id, launch.event_ledger_stream_id);
        assert_eq!(lane.event_ledger_stream_id, launch.event_ledger_stream_id);
        assert!(lane.capability_negotiation_ref.is_some());
        assert!(lane.provider_feature_profile_ref.is_some());
        assert!(lane.requested_execution_policy_ref.is_some());
        assert!(lane.effective_execution_policy_ref.is_some());
        for (reference, beginning) in [
            (&lane.cancellation_ref, "cancel-token://"),
            (&lane.reclaim_policy_ref, "reclaim-policy://"),
            (&lane.terminal_status_mapping_ref, "terminal-status://session-broker/"),
        ] {
            assert!(
                reference.as_deref().is_some_and(|value| value.starts_with(beginning)),
                "adapter {adapter_kind:?}: {reference:?} starts with {beginning}"
            );
        }
        assert_eq!(lane.owner_session, OWNER_SESSION);
        assert_eq!(lane.trace_id, format!("trace-mt003-{idx}"));
        if matches!(
            lane.runtime_binding,
            RuntimeBinding::Local | RuntimeBinding::Cloud | RuntimeBinding::CliBridge
        ) {
            assert!(lane
                .process_ownership_ref
                .as_deref()
                .expect("process-backed lane has an ownership ref")
                .starts_with("process-ledger://"));
            assert!(lane.no_os_process_reason_ref.is_none());
        } else {
            assert!(lane.process_ownership_ref.is_none());
            assert!(
                lane.no_os_process_reason_ref
                    .as_deref()
                    .expect("no-OS lane declares an explicit no-process equivalent")
                    .starts_with("no-os-process://"),
                "adapter {adapter_kind:?} must record an explicit no-OS-process equivalent"
            );
        }

        // --- HBR-PRIV-001/002: the launched resource is durably owner-stamped ---
        for aggregate_id in [run.run_id.as_str(), lane.lane_id.as_str()] {
            assert_eq!(
                harness.persisted_scope(aggregate_id).await,
                expected_scope,
                "adapter {adapter_kind:?} must stamp the server-owned five-field scope on {aggregate_id} before launch publication"
            );
        }
        // --- every scoped durable mutation appends the canonical EventLedger ---
        for (aggregate, event_id) in [
            ("ModelLaneRun", run.event_ledger_event_id.as_str()),
            ("ModelLane", lane.event_ledger_event_id.as_str()),
        ] {
            assert_eq!(
                harness.ledger_event_scope(event_id).await,
                expected_scope,
                "{aggregate} EventLedger event {event_id} lost exact launch attribution"
            );
        }
        let receipts = read
            .run(harness.store.test_scoped_authority_receipts(&launch.run_id, 16))
            .await
            .expect("scoped launch receipts");
        assert_eq!(
            receipts
                .iter()
                .map(|receipt| receipt.record_kind.as_str())
                // The checkpoint of the launch can come later; `first_checkpoints` below waits for it.
                .filter(|kind| *kind != "recovery_checkpoint")
                .collect::<Vec<_>>(),
            vec!["run", "lane"],
            "adapter {adapter_kind:?} must append exactly one run and one lane event atomically"
        );
        assert_eq!(
            harness.first_checkpoints(&launch.run_id).await,
            [format!("checkpoint-{}", lane.event_ledger_event_id)],
            "adapter {adapter_kind:?}: the launch is followed by one checkpoint of its lane"
        );

        // --- positive access: the exact launch owner sees its own lane ---
        read.run(exact_reader.replay_run(&launch.run_id))
            .await
            .expect("the exact launch owner must replay its own lane");
        nav.run(exact_reader.navigation_by_lane(&lane.lane_id))
            .await
            .expect("the exact launch owner must navigate its own live lane");
        nav.run(exact_reader.navigation_by_lookup(ModelLaneNavigationLookup {
            event_ledger_event_id: Some(lane.event_ledger_event_id.clone()),
            ..Default::default()
        }))
        .await
        .expect("the exact launch owner must navigate its own EventLedger authority");

        // --- HBR-PRIV-005: a real authenticated foreign context per dimension observes absence ---
        let receipts_before_probes = read
            .run(harness.store.test_scoped_authority_receipts(&launch.run_id, 16))
            .await
            .expect("scoped launch receipts before the foreign probes");
        for (dimension, foreign) in &foreign_contexts {
            let dimension = *dimension;
            let foreign_store = &foreign.store;
            assert_absent_without_scope_leak(
                foreign.read.run(foreign_store.replay_run(&launch.run_id)).await,
                dimension,
                &harness.exact,
            );
            let foreign_lane = foreign.nav.run(foreign_store.navigation_by_lane(&lane.lane_id)).await;
            // The foreign response is byte-identical to the owner's response for a lane that does not exist.
            let nonexistent = nav.run(harness.store.navigation_by_lane("lane-hbr-priv-005-nonexistent")).await;
            assert_eq!(
                format!("{:?} / {}", foreign_lane.as_ref().err(), foreign_lane.as_ref().err().map(ToString::to_string).unwrap_or_default()),
                format!("{:?} / {}", nonexistent.as_ref().err(), nonexistent.as_ref().err().map(ToString::to_string).unwrap_or_default()),
                "foreign {dimension} navigation must be byte-identical to a nonexistent lane"
            );
            assert_absent_without_scope_leak(foreign_lane, dimension, &harness.exact);
            let denial = assert_absent_without_scope_leak(
                foreign.nav.run(foreign_store.navigation_by_lookup(ModelLaneNavigationLookup {
                    event_ledger_event_id: Some(lane.event_ledger_event_id.clone()),
                    ..Default::default()
                }))
                .await,
                dimension,
                &harness.exact,
            );
            assert!(
                !denial.contains(&run.run_id) && !denial.contains(&lane.lane_id),
                "foreign {dimension} EventLedger lookup leaked hidden launch metadata: {denial}"
            );
        }
        // The denials mutate nothing: the exact owner's receipts and durable stamps are unchanged.
        assert_eq!(
            read.run(harness.store.test_scoped_authority_receipts(&launch.run_id, 16))
                .await
                .expect("scoped launch receipts after the foreign probes"),
            receipts_before_probes,
            "adapter {adapter_kind:?}: foreign probes must not mutate the launch's authority receipts"
        );
        for aggregate_id in [run.run_id.as_str(), lane.lane_id.as_str()] {
            assert_eq!(
                harness.persisted_scope(aggregate_id).await,
                expected_scope,
                "adapter {adapter_kind:?}: foreign probes must not retarget {aggregate_id}"
            );
        }
        covered.push(adapter_kind);
    }

    assert_eq!(
        covered,
        supported_adapters(),
        "every declared lane kind must be launched and proven in order"
    );
    coordinator
        .drain_all()
        .await
        .expect("drain the all-lane-kind proof");
    drop(foreign_contexts);
    drop(read);
    drop(auth);
    harness.cleanup().await;
}

/// A lane names how it is cancelled, reclaimed and ended. Without one of these a launch is refused and stores nothing.
/// A subagent whose start failed is stored as a failed lane that can be reclaimed, and no runtime is loaded for it.
#[tokio::test]
async fn a_launch_names_its_cleanup_and_a_failed_subagent_start_is_stored_as_reclaimable() {
    let (harness, auth) = authenticated_launch_harness("launch-cleanup").await;
    let read = auth.read_on(&harness.storage, &harness.exact).await;
    let registry = DexterityLaunchAdapterRegistry::standard();
    let kind = DexterityLaunchAdapterKind::LocalModelRuntime;
    let fields = ["cancellation_ref", "reclaim_policy_ref", "terminal_status_mapping_ref"];
    for (idx, missing) in fields.into_iter().enumerate() {
        let mut launch = registry.normalize(launch_request(kind.clone(), idx, ModelLaneStatus::Ready))
            .expect("the adapter fills in the cleanup of the lane");
        let field = match missing {
            "cancellation_ref" => &mut launch.cancellation_ref,
            "reclaim_policy_ref" => &mut launch.reclaim_policy_ref,
            _ => &mut launch.terminal_status_mapping_ref,
        };
        assert!(field.take().is_some(), "{missing}");
        let run_id = launch.run_id.clone();
        let refused = auth.create
            .run_with_configured_registry(auth.capabilities.clone(), harness.store.record_normalized_launch(launch))
            .await
            .expect_err("a launch without its cleanup is refused");
        assert!(
            matches!(&refused, ModelLaneError::InvalidInput(reason) if *reason == format!("{missing} is required")),
            "{refused}"
        );
        let replay = read.run(harness.store.replay_run(&run_id)).await;
        assert!(matches!(&replay, Err(ModelLaneError::NotFound(_))), "{missing}: {replay:?}");
    }

    let (ledger, drain) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig { capacity: 256, ..LedgerBatcherConfig::default() },
        Arc::new(NoopOverflowSink),
    )
    .expect("manual process ledger");
    let _pumped_drain = handshake_core::process_ledger::PumpedProcessLedgerDrain::start(drain);
    let loads = Arc::new(AtomicUsize::new(0));
    let unloads = Arc::new(AtomicUsize::new(0));
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600)),
        Arc::new(DexterityLaunchProofFactory { ledger: ledger.clone(), loads: loads.clone(), unloads: unloads.clone() }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    );
    // The live session that vouches for the subagent.
    let launch = registry
        .normalize(launch_request(kind.clone(), 3, ModelLaneStatus::Ready))
        .expect("normalize the local launch");
    let spawn = spawn_request_for_adapter(kind, 3, spawn_contract_from_normalized(&launch));
    let authority = auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async { Ok(coordinator.spawn_session(spawn).await) })
        .await
        .expect("authenticate Workspace Create")
        .expect("start the local session");
    let loaded = loads.load(Ordering::SeqCst);

    let mut failed = launch_request(DexterityLaunchAdapterKind::Subagent, 4, ModelLaneStatus::Failed);
    failed.startup_failure_code = Some("startup_failed".into());
    failed.startup_failure_ref = Some("startup-failure://mt003/4".into());
    failed.reason_ref = Some("reason://mt003/4/subagent-startup".into());
    let caller = coordinator
        .authorize_no_os_model_lane(&failed, authority)
        .expect("the live session authorizes the subagent");
    let (run, lane) = auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.launch_no_os_model_lane(failed, caller).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("store the failed start of the subagent");
    assert_eq!(loads.load(Ordering::SeqCst), loaded, "no runtime is loaded for a subagent");
    assert_eq!((&lane.status, &lane.recovery_state), (&ModelLaneStatus::Failed, &ModelLaneRecoveryState::Reclaimable));
    assert_eq!(lane.failstate_code.as_deref(), Some("startup_failed"));
    assert_eq!(lane.startup_failure_ref.as_deref(), Some("startup-failure://mt003/4"));
    assert_eq!(lane.reason_ref.as_deref(), Some("reason://mt003/4/subagent-startup"));
    let replay = read.run(harness.store.replay_run(&run.run_id)).await.expect("replay the run of the subagent");
    assert_eq!(replay.lanes, vec![lane]);
    assert_eq!(harness.checkpoints(&run.run_id).await, Vec::<String>::new(), "a failed start has no checkpoint");

    coordinator.drain_all().await.expect("end the local session");
    drop(read);
    drop(auth);
    harness.cleanup().await;
}

/// Red when the end of a lane has no checkpoint, when a slow checkpoint of a launch is given up or stored twice, or when a
/// checkpoint that never finishes stops a launch, an end or the shutdown, or turns up as an error of one of them.
#[tokio::test]
async fn an_ended_lane_is_checkpointed_and_a_stalled_checkpoint_changes_no_launch_end_or_shutdown() {
    let (harness, auth) = authenticated_launch_harness("launch-checkpoints").await;
    let read = auth.read_on(&harness.storage, &harness.exact).await;
    let registry = DexterityLaunchAdapterRegistry::standard();
    let kind = DexterityLaunchAdapterKind::LocalModelRuntime;
    let (ledger, drain) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig { capacity: 256, ..LedgerBatcherConfig::default() },
        Arc::new(NoopOverflowSink),
    )
    .expect("manual process ledger");
    let _pumped_drain = handshake_core::process_ledger::PumpedProcessLedgerDrain::start(drain);
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600)),
        Arc::new(DexterityLaunchProofFactory {
            ledger: ledger.clone(),
            loads: Arc::new(AtomicUsize::new(0)),
            unloads: Arc::new(AtomicUsize::new(0)),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    );
    let start = async |idx: usize| {
        let launch = registry
            .normalize(launch_request(kind.clone(), idx, ModelLaneStatus::Ready))
            .expect("normalize the local launch");
        let spawn = spawn_request_for_adapter(kind.clone(), idx, spawn_contract_from_normalized(&launch));
        let session = auth.create
            .run_with_configured_registry(auth.capabilities.clone(), async { Ok(coordinator.spawn_session(spawn).await) })
            .await
            .expect("authenticate Workspace Create")
            .expect("start the local session");
        (session, launch.run_id)
    };
    let cancel = async |session| {
        auth.create
            .run_with_configured_registry(auth.capabilities.clone(), async {
                Ok(coordinator.cancel_session(session, "the test ends it").await)
            })
            .await
            .expect("authenticate Workspace Create")
            .expect("end the session");
    };
    let lane = async |run_id: &str| {
        let replay = read.run(harness.store.replay_run(run_id)).await.expect("read the run");
        replay.lanes.into_iter().next().expect("its lane")
    };

    let (session, run_id) = start(0).await;
    let launched = lane(&run_id).await;
    harness.first_checkpoints(&run_id).await;
    cancel(session).await;
    let ended = lane(&run_id).await;
    assert_eq!(ended.status, ModelLaneStatus::Cancelled);
    assert_eq!(
        harness.checkpoints(&run_id).await,
        [&launched, &ended].map(|lane| format!("checkpoint-{}", lane.event_ledger_event_id))
    );

    coordinator.stall_checkpoints_for_test(true);
    let (session, late) = start(4).await;
    assert_eq!(harness.checkpoints(&late).await, Vec::<String>::new(), "the launch did not wait for it");
    coordinator.stall_checkpoints_for_test(false);
    let expected = [format!("checkpoint-{}", lane(&late).await.event_ledger_event_id)];
    assert_eq!(harness.first_checkpoints(&late).await, expected);
    cancel(session).await;

    coordinator.stall_checkpoints_for_test(true);
    let (session, cancelled) = start(1).await;
    cancel(session).await;
    let (_, first) = start(2).await;
    let (_, second) = start(3).await;
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async { Ok(coordinator.drain_all().await) })
        .await
        .expect("authenticate Workspace Create")
        .expect("a checkpoint that is left out is no error of the shutdown");
    for run_id in [&cancelled, &first, &second] {
        assert_eq!(lane(run_id).await.status, ModelLaneStatus::Cancelled, "{run_id}");
        assert_eq!(harness.checkpoints(run_id).await, Vec::<String>::new(), "{run_id}");
    }
    drop(read);
    drop(auth);
    harness.cleanup().await;
}

/// Replaces the four cases of `model_lane_launch_rejects_direct_endpoint_frontend_tauri_and_terminal_bypass` that no
/// test named any more. The coordinator refuses a launch without a work packet before the factory is called, a lane
/// without a process whose owner is not the owner of the live session, a caller receipt that is used for another
/// owner, adapter, run or lane, and a caller receipt whose session has ended. None of them stores a run.
///
/// Not proven here: an expired lease, and a lane without a process that the operator starts directly.
#[tokio::test]
async fn a_launch_without_work_packet_owner_binding_or_live_authority_is_refused_and_stores_nothing() {
    let (harness, auth) = authenticated_launch_harness("launch-refusals").await;
    let read = auth.read_on(&harness.storage, &harness.exact).await;
    let registry = DexterityLaunchAdapterRegistry::standard();
    let local = DexterityLaunchAdapterKind::LocalModelRuntime;
    let batcher = || {
        LedgerBatcher::manual_for_tests(
            LedgerBatcherConfig { capacity: 256, ..LedgerBatcherConfig::default() },
            Arc::new(NoopOverflowSink),
        )
        .expect("manual process ledger")
    };
    let assert_not_stored = async |run_id: &str| {
        let replay = read.run(harness.store.replay_run(run_id)).await;
        assert!(matches!(&replay, Err(ModelLaneError::NotFound(_))), "{run_id}: {replay:?}");
    };

    let (ledger, _drain) = batcher();
    let calls = Arc::new(AtomicUsize::new(0));
    let preflight = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(1)),
        Arc::new(CountingFactory { calls: calls.clone() }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    );
    let launch = registry
        .normalize(launch_request(local.clone(), 2, ModelLaneStatus::Ready))
        .expect("normalize the launch without a work packet");
    let mut spawn = spawn_request_for_adapter(local.clone(), 2, spawn_contract_from_normalized(&launch));
    spawn.wp_id = None;
    let refused = auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async { Ok(preflight.spawn_session(spawn).await) })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("a launch without a work packet is refused");
    assert!(
        matches!(&refused, SwarmError::LedgerFailed(reason)
            if reason.contains("Dexterity launch requires SpawnRequest::wp_id")),
        "{refused}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "refused before the factory");
    assert_not_stored(&launch.run_id).await;

    let (ledger, drain) = batcher();
    let _pumped_drain = handshake_core::process_ledger::PumpedProcessLedgerDrain::start(drain);
    let loads = Arc::new(AtomicUsize::new(0));
    let unloads = Arc::new(AtomicUsize::new(0));
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600)),
        Arc::new(DexterityLaunchProofFactory { ledger: ledger.clone(), loads: loads.clone(), unloads: unloads.clone() }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    );
    let launch = registry
        .normalize(launch_request(local.clone(), 3, ModelLaneStatus::Ready))
        .expect("normalize the local launch");
    let spawn = spawn_request_for_adapter(local, 3, spawn_contract_from_normalized(&launch));
    let authority = auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async { Ok(coordinator.spawn_session(spawn).await) })
        .await
        .expect("authenticate Workspace Create")
        .expect("start the session that vouches for the subagent");

    let subagent = launch_request(DexterityLaunchAdapterKind::Subagent, 4, ModelLaneStatus::Ready);
    let mut forged = subagent.clone();
    forged.owner_session = "FORGED-MT003".into();
    let refused = coordinator
        .authorize_no_os_model_lane(&forged, authority)
        .expect_err("the session does not vouch for another owner");
    assert!(
        matches!(&refused, SwarmError::LedgerFailed(reason) if *reason
            == format!("Dexterity no-OS authority owner {OWNER_SESSION} does not match lane owner FORGED-MT003")),
        "{refused}"
    );

    let caller = coordinator
        .authorize_no_os_model_lane(&subagent, authority)
        .expect("the live session vouches for the subagent");
    let validator = launch_request(DexterityLaunchAdapterKind::Validator, 4, ModelLaneStatus::Ready);
    let mut other_run = subagent.clone();
    other_run.run_id = "run-mt003-other".into();
    let mut other_lane = subagent.clone();
    other_lane.lane_id = "lane-mt003-other".into();
    for (request, expected) in [
        (forged, "caller_session"),
        (validator, "caller adapter"),
        (other_run, "caller receipt is bound to run_id"),
        (other_lane, "caller receipt is bound to run_id"),
    ] {
        let run_id = request.run_id.clone();
        let refused = auth.create
            .run_with_configured_registry(auth.capabilities.clone(), async {
                Ok(coordinator.launch_no_os_model_lane(request, caller.clone()).await)
            })
            .await
            .expect("authenticate Workspace Create")
            .expect_err("the caller receipt holds for one owner, adapter, run and lane");
        assert!(
            matches!(&refused, SwarmError::LedgerFailed(reason)
                if reason.starts_with(&format!("Dexterity no-OS {expected}"))),
            "{expected}: {refused}"
        );
        assert_not_stored(&run_id).await;
    }
    let run_id = subagent.run_id.clone();
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.launch_no_os_model_lane(subagent, caller).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("the same receipt starts the lane that it names");
    read.run(harness.store.replay_run(&run_id)).await.expect("the named lane is stored");

    let late = launch_request(DexterityLaunchAdapterKind::Subagent, 5, ModelLaneStatus::Ready);
    let late_run = late.run_id.clone();
    let caller = coordinator
        .authorize_no_os_model_lane(&late, authority)
        .expect("the session is still live");
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.cancel_session(authority, "the session ends before its receipt is used").await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("end the session");
    let refused = auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.launch_no_os_model_lane(late, caller).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("a receipt does not outlive its session");
    assert!(matches!(&refused, SwarmError::UnknownInstance(id) if *id == authority), "{refused}");
    assert_not_stored(&late_run).await;
    assert_eq!((loads.load(Ordering::SeqCst), unloads.load(Ordering::SeqCst)), (1, 1));

    coordinator.drain_all().await.expect("nothing is left to end");
    drop(read);
    drop(auth);
    harness.cleanup().await;
}

/// A run of each product launch path is found by the bundle id that only the run itself stores: neither path
/// records a handoff. The prompt of an operator chat is found as the payload of its plain message.
#[test]
fn product_launched_runs_are_found_by_their_own_bundle_id_and_the_chat_prompt_by_its_artifact() {
    large_stack_support::run_on_large_stack(
        "product_launched_runs_are_found_by_their_own_bundle_id_and_the_chat_prompt_by_its_artifact",
        large_stack_support::Flavor::CurrentThread,
        product_launched_runs_are_found_by_their_own_bundle_id_and_the_chat_prompt_by_its_artifact_body,
    );
}

async fn product_launched_runs_are_found_by_their_own_bundle_id_and_the_chat_prompt_by_its_artifact_body() {
    let (harness, auth) = authenticated_launch_harness("bundle-id-lookups").await;
    let read = auth.read_on(&harness.storage, &harness.exact).await;
    let nav = auth.navigation_on(&harness.storage, &harness.exact).await;
    let (ledger, drain) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig {
            capacity: 256,
            ..LedgerBatcherConfig::default()
        },
        Arc::new(NoopOverflowSink),
    )
    .expect("manual process ledger");
    // The coordinator waits for durable process-ledger ACKs, which only the real drain path produces.
    let _pumped_drain = handshake_core::process_ledger::PumpedProcessLedgerDrain::start(drain);
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        // As in the all-lane-kinds test: the default 5-minute lease can be shorter than debug-build launches.
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600)),
        Arc::new(DexterityLaunchProofFactory {
            ledger: ledger.clone(),
            loads: Arc::new(AtomicUsize::new(0)),
            unloads: Arc::new(AtomicUsize::new(0)),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    );
    let exact_reader = harness.exact_reader();

    let dexterity_parent = "coordinator-session-mt172-dexterity-lookup";
    let spawn = DexterityLaunchContract::attach_to_spawn_request(
        SpawnRequest::new(
            ModelInstanceId::new(ModelId::new_v7(), 900),
            RuntimeAdapterBinding::LlamaCpp,
            OWNER_SESSION,
            dexterity_parent,
        ),
        WP_ID,
        MT_ID,
    )
    .expect("the default Dexterity launch contract");
    let dexterity_run_id = spawn
        .dexterity_launch
        .as_ref()
        .expect("attached Dexterity launch contract")
        .run_id
        .clone();
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.spawn_session(spawn).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("Dexterity launches a run with its own bundle id");

    let chat_parent = "coordinator-session-mt172-chat-lookup";
    let chat = handshake_core::swarm_orchestration::operator_chat::OperatorChatLaunchService::new(
        Arc::new(coordinator.clone()),
        None::<Arc<handshake_core::model_runtime::ModelCatalog>>,
        Arc::new(
            handshake_core::flight_recorder::surreal::SurrealFlightRecorder::new_for_test(7).await
                .expect("own test recorder"),
        ),
    );
    let selection = handshake_core::swarm_orchestration::operator_chat::OperatorChatSelection {
        engine_profile_session: None,
        engine_profile: None,
        lane_kind: handshake_core::swarm_orchestration::operator_chat::OperatorChatLaneKind::Subagent,
        model_id: "subagent-context-lookup".into(),
        cloud_provider: None,
        cli_provider: None,
        working_dir: "context-lookup".into(),
        worktree_id: None,
        prompt: "find this run by its bundle id".into(),
        owner_session: OWNER_SESSION.into(),
        parent_session_id: chat_parent.into(),
        work_packet_id: Some(WP_ID.into()),
        micro_task_id: Some(MT_ID.into()),
    };
    let chat_run_id = auth
        .create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(chat.launch_scoped(&selection, &harness.exact).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("operator chat launches a run without a process")
        .run_id;

    for (bundle, run_id) in [
        (format!("context-bundle://dexterity/{dexterity_parent}"), &dexterity_run_id),
        (format!("context-bundle://operator-chat/{chat_parent}"), &chat_run_id),
    ] {
        let found = nav
            .run(exact_reader.navigation_by_lookup(ModelLaneNavigationLookup {
                context_bundle_id: Some(bundle.clone()),
                ..Default::default()
            }))
            .await
            .unwrap_or_else(|error| panic!("the owner finds the run by {bundle}: {error}"));
        assert_eq!(&found.run.as_ref().expect("run").run_id, run_id);
        assert_eq!(
            (found.lookup_kind.as_str(), &found.lookup_ref),
            ("context_bundle_id", &bundle),
            "the answer names the request, not the run id"
        );
        assert!(found.context_handoffs.is_empty());
    }
    let replay = read
        .run(harness.store.replay_run(&chat_run_id))
        .await
        .expect("replay the operator chat run");
    assert_eq!(replay.messages.len(), 1, "the prompt is the only message");
    let prompt_ref = replay.messages[0].payload_ref.clone();
    let prompt = nav
        .run(exact_reader.navigation_by_lookup(ModelLaneNavigationLookup {
            artifact_ref: Some(prompt_ref.clone()),
            ..Default::default()
        }))
        .await
        .expect("the owner finds the prompt of the operator chat");
    assert_eq!(prompt.run.as_ref().expect("run").run_id, chat_run_id);
    assert_eq!(
        (prompt.lookup_kind.as_str(), &prompt.lookup_ref),
        ("artifact_ref", &prompt_ref)
    );
    assert_eq!((prompt.artifacts.len(), prompt.messages.len()), (1, 1));
    assert_eq!(prompt.messages[0].message_id, replay.messages[0].message_id);

    coordinator
        .drain_all()
        .await
        .expect("drain the bundle id lookup proof");
    drop(read);
    drop(nav);
    drop(auth);
    harness.cleanup().await;
}

// ---------------------------------------------------------------------------
// MT-003 acceptance: HBR-PRIV-006 revocation / context switch on a live launch
// ---------------------------------------------------------------------------

/// AC (V5 remediation, `still_owed`): "HBR-PRIV-006 revocation/context-switch
/// behaviour for a live launch". A foreign context switch must not retarget or
/// terminate a live launch, and an authorized revocation must terminate it
/// without mutating its immutable original attribution.
#[test]
fn model_lane_launch_revocation_and_context_switch_fail_closed_on_a_live_launch() {
    large_stack_support::run_on_large_stack(
        "model_lane_launch_revocation_and_context_switch_fail_closed_on_a_live_launch",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        model_lane_launch_revocation_and_context_switch_fail_closed_on_a_live_launch_body,
    );
}

async fn model_lane_launch_revocation_and_context_switch_fail_closed_on_a_live_launch_body() {
    use handshake_core::api::{
        account_scope::ProductLocalResourceScope, operator_chat, workspaces,
    };
    use handshake_core::capabilities::CapabilityRegistry;
    use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
    use handshake_core::process_ledger::{
        drain_and_join_ledger_writer, LedgerDrainJoinOutcome, LedgerEventKind, ReclaimResourceScope,
    };
    use handshake_core::storage::surreal::{
        resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind},
        SurrealDatabase, SurrealProcessLedgerStore, SurrealStorageError, SurrealSwarmOutboxStore,
    };
    use handshake_core::swarm_orchestration::events::{DurableSwarmFrBridge, SwarmFrEventId};
    use handshake_core::swarm_orchestration::operator_chat::OperatorChatLaunchService;
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
    use handshake_core::AccountBootstrapState;
    use sha2::{Digest, Sha256};
    use surrealdb::types::{RecordId, ToSql};
    use uuid::Uuid;

    let isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("own cancellation store");
    let storage = isolated.storage().clone();
    let account = account_session_support::AccountFixture::install(&storage).await;
    let capabilities = Arc::new(CapabilityRegistry::new());
    let bootstrap = AccountBootstrapState::new(
        Arc::new(SurrealDatabase::new(storage.clone())),
        storage.clone(),
        capabilities.clone(),
    );
    let workspace = cancellation_proof_post(
        &workspaces::bootstrap_routes(bootstrap.clone()),
        &account,
        "/workspaces",
        json!({"name": "Isolated live cancellation"}),
        axum::http::StatusCode::CREATED,
    )
    .await;
    let workspace_id = workspace["id"]
        .as_str()
        .expect("workspace producer returned canonical ID");
    let scope = ResourceScope::new(
        OwnerAccountId::from_uuid(Uuid::parse_str(&account.account_id).expect("owner UUID")),
        ActorPrincipalId::from_uuid(Uuid::parse_str(&account.principal_id).expect("actor UUID")),
    )
    .with_session(AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&account.session_id).expect("session UUID"),
    ))
    .with_access_space(AccessSpaceRef::from_uuid(
        Uuid::parse_str(&account.access_space_id).expect("access space UUID"),
    ))
    .with_workspace(WorkspaceScopeRef::new(workspace_id).expect("created workspace"));
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
        .expect("complete native account workspace scope");
    let lifecycle = storage.resource_access_lifecycle();
    register_active_context(&lifecycle, &scope);
    let store = ModelLaneStore::new_scoped_with_lifecycle(
        storage.clone(),
        scope.clone(),
        lifecycle.clone(),
    );
    let request = |action, capability: &str| AuthorizationRequest {
        session_token: account.session_token.clone(),
        channel_binding_hash: Some(hex::encode(Sha256::digest(
            account.binding_token().as_bytes(),
        ))),
        capability_id: capability.to_owned(),
        resource_kind: ResourceKind::Workspace,
        external_resource_id: workspace_id.to_owned(),
        action,
    };
    let create = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        request(ResourceAction::Create, "fs.write"),
        exact.clone(),
    )
    .await
    .expect("authorize canonical workspace Create");
    let read = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        request(ResourceAction::Read, "fs.read"),
        exact.clone(),
    )
    .await
    .expect("authorize canonical workspace Read");
    let harness = Harness {
        isolated,
        storage,
        scope,
        exact: exact.clone(),
        lifecycle,
        store,
    };

    let ledger_store = Arc::new(SurrealProcessLedgerStore::new(harness.storage.clone()));
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        ledger_store.clone(),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let outbox = SurrealSwarmOutboxStore::new_exact(harness.storage.clone(), exact.clone());
    outbox
        .prepare()
        .await
        .expect("prepare scoped durable outbox");
    let (bridge, outbox_drain) = DurableSwarmFrBridge::spawn_outbox_only(outbox.clone(), 32);
    let vault = Arc::new(InMemorySecretsVault::default());
    let vault_key = "r172-25-isolated-provider";
    vault
        .put(vault_key, "inert test credential")
        .expect("initialize isolated vault");
    let cloud_builds = Arc::new(AtomicUsize::new(0));
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let cloud = CloudLaneFactoryConfig {
        openai: Some(Arc::new(NoEgressCloudBuilder::new(
            ProviderKind::ByokCloud,
            vault,
            vault_key,
            cloud_builds.clone(),
            provider_calls.clone(),
        ))),
        ..CloudLaneFactoryConfig::unconfigured()
    };
    let coordinator = Arc::new(build_production_swarm_coordinator(
        ledger.clone(),
        cloud,
        harness.store.clone(),
        Some(2),
        Uuid::now_v7(),
        move |event| bridge.emit(event),
    ));
    let recorder = Arc::new(SurrealFlightRecorder::new_for_test(7).await.expect("own test recorder"));
    let service = Arc::new(OperatorChatLaunchService::new(
        coordinator.clone(),
        None::<Arc<handshake_core::model_runtime::ModelCatalog>>,
        recorder.clone(),
    ));
    let mounted_router = |mounted_scope| {
        operator_chat::scoped_routes(
            operator_chat::OperatorChatState::production()
                .with_account_bootstrap(bootstrap.clone())
                .with_launch_service(service.clone())
                .with_recorder(recorder.clone()),
        )
        .layer(axum::Extension(
            ProductLocalResourceScope::from_exact(mounted_scope)
                .expect("mount the selected native context"),
        ))
        .layer(axum::Extension(harness.lifecycle.clone()))
    };
    let router = mounted_router(exact.clone());

    let idx = 0usize;
    let raw = launch_request(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        idx,
        ModelLaneStatus::Ready,
    );
    let normalized = DexterityLaunchAdapterRegistry::standard()
        .normalize(raw)
        .expect("cloud launch normalizes");
    let spawn = spawn_request_for_adapter(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        idx,
        spawn_contract_from_normalized(&normalized),
    );
    let instance_id = spawn.instance_id;
    let contract = spawn
        .dexterity_launch
        .as_ref()
        .expect("cloud launch retains its contract")
        .clone();
    create
        .run_with_configured_registry(capabilities.clone(), async {
            seed_cloud_launch_authority(
                &harness.store,
                &spawn,
                &DexterityLaunchAdapterKind::ByokCloudOpenAi,
                idx,
            )
            .await;
            Ok(coordinator.spawn_session(spawn).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("canonical Workspace Create launches the owned cloud session");
    let cancel = coordinator
        .session_cancel_token(instance_id)
        .expect("cloud session is live");
    assert!(!cancel.is_cancelled());
    assert_eq!(cloud_builds.load(Ordering::SeqCst), 1);
    let exact_reader = harness.exact_reader();
    let running = read
        .run(exact_reader.replay_run(&contract.run_id))
        .await
        .expect("read committed launch");
    assert_eq!(running.lanes.len(), 1);
    assert_eq!(running.lanes[0].lane_id, contract.lane_id);
    let process_uuid = running.lanes[0]
        .process_ownership_ref
        .as_deref()
        .and_then(|reference| reference.strip_prefix("process-ledger://"))
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("launch published PID-less process UUID");
    let process_scope = ReclaimResourceScope::from_exact(&exact).expect("exact process scope");
    let start = ledger_store
        .inspect_ownership_by_process_uuid(&process_scope, process_uuid)
        .await
        .expect("read committed START")
        .expect("launch owns a START");
    assert_eq!(start.process_uuid, process_uuid);
    assert_eq!(start.lifecycle_state, LedgerEventKind::Start);
    assert_eq!(start.resource_scope, process_scope);
    assert_eq!(
        start.os_pid, None,
        "cloud fixture has no external OS process"
    );
    let scope_before = harness.persisted_scope(&contract.lane_id).await;
    assert_eq!(scope_before, expected_scope_values(&harness.exact));

    // A live context switch must fail closed: it can neither terminate the
    // lane, retarget its attribution, nor disturb the owner's live runtime.
    let receipt_id = contract
        .consent_receipt_ref
        .clone()
        .expect("cloud launch has a consent receipt");
    let revocation_path = "/operator-chat/cloud/single-run/revoke";
    // Control: under the same signed-in Create the owner's store reads this lane. It refuses only
    // the reason and stores nothing.
    let refused = create
        .run_with_configured_registry(
            capabilities.clone(),
            harness.store.record_lane_terminal_status(
                &contract.lane_id,
                ModelLaneStatus::Completed,
                "a cloud completion has only its ordinary reason",
            ),
        )
        .await
        .expect_err("a cloud completion with another reason is refused");
    assert!(
        matches!(&refused, ModelLaneError::AuthorityDenied(reason) if reason
            == "Cloud terminal status requires a ready or ended lane, and completion its ordinary reason"),
        "the owner's store finds the live lane: {refused}"
    );
    for (dimension, foreign) in foreign_exact_scopes(&harness.exact) {
        let switched = harness.writer_for(&foreign);
        let absent = assert_absent_without_scope_leak(
            create
                .run_with_configured_registry(
                    capabilities.clone(),
                    switched.record_lane_terminal_status(
                        &contract.lane_id,
                        ModelLaneStatus::Cancelled,
                        "a foreign context must not terminate an exact-owner launch",
                    ),
                )
                .await,
            dimension,
            &harness.exact,
        );
        assert_eq!(
            absent, "model lane not found: ModelLane lifecycle authority",
            "a foreign {dimension} finds no lane to end"
        );
        let denied = cancellation_proof_post(
            &mounted_router(foreign),
            &account,
            revocation_path,
            json!({
                "consent_receipt_id": receipt_id,
                "revoked_by_ref": "operator://mt003/foreign-revoke",
                "reason": "a switched context must not revoke another account's consent",
            }),
            axum::http::StatusCode::FORBIDDEN,
        )
        .await;
        assert_eq!(
            denied,
            json!({
                "error": "resource_access_denied",
                "code": "RESOURCE_SCOPE_EXACT_ATTRIBUTION_MISMATCH",
            }),
            "foreign {dimension} must receive only the stable scope denial"
        );
        assert!(
            coordinator.session_runtime(instance_id).is_some(),
            "a live {dimension} switch must fail closed without cancelling the owner's runtime"
        );
        assert!(
            !cancel.is_cancelled(),
            "a live {dimension} switch must not cancel the owner's running model"
        );
        assert_eq!(
            harness.persisted_scope(&contract.lane_id).await,
            scope_before,
            "a rejected {dimension} switch must not retarget the live lane"
        );
    }

    // The authorized owner revokes: the live launch is terminated, its terminal
    // record stays readable to the owner, and its attribution is unchanged.
    let revoke = || {
        cancellation_proof_post(
            &router,
            &account,
            revocation_path,
            json!({
                "consent_receipt_id": receipt_id,
                "revoked_by_ref": "operator://mt003/scope-revocation",
                "reason": "MT-003 exact-scope live-launch revocation proof",
            }),
            axum::http::StatusCode::OK,
        )
    };
    let first_revocation = revoke().await;
    assert_eq!(first_revocation["consent_receipt_id"], receipt_id);
    let revoked: Vec<ModelLaneRecord> =
        serde_json::from_value(first_revocation["cancelled_lanes"].clone())
            .expect("canonical cancelled lane response");
    let [cancelled] = revoked.as_slice() else {
        panic!("single-lane consent must revoke one launch");
    };
    assert_eq!(cancelled.status, ModelLaneStatus::Cancelled);
    assert_eq!(cancelled.lane_id, contract.lane_id);
    assert_eq!(cancelled.run_id, contract.run_id);
    assert_eq!(
        cancelled.model_session_id,
        format!("swarm-session:{instance_id}")
    );
    assert_eq!(
        cancelled.process_ownership_ref,
        running.lanes[0].process_ownership_ref
    );
    let terminal_event_id = cancelled.event_ledger_event_id.as_str();
    assert_ne!(terminal_event_id, running.lanes[0].event_ledger_event_id.as_str());
    assert!(
        coordinator.session_runtime(instance_id).is_none(),
        "a revoked launch must stop being usable"
    );
    assert_eq!(
        harness.persisted_scope(&contract.lane_id).await,
        scope_before,
        "revocation must terminate the launch without retargeting its immutable scope"
    );

    assert!(
        cancel.is_cancelled(),
        "the original live session observed cancellation"
    );
    let replay = read
        .run(exact_reader.replay_run(&contract.run_id))
        .await
        .expect("the original exact owner retains its launch audit record");
    assert_eq!(replay.run, running.run);
    // The replay shows the lane as the revocation ended it. Everything else stays, also the event of its own row.
    let mut ended = running.lanes[0].clone();
    ended.inner.status = ModelLaneStatus::Cancelled;
    ended.inner.recovery_state = ModelLaneRecoveryState::Terminal;
    ended.inner.failstate_code = Some("CX-MM-007".into());
    ended.inner.reason_ref =
        Some(format!("cloud-consent-revoked://dexterity/{}/{}", contract.run_id, contract.lane_id));
    ended.inner.recovery_hint_ref =
        Some("usermanual://model-lane-cloud-projection-consent#recovery".into());
    ended.inner.last_runtime_status_ref =
        Some(format!("runtime-status://dexterity/{}/cloud-consent-revoked", contract.lane_id));
    assert_eq!(replay.lanes, vec![ended]);
    // Cloud consent replay requires the exact writable scope (require_exact_cloud_launch_scope);
    // the reader-only store keeps covering the audit replays above and below.
    let consent = read
        .run(harness.store.replay_cloud_consent_authority(&contract.run_id))
        .await
        .expect("replay the revoked consent authority");
    assert_eq!(consent.consent_receipts.len(), 1);
    assert_eq!(consent.consent_receipts[0].consent_receipt_id, receipt_id);
    assert_eq!(
        consent.consent_receipts[0].status,
        ModelLaneCloudConsentReceiptStatus::Revoked
    );
    assert!(!consent.consent_receipts[0].approved);

    let read_cloud_terminal = || {
        cancellation_proof_row(
            &harness,
            "model_lane_cloud_authority",
            "event_id",
            terminal_event_id,
            &[
                "kind",
                "aggregate_id",
                "run_id",
                "consent_receipt_id",
                "receipt_id",
                "record_json",
            ],
        )
    };
    let read_cloud_event = || {
        cancellation_proof_row(
            &harness,
            "model_lane_cloud_event_ledger",
            "event_id",
            terminal_event_id,
            &["aggregate_kind", "aggregate_id", "run_id", "payload_json"],
        )
    };
    let terminal = read_cloud_terminal().await;
    let event = read_cloud_event().await;
    assert_eq!(terminal.values["kind"], "lane_terminal");
    assert_eq!(event.values["aggregate_kind"], "lane_terminal");
    assert_eq!(terminal.values["aggregate_id"], contract.lane_id);
    assert_eq!(event.values["aggregate_id"], contract.lane_id);
    assert_eq!(terminal.values["run_id"], contract.run_id);
    assert_eq!(event.values["run_id"], contract.run_id);
    assert_eq!(terminal.values["consent_receipt_id"], receipt_id);
    assert_eq!(event.record_id.key_string(), Some(terminal_event_id));
    assert_eq!(
        terminal.values["receipt_id"],
        RecordId::new("model_lane_cloud_event_ledger", terminal_event_id.to_owned()).to_sql()
    );
    let terminal_record: ModelLaneRecord = serde_json::from_str(
        terminal.values["record_json"]
            .as_str()
            .expect("cloud terminal JSON"),
    )
    .expect("decode committed cloud terminal record");
    assert_eq!(&terminal_record, cancelled);
    let payload: serde_json::Value = serde_json::from_str(
        event.values["payload_json"]
            .as_str()
            .expect("cloud EventLedger JSON"),
    )
    .expect("decode committed cloud EventLedger payload");
    assert_eq!(payload["provider_call_cancelled"], true);
    assert_eq!(payload["lane_id"], contract.lane_id);
    assert_eq!(payload["run_id"], contract.run_id);
    assert_eq!(payload["consent_receipt_id"], receipt_id);
    assert_eq!(
        payload["record"],
        serde_json::to_value(cancelled).expect("encode returned cloud terminal record")
    );
    let payload_scope: ExactResourceScopeAttribution =
        serde_json::from_value(payload).expect("cloud terminal event has exact scope");
    assert_eq!(payload_scope, harness.exact);
    let stop = ledger_store
        .inspect_ownership_by_process_uuid(&process_scope, process_uuid)
        .await
        .expect("read durable STOP")
        .expect("the same process still has an audit row");
    assert_eq!(stop.process_uuid, process_uuid);
    assert_eq!(stop.lifecycle_state, LedgerEventKind::Stop);
    assert_eq!(stop.started_at, start.started_at);
    assert_ne!(stop.event_ledger_event_id, start.event_ledger_event_id);
    assert_eq!(stop.os_pid, None);
    assert_eq!(stop.exit_code, Some(-1));
    let mut receipts = exact_reader
        .test_cleanup_receipts_bounded(4)
        .await
        .expect("read linked committed cleanup receipt");
    assert_eq!(receipts.len(), 1);
    let receipt = receipts.pop().expect("one cleanup receipt");
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.lane_id.as_deref(), Some(contract.lane_id.as_str()));
    assert_eq!(receipt.instance_id, instance_id.to_string());
    assert_eq!(receipt.process_uuid, process_uuid);
    assert_eq!(receipt.terminal_state, "Cancelled");
    assert_eq!(receipt.exit_code, -1);
    assert_eq!(stop.stop_reason.as_deref(), Some(receipt.reason.as_str()));
    assert_ne!(receipt.terminal_event_id, receipt.resource_evicted_event_id);
    let cleanup_row = cancellation_proof_row(
        &harness,
        "model_lane_authority",
        "record_kind",
        "session_cleanup_receipt",
        &[
            "event_id",
            "event_seq",
            "event_ledger_event_id",
            "record_json",
        ],
    )
    .await;
    let mut committed_edges = Vec::new();
    for (id, kind) in [
        (receipt.terminal_event_id, SwarmFrEventId::SessionCancelled),
        (
            receipt.resource_evicted_event_id,
            SwarmFrEventId::ResourceEvicted,
        ),
    ] {
        let key = id.to_string();
        let row = cancellation_proof_row(
            &harness,
            "swarm_terminal_event_outbox",
            "event_id",
            &key,
            &["event_json", "event_ledger_event_id"],
        )
        .await;
        let event: handshake_core::flight_recorder::FlightRecorderEvent = serde_json::from_str(
            row.values["event_json"]
                .as_str()
                .expect("stored event JSON"),
        )
        .expect("decode committed outbox event");
        assert_eq!(event.event_id, id);
        assert_eq!(event.payload["instance_id"], instance_id.to_string());
        assert_eq!(event.payload["fr_event_id"], kind.as_str());
        let edge = cancellation_proof_row(
            &harness,
            "kernel_event_ledger",
            "aggregate_id",
            &key,
            &["event_id", "source_component", "payload"],
        )
        .await;
        assert_eq!(edge.values["source_component"], "swarm_terminal_outbox");
        assert_eq!(
            row.values["event_ledger_event_id"],
            RecordId::new(
                "kernel_event_ledger",
                edge.record_id
                    .key_string()
                    .expect("canonical outbox EventLedger key")
            )
            .to_sql()
        );
        assert_eq!(edge.values["payload"]["event_id"], key);
        assert_eq!(
            edge.values["payload"]["event_json"],
            row.values["event_json"]
        );
        committed_edges.push((key, row, edge));
    }

    assert_eq!(
        revoke().await,
        first_revocation,
        "matching retry returns the same result"
    );
    assert_eq!(
        exact_reader
            .test_cleanup_receipts_bounded(4)
            .await
            .expect("read retry receipt"),
        vec![receipt]
    );
    assert_eq!(
        cancellation_proof_row(
            &harness,
            "model_lane_authority",
            "record_kind",
            "session_cleanup_receipt",
            &[
                "event_id",
                "event_seq",
                "event_ledger_event_id",
                "record_json"
            ],
        )
        .await,
        cleanup_row
    );
    assert_eq!(
        ledger_store
            .inspect_ownership_by_process_uuid(&process_scope, process_uuid)
            .await
            .expect("read STOP after retry"),
        Some(stop),
    );
    assert_eq!(read_cloud_terminal().await, terminal);
    assert_eq!(read_cloud_event().await, event);
    for (key, row, edge) in committed_edges {
        assert_eq!(
            cancellation_proof_row(
                &harness,
                "swarm_terminal_event_outbox",
                "event_id",
                &key,
                &["event_json", "event_ledger_event_id"]
            )
            .await,
            row
        );
        assert_eq!(
            cancellation_proof_row(
                &harness,
                "kernel_event_ledger",
                "aggregate_id",
                &key,
                &["event_id", "source_component", "payload"]
            )
            .await,
            edge
        );
    }
    let inspector = harness.inspector();
    let outbox_table = inspector
        .table_selector("swarm_terminal_event_outbox")
        .await
        .expect("isolated terminal outbox table");
    let event_id_field = outbox_table
        .field("event_id")
        .expect("outbox event ID field");
    let rows = inspector
        .project(&outbox_table, &[event_id_field], RowFilter::All)
        .await
        .expect("count committed terminal edges after retry");
    assert_eq!(
        rows.len(),
        2,
        "retry creates no additional terminal outbox row"
    );
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);

    // After revocation the terminal record is still owner-only.
    for (dimension, foreign) in foreign_exact_scopes(&harness.exact) {
        let foreign_store = harness.reader_for(foreign);
        assert_absent_without_scope_leak(
            foreign_store.replay_run(&contract.run_id).await,
            dimension,
            &harness.exact,
        );
        // This direct lookup has no mounted Workspace navigation authorization.
        assert!(
            matches!(
                foreign_store
                    .navigation_by_lookup(ModelLaneNavigationLookup {
                        event_ledger_event_id: Some(terminal_event_id.to_owned()),
                        ..Default::default()
                    })
                    .await,
                Err(ModelLaneError::Surreal(
                    SurrealStorageError::TransactionAuthorityRequired
                ))
            ),
            "direct {dimension} lookup must reject missing navigation authorization"
        );
    }
    drop(router);
    drop(service);
    drop(coordinator);
    let shutdown_wait = Duration::from_secs(5);
    assert!(
        !outbox_drain.drain_and_join(shutdown_wait).await,
        "outbox-only mode does not report delivered shutdown"
    );
    assert!(
        outbox_drain.drain_and_join(shutdown_wait).await,
        "the owned outbox task handle must be retired"
    );
    assert!(
        outbox
            .next_pending()
            .await
            .expect("inspect retained delivery")
            .is_some(),
        "durable acceptance does not claim Flight Recorder delivery"
    );
    assert!(matches!(
        drain_and_join_ledger_writer(&ledger, ledger_writer, shutdown_wait).await,
        LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained,
    ));
    drop(outbox_drain);
    drop(outbox);
    drop(ledger);
    drop(ledger_store);
    drop(exact_reader);
    drop(create);
    drop(read);
    harness
        .storage
        .revoke_session(&account.session_id)
        .await
        .expect("revoke isolated Owner");
    drop(account);
    harness.cleanup().await;
}

/// R172-24: the scoped revoke route runs only under the request's own Workspace Update authority.
/// The exact owner context is mounted and a committed consent exists, but a request that does not
/// carry that authority (no credentials, an unknown session, or a channel binding that is not the
/// live one) receives only the constant protected-resource denial and writes nothing. A final
/// request with the owner's genuine credentials is the counterfactual: the same route then writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_lane_scoped_revoke_without_workspace_update_authority_is_denied_without_writes() {
    use handshake_core::api::{account_scope::ProductLocalResourceScope, operator_chat, workspaces};
    use handshake_core::capabilities::CapabilityRegistry;
    use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
    use handshake_core::process_ledger::{drain_and_join_ledger_writer, LedgerDrainJoinOutcome};
    use handshake_core::storage::surreal::{
        resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind},
        SurrealDatabase, SurrealProcessLedgerStore, SurrealSwarmOutboxStore,
    };
    use handshake_core::swarm_orchestration::events::DurableSwarmFrBridge;
    use handshake_core::swarm_orchestration::operator_chat::OperatorChatLaunchService;
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
    use handshake_core::AccountBootstrapState;
    use sha2::{Digest, Sha256};
    use uuid::Uuid;

    let isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("own scoped-revoke denial store");
    let storage = isolated.storage().clone();
    let account = account_session_support::AccountFixture::install(&storage).await;
    let capabilities = Arc::new(CapabilityRegistry::new());
    let bootstrap = AccountBootstrapState::new(
        Arc::new(SurrealDatabase::new(storage.clone())),
        storage.clone(),
        capabilities.clone(),
    );
    let workspace = cancellation_proof_post(
        &workspaces::bootstrap_routes(bootstrap.clone()),
        &account,
        "/workspaces",
        json!({"name": "Isolated scoped revoke denial"}),
        axum::http::StatusCode::CREATED,
    )
    .await;
    let workspace_id = workspace["id"]
        .as_str()
        .expect("workspace producer returned canonical ID");
    let scope = ResourceScope::new(
        OwnerAccountId::from_uuid(Uuid::parse_str(&account.account_id).expect("owner UUID")),
        ActorPrincipalId::from_uuid(Uuid::parse_str(&account.principal_id).expect("actor UUID")),
    )
    .with_session(AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&account.session_id).expect("session UUID"),
    ))
    .with_access_space(AccessSpaceRef::from_uuid(
        Uuid::parse_str(&account.access_space_id).expect("access space UUID"),
    ))
    .with_workspace(WorkspaceScopeRef::new(workspace_id).expect("created workspace"));
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
        .expect("complete native account workspace scope");
    // Active lifecycle, so a denial cannot come from the lifecycle gate.
    let lifecycle = storage.resource_access_lifecycle();
    register_active_context(&lifecycle, &scope);
    let store =
        ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope.clone(), lifecycle.clone());
    let create = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        AuthorizationRequest {
            session_token: account.session_token.clone(),
            channel_binding_hash: Some(hex::encode(Sha256::digest(
                account.binding_token().as_bytes(),
            ))),
            capability_id: "fs.write".to_owned(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: workspace_id.to_owned(),
            action: ResourceAction::Create,
        },
        exact.clone(),
    )
    .await
    .expect("authorize canonical workspace Create");
    let harness = Harness {
        isolated,
        storage,
        scope,
        exact: exact.clone(),
        lifecycle,
        store,
    };

    let ledger_store = Arc::new(SurrealProcessLedgerStore::new(harness.storage.clone()));
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        ledger_store.clone(),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let outbox = SurrealSwarmOutboxStore::new_exact(harness.storage.clone(), exact.clone());
    outbox
        .prepare()
        .await
        .expect("prepare scoped durable outbox");
    let (bridge, outbox_drain) = DurableSwarmFrBridge::spawn_outbox_only(outbox.clone(), 32);
    let vault = Arc::new(InMemorySecretsVault::default());
    let vault_key = "r172-24-isolated-provider";
    vault
        .put(vault_key, "inert test credential")
        .expect("initialize isolated vault");
    let cloud_builds = Arc::new(AtomicUsize::new(0));
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let cloud = CloudLaneFactoryConfig {
        openai: Some(Arc::new(NoEgressCloudBuilder::new(
            ProviderKind::ByokCloud,
            vault,
            vault_key,
            cloud_builds.clone(),
            provider_calls.clone(),
        ))),
        ..CloudLaneFactoryConfig::unconfigured()
    };
    let coordinator = Arc::new(build_production_swarm_coordinator(
        ledger.clone(),
        cloud,
        harness.store.clone(),
        Some(2),
        Uuid::now_v7(),
        move |event| bridge.emit(event),
    ));
    let recorder = Arc::new(SurrealFlightRecorder::new_for_test(7).await.expect("own test recorder"));
    let service = Arc::new(OperatorChatLaunchService::new(
        coordinator.clone(),
        None::<Arc<handshake_core::model_runtime::ModelCatalog>>,
        recorder.clone(),
    ));
    let router = operator_chat::scoped_routes(
        operator_chat::OperatorChatState::production()
            .with_account_bootstrap(bootstrap.clone())
            .with_launch_service(service.clone())
            .with_recorder(recorder.clone()),
    )
    .layer(axum::Extension(
        ProductLocalResourceScope::from_exact(exact.clone())
            .expect("mount the exact owner context"),
    ))
    .layer(axum::Extension(harness.lifecycle.clone()));

    // A committed consent the route would revoke if it ran.
    let idx = 0usize;
    let raw = launch_request(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        idx,
        ModelLaneStatus::Ready,
    );
    let normalized = DexterityLaunchAdapterRegistry::standard()
        .normalize(raw)
        .expect("cloud launch normalizes");
    let spawn = spawn_request_for_adapter(
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        idx,
        spawn_contract_from_normalized(&normalized),
    );
    let receipt_id = spawn
        .dexterity_launch
        .as_ref()
        .and_then(|contract| contract.consent_receipt_ref.clone())
        .expect("cloud launch has a consent receipt");
    create
        .run_with_configured_registry(capabilities.clone(), async {
            seed_cloud_launch_authority(
                &harness.store,
                &spawn,
                &DexterityLaunchAdapterKind::ByokCloudOpenAi,
                idx,
            )
            .await;
            Ok(())
        })
        .await
        .expect("seed the consent under Workspace Create");

    let before = scoped_revoke_witness_rows(&harness).await;
    assert!(
        !before[0].1.is_empty(),
        "the seed committed cloud authority rows"
    );
    let revocation_path = "/operator-chat/cloud/single-run/revoke";
    let body = json!({
        "consent_receipt_id": receipt_id,
        "revoked_by_ref": "operator://mt172/r172-24-unauthorized-revoke",
        "reason": "R172-24 scoped revoke without Workspace Update authority",
    });
    let mut unknown_session = account.headers();
    unknown_session.insert(
        account_session_support::SESSION_TOKEN_HEADER,
        hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()))
            .parse()
            .expect("unknown session token header"),
    );
    let mut foreign_binding = account.headers();
    foreign_binding.insert(
        account_session_support::CHANNEL_BINDING_TOKEN_HEADER,
        hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()))
            .parse()
            .expect("foreign channel binding header"),
    );
    for (label, headers) in [
        ("no credentials", reqwest::header::HeaderMap::new()),
        ("unknown session", unknown_session),
        ("foreign channel binding", foreign_binding),
    ] {
        let denied =
            scoped_revoke_post(&router, headers, revocation_path, body.clone()).await;
        assert_eq!(
            denied,
            (
                axum::http::StatusCode::FORBIDDEN,
                json!({"error": "HSK-403-PROTECTED-RESOURCE"})
            ),
            "{label}: a revoke without Workspace Update authority receives only the constant denial"
        );
        assert_eq!(
            scoped_revoke_witness_rows(&harness).await,
            before,
            "{label}: a denied revoke writes no cloud authority, cloud event or kernel EventLedger row"
        );
    }
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
    assert_eq!(cloud_builds.load(Ordering::SeqCst), 0);

    // Counterfactual: the owner's genuine Workspace Update authority reaches the same writer.
    let accepted = cancellation_proof_post(
        &router,
        &account,
        revocation_path,
        body.clone(),
        axum::http::StatusCode::OK,
    )
    .await;
    assert_eq!(accepted["consent_receipt_id"], receipt_id);
    let after_authorized = scoped_revoke_witness_rows(&harness).await;
    assert_ne!(
        after_authorized, before,
        "the authorized revoke writes, so the unchanged rows above are a real denial"
    );
    assert!(
        after_authorized[0]
            .1
            .iter()
            .any(|row| row.values.get("kind").and_then(|kind| kind.as_str())
                == Some("consent_revocation")),
        "the authorized revoke committed its consent revocation row"
    );

    drop(router);
    drop(service);
    drop(coordinator);
    let shutdown_wait = Duration::from_secs(5);
    let _ = outbox_drain.drain_and_join(shutdown_wait).await;
    assert!(
        outbox_drain.drain_and_join(shutdown_wait).await,
        "the owned outbox task handle must be retired"
    );
    assert!(matches!(
        drain_and_join_ledger_writer(&ledger, ledger_writer, shutdown_wait).await,
        LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained,
    ));
    drop(outbox_drain);
    drop(outbox);
    drop(ledger);
    drop(ledger_store);
    drop(create);
    harness
        .storage
        .revoke_session(&account.session_id)
        .await
        .expect("revoke isolated Owner");
    drop(account);
    harness.cleanup().await;
}

/// Sends a scoped request with exactly `headers` (no implicit credentials) and returns status + JSON.
async fn scoped_revoke_post(
    router: &axum::Router,
    headers: reqwest::header::HeaderMap,
    path: &str,
    body: serde_json::Value,
) -> (axum::http::StatusCode, serde_json::Value) {
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    let mut request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("build owned local JSON request");
    request.headers_mut().extend(headers);
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("dispatch mounted local route");
    let status = response.status();
    let body = to_bytes(response.into_body(), 128 * 1024)
        .await
        .expect("bounded local response");
    (status, serde_json::from_slice(&body).expect("local route JSON"))
}

/// Every row of the tables a cloud consent revocation writes, in record-id order, read as root
/// through the test inspector: cloud authority, cloud event ledger, kernel EventLedger.
async fn scoped_revoke_witness_rows(
    harness: &Harness,
) -> Vec<(&'static str, Vec<handshake_core::storage::surreal::ProjectedRow>)> {
    let inspector = harness.inspector();
    let mut snapshot = Vec::new();
    for table in [
        "model_lane_cloud_authority",
        "model_lane_cloud_event_ledger",
        "kernel_event_ledger",
    ] {
        let selector = inspector
            .table_selector(table)
            .await
            .unwrap_or_else(|error| panic!("{table} is in the catalog: {error}"));
        let fields = inspector
            .table_catalog(table)
            .await
            .unwrap_or_else(|error| panic!("{table} catalog: {error}"))
            .fields
            .iter()
            .filter_map(|field| selector.field(&field.name).ok())
            .collect::<Vec<_>>();
        let mut rows = inspector
            .project(&selector, &fields, RowFilter::All)
            .await
            .unwrap_or_else(|error| panic!("read every {table} row: {error}"));
        rows.sort_by_key(|row| {
            serde_json::to_string(&row.record_id).expect("record identity serializes")
        });
        snapshot.push((table, rows));
    }
    snapshot
}

async fn cancellation_proof_post(
    router: &axum::Router,
    account: &account_session_support::OwnerSession,
    path: &str,
    body: serde_json::Value,
    expected_status: axum::http::StatusCode,
) -> serde_json::Value {
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    let mut request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("build owned local JSON request");
    request.headers_mut().extend(account.headers());
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("dispatch mounted local route");
    assert_eq!(
        response.status(),
        expected_status,
        "mounted request to {path}"
    );
    let body = to_bytes(response.into_body(), 128 * 1024)
        .await
        .expect("bounded local response");
    serde_json::from_slice(&body).expect("local route JSON")
}

async fn cancellation_proof_row(
    harness: &Harness,
    table: &str,
    key: &str,
    value: &str,
    fields: &[&str],
) -> handshake_core::storage::surreal::ProjectedRow {
    let inspector = harness.inspector();
    let selector = inspector
        .table_selector(table)
        .await
        .expect("canonical committed table");
    let projection = fields
        .iter()
        .chain(&SCOPE_FIELDS)
        .map(|field| selector.field(field).expect("canonical committed field"))
        .collect::<Vec<_>>();
    let rows = inspector
        .project(
            &selector,
            &projection,
            RowFilter::FieldEquals {
                field: selector.field(key).expect("canonical committed key"),
                value: value.to_owned().into(),
            },
        )
        .await
        .expect("inspect isolated committed record");
    let [row]: [_; 1] = rows
        .try_into()
        .expect("one committed record for the exact witness key");
    for (field, expected) in SCOPE_FIELDS
        .into_iter()
        .zip(expected_scope_values(&harness.exact))
    {
        assert_eq!(
            row.values[field], expected,
            "{table}.{field} retains exact scope"
        );
    }
    row
}

// ---------------------------------------------------------------------------
// MT-003 acceptance: launch-authority bypasses fail closed
// ---------------------------------------------------------------------------

/// AC: "Source/negative proof MUST fail closed for direct endpoint launch,
/// app/src/app-src-tauri launch authority, terminal-only launch state, and
/// unsupported tool capability." This gate is storage-free by construction: a
/// bypass must be rejected by the registry before any durable authority is
/// touched, so reaching the database at all would already be the defect.
#[tokio::test]
async fn model_lane_launch_rejects_direct_endpoint_frontend_tauri_and_terminal_bypass() {
    let registry = DexterityLaunchAdapterRegistry::standard();
    for adapter_kind in [
        DexterityLaunchAdapterKind::DirectEndpoint,
        DexterityLaunchAdapterKind::FrontendAppSrc,
        DexterityLaunchAdapterKind::AppSrcTauri,
        DexterityLaunchAdapterKind::TerminalOnly,
        DexterityLaunchAdapterKind::ExternalCompat,
    ] {
        let err = registry
            .normalize(launch_request(
                adapter_kind.clone(),
                90,
                ModelLaneStatus::Ready,
            ))
            .expect_err("bypass adapter must fail before persistence");
        assert!(
            err.to_string().contains("bypass") || err.to_string().contains("external_compat"),
            "unexpected bypass error for {adapter_kind:?}: {err}"
        );
    }

    let mut unsupported = launch_request(
        DexterityLaunchAdapterKind::LocalModelRuntime,
        91,
        ModelLaneStatus::Ready,
    );
    unsupported.requested_tool_capability_tokens =
        vec!["tool-capability://unsupported-shell".into()];
    let err = registry
        .normalize(unsupported)
        .expect_err("unsupported tool capability must fail closed");
    assert!(err.to_string().contains("unsupported tool capability"));

    // A Dexterity launch without durable ModelLane authority must fail before
    // the factory runs, so no lane can exist only in process memory.
    let (ledger, _drain) =
        LedgerBatcher::manual_for_tests(LedgerBatcherConfig::default(), Arc::new(NoopOverflowSink))
            .expect("manual process ledger");
    let calls = Arc::new(AtomicUsize::new(0));
    let coordinator = SwarmCoordinator::new(
        SwarmConfig::new(RunBudget::defaulted(1)),
        Arc::new(CountingFactory {
            calls: calls.clone(),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let normalized = registry
        .normalize(launch_request(
            DexterityLaunchAdapterKind::LocalModelRuntime,
            92,
            ModelLaneStatus::Ready,
        ))
        .expect("a supported adapter normalizes");
    let err = coordinator
        .spawn_session(spawn_request_for_adapter(
            DexterityLaunchAdapterKind::LocalModelRuntime,
            92,
            spawn_contract_from_normalized(&normalized),
        ))
        .await
        .expect_err("a Dexterity launch without ModelLaneStore must fail before the factory");
    assert!(matches!(err, SwarmError::LedgerFailed(_)));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the factory must never run for a launch that has no durable authority"
    );
}

// ---------------------------------------------------------------------------
// Launch-adapter fixtures
// ---------------------------------------------------------------------------

fn supported_adapters() -> Vec<DexterityLaunchAdapterKind> {
    vec![
        DexterityLaunchAdapterKind::LocalModelRuntime,
        DexterityLaunchAdapterKind::ByokCloudOpenAi,
        DexterityLaunchAdapterKind::ByokCloudAnthropic,
        DexterityLaunchAdapterKind::OfficialCliBridge,
        DexterityLaunchAdapterKind::CliBridge,
        DexterityLaunchAdapterKind::HumanOperator,
        DexterityLaunchAdapterKind::Subagent,
        DexterityLaunchAdapterKind::Validator,
    ]
}

fn adapter_uses_no_os_runtime(adapter_kind: &DexterityLaunchAdapterKind) -> bool {
    matches!(
        adapter_kind,
        DexterityLaunchAdapterKind::HumanOperator
            | DexterityLaunchAdapterKind::Subagent
            | DexterityLaunchAdapterKind::Validator
    )
}

fn spawn_request_for_adapter(
    adapter_kind: DexterityLaunchAdapterKind,
    idx: usize,
    contract: DexterityLaunchContract,
) -> SpawnRequest {
    let request = SpawnRequest::new(
        ModelInstanceId::new(ModelId::new_v7(), 100 + idx as u32),
        RuntimeAdapterBinding::LlamaCpp,
        OWNER_SESSION,
        format!("coordinator-session-mt003-{idx}"),
    )
    .with_wp(WP_ID)
    .with_mt(MT_ID)
    .with_dexterity_launch(contract);
    match adapter_kind {
        DexterityLaunchAdapterKind::LocalModelRuntime => request,
        DexterityLaunchAdapterKind::ByokCloudOpenAi => request
            .with_cloud_provider(ProviderKind::ByokCloud, "gpt-4o")
            .with_byok_cloud_provider(ByokCloudProvider::OpenAi),
        DexterityLaunchAdapterKind::ByokCloudAnthropic => request
            .with_cloud_provider(ProviderKind::ByokCloud, "claude-sonnet-4")
            .with_byok_cloud_provider(ByokCloudProvider::Anthropic),
        DexterityLaunchAdapterKind::OfficialCliBridge => request
            .with_cloud_provider(ProviderKind::OfficialCli, "claude-sonnet")
            .with_sandbox_posture(
                handshake_core::sandbox::TrustClass::Trusted,
                handshake_core::sandbox::IsolationTier::Tier1Container,
                std::collections::BTreeSet::from([
                    handshake_core::sandbox::RequiredCapability::HighStdioThroughput,
                ]),
                handshake_core::sandbox::NetPolicy::HostInherited,
                // Official-CLI / CLI-bridge lanes MUST carry a resolvable,
                // descriptor-matching requested execution-policy ref; the
                // preflight rejects unknown or stale refs.
                handshake_core::sandbox::CLI_BRIDGE_REQUESTED_EXECUTION_POLICY_REF,
            ),
        DexterityLaunchAdapterKind::CliBridge => request
            .with_cloud_provider(ProviderKind::OfficialCli, "generic-cli-bridge-model")
            .with_sandbox_posture(
                handshake_core::sandbox::TrustClass::Trusted,
                handshake_core::sandbox::IsolationTier::Tier1Container,
                std::collections::BTreeSet::from([
                    handshake_core::sandbox::RequiredCapability::HighStdioThroughput,
                ]),
                handshake_core::sandbox::NetPolicy::HostInherited,
                handshake_core::sandbox::CLI_BRIDGE_REQUESTED_EXECUTION_POLICY_REF,
            ),
        other => panic!("adapter {other:?} is not process-backed"),
    }
}

fn launch_request(
    adapter_kind: DexterityLaunchAdapterKind,
    idx: usize,
    status: ModelLaneStatus,
) -> DexterityLaunchAdapterRequest {
    let process_backed = matches!(
        adapter_kind,
        DexterityLaunchAdapterKind::LocalModelRuntime
            | DexterityLaunchAdapterKind::ByokCloudOpenAi
            | DexterityLaunchAdapterKind::ByokCloudAnthropic
            | DexterityLaunchAdapterKind::OfficialCliBridge
            | DexterityLaunchAdapterKind::CliBridge
    );
    let cloud = matches!(
        adapter_kind,
        DexterityLaunchAdapterKind::ByokCloudOpenAi
            | DexterityLaunchAdapterKind::ByokCloudAnthropic
    );
    let candidate_model_id = match &adapter_kind {
        DexterityLaunchAdapterKind::ByokCloudOpenAi => "model://dexterity/byok_cloud/gpt-4o".into(),
        DexterityLaunchAdapterKind::ByokCloudAnthropic => {
            "model://dexterity/byok_cloud/claude-sonnet-4".into()
        }
        _ => format!("model://mt003/candidate/{idx}"),
    };
    DexterityLaunchAdapterRequest {
        adapter_kind,
        run_id: format!("run-mt003-{idx}"),
        lane_id: format!("lane-mt003-{idx}"),
        trace_id: format!("trace-mt003-{idx}"),
        run_span_id: format!("span-run-mt003-{idx}"),
        lane_span_id: format!("span-lane-mt003-{idx}"),
        coordinator_session_id: "coordinator-session-mt003".into(),
        routing_policy: "dexterity_registry_normalized".into(),
        context_bundle_id: format!("context-bundle://mt003/{idx}"),
        event_ledger_stream_id: format!("event-ledger://mt003/{idx}"),
        artifact_namespace: format!("artifact://mt003/{idx}"),
        work_packet_id: Some(WP_ID.into()),
        micro_task_id: Some(MT_ID.into()),
        task_board_id: Some("task-board://wp-1".into()),
        owner_session: OWNER_SESSION.into(),
        locus_binding_ref: format!("locus://wp1/mt003/{idx}"),
        role: format!("lane-role-{idx}"),
        backend: None,
        adapter_id: None,
        model_id: Some(format!("model://mt003/{idx}")),
        session_id: format!("session-mt003-{idx}"),
        model_session_id: format!("model-session-mt003-{idx}"),
        extra_capability_token_ids: vec![],
        requested_tool_capability_tokens: vec!["tool-capability://read-context".into()],
        effective_capability_snapshot_ref: None,
        capability_negotiation_ref: None,
        provider_feature_profile_ref: None,
        requested_execution_policy_ref: None,
        effective_execution_policy_ref: None,
        projection_plan_ref: cloud.then_some(format!("projection-plan://mt003/{idx}")),
        consent_receipt_ref: cloud.then_some(format!("consent://mt003/{idx}")),
        tool_gate_decision_refs: vec![format!("toolgate://mt003/{idx}/allow-read-context")],
        status: Some(status),
        heartbeat_at_utc: Some("2026-06-29T00:00:00Z".into()),
        lease_expires_at_utc: Some("2026-06-29T00:05:00Z".into()),
        reclaim_after_utc: Some("2026-06-29T00:06:00Z".into()),
        restart_generation: 0,
        cancellation_ref: None,
        reclaim_policy_ref: None,
        terminal_status_mapping_ref: None,
        process_ownership_ref: process_backed.then_some(format!("process-ledger://mt003/{idx}")),
        no_os_process_reason_ref: None,
        backpressure_ref: None,
        loop_counter_ref: Some(format!("loop-counter://mt003/{idx}")),
        last_runtime_status_ref: Some(format!("runtime-status://mt003/{idx}")),
        last_recovery_event_ref: Some(format!("recovery://mt003/{idx}")),
        startup_failure_code: None,
        startup_failure_ref: None,
        reason_ref: None,
        run_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#run".into()),
        lane_recovery_hint_ref: Some("usermanual://model-lane-launch-adapters#lane".into()),
        memory_pack_ref: "memory-pack://fems/mt003".into(),
        memory_pack_hash: sample_sha256(),
        determinism_mode: "deterministic_replay".into(),
        budget_summary_ref: "budget://mt003".into(),
        selected_model_id: None,
        candidate_model_ids: vec![candidate_model_id],
        procedural_review_status: "preflight_reviewed_and_registry_normalized".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: vec![],
    }
}

fn spawn_contract_from_normalized(launch: &DexterityNormalizedLaunch) -> DexterityLaunchContract {
    DexterityLaunchContract {
        engine_profile: None,
        engine_profile_session: None,
        run_id: launch.run_id.clone(),
        lane_id: launch.lane_id.clone(),
        restart_generation: launch.restart_generation,
        trace_id: launch.trace_id.clone(),
        run_span_id: launch.run_span_id.clone(),
        lane_span_id: launch.lane_span_id.clone(),
        routing_policy: launch.routing_policy.clone(),
        context_bundle_id: launch.context_bundle_id.clone(),
        event_ledger_stream_id: launch.event_ledger_stream_id.clone(),
        artifact_namespace: launch.artifact_namespace.clone(),
        task_board_id: launch
            .task_board_id
            .clone()
            .expect("MT-003 normalized launch includes task board"),
        locus_binding_ref: launch.locus_binding_ref.clone(),
        role: launch.role.clone(),
        backend: launch.backend.clone(),
        adapter_id: launch.adapter_id.clone(),
        capability_token_ids: launch.capability_token_ids.clone(),
        effective_capability_snapshot_ref: launch
            .effective_capability_snapshot_ref
            .clone()
            .expect("MT-003 normalized launch includes capability snapshot"),
        projection_plan_ref: launch.projection_plan_ref.clone(),
        consent_receipt_ref: launch.consent_receipt_ref.clone(),
        tool_gate_decision_refs: launch.tool_gate_decision_refs.clone(),
        memory_pack_ref: launch.memory_pack_ref.clone(),
        memory_pack_hash: launch.memory_pack_hash.clone(),
        determinism_mode: launch.determinism_mode.clone(),
        budget_summary_ref: launch.budget_summary_ref.clone(),
        candidate_model_ids: launch.candidate_model_ids.clone(),
        procedural_review_status: launch.procedural_review_status.clone(),
        truncation_warning_ref: launch.truncation_warning_ref.clone(),
        rejection_reason_refs: launch.rejection_reason_refs.clone(),
        run_recovery_hint_ref: launch.run_recovery_hint_ref.clone(),
        lane_recovery_hint_ref: launch.lane_recovery_hint_ref.clone(),
    }
}

fn sample_sha256() -> String {
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into()
}

/// Seeds the durable ProjectionPlan + ConsentReceipt authority a BYOK cloud
/// lane needs before it may launch. Non-cloud adapters need no authority and
/// return unchanged, which keeps the missing-authority denial meaningful.
async fn seed_cloud_launch_authority(
    store: &ModelLaneStore,
    spawn: &SpawnRequest,
    adapter_kind: &DexterityLaunchAdapterKind,
    idx: usize,
) {
    let (provider_kind, cloud_model_name) = match adapter_kind {
        DexterityLaunchAdapterKind::ByokCloudOpenAi => ("openai", "gpt-4o"),
        DexterityLaunchAdapterKind::ByokCloudAnthropic => ("anthropic", "claude-sonnet-4"),
        _ => return,
    };
    let contract = spawn
        .dexterity_launch
        .as_ref()
        .expect("cloud launch has a Dexterity contract");
    let projection_plan_id = contract
        .projection_plan_ref
        .clone()
        .expect("cloud launch has a ProjectionPlan ref");
    let consent_receipt_id = contract
        .consent_receipt_ref
        .clone()
        .expect("cloud launch has a ConsentReceipt ref");
    let model_session_id = dexterity_spawn_model_session_id(spawn);
    let requested_model_id = format!("model://dexterity/byok_cloud/{cloud_model_name}");
    let scope_hash = sample_sha256();
    let fan_out_targets = vec![format!("provider://{provider_kind}/byok")];

    let plan = store
        .record_cloud_projection_plan(NewModelLaneCloudProjectionPlan {
            projection_plan_id: projection_plan_id.clone(),
            run_id: contract.run_id.clone(),
            trace_id: contract.trace_id.clone(),
            lane_id: Some(contract.lane_id.clone()),
            model_session_id: Some(model_session_id.clone()),
            provider_kind: Some(provider_kind.into()),
            requested_model_id: Some(requested_model_id.clone()),
            scope_hash: scope_hash.clone(),
            source_artifact_refs: vec![format!("artifact-store://mt003/{idx}/cloud-context.json")],
            payload_artifact_ref: format!("artifact-store://mt003/{idx}/cloud-payload.json"),
            payload_sha256: sample_sha256(),
            redaction_policy_ref: "redaction-policy://mt003/cloud-safe".into(),
            redaction_summary: "workspace-local secrets and local-only memory are excluded".into(),
            retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
            export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
            provider_profile_ref: contract.adapter_id.clone(),
            fan_out_targets: fan_out_targets.clone(),
            export_delegation: CloudExportDelegation {
                audience_refs: fan_out_targets.clone(),
                source_scope: AccountBoundAuthority::from_access(store.access()),
                authorization_receipt_ref: None,
            },
            consent_scope: ModelLaneCloudConsentScope::SingleLane,
            target_bindings: vec![],
            status: ModelLaneCloudProjectionPlanStatus::Active,
            event_ledger_stream_id: contract.event_ledger_stream_id.clone(),
            work_packet_id: spawn
                .wp_id
                .clone()
                .expect("cloud launch has a work packet binding"),
            micro_task_id: spawn
                .mt_id
                .clone()
                .expect("cloud launch has a micro-task binding"),
            task_board_id: contract.task_board_id.clone(),
            owner_session: spawn.owner_role.clone(),
            idempotency_key: format!("idem-projection-mt003-{idx}"),
            created_at_utc: "2026-09-04T00:00:00Z".into(),
            user_manual_behavior_ref: "usermanual://model-lane-cloud-projection-consent#launch"
                .into(),
            diagnostic_payload: json!({
                "flight_recorder": "EventLedger",
                "provider_call_attempted": false,
                "locus": contract.locus_binding_ref,
            }),
        })
        .await
        .expect("record MT-003 cloud ProjectionPlan authority");

    store
        .record_cloud_consent_receipt(NewModelLaneCloudConsentReceipt {
            consent_receipt_id,
            projection_plan_id,
            projection_plan_hash: plan.projection_plan_hash,
            run_id: contract.run_id.clone(),
            trace_id: contract.trace_id.clone(),
            lane_id: Some(contract.lane_id.clone()),
            model_session_id: Some(model_session_id),
            provider_kind: Some(provider_kind.into()),
            requested_model_id: Some(requested_model_id),
            scope_hash,
            consent_scope: ModelLaneCloudConsentScope::SingleLane,
            target_bindings: vec![],
            retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
            export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
            fan_out_targets,
            approved: true,
            approver: AccountBoundAuthority::from_access(store.access()),
            approved_by_ref: "operator://mt003/approval".into(),
            approved_at_utc: "2026-09-04T00:00:10Z".into(),
            valid_from_utc: "2026-01-01T00:00:00Z".into(),
            // As long as a consent of the operator chat. A fixed date would end one day.
            valid_until_utc: (chrono::Utc::now() + chrono::Duration::hours(12)).to_rfc3339(),
            revoked_at_utc: None,
            revocation_ref: None,
            revocation_input_hash: None,
            status: ModelLaneCloudConsentReceiptStatus::Approved,
            event_ledger_stream_id: contract.event_ledger_stream_id.clone(),
            work_packet_id: spawn
                .wp_id
                .clone()
                .expect("cloud launch has a work packet binding"),
            micro_task_id: spawn
                .mt_id
                .clone()
                .expect("cloud launch has a micro-task binding"),
            task_board_id: contract.task_board_id.clone(),
            owner_session: spawn.owner_role.clone(),
            idempotency_key: format!("idem-consent-mt003-{idx}"),
            created_at_utc: "2026-09-04T00:00:15Z".into(),
            user_manual_behavior_ref: "usermanual://model-lane-cloud-projection-consent#launch"
                .into(),
            diagnostic_payload: json!({
                "flight_recorder": "EventLedger",
                "provider_call_attempted": false,
                "locus": contract.locus_binding_ref,
            }),
        })
        .await
        .expect("record MT-003 cloud ConsentReceipt authority");
}

async fn prove_generation(
    coordinator: &SwarmCoordinator,
    instance_id: ModelInstanceId,
    lane_label: &str,
) {
    let model_id = coordinator
        .session_model_id(instance_id)
        .expect("the factory publishes its runtime-minted model identity");
    let request = GenerateRequest {
        id: model_id,
        prompt: GenPrompt::new("Reply with one short token."),
        sampling: SamplingParams::default(),
        lora_overrides: Vec::new(),
        steering_overrides: Vec::new(),
        kv_prefix_handle: None,
        cancel: CancellationToken::new(),
        max_tokens: 1,
        stop_sequences: Vec::new(),
        speculative_mode: None,
        structured_decoding: None,
    };
    let mut stream = coordinator
        .generate_session_managed(instance_id, request)
        .unwrap_or_else(|error| panic!("{lane_label} generation must start: {error}"));
    let mut observed_tokens = 0usize;
    while let Some(token) = stream.next().await {
        token.unwrap_or_else(|error| panic!("{lane_label} generation must complete: {error}"));
        observed_tokens += 1;
    }
    assert!(
        observed_tokens > 0,
        "{lane_label} generation returned no runtime output"
    );
}

// ---------------------------------------------------------------------------
// Deterministic no-egress runtime seams
// ---------------------------------------------------------------------------

struct DexterityLaunchProofFactory {
    ledger: LedgerBatcher,
    loads: Arc<AtomicUsize>,
    unloads: Arc<AtomicUsize>,
}

#[async_trait]
impl ModelSessionFactory for DexterityLaunchProofFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        let record_id = ProcessOwnershipRecordId::new_v7();
        let os_pid = 56000 + request.instance_id.instance;
        let start = ProcessStart::new(
            proof_process_engine_kind(request),
            request.owner_role.clone(),
            request.owner_wp.clone(),
        )
        .with_process_uuid(record_id.as_uuid())
        .with_os_pid(os_pid)
        .with_parent_session_id(request.parent_session_id.clone())
        .with_wp_id(request.wp_id.clone().unwrap_or_default())
        .with_mt_id(request.mt_id.clone().unwrap_or_default());
        self.ledger
            .record_start(start)
            .map_err(|err| SwarmError::LedgerFailed(err.to_string()))?;

        let mut owned_runtime =
            DexterityLaunchProofRuntime::new(self.loads.clone(), self.unloads.clone());
        let model_id = owned_runtime
            .load(dexterity_load_spec_for_request(request))
            .await
            .map_err(|err| SwarmError::FactoryFailed(err.to_string()))?;
        let owned_runtime = Arc::new(tokio::sync::Mutex::new(owned_runtime));
        let shared_runtime =
            DexterityLaunchProofRuntime::new(self.loads.clone(), self.unloads.clone());
        let teardown: handshake_core::swarm_orchestration::SessionTeardown = Arc::new(move || {
            let owned_runtime = Arc::clone(&owned_runtime);
            Box::pin(async move {
                owned_runtime
                    .lock()
                    .await
                    .unload(model_id)
                    .await
                    .map_err(|err| SwarmError::Internal(err.to_string()))
            })
        });
        Ok(LiveSession::new(
            Arc::new(shared_runtime),
            model_id,
            CancellationToken::new(),
            teardown,
            record_id,
            os_pid,
        ))
    }
}

/// Records whether the session factory was reached at all. Every bypass and
/// missing-authority path must leave this at zero.
struct CountingFactory {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ModelSessionFactory for CountingFactory {
    async fn create(&self, _request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(SwarmError::FactoryFailed(
            "CountingFactory must not be reached by a fail-closed launch preflight".into(),
        ))
    }
}

const FAILING_FACTORY_TEXT: &str = "the test factory refuses this launch";

/// Fails every launch before a runtime or a process exists, and counts the attempts and compensations.
struct FailingFactory {
    creates: Arc<AtomicUsize>,
    compensations: Arc<AtomicUsize>,
}

#[async_trait]
impl ModelSessionFactory for FailingFactory {
    async fn create(&self, _request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        Err(SwarmError::FactoryFailed(FAILING_FACTORY_TEXT.into()))
    }

    async fn cancel_pending_create(&self, _request: &SpawnRequest) -> Result<(), SwarmError> {
        self.compensations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn proof_process_engine_kind(request: &SpawnRequest) -> ProcessEngineKind {
    match request.provider {
        Some(ProviderKind::OfficialCli) => ProcessEngineKind::OfficialCliBridge,
        Some(ProviderKind::ByokCloud) => ProcessEngineKind::HelperSubprocess,
        Some(ProviderKind::ExternalCompat) => ProcessEngineKind::ExternalCompat,
        Some(ProviderKind::Local) | None => request.runtime_binding.process_engine_kind(),
    }
}

/// Deterministic cloud seam. It reads only a generated inert credential from an
/// isolated in-process vault and returns a controllable local runtime; no HTTP
/// client, subprocess, or provider endpoint is ever constructed, so
/// `provider_calls` is a real observation rather than an assumption.
struct NoEgressCloudBuilder {
    provider: ProviderKind,
    vault: Arc<dyn SecretsVault>,
    lane: String,
    builds: Arc<AtomicUsize>,
    provider_calls: Arc<AtomicUsize>,
}

impl NoEgressCloudBuilder {
    fn new(
        provider: ProviderKind,
        vault: Arc<dyn SecretsVault>,
        lane: impl Into<String>,
        builds: Arc<AtomicUsize>,
        provider_calls: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            provider,
            vault,
            lane: lane.into(),
            builds,
            provider_calls,
        }
    }
}

#[async_trait]
impl CloudRuntimeBuilder for NoEgressCloudBuilder {
    fn provider(&self) -> ProviderKind {
        self.provider
    }

    async fn build_loaded(
        &self,
        model_name: &str,
        _invocation_context: Option<handshake_core::model_runtime::cloud::CliInvocationContext>,
        _working_dir: Option<&str>,
    ) -> Result<CloudLiveRuntime, String> {
        self.vault
            .get(&self.lane)
            .map_err(|error| format!("isolated inert test credential unavailable: {error}"))?;
        self.builds.fetch_add(1, Ordering::SeqCst);
        let mut runtime = DexterityLaunchProofRuntime::new_with_provider_calls(
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            self.provider_calls.clone(),
        );
        let model_id = runtime
            .load(LoadSpec {
                artifact_path: std::path::PathBuf::new(),
                sha256_expected: String::new(),
                runtime_kind: RuntimeKind::LlamaCpp,
                sampling_defaults: SamplingParams::default(),
                kv_cache_policy: KvCachePolicy::default(),
                declared_capabilities: ModelCapabilities::default(),
                provider: self.provider,
                engine_origin: Some(model_name.to_string()),
                external_engine_import: None,
            })
            .await
            .map_err(|error| format!("no-egress cloud runtime load failed: {error}"))?;
        Ok(CloudLiveRuntime {
            runtime: Arc::new(runtime),
            model_id,
        })
    }
}

struct DexterityLaunchProofRuntime {
    capabilities: ModelCapabilities,
    kv: KvCacheHandle,
    lora: LoraStackHandle,
    steering: SteeringHookHandle,
    loads: Arc<AtomicUsize>,
    unloads: Arc<AtomicUsize>,
    provider_calls: Option<Arc<AtomicUsize>>,
}

impl DexterityLaunchProofRuntime {
    fn new(loads: Arc<AtomicUsize>, unloads: Arc<AtomicUsize>) -> Self {
        Self::new_with_optional_provider_calls(loads, unloads, None)
    }

    fn new_with_provider_calls(
        loads: Arc<AtomicUsize>,
        unloads: Arc<AtomicUsize>,
        provider_calls: Arc<AtomicUsize>,
    ) -> Self {
        Self::new_with_optional_provider_calls(loads, unloads, Some(provider_calls))
    }

    fn new_with_optional_provider_calls(
        loads: Arc<AtomicUsize>,
        unloads: Arc<AtomicUsize>,
        provider_calls: Option<Arc<AtomicUsize>>,
    ) -> Self {
        Self {
            capabilities: ModelCapabilities::default(),
            kv: KvCacheHandle::new("dexterity-mt003-kv"),
            lora: LoraStackHandle::new("dexterity-mt003-lora"),
            steering: SteeringHookHandle::new("dexterity-mt003-steering"),
            loads,
            unloads,
            provider_calls,
        }
    }
}

#[async_trait]
impl ModelRuntime for DexterityLaunchProofRuntime {
    async fn load(&mut self, _spec: LoadSpec) -> Result<ModelId, ModelRuntimeError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        Ok(ModelId::new_v7())
    }

    async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> {
        self.unloads.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn generate(&self, req: GenerateRequest) -> TokenStream {
        if let Some(provider_calls) = &self.provider_calls {
            provider_calls.fetch_add(1, Ordering::SeqCst);
        }
        let cancel = req.cancel.clone();
        let items = (0..req.max_tokens.min(2)).map(move |i| {
            if cancel.is_cancelled() {
                Err(ModelRuntimeError::Cancelled)
            } else {
                Ok(handshake_core::model_runtime::GeneratedToken {
                    token_id: i,
                    text: format!("dexterity-mt003-token-{i}"),
                    logprob: None,
                    finish_reason: None,
                })
            }
        });
        Box::pin(stream::iter(items.collect::<Vec<_>>()))
    }

    async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        Ok(Score {
            token_logprobs: vec![],
            mean_logprob: 0.0,
        })
    }

    async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
        Ok(Embedding { vector: vec![] })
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

fn dexterity_load_spec_for_request(request: &SpawnRequest) -> LoadSpec {
    LoadSpec {
        artifact_path: "mt003-proof-model.gguf".into(),
        sha256_expected: sample_sha256(),
        runtime_kind: RuntimeKind::LlamaCpp,
        sampling_defaults: SamplingParams::default(),
        kv_cache_policy: KvCachePolicy::default(),
        declared_capabilities: ModelCapabilities::default(),
        provider: request.provider.unwrap_or(ProviderKind::Local),
        engine_origin: Some("dexterity-mt003-proof-runtime".into()),
        external_engine_import: None,
    }
}

// ---------------------------------------------------------------------------
// DX-172-LEGACY-SELECTION-ROUTE-01: positive selection audit on the scoped router
// ---------------------------------------------------------------------------

/// The positive "recorded" proof moved from the legacy route test
/// (operator_chat_route_tests::operator_chat_legacy_selection_route_denies_without_scope): on the
/// scoped product router a selection for the owner's own Locus-bound run returns 200 recorded with
/// its EventLedger receipt, and the durable selection audit reads back under the same exact scope
/// with the typed selection_context. A run the scope does not hold returns the constant
/// selection_audit_failed and writes no audit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_scoped_selection_route_records_durable_audit() {
    use handshake_core::api::{account_scope::ProductLocalResourceScope, operator_chat};
    use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
    use handshake_core::swarm_orchestration::operator_chat::OperatorChatLaunchService;

    let (harness, auth) = authenticated_launch_harness("scoped-selection").await;
    let read = auth.read_on(&harness.storage, &harness.exact).await;
    let (ledger, drain) = LedgerBatcher::manual_for_tests(
        LedgerBatcherConfig {
            capacity: 256,
            ..LedgerBatcherConfig::default()
        },
        Arc::new(NoopOverflowSink),
    )
    .expect("manual process ledger");
    // The coordinator awaits durable process-ledger ACKs (START/STOP); an undrained manual drain
    // can never produce them (PROCESS_LEDGER_DURABILITY_ACK_TIMEOUT), so pump the real drain path.
    let _pumped_drain = handshake_core::process_ledger::PumpedProcessLedgerDrain::start(drain);
    let coordinator = Arc::new(SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600)),
        Arc::new(DexterityLaunchProofFactory {
            ledger: ledger.clone(),
            loads: Arc::new(AtomicUsize::new(0)),
            unloads: Arc::new(AtomicUsize::new(0)),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    ));

    // The owner's own Locus-bound run, launched under its Workspace Create authority.
    let idx = 0usize;
    let normalized = DexterityLaunchAdapterRegistry::standard()
        .normalize(launch_request(
            DexterityLaunchAdapterKind::LocalModelRuntime,
            idx,
            ModelLaneStatus::Ready,
        ))
        .expect("local launch normalizes");
    let spawn = spawn_request_for_adapter(
        DexterityLaunchAdapterKind::LocalModelRuntime,
        idx,
        spawn_contract_from_normalized(&normalized),
    );
    let run_id = normalized.run_id.clone();
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.spawn_session(spawn).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("launch the owner's Locus-bound run");

    let recorder = Arc::new(SurrealFlightRecorder::new_for_test(7).await.expect("own test recorder"));
    let service = Arc::new(OperatorChatLaunchService::new(
        coordinator.clone(),
        None::<Arc<handshake_core::model_runtime::ModelCatalog>>,
        recorder.clone(),
    ));
    let router = operator_chat::scoped_routes(
        operator_chat::OperatorChatState::production()
            .with_account_bootstrap(auth.bootstrap.clone())
            .with_launch_service(service.clone())
            .with_recorder(recorder.clone()),
    )
    .layer(axum::Extension(
        ProductLocalResourceScope::from_exact(harness.exact.clone())
            .expect("mount the exact owner context"),
    ))
    .layer(axum::Extension(harness.lifecycle.clone()));

    let recorded = cancellation_proof_post(
        &router,
        &auth.account,
        "/operator-chat/selection",
        json!({
            "run_id": run_id,
            "selected_model_id": "model-mt172-scoped-selection",
            // No lane_kind: a local selection must carry an engine-profile snapshot
            // (api/operator_chat.rs validate_selection_engine_profile, engine_profile_required).
            "model_id": "model-mt172-scoped-selection",
            "working_dir": "D:/work/repo",
            "reason": "operator picked the local lane",
        }),
        axum::http::StatusCode::OK,
    )
    .await;
    assert_eq!(recorded["status"], "recorded");
    assert_eq!(recorded["selected_model_id"], "model-mt172-scoped-selection");
    let event_id = recorded["event_ledger_event_id"]
        .as_str()
        .expect("selection receipt id")
        .to_owned();
    assert!(!event_id.is_empty(), "the audit carries its EventLedger receipt");
    let audits = read
        .run(harness.exact_reader().selection_audits_for_run(&run_id))
        .await
        .expect("read the durable selection audit under the same scope");
    assert_eq!(audits.len(), 1, "one durable selection audit for the run");
    assert_eq!(audits[0].event_ledger_event_id, event_id);
    assert_eq!(audits[0].selected_model_id, "model-mt172-scoped-selection");
    assert!(audits[0].selection_context.get("lane_kind").is_none());
    assert_eq!(audits[0].selection_context["model_id"], "model-mt172-scoped-selection");
    assert_eq!(audits[0].selection_context["working_dir"], "D:/work/repo");
    assert_eq!(harness.ledger_event_scope(&event_id).await, expected_scope_values(&harness.exact));

    // DX-172-LINKED-LEDGER-READ-01 (R2-007): the linked envelope is readable under the same SourceRead
    // operation; an unlinked copy of it and a foreign account's operation still read nothing.
    let visible = |storage: SurrealStorage, id: String| async move {
        storage.test_source_read_visible_ledger_rows(&id).await.map_err(ModelLaneError::from)
    };
    assert_eq!(read.run(visible(harness.storage.clone(), event_id.clone())).await.expect("linked envelope read"), 1);
    let unlinked = harness.storage.test_copy_ledger_row_unlinked(&event_id).await.expect("administrative unlinked copy");
    assert_eq!(read.run(visible(harness.storage.clone(), unlinked)).await.expect("unlinked envelope read"), 0,
        "an unlinked model_lane ledger row stays unreadable");
    let foreign = real_foreign_account_context(&harness, &auth, "selection-audit").await;
    assert_eq!(foreign.read.run(visible(harness.storage.clone(), event_id.clone())).await.expect("foreign envelope read"), 0,
        "a foreign tuple cannot read the linked envelope");

    // A run the exact scope does not hold: constant failure, no audit written.
    let unknown = cancellation_proof_post(
        &router,
        &auth.account,
        "/operator-chat/selection",
        json!({
            "run_id": "run-mt172-not-in-scope",
            "selected_model_id": "model-mt172-scoped-selection",
        }),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(unknown, json!({"error": "selection_audit_failed"}));
    assert_eq!(
        read.run(harness.exact_reader().selection_audits_for_run(&run_id))
            .await
            .expect("reread selection audits")
            .len(),
        1,
        "a refused selection writes no audit"
    );

    coordinator
        .drain_all()
        .await
        .expect("drain the scoped selection proof");
    drop(router);
    drop(service);
    drop(coordinator);
    drop(read);
    drop(auth);
    harness.cleanup().await;
}

// ---------------------------------------------------------------------------
// MT-172: only the mounted session reaches the operator chat and the console
// ---------------------------------------------------------------------------

/// Reports every CLI provider as signed in and counts how often it is asked.
#[derive(Default)]
struct CountingCliProbe {
    calls: AtomicUsize,
}

impl handshake_core::model_runtime::cloud::CliBridgeAuthStatusProbe for CountingCliProbe {
    fn auth_status(
        &self,
        _provider: handshake_core::model_runtime::cloud::CliBridgeProvider,
    ) -> handshake_core::model_runtime::cloud::CliBridgeAuthStatus {
        self.calls.fetch_add(1, Ordering::SeqCst);
        handshake_core::model_runtime::cloud::CliBridgeAuthStatus::LoggedIn
    }
}

/// The product router for `harness.exact`, composed as `backend_runtime` composes it.
struct MountedProduct {
    router: axum::Router,
    runtime: handshake_core::api::ApiRouteRuntime,
    coordinator: Arc<SwarmCoordinator>,
    probe: Arc<CountingCliProbe>,
}

impl MountedProduct {
    async fn mount(harness: &Harness, auth: &AuthenticatedLaunch) -> Self {
        use handshake_core::api::{
            account_scope::ProductLocalResourceScope, model_access::ModelAccessState,
            operator_chat::OperatorChatState, routes_with_scoped_operator_chat, ApiRoutes,
        };
        use handshake_core::flight_recorder::surreal::SurrealFlightRecorder;
        use handshake_core::model_runtime::{cloud::InMemoryAccessRegistry, ModelCatalog};
        use handshake_core::process_ledger::{
            production_process_sandbox_registry, ProcessReclaimRuntime, ReclaimResourceScope,
        };
        use handshake_core::storage::{surreal::SurrealDatabase, ModelSession, ModelSessionState};
        use handshake_core::swarm_orchestration::production_factory::{
            build_scoped_operator_chat_launch_service_with_sandbox_registry_and_lifecycle,
            CloudLaneFactoryConfig,
        };
        use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};

        let storage = harness.storage.clone();
        let recorder = Arc::new(SurrealFlightRecorder::new_for_test(7).await.expect("own test recorder"));
        let sessions = Arc::new(SessionRegistry::new(SessionSchedulerConfig::default()));
        for (session_id, parent, spawn_depth) in
            [("mounted-root", None, 0), (REGISTERED_OWNER_SESSION, Some("mounted-root"), 1)]
        {
            sessions
                .upsert_session(ModelSession {
                    engine_profile_binding: None,
                    session_id: session_id.into(),
                    parent_session_id: parent.map(str::to_owned),
                    spawn_depth,
                    state: ModelSessionState::Active,
                    model_id: "gpt-test".into(),
                    backend: "codex".into(),
                    parameter_class: "standard".into(),
                    role: "CODER".into(),
                    wp_id: Some(WP_ID.into()),
                    mt_id: Some(MT_ID.into()),
                    work_profile_id: None,
                    execution_mode: "delegated".into(),
                    memory_policy: "SESSION_SCOPED".into(),
                    consent_receipt_id: None,
                    capability_grants: Vec::new(),
                    capability_token_ids: None,
                    job_id: None,
                    checkpoint_artifact_id: None,
                    last_checkpoint_at: None,
                    checkpoint_count: 0,
                    merge_back_artifact: None,
                    agent: None,
                    purpose: None,
                    close_reason: None,
                    closed_by_actor: None,
                    closed_at: None,
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                })
                .await;
        }
        let state = handshake_core::AppState {
            storage: Arc::new(SurrealDatabase::new(storage.clone())),
            surreal: storage.clone(),
            flight_recorder: recorder.clone(),
            diagnostics: recorder.clone(),
            llm_client: Arc::new(handshake_core::llm::InMemoryLlmClient::new("unused".into())),
            capability_registry: auth.capabilities.clone(),
            session_registry: sessions.clone(),
        };
        let process = ProcessReclaimRuntime::production(
            storage.clone(),
            ReclaimResourceScope::from_exact(&harness.exact).expect("reclaim scope"),
            None,
            production_process_sandbox_registry(),
            format!("mounted-caller:{}", harness.isolated.namespace()),
            Duration::from_secs(30),
        )
        .await
        .expect("retained process runtime");
        let (service, events) =
            build_scoped_operator_chat_launch_service_with_sandbox_registry_and_lifecycle(
                storage.clone(),
                recorder.clone(),
                None::<Arc<ModelCatalog>>,
                process.ledger(),
                process.reclaim(),
                CloudLaneFactoryConfig::unconfigured(),
                Some(process.sandbox_registry()),
                None,
                storage.resource_access_lifecycle(),
                harness.exact.clone(),
                uuid::Uuid::now_v7(),
            );
        let probe = Arc::new(CountingCliProbe::default());
        let operator_chat = OperatorChatState::with_production_dependencies(
            service.clone(),
            None::<Arc<ModelCatalog>>,
            Arc::new(InMemoryAccessRegistry::new()),
            probe.clone(),
            ["claude_code".to_owned()],
            recorder,
            sessions,
        );
        let coordinator = service.coordinator().clone();
        let ApiRoutes { router, runtime } = routes_with_scoped_operator_chat(
            state,
            process,
            ProductLocalResourceScope::from_exact(harness.exact.clone())
                .expect("mount the exact owner context"),
            ModelAccessState::production(),
            operator_chat,
            service,
            events,
        );
        // Served at both prefixes, as `backend_runtime` does.
        let router = axum::Router::new().merge(router.clone()).nest("/api", router);
        Self { router, runtime, coordinator, probe }
    }

    async fn send(
        &self,
        entry: &EntryPoint,
        headers: &axum::http::HeaderMap,
    ) -> axum::response::Response {
        use axum::body::Body;
        use tower::ServiceExt;

        let mut request = axum::http::Request::builder()
            .method(entry.method)
            .uri(&entry.path)
            .header("content-type", "application/json")
            .body(Body::from(entry.body.clone()))
            .expect("build the request");
        request.headers_mut().extend(headers.clone());
        self.router.clone().oneshot(request).await.expect("dispatch on the product router")
    }

    async fn retire(self) {
        drop(self.router);
        let report = self.runtime.drain_and_join(Duration::from_secs(30)).await;
        assert!(report.coordinator_quiesced, "{report:?}");
    }
}

/// An owner session the mounted registry knows, with an active parent.
const REGISTERED_OWNER_SESSION: &str = "mounted-owner";

struct EntryPoint {
    label: &'static str,
    method: &'static str,
    path: String,
    body: String,
}

fn entry_point(label: &'static str, method: &'static str, path: &str, body: impl ToString) -> EntryPoint {
    EntryPoint { label, method, path: path.to_owned(), body: body.to_string() }
}

fn cli_launch(label: &'static str, owner_session_id: &str) -> EntryPoint {
    entry_point(label, "POST", "/operator-chat/launch", json!({
        "lane_kind": "cli",
        "model_id": "claude-sonnet-4",
        "cli_provider": "claude_code",
        "working_dir": "D:/work/repo",
        "prompt": "audit the repo",
        "owner_session_id": owner_session_id,
    }))
}

fn selection_for(run_id: &str) -> serde_json::Value {
    json!({
        "run_id": run_id,
        "selected_model_id": "model-mounted-caller",
        "reason": "operator picked this lane",
    })
}

fn session_headers(token: Option<&str>, channel: Option<&str>) -> axum::http::HeaderMap {
    let mut headers = axum::http::HeaderMap::new();
    for (name, value) in [
        (account_session_support::SESSION_TOKEN_HEADER, token),
        (account_session_support::CHANNEL_BINDING_TOKEN_HEADER, channel),
    ] {
        if let Some(value) = value {
            headers.insert(name, value.parse().expect("header value"));
        }
    }
    headers
}

/// One more session of the harness owner's own account, principal and access space.
async fn other_session_of_the_owner(
    harness: &Harness,
    auth: &AuthenticatedLaunch,
    ttl: Duration,
) -> handshake_core::storage::surreal::resource_authority::IssuedSession {
    use sha2::{Digest, Sha256};
    let key = &auth.account.actor_id;
    let issued = harness
        .storage
        .provision_principal(
            key, key, "human_account", key, "Operator",
            &["fs.read".to_owned(), "fs.write".to_owned()], key,
            Some(&hex::encode(Sha256::digest(auth.account.binding_token().as_bytes()))),
            ttl,
        )
        .await
        .expect("issue another session of the same principal");
    assert_eq!(issued.identity.account_id, auth.account.account_id);
    assert_eq!(issued.identity.principal_id, auth.account.principal_id);
    assert_eq!(issued.identity.access_space_id, auth.account.access_space_id);
    assert_ne!(issued.session.session_id, auth.account.session_id);
    issued.session
}

/// The owner's own Locus-bound run, stored under the mounted scope. Its made-up process is stopped
/// before a product is mounted, whose reclaim would otherwise look for it.
async fn launch_owner_run(
    harness: &Harness,
    auth: &AuthenticatedLaunch,
) -> String {
    let (ledger, drain) =
        LedgerBatcher::manual_for_tests(LedgerBatcherConfig::default(), Arc::new(NoopOverflowSink))
            .expect("manual process ledger");
    let _pumped = handshake_core::process_ledger::PumpedProcessLedgerDrain::start(drain);
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(3600)),
        Arc::new(DexterityLaunchProofFactory {
            ledger: ledger.clone(),
            loads: Arc::new(AtomicUsize::new(0)),
            unloads: Arc::new(AtomicUsize::new(0)),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        harness.store.clone(),
    );
    let adapter = DexterityLaunchAdapterKind::LocalModelRuntime;
    let launch = DexterityLaunchAdapterRegistry::standard()
        .normalize(launch_request(adapter.clone(), 0, ModelLaneStatus::Ready))
        .expect("local launch normalizes");
    let spawn = spawn_request_for_adapter(adapter, 0, spawn_contract_from_normalized(&launch));
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.spawn_session(spawn).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("launch the owner's run");
    coordinator.drain_all().await.expect("stop the owner's run");
    launch.run_id
}

/// The coordinator of one local session, with the session and its lane.
struct StartedSession {
    coordinator: SwarmCoordinator,
    instance_id: ModelInstanceId,
    lane_id: String,
    unloads: Arc<AtomicUsize>,
    _pumped: handshake_core::process_ledger::PumpedProcessLedgerDrain,
}

/// Starts session `idx` under `create` in a coordinator of its own on `store`.
async fn start_session(
    store: &ModelLaneStore,
    create: &handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation,
    auth: &AuthenticatedLaunch,
    idx: usize,
) -> StartedSession {
    let (ledger, drain) =
        LedgerBatcher::manual_for_tests(LedgerBatcherConfig::default(), Arc::new(NoopOverflowSink))
            .expect("manual process ledger");
    let _pumped = handshake_core::process_ledger::PumpedProcessLedgerDrain::start(drain);
    let unloads = Arc::new(AtomicUsize::new(0));
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8).with_concurrency(2)).with_lease_ttl(Duration::from_secs(3600)),
        Arc::new(DexterityLaunchProofFactory {
            ledger: ledger.clone(),
            loads: Arc::new(AtomicUsize::new(0)),
            unloads: unloads.clone(),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
        store.clone(),
    );
    let (instance_id, lane_id) = spawn_local_session(&coordinator, create, auth, idx).await;
    StartedSession { coordinator, instance_id, lane_id, unloads, _pumped }
}

/// Starts local session `idx` under `create`. Returns the session and its lane.
async fn spawn_local_session(
    coordinator: &SwarmCoordinator,
    create: &handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation,
    auth: &AuthenticatedLaunch,
    idx: usize,
) -> (ModelInstanceId, String) {
    let adapter = DexterityLaunchAdapterKind::LocalModelRuntime;
    let contract = spawn_contract_from_normalized(
        &DexterityLaunchAdapterRegistry::standard()
            .normalize(launch_request(adapter.clone(), idx, ModelLaneStatus::Ready))
            .expect("local launch normalizes"),
    );
    let lane_id = contract.lane_id.clone();
    let spawn = spawn_request_for_adapter(adapter, idx, contract);
    let instance_id = create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.spawn_session(spawn).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("start the local session");
    (instance_id, lane_id)
}

/// The only stored row of a lane, read as root: it can also be read after the login has ended.
async fn stored_lane(
    harness: &Harness,
    lane_id: &str,
) -> handshake_core::storage::surreal::ProjectedRow {
    let inspector = harness.inspector();
    let lanes = inspector.table_selector("model_lane_authority").await.expect("lane authority table");
    let fields = ["event_id", "event_seq", "event_ledger_event_id", "record_json"]
        .map(|name| lanes.field(name).expect("lane authority field"));
    let filter = RowFilter::FieldEquals {
        field: lanes.field("aggregate_id").expect("aggregate_id"),
        value: lane_id.to_owned().into(),
    };
    let rows = inspector.project(&lanes, &fields, filter).await.expect("read the lane as root");
    let [row]: [_; 1] = rows.try_into().expect("one row of the lane");
    row
}

async fn stored_lane_status(harness: &Harness, lane_id: &str) -> String {
    let row = stored_lane(harness, lane_id).await;
    let lane: serde_json::Value =
        serde_json::from_str(row.values["record_json"].as_str().expect("record text")).expect("record JSON");
    lane["status"].as_str().expect("lane status").to_owned()
}

/// Lane, status, reason and last error of every stored cleanup receipt of all logins, read as root and sorted.
async fn stored_receipts(harness: &Harness) -> Vec<[serde_json::Value; 4]> {
    let inspector = harness.inspector();
    let table = inspector.table_selector("model_lane_authority").await.expect("lane authority table");
    let filter = RowFilter::FieldEquals {
        field: table.field("record_kind").expect("record_kind"),
        value: "session_cleanup_receipt".to_owned().into(),
    };
    let rows = inspector
        .project(&table, &[table.field("record_json").expect("record_json")], filter)
        .await
        .expect("read the cleanup receipts as root");
    let mut receipts = rows
        .iter()
        .map(|row| {
            let receipt: serde_json::Value =
                serde_json::from_str(row.values["record_json"].as_str().expect("record text")).expect("record JSON");
            ["lane_id", "status", "reason", "last_error"].map(|name| receipt[name].clone())
        })
        .collect::<Vec<_>>();
    receipts.sort_by_key(|receipt| receipt[0].to_string());
    receipts
}

/// Red when the shutdown, which has no login of its own, cannot store the end of a lane whose login is still
/// signed in, or when any other caller without a login can use the operation that the session keeps for it.
#[tokio::test]
async fn only_the_shutdown_ends_a_lane_under_the_operation_of_its_launch() {
    let (harness, auth) = authenticated_launch_harness("drain-live-login").await;
    let started = start_session(&harness.store, &auth.create, &auth, 0).await;
    let coordinator = &started.coordinator;

    coordinator
        .cancel_session(started.instance_id, "a caller without a login")
        .await
        .expect_err("a caller without a login cannot store the end of the lane");
    coordinator
        .retry_pending_session_cleanups()
        .await
        .expect_err("neither can the background retry");
    assert_eq!(stored_lane_status(&harness, &started.lane_id).await, "ready");
    assert_eq!(coordinator.live_session_count(), 1);

    coordinator.drain_all().await.expect("the shutdown ends the session");
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(started.unloads.load(Ordering::SeqCst), 1);
    assert_eq!(stored_lane_status(&harness, &started.lane_id).await, "cancelled");
    let receipts = harness.store.test_cleanup_receipts_bounded(4).await.expect("read the cleanup receipt");
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].status, "completed");
    assert_eq!(receipts[0].lane_id.as_deref(), Some(started.lane_id.as_str()));
    // The first caller chose the intent, and the shutdown finished it.
    assert_eq!(receipts[0].reason, "a caller without a login");

    drop(started);
    drop(auth);
    harness.cleanup().await;
}

#[derive(Clone, Copy, Debug)]
enum AccessEnd {
    SessionRevoked,
    SessionExpired,
    GrantRevoked,
    GrantExpired,
    /// The login lives on in another access space.
    SpaceChanged,
    /// What a disabled account and a deleted workspace do to the login in memory.
    AccessRevoked,
}

/// Red when the shutdown reports an error for a session whose login or launch grant has ended for good, when it
/// changes the lane of that session, or when the kept operation of a session holds up a logout.
#[tokio::test]
async fn a_shutdown_closes_a_session_whose_access_has_ended_and_leaves_its_lane_open() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;

    const SHORT: Duration = Duration::from_secs(20);
    for end in [
        AccessEnd::SessionRevoked,
        AccessEnd::SessionExpired,
        AccessEnd::GrantRevoked,
        AccessEnd::GrantExpired,
        AccessEnd::SpaceChanged,
        AccessEnd::AccessRevoked,
    ] {
        let (harness, auth) = authenticated_launch_harness("drain-ended-access").await;
        let storage = &harness.storage;
        let mut request = workspace_authorization(
            &auth.account,
            auth.account.binding_token(),
            harness.exact.workspace_id.as_str(),
            ResourceAction::Create,
            "fs.write",
        );
        let mut scope = harness.scope.clone();
        let owning = storage
            .authorize_protected_resource(request.clone())
            .await
            .expect("the grant of the workspace creator");
        let mut expires = None;
        match end {
            AccessEnd::SessionExpired => {
                let short = other_session_of_the_owner(&harness, &auth, SHORT).await;
                scope = scope.with_session(AuthenticatedSessionRef::from_uuid(
                    uuid::Uuid::parse_str(&short.session_id).expect("session UUID"),
                ));
                register_active_context(&harness.lifecycle, &scope);
                expires = Some(short.expires_at);
                request.session_token = short.token;
            }
            AccessEnd::GrantExpired => {
                // Afterwards the login has no other Create, so the launch runs under the one that expires.
                let expires_at = chrono::Utc::now() + chrono::Duration::seconds(20);
                expires = Some(expires_at);
                for (action, capability, expires_at) in [
                    (ResourceAction::Read, "fs.read", None),
                    (ResourceAction::Create, "fs.write", Some(expires_at)),
                ] {
                    storage
                        .grant_resource(
                            &auth.account.account_id,
                            &auth.account.access_space_id,
                            ResourceGrantSpec {
                                principal_id: auth.account.principal_id.clone(),
                                resource_id: owning.resource_id.clone(),
                                actions: vec![action],
                                capability_ids: vec![capability.into()],
                                expires_at,
                                delegation_chain: owning.delegation_chain.clone(),
                            },
                        )
                        .await
                        .expect("grant one action");
                }
                storage.revoke_grant(&owning.grant_id).await.expect("withdraw the creator's grant");
            }
            _ => {}
        }
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("exact scope");
        let store =
            ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope, harness.lifecycle.clone());
        let create = AuthenticatedModelLaneTestOperation::authorize(storage.clone(), request, exact.clone())
            .await
            .expect("authorize the Create of the launch");
        let started = start_session(&store, &create, &auth, 0).await;

        let limit = Duration::from_secs(5);
        match end {
            AccessEnd::SessionRevoked => tokio::time::timeout(limit, storage.revoke_session(&auth.account.session_id))
                .await
                .expect("a logout does not wait for the session")
                .expect("revoke the login session"),
            AccessEnd::GrantRevoked => tokio::time::timeout(limit, storage.revoke_grant(&owning.grant_id))
                .await
                .expect("a revocation does not wait for the session")
                .expect("revoke the launch grant"),
            AccessEnd::SessionExpired | AccessEnd::GrantExpired => {
                let left = expires.expect("the stored end of the access") - chrono::Utc::now();
                tokio::time::sleep(left.to_std().unwrap_or_default() + Duration::from_secs(1)).await;
            }
            AccessEnd::SpaceChanged => {
                let key = &auth.account.actor_id;
                let other_space = storage
                    .provision_principal(
                        key,
                        key,
                        "human_account",
                        key,
                        "Operator",
                        &["fs.read".to_owned()],
                        &format!("{key}-other-space"),
                        None,
                        Duration::from_secs(3600),
                    )
                    .await
                    .expect("provision another access space of the account");
                storage
                    .switch_session_access_space(
                        &auth.account.session_id,
                        &other_space.identity.access_space_id,
                    )
                    .await
                    .expect("change the access space of the login");
            }
            AccessEnd::AccessRevoked => {
                harness.lifecycle.revoke(&exact).expect("revoke the access in memory");
            }
        }
        started
            .coordinator
            .drain_all()
            .await
            .unwrap_or_else(|error| panic!("{end:?}: the shutdown has nothing left to do: {error}"));
        assert_eq!(started.coordinator.live_session_count(), 0, "{end:?}");
        assert_eq!(started.unloads.load(Ordering::SeqCst), 1, "{end:?}: the runtime is unloaded once");
        assert_eq!(stored_lane_status(&harness, &started.lane_id).await, "ready", "{end:?}");

        drop(started);
        drop(create);
        drop(store);
        drop(auth);
        harness.cleanup().await;
    }
}

/// Red when a logout hides that the end of a lane may or may not be stored: that shutdown must report an error.
#[tokio::test]
async fn a_shutdown_after_a_logout_still_reports_an_undecided_end_of_a_lane() {
    let (harness, auth) = authenticated_launch_harness("drain-undecided-end").await;
    let started = start_session(&harness.store, &auth.create, &auth, 0).await;
    let coordinator = &started.coordinator;
    coordinator.set_terminal_commit_uncertain_for_test();
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            Ok(coordinator.cancel_session(started.instance_id, "its result stays unknown").await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("the result of the lane write is unknown");
    harness.storage.revoke_session(&auth.account.session_id).await.expect("log out");

    coordinator.drain_all().await.expect_err("nobody knows whether the end of the lane is stored");
    assert_eq!(coordinator.live_session_count(), 1, "the session stays registered");
    assert_eq!(started.unloads.load(Ordering::SeqCst), 1, "its runtime is unloaded all the same");

    drop(started);
    drop(auth);
    harness.cleanup().await;
}

/// A coordinator serves one login, so two logins are two coordinators on one database that stop together. Red when the
/// shutdown of the ended login fails, changes its lane, or keeps the lane of the live login from getting its end.
#[tokio::test]
async fn one_shutdown_ends_the_lane_of_the_live_login_and_leaves_that_of_the_ended_one() {
    use handshake_core::storage::surreal::resource_authority::ResourceAction;
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;

    let (harness, auth) = authenticated_launch_harness("drain-two-logins").await;
    let storage = &harness.storage;
    let other = other_session_of_the_owner(&harness, &auth, Duration::from_secs(3600)).await;
    let scope = harness.scope.clone().with_session(AuthenticatedSessionRef::from_uuid(
        uuid::Uuid::parse_str(&other.session_id).expect("session UUID"),
    ));
    register_active_context(&harness.lifecycle, &scope);
    let mut request = workspace_authorization(
        &auth.account,
        auth.account.binding_token(),
        harness.exact.workspace_id.as_str(),
        ResourceAction::Create,
        "fs.write",
    );
    request.session_token = other.token.clone();
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("exact scope");
    let store = ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope, harness.lifecycle.clone());
    let create = AuthenticatedModelLaneTestOperation::authorize(storage.clone(), request, exact)
        .await
        .expect("authorize the Create of the other login");

    let live = start_session(&harness.store, &auth.create, &auth, 0).await;
    let ended = start_session(&store, &create, &auth, 1).await;
    storage.revoke_session(&other.session_id).await.expect("the other login logs out");
    let untouched = stored_lane(&harness, &ended.lane_id).await;

    let (live_drain, ended_drain) = tokio::join!(live.coordinator.drain_all(), ended.coordinator.drain_all());
    live_drain.expect("the shutdown of the live login");
    ended_drain.expect("the shutdown of the ended login has nothing left to do");
    for session in [&live, &ended] {
        assert_eq!(session.coordinator.live_session_count(), 0);
        assert_eq!(session.unloads.load(Ordering::SeqCst), 1);
    }
    assert_eq!(stored_lane_status(&harness, &live.lane_id).await, "cancelled");
    assert_eq!(stored_lane_status(&harness, &ended.lane_id).await, "ready");
    assert_eq!(stored_lane(&harness, &ended.lane_id).await, untouched);
    // Nothing is stored for a login that has ended, not even a receipt.
    assert_eq!(
        stored_receipts(&harness).await,
        [[json!(live.lane_id), json!("completed"), json!("drain_all"), json!(null)]]
    );

    drop((live, ended));
    drop((create, store));
    drop(auth);
    harness.cleanup().await;
}

/// The same inside one coordinator, where only the launch grants can differ. Red when the ended grant of one session
/// decides about the other one, or when the lane of the ended grant gets its end under the newer grant.
#[tokio::test]
async fn one_shutdown_tells_two_launch_grants_of_a_login_apart() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};

    let (harness, auth) = authenticated_launch_harness("drain-two-grants").await;
    let storage = &harness.storage;
    let owning = storage
        .authorize_protected_resource(workspace_authorization(
            &auth.account,
            auth.account.binding_token(),
            harness.exact.workspace_id.as_str(),
            ResourceAction::Create,
            "fs.write",
        ))
        .await
        .expect("the grant of the workspace creator");
    let ended = start_session(&harness.store, &auth.create, &auth, 0).await;
    for (action, capability) in [(ResourceAction::Read, "fs.read"), (ResourceAction::Create, "fs.write")] {
        storage
            .grant_resource(
                &auth.account.account_id,
                &auth.account.access_space_id,
                ResourceGrantSpec {
                    principal_id: auth.account.principal_id.clone(),
                    resource_id: owning.resource_id.clone(),
                    actions: vec![action],
                    capability_ids: vec![capability.into()],
                    expires_at: None,
                    delegation_chain: owning.delegation_chain.clone(),
                },
            )
            .await
            .expect("grant one action");
    }
    storage.revoke_grant(&owning.grant_id).await.expect("withdraw the grant of the first launch");
    // Every use of `auth.create` looks up a live grant, so this launch runs under the new one.
    let (_, live_lane) = spawn_local_session(&ended.coordinator, &auth.create, &auth, 1).await;
    assert_eq!(ended.coordinator.live_session_count(), 2);
    let untouched = stored_lane(&harness, &ended.lane_id).await;

    ended.coordinator.drain_all().await.expect("one shutdown for both sessions");
    assert_eq!(ended.coordinator.live_session_count(), 0);
    assert_eq!(ended.unloads.load(Ordering::SeqCst), 2);
    assert_eq!(stored_lane_status(&harness, &live_lane).await, "cancelled");
    assert_eq!(stored_lane_status(&harness, &ended.lane_id).await, "ready");
    assert_eq!(stored_lane(&harness, &ended.lane_id).await, untouched);
    assert_eq!(
        stored_receipts(&harness).await,
        [
            [
                json!(ended.lane_id),
                json!("cleanup_pending"),
                json!("drain_all"),
                json!("the grant of its launch was revoked"),
            ],
            [json!(live_lane), json!("completed"), json!("drain_all"), json!(null)],
        ]
    );

    drop(ended);
    drop(auth);
    harness.cleanup().await;
}

const REFUSED_TEARDOWN: &str = "the test program does not end";

/// Starts cloud sessions without a provider. The first teardown waits for `release`, and fails after that if
/// `refuse_first` is set. Every later one succeeds.
struct HeldTeardownFactory {
    ledger: LedgerBatcher,
    scope: ExactResourceScopeAttribution,
    refuse_first: bool,
    teardowns: Arc<AtomicUsize>,
    arrived: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ModelSessionFactory for HeldTeardownFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        let record_id = ProcessOwnershipRecordId::new_v7();
        let os_pid = 57000 + request.instance_id.instance;
        let start = ProcessStart::new(
            proof_process_engine_kind(request),
            request.owner_role.clone(),
            request.owner_wp.clone(),
        )
        .with_process_uuid(record_id.as_uuid())
        .with_os_pid(os_pid)
        .with_parent_session_id(request.parent_session_id.clone())
        .with_wp_id(request.wp_id.clone().unwrap_or_default())
        .with_mt_id(request.mt_id.clone().unwrap_or_default())
        .with_metadata_jsonb(json!({
            "owner_account_id": self.scope.owner_account_id.to_string(),
            "actor_principal_id": self.scope.actor_principal_id.to_string(),
            "authenticated_session_id": self.scope.authenticated_session_id.to_string(),
            "access_space_id": self.scope.access_space_id.to_string(),
            "workspace_id": self.scope.workspace_id.to_string(),
        }));
        self.ledger
            .record_start(start)
            .map_err(|err| SwarmError::LedgerFailed(err.to_string()))?;

        let refuse_first = self.refuse_first;
        let (teardowns, arrived, release) =
            (self.teardowns.clone(), self.arrived.clone(), self.release.clone());
        let teardown: handshake_core::swarm_orchestration::SessionTeardown = Arc::new(move || {
            let (teardowns, arrived, release) = (teardowns.clone(), arrived.clone(), release.clone());
            Box::pin(async move {
                if teardowns.fetch_add(1, Ordering::SeqCst) == 0 {
                    arrived.notify_one();
                    release.notified().await;
                    if refuse_first {
                        return Err(SwarmError::Internal(REFUSED_TEARDOWN.into()));
                    }
                }
                Ok(())
            })
        });
        let unused = || Arc::new(AtomicUsize::new(0));
        Ok(LiveSession::new(
            Arc::new(DexterityLaunchProofRuntime::new(unused(), unused())),
            ModelId::new_v7(),
            CancellationToken::new(),
            teardown,
            record_id,
            os_pid,
        ))
    }
}

/// The shutdown waits for the revocation. Red when it does not, or when it writes the end or a receipt of the lane a
/// second time.
#[test]
fn a_shutdown_waits_for_a_running_cloud_revocation() {
    large_stack_support::run_on_large_stack(
        "a_shutdown_waits_for_a_running_cloud_revocation",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        || shutdown_during_a_cloud_revocation(false),
    );
}

/// The program does not end for the revocation, so the shutdown ends it. The end of the lane stays with the
/// revocation, which stores it when it is repeated. Red when the shutdown gives up with the first owner, or when it
/// stores an end that belongs to the revocation.
#[test]
fn a_shutdown_ends_the_program_that_a_failed_cloud_revocation_left() {
    large_stack_support::run_on_large_stack(
        "a_shutdown_ends_the_program_that_a_failed_cloud_revocation_left",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        || shutdown_during_a_cloud_revocation(true),
    );
}

async fn shutdown_during_a_cloud_revocation(owner_fails: bool) {
    use handshake_core::process_ledger::{
        drain_and_join_ledger_writer, LedgerDrainJoinOutcome, LedgerEventKind, ReclaimResourceScope,
    };
    use handshake_core::storage::surreal::{
        resource_authority::ResourceAction, SurrealProcessLedgerStore,
    };
    use handshake_core::swarm_orchestration::SwarmFrEventId;
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;

    const REVOKER: &str = "operator://mt003/revocation-at-shutdown";
    const WHY: &str = "no longer wanted";
    const LIMIT: Duration = Duration::from_secs(60);
    let stop_reason = format!("CX-MM-007 cloud consent revoked: {WHY}");

    let (harness, auth) = authenticated_launch_harness("drain-cloud-revocation").await;
    let ledger_store = Arc::new(SurrealProcessLedgerStore::new(harness.storage.clone()));
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        ledger_store.clone(),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let teardowns = Arc::new(AtomicUsize::new(0));
    let (arrived, release) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8))
            .with_lease_ttl(Duration::from_secs(3600))
            .with_teardown_timeout(Duration::from_secs(120)),
        Arc::new(HeldTeardownFactory {
            ledger: ledger.clone(),
            scope: harness.exact.clone(),
            refuse_first: owner_fails,
            teardowns: teardowns.clone(),
            arrived: arrived.clone(),
            release: release.clone(),
        }),
        sink.clone(),
        ledger.clone(),
        harness.store.clone(),
    );

    let adapter = DexterityLaunchAdapterKind::ByokCloudOpenAi;
    let contract = spawn_contract_from_normalized(
        &DexterityLaunchAdapterRegistry::standard()
            .normalize(launch_request(adapter.clone(), 0, ModelLaneStatus::Ready))
            .expect("cloud launch normalizes"),
    );
    let (run_id, lane_id) = (contract.run_id.clone(), contract.lane_id.clone());
    let consent = contract.consent_receipt_ref.clone().expect("cloud launch has a consent receipt");
    let spawn = spawn_request_for_adapter(adapter.clone(), 0, contract);
    let instance_id = spawn.instance_id;
    auth.create
        .run_with_configured_registry(auth.capabilities.clone(), async {
            seed_cloud_launch_authority(&harness.store, &spawn, &adapter, 0).await;
            Ok(coordinator.spawn_session(spawn).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("start the cloud session");
    let update = AuthenticatedModelLaneTestOperation::authorize(
        harness.storage.clone(),
        workspace_authorization(
            &auth.account,
            auth.account.binding_token(),
            harness.exact.workspace_id.as_str(),
            ResourceAction::Update,
            "fs.write",
        ),
        harness.exact.clone(),
    )
    .await
    .expect("authorize the Update of the revocation");
    let revoke = || async {
        update
            .run_with_configured_registry(auth.capabilities.clone(), async {
                Ok(coordinator.revoke_cloud_consent_receipt(&consent, REVOKER, WHY).await)
            })
            .await
            .expect("authenticate Workspace Update")
    };

    let inspector = harness.inspector();
    let cloud_kinds =
        || async { stored_kinds(&inspector, "model_lane_cloud_authority", "kind", &run_id).await };
    let cloud_events =
        || async { stored_kinds(&inspector, "model_lane_cloud_event_ledger", "aggregate_kind", &run_id).await };
    let receipt = || async {
        let receipts =
            harness.store.test_cleanup_receipts_bounded(4).await.expect("read the cleanup receipts");
        let [receipt]: [_; 1] = receipts.try_into().expect("one cleanup receipt");
        receipt
    };
    let ends_in = |kinds: &[String]| kinds.iter().filter(|kind| *kind == "lane_terminal").count();
    let launched = stored_lane(&harness, &lane_id).await;

    coordinator.set_terminate_trace_enabled_for_test(true);
    let traced = |step: &str| {
        coordinator
            .terminate_trace_events()
            .iter()
            .any(|event| event.instance_id == instance_id && event.step.starts_with(step))
    };
    let shutdown = async {
        tokio::time::timeout(LIMIT, arrived.notified()).await.expect("the revocation ends the program");
        let mut drain = Box::pin(coordinator.drain_all());
        let waits = async {
            while !traced("wait_owner_in_progress") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            drained = &mut drain => panic!("the shutdown did not wait for the revocation: {drained:?}"),
            waited = tokio::time::timeout(LIMIT, waits) => waited.expect("the shutdown reaches the session"),
        }
        let held = (receipt().await, cloud_kinds().await, cloud_events().await);
        release.notify_one();
        (drain.await, held)
    };
    let (revoked, (drained, (held, held_kinds, held_events))) = tokio::join!(revoke(), shutdown);

    // While both ran, only the revocation had written.
    assert_eq!((held.status.as_str(), held.last_error.as_deref()), ("cleanup_pending", None));
    assert!(held_kinds.iter().any(|kind| kind == "consent_revocation"), "{held_kinds:?}");
    assert_eq!((ends_in(&held_kinds), ends_in(&held_events)), (0, 0));

    drained.expect("the shutdown leaves no program and no session behind");
    assert_eq!(coordinator.live_session_count(), 0);
    let refusal = SwarmError::Internal(REFUSED_TEARDOWN.into()).to_string();
    let mut ended_kinds = held_kinds.clone();
    ended_kinds.push("lane_terminal".into());
    ended_kinds.sort();
    let first = if owner_fails {
        assert_eq!(revoked.expect_err("the program did not end for the revocation").to_string(), refusal);
        assert!(traced("concurrent_owner_failed"), "the shutdown took over from the failed owner");
        assert_eq!(teardowns.load(Ordering::SeqCst), 2);
        let mut open = held.clone();
        open.last_error = Some(refusal);
        assert_eq!(receipt().await, open, "the receipt stays open for the revocation");
        assert_eq!(cloud_kinds().await, held_kinds, "the shutdown stores no end of the lane");
        assert_eq!(cloud_events().await, held_events);
        None
    } else {
        assert!(traced("completed_by_concurrent_owner"), "the shutdown took the result of the revocation");
        assert_eq!(teardowns.load(Ordering::SeqCst), 1);
        assert_eq!(cloud_kinds().await, ended_kinds);
        Some(revoked.expect("the revocation ends the lane"))
    };
    let process_scope = ReclaimResourceScope::from_exact(&harness.exact).expect("exact process scope");
    let stored_stop = || async {
        ledger_store
            .inspect_ownership_by_process_uuid(&process_scope, held.process_uuid)
            .await
            .expect("read the process owner")
            .expect("the process has an owner row")
    };
    let stop = stored_stop().await;
    assert_eq!(stop.lifecycle_state, LedgerEventKind::Stop);
    assert_eq!((stop.exit_code, stop.stop_reason.as_deref()), (Some(-1), Some(stop_reason.as_str())));

    // The same revocation again: it stores what is still missing, and nothing twice.
    let lanes = revoke().await.expect("repeat the revocation after the shutdown");
    if let Some(first) = &first {
        assert_eq!(&lanes, first);
    }
    let [lane] = lanes.as_slice() else {
        panic!("the consent covers one lane, not {}", lanes.len());
    };
    assert_eq!((lane.lane_id.as_str(), &lane.status), (lane_id.as_str(), &ModelLaneStatus::Cancelled));
    let mut completed = held.clone();
    completed.status = "completed".into();
    assert_eq!(receipt().await, completed, "one receipt with the same events");
    assert_eq!(completed.lane_id.as_deref(), Some(lane_id.as_str()));
    assert_eq!(completed.instance_id, instance_id.to_string());
    assert_eq!(
        (completed.terminal_state.as_str(), completed.reason.as_str(), completed.exit_code),
        ("Cancelled", stop_reason.as_str(), -1)
    );
    assert_eq!(cloud_kinds().await, ended_kinds, "one end of the lane");
    assert_eq!(ends_in(&cloud_events().await), 1);
    let event = cancellation_proof_row(
        &harness,
        "model_lane_cloud_event_ledger",
        "event_id",
        &lane.event_ledger_event_id,
        &["aggregate_kind", "payload_json"],
    )
    .await;
    assert_eq!(event.values["aggregate_kind"], "lane_terminal");
    let payload: serde_json::Value =
        serde_json::from_str(event.values["payload_json"].as_str().expect("event text")).expect("event JSON");
    assert_eq!(payload["provider_call_cancelled"], true);
    // The end of a revoked lane is a row of its own. The row of the launch stays as it was.
    assert_eq!(stored_lane(&harness, &lane_id).await, launched);
    assert_eq!(stored_stop().await, stop, "no second STOP");
    for id in [SwarmFrEventId::SessionCancelled, SwarmFrEventId::ResourceEvicted] {
        assert_eq!(sink.count_of(id), 1, "{id:?}");
    }

    drop(coordinator);
    assert!(matches!(
        drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(5)).await,
        LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained,
    ));
    drop((ledger, ledger_store));
    drop(inspector);
    drop(update);
    drop(auth);
    harness.cleanup().await;
}

/// Every other caller gets the same status and the same bytes from all seven entry points, whether
/// or not the run, the owner session or the body it names is valid, and nothing happens.
#[test]
fn mounted_product_refuses_every_other_caller_alike_and_without_side_effects() {
    large_stack_support::run_on_large_stack(
        "mounted_product_refuses_every_other_caller_alike_and_without_side_effects",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        mounted_product_refuses_every_other_caller_alike_and_without_side_effects_body,
    );
}

async fn mounted_product_refuses_every_other_caller_alike_and_without_side_effects_body() {
    use handshake_core::storage::surreal::resource_authority::ResourceAction;

    let (harness, auth) = authenticated_launch_harness("mounted-refusals").await;
    let run_id = launch_owner_run(&harness, &auth).await;
    let product = MountedProduct::mount(&harness, &auth).await;
    let cap = product.coordinator.requested_max_concurrent();

    let limit = "/operator-chat/swarm/max-concurrent";
    let transcript = "/operator-chat/transcript/";
    let entries = [
        entry_point("models", "GET", "/operator-chat/models", ""),
        entry_point("limit", "GET", limit, ""),
        entry_point("budget", "GET", "/operator-chat/swarm/budget", ""),
        entry_point("new limit", "PUT", limit, json!({"max_concurrent": cap + 1})),
        entry_point("new limit, invalid body", "PUT", limit, "{"),
        entry_point("selection", "POST", "/operator-chat/selection", selection_for(&run_id)),
        entry_point("selection, unknown run", "POST", "/operator-chat/selection", selection_for("run-unknown")),
        entry_point("selection, invalid body", "POST", "/operator-chat/selection", "{"),
        entry_point("transcript", "GET", &format!("{transcript}{run_id}"), ""),
        entry_point("transcript, unknown run", "GET", &format!("{transcript}run-unknown"), ""),
        entry_point("console", "GET", "/wp1/diagnostics/console/stream", ""),
        entry_point("console under /api", "GET", "/api/wp1/diagnostics/console/stream", ""),
        entry_point("limit under /api", "GET", &format!("/api{limit}"), ""),
        cli_launch("launch, registered owner session", REGISTERED_OWNER_SESSION),
        cli_launch("launch, unknown owner session", "owner-session-unknown"),
        entry_point("launch, invalid body", "POST", "/operator-chat/launch", "{"),
    ];

    let channel = auth.account.binding_token();
    let hour = Duration::from_secs(3600);
    let expired = other_session_of_the_owner(&harness, &auth, Duration::from_millis(1)).await;
    let revoked = other_session_of_the_owner(&harness, &auth, hour).await;
    harness.storage.revoke_session(&revoked.session_id).await.expect("revoke a session");
    let other_session = other_session_of_the_owner(&harness, &auth, hour).await;
    let other_account = account_session_support::OwnerSession::provision(&harness.storage, channel).await;
    let mut other_workspace = auth.account.headers();
    other_workspace.insert("x-handshake-workspace", "workspace-other".parse().expect("header value"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let owner_token = auth.account.session_token.as_str();
    let mut callers = vec![
        ("no headers", session_headers(None, None)),
        ("no session token", session_headers(None, Some(channel))),
        ("malformed session token", session_headers(Some("not-a-token"), Some(channel))),
        ("unknown session token", session_headers(Some(&"0".repeat(64)), Some(channel))),
        ("no channel binding", session_headers(Some(owner_token), None)),
        ("expired session", session_headers(Some(&expired.token), Some(channel))),
        ("revoked session", session_headers(Some(&revoked.token), Some(channel))),
        ("other session of the account", session_headers(Some(&other_session.token), Some(channel))),
        ("other account", other_account.headers()),
        ("other workspace", other_workspace),
    ];

    let mut accepted = Vec::new();
    refuse_all(&product, &entries, &callers, &mut accepted).await;

    // Last, because it takes the capability from the mounted session itself.
    for (action, capability) in [
        (ResourceAction::Read, "fs.read"),
        (ResourceAction::Create, "fs.write"),
        (ResourceAction::Update, "fs.write"),
    ] {
        while let Ok(decision) = harness
            .storage
            .authorize_protected_resource(workspace_authorization(
                &auth.account, channel, harness.exact.workspace_id.as_str(), action, capability,
            ))
            .await
        {
            harness.storage.revoke_grant(&decision.grant_id).await.expect("revoke the grant");
        }
    }
    callers = vec![("mounted session without its grants", auth.account.headers())];
    refuse_all(&product, &entries, &callers, &mut accepted).await;

    assert!(accepted.is_empty(), "not refused with the constant answer:\n{}", accepted.join("\n"));
    assert_eq!(product.probe.calls.load(Ordering::SeqCst), 0, "no CLI sign-in probe started");
    assert_eq!(product.coordinator.requested_max_concurrent(), cap, "the limit is unchanged");
    let audits = harness
        .inspector()
        .table_selector("kernel_event_ledger")
        .await
        .expect("kernel_event_ledger is in the embedded catalog");
    let kind = audits.field("aggregate_type").expect("aggregate_type");
    let rows = harness
        .inspector()
        .project(&audits, &[kind.clone()], RowFilter::FieldEquals {
            field: kind,
            value: "selection_audit".to_owned().into(),
        })
        .await
        .expect("read the stored selections");
    assert!(rows.is_empty(), "no selection is stored");
    let inspector = harness.inspector();
    let lanes = inspector.table_selector("model_lane_authority").await.expect("lane authority table");
    for kind in ["run", "lane"] {
        let of_kind = RowFilter::FieldEquals {
            field: lanes.field("record_kind").expect("record_kind"),
            value: kind.to_owned().into(),
        };
        let stored = inspector.row_count(&lanes, of_kind).await.expect("count the stored rows");
        assert_eq!(stored, 1, "a refused launch stores no {kind}; the owner's own is the only one");
    }
    drop(inspector);

    product.retire().await;
    drop(auth);
    harness.cleanup().await;
}

/// Adds one line to `accepted` for every request that does not get the constant refusal.
async fn refuse_all(
    product: &MountedProduct,
    entries: &[EntryPoint],
    callers: &[(&str, axum::http::HeaderMap)],
    accepted: &mut Vec<String>,
) {
    for (caller, headers) in callers {
        for entry in entries {
            let response = product.send(entry, headers).await;
            let status = response.status();
            // An accepted console stream never ends, so only a refusal has its body read.
            if status != axum::http::StatusCode::FORBIDDEN {
                accepted.push(format!("{caller}, {}: {status}", entry.label));
                continue;
            }
            let body = axum::body::to_bytes(response.into_body(), 4096).await.expect("refusal body");
            if &body[..] != br#"{"error":"HSK-403-PROTECTED-RESOURCE"}"# {
                accepted.push(format!("{caller}, {}: {}", entry.label, String::from_utf8_lossy(&body)));
            }
        }
    }
}

/// The mounted session itself reaches each of the seven entry points.
#[test]
fn mounted_product_serves_the_mounted_session() {
    large_stack_support::run_on_large_stack(
        "mounted_product_serves_the_mounted_session",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        mounted_product_serves_the_mounted_session_body,
    );
}

async fn mounted_product_serves_the_mounted_session_body() {
    use axum::http::StatusCode;

    let (harness, auth) = authenticated_launch_harness("mounted-session").await;
    let run_id = launch_owner_run(&harness, &auth).await;
    let product = MountedProduct::mount(&harness, &auth).await;
    let headers = auth.account.headers();
    let answer = async |entry: EntryPoint, expected: StatusCode| -> serde_json::Value {
        let response = product.send(&entry, &headers).await;
        assert_eq!(response.status(), expected, "{}", entry.label);
        let body = axum::body::to_bytes(response.into_body(), 256 * 1024).await.expect("answer body");
        serde_json::from_slice(&body).expect("answer JSON")
    };

    let limit = "/operator-chat/swarm/max-concurrent";
    let before = answer(entry_point("limit", "GET", limit, ""), StatusCode::OK).await;
    assert_eq!(before["requested"], json!(product.coordinator.requested_max_concurrent()));
    let changed = answer(
        entry_point("new limit", "PUT", limit, json!({"max_concurrent": 2})), StatusCode::OK,
    ).await;
    assert_eq!(changed["requested"], 2);
    assert_eq!(product.coordinator.requested_max_concurrent(), 2);

    answer(entry_point("models", "GET", "/operator-chat/models", ""), StatusCode::OK).await;
    assert!(product.probe.calls.load(Ordering::SeqCst) > 0, "the listing asked the CLI probe");

    let recorded = answer(
        entry_point("selection", "POST", "/operator-chat/selection", selection_for(&run_id)),
        StatusCode::OK,
    ).await;
    assert_eq!(recorded["status"], "recorded");

    let transcript = answer(
        entry_point("transcript", "GET", &format!("/operator-chat/transcript/{run_id}"), ""),
        StatusCode::OK,
    ).await;
    assert_eq!(transcript["run_id"], json!(run_id));

    // Past the caller check a launch is judged as before: this owner session is not registered.
    let launch = answer(cli_launch("launch", "owner-session-unknown"), StatusCode::BAD_REQUEST).await;
    assert_eq!(launch["code"], "owner_session_not_registered");

    let console = product
        .send(&entry_point("console", "GET", "/wp1/diagnostics/console/stream", ""), &headers)
        .await;
    assert_eq!(console.status(), StatusCode::OK);
    assert_eq!(console.headers()["content-type"], "text/event-stream");
    drop(console);

    product.retire().await;
    drop(auth);
    harness.cleanup().await;
}
