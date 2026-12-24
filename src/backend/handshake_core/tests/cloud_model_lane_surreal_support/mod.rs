use std::future::Future;
use std::sync::Arc;

#[path = "../account_session_support/mod.rs"]
pub mod account_session_support;

use account_session_support::{AccountFixture, OwnerSession};
use handshake_core::api::workspaces;
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::storage::surreal::resource_authority::{
    AuthorizationRequest, ResourceAction, ResourceKind,
};
use handshake_core::storage::surreal::{bootstrap_production_schemas, SurrealDatabase, SurrealStorage};
use handshake_core::swarm_orchestration::model_lane::{
    CloudExportDelegation, LaunchAuthority, ModelLaneCloudConsentReceiptStatus,
    ModelLaneCloudConsentScope, ModelLaneCloudExportPosture, ModelLaneCloudProjectionPlanStatus,
    ModelLaneCloudRetentionPolicy, ModelLaneKind, ModelLaneLocusBinding, ModelLaneProviderKind,
    ModelLaneRecoveryState, ModelLaneResult, ModelLaneStatus, ModelLaneStore, NewModelLane,
    NewModelLaneCloudConsentReceipt, NewModelLaneCloudProjectionPlan, RuntimeBinding,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, AccountBoundAuthority, ActorPrincipalId, AuthenticatedSessionRef,
    ExactResourceScopeAttribution, OwnerAccountId, ResourceAccessContext, ResourceScope,
    WorkspaceScopeRef,
};
use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
use handshake_core::test_harness::surreal_test_store_support::IsolatedSurrealTestStore;
use handshake_core::AccountBootstrapState;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const WP_ID: &str = "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1";
pub const MT_ID: &str = "MT-006";
const TASK_BOARD_ID: &str = "task-board://wp-1";
const OWNER: &str = "KERNEL_BUILDER-MT006";
const MANUAL: &str = "usermanual://model-lane-cloud-projection-consent#launch";

/// One authenticated record-user context: an exact five-field scope built from a real
/// account/principal/session/access space and a workspace created through `POST /workspaces`,
/// registered ACTIVE on the storage's own lifecycle, plus Workspace Create and Update operations
/// that re-authorize the session and install the task-local record-user scope per call.
pub struct CloudContext {
    pub scope: ResourceScope,
    pub store: ModelLaneStore,
    create: AuthenticatedModelLaneTestOperation,
    update: AuthenticatedModelLaneTestOperation,
    capabilities: Arc<CapabilityRegistry>,
}

impl CloudContext {
    /// Workspace Create / fs.write: ProjectionPlan, ConsentReceipt, cloud lane, denial publication.
    pub async fn as_create<T>(
        &self,
        operation: impl Future<Output = ModelLaneResult<T>>,
    ) -> ModelLaneResult<T> {
        self.create
            .run_with_configured_registry(self.capabilities.clone(), operation)
            .await
    }

    /// Workspace Update / fs.write: CloudConsentRevocation.
    pub async fn as_update<T>(
        &self,
        operation: impl Future<Output = ModelLaneResult<T>>,
    ) -> ModelLaneResult<T> {
        self.update
            .run_with_configured_registry(self.capabilities.clone(), operation)
            .await
    }
}

pub struct Harness {
    pub storage: SurrealStorage,
    pub capabilities: Arc<CapabilityRegistry>,
    pub bootstrap: AccountBootstrapState,
    pub ctx: CloudContext,
    pub store: ModelLaneStore,
    pub scope: ResourceScope,
    isolated: IsolatedSurrealTestStore,
    /// Last: dropping it restores the binding env and releases `NATIVE_BINDING_ENV_LOCK`.
    pub account: AccountFixture,
}

impl Harness {
    pub async fn create(slug: &str) -> Self {
        let isolated = IsolatedSurrealTestStore::create()
            .await
            .expect("allocate isolated bootstrapped MT-006 SurrealDB scope");
        let storage = isolated.storage().clone();
        // Production composition: Model Lane schema, then Cloud Model Lane schema
        // (install_production_module_schemas), before any account or business write.
        bootstrap_production_schemas(&storage)
            .await
            .expect("bootstrap canonical production schemas");
        let account = AccountFixture::install(&storage).await;
        let capabilities = Arc::new(CapabilityRegistry::new());
        let bootstrap = AccountBootstrapState::new(
            Arc::new(SurrealDatabase::new(storage.clone())),
            storage.clone(),
            capabilities.clone(),
        );
        let ctx = context_for(&storage, &bootstrap, &capabilities, &account.owner, slug).await;
        let (store, scope) = (ctx.store.clone(), ctx.scope.clone());
        Self {
            storage,
            capabilities,
            bootstrap,
            ctx,
            store,
            scope,
            isolated,
            account,
        }
    }

