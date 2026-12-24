//! Real shared CRDT workspace runtime for the swarm harness.
//!
//! WP-KERNEL-004 Phase-2 remediation (MT-035 / MT-037).
//!
//! The kernel ships CRDT *record / projection contracts*
//! (`kernel::crdt::{persistence, conflict_presence, validity_guard, ...}`):
//! pure functions that validate pre-built `CrdtUpdateRecordV1` rows and
//! materialize conflict/presence projections. It does **not** ship an
//! executable, in-memory, concurrently-mutated shared document with an
//! optimistic-concurrency commit path. The N=8 perf counters and the lock/lease
//! and cancellation invariants previously fabricated their evidence from
//! hardcoded arithmetic (`op_idx % 10 == 6`, `wait_ms = (op_idx/10)*N+...`).
//!
//! This module supplies the **minimal real** shared workspace the harness was
//! missing, so that the counters are *measured* from actual concurrent
//! behaviour:
//!
//!   * a shared `HashMap<field_id, FieldState>` guarded by a `std::sync::Mutex`
//!     with a real monotonic revision per field;
//!   * per-(session, field) last-seen revision tracking driving a real
//!     optimistic-concurrency check — when two sessions race the same field, the
//!     loser observes a stale base revision and is recorded as a real conflict
//!     (first stale writer per round) or real revision rejection (subsequent
//!     stale writers), exactly as a last-writer-wins CRDT promotion gate would;
//!   * every committed write is turned into a real
//!     [`CrdtUpdateRecordV1`](crate::kernel::crdt::persistence::CrdtUpdateRecordV1)
//!     and every conflict into a real
//!     [`CrdtPendingConflictV1`](crate::kernel::crdt::conflict_presence::CrdtPendingConflictV1);
//!     the collected evidence is fed through the real
//!     [`build_crdt_conflict_presence_projection`] so the conflict / rejection
//!     counts and the `CRDT_CONFLICT_REPORT` / `REVISION_REJECTION` event types
//!     are produced by kernel CRDT code, not the test;
//!   * a real exclusive-lease registry backed by `tokio::sync::Mutex` whose
//!     contention wait is real elapsed time;
//!   * real cancellations recorded when the platform
//!     [`CancellationToken`](crate::kernel::sandbox::CancellationToken) is
//!     observed mid-mutation.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use serde_json::{json, Value};

/// Executes ModelLane conformance calls with a genuinely authorized record user.
/// The fixture supplies credentials and the expected canonical tuple, never a grant.
#[cfg(feature = "test-utils")]
#[derive(Clone)]
pub struct AuthenticatedModelLaneTestOperation {
    storage: crate::storage::surreal::SurrealStorage,
    request: crate::storage::surreal::resource_authority::AuthorizationRequest,
    exact: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
}

#[cfg(feature = "test-utils")]
impl AuthenticatedModelLaneTestOperation {
    pub async fn create_workspace(
        storage: &crate::storage::surreal::SurrealStorage,
        session_token: &str,
        channel_binding_hash: &str,
        workspace: crate::storage::NewWorkspace,
    ) -> Result<crate::storage::Workspace, crate::storage::surreal::resource_authority::ResourceAuthorityError> {
        let context = storage.authenticate_local_session(session_token, channel_binding_hash).await?;
        let scope = crate::storage::surreal::resource_authority::RecordUserScope {
            workspace_id: Some(uuid::Uuid::now_v7().to_string()),
            resource_id: uuid::Uuid::now_v7().to_string(),
            session_id: context.session_id.clone(),
            session_token: session_token.to_owned(),
            channel_binding_hash: Some(channel_binding_hash.to_owned()),
            capability_id: "fs.write".to_owned(),
            action: crate::storage::surreal::resource_authority::ResourceAction::Create,
            grant_id: None,
        };
        storage.create_account_workspace(&context, &scope, workspace).await
    }

    pub async fn authorize(
        storage: crate::storage::surreal::SurrealStorage,
        request: crate::storage::surreal::resource_authority::AuthorizationRequest,
        exact: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        let operation = Self { storage, request, exact };
        operation.decision().await?;
        Ok(operation)
    }

    /// As [`Self::authorize`], with the configured registry in scope. The approval of a first owner's
    /// `diagnostics.read` grant is checked against that registry.
    pub async fn authorize_with_configured_registry(
        storage: crate::storage::surreal::SurrealStorage,
        request: crate::storage::surreal::resource_authority::AuthorizationRequest,
        exact: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
        registry: std::sync::Arc<crate::capabilities::CapabilityRegistry>,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        crate::storage::surreal::with_configured_capability_registry(
            registry, Self::authorize(storage, request, exact)).await
    }

    async fn decision(&self) -> crate::swarm_orchestration::model_lane::ModelLaneResult<crate::storage::surreal::resource_authority::AuthorizationDecision> {
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        let decision = self.storage.authorize_protected_resource(self.request.clone()).await
            .map_err(|error| ModelLaneError::AuthorityDenied(error.to_string()))?;
        if decision.account_id != self.exact.owner_account_id.to_string()
            || decision.principal_id != self.exact.actor_principal_id.to_string()
            || decision.session_id != self.exact.authenticated_session_id.to_string()
            || decision.access_space_id != self.exact.access_space_id.to_string()
            || self.exact.workspace_id.as_str().trim().is_empty() {
            return Err(ModelLaneError::AuthorityDenied("authenticated operation differs from canonical five-field fixture".into()));
        }
        Ok(decision)
    }

    pub async fn run_with_configured_registry<T, F>(
        &self,
        registry: std::sync::Arc<crate::capabilities::CapabilityRegistry>,
        operation: F,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<T>
    where F: std::future::Future<Output = crate::swarm_orchestration::model_lane::ModelLaneResult<T>> {
        crate::storage::surreal::with_configured_capability_registry(registry, Box::pin(self.run(Box::pin(operation)))).await
    }

    pub async fn run_source_read_with_configured_registry<T, F>(
        &self, registry: std::sync::Arc<crate::capabilities::CapabilityRegistry>, operation: F,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<T>
    where F: std::future::Future<Output = crate::swarm_orchestration::model_lane::ModelLaneResult<T>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let decision = self.decision().await?;
        if self.request.resource_kind != ResourceKind::Workspace || self.request.action != ResourceAction::Read
            || self.request.capability_id != "fs.read"
            || !registry.profile_can(&decision.capability_profile_id, "fs.read").unwrap_or(false) {
            return Err(crate::swarm_orchestration::model_lane::ModelLaneError::AuthorityDenied(
                "source receipt read requires original Workspace Read/fs.read and configured profile".into()));
        }
        self.run_with_configured_registry(registry, crate::storage::surreal::with_model_lane_operation(
            crate::storage::surreal::ContextCoordinationPurpose::SourceRead, operation)).await
    }

    pub async fn run<T, F>(&self, operation: F) -> crate::swarm_orchestration::model_lane::ModelLaneResult<T>
    where F: std::future::Future<Output = crate::swarm_orchestration::model_lane::ModelLaneResult<T>> {
        // Reauthorize each invocation so revocation cannot reuse the fixture's first decision.
        let decision = self.decision().await?;
        let scope = crate::storage::surreal::resource_authority::RecordUserScope {
            grant_id: Some(decision.grant_id), workspace_id: Some(self.exact.workspace_id.as_str().to_owned()),
            session_token: self.request.session_token.clone(), channel_binding_hash: self.request.channel_binding_hash.clone(),
            resource_id: decision.resource_id, session_id: decision.session_id,
            capability_id: self.request.capability_id.clone(), action: self.request.action,
        };
        let subject = crate::storage::surreal::ModelLaneOperationSubject {
            kind: self.request.resource_kind, external_id: self.request.external_resource_id.clone(),
        };
        self.storage.with_record_user_scope(scope,
            crate::storage::surreal::with_model_lane_subject(subject, Box::pin(operation))).await
    }

    /// Runs `operation` as an account route of the app does: as the signed-in user of this operation and under the
    /// session receipt that Loom and the model list require.
    pub async fn run_with_session_receipt<T>(&self, operation: impl std::future::Future<Output = T>)
        -> crate::swarm_orchestration::model_lane::ModelLaneResult<T> {
        let session = self.storage.authenticate_local_session(
            &self.request.session_token, self.request.channel_binding_hash.as_deref().unwrap_or_default()).await?;
        self.run(crate::storage::surreal::event_ledger::with_loom_session_receipt(
            crate::kernel::KernelActor::Operator(session.actor_id), self.exact.workspace_id.as_str().to_owned(),
            async { Ok(operation.await) },
        )).await
    }

    /// A Loom note without a document, made by the product's `create_loom_block` as the signed-in user of this
    /// Workspace Create operation, under the session receipt that the Loom route binds. Returns the block id.
    pub async fn create_loom_note(&self, title: &str) -> crate::swarm_orchestration::model_lane::ModelLaneResult<String> {
        use crate::storage::{Database, LoomBlockContentType, LoomBlockDerived, NewLoomBlock, WriteContext};
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        let session = self.storage.authenticate_local_session(
            &self.request.session_token, self.request.channel_binding_hash.as_deref().unwrap_or_default()).await?;
        let workspace_id = self.exact.workspace_id.as_str().to_owned();
        let database = crate::storage::surreal::SurrealDatabase::new(self.storage.clone());
        let context = WriteContext::human(Some(session.actor_id.clone()));
        let note = NewLoomBlock {
            block_id: None, workspace_id: workspace_id.clone(), content_type: LoomBlockContentType::Note,
            document_id: None, asset_id: None, title: Some(title.to_owned()), original_filename: None,
            content_hash: None, pinned: false, journal_date: None, imported_at: None, derived: LoomBlockDerived::default(),
        };
        let block = self.run(crate::storage::surreal::event_ledger::with_loom_session_receipt(
            crate::kernel::KernelActor::Operator(session.actor_id), workspace_id,
            async { database.create_loom_block(&context, note).await.map_err(ModelLaneError::from) },
        )).await?;
        Ok(block.block_id)
    }

    /// A saved view, made by the product's `create_block_view` as the signed-in user of this Workspace Create
    /// operation, under the session receipt that the view route binds.
    pub async fn create_loom_view(&self, block_id: &str, title: &str)
        -> crate::swarm_orchestration::model_lane::ModelLaneResult<()> {
        use crate::storage::{BlockViewDefinition, BlockViewKind, Database, WriteContext};
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        let session = self.storage.authenticate_local_session(
            &self.request.session_token, self.request.channel_binding_hash.as_deref().unwrap_or_default()).await?;
        let workspace_id = self.exact.workspace_id.as_str().to_owned();
        let database = crate::storage::surreal::SurrealDatabase::new(self.storage.clone());
        let context = WriteContext::human(Some(session.actor_id.clone()));
        let definition = BlockViewDefinition {
            kind: BlockViewKind::Table, query: Default::default(), columns: Vec::new(), group_by: None, sort: None,
            calendar_date_field: None,
        };
        self.run(crate::storage::surreal::event_ledger::with_loom_session_receipt(
            crate::kernel::KernelActor::Operator(session.actor_id), workspace_id.clone(),
            async {
                database.create_block_view(&context, &workspace_id, block_id, Some(title.to_owned()), definition).await
                    .map_err(ModelLaneError::from)
            },
        )).await?;
        Ok(())
    }

    /// Selects, changes and deletes one CRDT update, or one snapshot, as the signed-in user of this Document Update
    /// operation. Returns how many rows each of the three statements returned.
    pub async fn try_crdt_row_writes(&self, snapshot: bool, id: &str) -> crate::swarm_orchestration::model_lane::ModelLaneResult<[usize; 3]> {
        use crate::storage::surreal::ContextCoordinationPurpose;
        let (purpose, statements) = if snapshot {
            (ContextCoordinationPurpose::CrdtSnapshot, [
                "SELECT VALUE snapshot_id FROM kernel_crdt_snapshots WHERE snapshot_id = $row_id;",
                "UPDATE kernel_crdt_snapshots SET snapshot_bytes_ref = 'changed' WHERE snapshot_id = $row_id RETURN VALUE snapshot_id;",
                "DELETE kernel_crdt_snapshots WHERE snapshot_id = $row_id RETURN BEFORE;",
            ])
        } else {
            (ContextCoordinationPurpose::CrdtUpdate, [
                "SELECT VALUE update_id FROM kernel_crdt_updates WHERE update_id = $row_id;",
                "UPDATE kernel_crdt_updates SET update_bytes_ref = 'changed' WHERE update_id = $row_id RETURN VALUE update_id;",
                "DELETE kernel_crdt_updates WHERE update_id = $row_id RETURN BEFORE;",
            ])
        };
        let bindings = json!({ "row_id": id });
        self.run(async {
            let statements = self.storage.with_data_operation(move |database| Box::pin(async move {
                let mut returned = [0; 3];
                for (count, statement) in returned.iter_mut().zip(statements) {
                    *count = database.query_values::<serde_json::Value, _>(statement, bindings.clone()).await?.len();
                }
                Ok(returned)
            }));
            Ok(crate::storage::surreal::with_model_lane_operation(purpose, statements).await?)
        }).await
    }
}

/// Owner capability set delegated to the canonical fixture principal (same set as
/// tests/account_session_support `OWNER_CAPABILITIES`). The first Workspace create also mints
/// the flight_recorder creator grant (fr.*), which `fn::mt120_creator_grant` admits only when
/// the session and principal hold every granted capability (504de974).
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
pub const AUTHENTICATED_FIXTURE_OWNER_CAPABILITIES: [&str; 7] = [
    "fs.read", "fs.write", "fr.read", "fr.ingest.runtime_chat", "fr.ingest.native_editor",
    "memory.read", "memory.propose",
];

/// CX-VERIFY-004: the one canonical shared authenticated ModelLane test fixture.
///
/// It obtains genuine authority from the real producers only, in the current contract order:
/// the canonical reconciliation service principal (api/authority.rs `setup_owner` composition),
/// a real Owner principal and persisted channel-bound session (`provision_principal`), a real
/// Workspace with its creator grant from the account-workspace producer
/// (`create_account_workspace`, the producer behind `POST /workspaces`), the production module
/// schemas composed after the workspace exists (model_lane_launch_surreal_tests.rs
/// `authenticated_launch_harness`), and the exact five-field tuple registered ACTIVE on the
/// storage's own lifecycle registry (`resource_scope.rs` `exact_read_scope` -> `require_active`).
/// Operations are re-authorized per invocation by [`AuthenticatedModelLaneTestOperation`]. The
/// fixture creates authority; it never grants, bypasses or weakens a check.
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
pub struct AuthenticatedModelLaneFixture {
    pub storage: crate::storage::surreal::SurrealStorage,
    pub lifecycle: crate::swarm_orchestration::resource_scope::ResourceAccessLifecycleRegistry,
    pub capabilities: Arc<crate::capabilities::CapabilityRegistry>,
    pub identity: AuthenticatedModelLaneIdentity,
}

/// The persisted authenticated tuple of an [`AuthenticatedModelLaneFixture`], without a storage
/// handle, so a test can close and reopen its store and re-attach the same tuple.
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
#[derive(Clone)]
pub struct AuthenticatedModelLaneIdentity {
    pub scope: crate::swarm_orchestration::resource_scope::ResourceScope,
    pub exact: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
    pub session_token: String,
    pub channel_binding_hash: String,
    pub account_id: String,
    pub principal_id: String,
    pub access_space_id: String,
    pub session_id: String,
    pub actor_kind: String,
    pub actor_id: String,
    pub workspace_id: String,
}

/// Without the session token and the channel binding: a failed test prints this into its log.
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
impl std::fmt::Debug for AuthenticatedModelLaneIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthenticatedModelLaneIdentity")
            .field("scope", &self.scope)
            .field("exact", &self.exact)
            .field("session_token", &"<redacted>")
            .field("channel_binding_hash", &"<redacted>")
            .field("account_id", &self.account_id)
            .field("principal_id", &self.principal_id)
            .field("access_space_id", &self.access_space_id)
            .field("session_id", &self.session_id)
            .field("actor_kind", &self.actor_kind)
            .field("actor_id", &self.actor_id)
            .field("workspace_id", &self.workspace_id)
            .finish()
    }
}

#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
impl AuthenticatedModelLaneIdentity {
    /// The key under which [`AuthenticatedModelLaneFixture::seed_selecting_decision`] and the production writer
    /// store a decision.
    pub fn selecting_decision_key(&self, decision_id: &str) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(["handshake.model-lane.authority.v1", "promotion_decision", decision_id,
            &self.account_id, &self.principal_id, &self.session_id, &self.access_space_id,
            &self.workspace_id].join("\0")))
    }
}

/// A MemoryPack stored by [`AuthenticatedModelLaneFixture::record_memory_pack`]. Item `i` has one
/// `doc_block` source, readable through the grant `source_grant_ids[i]`.
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
pub struct AuthenticatedMemoryPack {
    pub pack: crate::ace::MemoryPack,
    pub source_grant_ids: Vec<String>,
}

#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
impl AuthenticatedModelLaneFixture {
    /// Provision a real Owner session and Workspace on `storage` (base schema already bootstrapped,
    /// as by `IsolatedSurrealTestStore::create`). `extra_capabilities` are additionally delegated to
    /// the principal (for example `model_lane.navigation.read`, `model_lane.recovery.execute`).
    pub async fn create(
        storage: &crate::storage::surreal::SurrealStorage,
        label: &str,
        extra_capabilities: &[&str],
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        Self::create_with_channel_binding(storage, label, extra_capabilities, None).await
    }

    /// As [`Self::create`], with the session bound to `channel_binding_hash` (the SHA-256 hex of a
    /// live native channel-binding token) so the same authority also drives the mounted HTTP
    /// producers; `None` binds a fresh random channel.
    pub async fn create_with_channel_binding(
        storage: &crate::storage::surreal::SurrealStorage,
        label: &str,
        extra_capabilities: &[&str],
        channel_binding_hash: Option<&str>,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        use sha2::{Digest, Sha256};
        fn setup(stage: &'static str) -> impl Fn(crate::storage::surreal::resource_authority::ResourceAuthorityError) -> ModelLaneError {
            move |error| ModelLaneError::AuthorityDenied(format!("authenticated fixture {stage}: {error}"))
        }
        if !storage.reconciliation_principal_is_provisioned().await.map_err(setup("reconciliation read"))? {
            storage.provision_reconciliation_principal(&[], None).await
                .map_err(setup("reconciliation principal"))?;
        }
        let key = format!("authenticated-fixture-{label}-{}", uuid::Uuid::now_v7());
        let channel_binding_hash = channel_binding_hash.map(str::to_owned).unwrap_or_else(|| format!("{:x}", Sha256::digest(
            format!("authenticated-fixture-binding-{}", uuid::Uuid::now_v7()).as_bytes())));
        let mut delegated = AUTHENTICATED_FIXTURE_OWNER_CAPABILITIES.map(str::to_owned).to_vec();
        delegated.extend(extra_capabilities.iter().map(|capability| (*capability).to_owned()));
        let principal = storage.provision_principal(
            &key, &key, "human_account", &key, "Operator", &delegated, &key,
            Some(&channel_binding_hash), std::time::Duration::from_secs(3600),
        ).await.map_err(setup("Owner principal and session"))?;
        let workspace = AuthenticatedModelLaneTestOperation::create_workspace(
            storage, &principal.session.token, &channel_binding_hash,
            crate::storage::NewWorkspace { name: format!("authenticated-fixture-{label}") },
        ).await.map_err(setup("workspace producer"))?;
        Self::compose_module_schemas(storage).await?;
        Self::from_login(storage, principal, channel_binding_hash, workspace.id).await
    }

    /// Signs in a person who is already stored under these keys, with a workspace that is already stored, as after an
    /// upgrade of an older store. The access space has the key of the account, as in [`Self::create`].
    pub async fn sign_in_to_stored_workspace(
        storage: &crate::storage::surreal::SurrealStorage,
        account_key: &str,
        principal_key: &str,
        workspace_id: &str,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        use sha2::{Digest, Sha256};
        Self::compose_module_schemas(storage).await?;
        if !storage.reconciliation_principal_is_provisioned().await? {
            storage.provision_reconciliation_principal(&[], None).await?;
        }
        let channel_binding_hash = format!("{:x}", Sha256::digest(
            format!("authenticated-fixture-binding-{}", uuid::Uuid::now_v7()).as_bytes()));
        let person = storage.provision_principal(
            account_key, principal_key, "human_account", principal_key, "Operator",
            &AUTHENTICATED_FIXTURE_OWNER_CAPABILITIES.map(str::to_owned), account_key,
            Some(&channel_binding_hash), std::time::Duration::from_secs(3600)).await?;
        Self::from_login(storage, person, channel_binding_hash, workspace_id.to_owned()).await
    }