    pub async fn as_create<T>(
        &self,
        operation: impl Future<Output = ModelLaneResult<T>>,
    ) -> ModelLaneResult<T> {
        self.ctx.as_create(operation).await
    }

    pub async fn as_update<T>(
        &self,
        operation: impl Future<Output = ModelLaneResult<T>>,
    ) -> ModelLaneResult<T> {
        self.ctx.as_update(operation).await
    }

    /// Context switch: the same authenticated Owner in a second owned workspace.
    pub async fn switched_context(&self, slug: &str) -> CloudContext {
        context_for(
            &self.storage,
            &self.bootstrap,
            &self.capabilities,
            &self.account.owner,
            slug,
        )
        .await
    }

    /// A second account bound to the already-installed native binding. Never call
    /// `AccountFixture::install` again in one test: the binding lock is already held.
    pub async fn second_account_context(&self, slug: &str) -> CloudContext {
        let owner = OwnerSession::provision(&self.storage, self.account.binding_token()).await;
        context_for(&self.storage, &self.bootstrap, &self.capabilities, &owner, slug).await
    }

    pub async fn close(self) {
        let Self {
            storage,
            capabilities,
            bootstrap,
            ctx,
            store,
            scope,
            isolated,
            account,
        } = self;
        drop((storage, capabilities, bootstrap, ctx, store, scope));
        isolated
            .shutdown_and_cleanup()
            .await
            .expect("close and remove isolated MT-006 SurrealDB scope");
        drop(account);
    }
}

async fn context_for(
    storage: &SurrealStorage,
    bootstrap: &AccountBootstrapState,
    capabilities: &Arc<CapabilityRegistry>,
    owner: &OwnerSession,
    slug: &str,
) -> CloudContext {
    let workspace_id = create_workspace(bootstrap, owner, slug).await;
    let scope = ResourceScope::new(
        OwnerAccountId::from_uuid(Uuid::parse_str(&owner.account_id).expect("owner UUID")),
        ActorPrincipalId::from_uuid(Uuid::parse_str(&owner.principal_id).expect("principal UUID")),
    )
    .with_session(AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&owner.session_id).expect("session UUID"),
    ))
    .with_access_space(AccessSpaceRef::from_uuid(
        Uuid::parse_str(&owner.access_space_id).expect("access space UUID"),
    ))
    .with_workspace(WorkspaceScopeRef::new(workspace_id.clone()).expect("created workspace"));
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
        .expect("MT-006 harness requires an exact five-field scope");
    let lifecycle = storage.resource_access_lifecycle();
    lifecycle
        .register_active(exact.clone())
        .expect("register active MT-006 resource context");
    let store = ModelLaneStore::new_surreal_cloud_authority_only(
        ResourceAccessContext::for_account_with_lifecycle(scope.clone(), lifecycle),
        storage.clone(),
    )
    .await
    .expect("bootstrap MT-006 SurrealDB authority schema");
    let channel = hex::encode(Sha256::digest(owner.channel_binding_token.as_bytes()));
    let request = |action: ResourceAction, capability: &str| AuthorizationRequest {
        session_token: owner.session_token.clone(),
        channel_binding_hash: Some(channel.clone()),
        capability_id: capability.to_owned(),
        resource_kind: ResourceKind::Workspace,
        external_resource_id: workspace_id.clone(),
        action,
    };
    let create = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        request(ResourceAction::Create, "fs.write"),
        exact.clone(),
    )
    .await
    .expect("authorize Workspace Create");
    let update = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        request(ResourceAction::Update, "fs.write"),
        exact,
    )
    .await
    .expect("authorize Workspace Update");
    // Same post-authorization reconcile as the navigation/context-bundle fixtures; on an
    // already-production store it returns at the production report and reinstalls no module schema.
    bootstrap_production_schemas(storage)
        .await
        .expect("administratively reconcile fixture metadata before business operations");
    CloudContext {
        scope,
        store,
        create,
        update,
        capabilities: capabilities.clone(),
    }
}

async fn create_workspace(
    bootstrap: &AccountBootstrapState,
    owner: &OwnerSession,
    slug: &str,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind MT-006 workspace listener");
    let addr = listener.local_addr().expect("workspace listener addr");
    let app = workspaces::bootstrap_routes(bootstrap.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("workspace route server");
    });
    let response = owner
        .apply(reqwest::Client::new().post(format!("http://{addr}/workspaces")))
        .json(&json!({ "name": format!("mt006-{slug}") }))
        .send()
        .await
        .expect("POST /workspaces");
    let status = response.status();
    let body: serde_json::Value = response.json().await.expect("workspace JSON");
    server.abort();
    let _ = server.await;
    assert_eq!(
        status,
        reqwest::StatusCode::CREATED,
        "owner workspace create: {body}"
    );
    body["id"].as_str().expect("workspace id").to_owned()
}