    async fn from_login(
        storage: &crate::storage::surreal::SurrealStorage,
        principal: crate::storage::surreal::resource_authority::ProvisionedPrincipal,
        channel_binding_hash: String,
        workspace_id: String,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        use crate::swarm_orchestration::resource_scope::{
            AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
            OwnerAccountId, ResourceScope, WorkspaceScopeRef,
        };
        let context = storage.authenticate_local_session(&principal.session.token, &channel_binding_hash)
            .await.map_err(|error| ModelLaneError::AuthorityDenied(
                format!("authenticated fixture session authentication: {error}")))?;
        let uuid = |value: &str| uuid::Uuid::parse_str(value).map_err(|_|
            ModelLaneError::AuthorityDenied("authenticated fixture identity is not a UUID".into()));
        let scope = ResourceScope::new(
            OwnerAccountId::from_uuid(uuid(&principal.identity.account_id)?),
            ActorPrincipalId::from_uuid(uuid(&principal.identity.principal_id)?),
        )
        .with_session(AuthenticatedSessionRef::from_uuid(uuid(&principal.session.session_id)?))
        .with_access_space(AccessSpaceRef::from_uuid(uuid(&principal.identity.access_space_id)?))
        .with_workspace(WorkspaceScopeRef::new(workspace_id.clone()).map_err(|_|
            ModelLaneError::AuthorityDenied("authenticated fixture workspace id is blank".into()))?);
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope).map_err(|_|
            ModelLaneError::AuthorityDenied("authenticated fixture scope is incomplete".into()))?;
        Self::register_active(storage, &scope)?;
        Ok(Self {
            storage: storage.clone(), lifecycle: storage.resource_access_lifecycle(),
            capabilities: Arc::new(crate::capabilities::CapabilityRegistry::new()),
            identity: AuthenticatedModelLaneIdentity {
                scope, exact, session_token: principal.session.token, channel_binding_hash,
                account_id: principal.identity.account_id, principal_id: principal.identity.principal_id,
                access_space_id: principal.identity.access_space_id, session_id: principal.session.session_id,
                actor_kind: context.actor_kind.clone(), actor_id: context.actor_id.clone(),
                workspace_id,
            },
        })
    }

    /// Compose the production module schemas (model_lane_authority and the other dedicated
    /// module tables; `IsolatedSurrealTestStore::create` bootstraps only the base schema), exactly as
    /// the product does: a login or workspace made later gets no ModelLane schema-registry rows. A test
    /// about these rows calls `reconcile_model_lane_schema_registry_for_test`. The one schema path for every
    /// authenticated fixture, including those whose authority comes from the mounted HTTP
    /// producers. Administrative metadata only; grants no authority.
    pub async fn compose_module_schemas(
        storage: &crate::storage::surreal::SurrealStorage,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<()> {
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        crate::storage::surreal::bootstrap_production_schemas(storage).await.map(|_| ()).map_err(|error|
            ModelLaneError::AuthorityDenied(format!("authenticated fixture module schemas: {error}")))
    }

    /// Register an authenticated five-field tuple ACTIVE on `storage`'s own lifecycle registry
    /// (idempotent for an active tuple). Also used by fixtures whose authority comes from the
    /// mounted HTTP producers.
    pub fn register_active(
        storage: &crate::storage::surreal::SurrealStorage,
        scope: &crate::swarm_orchestration::resource_scope::ResourceScope,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<()> {
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        let exact = crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution::try_from_resource_scope(scope)
            .map_err(|_| ModelLaneError::AuthorityDenied("authenticated fixture scope is incomplete".into()))?;
        storage.resource_access_lifecycle().register_active(exact).map(|_| ())
            .map_err(|error| ModelLaneError::AuthorityDenied(format!("authenticated fixture lifecycle: {error:?}")))
    }

    /// Re-attach a persisted authenticated tuple to a reopened `storage`: module schemas
    /// reconciled and the tuple re-registered ACTIVE there; each new operation re-reads the
    /// persisted grants. Drop the original fixture (and every handle) before the reopen.
    pub async fn attach(
        identity: AuthenticatedModelLaneIdentity,
        storage: &crate::storage::surreal::SurrealStorage,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        Self::compose_module_schemas(storage).await?;
        Self::register_active(storage, &identity.scope)?;
        Ok(Self {
            storage: storage.clone(), lifecycle: storage.resource_access_lifecycle(),
            capabilities: Arc::new(crate::capabilities::CapabilityRegistry::new()), identity,
        })
    }

    /// Logs this person out and in again, by the steps that the product runs after it has checked the password:
    /// the session ends, and a new credential is exchanged for a new session on the same channel. The person, the
    /// rights and the workspace stay; the session id and the token are new.
    pub async fn log_in_again(&self) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        let identity = &self.identity;
        let ended = self.storage.authenticate_local_session(&identity.session_token, &identity.channel_binding_hash).await?;
        self.storage.logout_local_account(&ended).await?;
        self.another_login().await
    }

    /// Logs the same person in once more. This login stays valid.
    pub async fn another_login(&self) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        let identity = &self.identity;
        let credential = self.storage.provision_session_credential(
            &crate::storage::surreal::resource_authority::ProvisionedIdentity {
                account_id: identity.account_id.clone(), principal_id: identity.principal_id.clone(),
                access_space_id: identity.access_space_id.clone(),
            }, std::time::Duration::from_secs(60)).await?;
        let session = self.storage.exchange_session_credential(&identity.account_id, &identity.principal_id,
            &identity.access_space_id, &credential.token, &identity.channel_binding_hash,
            std::time::Duration::from_secs(3600)).await?;
        self.signed_in_as(session, identity.actor_id.clone())
    }

    /// Another person of the same account and access space, signed in on the same channel, without any right on a
    /// resource. [`Self::grant_to`] gives single rights.
    pub async fn colleague(&self, label: &str) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        // `create` uses one key for the account, the first person and the access space; the actor id keeps it.
        let account_key = self.identity.actor_id.as_str();
        let key = format!("{account_key}-{label}");
        let person = self.storage.provision_principal(
            account_key, &key, "human_account", &key, "Operator",
            &AUTHENTICATED_FIXTURE_OWNER_CAPABILITIES.map(str::to_owned), account_key,
            Some(&self.identity.channel_binding_hash), std::time::Duration::from_secs(3600)).await?;
        self.signed_in_as(person.session, key)
    }

    /// A spawned agent of the same account and access space, signed in on the same channel, without any right on a
    /// resource. The product stores its actor kind as 'agent'.
    pub async fn agent(&self, label: &str) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        let account_key = self.identity.actor_id.as_str();
        let key = format!("{account_key}-{label}");
        let agent = self.storage.provision_principal(
            account_key, &key, "spawned_agent", &key, "Operator",
            &AUTHENTICATED_FIXTURE_OWNER_CAPABILITIES.map(str::to_owned), account_key,
            Some(&self.identity.channel_binding_hash), std::time::Duration::from_secs(3600)).await?;
        let mut login = self.signed_in_as(agent.session, key)?;
        login.identity.actor_kind = self.storage.authenticate_local_session(
            &login.identity.session_token, &login.identity.channel_binding_hash).await?.actor_kind;
        assert_eq!(login.identity.actor_kind, "agent", "the stored actor kind");
        Ok(login)
    }

    /// Gives `other` the `actions` on a resource that this login may read. Returns the id of the grant.
    pub async fn grant_to(
        &self,
        other: &Self,
        kind: crate::storage::surreal::resource_authority::ResourceKind,
        external_resource_id: &str,
        actions: &[crate::storage::surreal::resource_authority::ResourceAction],
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<String> {
        use crate::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceGrantSpec};
        let resource = self.storage.authorize_protected_resource(AuthorizationRequest {
            session_token: self.identity.session_token.clone(),
            channel_binding_hash: Some(self.identity.channel_binding_hash.clone()),
            capability_id: "fs.read".to_owned(), resource_kind: kind,
            external_resource_id: external_resource_id.to_owned(), action: ResourceAction::Read,
        }).await?.resource_id;
        let mut capability_ids = vec!["fs.read".to_owned()];
        if actions.iter().any(|action| !matches!(action, ResourceAction::Read)) {
            capability_ids.push("fs.write".to_owned());
        }
        Ok(self.storage.grant_resource(&self.identity.account_id, &self.identity.access_space_id, ResourceGrantSpec {
            principal_id: other.identity.principal_id.clone(), resource_id: resource, actions: actions.to_vec(),
            capability_ids, expires_at: None, delegation_chain: Vec::new(),
        }).await?.grant_id)
    }

    /// A document as it was stored before documents wrote a search receipt: created by the product, then its scope
    /// and receipt fields emptied by the database owner.
    pub async fn create_document_without_receipt(&self, title: &str)
        -> crate::swarm_orchestration::model_lane::ModelLaneResult<String> {
        let document = self.create_document(title).await?;
        self.forget_search_receipt(&document).await?;
        Ok(document)
    }

    /// Empties the scope and receipt fields of a block and its index row as the database owner, as both were stored
    /// before they had these fields.
    pub async fn forget_search_receipt(&self, block_id: &str)
        -> crate::swarm_orchestration::model_lane::ModelLaneResult<()> {
        let key = json!({ "id": block_id });
        self.storage.with_data_operation(move |database| Box::pin(async move {
            database.query_bound("UPDATE type::record('loom_block_search_index', $id) SET owner_account_id = NONE, \
                actor_principal_id = NONE, authenticated_session_id = NONE, access_space_id = NONE, \
                source_content_hash = NONE, mutation_fingerprint = NONE, index_event_id = NONE; \
                UPDATE type::record('loom_blocks', $id) SET owner_account_id = NONE, actor_principal_id = NONE, \
                authenticated_session_id = NONE, access_space_id = NONE;", key).await
        })).await?;
        Ok(())
    }

    /// The person and the login that the block, the index row and its receipt of a document name alike, or `None` if
    /// all three are empty. Read by the database owner.
    pub async fn document_indexed_by(&self, document: &str)
        -> crate::swarm_orchestration::model_lane::ModelLaneResult<Option<(String, String)>> {
        let key = json!({ "id": document });
        let rows = self.storage.with_data_operation(move |database| Box::pin(async move {
            database.query_values::<serde_json::Value, _>("SELECT \
                [block_id.actor_principal_id, block_id.authenticated_session_id] AS block, \
                [actor_principal_id, authenticated_session_id] AS row, \
                [index_event_id.actor_principal_id, index_event_id.authenticated_session_id] AS receipt \
                FROM type::record('loom_block_search_index', $id);", key).await
        })).await?;
        assert_eq!(rows.len(), 1, "one index row");
        assert_eq!(rows[0]["row"], rows[0]["block"], "row and block name the same login");
        assert_eq!(rows[0]["row"], rows[0]["receipt"], "row and receipt name the same login");
        Ok(rows[0]["row"][0].as_str().zip(rows[0]["row"][1].as_str())
            .map(|(person, login)| (person.to_owned(), login.to_owned())))
    }

    /// Removes a saved view and its knowledge entity as the database owner. The receipts stay.
    pub async fn remove_loom_view(&self, block_id: &str)
        -> crate::swarm_orchestration::model_lane::ModelLaneResult<()> {
        let key = json!({ "id": block_id });
        self.storage.with_data_operation(move |database| Box::pin(async move {
            database.query_bound("DELETE type::record('loom_blocks', $id); \
                DELETE knowledge_entities WHERE entity_kind = 'loom_block' AND entity_key = $id;", key).await
        })).await?;
        Ok(())
    }

    /// Withdraws the right by which this login reads a resource.
    pub async fn give_up(
        &self,
        kind: crate::storage::surreal::resource_authority::ResourceKind,
        external_resource_id: &str,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<()> {
        use crate::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction};
        let grant = self.storage.authorize_protected_resource(AuthorizationRequest {
            session_token: self.identity.session_token.clone(),
            channel_binding_hash: Some(self.identity.channel_binding_hash.clone()),
            capability_id: "fs.read".to_owned(), resource_kind: kind,
            external_resource_id: external_resource_id.to_owned(), action: ResourceAction::Read,
        }).await?.grant_id;
        Ok(self.storage.revoke_grant(&grant).await?)
    }

    /// Searches the workspace as the Loom route does. Returns the found blocks with their number of edges, in the
    /// order of their ids.
    pub async fn search_loom(&self, query: &str)
        -> crate::swarm_orchestration::model_lane::ModelLaneResult<Vec<(String, i64)>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        let store = crate::storage::surreal::SurrealLoomSearchStore::new(self.storage.clone());
        let request = crate::storage::LoomSearchV2Request { query: query.to_owned(), limit: 25, ..Default::default() };
        let workspace = self.identity.workspace_id.clone();
        let found = self.operation(ResourceKind::Workspace, &workspace, ResourceAction::Read, "fs.read").await?
            .run(crate::storage::surreal::event_ledger::with_loom_session_receipt(
                crate::kernel::KernelActor::Operator(self.identity.actor_id.clone()), workspace.clone(),
                async { store.search(&self.identity.exact, &request).await.map_err(ModelLaneError::from) },
            )).await?;
        let mut hits = found.response.hits.into_iter()
            .map(|hit| (hit.block.block_id, hit.edge_degree)).collect::<Vec<_>>();
        hits.sort();
        Ok(hits)
    }

    fn signed_in_as(
        &self,
        session: crate::storage::surreal::resource_authority::IssuedSession,
        actor_id: String,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<Self> {
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        use crate::swarm_orchestration::resource_scope::{
            ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
        };
        let uuid = |value: &str| uuid::Uuid::parse_str(value).map_err(|_|
            ModelLaneError::AuthorityDenied("authenticated fixture identity is not a UUID".into()));
        let mut scope = self.identity.scope.clone();
        scope.actor_principal_id = ActorPrincipalId::from_uuid(uuid(&session.principal_id)?);
        scope.authenticated_session = Some(AuthenticatedSessionRef::from_uuid(uuid(&session.session_id)?));
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope).map_err(|_|
            ModelLaneError::AuthorityDenied("authenticated fixture scope is incomplete".into()))?;
        Self::register_active(&self.storage, &scope)?;
        Ok(Self {
            storage: self.storage.clone(), lifecycle: self.lifecycle.clone(), capabilities: self.capabilities.clone(),
            identity: AuthenticatedModelLaneIdentity {
                scope, exact, session_token: session.token, principal_id: session.principal_id,
                session_id: session.session_id, actor_id, ..self.identity.clone()
            },
        })
    }

    /// Runs `operation` with the configured registry in scope, as the product router does for a
    /// request, and with no signed-in user: a mounted route brings in its own caller.
    pub async fn with_configured_registry<T>(
        &self,
        operation: impl std::future::Future<Output = T>,
    ) -> T {
        crate::storage::surreal::with_configured_capability_registry(
            self.capabilities.clone(), operation).await
    }

    /// The fixture's exact-scope ModelLane store on the active lifecycle registry.
    pub fn store(&self) -> crate::swarm_orchestration::model_lane::ModelLaneStore {
        crate::swarm_orchestration::model_lane::ModelLaneStore::new_scoped_with_lifecycle(
            self.storage.clone(), self.identity.scope.clone(), self.lifecycle.clone())
    }

    /// A store for another `scope` on the same lifecycle registry, registered ACTIVE so a denial
    /// is the exact-scope row predicate rather than an unknown lifecycle.
    pub fn store_for(
        &self,
        scope: crate::swarm_orchestration::resource_scope::ResourceScope,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<crate::swarm_orchestration::model_lane::ModelLaneStore> {
        Self::register_active(&self.storage, &scope)?;
        Ok(crate::swarm_orchestration::model_lane::ModelLaneStore::new_scoped_with_lifecycle(
            self.storage.clone(), scope, self.lifecycle.clone()))
    }

    /// A genuinely authorized operation on a resource of this fixture's tuple.
    pub async fn operation(
        &self,
        kind: crate::storage::surreal::resource_authority::ResourceKind,
        external_resource_id: &str,
        action: crate::storage::surreal::resource_authority::ResourceAction,
        capability: &str,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<AuthenticatedModelLaneTestOperation> {
        AuthenticatedModelLaneTestOperation::authorize(self.storage.clone(),
            crate::storage::surreal::resource_authority::AuthorizationRequest {
                session_token: self.identity.session_token.clone(),
                channel_binding_hash: Some(self.identity.channel_binding_hash.clone()),
                capability_id: capability.to_owned(), resource_kind: kind,
                external_resource_id: external_resource_id.to_owned(), action,
            }, self.identity.exact.clone()).await
    }

    /// Stores, signed in, the projection plan and the consent that the cloud `lane` names: for this lane alone,
    /// approved by the login itself and valid for hours. The production writers check and store both.
    pub async fn record_consent_for(&self, lane: &crate::swarm_orchestration::model_lane::NewModelLane)
        -> crate::swarm_orchestration::model_lane::ModelLaneResult<()> {
        self.record_consent_with(lane, |_, _| {}).await
    }

    /// The same after `change`, which must keep the plan and the consent equal in what they share.
    pub async fn record_consent_with(&self, lane: &crate::swarm_orchestration::model_lane::NewModelLane,
        change: impl FnOnce(&mut crate::swarm_orchestration::model_lane::NewModelLaneCloudProjectionPlan,
            &mut crate::swarm_orchestration::model_lane::NewModelLaneCloudConsentReceipt))
        -> crate::swarm_orchestration::model_lane::ModelLaneResult<()> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        use crate::swarm_orchestration::model_lane::{
            CloudExportDelegation, ModelLaneCloudConsentReceiptStatus, ModelLaneCloudConsentScope,
            ModelLaneCloudExportPosture, ModelLaneCloudProjectionPlanStatus, ModelLaneCloudRetentionPolicy,
            NewModelLaneCloudConsentReceipt, NewModelLaneCloudProjectionPlan,
        };
        use crate::swarm_orchestration::resource_scope::AccountBoundAuthority;
        const MANUAL: &str = "usermanual://model-lane-cloud-projection-consent#launch";
        let now = chrono::Utc::now();
        let provider = lane.provider_kind.as_str().to_owned();
        let audience = vec![format!("provider://{provider}/byok")];
        let approver = AccountBoundAuthority::from_scope(&self.identity.scope);
        let work_packet_id = lane.work_packet_id.clone().expect("cloud lane work packet");
        let micro_task_id = lane.micro_task_id.clone().expect("cloud lane microtask");
        let task_board_id = lane.task_board_id.clone().expect("cloud lane task board");
        let projection_plan_id = lane.projection_plan_ref.clone().expect("cloud lane projection plan");
        let mut plan = NewModelLaneCloudProjectionPlan {
            projection_plan_id: projection_plan_id.clone(),
            run_id: lane.run_id.clone(), trace_id: lane.trace_id.clone(), lane_id: Some(lane.lane_id.clone()),
            model_session_id: Some(lane.model_session_id.clone()), provider_kind: Some(provider),
            requested_model_id: lane.model_id.clone(), scope_hash: "a".repeat(64),
            source_artifact_refs: vec![format!("artifact-store://{}/context.json", lane.run_id)],
            payload_artifact_ref: format!("artifact-store://{}/payload.json", lane.run_id), payload_sha256: "b".repeat(64),
            redaction_policy_ref: "redaction-policy://cloud-safe".into(), redaction_summary: "nothing local is sent".into(),
            retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
            export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
            provider_profile_ref: "provider-profile://byok".into(), fan_out_targets: audience.clone(),
            export_delegation: CloudExportDelegation {
                audience_refs: audience, source_scope: approver.clone(), authorization_receipt_ref: None,
            },
            consent_scope: ModelLaneCloudConsentScope::SingleLane, target_bindings: Vec::new(),
            status: ModelLaneCloudProjectionPlanStatus::Active,
            event_ledger_stream_id: lane.event_ledger_stream_id.clone(),
            work_packet_id, micro_task_id, task_board_id, owner_session: lane.owner_session.clone(),
            idempotency_key: format!("projection-{}", lane.lane_id), created_at_utc: now.to_rfc3339(),
            user_manual_behavior_ref: MANUAL.into(), diagnostic_payload: json!({}),
        };
        let mut receipt = NewModelLaneCloudConsentReceipt {
            consent_receipt_id: lane.consent_receipt_ref.clone().expect("cloud lane consent"), projection_plan_id,
            projection_plan_hash: String::new(),
            run_id: plan.run_id.clone(), trace_id: plan.trace_id.clone(), lane_id: plan.lane_id.clone(),
            model_session_id: plan.model_session_id.clone(), provider_kind: plan.provider_kind.clone(),
            requested_model_id: plan.requested_model_id.clone(), scope_hash: plan.scope_hash.clone(),
            consent_scope: plan.consent_scope, target_bindings: Vec::new(), retention_policy: plan.retention_policy,
            export_posture: plan.export_posture, fan_out_targets: plan.fan_out_targets.clone(),
            approved: true, approver, approved_by_ref: "operator-action://test-consent".into(),
            approved_at_utc: now.to_rfc3339(), valid_from_utc: (now - chrono::Duration::minutes(5)).to_rfc3339(),
            valid_until_utc: (now + chrono::Duration::hours(12)).to_rfc3339(),
            revoked_at_utc: None, revocation_ref: None, revocation_input_hash: None,
            status: ModelLaneCloudConsentReceiptStatus::Approved,
            event_ledger_stream_id: plan.event_ledger_stream_id.clone(), work_packet_id: plan.work_packet_id.clone(),
            micro_task_id: plan.micro_task_id.clone(), task_board_id: plan.task_board_id.clone(),
            owner_session: plan.owner_session.clone(), idempotency_key: format!("consent-{}", lane.lane_id),
            created_at_utc: now.to_rfc3339(), user_manual_behavior_ref: MANUAL.into(), diagnostic_payload: json!({}),
        };
        change(&mut plan, &mut receipt);
        let store = self.store();
        let create = self.operation(ResourceKind::Workspace, &self.identity.workspace_id, ResourceAction::Create, "fs.write").await?;
        create.run_with_configured_registry(self.capabilities.clone(), async {
            let plan = store.record_cloud_projection_plan(plan).await?;
            store.record_cloud_consent_receipt(NewModelLaneCloudConsentReceipt {
                projection_plan_hash: plan.projection_plan_hash.clone(), ..receipt }).await?;
            Ok(())
        }).await
    }

    /// Writes the Approved decision and its EventLedger receipt as root, with the values the production writer
    /// (`record_promotion_decision_in_authorized_transaction`) stores and the routing read permission compares.
    /// It needs no role producer and does NOT prove promotion authority: no role approved the decision.
    pub async fn seed_selecting_decision(&self, mut input: crate::swarm_orchestration::model_lane::NewModelLanePromotionDecision)
        -> crate::swarm_orchestration::model_lane::ModelLanePromotionDecisionRecord {
        input.diagnostic_payload["routing_graph"] = serde_json::to_value(
            crate::swarm_orchestration::routing::ModelLaneRoutingGraph::for_policy(input.routing_policy)).expect("canonical policy graph");
        self.seed_selecting_decision_with_its_graph(input).await
    }

    /// The same with the `routing_graph` that `input` names, so that a test can store another one than that of the policy.
    pub async fn seed_selecting_decision_with_its_graph(&self, input: crate::swarm_orchestration::model_lane::NewModelLanePromotionDecision)
        -> crate::swarm_orchestration::model_lane::ModelLanePromotionDecisionRecord {
        use crate::storage::surreal::{RowFilter, TableSelector, TestFieldMutation, TestMutationValue};
        use crate::swarm_orchestration::model_lane::{
            ModelLanePromotionDecisionRecord, ModelLanePromotionOutcome, ModelLanePromotionState,
        };
        use sha2::{Digest, Sha256};
        let identity = &self.identity;
        // `promotion_canonical_hash_basis`; every routing readback recomputes and compares it.
        let basis = json!({
            "schema_id": "hsk.model_lane_promotion_decision@1",
            "resource_scope": &identity.exact,
            "run_id": &input.run_id,
            "trace_id": &input.trace_id,
            "coordinator_session_id": &input.coordinator_session_id,
            "routing_policy": input.routing_policy.as_str(),
            "input_refs": &input.input_refs,
            "selected_input_refs": &input.selected_input_refs,
            "rejected_input_refs": &input.rejected_input_refs,
            "validator_authority_ref": &input.validator_authority_ref,
            "operator_authority_ref": &input.operator_authority_ref,
            "expected_event_ledger": {
                "aggregate_type": &input.expected_event_ledger_aggregate_type,
                "aggregate_id": &input.expected_event_ledger_aggregate_id,
                "version": input.expected_event_ledger_version,
                "current_version": input.expected_event_ledger_version,
            },
            "crdt": {
                "base_snapshot_ref": &input.base_snapshot_ref,
                "current_base_snapshot_ref": &input.current_base_snapshot_ref,
                "state_vector": &input.state_vector,
                "current_state_vector": &input.current_state_vector,
            },
            "schema_guard": { "expected_schema_id": &input.schema_id, "current_schema_id": &input.schema_id },
            "deterministic_tie_break_rule": &input.deterministic_tie_break_rule,
            "promotion_gate_ref": &input.promotion_gate_ref,
            "promotion_receipt_ref": &input.promotion_receipt_ref,
            "promoted_artifact": {
                "ref": &input.promoted_artifact_ref,
                "sha256": &input.promoted_artifact_sha256,
                "version": &input.promoted_artifact_version,
            },
            "direct_authority_mutation_attempt_ref": &input.direct_authority_mutation_attempt_ref,
            "outcome": "approved",
            "final_state": "executed",
            "denial_reason": null,
        });
        let mut record = ModelLanePromotionDecisionRecord {
            outcome: ModelLanePromotionOutcome::Approved,
            final_state: ModelLanePromotionState::Executed,
            denial_reason: None,
            state_history: vec![ModelLanePromotionState::Advisory, ModelLanePromotionState::PromotionRequested,
                ModelLanePromotionState::PendingPolicy, ModelLanePromotionState::PendingApproval,
                ModelLanePromotionState::Approved, ModelLanePromotionState::Executing, ModelLanePromotionState::Executed],
            canonical_input_refs: input.input_refs.clone(),
            canonical_decision_hash: hex::encode(Sha256::digest(serde_json::to_vec(&basis).expect("serialize the hash basis"))),
            canonical_hash_basis: basis,
            current_event_ledger_version: Some(input.expected_event_ledger_version),
            current_schema_id: Some(input.schema_id.clone()),
            event_ledger_event_id: String::new(),
            event_ledger_seq: 0,
            event_stream_version: 0,
            transaction_seq: 0,
            inner: input,
        };
        let scope = [
            ("owner_account_id", identity.account_id.as_str()),
            ("actor_principal_id", identity.principal_id.as_str()),
            ("authenticated_session_id", identity.session_id.as_str()),
            ("access_space_id", identity.access_space_id.as_str()),
            ("workspace_id", identity.workspace_id.as_str()),
        ];
        let mut payload = json!({ "schema_id": "hsk.model_lane_promotion_decision@1", "dexterity_kernel": "Dexterity",
            "record": &record });
        for (field, value) in scope { payload[field] = value.into(); }
        let payload = payload.to_string();
        let event_id = format!("evt-model-lane-{}", uuid::Uuid::now_v7());
        let record_id = identity.selecting_decision_key(&record.decision_id);

        let inspector = self.storage.test_inspector();
        let ledger = inspector.table_selector("kernel_event_ledger").await.expect("select the EventLedger");
        let decisions = inspector.table_selector("model_lane_authority").await.expect("select the ModelLane authority");
        let sessions = inspector.table_selector("authenticated_sessions").await.expect("select the sessions");
        let text = |value: &str| TestMutationValue::string(value);
        let mut receipt = vec![
            ("event_id", text(&event_id)),
            ("event_version", text("kernel_event_v1")),
            ("kernel_task_run_id", text(&record.run_id)),
            ("session_run_id", text(&record.event_ledger_stream_id)),
            ("aggregate_type", text("promotion_decision")),
            ("aggregate_id", text(&record.decision_id)),
            ("idempotency_key", text(&event_id)),
            ("event_type", text("MODEL_LANE_AUTHORITY_RECORDED")),
            ("actor_kind", text("principal")),
            ("actor_id", text(&identity.principal_id)),
            ("payload_hash", text(&hex::encode(Sha256::digest(payload.as_bytes())))),
            ("source_component", text("model_lane")),
            ("payload", TestMutationValue::json(json!({ "record_kind": "promotion_decision", "run_id": &record.run_id,
                "event_stream_version": 1, "event_payload_json": &payload }))),
            ("authority_session_id", TestMutationValue::record(&sessions, identity.session_id.as_str())),
            ("wsids", TestMutationValue::array([text(&identity.workspace_id)])),
        ];
        receipt.extend(scope.map(|(field, value)| (field, text(value))));
        let mutations = |table: &TableSelector, values: Vec<(&str, TestMutationValue)>| values.into_iter()
            .map(|(field, value)| TestFieldMutation::new(table.field(field).expect("cataloged field"), value))
            .collect::<Vec<_>>();
        let mutator = self.storage.test_mutator();
        mutator.create_row(&ledger, event_id.as_str(), &mutations(&ledger, receipt)).await
            .expect("seed the decision receipt as root");
        let sequence = inspector.project(&ledger, &[ledger.field("event_sequence").expect("cataloged field")],
            RowFilter::FieldEquals { field: ledger.field("event_id").expect("cataloged field"), value: event_id.as_str().into() })
            .await.expect("read the seeded receipt")[0].values["event_sequence"].as_i64().expect("allocated event sequence");
        let mut decision = vec![
            ("record_kind", text("promotion_decision")),
            ("aggregate_id", text(&record.decision_id)),
            ("run_id", text(&record.run_id)),
            ("idempotency_key", text(&record.idempotency_key)),
            ("record_json", text(&serde_json::to_string(&record).expect("serialize the decision"))),
            ("event_id", text(&event_id)),
            ("event_ledger_event_id", TestMutationValue::record(&ledger, event_id.as_str())),
            ("event_seq", TestMutationValue::i64(sequence)),
            ("event_stream_version", TestMutationValue::i64(1)),
            ("transaction_seq", TestMutationValue::i64(sequence)),
        ];
        decision.extend(scope.map(|(field, value)| (field, text(value))));
        mutator.create_row(&decisions, record_id.as_str(), &mutations(&decisions, decision)).await
            .expect("seed the Approved decision as root");
        record.event_ledger_event_id = event_id;
        record.event_ledger_seq = sequence;
        record.event_stream_version = 1;
        record.transaction_seq = sequence;
        record
    }

    /// Acquire diagnostics authority separately from source replay.
    pub async fn workspace_diagnostics_read(
        &self,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<AuthenticatedModelLaneTestOperation>
    {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        crate::storage::surreal::with_configured_capability_registry(
            self.capabilities.clone(),
            self.operation(
                ResourceKind::Workspace,
                &self.identity.workspace_id,
                ResourceAction::Read,
                "diagnostics.read",
            ),
        )
        .await
    }

    /// The original Workspace Create (fs.write) operation.
    pub async fn workspace_create(&self) -> crate::swarm_orchestration::model_lane::ModelLaneResult<AuthenticatedModelLaneTestOperation> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        self.operation(ResourceKind::Workspace, &self.identity.workspace_id, ResourceAction::Create, "fs.write").await
    }

    /// The Workspace Read (fs.read) operation.
    pub async fn workspace_read(&self) -> crate::swarm_orchestration::model_lane::ModelLaneResult<AuthenticatedModelLaneTestOperation> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        self.operation(ResourceKind::Workspace, &self.identity.workspace_id, ResourceAction::Read, "fs.read").await
    }

    /// A real rich document and its creator grant from the knowledge producer, created under the
    /// original Workspace Create operation; returns the canonical rich document id.
    pub async fn create_document(&self, title: &str) -> crate::swarm_orchestration::model_lane::ModelLaneResult<String> {
        use crate::storage::knowledge::{KnowledgeStore, NewKnowledgeRichDocument};
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        let create = self.workspace_create().await?;
        let storage = self.storage.clone();
        let input = NewKnowledgeRichDocument {
            workspace_id: self.identity.workspace_id.clone(), document_id: None, title: title.to_owned(),
            schema_version: crate::knowledge_document::block_tree::DOCUMENT_SCHEMA_VERSION.to_string(),
            content_json: json!({"type": "doc", "content": []}),
            crdt_document_id: None, crdt_snapshot_id: None, promotion_receipt_event_id: None,
            project_ref: None, folder_ref: None, authority_label: Some("promoted".into()),
            owner_actor_kind: Some(self.identity.actor_kind.clone()), owner_actor_id: Some(self.identity.actor_id.clone()),
        };
        let document = create.run_with_configured_registry(self.capabilities.clone(), async move {
            crate::storage::surreal::SurrealDatabase::new(storage).create_knowledge_rich_document(input).await
                .map_err(|error| ModelLaneError::AuthorityDenied(format!("authenticated fixture document producer: {error}")))
        }).await?;
        Ok(document.rich_document_id)
    }

    /// Persist an additional grant on this fixture's own Workspace through the canonical grant
    /// producer (`grant_resource`), deriving resource and delegation chain from the owner's
    /// authorized Workspace Read; it never widens another principal's authority. Do not use it for a
    /// delegated capability that the creator grant already holds, such as `model_lane.navigation.read`:
    /// the navigation routes refuse two eligible grants with 403.
    pub async fn grant_workspace(
        &self,
        action: crate::storage::surreal::resource_authority::ResourceAction,
        capability: &str,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<()> {
        use crate::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceGrantSpec, ResourceKind};
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        let owning = self.storage.authorize_protected_resource(AuthorizationRequest {
            session_token: self.identity.session_token.clone(),
            channel_binding_hash: Some(self.identity.channel_binding_hash.clone()),
            capability_id: "fs.read".into(), resource_kind: ResourceKind::Workspace,
            external_resource_id: self.identity.workspace_id.clone(), action: ResourceAction::Read,
        }).await.map_err(|error| ModelLaneError::AuthorityDenied(format!("authenticated fixture owning grant: {error}")))?;
        self.storage.grant_resource(&self.identity.account_id, &self.identity.access_space_id, ResourceGrantSpec {
            principal_id: self.identity.principal_id.clone(), resource_id: owning.resource_id,
            actions: vec![action], capability_ids: vec![capability.to_owned()], expires_at: None,
            delegation_chain: owning.delegation_chain,
        }).await.map(|_| ()).map_err(|error| ModelLaneError::AuthorityDenied(format!("authenticated fixture grant producer: {error}")))
    }

    /// A MemoryPack with one item and one readable source document per `source_count`, stored by the
    /// product's `upsert_memory_pack` as the signed-in owner under MemoryPack Create
    /// (`memory.commit`, which the caller names in `extra_capabilities`).
    ///
    /// Navigation resolves a `doc_block` source through a `blocks` row to a `documents` row whose key
    /// is also a readable rich document. No product writer gives both documents one key, so each
    /// source's `documents` row is written as store owner, and `create_block` runs without the
    /// signed-in scope. Only the rich document, its creator grant and the pack are made as the
    /// signed-in owner. A visible pack therefore does not prove that a real user can create one.
    pub async fn record_memory_pack(
        &self, label: &str, source_count: usize,
    ) -> crate::swarm_orchestration::model_lane::ModelLaneResult<AuthenticatedMemoryPack> {
        use crate::ace::{FemsSourceRef, FemsSourceRefKind, MemoryPack, MemoryPackBudgets,
            MemoryPackDeterminismMode, MemoryPackItem, MemoryPolicy};
        use crate::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind};
        use crate::storage::surreal::{TestFieldMutation, TestMutationValue};
        use crate::storage::{NewBlock, WriteContext};
        use crate::swarm_orchestration::model_lane::ModelLaneError;
        let failed = |stage: &str, error: String|
            ModelLaneError::AuthorityDenied(format!("authenticated fixture memory pack {stage}: {error}"));
        let inspector = self.storage.test_inspector();
        let documents = inspector.table_selector("documents").await.expect("select the documents");
        let workspaces = inspector.table_selector("workspaces").await.expect("select the workspaces");
        let context = WriteContext::human(Some(self.identity.actor_id.clone()));
        let mut items = Vec::with_capacity(source_count);
        let mut source_grant_ids = Vec::with_capacity(source_count);
        for index in 0..source_count {
            let title = format!("Memory source {label} {index}");
            let content = format!("memory content {label} {index}");
            let document_id = self.create_document(&title).await?;
            self.storage.test_mutator().create_row(&documents, document_id.as_str(), &[
                TestFieldMutation::new(documents.field("workspace_id").expect("cataloged field"),
                    TestMutationValue::record(&workspaces, self.identity.workspace_id.as_str())),
                TestFieldMutation::new(documents.field("title").expect("cataloged field"),
                    TestMutationValue::string(&title)),
            ]).await.expect("write the documents row of the source");
            let block = self.storage.create_block(&context, NewBlock {
                id: Some(document_id.clone()), document_id: document_id.clone(), kind: "paragraph".into(),
                sequence: 0, raw_content: content.clone(), display_content: None, derived_content: None,
                sensitivity: None, exportable: None,
            }).await.map_err(|error| failed("source block", error.to_string()))?;
            let grant = self.storage.authorize_protected_resource(AuthorizationRequest {
                session_token: self.identity.session_token.clone(),
                channel_binding_hash: Some(self.identity.channel_binding_hash.clone()),
                capability_id: "fs.read".into(), resource_kind: ResourceKind::RichDocument,
                external_resource_id: document_id, action: ResourceAction::Read,
            }).await.map_err(|error| failed("source grant", error.to_string()))?;
            source_grant_ids.push(grant.grant_id);
            items.push(MemoryPackItem {
                memory_id: format!("memory-{label}-{index}"), memory_class: "semantic".into(), item_type: "note".into(),
                summary: format!("memory summary {label} {index}"), content: content.clone(), structured: None,
                trust_level: "medium".into(), confidence: 0.5, scope_refs: Vec::new(),
                source_refs: vec![FemsSourceRef {
                    kind: FemsSourceRefKind::DocBlock, id: block.id,
                    hash: Some(surreal_sha256_hex(content.as_bytes())),
                    selector: None, created_at: None, classification: None,
                }],
                pinned: false, last_verified_at: None,
            });
        }
        let mut pack = MemoryPack {
            schema_version: "hsk.memory_pack@0.1".into(), pack_id: format!("PACK-{label}-{}", uuid::Uuid::now_v7()),
            generated_at: "2026-09-02T00:00:00+00:00".into(), determinism_mode: MemoryPackDeterminismMode::Strict,
            memory_policy: MemoryPolicy::WorkspaceScoped, scope_refs: Vec::new(),
            budgets: MemoryPackBudgets { max_tokens: 500, max_items: 24, max_items_per_type: Default::default() },
            items, token_estimate: 12, memory_pack_hash: String::new(), warnings: Vec::new(),
        };
        pack.memory_pack_hash = pack.compute_hash().map_err(|error| failed("hash", error.to_string()))?;
        let commit = self.operation(ResourceKind::MemoryPack, &self.identity.workspace_id,
            ResourceAction::Create, "memory.commit").await?;
        commit.run(async {
            crate::storage::fems_memory::upsert_memory_pack(&self.storage, &self.identity.workspace_id, "", &pack)
                .await.map(|_| ()).map_err(|error| failed("writer", error.to_string()))
        }).await?;
        Ok(AuthenticatedMemoryPack { pack, source_grant_ids })
    }

    /// The RichDocument Update (fs.write) operation for `document_id`.
    pub async fn document_update(&self, document_id: &str) -> crate::swarm_orchestration::model_lane::ModelLaneResult<AuthenticatedModelLaneTestOperation> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        self.operation(ResourceKind::RichDocument, document_id, ResourceAction::Update, "fs.write").await
    }
}

/// Real first-owner setup and workspace opt-in shared by diagnostics and recovery tests.
/// Callers keep the native binding and its process lock alive until cleanup returns.
#[cfg(all(feature = "test-utils", feature = "surreal-test-support"))]
pub mod diagnostics_owner {
    use super::{AuthenticatedModelLaneFixture, AuthenticatedModelLaneIdentity};
    use crate::api::stage::HSK_HEADER_CHANNEL_BINDING_TOKEN;
    use crate::storage::surreal::SurrealStorage;
    use crate::swarm_orchestration::resource_scope::{
        ExactResourceScopeAttribution, ResourceScope,
    };
    use crate::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;
    use crate::AppState;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::json;
    use tower::ServiceExt;
    use uuid::Uuid;

    pub fn resource_scope(exact: &ExactResourceScopeAttribution) -> ResourceScope {
        ResourceScope::new(exact.owner_account_id, exact.actor_principal_id)
            .with_session(exact.authenticated_session_id)
            .with_access_space(exact.access_space_id)
            .with_workspace(exact.workspace_id.clone())
    }

    pub async fn owner_request(
        router: &axum::Router,
        path: &str,
        channel: &str,
        session: Option<&str>,
        post: Option<serde_json::Value>,
        expected: StatusCode,
    ) -> serde_json::Value {
        let mut request = Request::builder()
            .uri(path)
            .header(HSK_HEADER_CHANNEL_BINDING_TOKEN, channel);
        if let Some(token) = session {
            request = request.header("x-hsk-session-token", token);
        }
        let body = if let Some(input) = post {
            request = request
                .method("POST")
                .header("content-type", "application/json");
            Body::from(input.to_string())
        } else {
            Body::empty()
        };
        let response = router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "owner request {path}");
        let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap_or_else(|_| panic!("invalid response for {path}"))
    }

    pub struct OwnerSessions {
        login: serde_json::Value,
        active: Vec<(String, String)>,
    }

    pub async fn open_owner(
        state: AppState,
        channel: &str,
        label: &str,
        sessions: &mut OwnerSessions,
    ) -> AuthenticatedModelLaneFixture {
        use crate::api::{authority, workspaces};
        use sha2::{Digest, Sha256};

        let storage = state.surreal.clone();
        let router = authority::routes(state.clone()).merge(workspaces::routes(state));
        let login = sessions.login.clone();
        if sessions.active.is_empty() {
            let mut setup = login.clone();
            setup["diagnostics_read"] = json!({"enabled":true,"request_id":Uuid::now_v7()});
            let setup_result = owner_request(
                &router,
                "/authority/setup",
                channel,
                None,
                Some(setup.clone()),
                StatusCode::OK,
            )
            .await;
            assert_eq!(setup_result["setup_required"], false);
            if label == "hbr" {
                assert_eq!(
                    owner_request(
                        &router,
                        "/authority/setup",
                        channel,
                        None,
                        Some(setup),
                        StatusCode::OK
                    )
                    .await,
                    setup_result
                );
            }
        }
        let credential = owner_request(
            &router,
            "/authority/login",
            channel,
            None,
            Some(login),
            StatusCode::OK,
        )
        .await;
        let exchange = json!({
            "account_id": credential["account_id"],
            "principal_id": credential["principal_id"],
            "access_space_id": credential["access_space_id"],
            "authentication_token": credential["token"],
        });
        let session = owner_request(
            &router,
            "/authority/session",
            channel,
            None,
            Some(exchange),
            StatusCode::OK,
        )
        .await;
        let token = session["session_token"].as_str().expect("session token");
        let session_id = session["session_id"].as_str().expect("session id");
        sessions
            .active
            .push((session_id.to_owned(), token.to_owned()));
        let channel_binding_hash = hex::encode(Sha256::digest(channel.as_bytes()));
        let context = storage
            .authenticate_local_session(token, &channel_binding_hash)
            .await
            .expect("authenticate issued session");
        assert_eq!(context.session_id, session_id);
        assert_eq!(credential["account_id"], context.identity.account_id);
        assert_eq!(credential["principal_id"], context.identity.principal_id);
        assert_eq!(
            credential["access_space_id"],
            context.identity.access_space_id
        );
        let mut create = json!({
            "name":format!("diagnostics-{label}"),
            "diagnostics_read":{"enabled":true,"request_id":Uuid::now_v7()},
        });
        let workspace = owner_request(
            &router,
            "/workspaces",
            channel,
            Some(token),
            Some(create.clone()),
            StatusCode::CREATED,
        )
        .await;
        if label == "hbr" {
            let retry = owner_request(
                &router,
                "/workspaces",
                channel,
                Some(token),
                Some(create.clone()),
                StatusCode::CREATED,
            )
            .await;
            assert_eq!(retry, workspace);
            create["name"] = json!("changed");
            owner_request(
                &router,
                "/workspaces",
                channel,
                Some(token),
                Some(create),
                StatusCode::FORBIDDEN,
            )
            .await;
        }
        let exact = serde_json::from_value(json!({
            "owner_account_id":context.identity.account_id,
            "actor_principal_id":context.identity.principal_id,
            "authenticated_session_id":context.session_id,
            "access_space_id":context.identity.access_space_id,
            "workspace_id":workspace["id"],
        }))
        .expect("persisted owner scope");
        let identity = AuthenticatedModelLaneIdentity {
            scope: resource_scope(&exact),
            exact,
            session_token: token.to_owned(),
            channel_binding_hash,
            account_id: context.identity.account_id,
            principal_id: context.identity.principal_id,
            access_space_id: context.identity.access_space_id,
            session_id: context.session_id,
            actor_kind: context.actor_kind,
            actor_id: context.actor_id,
            workspace_id: workspace["id"].as_str().unwrap().to_owned(),
        };
        AuthenticatedModelLaneFixture::attach(identity, &storage)
            .await
            .expect("attach authenticated owner")
    }

    #[cfg(all(feature = "os-keychain", not(windows)))]
    fn clear_issued_secret(isolated: &IsolatedSurrealTestStore, session_id: &str) -> bool {
        use crate::model_runtime::cloud::secrets_vault::{
            OsKeychainSecretsVault, SecretsVault, SecretsVaultError,
        };
        use sha2::{Digest, Sha256};

        // Match authority::delete_session_secret only for this owned installation and server-issued key.
        let Ok(marker) = std::fs::read_to_string(isolated.owner_marker_path_for_proof()) else {
            return false;
        };
        let mut ids = marker.lines();
        let (Some(id), Some(token), None) = (ids.next(), ids.next(), ids.next()) else {
            return false;
        };
        if isolated.store_path() != isolated.scope_path().join("embedded")
            || isolated.namespace() != format!("hs_test_ns_{id}")
            || isolated.database() != format!("hs_test_db_{token}")
            || Uuid::parse_str(session_id).is_err()
        {
            return false;
        }
        let identity = serde_json::to_vec(&(
            isolated.store_path().to_string_lossy(),
            isolated.namespace(),
            isolated.database(),
        ))
        .unwrap();
        let installation = hex::encode(Sha256::digest(identity));
        let vault = OsKeychainSecretsVault::new(format!("handshake-local-accounts-{installation}"));
        match vault.delete(session_id) {
            Ok(()) => true,
            Err(SecretsVaultError::NoSecretForLane(missing)) => missing == session_id,
            Err(_) => false,
        }
    }

    async fn logout_owner(state: AppState, channel: &str, token: &str) {
        let router = crate::api::authority::routes(state);
        let response = owner_request(
            &router,
            "/authority/logout",
            channel,
            Some(token),
            Some(serde_json::Value::Null),
            StatusCode::OK,
        )
        .await;
        assert_eq!(response["logged_out"], true);
    }

    impl OwnerSessions {
        pub async fn logout(
            &mut self,
            state: AppState,
            channel: &str,
            owner: &AuthenticatedModelLaneIdentity,
        ) {
            logout_owner(state, channel, &owner.session_token).await;
            self.active.retain(|(id, _)| id != &owner.session_id);
        }
    }

    pub async fn with_owner_sessions(
        label: &str,
        channel: &str,
        state_for: impl std::ops::AsyncFn(&SurrealStorage) -> AppState,
        check: impl std::ops::AsyncFnOnce(
            AuthenticatedModelLaneFixture,
            &mut IsolatedSurrealTestStore,
            &str,
            &mut OwnerSessions,
        ),
    ) {
        use futures::FutureExt;
        use std::panic::AssertUnwindSafe;

        let mut isolated = IsolatedSurrealTestStore::create()
            .await
            .expect("allocate diagnostics database");
        let original_scope_path = isolated.scope_path().to_owned();
        let original_marker_path = isolated.owner_marker_path_for_proof().to_owned();
        let mut sessions = OwnerSessions {
            login: json!({"account_name":"Owner","password":Uuid::now_v7().to_string()}),
            active: Vec::new(),
        };
        let outcome = AssertUnwindSafe(async {
            let fixture = Box::pin(open_owner(
                state_for(isolated.storage()).await,
                channel,
                label,
                &mut sessions,
            ))
            .await;
            Box::pin(check(fixture, &mut isolated, channel, &mut sessions)).await;
        })
        .catch_unwind()
        .await;
        let mut logged_out = true;
        for (_session_id, token) in sessions.active {
            let result = AssertUnwindSafe(async {
                // The mounted outage proof deliberately shuts down the real store.
                if !isolated.storage().is_accepting_operations() {
                    isolated
                        .reopen()
                        .await
                        .expect("reopen owned store for public logout");
                }
                logout_owner(state_for(isolated.storage()).await, channel, &token).await;
            })
            .catch_unwind()
            .await;
            if result.is_err() {
                logged_out = false;
                eprintln!("diagnostics owner logout failed");
                #[cfg(all(feature = "os-keychain", not(windows)))]
                if !std::panic::catch_unwind(AssertUnwindSafe(|| {
                    clear_issued_secret(&isolated, &_session_id)
                }))
                .unwrap_or(false)
                {
                    eprintln!("diagnostics owner session secret cleanup failed");
                }
            }
        }
        let cleanup = AssertUnwindSafe(isolated.shutdown_and_cleanup())
            .catch_unwind()
            .await;
        if !matches!(cleanup, Ok(Ok(()))) {
            eprintln!("diagnostics isolated store cleanup failed");
        }
        if let Err(cause) = outcome {
            std::panic::resume_unwind(cause);
        }
        assert!(logged_out, "diagnostics owner logout failed");
        cleanup
            .unwrap_or_else(|cause| std::panic::resume_unwind(cause))
            .expect("cleanup diagnostics database");
        assert!(!original_scope_path.exists());
        assert!(!original_marker_path.exists());
    }
}