pub fn exact_scope(slug: &str) -> ResourceScope {
    ResourceScope::new(OwnerAccountId::mint(), ActorPrincipalId::mint())
        .with_session(AuthenticatedSessionRef::mint())
        .with_access_space(AccessSpaceRef::mint())
        .with_workspace(
            WorkspaceScopeRef::new(format!("workspace-mt006-{slug}"))
                .expect("nonblank workspace scope"),
        )
}

pub fn valid_window() -> (String, String) {
    let now = chrono::Utc::now();
    (
        (now - chrono::Duration::minutes(5)).to_rfc3339(),
        (now + chrono::Duration::hours(12)).to_rfc3339(),
    )
}

pub fn expired_window() -> (String, String) {
    let now = chrono::Utc::now();
    (
        (now - chrono::Duration::hours(24)).to_rfc3339(),
        (now - chrono::Duration::hours(12)).to_rfc3339(),
    )
}

pub fn projection(
    run_id: &str,
    lane_id: &str,
    scope: &ResourceScope,
) -> NewModelLaneCloudProjectionPlan {
    NewModelLaneCloudProjectionPlan {
        projection_plan_id: projection_id(run_id, lane_id),
        run_id: run_id.into(),
        trace_id: format!("trace-{run_id}"),
        lane_id: Some(lane_id.into()),
        model_session_id: Some(model_session_id(lane_id)),
        provider_kind: Some("openai".into()),
        requested_model_id: Some(model_id()),
        scope_hash: sha('a'),
        source_artifact_refs: vec![format!("artifact-store://mt006/{run_id}/context.json")],
        payload_artifact_ref: format!("artifact-store://mt006/{run_id}/payload.json"),
        payload_sha256: sha('b'),
        redaction_policy_ref: "redaction-policy://mt006/cloud-safe".into(),
        redaction_summary: "local-only secrets excluded".into(),
        retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
        export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
        provider_profile_ref: "provider-profile://mt006/openai".into(),
        fan_out_targets: vec!["provider://openai/byok".into()],
        export_delegation: CloudExportDelegation {
            audience_refs: vec!["provider://openai/byok".into()],
            source_scope: AccountBoundAuthority::from_scope(scope),
            authorization_receipt_ref: None,
        },
        consent_scope: ModelLaneCloudConsentScope::SingleLane,
        target_bindings: vec![],
        status: ModelLaneCloudProjectionPlanStatus::Active,
        event_ledger_stream_id: stream_id(run_id),
        work_packet_id: WP_ID.into(),
        micro_task_id: MT_ID.into(),
        task_board_id: TASK_BOARD_ID.into(),
        owner_session: OWNER.into(),
        idempotency_key: format!("idem-projection-{run_id}-{lane_id}"),
        created_at_utc: "2026-08-30T12:00:00Z".into(),
        user_manual_behavior_ref: MANUAL.into(),
        diagnostic_payload: json!({"storage_authority": "embedded_surrealdb"}),
    }
}

pub fn receipt(
    run_id: &str,
    lane_id: &str,
    projection_hash: &str,
    scope: &ResourceScope,
    valid_from: &str,
    valid_until: &str,
) -> NewModelLaneCloudConsentReceipt {
    NewModelLaneCloudConsentReceipt {
        consent_receipt_id: receipt_id(run_id, lane_id),
        projection_plan_id: projection_id(run_id, lane_id),
        projection_plan_hash: projection_hash.into(),
        run_id: run_id.into(),
        trace_id: format!("trace-{run_id}"),
        lane_id: Some(lane_id.into()),
        model_session_id: Some(model_session_id(lane_id)),
        provider_kind: Some("openai".into()),
        requested_model_id: Some(model_id()),
        scope_hash: sha('a'),
        consent_scope: ModelLaneCloudConsentScope::SingleLane,
        target_bindings: vec![],
        retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
        export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
        fan_out_targets: vec!["provider://openai/byok".into()],
        approved: true,
        approver: AccountBoundAuthority::from_scope(scope),
        approved_by_ref: "operator-action://mt006/proof-approval".into(),
        approved_at_utc: "2026-08-30T12:00:01Z".into(),
        valid_from_utc: valid_from.into(),
        valid_until_utc: valid_until.into(),
        revoked_at_utc: None,
        revocation_ref: None,
        revocation_input_hash: None,
        status: ModelLaneCloudConsentReceiptStatus::Approved,
        event_ledger_stream_id: stream_id(run_id),
        work_packet_id: WP_ID.into(),
        micro_task_id: MT_ID.into(),
        task_board_id: TASK_BOARD_ID.into(),
        owner_session: OWNER.into(),
        idempotency_key: format!("idem-consent-{run_id}-{lane_id}"),
        created_at_utc: "2026-08-30T12:00:02Z".into(),
        user_manual_behavior_ref: MANUAL.into(),
        diagnostic_payload: json!({"provider_call_attempted": false}),
    }
}