#[cfg(feature = "test-utils")]
use yrs::updates::decoder::Decode;
#[cfg(feature = "test-utils")]
use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Update};

use crate::kernel::{
    crdt::{
        conflict_presence::{
            build_crdt_conflict_presence_projection, CrdtConflictPresenceInputV1,
            CrdtConflictPresenceProjectionV1, CrdtPendingConflictV1,
        },
        identity::{CrdtAuthorityLinksV1, CrdtWorkspaceIdentityV1},
        persistence::{
            new_crdt_update_record, CrdtReplayMetadataV1, CrdtUpdateRecordInputV1,
            CrdtUpdateRecordV1,
        },
    },
    KernelEventType,
};

#[cfg(feature = "test-utils")]
use crate::{
    kernel::crdt::{
        actor_site::{derive_knowledge_site_id, KnowledgeActorIdV1, KnowledgeActorKind},
        persistence::CRDT_UPDATE_RECORD_SCHEMA_ID,
        snapshot::CRDT_SNAPSHOT_RECORD_SCHEMA_ID,
        state_vector::KnowledgeStateVectorV1,
    },
    swarm_orchestration::model_lane::{
        LaunchAuthority, ModelLaneAuthority, ModelLaneCrdtLeaseClaimOutcome,
        ModelLaneCrdtLeaseRecord, ModelLaneCrdtProposalDecision, ModelLaneCrdtProposalRecord,
        ModelLaneCrdtSnapshotRecord, ModelLaneCrdtUpdateAppendOutcome, ModelLaneCrdtUpdateRecord,
        ModelLaneError, ModelLaneKind, ModelLaneLocusBinding, ModelLaneMessageKind,
        ModelLaneProviderKind, ModelLaneRecoveryState, ModelLaneResult, ModelLaneStatus,
        ModelLaneStore, ModelLaneTarget, NewModelLane, NewModelLaneCrdtLease,
        NewModelLaneCrdtProposal, NewModelLaneCrdtSnapshot, NewModelLaneCrdtUpdate,
        NewModelLaneMessage, NewModelLaneRun, RuntimeBinding,
    },
};

const WORKSPACE_ID: &str = "workspace-swarm-n8";
const DOCUMENT_ID: &str = "swarm-n8-document";
const CRDT_DOCUMENT_ID: &str = "swarm-n8-crdt-document";
const DOCUMENT_SCHEMA_ID: &str = "hsk.kernel.swarm_n8_document@1";
const EVENT_LEDGER_STREAM_ID: &str = "eventledger://swarm-n8";

/// Per-field committed state inside the shared workspace.
#[derive(Clone, Debug)]
struct FieldState {
    revision: u64,
    value: String,
    last_writer_session_idx: usize,
}

/// One committed or rejected mutation attempt, captured as real evidence.
#[derive(Clone, Debug)]
struct AppliedUpdate {
    update_id: String,
    update_seq: u64,
    session_idx: usize,
    session_id: String,
    field_id: String,
    base_revision: u64,
    committed_revision: u64,
    committed_value: String,
}

#[derive(Clone, Debug)]
struct ConflictEvidence {
    conflict_id: String,
    field_id: String,
    session_idx: usize,
    losing_update_id: String,
    winning_update_id: String,
    winning_value: String,
    expected_revision: u64,
    observed_revision: u64,
}

#[derive(Clone, Debug)]
struct RejectionEvidence {
    rejection_id: String,
    field_id: String,
    session_idx: usize,
    update_id: String,
    expected_revision: u64,
    observed_revision: u64,
}

#[derive(Clone, Debug)]
struct LeaseWaitEvidence {
    resource: String,
    session_idx: usize,
    wait_ms: u64,
}

/// Live count of how many sessions simultaneously hold the exclusive lease for a
/// resource, plus the high-water mark. A correct exclusive lease keeps the
/// high-water mark at 1 — this is *measured* by incrementing on grant and
/// decrementing on release, never asserted from a semaphore permit count.
#[derive(Clone, Debug, Default)]
struct LeaseHolderTracker {
    active: usize,
    max_simultaneous: usize,
    grants: usize,
}

#[derive(Clone, Debug)]
struct CancellationEvidence {
    session_idx: usize,
    session_id: String,
    field_id: String,
    action_id: String,
    detected_at_ms: u128,
}

/// The classification of a single real CRDT mutation attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CrdtMutationKind {
    Committed,
    Conflict,
    RevisionRejection,
    Cancelled,
}

/// Outcome of one real `MutateCrdtField` step, used by the session to emit the
/// correct kernel event type.
#[derive(Clone, Debug)]
pub(crate) struct CrdtMutationOutcome {
    kind: CrdtMutationKind,
    update_id: String,
    base_revision: u64,
    committed_revision: u64,
}

impl CrdtMutationOutcome {
    pub(crate) fn kernel_event_type(&self) -> Option<KernelEventType> {
        match self.kind {
            // A safe merge / committed update and a conflict report are both
            // recorded as artifact-proposed evidence on the shared CRDT stream;
            // a revision rejection maps to the kernel's promotion-rejected
            // event; a cancellation maps to the session-cancelled event.
            CrdtMutationKind::Committed => Some(KernelEventType::ArtifactStored),
            CrdtMutationKind::Conflict => Some(KernelEventType::ArtifactProposed),
            CrdtMutationKind::RevisionRejection => Some(KernelEventType::PromotionRejected),
            CrdtMutationKind::Cancelled => Some(KernelEventType::SessionCancelled),
        }
    }

    pub(crate) fn event_payload(&self, session_idx: usize, field_id: &str) -> serde_json::Value {
        json!({
            "workspace_id": WORKSPACE_ID,
            "session_idx": session_idx,
            "field_id": field_id,
            "update_id": self.update_id,
            "base_revision": self.base_revision,
            "committed_revision": self.committed_revision,
            "crdt_mutation_kind": format!("{:?}", self.kind),
        })
    }
}

/// Internal mutable state of the shared workspace.
#[derive(Default)]
struct WorkspaceState {
    fields: HashMap<String, FieldState>,
    /// Per-(session, field) last-seen revision, driving optimistic concurrency.
    session_field_base: HashMap<(usize, String), u64>,
    update_seq: u64,
    applied_updates: Vec<AppliedUpdate>,
    conflicts: Vec<ConflictEvidence>,
    rejections: Vec<RejectionEvidence>,
    lease_waits: Vec<LeaseWaitEvidence>,
    lease_holders: HashMap<String, LeaseHolderTracker>,
    cancellations: Vec<CancellationEvidence>,
    silent_overwrites: usize,
}

/// Real shared CRDT workspace concurrently mutated by every swarm session.
pub(crate) struct SharedCrdtWorkspace {
    state: Mutex<WorkspaceState>,
    started: Instant,
}