pub fn cloud_lane(run_id: &str, lane_id: &str) -> NewModelLane {
    NewModelLane {
        engine_profile: None,
        lane_id: lane_id.into(),
        run_id: run_id.into(),
        trace_id: format!("trace-{run_id}"),
        lane_span_id: format!("span-{lane_id}"),
        event_ledger_stream_id: stream_id(run_id),
        kind: ModelLaneKind::CloudModel,
        role: "cloud-review-lane".into(),
        backend: "cloud_lane_openai".into(),
        model_id: Some(model_id()),
        session_id: format!("session-{lane_id}"),
        model_session_id: model_session_id(lane_id),
        adapter_id: "openai_byok".into(),
        runtime_binding: RuntimeBinding::Cloud,
        launch_authority: LaunchAuthority::CloudLane,
        provider_kind: ModelLaneProviderKind::OpenAi,
        capability_token_ids: vec!["capability://dexterity/cloud-generate".into()],
        effective_capability_snapshot_ref: Some(format!("capability-snapshot://{lane_id}")),
        capability_negotiation_ref: Some(format!("capability-negotiation://{lane_id}")),
        provider_feature_profile_ref: Some("provider-profile://mt006/openai".into()),
        requested_execution_policy_ref: Some(format!("execution-policy://requested/{lane_id}")),
        effective_execution_policy_ref: Some(format!("execution-policy://effective/{lane_id}")),
        projection_plan_ref: Some(projection_id(run_id, lane_id)),
        consent_receipt_ref: Some(receipt_id(run_id, lane_id)),
        tool_gate_decision_refs: vec!["toolgate://mt006/cloud-read-context".into()],
        status: ModelLaneStatus::Ready,
        recovery_state: ModelLaneRecoveryState::Restartable,
        heartbeat_at_utc: Some("2026-08-30T12:01:00Z".into()),
        lease_expires_at_utc: Some("2026-08-30T12:10:00Z".into()),
        reclaim_after_utc: Some("2026-08-30T12:11:00Z".into()),
        restart_generation: 0,
        cancellation_ref: Some(format!("cancel-token://{lane_id}")),
        reclaim_policy_ref: Some("reclaim-policy://mt006/cloud".into()),
        terminal_status_mapping_ref: Some("terminal-status://mt006/cloud".into()),
        process_ownership_ref: Some(format!("process-ledger://{lane_id}")),
        no_os_process_reason_ref: None,
        backpressure_ref: None,
        loop_counter_ref: Some("loop-counter://mt006".into()),
        last_runtime_status_ref: Some("runtime-status://cloud-ready".into()),
        last_recovery_event_ref: None,
        failstate_code: None,
        startup_failure_ref: None,
        reason_ref: None,
        recovery_hint_ref: Some("usermanual://model-lane-cloud-projection-consent#recovery".into()),
        work_packet_id: Some(WP_ID.into()),
        micro_task_id: Some(MT_ID.into()),
        task_board_id: Some(TASK_BOARD_ID.into()),
        owner_session: OWNER.into(),
        locus_binding: Some(ModelLaneLocusBinding {
            work_packet_id: WP_ID.into(),
            micro_task_id: MT_ID.into(),
            task_board_id: Some(TASK_BOARD_ID.into()),
            coordinator_session_id: format!("coordinator-session-{run_id}"),
            session_id: format!("session-{lane_id}"),
            model_session_id: model_session_id(lane_id),
            owner_session: OWNER.into(),
            locus_binding_ref: format!("locus://wp1/mt006/{run_id}/{lane_id}"),
        }),
    }
}

fn projection_id(run_id: &str, lane_id: &str) -> String {
    format!("cloud-projection-plan://{run_id}/{lane_id}")
}

fn receipt_id(run_id: &str, lane_id: &str) -> String {
    format!("cloud-consent-receipt://{run_id}/{lane_id}")
}

fn model_session_id(lane_id: &str) -> String {
    format!("model-session-{lane_id}")
}

fn stream_id(run_id: &str) -> String {
    format!("mlane-stream-{run_id}")
}

fn model_id() -> String {
    "model://dexterity/byok_cloud/gpt-4o-mini".into()
}

fn sha(ch: char) -> String {
    std::iter::repeat(ch).take(64).collect()
}