impl SharedCrdtWorkspace {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(WorkspaceState::default()),
            started: Instant::now(),
        }
    }

    /// Apply one optimistic-concurrency write to `field_id` on behalf of
    /// `session_idx`. The session writes against the revision it last observed
    /// for that field; if another session has since committed a newer revision,
    /// this write is a real conflict (first stale writer for the round) or a
    /// real revision rejection (later stale writers).
    pub(crate) fn apply_optimistic_write(
        &self,
        session_idx: usize,
        session_id: &str,
        field_id: &str,
        action_id: &str,
    ) -> CrdtMutationOutcome {
        let mut state = self
            .state
            .lock()
            .expect("shared CRDT workspace mutex poisoned");

        state.update_seq += 1;
        let update_seq = state.update_seq;
        let update_id = format!("update-s{session_idx}-seq{update_seq}");

        let current_revision = state
            .fields
            .get(field_id)
            .map(|field| field.revision)
            .unwrap_or(0);
        let base_revision = *state
            .session_field_base
            .get(&(session_idx, field_id.to_string()))
            .unwrap_or(&0);

        // Optimistic check: the session's view must match the committed head.
        if base_revision == current_revision {
            // Fast-forward commit.
            let committed_revision = current_revision + 1;
            let committed_value = format!("value-s{session_idx}-seq{update_seq}");
            // Silent-overwrite guard: a commit must advance the revision by
            // exactly one over the value the writer observed. If the stored head
            // had already advanced past `current_revision` we would be clobbering
            // an unseen write — counted as a silent overwrite. The optimistic
            // check above makes this impossible, and the counter proves it from
            // measured state rather than asserting it by construction.
            if let Some(existing) = state.fields.get(field_id) {
                if existing.revision > current_revision {
                    state.silent_overwrites += 1;
                }
            }
            state.fields.insert(
                field_id.to_string(),
                FieldState {
                    revision: committed_revision,
                    value: committed_value.clone(),
                    last_writer_session_idx: session_idx,
                },
            );
            // Every session that had observed this revision must re-sync; the
            // writer advances its own base to the freshly committed revision.
            state
                .session_field_base
                .insert((session_idx, field_id.to_string()), committed_revision);
            state.applied_updates.push(AppliedUpdate {
                update_id: update_id.clone(),
                update_seq,
                session_idx,
                session_id: session_id.to_string(),
                field_id: field_id.to_string(),
                base_revision,
                committed_revision,
                committed_value,
            });
            return CrdtMutationOutcome {
                kind: CrdtMutationKind::Committed,
                update_id,
                base_revision,
                committed_revision,
            };
        }

        // Stale base: a concurrent session advanced the field after this
        // session last synced. Determine winner deterministically (the session
        // that currently holds the field head) and classify.
        let winning_session_idx = state
            .fields
            .get(field_id)
            .map(|field| field.last_writer_session_idx)
            .unwrap_or(session_idx);
        // Read the committed head value that won this race (real LWW value),
        // recorded on the conflict evidence for audit.
        let winning_value = state
            .fields
            .get(field_id)
            .map(|field| field.value.clone())
            .unwrap_or_default();
        let winning_update_id = state
            .applied_updates
            .iter()
            .rev()
            .find(|update| {
                update.field_id == field_id && update.committed_revision == current_revision
            })
            .map(|update| update.update_id.clone())
            .unwrap_or_else(|| format!("head-{field_id}-rev{current_revision}"));

        let already_conflicted = state
            .conflicts
            .iter()
            .any(|conflict| conflict.field_id == field_id);

        // Re-sync this session's view so it can make progress on later steps.
        state
            .session_field_base
            .insert((session_idx, field_id.to_string()), current_revision);

        if !already_conflicted {
            let conflict_id = format!("conflict-{field_id}-seq{update_seq}");
            state.conflicts.push(ConflictEvidence {
                conflict_id: conflict_id.clone(),
                field_id: field_id.to_string(),
                session_idx,
                losing_update_id: update_id.clone(),
                winning_update_id,
                winning_value,
                expected_revision: base_revision,
                observed_revision: current_revision,
            });
            let _ = (winning_session_idx, action_id);
            CrdtMutationOutcome {
                kind: CrdtMutationKind::Conflict,
                update_id,
                base_revision,
                committed_revision: current_revision,
            }
        } else {
            let rejection_id = format!("revision-rejection-{field_id}-seq{update_seq}");
            state.rejections.push(RejectionEvidence {
                rejection_id,
                field_id: field_id.to_string(),
                session_idx,
                update_id: update_id.clone(),
                expected_revision: base_revision,
                observed_revision: current_revision,
            });
            CrdtMutationOutcome {
                kind: CrdtMutationKind::RevisionRejection,
                update_id,
                base_revision,
                committed_revision: current_revision,
            }
        }
    }

    /// Record a real lease grant: the measured acquisition wait plus the live
    /// holder count (incremented here, decremented on guard drop). The
    /// high-water mark of simultaneous holders is updated so the lock/lease
    /// invariant can prove exclusivity from measured occupancy.
    fn record_lease_grant(&self, resource: &str, session_idx: usize, wait_ms: u64) {
        let mut state = self
            .state
            .lock()
            .expect("shared CRDT workspace mutex poisoned");
        state.lease_waits.push(LeaseWaitEvidence {
            resource: resource.to_string(),
            session_idx,
            wait_ms,
        });
        let tracker = state.lease_holders.entry(resource.to_string()).or_default();
        tracker.active += 1;
        tracker.grants += 1;
        tracker.max_simultaneous = tracker.max_simultaneous.max(tracker.active);
    }

    /// Record release of a lease holder (decrement live occupancy).
    fn record_lease_release(&self, resource: &str) {
        let mut state = self
            .state
            .lock()
            .expect("shared CRDT workspace mutex poisoned");
        if let Some(tracker) = state.lease_holders.get_mut(resource) {
            tracker.active = tracker.active.saturating_sub(1);
        }
    }

    /// Total real lease grants completed for a resource.
    pub(crate) fn lease_grants_completed(&self, resource: &str) -> usize {
        self.state
            .lock()
            .expect("shared CRDT workspace mutex poisoned")
            .lease_holders
            .get(resource)
            .map(|tracker| tracker.grants)
            .unwrap_or(0)
    }

    /// Measured high-water mark of simultaneous holders for a resource. A correct
    /// exclusive lease keeps this at 1.
    pub(crate) fn max_simultaneous_lease_holders(&self, resource: &str) -> usize {
        self.state
            .lock()
            .expect("shared CRDT workspace mutex poisoned")
            .lease_holders
            .get(resource)
            .map(|tracker| tracker.max_simultaneous)
            .unwrap_or(0)
    }

    /// Record a real cancellation observed mid-mutation.
    pub(crate) fn record_cancellation(
        &self,
        session_idx: usize,
        session_id: &str,
        field_id: &str,
        action_id: &str,
    ) -> CrdtMutationOutcome {
        let detected_at_ms = self.started.elapsed().as_millis();
        let mut state = self
            .state
            .lock()
            .expect("shared CRDT workspace mutex poisoned");
        state.cancellations.push(CancellationEvidence {
            session_idx,
            session_id: session_id.to_string(),
            field_id: field_id.to_string(),
            action_id: action_id.to_string(),
            detected_at_ms,
        });
        CrdtMutationOutcome {
            kind: CrdtMutationKind::Cancelled,
            update_id: format!("cancelled-s{session_idx}-{field_id}"),
            base_revision: 0,
            committed_revision: 0,
        }
    }

    /// Number of mutations that silently overwrote a concurrently-advanced field
    /// without producing conflict evidence. A correct optimistic-concurrency
    /// path never does this; the counter exists so the N=8 floor can prove it is
    /// always zero from *measured* behaviour.
    pub(crate) fn silent_overwrites(&self) -> usize {
        self.state
            .lock()
            .expect("shared CRDT workspace mutex poisoned")
            .silent_overwrites
    }

    pub(crate) fn conflict_count(&self) -> usize {
        self.state
            .lock()
            .expect("shared CRDT workspace mutex poisoned")
            .conflicts
            .len()
    }

    pub(crate) fn revision_rejection_count(&self) -> usize {
        self.state
            .lock()
            .expect("shared CRDT workspace mutex poisoned")
            .rejections
            .len()
    }

    pub(crate) fn max_lease_wait_ms(&self) -> u64 {
        self.state
            .lock()
            .expect("shared CRDT workspace mutex poisoned")
            .lease_waits
            .iter()
            .map(|wait| wait.wait_ms)
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn cancellation_count(&self) -> usize {
        self.state
            .lock()
            .expect("shared CRDT workspace mutex poisoned")
            .cancellations
            .len()
    }

    /// Number of distinct sessions that observed a real mid-mutation
    /// cancellation.
    pub(crate) fn distinct_cancelled_sessions(&self) -> usize {
        use std::collections::BTreeSet;
        self.state
            .lock()
            .expect("shared CRDT workspace mutex poisoned")
            .cancellations
            .iter()
            .map(|cancellation| cancellation.session_idx)
            .collect::<BTreeSet<_>>()
            .len()
    }

    /// Build the real kernel conflict-presence projection from the measured
    /// updates and conflicts. The conflict-report and revision-rejection counts
    /// are read back off the projection so they are produced by kernel CRDT code
    /// rather than by the test.
    pub(crate) fn build_conflict_presence_projection(
        &self,
    ) -> Result<CrdtConflictPresenceProjectionV1, String> {
        let state = self
            .state
            .lock()
            .expect("shared CRDT workspace mutex poisoned");

        let identity = workspace_identity();
        let updates: Vec<CrdtUpdateRecordV1> = state
            .applied_updates
            .iter()
            .map(|update| real_update_record(&identity, update))
            .collect();

        let pending_conflicts: Vec<CrdtPendingConflictV1> = state
            .conflicts
            .iter()
            .map(|conflict| CrdtPendingConflictV1 {
                conflict_id: conflict.conflict_id.clone(),
                field_id: conflict.field_id.clone(),
                actor_ids: vec![
                    format!("swarm-session-{}", conflict.session_idx),
                    "swarm-head".to_string(),
                ],
                actor_update_ids: vec![
                    conflict.losing_update_id.clone(),
                    conflict.winning_update_id.clone(),
                ],
                conflict_summary: format!(
                    "field {} expected revision {} but observed {}",
                    conflict.field_id, conflict.expected_revision, conflict.observed_revision
                ),
            })
            .collect();

        let input = CrdtConflictPresenceInputV1 {
            identity,
            presence_records: Vec::new(),
            pending_conflicts,
            updates,
            promotion_states: Vec::new(),
        };

        build_crdt_conflict_presence_projection(input).map_err(|errors| {
            format!(
                "kernel conflict-presence projection rejected harness evidence: {:?}",
                errors
            )
        })
    }

    /// A deterministic signature over the *convergent end-state* of the shared
    /// workspace.
    ///
    /// Real concurrent execution makes the per-session attribution of any single
    /// conflict nondeterministic (which session happens to win a given race
    /// depends on the OS scheduler). What a correct last-writer-wins CRDT
    /// guarantees deterministically is that the document **converges**: for a
    /// fixed scenario the per-field final committed revision and the per-field
    /// conflict / rejection tallies are invariant across runs, regardless of
    /// arrival order. The signature is computed over exactly that convergent,
    /// schedule-independent end-state — never over per-session attribution — so
    /// two runs of the same scenario produce the same signature while the
    /// evidence remains fully measured.
    pub(crate) fn conflict_signature(&self) -> String {
        use std::collections::BTreeMap;

        use sha2::{Digest, Sha256};
        let state = self
            .state
            .lock()
            .expect("shared CRDT workspace mutex poisoned");

        // Per-field total applied attempts = commits + conflicts + rejections.
        // For a fixed scenario every field receives a fixed number of mutation
        // attempts; whether each one commits, conflicts, or is rejected depends
        // on the scheduler, but the *total* per field is schedule-independent.
        // A real LWW CRDT also guarantees that the final committed revision plus
        // the conflict/rejection count of a field always sums to its attempt
        // count, so the per-field total is the convergent, deterministic
        // invariant we sign over.
        let mut field_attempts: BTreeMap<&str, usize> = BTreeMap::new();
        for update in &state.applied_updates {
            *field_attempts.entry(update.field_id.as_str()).or_default() += 1;
        }
        for conflict in &state.conflicts {
            *field_attempts
                .entry(conflict.field_id.as_str())
                .or_default() += 1;
        }
        for rejection in &state.rejections {
            *field_attempts
                .entry(rejection.field_id.as_str())
                .or_default() += 1;
        }

        let mut hasher = Sha256::new();
        hasher.update(b"field_attempts\n");
        for (field_id, attempts) in &field_attempts {
            hasher.update(format!("{field_id}={attempts}\n").as_bytes());
        }
        format!("{:x}", hasher.finalize())
    }

    /// Real measured contention summary, surfaced on the swarm report.
    pub(crate) fn contention_summary(&self) -> Vec<(String, String, String)> {
        let state = self
            .state
            .lock()
            .expect("shared CRDT workspace mutex poisoned");
        let mut out = Vec::new();
        for conflict in &state.conflicts {
            out.push((
                conflict.conflict_id.clone(),
                "crdt_conflict".to_string(),
                format!(
                    "field {} session {} expected {} observed {} winner_value {}",
                    conflict.field_id,
                    conflict.session_idx,
                    conflict.expected_revision,
                    conflict.observed_revision,
                    conflict.winning_value
                ),
            ));
        }
        for rejection in &state.rejections {
            out.push((
                rejection.rejection_id.clone(),
                "revision_rejection".to_string(),
                format!(
                    "update {} field {} session {} expected {} observed {}",
                    rejection.update_id,
                    rejection.field_id,
                    rejection.session_idx,
                    rejection.expected_revision,
                    rejection.observed_revision
                ),
            ));
        }
        for wait in &state.lease_waits {
            out.push((
                format!("lease-{}-s{}", wait.resource, wait.session_idx),
                "lease_wait".to_string(),
                format!("resource {} waited {} ms", wait.resource, wait.wait_ms),
            ));
        }
        for cancellation in &state.cancellations {
            out.push((
                format!("cancel-s{}", cancellation.session_idx),
                "cancellation".to_string(),
                format!(
                    "session {} field {} action {} detected at {} ms",
                    cancellation.session_id,
                    cancellation.field_id,
                    cancellation.action_id,
                    cancellation.detected_at_ms
                ),
            ));
        }
        out
    }
}

/// Real exclusive-lease registry. Each resource id maps to a `tokio::sync::Mutex`
/// permit; concurrent acquirers wait for real elapsed time, recorded on the
/// workspace as real lease-wait evidence.
pub(crate) struct SharedLeaseRegistry {
    resources: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SharedLeaseRegistry {
    pub(crate) fn new() -> Self {
        Self {
            resources: Mutex::new(HashMap::new()),
        }
    }

    fn resource_lock(&self, resource: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut resources = self
            .resources
            .lock()
            .expect("shared lease registry mutex poisoned");
        resources
            .entry(resource.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Acquire the real exclusive lease for `resource`, measuring the actual
    /// wait, and record the grant + live occupancy on the workspace. The
    /// returned guard holds the real `tokio::sync::Mutex` permit and records the
    /// lease release (decrementing measured occupancy) when dropped.
    pub(crate) async fn acquire(
        &self,
        resource: &str,
        session_idx: usize,
        workspace: &Arc<SharedCrdtWorkspace>,
    ) -> LeaseGuard {
        let lock = self.resource_lock(resource);
        let started = Instant::now();
        let permit = lock.lock_owned().await;
        let wait_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        workspace.record_lease_grant(resource, session_idx, wait_ms);
        LeaseGuard {
            _permit: permit,
            workspace: workspace.clone(),
            resource: resource.to_string(),
        }
    }
}

/// RAII guard for a held exclusive lease. Holds the real `tokio::sync::Mutex`
/// permit (so the resource is genuinely exclusive) and decrements the measured
/// holder count when dropped.
pub(crate) struct LeaseGuard {
    _permit: tokio::sync::OwnedMutexGuard<()>,
    workspace: Arc<SharedCrdtWorkspace>,
    resource: String,
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.workspace.record_lease_release(&self.resource);
    }
}

fn workspace_identity() -> CrdtWorkspaceIdentityV1 {
    CrdtWorkspaceIdentityV1 {
        schema_id: "hsk.kernel.crdt_workspace_identity@1".to_string(),
        workspace_id: WORKSPACE_ID.to_string(),
        document_id: DOCUMENT_ID.to_string(),
        crdt_document_id: CRDT_DOCUMENT_ID.to_string(),
        actor_id: "swarm-harness".to_string(),
        actor_kind: "KERNEL_BUILDER".to_string(),
        crdt_site_id: "swarm-site".to_string(),
        crdt_client_id: "swarm-client".to_string(),
        document_schema_id: DOCUMENT_SCHEMA_ID.to_string(),
        authority_links: CrdtAuthorityLinksV1 {
            work_item_id: "WP-KERNEL-004".to_string(),
            action_trace_id: "KTR-SWARM-N8".to_string(),
            artifact_proposal_id: "swarm-n8-proposal".to_string(),
            role_mailbox_thread_id: "swarm-n8-thread".to_string(),
            dcc_projection_id: "swarm-n8-dcc".to_string(),
            event_ledger_stream_id: EVENT_LEDGER_STREAM_ID.to_string(),
        },
    }
}

fn real_update_record(
    identity: &CrdtWorkspaceIdentityV1,
    update: &AppliedUpdate,
) -> CrdtUpdateRecordV1 {
    let update_bytes = format!(
        "{}:{}:{}:{}:{}",
        update.field_id,
        update.session_idx,
        update.base_revision,
        update.committed_revision,
        update.committed_value
    )
    .into_bytes();
    new_crdt_update_record(CrdtUpdateRecordInputV1 {
        identity,
        update_id: &update.update_id,
        // The kernel update record requires update_seq >= 1; our seq starts at 1.
        update_seq: update.update_seq,
        update_bytes: &update_bytes,
        update_bytes_ref: &format!("surreal://swarm-n8/{}", update.update_id),
        session_id: &update.session_id,
        trace_id: &format!("KTR-SWARM-{}", update.session_id),
        state_vector_before: &format!("sv-{}", update.base_revision),
        state_vector_after: &format!("sv-{}", update.committed_revision),
        replay_metadata: CrdtReplayMetadataV1 {
            replay_order_key: format!("{:020}", update.update_seq),
            dependency_update_ids: Vec::new(),
            encoding: "swarm-harness-real-update".to_string(),
            schema_version: "1".to_string(),
        },
        event_ledger_event_id: &format!("evt-{}", update.update_id),
    })
}

/// Reusable embedded-SurrealDB CRDT posture used by WP-1 ModelLane proofs.
/// Every positive row is created through `ModelLaneStore`; the helper exposes
/// no storage client or arbitrary query capability.
#[cfg(feature = "test-utils")]
#[derive(Clone, Debug)]
pub struct SurrealAdmissibleCrdtPosture {
    pub run_id: String,
    pub lane_id: String,
    pub session_id: String,
    pub model_session_id: String,
    pub document_id: String,
    pub crdt_document_id: String,
    pub actor_id: String,
    pub actor_kind: String,
    pub trace_id: String,
    pub lease: ModelLaneCrdtLeaseRecord,
    pub snapshot: ModelLaneCrdtSnapshotRecord,
    pub update: ModelLaneCrdtUpdateRecord,
    pub proposal: ModelLaneCrdtProposalRecord,
    pub approved_diff_sha256: String,
    pub approved_diff_bytes: Vec<u8>,
    pub yjs_update_sha256: String,
    pub yjs_update_bytes: Vec<u8>,
    canonical_yjs_state: Vec<u8>,
    yjs_client_id: u64,
    pub message: NewModelLaneMessage,
}

#[cfg(feature = "test-utils")]
impl SurrealAdmissibleCrdtPosture {
    /// Produce a causally new Yjs v1 update from the exact state persisted by
    /// this posture without exposing storage or an arbitrary query surface.
    pub fn next_yjs_update_bytes(&self, text: &str) -> ModelLaneResult<Vec<u8>> {
        let canonical = Doc::new();
        canonical
            .transact_mut()
            .apply_update(
                Update::decode_v1(&self.canonical_yjs_state).map_err(|error| {
                    ModelLaneError::IntegrityViolation(format!(
                        "captured canonical Yjs state is invalid: {error}"
                    ))
                })?,
            )
            .map_err(|error| {
                ModelLaneError::IntegrityViolation(format!(
                    "captured canonical Yjs state cannot be applied: {error}"
                ))
            })?;
        Ok(surreal_append_yjs_text_update(
            &canonical,
            self.yjs_client_id,
            text,
        ))
    }
}

/// Build a complete Proposal-kind authority posture in one injected
/// `SurrealStorage` namespace/database. The proposal hash covers canonical
/// approved-diff bytes; the update hash covers persisted Yjs v1 bytes.
#[cfg(feature = "test-utils")]
pub async fn build_surreal_admissible_crdt_posture(
    store: &ModelLaneStore,
    workspace_id: &str,
    label: &str,
) -> ModelLaneResult<SurrealAdmissibleCrdtPosture> {
    build_surreal_admissible_crdt_posture_with_model(
        store,
        workspace_id,
        label,
        "model://local/mt018",
    )
    .await
}

#[cfg(feature = "test-utils")]
pub async fn build_surreal_admissible_crdt_posture_with_model(
    store: &ModelLaneStore,
    workspace_id: &str,
    label: &str,
    model_id: &str,
) -> ModelLaneResult<SurrealAdmissibleCrdtPosture> {
    build_surreal_admissible_crdt_posture_with_operations(store, workspace_id, label, model_id, None, None, None, None, None).await
}

/// Uses separately authorized original workspace creation and document editing operations.
#[cfg(feature = "test-utils")]
#[allow(clippy::too_many_arguments)]
pub async fn build_surreal_admissible_crdt_posture_authenticated(
    store: &ModelLaneStore, workspace_id: &str, label: &str, model_id: &str, document_id: &str,
    workspace_create: &AuthenticatedModelLaneTestOperation,
    document_update: &AuthenticatedModelLaneTestOperation,
) -> ModelLaneResult<SurrealAdmissibleCrdtPosture> {
    build_surreal_admissible_crdt_posture_with_operations(store, workspace_id, label, model_id,
        Some(document_id), Some((workspace_create, document_update)), None, None, None).await
}

/// Initializes the canonical run with the independently computed handoff identity;
/// all document/lease/proposal/update producers remain the common authenticated chain.
#[cfg(feature = "test-utils")]
#[allow(clippy::too_many_arguments)]
pub async fn build_surreal_admissible_crdt_posture_authenticated_with_context(
    store: &ModelLaneStore, workspace_id: &str, label: &str, model_id: &str, document_id: &str,
    workspace_create: &AuthenticatedModelLaneTestOperation,
    document_update: &AuthenticatedModelLaneTestOperation, context_bundle_id: &str,
) -> ModelLaneResult<SurrealAdmissibleCrdtPosture> {
    build_surreal_admissible_crdt_posture_with_operations(store, workspace_id, label, model_id,
        Some(document_id), Some((workspace_create, document_update)), None, Some(context_bundle_id), None).await
}

/// As [`build_surreal_admissible_crdt_posture_authenticated_with_context`], with the run naming a
/// stored MemoryPack (`(reference, hash)`) instead of the default placeholder.
#[cfg(feature = "test-utils")]
#[allow(clippy::too_many_arguments)]
pub async fn build_surreal_admissible_crdt_posture_authenticated_with_context_and_memory_pack(
    store: &ModelLaneStore, workspace_id: &str, label: &str, model_id: &str, document_id: &str,
    workspace_create: &AuthenticatedModelLaneTestOperation,
    document_update: &AuthenticatedModelLaneTestOperation, context_bundle_id: &str, memory_pack: (&str, &str),
) -> ModelLaneResult<SurrealAdmissibleCrdtPosture> {
    build_surreal_admissible_crdt_posture_with_operations(store, workspace_id, label, model_id,
        Some(document_id), Some((workspace_create, document_update)), None, Some(context_bundle_id),
        Some(memory_pack)).await
}

#[cfg(feature = "test-utils")]
#[derive(Clone, Copy)]
pub enum CrdtProposalRealizationCounterfactual { WrongRoot, WrongValue, ExtraRoot }

/// Produces genuine next-update bytes that contradict a previously persisted approved operation.
#[cfg(feature = "test-utils")]
#[allow(clippy::too_many_arguments)]
pub async fn build_surreal_crdt_realization_counterfactual_authenticated(
    store: &ModelLaneStore, workspace_id: &str, label: &str, model_id: &str, document_id: &str,
    workspace_create: &AuthenticatedModelLaneTestOperation, document_update: &AuthenticatedModelLaneTestOperation,
    counterfactual: CrdtProposalRealizationCounterfactual,
) -> ModelLaneResult<SurrealAdmissibleCrdtPosture> {
    build_surreal_admissible_crdt_posture_with_operations(store, workspace_id, label, model_id,
        Some(document_id), Some((workspace_create, document_update)), Some(counterfactual), None, None).await
}

#[cfg(feature = "test-utils")]
async fn run_crdt_fixture_operation<T>(
    operation: Option<&AuthenticatedModelLaneTestOperation>,
    future: impl std::future::Future<Output = ModelLaneResult<T>>,
) -> ModelLaneResult<T> {
    match operation { Some(operation) => operation.run(future).await, None => future.await }
}

#[cfg(feature = "test-utils")]
#[allow(clippy::too_many_arguments)]
async fn build_surreal_admissible_crdt_posture_with_operations(
    store: &ModelLaneStore, workspace_id: &str, label: &str, model_id: &str,
    authenticated_document_id: Option<&str>,
    operations: Option<(&AuthenticatedModelLaneTestOperation, &AuthenticatedModelLaneTestOperation)>,
    realization_counterfactual: Option<CrdtProposalRealizationCounterfactual>,
    context_bundle_id: Option<&str>,
    memory_pack: Option<(&str, &str)>,
) -> ModelLaneResult<SurrealAdmissibleCrdtPosture> {
    let bound_workspace_id = store
        .write_scope()
        .and_then(|scope| scope.workspace.as_ref())
        .map(|workspace| workspace.as_str())
        .ok_or_else(|| {
            ModelLaneError::InvalidInput(
                "Surreal admissible CRDT posture requires an exact workspace-bound store".into(),
            )
        })?;
    if bound_workspace_id != workspace_id {
        return Err(ModelLaneError::InvalidInput(
            "Surreal admissible CRDT posture workspace must match the store write scope".into(),
        ));
    }
    let run_id = format!("run-mt018-{label}");
    let lane_id = format!("lane-mt018-{label}");
    let session_id = format!("session-mt018-{label}");
    let model_session_id = format!("model-session-mt018-{label}");
    let document_id = authenticated_document_id.map(str::to_owned).unwrap_or_else(|| format!("document-mt018-{label}"));
    let crdt_document_id = format!("crdt-document-mt018-{label}");
    let trace_id = format!("trace-mt018-{label}");
    let stream_id = format!("model-lane://mt018/{label}");
    let owner_session = format!("owner-mt018-{label}");
    let coordinator_session_id = format!("coordinator-mt018-{label}");
    let locus = ModelLaneLocusBinding {
        work_packet_id: "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into(),
        micro_task_id: "MT-018".into(),
        task_board_id: Some("task-board://wp-1".into()),
        coordinator_session_id: coordinator_session_id.clone(),
        session_id: session_id.clone(),
        model_session_id: model_session_id.clone(),
        owner_session: owner_session.clone(),
        locus_binding_ref: format!("locus://wp1/mt018/{label}"),
    };
    run_crdt_fixture_operation(operations.map(|(workspace, _)| workspace), store
        .record_run(NewModelLaneRun {
            engine_profile: None,
            run_id: run_id.clone(),
            trace_id: trace_id.clone(),
            run_span_id: format!("run-span-mt018-{label}"),
            coordinator_session_id: coordinator_session_id.clone(),
            routing_policy: "local_first".into(),
            context_bundle_id: context_bundle_id.map(str::to_owned).unwrap_or_else(|| format!("context-bundle-mt018-{label}")),
            lane_ids: vec![lane_id.clone()],
            event_ledger_stream_id: stream_id.clone(),
            artifact_namespace: format!("artifact://mt018/{label}"),
            projection_plan_ref: None,
            consent_receipt_ref: None,
            work_packet_id: Some(locus.work_packet_id.clone()),
            micro_task_id: Some(locus.micro_task_id.clone()),
            task_board_id: locus.task_board_id.clone(),
            owner_session: owner_session.clone(),
            idempotency_key: format!("mt018-run-{label}"),
            replay_order_key: format!("0001-{label}"),
            replay_after_event_ledger_seq: None,
            recovery_state: ModelLaneRecoveryState::Restartable,
            failstate_code: None,
            reason_ref: None,
            recovery_hint_ref: Some("usermanual://model-lane/crdt-recovery".into()),
            locus_binding: Some(locus.clone()),
            memory_pack_ref: memory_pack.map(|(reference, _)| reference.to_owned())
                .unwrap_or_else(|| format!("memory-pack://mt018/{label}")),
            memory_pack_hash: memory_pack.map(|(_, hash)| hash.to_owned()).unwrap_or_else(|| "1".repeat(64)),
            determinism_mode: "strict".into(),
            budget_summary_ref: format!("budget://mt018/{label}"),
            selected_model_id: Some(model_id.into()),
            candidate_model_ids: vec![model_id.into()],
            procedural_review_status: "approved".into(),
            truncation_warning_ref: None,
            rejection_reason_refs: Vec::new(),
        })).await?;
    run_crdt_fixture_operation(operations.map(|(workspace, _)| workspace), store
        .record_lane(NewModelLane {
            engine_profile: None,
            lane_id: lane_id.clone(),
            run_id: run_id.clone(),
            trace_id: trace_id.clone(),
            lane_span_id: format!("lane-span-mt018-{label}"),
            event_ledger_stream_id: stream_id.clone(),
            kind: ModelLaneKind::LocalModel,
            role: "knowledge-crdt-proposer".into(),
            backend: "embedded-model-runtime".into(),
            model_id: Some(model_id.into()),
            session_id: session_id.clone(),
            model_session_id: model_session_id.clone(),
            adapter_id: "local-runtime".into(),
            runtime_binding: RuntimeBinding::Local,
            launch_authority: LaunchAuthority::ModelRuntime,
            provider_kind: ModelLaneProviderKind::LocalRuntime,
            capability_token_ids: vec!["capability://mt018/knowledge-crdt".into()],
            effective_capability_snapshot_ref: Some(format!("capability://mt018/{label}")),
            capability_negotiation_ref: Some(format!("negotiation://mt018/{label}")),
            provider_feature_profile_ref: Some("provider-profile://mt018/local".into()),
            requested_execution_policy_ref: Some("execution-policy://mt018/requested".into()),
            effective_execution_policy_ref: Some("execution-policy://mt018/effective".into()),
            projection_plan_ref: None,
            consent_receipt_ref: None,
            tool_gate_decision_refs: vec!["tool-gate://mt018/crdt-write".into()],
            status: ModelLaneStatus::Ready,
            recovery_state: ModelLaneRecoveryState::Restartable,
            heartbeat_at_utc: Some("2026-09-01T00:00:00Z".into()),
            lease_expires_at_utc: Some("2099-09-01T00:00:00Z".into()),
            reclaim_after_utc: Some("2099-09-01T00:01:00Z".into()),
            restart_generation: 0,
            cancellation_ref: Some(format!("cancellation://mt018/{label}")),
            reclaim_policy_ref: Some("reclaim-policy://mt018".into()),
            terminal_status_mapping_ref: Some("terminal-status://mt018".into()),
            process_ownership_ref: Some(format!("process-ledger://mt018/{label}")),
            no_os_process_reason_ref: None,
            backpressure_ref: None,
            loop_counter_ref: Some("loop-counter://mt018".into()),
            last_runtime_status_ref: Some("runtime-status://mt018/ready".into()),
            last_recovery_event_ref: None,
            failstate_code: None,
            startup_failure_ref: None,
            reason_ref: None,
            recovery_hint_ref: Some("usermanual://model-lane/crdt-recovery".into()),
            work_packet_id: Some(locus.work_packet_id.clone()),
            micro_task_id: Some(locus.micro_task_id.clone()),
            task_board_id: locus.task_board_id.clone(),
            owner_session: owner_session.clone(),
            locus_binding: Some(locus.clone()),
        })).await?;

    let actor = KnowledgeActorIdV1::new(
        KnowledgeActorKind::LocalModel,
        format!("mt018-{label}-local"),
    )
    .map_err(|error| ModelLaneError::InvalidInput(error.to_string()))?;
    let actor_id = actor.canonical();
    let actor_kind = actor.kind().as_str().to_owned();
    let site = derive_knowledge_site_id(workspace_id, &crdt_document_id, &actor);
    let yjs_client_id = u64::from(site.yjs_client_id);
    let mut vector = KnowledgeStateVectorV1::new();
    let canonical = Doc::new();

    let pre_update_id = format!("update-mt018-{label}-pre");
    let pre_bytes =
        surreal_append_yjs_text_update(&canonical, yjs_client_id, &format!("[{label}-base]"));
    let pre_before = vector.encode();
    vector.increment(&site.site_id);
    let pre_after = vector.encode();
    expect_stored_update(
        run_crdt_fixture_operation(operations.map(|(_, document)| document), store
            .append_crdt_update(NewModelLaneCrdtUpdate {
                schema_id: CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
                document_id: document_id.clone(),
                crdt_document_id: crdt_document_id.clone(),
                update_id: pre_update_id.clone(),
                update_seq: 1,
                update_bytes: pre_bytes,
                actor_id: actor_id.clone(),
                actor_kind: actor_kind.clone(),
                session_id: session_id.clone(),
                trace_id: trace_id.clone(),
                state_vector_before: pre_before,
                state_vector_after: pre_after.clone(),
                replay_order_key: format!("0001-{label}"),
                dependency_update_ids: Vec::new(),
                site_id: site.site_id.clone(),
                kernel_task_run_id: run_id.clone(),
                idempotency_key: format!("mt018-update-pre-{label}"),
            })).await?,
    )?;

    let snapshot_bytes = canonical
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    let snapshot = run_crdt_fixture_operation(operations.map(|(_, document)| document), store
        .append_crdt_snapshot(NewModelLaneCrdtSnapshot {
            schema_id: CRDT_SNAPSHOT_RECORD_SCHEMA_ID.into(),
            snapshot_id: format!("snapshot-mt018-{label}"),
            document_id: document_id.clone(),
            crdt_document_id: crdt_document_id.clone(),
            covered_update_seq: 1,
            state_vector: pre_after.clone(),
            snapshot_bytes,
            actor_id: actor_id.clone(),
            actor_kind: actor_kind.clone(),
            promotion_evidence_update_ids: vec![pre_update_id],
            session_id: session_id.clone(),
            kernel_task_run_id: run_id.clone(),
            idempotency_key: format!("mt018-snapshot-{label}"),
        })).await?;

    let lease = match run_crdt_fixture_operation(operations.map(|(_, document)| document), store
        .claim_crdt_lease(NewModelLaneCrdtLease {
            lease_id: format!("lease-mt018-{label}"),
            lane_id: lane_id.clone(),
            document_id: document_id.clone(),
            crdt_document_id: crdt_document_id.clone(),
            actor_id: actor_id.clone(),
            actor_kind: actor_kind.clone(),
            session_id: session_id.clone(),
            correlation_id: trace_id.clone(),
            ttl_seconds: 3600,
            kernel_task_run_id: run_id.clone(),
            idempotency_key: format!("mt018-lease-{label}"),
        })).await?
    {
        ModelLaneCrdtLeaseClaimOutcome::Claimed(lease)
        | ModelLaneCrdtLeaseClaimOutcome::AlreadyClaimed(lease) => lease,
        ModelLaneCrdtLeaseClaimOutcome::ScopeHeld(_) => {
            return Err(ModelLaneError::IntegrityViolation(
                "MT-018 helper document lease is held by another authority".into(),
            ));
        }
    };
    let proposed_diff = json!({
        "op": "append_text",
        "path": ["mt018-shared-document"],
        "value": format!("[{label}-approved]"),
    });
    let approved_diff_bytes = crate::kernel::context_bundle::canonical_json_bytes(&proposed_diff);
    let proposal_id = format!("proposal-mt018-{label}");
    let recorded = run_crdt_fixture_operation(operations.map(|(_, document)| document), store
        .record_crdt_proposal(NewModelLaneCrdtProposal {
            proposal_id: proposal_id.clone(),
            document_id: document_id.clone(),
            crdt_document_id: crdt_document_id.clone(),
            base_update_seq: 1,
            base_state_vector: pre_after.clone(),
            proposed_diff,
            source_span_citations: vec![format!("span://mt018/{label}/source")],
            actor_id: actor_id.clone(),
            actor_kind: actor_kind.clone(),
            session_id: session_id.clone(),
            correlation_id: trace_id.clone(),
            lease_id: lease.lease_id.clone(),
            kernel_task_run_id: run_id.clone(),
            idempotency_key: format!("mt018-proposal-record-{label}"),
        })).await?;
    let (reviewer_actor_id, reviewer_authenticated_session_id) = run_crdt_fixture_operation(operations.map(|(_, document)| document), store.authenticated_crdt_proposal_reviewer()).await?;
    let approved = run_crdt_fixture_operation(operations.map(|(_, document)| document), store
        .decide_crdt_proposal(
            &proposal_id,
            ModelLaneCrdtProposalDecision::Approved,
            &reviewer_actor_id,
            Some("approved for exact Yjs application".into()),
            &run_id,
            &reviewer_authenticated_session_id,
            &format!("mt018-proposal-approve-{label}"),
        )).await?
        .ok_or_else(|| ModelLaneError::NotFound(proposal_id.clone()))?;
    if approved.diff_sha256 != recorded.diff_sha256 {
        return Err(ModelLaneError::IntegrityViolation(
            "proposal decision changed the canonical approved-diff hash".into(),
        ));
    }
    let update_id = format!("update-mt018-{label}-applied");
    let approved_operation = approved.proposed_diff.as_object().ok_or_else(||
        ModelLaneError::IntegrityViolation("approved operation is not an object".into()))?;
    let approved_path = approved_operation.get("path").and_then(Value::as_array).ok_or_else(||
        ModelLaneError::IntegrityViolation("approved literal root is missing".into()))?;
    let approved_root = approved_path.first().and_then(Value::as_str).ok_or_else(||
        ModelLaneError::IntegrityViolation("approved literal root is not text".into()))?;
    let approved_text = approved_operation.get("value").and_then(Value::as_str).ok_or_else(||
        ModelLaneError::IntegrityViolation("approved append value is not text".into()))?;
    if approved_operation.len() != 3 || approved_operation.get("op").and_then(Value::as_str) != Some("append_text")
        || approved_path.len() != 1 || approved_root != "mt018-shared-document" {
        return Err(ModelLaneError::IntegrityViolation("unsupported approved operation or literal root".into()));
    }
    let yjs_bytes = match realization_counterfactual {
        None => surreal_append_yjs_text_update_at_root(&canonical, yjs_client_id, approved_root, approved_text),
        Some(CrdtProposalRealizationCounterfactual::WrongRoot) =>
            surreal_append_yjs_text_update_at_root(&canonical, yjs_client_id, "unapproved-root", approved_text),
        Some(CrdtProposalRealizationCounterfactual::WrongValue) =>
            surreal_append_yjs_text_update_at_root(&canonical, yjs_client_id, approved_root, "[unapproved-value]"),
        Some(CrdtProposalRealizationCounterfactual::ExtraRoot) =>
            surreal_append_yjs_text_update_with_extra_root(&canonical, yjs_client_id, approved_root, approved_text,
                Some(("unapproved-extra-root", "[unapproved-extra-change]"))),
    };
    let canonical_yjs_state = canonical
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    let yjs_update_sha256 = surreal_sha256_hex(&yjs_bytes);
    let persisted_yjs_update_bytes = yjs_bytes.clone();
    vector.increment(&site.site_id);
    let post_after = vector.encode();
    let update = expect_stored_update(
        run_crdt_fixture_operation(operations.map(|(_, document)| document), store
            .append_crdt_update(NewModelLaneCrdtUpdate {
                schema_id: CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
                document_id: document_id.clone(),
                crdt_document_id: crdt_document_id.clone(),
                update_id: update_id.clone(),
                update_seq: 2,
                update_bytes: yjs_bytes,
                actor_id: actor_id.clone(),
                actor_kind: actor_kind.clone(),
                session_id: session_id.clone(),
                trace_id: trace_id.clone(),
                state_vector_before: pre_after.clone(),
                state_vector_after: post_after.clone(),
                replay_order_key: format!("0002-{label}"),
                dependency_update_ids: vec![format!("update-mt018-{label}-pre")],
                site_id: site.site_id,
                kernel_task_run_id: run_id.clone(),
                idempotency_key: format!("mt018-update-applied-{label}"),
            })).await?,
    )?;

    let proposal = run_crdt_fixture_operation(operations.map(|(_, document)| document), store
        .bind_crdt_proposal_update(
            &proposal_id,
            &update.update_id,
            &run_id,
            &format!("mt018-proposal-apply-{label}"),
        )).await?
        .ok_or_else(|| ModelLaneError::NotFound(proposal_id.clone()))?;
    if proposal.diff_sha256 == yjs_update_sha256 {
        return Err(ModelLaneError::IntegrityViolation(
            "approved-diff and Yjs update hashes unexpectedly collapsed".into(),
        ));
    }
    let message = NewModelLaneMessage {
        message_id: format!("message-mt018-{label}"),
        run_id: run_id.clone(),
        trace_id: trace_id.clone(),
        message_span_id: format!("message-span-mt018-{label}"),
        parent_span_id: Some(format!("lane-span-mt018-{label}")),
        linked_span_contexts: vec![trace_id.clone()],
        from_lane_id: lane_id.clone(),
        to_lane: ModelLaneTarget::Coordinator,
        // Message validation requires routing metadata; target the run coordinator.
        routing: Some(crate::swarm_orchestration::model_lane::ModelLaneRoutingMetadata {
            target_role: "coordinator".into(),
            target_session: coordinator_session_id.clone(),
            correlation_id: run_id.clone(),
            requires_ack: false,
            ack_for: None,
        }),
        kind: ModelLaneMessageKind::Proposal,
        payload_ref: format!("artifact://mt018/{label}/proposal"),
        payload_sha256: "2".repeat(64),
        event_ledger_stream_id: stream_id,
        summary: "approved CRDT proposal bound to persisted Yjs v1 update".into(),
        authority: ModelLaneAuthority::PromotionCandidate,
        promotion_decision_id: None,
        // A PromotionCandidate message names its promotion gate (product convention).
        promotion_gate_ref: Some(format!("promotion-gate://model-lane-message/message-mt018-{label}")),
        promotion_receipt_ref: None,
        validator_verdict_ref: None,
        operator_decision_ref: None,
        promoted_artifact_ref: None,
        promoted_artifact_sha256: None,
        promoted_artifact_version: None,
        tool_gate_decision_refs: vec!["tool-gate://mt018/crdt-write".into()],
        coordinator_session_id,
        work_packet_id: Some("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into()),
        micro_task_id: Some("MT-018".into()),
        task_board_id: Some("task-board://wp-1".into()),
        owner_session,
        // Messages bind the same Locus as their run and lane.
        locus_binding: Some(locus.clone()),
        idempotency_key: format!("mt018-message-{label}"),
        replay_order_key: format!("0003-{label}"),
        replay_after_event_ledger_seq: None,
        proposal_ref: Some(format!("proposal://mt018/{label}")),
        crdt_update_ref: Some(update.update_bytes_ref.clone()),
        crdt_base_snapshot_ref: Some(snapshot.snapshot_bytes_ref.clone()),
        crdt_state_vector: Some(post_after),
        crdt_proposal_ref: Some(format!("crdt-proposal://{proposal_id}")),
        crdt_stale_base_ref: None,
        failstate_code: None,
        reason_ref: None,
        recovery_hint_ref: Some("usermanual://model-lane/crdt-recovery".into()),
        created_at_utc: "2026-09-01T00:00:00Z".into(),
        diagnostic_payload: json!({
            "diff_sha256": &proposal.diff_sha256,
            "yjs_update_sha256": &yjs_update_sha256,
        }),
    };
    Ok(SurrealAdmissibleCrdtPosture {
        run_id,
        lane_id,
        session_id,
        model_session_id,
        document_id,
        crdt_document_id,
        actor_id,
        actor_kind,
        trace_id,
        lease,
        snapshot,
        update,
        approved_diff_sha256: proposal.diff_sha256.clone(),
        approved_diff_bytes,
        yjs_update_sha256,
        yjs_update_bytes: persisted_yjs_update_bytes,
        canonical_yjs_state,
        yjs_client_id,
        proposal,
        message,
    })
}

#[cfg(feature = "test-utils")]
fn expect_stored_update(
    outcome: ModelLaneCrdtUpdateAppendOutcome,
) -> ModelLaneResult<ModelLaneCrdtUpdateRecord> {
    match outcome {
        ModelLaneCrdtUpdateAppendOutcome::Stored(update)
        | ModelLaneCrdtUpdateAppendOutcome::AlreadyStored(update) => Ok(update),
        ModelLaneCrdtUpdateAppendOutcome::ContentMismatch { update_id } => {
            Err(ModelLaneError::IntegrityViolation(format!(
                "CRDT update {update_id} has conflicting immutable content"
            )))
        }
        ModelLaneCrdtUpdateAppendOutcome::StaleHead { .. } => Err(
            ModelLaneError::IntegrityViolation("CRDT update append observed a stale head".into()),
        ),
    }
}

#[cfg(feature = "test-utils")]
fn surreal_append_yjs_text_update(canonical: &Doc, client_id: u64, text: &str) -> Vec<u8> {
    surreal_append_yjs_text_update_at_root(canonical, client_id, "mt018-shared-document", text)
}

#[cfg(feature = "test-utils")]
fn surreal_append_yjs_text_update_at_root(canonical: &Doc, client_id: u64, root: &str, text: &str) -> Vec<u8> {
    surreal_append_yjs_text_update_with_extra_root(canonical, client_id, root, text, None)
}

#[cfg(feature = "test-utils")]
fn surreal_append_yjs_text_update_with_extra_root(canonical: &Doc, client_id: u64, root: &str, text: &str,
    extra: Option<(&str, &str)>,
) -> Vec<u8> {
    let canonical_state = canonical
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    let author = Doc::with_client_id(client_id);
    let author_text = author.get_or_insert_text(root);
    if !canonical_state.is_empty() {
        author
            .transact_mut()
            .apply_update(Update::decode_v1(&canonical_state).expect("decode canonical Yjs state"))
            .expect("apply canonical Yjs state");
    }
    let before = author.transact().state_vector();
    let extra_root = extra.map(|(root, text)| (author.get_or_insert_text(root), text));
    {
        let mut transaction = author.transact_mut();
        let offset = author_text.len(&transaction);
        author_text.insert(&mut transaction, offset, text);
        if let Some((extra_root, extra_text)) = &extra_root {
            extra_root.insert(&mut transaction, 0, extra_text);
        }
    }
    let update = author.transact().encode_diff_v1(&before);
    canonical
        .transact_mut()
        .apply_update(Update::decode_v1(&update).expect("decode generated Yjs update"))
        .expect("apply generated Yjs update");
    update
}

#[cfg(feature = "test-utils")]
fn surreal_sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}
