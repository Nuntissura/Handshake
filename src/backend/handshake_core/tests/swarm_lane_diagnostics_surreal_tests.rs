#[cfg(all(feature = "runtime-full", feature = "duckdb-flight-recorder"))]
mod large_stack_support;
mod surreal_test_store_support;

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use handshake_core::api::{authority, stage, workspaces};
use handshake_core::api::account_scope::ProductLocalResourceScope;
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::flight_recorder::{EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError};
use handshake_core::diagnostics::{DiagFilter, Diagnostic, DiagnosticsStore, ProblemGroup};
use handshake_core::llm::DisabledLlmClient;
use handshake_core::process_ledger::{acquire_embedded_runtime_instance_lease, EmbeddedRuntimeInstanceLease};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::storage::Database;
use handshake_core::storage::surreal::SurrealDatabase;
use handshake_core::storage::surreal::resource_authority::{
    AuthorizationRequest, ResourceAction, ResourceKind,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceScope, WorkspaceScopeRef,
};
use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
use handshake_core::swarm_orchestration::model_lane::{
    ModelLaneDiagnosticsProjection, ModelLaneError, ModelLaneStore,
    NewModelLane, NewModelLaneContextBundleArtifactBinding, NewModelLaneMessage, NewModelLaneRun,
};
use handshake_core::{AccountBootstrapState, AppState};
use futures::FutureExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

use surreal_test_store_support::IsolatedSurrealTestStore;

static NATIVE_BINDING: Mutex<()> = Mutex::new(());
const RECEIPT_LIMIT: usize = 256;

struct UnavailableAncillaryServices;

#[async_trait::async_trait]
impl FlightRecorder for UnavailableAncillaryServices {
    async fn record_event(&self, _: FlightRecorderEvent) -> Result<(), RecorderError> {
        Err(RecorderError::SinkError("ancillary recorder unavailable in canonical diagnostics proof".into()))
    }
    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        Err(RecorderError::SinkError("ancillary recorder unavailable in canonical diagnostics proof".into()))
    }
    async fn list_events(&self, _: EventFilter) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Err(RecorderError::SinkError("ancillary recorder unavailable in canonical diagnostics proof".into()))
    }
}

#[async_trait::async_trait]
impl DiagnosticsStore for UnavailableAncillaryServices {
    async fn record_diagnostic(&self, _: Diagnostic) -> Result<(), handshake_core::storage::StorageError> {
        Err(ancillary_unavailable())
    }
    async fn list_problems(&self, _: DiagFilter) -> Result<Vec<ProblemGroup>, handshake_core::storage::StorageError> {
        Err(ancillary_unavailable())
    }
    async fn get_diagnostic(&self, _: Uuid) -> Result<Diagnostic, handshake_core::storage::StorageError> {
        Err(ancillary_unavailable())
    }
    async fn list_diagnostics(&self, _: DiagFilter) -> Result<Vec<Diagnostic>, handshake_core::storage::StorageError> {
        Err(ancillary_unavailable())
    }
}

fn ancillary_unavailable() -> handshake_core::storage::StorageError {
    handshake_core::storage::StorageError::Database("ancillary diagnostic store unavailable".into())
}

struct NativeChannel {
    _lock: MutexGuard<'static, ()>,
    _directory: tempfile::TempDir,
    previous: Option<std::ffi::OsString>,
    token: String,
}

impl NativeChannel {
    fn create(root: &Path) -> Self {
        let lock = NATIVE_BINDING.lock().unwrap_or_else(|error| error.into_inner());
        let directory = tempfile::tempdir_in(root).expect("own native channel below proof artifacts");
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let path = directory.path().join("native-binding.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&stage::current_process_native_session_binding(&token))
                .expect("serialize actual process and birth identity"),
        )
        .expect("write owned native binding");
        let previous = std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE");
        std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &path);
        Self { _lock: lock, _directory: directory, previous, token }
    }
}

impl Drop for NativeChannel {
    fn drop(&mut self) {
        if let Some(previous) = &self.previous {
            std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", previous);
        } else {
            std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE");
        }
    }
}

struct AuthenticatedWorkspace {
    session_token: String,
    workspace_id: String,
    scope: Option<ResourceScope>,
}

type PanicPayload = Box<dyn std::any::Any + Send>;

struct CleanupFailure {
    stage: &'static str,
    cause: PanicPayload,
}

struct CleanupReport {
    failures: Vec<CleanupFailure>,
    unresolved_vault: Option<AuthenticatedWorkspace>,
}

struct DiagnosticsFailure {
    primary: Option<PanicPayload>,
    cleanup: CleanupReport,
}

struct DiagnosticsFixture {
    isolated: IsolatedSurrealTestStore,
    bootstrap: Option<AccountBootstrapState>,
    database: Option<Arc<dyn Database>>,
    capabilities: Arc<CapabilityRegistry>,
    native_channel: Option<NativeChannel>,
    authenticated: Option<AuthenticatedWorkspace>,
    published_router: Option<Router>,
    runtime_lease: Option<EmbeddedRuntimeInstanceLease>,
}

impl DiagnosticsFixture {
    async fn create() -> Self {
        let isolated = IsolatedSurrealTestStore::create().await.expect("own canonical diagnostics store");
        let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(isolated.storage().clone()));
        let capabilities = Arc::new(CapabilityRegistry::new());
        capabilities.profile_by_id("Operator").expect("loaded canonical Operator profile");
        let bootstrap = AccountBootstrapState::new(
            database.clone(), isolated.storage().clone(), capabilities.clone(),
        );
        Self {
            isolated, bootstrap: Some(bootstrap), database: Some(database), capabilities,
            native_channel: None, authenticated: None, published_router: None, runtime_lease: None,
        }
    }

    fn router(&self) -> (Router, tokio::sync::mpsc::Receiver<authority::WorkspaceActivationRequest>) {
        let state = self.bootstrap.as_ref().expect("open bootstrap authority").clone();
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        (
            authority::bootstrap_routes(state.clone(), sender)
                .merge(workspaces::bootstrap_routes(state)),
            receiver,
        )
    }

    async fn authenticate_workspace(&mut self) {
        assert!(self.authenticated.is_none(), "retain one explicit session owner");
        let root = surreal_test_store_support::canonical_artifacts_root_for_proof()
            .expect("verified canonical artifact root")
            .join("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1")
            .join("MT-008")
            .join("diagnostics");
        std::fs::create_dir_all(&root).expect("create owned diagnostics proof directory");
        self.native_channel = Some(NativeChannel::create(&root));
        let channel = self.native_channel.as_ref().expect("owned channel").token.clone();
        let (router, activation) = self.router();
        let credentials = json!({
            "account_name": "Synthetic isolated diagnostics operator",
            "password": "Synthetic isolated diagnostics password without external access",
        });
        let status = router_json(&router, "GET", "/authority/setup", &channel, None, Value::Null).await;
        assert_eq!(status.0, StatusCode::OK, "public setup status");
        if status.1["setup_required"].as_bool().expect("typed setup status") {
            // The explicit opt-in of a new first owner. Without it no login may read the diagnostics.
            let mut opted_in = credentials.clone();
            opted_in["diagnostics_read"] = json!({"enabled": true, "request_id": Uuid::now_v7()});
            let setup = router_json(&router, "POST", "/authority/setup", &channel, None, opted_in).await;
            assert_eq!(setup.0, StatusCode::OK, "public owner setup");
            assert_eq!(setup.1["setup_required"], false);
        }
        let login = router_json(&router, "POST", "/authority/login", &channel, None, credentials).await;
        assert_eq!(login.0, StatusCode::OK, "public password login");
        let session = router_json(&router, "POST", "/authority/session", &channel, None, json!({
            "account_id": string(&login.1, "account_id"),
            "principal_id": string(&login.1, "principal_id"),
            "access_space_id": string(&login.1, "access_space_id"),
            "authentication_token": string(&login.1, "token"),
        })).await;
        assert_eq!(session.0, StatusCode::OK, "public durable session and native vault exchange");
        let token = string(&session.1, "session_token").to_owned();
        self.authenticated = Some(AuthenticatedWorkspace {
            session_token: token.clone(), workspace_id: String::new(), scope: None,
        });
        for field in ["account_id", "principal_id", "access_space_id"] {
            assert_eq!(string(&session.1, field), string(&login.1, field));
        }
        let scope = ResourceScope::new(
            OwnerAccountId::from_uuid(uuid_field(&session.1, "account_id")),
            ActorPrincipalId::from_uuid(uuid_field(&session.1, "principal_id")),
        )
        .with_session(AuthenticatedSessionRef::from_uuid(uuid_field(&session.1, "session_id")))
        .with_access_space(AccessSpaceRef::from_uuid(uuid_field(&session.1, "access_space_id")));
        let workspace = router_json(&router, "POST", "/workspaces", &channel, Some(&token),
            json!({"name": "Synthetic isolated diagnostics workspace",
                "diagnostics_read": {"enabled": true, "request_id": Uuid::now_v7()}})).await;
        assert_eq!(workspace.0, StatusCode::CREATED, "public atomic workspace/resource/Create grant producer");
        let workspace_id = string(&workspace.1, "id").to_owned();
        let authenticated = self.authenticated.as_mut().expect("session remains owned for cleanup");
        authenticated.scope = Some(scope.with_workspace(
            WorkspaceScopeRef::new(workspace_id.clone()).expect("actual workspace ID"),
        ));
        authenticated.workspace_id = workspace_id;
        drop(router);
        drop(activation);
        self.runtime_lease = Some(acquire_embedded_runtime_instance_lease(
            Uuid::now_v7(), format!("diagnostics-proof:{}", self.isolated.namespace()),
        ).expect("retain a genuine embedded runtime instance lease"));
        self.activate_router(self.app_state()).await;
    }

    async fn authorized_operation(
        &self,
        action: ResourceAction,
        capability_id: &str,
    ) -> AuthenticatedModelLaneTestOperation {
        let authenticated = self.authenticated.as_ref().expect("public session established");
        let scope = authenticated.scope.as_ref().expect("public workspace producer established");
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope)
            .expect("all five scope fields come from public responses");
        let channel = &self.native_channel.as_ref().expect("owned native binding").token;
        AuthenticatedModelLaneTestOperation::authorize_with_configured_registry(
            self.isolated.storage().clone(),
            AuthorizationRequest {
                session_token: authenticated.session_token.clone(),
                channel_binding_hash: Some(hex::encode(Sha256::digest(channel.as_bytes()))),
                capability_id: capability_id.to_owned(),
                resource_kind: ResourceKind::Workspace,
                external_resource_id: authenticated.workspace_id.clone(),
                action,
            },
            exact,
            self.capabilities.clone(),
        ).await.expect("canonical public workspace grant authorizes this operation")
    }

    fn model_lane_store(&self) -> ModelLaneStore {
        let scope = self.authenticated.as_ref().expect("public session")
            .scope.as_ref().expect("public workspace").clone();
        ModelLaneStore::new_scoped_with_lifecycle(
            self.isolated.storage().clone(), scope,
            self.isolated.storage().resource_access_lifecycle(),
        )
    }

    fn prepare_diagnostics_router(&self, state: AppState) -> Router {
        assert!(Arc::ptr_eq(&state.storage, self.database.as_ref().expect("same canonical database")));
        assert_eq!(state.surreal.resource_access_lifecycle(),
            self.isolated.storage().resource_access_lifecycle());
        let scope = self.authenticated.as_ref().expect("public session")
            .scope.as_ref().expect("public workspace");
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope)
            .expect("actual five-field public setup outputs");
        let host_selection = ProductLocalResourceScope::from_exact(exact)
            .expect("server selection from actual workspace producer");
        handshake_core::api::diagnostics::routes(state.clone())
            .merge(handshake_core::api::knowledge_documents::routes(state))
            .layer(axum::Extension(host_selection))
    }

    async fn create_document(&self) -> String {
        let authenticated = self.authenticated.as_ref().expect("genuine document creator");
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(
            authenticated.scope.as_ref().expect("actual workspace"),
        ).expect("complete original scope");
        let request = Request::builder().method("POST").uri("/knowledge/documents")
            .header("content-type", "application/json")
            .header("x-hsk-channel-binding-token", &self.native_channel.as_ref().expect("native channel").token)
            .header("x-hsk-session-token", &authenticated.session_token)
            .header("x-hsk-actor-id", exact.actor_principal_id.to_string())
            .header("x-hsk-actor-kind", "operator")
            .header("x-hsk-kernel-task-run-id", format!("diagnostics-document-{}", Uuid::now_v7()))
            .header("x-hsk-session-run-id", exact.authenticated_session_id.to_string())
            .body(Body::from(serde_json::to_vec(&json!({
                "workspace_id": authenticated.workspace_id,
                "title": format!("Diagnostics canonical CRDT {}", Uuid::now_v7()),
            })).expect("public document create body"))).expect("public document request");
        let response = self.diagnostics_router().oneshot(request).await.expect("public document creation route");
        assert_eq!(response.status(), StatusCode::OK, "genuine workspace Create must produce the document and its grants");
        let bytes = to_bytes(response.into_body(), 128 * 1024).await.expect("bounded document response");
        let body: Value = serde_json::from_slice(&bytes).expect("public document response JSON");
        string(&body["document"], "rich_document_id").to_owned()
    }

    async fn document_update_operation(&self, document_id: &str) -> AuthenticatedModelLaneTestOperation {
        let authenticated = self.authenticated.as_ref().expect("genuine document editor");
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(
            authenticated.scope.as_ref().expect("actual workspace"),
        ).expect("complete original scope");
        let channel = &self.native_channel.as_ref().expect("same native channel").token;
        AuthenticatedModelLaneTestOperation::authorize(self.isolated.storage().clone(), AuthorizationRequest {
            session_token: authenticated.session_token.clone(),
            channel_binding_hash: Some(hex::encode(Sha256::digest(channel.as_bytes()))),
            capability_id: "fs.write".into(), resource_kind: ResourceKind::RichDocument,
            external_resource_id: document_id.to_owned(), action: ResourceAction::Update,
        }, exact).await.expect("actual public-created document grants authorize original Update")
    }

    async fn account_events(&self, aggregate_type: &str, aggregate_id: &str) -> Vec<handshake_core::swarm_orchestration::model_lane::ModelLaneLedgerReceipt> {
        let operation = self.authorized_operation(ResourceAction::Read, "fs.read").await;
        let session = &self.authenticated.as_ref().expect("genuine account EventLedger reader").session_token;
        let channel = &self.native_channel.as_ref().expect("original native channel").token;
        let channel_hash = hex::encode(Sha256::digest(channel.as_bytes()));
        operation.run_source_read_with_configured_registry(self.capabilities.clone(), async {
            self.isolated.storage().test_account_ledger_receipts(
                session, &channel_hash, aggregate_type, aggregate_id,
            ).await.map_err(|error| ModelLaneError::IntegrityViolation(error.to_string()))
        }).await.expect("independent authenticated canonical source EventLedger readback")
    }

    fn diagnostics_router(&self) -> Router {
        self.published_router.as_ref().expect("genuine activation published this protected router").clone()
    }

    async fn activate_router(&mut self, state: AppState) {
        let prepared = self.prepare_diagnostics_router(state);
        let authenticated = self.authenticated.as_ref().expect("actual session for activation");
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(
            authenticated.scope.as_ref().expect("actual workspace for activation"),
        ).expect("complete public scope");
        let token = authenticated.session_token.clone();
        let workspace_id = authenticated.workspace_id.clone();
        let channel = self.native_channel.as_ref().expect("retained native binding").token.clone();
        let runtime = self.runtime_lease.as_ref().expect("retained real lease").descriptor().clone();
        let (router, mut receiver) = self.router();
        let operation_id = Uuid::now_v7();
        let request = router_json(&router, "POST", "/authority/session", &channel, Some(&token),
            json!({"operation_id": operation_id, "workspace_id": workspace_id}));
        let publication_slot = &mut self.published_router;
        let publication = async {
            let activation = receiver.recv().await.expect("public workspace activation request");
            assert_eq!(activation.scope().exact(), &exact);
            assert_eq!(activation.operation_id(), operation_id);
            activation.authorize_for_publication().await.expect("reauthorize actual activation publication");
            activation.acknowledge_with(&runtime, || {
                *publication_slot = Some(prepared);
                Ok(())
            }).await.expect("durable activation publishes the actual protected router");
        };
        let ((status, acknowledgement), ()) = tokio::time::timeout(
            std::time::Duration::from_secs(30), async { tokio::join!(request, publication) },
        ).await.expect("activation request and real router publication settle");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(acknowledgement["operation_id"], json!(operation_id));
        assert!(self.published_router.is_some());
    }

    fn app_state(&self) -> AppState {
        let recorder = Arc::new(UnavailableAncillaryServices);
        AppState {
            storage: self.database.as_ref().expect("same canonical database").clone(),
            surreal: self.isolated.storage().clone(),
            flight_recorder: recorder.clone(),
            diagnostics: recorder.clone(),
            llm_client: Arc::new(DisabledLlmClient::new_recorded(
                "diagnostics-no-inference".to_owned(),
                "diagnostics inspection does not invoke a model".to_owned(), recorder,
            )),
            capability_registry: self.capabilities.clone(),
            session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
        }
    }

    async fn public_diagnostics(&self, router: &Router, run_id: Option<&str>) -> (StatusCode, Value) {
        let path = match run_id {
            Some(run_id) => format!("/swarm/model-lanes/diagnostics/{run_id}"),
            None => "/swarm/model-lanes/diagnostics/latest".to_owned(),
        };
        router_json(router, "GET", &path,
            &self.native_channel.as_ref().expect("owned channel").token,
            Some(&self.authenticated.as_ref().expect("genuine session").session_token),
            Value::Null,
        ).await
    }

    async fn logout(&mut self) {
        if let Some(authenticated) = self.authenticated.as_ref() {
            let channel = &self.native_channel.as_ref().expect("native binding outlives vault cleanup").token;
            let (router, activation) = self.router();
            let response = router_json(&router, "POST", "/authority/logout", channel,
                Some(&authenticated.session_token), Value::Null).await;
            assert_eq!(response.0, StatusCode::OK, "public logout revokes session and removes its vault credential");
            drop(router);
            drop(activation);
            self.authenticated.take();
        }
        self.native_channel.take();
    }

    async fn reopen(&mut self) {
        let authenticated = self.authenticated.as_ref().expect("retain genuine session across reopen");
        let expected_scope = authenticated.scope.clone();
        let expected_workspace = authenticated.workspace_id.clone();
        let namespace = self.isolated.namespace().to_owned();
        let database_name = self.isolated.database().to_owned();
        let path = self.isolated.store_path().to_owned();
        drop(self.published_router.take());
        drop(self.bootstrap.take());
        drop(self.database.take());
        self.isolated.reopen().await.expect("close all derived handles and reopen canonical store");
        assert_eq!(self.isolated.namespace(), namespace);
        assert_eq!(self.isolated.database(), database_name);
        assert_eq!(self.isolated.store_path(), path);
        let database: Arc<dyn Database> = Arc::new(SurrealDatabase::new(self.isolated.storage().clone()));
        self.bootstrap = Some(AccountBootstrapState::new(
            database.clone(), self.isolated.storage().clone(), self.capabilities.clone(),
        ));
        self.database = Some(database);
        let (router, activation) = self.router();
        let authenticated = self.authenticated.as_ref().expect("original session custody retained");
        let current = router_json(&router, "GET", "/authority/session",
            &self.native_channel.as_ref().expect("same process-bound native channel").token,
            Some(&authenticated.session_token), Value::Null).await;
        assert_eq!(current.0, StatusCode::OK, "original persisted session reauthenticates after reopen");
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(
            expected_scope.as_ref().expect("original complete workspace scope"),
        ).expect("original exact scope");
        assert_eq!(string(&current.1, "account_id"), exact.owner_account_id.to_string());
        assert_eq!(string(&current.1, "principal_id"), exact.actor_principal_id.to_string());
        assert_eq!(string(&current.1, "session_id"), exact.authenticated_session_id.to_string());
        assert_eq!(string(&current.1, "access_space_id"), exact.access_space_id.to_string());
        assert_eq!(authenticated.workspace_id, expected_workspace);
        drop(router);
        drop(activation);
        self.activate_router(self.app_state()).await;
    }

    async fn cleanup(&mut self) -> CleanupReport {
        let mut failures = Vec::new();
        if let Err(cause) = std::panic::AssertUnwindSafe(self.logout()).catch_unwind().await {
            failures.push(CleanupFailure { stage: "public logout", cause });
        }
        let unresolved_vault = self.authenticated.take();
        if let Err(cause) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(self.published_router.take());
        })) {
            failures.push(CleanupFailure { stage: "published protected router", cause });
        }
        if let Some(lease) = self.runtime_lease.take() {
            match std::panic::AssertUnwindSafe(lease.release()).catch_unwind().await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failures.push(CleanupFailure { stage: "runtime lease release", cause: Box::new(error) }),
                Err(cause) => failures.push(CleanupFailure { stage: "runtime lease release", cause }),
            }
        }
        for (stage, result) in [
            ("native binding", std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(self.native_channel.take());
            }))),
            ("bootstrap handles", std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(self.bootstrap.take());
            }))),
            ("database handles", std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(self.database.take());
            }))),
        ] {
            if let Err(cause) = result {
                failures.push(CleanupFailure { stage, cause });
            }
        }
        match std::panic::AssertUnwindSafe(self.isolated.cleanup()).catch_unwind().await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => failures.push(CleanupFailure {
                stage: "isolated store", cause: Box::new(error),
            }),
            Err(cause) => failures.push(CleanupFailure { stage: "isolated store", cause }),
        }
        CleanupReport { failures, unresolved_vault }
    }
}

async fn with_fixture(
    body: impl for<'a> FnOnce(&'a mut DiagnosticsFixture) -> futures::future::LocalBoxFuture<'a, Value>,
) -> Value {
    let mut fixture = DiagnosticsFixture::create().await;
    let result = std::panic::AssertUnwindSafe(body(&mut fixture)).catch_unwind().await;
    let cleanup = fixture.cleanup().await;
    if !cleanup.failures.is_empty() || cleanup.unresolved_vault.is_some() {
        let stages = cleanup.failures.iter().map(|failure| failure.stage).collect::<Vec<_>>();
        eprintln!("diagnostics cleanup INCOMPLETE: stages={stages:?}; unresolved_vault={}",
            cleanup.unresolved_vault.is_some());
        std::panic::panic_any(DiagnosticsFailure { primary: result.err(), cleanup });
    }
    match result {
        Ok(wire) => wire,
        Err(primary) => std::panic::resume_unwind(primary),
    }
}

async fn router_json(
    router: &Router, method: &str, path: &str, channel: &str,
    session: Option<&str>, value: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(path)
        .header("content-type", "application/json")
        .header("x-hsk-channel-binding-token", channel);
    if let Some(session) = session {
        request = request.header("x-hsk-session-token", session);
    }
    let request = request.body(Body::from(serde_json::to_vec(&value).expect("serialize public request")))
        .expect("construct public request");
    let response = router.clone().oneshot(request).await.expect("dispatch public router");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.expect("bounded public response");
    (status, serde_json::from_slice(&bytes).expect("public JSON response"))
}

fn string<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().filter(|value| !value.is_empty()).expect("required public response field")
}

fn uuid_field(value: &Value, field: &str) -> Uuid {
    Uuid::parse_str(string(value, field)).expect("public response UUID")
}

struct CanonicalDiagnosticsInputs {
    run: NewModelLaneRun,
    lane: NewModelLane,
    message: NewModelLaneMessage,
    payload: NewModelLaneContextBundleArtifactBinding,
}

impl CanonicalDiagnosticsInputs {
    fn new(fixture: &DiagnosticsFixture) -> Self {
        let label = Uuid::new_v4().simple().to_string();
        let scope = fixture.authenticated.as_ref().expect("genuine public session")
            .scope.as_ref().expect("genuine public workspace");
        let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope).expect("complete actual scope");
        let session = exact.authenticated_session_id.to_string();
        let run_id = format!("diagnostics-run-{label}");
        let lane_id = format!("diagnostics-lane-{label}");
        let trace_id = Uuid::new_v4().to_string();
        let stream = format!("model-lane://diagnostics/{label}");
        let owner = "diagnostics-fixture-operator";
        let locus = json!({
            "work_packet_id": "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1",
            "micro_task_id": "MT-008", "task_board_id": "task-board://wp-1",
            "coordinator_session_id": session, "session_id": session,
            "model_session_id": session, "owner_session": owner,
            "locus_binding_ref": format!("locus://diagnostics/{label}"),
        });
        let payload_json = json!({"message": "isolated diagnostics canonical payload"});
        let payload_hash = hex::encode(Sha256::digest(serde_json::to_vec(&payload_json).expect("payload bytes")));
        let payload_ref = format!("artifact://diagnostics/{label}/payload");
        let run = serde_json::from_value(json!({
            "run_id": run_id, "trace_id": trace_id, "run_span_id": format!("run-span-{label}"),
            "coordinator_session_id": session, "routing_policy": "operator_lane",
            "context_bundle_id": format!("context-diagnostics-{label}"), "lane_ids": [lane_id],
            "event_ledger_stream_id": stream, "artifact_namespace": format!("artifact://diagnostics/{label}"),
            "work_packet_id": "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1",
            "micro_task_id": "MT-008", "task_board_id": "task-board://wp-1", "owner_session": owner,
            "idempotency_key": format!("diagnostics-run-{label}"), "replay_order_key": format!("{label}:0001"),
            "recovery_state": "restartable", "locus_binding": locus,
            "memory_pack_ref": format!("memory-pack://diagnostics/{label}"),
            "memory_pack_hash": hex::encode(Sha256::digest(b"isolated diagnostics memory fixture")),
            "determinism_mode": "strict", "budget_summary_ref": format!("budget://diagnostics/{label}"),
            "selected_model_id": "human-operator", "candidate_model_ids": ["human-operator"],
            "procedural_review_status": "not-required-human-operator", "rejection_reason_refs": [],
        })).expect("typed public run input");
        let lane = serde_json::from_value(json!({
            "lane_id": lane_id, "run_id": run_id, "trace_id": trace_id,
            "lane_span_id": format!("lane-span-{label}"), "event_ledger_stream_id": stream,
            "kind": "human_operator", "role": "operator", "backend": "human",
            "session_id": session, "model_session_id": session, "adapter_id": "human",
            "runtime_binding": "human", "launch_authority": "operator", "provider_kind": "human",
            "capability_token_ids": [format!("capability://diagnostics/{label}")],
            "effective_capability_snapshot_ref": format!("capability://diagnostics/{label}/snapshot"),
            "capability_negotiation_ref": format!("capability://diagnostics/{label}/negotiation"),
            "provider_feature_profile_ref": "provider://human", "requested_execution_policy_ref": "execution://human",
            "effective_execution_policy_ref": "execution://human", "tool_gate_decision_refs": [format!("tool-gate://diagnostics/{label}")],
            "status": "ready", "recovery_state": "restartable", "restart_generation": 0,
            "cancellation_ref": format!("cancel://diagnostics/{label}"), "reclaim_policy_ref": "reclaim://human",
            "terminal_status_mapping_ref": "terminal://human", "no_os_process_reason_ref": "human-participant-no-os-process",
            "work_packet_id": "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1", "micro_task_id": "MT-008",
            "task_board_id": "task-board://wp-1", "owner_session": owner, "locus_binding": locus,
        })).expect("typed public human lane input");
        let now = chrono::Utc::now().to_rfc3339();
        let message = serde_json::from_value(json!({
            "message_id": format!("diagnostics-message-{label}"), "run_id": run_id, "trace_id": trace_id,
            "message_span_id": format!("message-span-{label}"), "parent_span_id": format!("lane-span-{label}"),
            "linked_span_contexts": [], "from_lane_id": lane_id, "to_lane": {"target_kind":"coordinator"},
            "kind": "proposal", "payload_ref": payload_ref, "payload_sha256": payload_hash,
            "event_ledger_stream_id": stream, "summary": "isolated diagnostics proposal", "authority": "advisory",
            "tool_gate_decision_refs": [], "coordinator_session_id": session,
            "work_packet_id": "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1", "micro_task_id": "MT-008",
            "task_board_id": "task-board://wp-1", "owner_session": owner, "locus_binding": locus,
            "idempotency_key": format!("diagnostics-message-{label}"), "replay_order_key": format!("{label}:0003"),
            "created_at_utc": now, "diagnostic_payload": {},
        })).expect("typed public message input");
        let payload = serde_json::from_value(json!({
            "artifact_binding_id": format!("diagnostics-payload-{label}"), "run_id": run_id, "trace_id": trace_id,
            "artifact_ref": payload_ref, "artifact_sha256": payload_hash, "content_hash": payload_hash,
            "artifact_kind": "diagnostics_payload", "artifact_manifest_ref": format!("artifact-manifest://diagnostics/{label}"),
            "artifact_payload_ref": payload_ref, "payload_json": payload_json, "event_ledger_stream_id": stream,
            "work_packet_id": "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1", "micro_task_id": "MT-008",
            "task_board_id": "task-board://wp-1", "owner_session": owner,
            "idempotency_key": format!("diagnostics-payload-{label}"), "created_at_utc": now, "diagnostic_payload": {},
        })).expect("typed public payload binding input");
        Self { run, lane, message, payload }
    }
}

async fn record_and_replay_identical_inputs(
    fixture: &DiagnosticsFixture,
    input: &CanonicalDiagnosticsInputs,
) {
    let operation = fixture.authorized_operation(ResourceAction::Create, "fs.write").await;
    let store = fixture.model_lane_store();
    let run = operation.run_with_configured_registry(fixture.capabilities.clone(), store.record_run(input.run.clone())).await.expect("canonical run creation");
    let lane = operation.run_with_configured_registry(fixture.capabilities.clone(), store.record_lane(input.lane.clone())).await.expect("canonical lane creation");
    let message = operation.run_with_configured_registry(fixture.capabilities.clone(), store.record_message_with_payload_binding(
        input.message.clone(), input.payload.clone(),
    )).await.expect("atomic canonical payload/message creation");
    assert_eq!(run.run_id, input.run.run_id);
    assert_eq!(lane.run_id, run.run_id);
    assert_eq!(message.run_id, run.run_id);
    assert_eq!(message.from_lane_id, lane.lane_id);
    assert_eq!(message.payload_ref, input.payload.artifact_ref);
    assert_eq!(message.payload_sha256, input.payload.artifact_sha256);
    assert!(run.event_ledger_seq > 0);
    assert!(lane.event_ledger_seq > run.event_ledger_seq);
    assert!(message.event_ledger_seq > lane.event_ledger_seq);
    for (kind, id, event_id, sequence) in [
        ("run", run.run_id.as_str(), run.event_ledger_event_id.as_str(), run.event_ledger_seq),
        ("lane", lane.lane_id.as_str(), lane.event_ledger_event_id.as_str(), lane.event_ledger_seq),
        ("message", message.message_id.as_str(), message.event_ledger_event_id.as_str(), message.event_ledger_seq),
    ] {
        let events = fixture.account_events(kind, id).await;
        let matching = events.iter().filter(|event| event.event_id == event_id).collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "exact canonical event binding");
        assert_eq!(matching[0].event_sequence, sequence);
    }
    let before = operation.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(&run.run_id, RECEIPT_LIMIT))
        .await.expect("scoped canonical receipt inventory");
    assert!(before.len() >= 4, "run, lane, payload binding and message all have canonical receipts");
    assert_eq!(operation.run_with_configured_registry(fixture.capabilities.clone(), store.record_run(input.run.clone())).await.expect("run retry"), run);
    assert_eq!(operation.run_with_configured_registry(fixture.capabilities.clone(), store.record_lane(input.lane.clone())).await.expect("lane retry"), lane);
    assert_eq!(operation.run_with_configured_registry(fixture.capabilities.clone(), store.record_message_with_payload_binding(
        input.message.clone(), input.payload.clone(),
    )).await.expect("atomic payload/message retry"), message);
    let after = operation.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(&run.run_id, RECEIPT_LIMIT))
        .await.expect("scoped inventory after retry");
    assert_eq!(before.len(), after.len(), "retry adds no receipt rows");
    assert_eq!(receipt_identities(&before), receipt_identities(&after), "retry duplicates no canonical authority");
}

async fn record_diagnostic_posture_and_status(
    fixture: &DiagnosticsFixture,
    input: &CanonicalDiagnosticsInputs,
) {
    use handshake_core::swarm_orchestration::model_lane::{
        NewModelLaneDiagnosticTierStatus, NewModelLaneMtRuntimeStatus,
    };
    let operation = fixture.authorized_operation(ResourceAction::Create, "fs.write").await;
    let store = fixture.model_lane_store();
    for tier in ["flight_recorder", "internal_diagnostics", "palmistry"] {
        let status: NewModelLaneDiagnosticTierStatus = serde_json::from_value(json!({
            "diagnostic_status_id": format!("{}-{tier}", input.run.run_id),
            "behavior_id": "HBR-INT-009", "run_id": input.run.run_id, "tier": tier,
            "state": "deferred_with_reason", "reason": "backend diagnostics conformance does not mount native readers",
            "evidence_ref": format!("model-lane-run://{}", input.run.run_id),
            "follow_up_ref": "usermanual://swarm-lane-diagnostics/native-reader-proof",
            "event_ledger_stream_id": input.run.event_ledger_stream_id,
            "work_packet_id": "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1", "micro_task_id": "MT-008",
            "task_board_id": "task-board://wp-1", "owner_session": input.run.owner_session,
            "idempotency_key": format!("{}-{tier}", input.run.run_id), "diagnostic_payload": {},
        })).expect("typed explicit deferred tier input");
        let recorded = operation.run_with_configured_registry(fixture.capabilities.clone(), store.record_diagnostic_tier_status(status.clone())).await.expect("canonical tier recording");
        assert_eq!(recorded.inner, status);
    }
    let status: NewModelLaneMtRuntimeStatus = serde_json::from_value(json!({
        "mt_status_id": format!("{}-mt-status", input.run.run_id), "run_id": input.run.run_id,
        "work_packet_id": "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1", "micro_task_id": "MT-008",
        "task_board_id": "task-board://wp-1", "status": "blocked",
        "blocker_ref": "usermanual://swarm-lane-diagnostics/native-reader-proof",
        "proof_status_ref": "backend-source-acceptance-not-yet-executed",
        "event_ledger_stream_id": input.run.event_ledger_stream_id, "owner_session": input.run.owner_session,
        "idempotency_key": format!("{}-mt-status", input.run.run_id), "diagnostic_payload": {},
    })).expect("typed blocked MT runtime status");
    let recorded = operation.run_with_configured_registry(fixture.capabilities.clone(), store.record_mt_runtime_status(status.clone())).await.expect("canonical MT runtime status");
    assert_eq!(recorded.inner, status);
}

async fn assert_canonical_navigation_drilldowns(
    fixture: &DiagnosticsFixture,
    input: &CanonicalDiagnosticsInputs,
) {
    let operation = fixture.authorized_operation(ResourceAction::Read, "model_lane.navigation.read").await;
    let store = fixture.model_lane_store();
    let run = operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_run(&input.run.run_id)).await.expect("canonical run navigation");
    let lane = operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_lane(&input.lane.lane_id)).await.expect("canonical lane navigation");
    let message = operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_message(&input.message.message_id)).await.expect("canonical message navigation");
    for navigation in [&run, &lane, &message] {
        assert_eq!(navigation.run.as_ref().expect("canonical selected run").run_id, input.run.run_id);
        assert!(navigation.lanes.iter().all(|row| row.source.run_id == input.run.run_id));
        assert!(navigation.messages.iter().all(|row| row.source.run_id == input.run.run_id));
        assert!(!navigation.event_ledger_refs.is_empty(), "canonical navigation has visible source receipts");
    }
    assert_eq!(lane.lanes.len(), 1);
    assert_eq!(lane.lanes[0].lane_id, input.lane.lane_id);
    assert_eq!(message.messages.len(), 1);
    assert_eq!(message.messages[0].message_id, input.message.message_id);
    let payload = operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_artifact_or_context(
        Some(&input.payload.artifact_ref), None, Some(&input.run.run_id),
    )).await.expect("canonical payload drilldown");
    assert_eq!(payload.run.as_ref().expect("payload selected run").run_id, input.run.run_id);
    assert_eq!(payload.artifacts.len(), 1);
    assert_eq!(payload.artifacts[0].source.aggregate_id, input.payload.artifact_binding_id);
}

fn receipt_identities(
    receipts: &[handshake_core::swarm_orchestration::model_lane::ModelLaneScopedAuthorityReceipt],
) -> std::collections::BTreeSet<(String, String, String, i64, String)> {
    assert!(receipts.len() <= RECEIPT_LIMIT, "canonical bounded inspector must fail instead of truncating");
    receipts.iter().map(|receipt| (
        receipt.record_kind.clone(), receipt.aggregate_id.clone(), receipt.event_id.clone(),
        receipt.event_ledger_seq, receipt.payload_hash.clone(),
    )).collect()
}

fn assert_public_scope_fingerprints(value: &Value, scope: &ResourceScope) {
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope).expect("exact actual scope");
    let raw = [
        exact.owner_account_id.to_string(), exact.actor_principal_id.to_string(),
        exact.authenticated_session_id.to_string(), exact.access_space_id.to_string(),
        exact.workspace_id.to_string(),
    ];
    let fields = [
        "owner_account_fingerprint", "actor_principal_fingerprint", "authenticated_session_fingerprint",
        "access_space_fingerprint", "workspace_fingerprint",
    ];
    let fingerprints = fields.map(|field| string(&value["resource_scope"], field));
    assert_eq!(fingerprints.iter().copied().collect::<std::collections::BTreeSet<_>>().len(), 5);
    for fingerprint in fingerprints {
        assert_eq!(fingerprint.len(), 64);
        assert!(fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
    let serialized = serde_json::to_string(value).expect("actual public projection serialization");
    for identifier in raw {
        assert!(!serialized.contains(&identifier), "public projection discloses a raw scope identifier");
    }
    assert_eq!(value["resource_scope"]["visibility"], "private_exact_scope_only");
    assert_eq!(value["resource_scope"]["denial_posture"], "foreign_scope_is_absent_restricted_metadata_withheld");
}

async fn assert_five_independent_scope_denials(
    fixture: &DiagnosticsFixture,
    run_id: &str,
) {
    let original = fixture.authenticated.as_ref().expect("public session")
        .scope.as_ref().expect("public workspace");
    let operation = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
    let navigation_operation = fixture.authorized_operation(ResourceAction::Read, "model_lane.navigation.read").await;
    let source_operation = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
    let store = fixture.model_lane_store();
    let owner_navigation = navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_run(run_id)).await.expect("owner navigation is authorized before foreign controls");
    let positive = operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("same-scope positive projection");
    let before = source_operation.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(run_id, RECEIPT_LIMIT)).await.expect("canonical state before denial");
    let mut mismatches = std::array::from_fn::<_, 5, _>(|_| original.clone());
    mismatches[0].owner_account_id = OwnerAccountId::from_uuid(Uuid::new_v4());
    mismatches[1].actor_principal_id = ActorPrincipalId::from_uuid(Uuid::new_v4());
    mismatches[2].authenticated_session = Some(AuthenticatedSessionRef::from_uuid(Uuid::new_v4()));
    mismatches[3].access_space = Some(AccessSpaceRef::from_uuid(Uuid::new_v4()));
    mismatches[4].workspace = Some(WorkspaceScopeRef::new(Uuid::new_v4().to_string()).expect("foreign workspace token"));
    for scope in mismatches {
        let foreign = ModelLaneStore::new_scoped_with_lifecycle(
            fixture.isolated.storage().clone(), scope,
            fixture.isolated.storage().resource_access_lifecycle(),
        );
        assert_scope_denial(operation.run_with_configured_registry(fixture.capabilities.clone(), foreign.diagnostics_projection(run_id)).await);
        assert_scope_denial(operation.run_with_configured_registry(fixture.capabilities.clone(), foreign.latest_diagnostics_projection()).await);
        assert_scope_denial(navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), foreign.navigation_by_run(run_id)).await);
    }
    assert_eq!(operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("positive after denied reads"), positive);
    assert_eq!(navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_run(run_id)).await.expect("owner navigation remains authorized after foreign controls"), owner_navigation);
    let after = source_operation.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(run_id, RECEIPT_LIMIT)).await.expect("canonical state after denial");
    assert_eq!(before.len(), after.len());
    assert_eq!(receipt_identities(&before), receipt_identities(&after), "denied reads mutate no canonical authority");
}

async fn assert_public_projection_matches_canonical(
    fixture: &DiagnosticsFixture,
    router: &Router,
    run_id: &str,
) -> ModelLaneDiagnosticsProjection {
    let operation = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
    let store = fixture.model_lane_store();
    let canonical = operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("canonical diagnostics projection");
    let (status, public) = fixture.public_diagnostics(router, Some(run_id)).await;
    assert_eq!(status, StatusCode::OK, "actual public diagnostics route");
    assert_public_scope_fingerprints(&public, fixture.authenticated.as_ref().expect("session")
        .scope.as_ref().expect("workspace"));
    assert_eq!(public["schema_id"], canonical.schema_id);
    assert_eq!(public["surface_contract_id"], canonical.surface_contract_id);
    assert_eq!(public["run"]["run_id"], canonical.run.run_id);
    assert_eq!(public["lanes"].as_array().expect("public lanes").len(), canonical.lanes.len());
    assert_eq!(public["messages"].as_array().expect("public messages").len(), canonical.messages.len());
    for message in &canonical.messages {
        let row = public["messages"].as_array().expect("public messages").iter()
            .find(|row| row["message_id"] == message.message_id).expect("exact canonical public message");
        assert_eq!(row["payload_ref"], message.payload_ref);
        assert_eq!(row["payload_sha256"], message.payload_sha256);
        assert_eq!(row["event_ledger_event_id"], message.event_ledger_event_id);
        assert_eq!(row["event_ledger_seq"], message.event_ledger_seq);
    }
    canonical
}

fn assert_scope_denial<T>(result: Result<T, ModelLaneError>) {
    assert!(matches!(result,
        Err(ModelLaneError::ScopeDenied(_)) | Err(ModelLaneError::AuthorityDenied(_))
            | Err(ModelLaneError::NotFound(_))
    ), "scope negative must deny through authority rather than a storage/JSON failure");
}

async fn assert_deterministic_replay_and_missing_run(
    fixture: &DiagnosticsFixture,
    input: &CanonicalDiagnosticsInputs,
) {
    let operation = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
    let diagnostics_operation = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
    let navigation_operation = fixture.authorized_operation(ResourceAction::Read, "model_lane.navigation.read").await;
    let store = fixture.model_lane_store();
    let owner_navigation = navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_run(&input.run.run_id)).await.expect("owner navigation is authorized before missing-run control");
    let first = operation.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(&input.run.run_id)).await.expect("canonical replay");
    let second = operation.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(&input.run.run_id)).await.expect("repeat canonical replay");
    assert_eq!(serde_json::to_value(&first).expect("replay serialization"),
        serde_json::to_value(&second).expect("replay serialization"));
    assert_eq!(first.run.inner, input.run);
    let lane = first.lanes.iter().find(|lane| lane.lane_id == input.lane.lane_id).expect("same-run lane");
    let message = first.messages.iter().find(|message| message.message_id == input.message.message_id)
        .expect("same-lane canonical message");
    assert_eq!(lane.inner, input.lane);
    assert_eq!(message.inner, input.message);
    assert_eq!(message.payload_sha256, input.payload.content_hash);
    let missing = format!("missing-run-{}", Uuid::new_v4());
    let before = operation.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(&input.run.run_id, RECEIPT_LIMIT)).await.expect("before missing reads");
    assert!(matches!(operation.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(&missing)).await, Err(ModelLaneError::NotFound(_))));
    assert!(matches!(diagnostics_operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(&missing)).await, Err(ModelLaneError::NotFound(_))));
    assert_scope_denial(navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_run(&missing)).await);
    assert_eq!(navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_run(&input.run.run_id)).await.expect("owner navigation remains authorized after missing-run control"), owner_navigation);
    let after = operation.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(&input.run.run_id, RECEIPT_LIMIT)).await.expect("after missing reads");
    assert_eq!(before.len(), after.len());
    assert_eq!(receipt_identities(&before), receipt_identities(&after));
}

async fn assert_stale_and_revoked_contexts(
    fixture: &DiagnosticsFixture,
    run_id: &str,
) {
    let scope = fixture.authenticated.as_ref().expect("public session")
        .scope.as_ref().expect("actual workspace").clone();
    let operation = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
    let navigation_operation = fixture.authorized_operation(ResourceAction::Read, "model_lane.navigation.read").await;
    let source_operation = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
    let store = fixture.model_lane_store();
    let owner_navigation = navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_run(run_id)).await.expect("owner navigation is authorized before lifecycle controls");
    let owner_replay = source_operation.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(run_id)).await.expect("owner replay is authorized before lifecycle controls");
    let positive = operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("positive before stale/revoked contexts");
    let before = source_operation.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(run_id, RECEIPT_LIMIT)).await.expect("before revoked reads");
    for denied in [
        ModelLaneStore::new_test_stale_access(fixture.isolated.storage().clone(), scope.clone()),
        ModelLaneStore::new_test_revoked_access(fixture.isolated.storage().clone(), scope),
    ] {
        assert_scope_denial(operation.run_with_configured_registry(fixture.capabilities.clone(), denied.diagnostics_projection(run_id)).await);
        assert_scope_denial(source_operation.run_with_configured_registry(fixture.capabilities.clone(), denied.replay_run(run_id)).await);
        assert_scope_denial(navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), denied.navigation_by_run(run_id)).await);
    }
    assert_eq!(operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("same-store positive after negatives"), positive);
    assert_eq!(navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_run(run_id)).await.expect("owner navigation remains authorized after lifecycle controls"), owner_navigation);
    assert_eq!(source_operation.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(run_id)).await.expect("owner replay remains authorized after lifecycle controls"), owner_replay);
    let after = source_operation.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(run_id, RECEIPT_LIMIT)).await.expect("after revoked reads");
    assert_eq!(before.len(), after.len());
    assert_eq!(receipt_identities(&before), receipt_identities(&after));
}

async fn assert_lineage_tamper_fails_without_partial_projection(
    fixture: &DiagnosticsFixture,
    run_id: &str,
) {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneAuthorityTestCorruption;
    let create = fixture.authorized_operation(ResourceAction::Create, "fs.write").await;
    let read = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
    let store = fixture.model_lane_store();
    read.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("positive before deliberate lineage tamper");
    create.run_with_configured_registry(fixture.capabilities.clone(), store.test_corrupt_scoped_authority(
        "run", run_id, ModelLaneAuthorityTestCorruption::ReceiptPayloadHash,
    )).await.expect("owned scoped lineage tamper control");
    let before = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(run_id, RECEIPT_LIMIT)).await.expect("post-tamper baseline");
    assert!(matches!(read.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await,
        Err(ModelLaneError::IntegrityViolation(_))), "tampered lineage must yield typed integrity failure");
    let after = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(run_id, RECEIPT_LIMIT)).await.expect("state after integrity denial");
    assert_eq!(before.len(), after.len());
    assert_eq!(receipt_identities(&before), receipt_identities(&after));
}

async fn assert_mixed_scope_concurrent_reads(fixture: &DiagnosticsFixture, run_id: &str) {
    let read = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
    let store = fixture.model_lane_store();
    let mut wrong_scope = fixture.authenticated.as_ref().expect("session")
        .scope.as_ref().expect("workspace").clone();
    wrong_scope.actor_principal_id = ActorPrincipalId::from_uuid(Uuid::new_v4());
    let foreign = ModelLaneStore::new_scoped_with_lifecycle(
        fixture.isolated.storage().clone(), wrong_scope,
        fixture.isolated.storage().resource_access_lifecycle(),
    );
    let before = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(run_id, RECEIPT_LIMIT)).await.expect("before concurrent reads");
    let (positive, denied) = tokio::join!(
        read.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)),
        read.run_with_configured_registry(fixture.capabilities.clone(), foreign.diagnostics_projection(run_id)),
    );
    assert_eq!(positive.expect("authorized concurrent projection").run.run_id, run_id);
    assert_scope_denial(denied);
    let after = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(run_id, RECEIPT_LIMIT)).await.expect("after concurrent reads");
    assert_eq!(before.len(), after.len());
    assert_eq!(receipt_identities(&before), receipt_identities(&after));
}

async fn assert_same_store_reopen_preserves_projection(
    fixture: &mut DiagnosticsFixture,
    run_id: &str,
    context_bundle_id: Option<&str>,
) {
    let (before, context_before) = {
        let operation = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
        let source_operation = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
        let store = fixture.model_lane_store();
        let projection = operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("projection before durable reopen");
        let context = match context_bundle_id {
            Some(id) => source_operation.run_with_configured_registry(fixture.capabilities.clone(), store.replay_context_bundle_handoffs(run_id, id))
                .await.expect("canonical context references before durable reopen"),
            None => Vec::new(),
        };
        (projection, context)
    };
    fixture.reopen().await;
    let operation = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
    let source_operation = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
    let store = fixture.model_lane_store();
    let after = operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("projection after durable reopen");
    assert_eq!(before, after, "same namespace/database/session preserves diagnostic ordering and references");
    if let Some(id) = context_bundle_id {
        assert!(!context_before.is_empty(), "restart control requires genuine persisted context handoffs");
        let context_after = source_operation.run_with_configured_registry(fixture.capabilities.clone(), store.replay_context_bundle_handoffs(run_id, id))
            .await.expect("canonical context references after SAME-store reopen");
        assert_eq!(context_before, context_after, "CRDT metadata, payload references and event joins survive reopen");
    }
}

async fn assert_unavailable_authority_is_not_recorder_fallback(
    fixture: &mut DiagnosticsFixture,
    run_id: &str,
) {
    let (before, unavailable_result) = {
        let operation = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
        let store = fixture.model_lane_store();
        let before = operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("positive before authority shutdown");
        let router = fixture.diagnostics_router();
        let unavailable_result = std::panic::AssertUnwindSafe(async {
            let direct = operation.run_with_configured_registry(fixture.capabilities.clone(), async {
                fixture.isolated.storage().shutdown().await.expect("close authority after genuine operation authorization");
                store.diagnostics_projection(run_id).await
            }).await;
            assert!(matches!(direct, Err(ModelLaneError::Surreal(_)) | Err(ModelLaneError::Storage(_))),
                "closed durable authority produces a typed storage failure");
            let response = fixture.public_diagnostics(&router, Some(run_id)).await;
            assert_eq!(response.0, StatusCode::SERVICE_UNAVAILABLE, "whole-authority shutdown is an outage and no refusal");
            assert!(response.1.get("run").is_none(), "unavailable response contains no partial/recorder projection");
        }).catch_unwind().await;
        drop(router);
        (before, unavailable_result)
    };
    fixture.reopen().await;
    if let Err(primary) = unavailable_result {
        std::panic::resume_unwind(primary);
    }
    let operation = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
    let store = fixture.model_lane_store();
    assert_eq!(operation.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(run_id)).await.expect("same-store positive after unavailable authority"), before);
}

async fn exercise_recorded_backend_projection(fixture: &mut DiagnosticsFixture) -> Value {
    fixture.authenticate_workspace().await;
    let input = CanonicalDiagnosticsInputs::new(fixture);
    record_and_replay_identical_inputs(fixture, &input).await;
    record_diagnostic_posture_and_status(fixture, &input).await;
    let public = {
        let router = fixture.diagnostics_router();
        assert_public_projection_matches_canonical(fixture, &router, &input.run.run_id).await;
        let latest = fixture.public_diagnostics(&router, None).await;
        assert_eq!(latest.0, StatusCode::OK);
        assert_eq!(latest.1["run"]["run_id"], input.run.run_id);
        assert_public_scope_fingerprints(&latest.1, fixture.authenticated.as_ref().expect("session")
            .scope.as_ref().expect("workspace"));
        latest.1
    };
    assert_canonical_navigation_drilldowns(fixture, &input).await;
    assert_canonical_context_handoff(fixture, &input, None).await;
    let (crdt_run_id, crdt_context_id) = assert_authenticated_crdt_payload_navigation(fixture).await;
    assert_five_independent_scope_denials(fixture, &input.run.run_id).await;
    assert_deterministic_replay_and_missing_run(fixture, &input).await;
    assert_stale_and_revoked_contexts(fixture, &input.run.run_id).await;
    assert_mixed_scope_concurrent_reads(fixture, &input.run.run_id).await;
    assert_genuine_foreign_run_http_denial(fixture, &input.run.run_id).await;
    assert_same_store_reopen_preserves_projection(fixture, &input.run.run_id, None).await;
    assert_same_store_reopen_preserves_projection(fixture, &crdt_run_id, Some(&crdt_context_id)).await;
    assert_unavailable_authority_is_not_recorder_fallback(fixture, &input.run.run_id).await;
    assert_lineage_tamper_fails_without_partial_projection(fixture, &input.run.run_id).await;
    assert_incomplete_legacy_scope_is_absent(fixture).await;
    assert_real_recorder_only_event_is_not_authority(fixture).await;
    public
}

async fn assert_genuine_foreign_run_http_denial(
    fixture: &mut DiagnosticsFixture,
    original_run_id: &str,
) -> (String, u16) {
    let authenticated = fixture.authenticated.as_ref().expect("retain the issued session owner");
    let original_workspace = authenticated.workspace_id.clone();
    let original_scope = authenticated.scope.as_ref().expect("public original workspace scope").clone();
    let (bootstrap_router, activation_receiver) = fixture.router();
    let created = router_json(&bootstrap_router, "POST", "/workspaces",
        &fixture.native_channel.as_ref().expect("same native channel").token,
        Some(&authenticated.session_token),
        json!({"name": format!("Diagnostics foreign workspace {}", Uuid::now_v7()),
            "diagnostics_read": {"enabled": true, "request_id": Uuid::now_v7()}}),
    ).await;
    drop(bootstrap_router);
    drop(activation_receiver);
    assert_eq!(created.0, StatusCode::CREATED, "public producer creates a separate protected workspace and grants");
    let foreign_workspace = string(&created.1, "id").to_owned();
    assert_ne!(foreign_workspace, original_workspace);
    let foreign_scope = original_scope.clone().with_workspace(
        WorkspaceScopeRef::new(foreign_workspace.clone()).expect("actual second workspace response"),
    );
    fn select_public_workspace(fixture: &mut DiagnosticsFixture, workspace: &str, scope: &ResourceScope) {
        let authenticated = fixture.authenticated.as_mut().expect("same issued session remains owned");
        authenticated.workspace_id = workspace.to_owned();
        authenticated.scope = Some(scope.clone());
    }
    select_public_workspace(fixture, &foreign_workspace, &foreign_scope);
    let result = std::panic::AssertUnwindSafe(async {
        fixture.activate_router(fixture.app_state()).await;
        let foreign = CanonicalDiagnosticsInputs::new(fixture);
        record_and_replay_identical_inputs(fixture, &foreign).await;
        record_diagnostic_posture_and_status(fixture, &foreign).await;
        let foreign_before = {
            let router = fixture.diagnostics_router();
            assert_public_projection_matches_canonical(fixture, &router, &foreign.run.run_id).await;
            let positive = fixture.public_diagnostics(&router, Some(&foreign.run.run_id)).await;
            assert_eq!(positive.0, StatusCode::OK, "the denied run genuinely exists and is readable in its own workspace");
            assert_eq!(positive.1["run"]["run_id"], foreign.run.run_id);
            let read = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
            let store = fixture.model_lane_store();
            let projection = read.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(&foreign.run.run_id)).await.expect("foreign positive canonical rows");
            let receipts = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(&foreign.run.run_id, RECEIPT_LIMIT))
                .await.expect("complete bounded foreign receipt inventory");
            assert!(receipts.len() >= 4);
            let events = serde_json::to_value(fixture.account_events("run", &foreign.run.run_id).await)
                .expect("authenticated foreign EventLedger snapshot");
            (projection, receipt_identities(&receipts), events)
        };
        select_public_workspace(fixture, &original_workspace, &original_scope);
        fixture.activate_router(fixture.app_state()).await;
        let observed_status = {
            let router = fixture.diagnostics_router();
            let positive = fixture.public_diagnostics(&router, Some(original_run_id)).await;
            assert_eq!(positive.0, StatusCode::OK, "real original activation restores the original run positive");
            let read = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
            let store = fixture.model_lane_store();
            let before = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(original_run_id, RECEIPT_LIMIT))
                .await.expect("original canonical baseline before denied HTTP reads");
            let events_before = serde_json::to_value(fixture.account_events("run", original_run_id).await)
                .expect("authenticated original EventLedger baseline");
            let denied = fixture.public_diagnostics(&router, Some(&foreign.run.run_id)).await;
            let missing = fixture.public_diagnostics(&router, Some(&format!("absent-{}", Uuid::now_v7()))).await;
            assert_eq!(denied.0, StatusCode::NOT_FOUND, "scoped by-ID NotFound maps to the public 404 contract");
            assert_eq!(denied, missing, "an actual foreign run has the same status and complete body as an absent run");
            let withheld = serde_json::to_string(&denied.1).expect("public denial JSON");
            for protected in [&foreign.run.run_id, &foreign.lane.lane_id, &foreign.message.message_id,
                &foreign.payload.artifact_ref, &foreign_workspace] {
                assert!(!withheld.contains(protected), "denial must not disclose foreign identifiers or payload references");
            }
            assert!(denied.1.get("run").is_none());
            assert!(denied.1.get("lanes").is_none());
            assert!(denied.1.get("messages").is_none());
            let after = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(original_run_id, RECEIPT_LIMIT))
                .await.expect("original canonical inventory after denied HTTP reads");
            assert_eq!(receipt_identities(&before), receipt_identities(&after));
            assert_eq!(events_before, serde_json::to_value(fixture.account_events("run", original_run_id).await)
                .expect("authenticated original EventLedger after denial"));
            assert_eq!(fixture.public_diagnostics(&router, Some(original_run_id)).await, positive,
                "denied and absent HTTP reads preserve the authorized public projection");
            denied.0.as_u16()
        };
        select_public_workspace(fixture, &foreign_workspace, &foreign_scope);
        fixture.activate_router(fixture.app_state()).await;
        {
            let read = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
            let store = fixture.model_lane_store();
            let projection = read.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(&foreign.run.run_id)).await.expect("foreign canonical rows after denial");
            let receipts = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(&foreign.run.run_id, RECEIPT_LIMIT))
                .await.expect("foreign complete bounded inventory after denial");
            assert_eq!(projection, foreign_before.0);
            assert_eq!(receipt_identities(&receipts), foreign_before.1);
            assert_eq!(serde_json::to_value(fixture.account_events("run", &foreign.run.run_id).await)
                .expect("authenticated foreign EventLedger after denial"), foreign_before.2);
        }
        (foreign.run.run_id, observed_status)
    }).catch_unwind().await;
    select_public_workspace(fixture, &original_workspace, &original_scope);
    let restore = std::panic::AssertUnwindSafe(fixture.activate_router(fixture.app_state())).catch_unwind().await;
    match (result, restore) {
        (Ok(observed), Ok(())) => observed,
        (Err(primary), Ok(())) => std::panic::resume_unwind(primary),
        (result, Err(cause)) => std::panic::panic_any(DiagnosticsFailure {
            primary: result.err(),
            cleanup: CleanupReport {
                failures: vec![CleanupFailure { stage: "restore genuine original workspace activation", cause }],
                unresolved_vault: None,
            },
        }),
    }
}

async fn assert_authenticated_crdt_payload_navigation(fixture: &DiagnosticsFixture) -> (String, String) {
    use handshake_core::test_harness::crdt_workspace::build_surreal_admissible_crdt_posture_authenticated;
    let document_id = fixture.create_document().await;
    let workspace_id = &fixture.authenticated.as_ref().expect("genuine workspace").workspace_id;
    let create = fixture.authorized_operation(ResourceAction::Create, "fs.write").await;
    let document_update = fixture.document_update_operation(&document_id).await;
    let read = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
    let store = fixture.model_lane_store();
    let label = format!("diagnostics-{}", Uuid::now_v7());
    let posture = build_surreal_admissible_crdt_posture_authenticated(
        &store, workspace_id, &label, "model://local/diagnostics-fixture", &document_id,
        &create, &document_update,
    ).await.expect("public authenticated CRDT producers acquire real lease, snapshot, proposal review and update");
    assert_eq!(posture.document_id, document_id);
    assert_eq!(posture.proposal.review_state, "promoted");
    assert_eq!(posture.proposal.applied_update_id.as_deref(), Some(posture.update.update_id.as_str()));
    assert_eq!(posture.update.update_sha256, hex::encode(Sha256::digest(&posture.yjs_update_bytes)));
    assert_eq!(posture.proposal.diff_sha256, hex::encode(Sha256::digest(&posture.approved_diff_bytes)));
    assert_ne!(posture.update.update_sha256, posture.proposal.diff_sha256);
    let replay = read.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(&posture.run_id)).await.expect("canonical CRDT run and lane readback");
    let run = replay.run.inner;
    let lane = replay.lanes.into_iter().find(|lane| lane.lane_id == posture.lane_id)
        .expect("canonical CRDT source lane").inner;
    let payload_json = json!({
        "document_id": document_id, "proposal_id": posture.proposal.proposal_id,
        "approved_diff_sha256": posture.proposal.diff_sha256, "update_sha256": posture.update.update_sha256,
        "update_bytes_ref": posture.update.update_bytes_ref, "base_snapshot_ref": posture.snapshot.snapshot_bytes_ref,
        "state_vector": posture.message.crdt_state_vector,
    });
    let payload_hash = hex::encode(Sha256::digest(serde_json::to_vec(&payload_json).expect("actual CRDT payload JSON")));
    let mut message = posture.message;
    message.payload_sha256 = payload_hash.clone();
    let payload: NewModelLaneContextBundleArtifactBinding = serde_json::from_value(json!({
        "artifact_binding_id": format!("diagnostics-crdt-payload-{label}"), "run_id": run.run_id,
        "trace_id": run.trace_id, "artifact_ref": message.payload_ref,
        "artifact_sha256": payload_hash, "content_hash": payload_hash,
        "artifact_kind": "diagnostics_crdt_payload", "artifact_manifest_ref": format!("artifact-manifest://{label}"),
        "artifact_payload_ref": message.payload_ref, "payload_json": payload_json,
        "event_ledger_stream_id": run.event_ledger_stream_id, "work_packet_id": run.work_packet_id,
        "micro_task_id": "MT-008", "task_board_id": run.task_board_id, "owner_session": run.owner_session,
        "idempotency_key": format!("diagnostics-crdt-payload-{label}"),
        "created_at_utc": chrono::Utc::now().to_rfc3339(), "diagnostic_payload": {},
    })).expect("real hashed CRDT payload binding input");
    let recorded = create.run_with_configured_registry(fixture.capabilities.clone(), store.record_message_with_payload_binding(message.clone(), payload.clone())).await
        .expect("atomic CRDT-bound message and real payload producer");
    let binding = recorded.crdt_authority_binding.as_ref().expect("server-derived canonical CRDT authority binding");
    assert_eq!(binding.document_id, document_id);
    assert_eq!(binding.update_id, posture.update.update_id);
    assert_eq!(binding.update_bytes_ref, posture.update.update_bytes_ref);
    assert_eq!(binding.base_snapshot_ref, posture.snapshot.snapshot_bytes_ref);
    assert_eq!(binding.state_vector, message.crdt_state_vector.as_ref().expect("actual state vector").as_str());
    let metadata = json!({
        "schema_id": "hsk.model_lane_crdt_payload@1", "document_id": binding.document_id,
        "workspace_id": binding.workspace_id, "actor_id": binding.actor_id, "actor_kind": binding.actor_kind,
        "lane_id": binding.lane_id, "crdt_site_id": binding.crdt_site_id, "update_seq": binding.update_seq,
        "update_bytes_ref": binding.update_bytes_ref, "update_sha256": posture.update.update_sha256,
        "state_vector": binding.state_vector, "base_snapshot_ref": binding.base_snapshot_ref,
        "materialized_projection_hash": binding.materialized_projection_hash,
        "replay_metadata": {"format": "yjs_update_v1", "yjs_compatible": true,
            "replay_order_key": posture.update.replay_order_key,
            "schema_version": posture.update.replay_schema_version,
            "dependency_update_ids": posture.update.dependency_update_ids},
        "promotion_gate_ref": format!("promotion-gate://model-lane-message/{}", recorded.message_id),
        "promotion_receipt_ref": null,
        "validation_runner_ref": format!("eventledger://{}", posture.update.event_ledger_event_id),
        "authority_effect": "advisory_only",
    });
    let input = CanonicalDiagnosticsInputs { run, lane, message, payload };
    assert_canonical_navigation_drilldowns(fixture, &input).await;
    let context_id = assert_canonical_context_handoff(fixture, &input, Some(metadata)).await;
    let router = fixture.diagnostics_router();
    assert_public_projection_matches_canonical(fixture, &router, &input.run.run_id).await;
    (input.run.run_id, context_id)
}

async fn assert_canonical_context_handoff(
    fixture: &DiagnosticsFixture, input: &CanonicalDiagnosticsInputs, crdt_metadata: Option<Value>,
) -> String {
    use handshake_core::swarm_orchestration::model_lane::{
        model_lane_context_bundle_id_for_handoff, NewModelLaneContextBundleHandoff,
    };
    let label = Uuid::now_v7().to_string();
    let mut handoff: NewModelLaneContextBundleHandoff = serde_json::from_value(json!({
        "handoff_id": format!("diagnostics-handoff-{label}"), "context_bundle_id": "pending-derived-identity",
        "run_id": input.run.run_id, "trace_id": input.run.trace_id,
        "handoff_span_id": format!("handoff-span-{label}"), "parent_span_id": input.message.message_span_id,
        "linked_span_contexts": [input.lane.lane_span_id],
        "downstream_lane_id": input.lane.lane_id, "source_lane_id": input.lane.lane_id,
        "source_message_id": input.message.message_id, "artifact_ref": input.payload.artifact_ref,
        "artifact_sha256": input.payload.artifact_sha256, "content_hash": input.payload.content_hash,
        "source_kind": "proposal", "authority_state": input.message.authority, "selection_state": "unresolved",
        "reason_code": "advisory-context-awaits-selection", "decision_ref": null, "reviewer_ref": null,
        "replay_hint": "canonical-context-handoff", "crdt_payload": crdt_metadata, "loom_refs": [], "memory_pack_refs": [],
        "event_ledger_stream_id": input.run.event_ledger_stream_id,
        "work_packet_id": input.run.work_packet_id, "micro_task_id": "MT-008",
        "task_board_id": input.run.task_board_id, "owner_session": input.run.owner_session,
        "idempotency_key": format!("diagnostics-handoff-{label}"), "replay_order_key": format!("{label}:handoff"),
        "created_at_utc": chrono::Utc::now().to_rfc3339(), "diagnostic_payload": {},
    })).expect("typed advisory handoff from actual canonical inputs");
    handoff.context_bundle_id = model_lane_context_bundle_id_for_handoff(&handoff)
        .expect("derive actual context identity from the public canonical hash function");
    let create = fixture.authorized_operation(ResourceAction::Create, "fs.write").await;
    let read = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
    let navigation_operation = fixture.authorized_operation(ResourceAction::Read, "model_lane.navigation.read").await;
    let store = fixture.model_lane_store();
    navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_run(&input.run.run_id)).await.expect("owner navigation is authorized before context drilldown");
    let recorded = create.run_with_configured_registry(fixture.capabilities.clone(), store.record_context_bundle_handoff(handoff.clone())).await
        .expect("real atomic ContextBundle handoff producer validates source rows and artifact hashes");
    assert_eq!(recorded.inner, handoff);
    let events = fixture.account_events("context_handoff", &recorded.handoff_id).await;
    let matching = events.iter().filter(|event| event.event_id == recorded.event_ledger_event_id).collect::<Vec<_>>();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0].event_sequence, recorded.event_ledger_seq);
    let before = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(&input.run.run_id, RECEIPT_LIMIT))
        .await.expect("complete bounded receipt inventory after handoff");
    assert_eq!(create.run_with_configured_registry(fixture.capabilities.clone(), store.record_context_bundle_handoff(handoff)).await.expect("identical handoff retry"), recorded);
    let replayed = read.run_with_configured_registry(fixture.capabilities.clone(), store.replay_context_bundle_handoffs(&input.run.run_id, &recorded.context_bundle_id))
        .await.expect("canonical context replay");
    assert_eq!(replayed, vec![recorded.clone()]);
    let consumed = read.run_with_configured_registry(fixture.capabilities.clone(), store.consume_context_bundle_for_downstream(
        &input.run.run_id, &recorded.context_bundle_id, &input.lane.lane_id,
    )).await.expect("same-scope canonical downstream context read");
    assert_eq!(consumed.records, replayed);
    assert_eq!(consumed.run_id, input.run.run_id);
    assert_eq!(consumed.context_bundle_id, recorded.context_bundle_id);
    assert_eq!(consumed.downstream_lane_id, input.lane.lane_id);
    assert_eq!(consumed.records[0].artifact_ref, input.message.payload_ref);
    assert_eq!(consumed.records[0].artifact_sha256, input.message.payload_sha256);
    let navigation = navigation_operation.run_with_configured_registry(fixture.capabilities.clone(), store.navigation_by_artifact_or_context(
        None, Some(&recorded.context_bundle_id), Some(&input.run.run_id),
    )).await.expect("canonical context drilldown");
    assert_eq!(navigation.run.as_ref().expect("context selected run").run_id, input.run.run_id);
    assert_eq!(navigation.context_handoffs.len(), 1);
    assert_eq!(navigation.context_handoffs[0].aggregate_id, recorded.handoff_id);
    assert_eq!(navigation.context_handoffs[0].event_ledger_event_id, recorded.event_ledger_event_id);
    assert_eq!(navigation.context_handoffs[0].event_ledger_seq, recorded.event_ledger_seq);
    assert_eq!(consumed.records[0].crdt_payload, recorded.crdt_payload);
    assert_eq!(recorded.crdt_payload.is_none(), input.message.crdt_update_ref.is_none(),
        "only a plain message has a handoff without CRDT data");
    let after = read.run_with_configured_registry(fixture.capabilities.clone(), store.test_scoped_authority_receipts(&input.run.run_id, RECEIPT_LIMIT))
        .await.expect("retry, replay, consume and navigation do not append authority");
    assert_eq!(receipt_identities(&before), receipt_identities(&after));
    recorded.context_bundle_id.clone()
}

async fn assert_incomplete_legacy_scope_is_absent(fixture: &DiagnosticsFixture) {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneAuthorityTestCorruption;
    let input = CanonicalDiagnosticsInputs::new(fixture);
    record_and_replay_identical_inputs(fixture, &input).await;
    record_diagnostic_posture_and_status(fixture, &input).await;
    let create = fixture.authorized_operation(ResourceAction::Create, "fs.write").await;
    let read = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
    let source_operation = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
    let store = fixture.model_lane_store();
    read.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(&input.run.run_id)).await.expect("complete-scope positive before legacy control");
    create.run_with_configured_registry(fixture.capabilities.clone(), store.test_corrupt_scoped_authority(
        "run", &input.run.run_id, ModelLaneAuthorityTestCorruption::IncompleteAttribution,
    )).await.expect("owned legacy incomplete-scope control");
    assert_scope_denial(read.run_with_configured_registry(fixture.capabilities.clone(), store.diagnostics_projection(&input.run.run_id)).await);
    assert_scope_denial(source_operation.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(&input.run.run_id)).await);
    let router = fixture.diagnostics_router();
    let existing = fixture.public_diagnostics(&router, Some(&input.run.run_id)).await;
    let missing = fixture.public_diagnostics(&router, Some(&format!("absent-{}", Uuid::new_v4()))).await;
    assert_eq!(existing, missing, "legacy attribution failure cannot disclose run existence");
}

async fn assert_real_recorder_only_event_is_not_authority(fixture: &mut DiagnosticsFixture) {
    use handshake_core::flight_recorder::duckdb::{system_event, DuckDbFlightRecorder};
    let absent = format!("recorder-only-diagnostics-{}", Uuid::new_v4());
    let path = fixture.native_channel.as_ref().expect("owned recorder output")
        ._directory.path().join("explicit-recorder-only-negative.duckdb");
    let recorder = Arc::new(DuckDbFlightRecorder::new_on_path(&path, 7)
        .expect("original real recorder-only negative requires its actual engine"));
    let mut event = system_event("explicit recorder-only test input, not a canonical run", "diagnostics-conformance");
    event.job_id = Some(absent.clone());
    event.payload["run_id"] = json!(absent);
    let event_id = event.event_id;
    recorder.record_event(event).await.expect("real production recorder INSERT");
    let actual = recorder.list_events(EventFilter { event_id: Some(event_id), ..EventFilter::default() })
        .await.expect("real recorder readback");
    assert_eq!(actual.len(), 1);
    assert_eq!(actual[0].event_id, event_id);
    assert_eq!(actual[0].payload["run_id"], absent);
    assert!(fixture.account_events("run", &absent).await.is_empty());
    let mut state = fixture.app_state();
    state.flight_recorder = recorder.clone();
    state.diagnostics = recorder;
    fixture.activate_router(state).await;
    let router = fixture.diagnostics_router();
    let response = fixture.public_diagnostics(&router, Some(&absent)).await;
    assert_eq!(response.0, StatusCode::NOT_FOUND);
    assert!(response.1.get("run").is_none(), "real recorder rows cannot supply canonical projection authority");
}

fn emit_completed_projection(wire: Value) {
    let proof_nonce = std::env::var("HANDSHAKE_MT017_DIAGNOSTICS_PROOF_NONCE")
        .expect("current backend/native proof nonce is required");
    assert!(!proof_nonce.trim().is_empty());
    assert_eq!(wire["schema_id"], "hsk.model_lane_diagnostics_projection@3");
    assert!(wire["resource_scope"].is_object(), "emit the actual authorized wire body");
    let bytes = serde_json::to_vec_pretty(&wire).expect("actual authorized scoped JSON bytes");
    let completed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .expect("actual producer clock").as_millis();
    let provenance = json!({
        "schema_id": "hsk.mt017_diagnostics_projection_provenance@1",
        "proof_nonce": proof_nonce,
        "projection_schema_id": "hsk.model_lane_diagnostics_projection@3",
        "artifact_sha256": hex::encode(Sha256::digest(&bytes)),
        "producer_test_id": "swarm_lane_diagnostics_backend_projection_matches_eventledger",
        "producer_status": "passed_all_backend_assertions",
        "producer_completed_at_unix_ms": u64::try_from(completed).expect("producer clock range"),
    });
    let root = surreal_test_store_support::canonical_artifacts_root_for_proof()
        .expect("verified canonical artifact root").join("handshake-test").join("wp1-final-audit");
    std::fs::create_dir_all(&root).expect("existing admitted artifact destination");
    let artifact = root.join("mt014_swarm_lane_diagnostics_projection.json");
    std::fs::write(&artifact, bytes).expect("actual projection artifact write");
    std::fs::write(artifact.with_extension("provenance.json"),
        serde_json::to_vec_pretty(&provenance).expect("original typed provenance bytes"))
        .expect("actual completed producer provenance write");
}
#[cfg(all(feature = "runtime-full", feature = "duckdb-flight-recorder"))]
mod routing_conservation {
    use super::*;
    use surrealdb::types::SurrealValue;
    use std::time::Duration;
    use handshake_core::flight_recorder::duckdb::DuckDbFlightRecorder;
    use handshake_core::llm::{boot, LlmClient};
    use handshake_core::model_runtime::{ModelRegistryStore, ScopedModelRegistryAuthority};
    use handshake_core::process_ledger::{
        production_process_sandbox_registry_async, LedgerDrainJoinOutcome,
        ProcessReclaimRuntime, ReclaimResourceScope,
    };
    use handshake_core::swarm_orchestration::events::DurableSwarmFrDrain;
    use handshake_core::swarm_orchestration::operator_chat::OperatorChatLaunchService;
    use handshake_core::swarm_orchestration::production_factory::{
        build_scoped_operator_chat_launch_service_with_sandbox_registry_and_lifecycle,
        CloudLaneFactoryConfig,
    };

    const DEADLINE: Duration = Duration::from_secs(30);

    struct ConfiguredRoutingRuntime {
        service: Arc<OperatorChatLaunchService>,
        local: Arc<dyn LlmClient>,
        recorder: Arc<dyn FlightRecorder>,
        process: ProcessReclaimRuntime,
        events: DurableSwarmFrDrain,
        _recorder_directory: tempfile::TempDir,
    }

    impl ConfiguredRoutingRuntime {
        async fn open(fixture: &mut DiagnosticsFixture) -> Result<Self, String> {
            if !boot::embedded_runtime_boot_requested_from_env().map_err(|error| error.to_string())? {
                return Err("routing diagnostics requires the existing genuine HANDSHAKE_LOCAL_MODEL_PATH/SHA256/BINDING configuration; no disabled or external compatibility model is accepted".into());
            }
            let exact = ExactResourceScopeAttribution::try_from_resource_scope(
                fixture.authenticated.as_ref().ok_or("public session absent")?
                    .scope.as_ref().ok_or("public workspace absent")?,
            ).map_err(|error| error.to_string())?;
            let root = surreal_test_store_support::canonical_artifacts_root_for_proof()
                .map_err(|error| error.to_string())?.join("WP-KERNEL-012").join("MT-172");
            std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
            let directory = tempfile::tempdir_in(&root).map_err(|error| error.to_string())?;
            let recorder: Arc<dyn FlightRecorder> = Arc::new(
                DuckDbFlightRecorder::new_on_path(&directory.path().join("routing.duckdb"), 7)
                    .map_err(|error| error.to_string())?,
            );
            let registry = production_process_sandbox_registry_async().await
                .map_err(|error| error.to_string())?;
            let lease = fixture.runtime_lease.take().ok_or("actual activation lease absent")?;
            let activated_descriptor = lease.descriptor().clone();
            let storage = fixture.isolated.storage().clone();
            let process = ProcessReclaimRuntime::production_with_lease(
                storage.clone(), ReclaimResourceScope::from_exact(&exact)
                    .map_err(|error| error.to_string())?, None, registry.clone(), lease, DEADLINE,
            ).await.map_err(|error| error.to_string())?;
            assert_eq!(process.runtime_instance(), &activated_descriptor,
                "configured runtime retains the actual publication lease identity");
            let local = boot::resolve_default_llm_client(
                recorder.clone(), Some(process.ledger().ledger()),
                Some(ScopedModelRegistryAuthority::new(ModelRegistryStore::new(storage.clone()), exact.clone())),
                Some(process.runtime_instance().clone()),
            ).await;
            let catalog = local.model_catalog();
            let ready = catalog.as_ref().and_then(|catalog| catalog.entry(&local.selected_model_id()))
                .is_some_and(|entry| entry.ready && entry.default_selectable
                    && matches!(entry.runtime_binding.as_str(), "candle" | "llama_cpp"));
            let (service, events) = build_scoped_operator_chat_launch_service_with_sandbox_registry_and_lifecycle(
                storage.clone(), recorder.clone(), catalog, process.ledger(), process.reclaim(),
                CloudLaneFactoryConfig::unconfigured(), Some(registry), None,
                storage.resource_access_lifecycle(), exact, Uuid::now_v7(),
            );
            let owner = Self { service, local, recorder, process, events, _recorder_directory: directory };
            if !ready {
                let cleanup = owner.shutdown().await;
                return Err(format!("configured local model did not publish a real ready completion catalog; cleanup={cleanup:?}"));
            }
            Ok(owner)
        }

        fn mounted_router(&self, fixture: &DiagnosticsFixture) -> Router {
            let scope = fixture.authenticated.as_ref().expect("actual account")
                .scope.as_ref().expect("actual workspace");
            let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope)
                .expect("actual mounted scope");
            let state = handshake_core::api::operator_chat::OperatorChatState::production()
                .with_launch_service(self.service.clone())
                .with_account_bootstrap(fixture.bootstrap.as_ref().expect("same native bootstrap").clone())
                .with_catalog(self.local.model_catalog().expect("actual ready catalog remains published"))
                .with_recorder(self.recorder.clone());
            handshake_core::api::operator_chat::scoped_routes(state)
                .layer(axum::Extension(ProductLocalResourceScope::from_exact(exact)
                    .expect("actual server-owned product scope")))
                .layer(axum::Extension(fixture.isolated.storage().resource_access_lifecycle()))
        }
        async fn shutdown(self) -> Result<(), String> {
            let sessions = self.service.coordinator().drain_all().await;
            let local = self.local.shutdown_gracefully().await;
            let events = self.events.drain_and_join(DEADLINE).await;
            let process = self.process.shutdown_and_drain(DEADLINE).await;
            if sessions.is_err() || local.is_err() || !events || !process.reclaim_task_quiesced
                || !process.lease_released
                || !matches!(&process.ledger, LedgerDrainJoinOutcome::Flushed | LedgerDrainJoinOutcome::AlreadyDrained)
            {
                let error = format!("routing owner retirement incomplete: sessions={sessions:?}; local={local:?}; events={events}; process={process:?}");
                std::mem::forget(self);
                return Err(error);
            }
            Ok(())
        }
    }
    use handshake_core::swarm_orchestration::model_lane::{
        DexterityLaunchAdapterRequest, ModelLanePromotionOutcome, ModelLaneRoutingPolicy,
        ModelLaneRoutingTestCorruption, ModelLaneRunRecord, ModelLaneMessageRecord,
        NewModelLanePromotionDecision,
    };
    use handshake_core::swarm_orchestration::operator_chat::{OperatorChatLaneKind, OperatorChatSelection};
    use handshake_core::swarm_orchestration::routing::{
        ModelLaneRoutingAuthority, ModelLaneRoutingDispatchTarget, ModelLaneRoutingStageLaunchPlan,
    };
    use handshake_core::swarm_orchestration::routing_execution::{
        ModelLaneRoutingExecutionContext, ModelLaneRoutingExecutionStatus, ModelLaneRoutingStageLaunch,
    };
    use handshake_core::test_harness::ac9_role_authority::Ac9RoleAuthorityFixture;

    fn owner_creation_request(fixture: &DiagnosticsFixture) -> AuthorizationRequest {
        let authenticated = fixture.authenticated.as_ref().expect("actual public session");
        AuthorizationRequest {
            session_token: authenticated.session_token.clone(),
            channel_binding_hash: Some(hex::encode(Sha256::digest(
                fixture.native_channel.as_ref().expect("actual native channel").token.as_bytes(),
            ))),
            capability_id: "fs.write".into(), resource_kind: ResourceKind::Workspace,
            external_resource_id: authenticated.workspace_id.clone(), action: ResourceAction::Create,
        }
    }

    fn local_launch(
        runtime: &ConfiguredRoutingRuntime,
        run: &NewModelLaneRun,
        lane_id: &str,
    ) -> ModelLaneRoutingStageLaunch {
        let selection = OperatorChatSelection {
            engine_profile: None, engine_profile_session: None,
            lane_kind: OperatorChatLaneKind::Local,
            model_id: runtime.local.selected_model_id(), cloud_provider: None, cli_provider: None,
            working_dir: runtime._recorder_directory.path().to_str().expect("owned runtime directory is UTF-8").into(),
            worktree_id: None, prompt: "Use the actual persisted routing inputs to produce a short candidate.".into(),
            owner_session: run.owner_session.clone(), parent_session_id: run.coordinator_session_id.clone(),
            work_packet_id: run.work_packet_id.clone(), micro_task_id: run.micro_task_id.clone(),
        };
        let mut request = runtime.service.build_spawn_request(&selection)
            .expect("genuine ready catalog builds the local model request");
        request.owner_wp = run.work_packet_id.clone();
        let contract = request.dexterity_launch.as_mut().expect("actual Dexterity launch contract");
        contract.run_id = run.run_id.clone();
        contract.lane_id = lane_id.into();
        contract.trace_id = run.trace_id.clone();
        contract.run_span_id = run.run_span_id.clone();
        contract.lane_span_id = format!("span-{lane_id}");
        contract.routing_policy = run.routing_policy.clone();
        contract.context_bundle_id = run.context_bundle_id.clone();
        contract.event_ledger_stream_id = run.event_ledger_stream_id.clone();
        contract.artifact_namespace = run.artifact_namespace.clone();
        contract.task_board_id = run.task_board_id.clone().expect("actual run board");
        contract.locus_binding_ref = run.locus_binding.as_ref().expect("actual run locus").locus_binding_ref.clone();
        contract.memory_pack_ref = run.memory_pack_ref.clone();
        contract.memory_pack_hash = run.memory_pack_hash.clone();
        contract.determinism_mode = run.determinism_mode.clone();
        contract.budget_summary_ref = run.budget_summary_ref.clone();
        contract.procedural_review_status = run.procedural_review_status.clone();
        let model_id = request.instance_id.model_id.to_string();
        ModelLaneRoutingStageLaunch {
            stage_id: "validation-candidate".into(), expected_run_id: run.run_id.clone(),
            expected_lane_id: lane_id.into(), expected_model_id: model_id,
            expected_provider: request.provider, authority_lane_id: None,
            generate_request: Some(handshake_core::model_runtime::GenerateRequest {
                id: request.instance_id.model_id, prompt: selection.prompt.into(), sampling: Default::default(),
                lora_overrides: vec![], steering_overrides: vec![], kv_prefix_handle: None,
                cancel: Default::default(), max_tokens: 128, stop_sequences: vec![],
                speculative_mode: None, structured_decoding: None,
            }),
            request: Some(request),
        }
    }

    fn selecting_candidate(
        run: &ModelLaneRunRecord,
        message: &ModelLaneMessageRecord,
        payload: &NewModelLaneContextBundleArtifactBinding,
        execution_id: &str,
        launch: &ModelLaneRoutingStageLaunch,
        destination_id: &str,
    ) -> NewModelLanePromotionDecision {
        NewModelLanePromotionDecision {
            decision_id: format!("decision-{execution_id}"), run_id: run.run_id.clone(),
            trace_id: run.trace_id.clone(), decision_span_id: format!("span-decision-{execution_id}"),
            parent_span_id: Some(message.message_span_id.clone()), linked_span_contexts: vec![message.message_span_id.clone()],
            coordinator_session_id: run.coordinator_session_id.clone(), routing_policy: ModelLaneRoutingPolicy::ValidatorLane,
            routing_launch_plan: vec![
                ModelLaneRoutingStageLaunchPlan {
                    stage_id: "validation-candidate".into(), dispatch_target: ModelLaneRoutingDispatchTarget::LocalModel,
                    lane_id: Some(launch.expected_lane_id.clone()), model_id: Some(launch.expected_model_id.clone()),
                    provider: launch.expected_provider,
                },
                ModelLaneRoutingStageLaunchPlan {
                    stage_id: "validator-verdict".into(), dispatch_target: ModelLaneRoutingDispatchTarget::Validator,
                    lane_id: Some(destination_id.into()), model_id: None, provider: None,
                },
            ],
            input_refs: vec![format!("model-lane-message://{}", message.message_id)],
            selected_input_refs: vec![format!("model-lane-message://{}", message.message_id)], rejected_input_refs: vec![],
            validator_authority_ref: None, operator_authority_ref: None,
            expected_event_ledger_aggregate_type: "model_lane_message".into(),
            expected_event_ledger_aggregate_id: message.message_id.clone(), expected_event_ledger_version: message.event_stream_version,
            base_snapshot_ref: "not-applicable".into(), current_base_snapshot_ref: "not-applicable".into(),
            state_vector: "not-applicable".into(), current_state_vector: "not-applicable".into(),
            schema_id: "hsk.model_lane_message@1".into(),
            deterministic_tie_break_rule: "lexicographic_selected_ref_then_lowest_event_seq".into(),
            promotion_gate_ref: format!("promotion-gate://{execution_id}"),
            promotion_receipt_ref: Some(format!("promotion-receipt://{execution_id}")),
            promoted_artifact_ref: Some(payload.artifact_ref.clone()), promoted_artifact_sha256: Some(payload.artifact_sha256.clone()),
            promoted_artifact_version: Some("1".into()), direct_authority_mutation_attempt_ref: None,
            event_ledger_stream_id: run.event_ledger_stream_id.clone(), work_packet_id: run.work_packet_id.clone(),
            micro_task_id: run.micro_task_id.clone(), task_board_id: run.task_board_id.clone(), owner_session: run.owner_session.clone(),
            idempotency_key: format!("idem-decision-{execution_id}"), replay_order_key: format!("decision-{execution_id}"),
            recovery_hint_ref: Some("usermanual://model-lane/promotion".into()), created_at_utc: chrono::Utc::now().to_rfc3339(),
            diagnostic_payload: json!({"case": "actual routing diagnostics producer"}),
        }
    }

    fn destination_request(
        run: &ModelLaneRunRecord,
        input: &CanonicalDiagnosticsInputs,
        destination_id: &str,
        producer_instance: &str,
    ) -> DexterityLaunchAdapterRequest {
        serde_json::from_value(json!({
            "adapter_kind": "validator", "run_id": run.run_id, "lane_id": destination_id,
            "trace_id": run.trace_id, "run_span_id": run.run_span_id, "lane_span_id": format!("span-{destination_id}"),
            "coordinator_session_id": run.coordinator_session_id, "routing_policy": run.routing_policy,
            "context_bundle_id": run.context_bundle_id, "event_ledger_stream_id": run.event_ledger_stream_id,
            "artifact_namespace": run.artifact_namespace, "work_packet_id": run.work_packet_id,
            "micro_task_id": run.micro_task_id, "task_board_id": run.task_board_id, "owner_session": run.owner_session,
            "locus_binding_ref": run.locus_binding.as_ref().expect("actual run locus").locus_binding_ref,
            "role": "validator_runner", "session_id": producer_instance, "model_session_id": producer_instance,
            "extra_capability_token_ids": [], "requested_tool_capability_tokens": [],
            "tool_gate_decision_refs": input.lane.tool_gate_decision_refs,
            "restart_generation": 0, "memory_pack_ref": run.memory_pack_ref, "memory_pack_hash": run.memory_pack_hash,
            "determinism_mode": run.determinism_mode, "budget_summary_ref": run.budget_summary_ref,
            "selected_model_id": run.selected_model_id, "candidate_model_ids": run.candidate_model_ids,
            "procedural_review_status": run.procedural_review_status, "rejection_reason_refs": run.rejection_reason_refs,
        })).expect("typed logical destination request with actual run and retained producer attribution")
    }

    async fn routing_receipts(fixture: &DiagnosticsFixture, execution_id: &str) -> Vec<(String, i64)> {
        let read = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
        let store = fixture.model_lane_store();
        let Some(snapshot) = read.run_with_configured_registry(fixture.capabilities.clone(),
            store.routing_execution_snapshot(execution_id)).await.expect("canonical receipt selection") else {
            return Vec::new();
        };
        let mut targets = vec![("model_lane_routing_execution", execution_id.to_owned())];
        for stage in snapshot.stages.values() {
            assert!(stage.attempt <= 4096, "canonical routing reader is bounded");
            for attempt in 0..=stage.attempt {
                targets.push(("model_lane_routing_stage_attempt",
                    format!("{execution_id}:{}:{attempt}", stage.stage_id)));
                targets.push(("model_lane_routing_outbox",
                    format!("routing-command:{execution_id}:{}:{attempt}", stage.stage_id)));
            }
        }
        let mut receipts = Vec::new();
        for (kind, id) in targets {
            let events = read.run_with_configured_registry(fixture.capabilities.clone(),
                store.test_routing_execution_receipts(execution_id, kind, &id)).await
                .expect("actual selected-execution receipt history");
            for event in events {
                assert_eq!(event.aggregate_type, kind);
                assert_eq!(event.aggregate_id, id);
                assert!(event.event_sequence > 0);
                receipts.push((event.event_id, event.event_sequence));
            }
        }
        receipts.sort();
        assert!(receipts.contains(&(snapshot.event_ledger_event_id.clone(), snapshot.event_ledger_seq)),
            "the positive execution receipt must be visible in canonical history");
        for stage in snapshot.stages.values().filter(|stage| stage.event_ledger_seq > 0) {
            assert!(receipts.contains(&(stage.event_ledger_event_id.clone(), stage.event_ledger_seq)),
                "every current attempt receipt must be visible in canonical history");
        }
        let mut unique = receipts.clone();
        unique.dedup();
        assert_eq!(unique, receipts, "receipt queries cannot duplicate an event");
        receipts
    }
    /// The product gives this one reason to every execution with a failed terminal stage. The stage says why it failed.
    const FAILED_STAGE_REASON: &str = "canonical routing terminal stage failed";
    fn assert_three_routing_families(
        projection: &ModelLaneDiagnosticsProjection,
        execution_ids: &[String],
        validator_ref: &str,
    ) {
        assert_eq!(projection.routing_executions.len(), 3);
        let failed = projection.routing_executions.iter().find(|row| row.execution_id == execution_ids[0])
            .expect("actual authority failure is projected");
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.failure_reason.as_deref(), Some(FAILED_STAGE_REASON));
        let refused = failed.stages.iter().find(|stage| stage.stage_id == "validator-verdict")
            .expect("the failed authority stage is projected");
        assert_eq!(refused.state, "failed");
        assert!(refused.detail.as_deref().is_some_and(|detail| detail.starts_with("authority lane ")
            && detail.ends_with(" does not match Validator")), "{refused:?}");
        let cancelled = projection.routing_executions.iter().find(|row| row.execution_id == execution_ids[1])
            .expect("actual cancellation is projected");
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.cancel_reason.as_deref(), Some("operator cancelled MT-017 diagnostics execution"));
        assert!(cancelled.stages.iter().all(|stage| matches!(stage.outbox.status.as_str(), "acked" | "cancelled")));
        let awaiting = projection.routing_executions.iter().find(|row| row.execution_id == execution_ids[2])
            .expect("actual awaiting authority execution is projected");
        assert_eq!(awaiting.status, "awaiting_authority");
        assert!(awaiting.revision >= 4);
        assert!(awaiting.failure_reason.is_none());
        assert!(awaiting.cancel_reason.is_none());
        assert_eq!(awaiting.validator_authority_ref.as_deref(), Some(validator_ref));
        assert!(!awaiting.selecting_decision_event_id.is_empty());
        assert!(awaiting.selecting_decision_event_seq > 0);
        assert!(!awaiting.event_ledger_event_id.is_empty());
        assert!(awaiting.event_ledger_seq > 0);
        let candidate = awaiting.stages.iter().find(|stage| stage.stage_id == "validation-candidate")
            .expect("real successful local candidate is projected");
        assert_eq!(candidate.state, "succeeded");
        assert_eq!(candidate.outbox.status, "acked");
        assert!(candidate.output_ref.is_some());
        assert!(candidate.output_message_ref.is_some());
        assert!(candidate.output_sha256.is_some());
        let authority = awaiting.stages.iter().find(|stage| stage.stage_id == "validator-verdict")
            .expect("real awaiting authority stage is projected");
        assert_eq!(authority.state, "awaiting_authority");
        assert_eq!(authority.dependency_stage_ids, vec!["validation-candidate"]);
        assert_eq!(authority.outbox.status, "claimed");
        assert!(authority.lease_owner.is_some());
        assert!(authority.fencing_token.is_some());
        assert!(authority.lease_expires_at_unix_ms.is_some());
        assert_eq!(authority.outbox.lease_owner, authority.lease_owner);
        assert_eq!(authority.outbox.fencing_token, authority.fencing_token);
        assert_eq!(authority.outbox.lease_expires_at_unix_ms, authority.lease_expires_at_unix_ms);
        assert!(authority.authority_request_message_ref.is_some());
        assert!(authority.authority_ref.is_some());
        assert!(!authority.event_ledger_event_id.is_empty());
        assert!(!authority.outbox.event_ledger_event_id.is_empty());
    }

    #[derive(Debug, surrealdb::types::SurrealValue)]
    struct RoutingAclBinding { execution_id: String }
    #[derive(Debug, surrealdb::types::SurrealValue)]
    struct RoutingAclRow { execution_id: String }

    async fn assert_original_create_cannot_mutate_routing_rows(
        fixture: &DiagnosticsFixture, store: &ModelLaneStore, execution_id: &str,
    ) {
        let read = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
        let create = fixture.authorized_operation(ResourceAction::Create, "fs.write").await;
        let before = read.run_with_configured_registry(fixture.capabilities.clone(), store.routing_execution_snapshot(execution_id)).await.expect("canonical before ACL probe");
        let receipts = routing_receipts(fixture, execution_id).await;
        for query in [
            "UPDATE model_lane_routing_execution SET revision += 1000 WHERE execution_id = $execution_id RETURN AFTER;",
            "UPDATE model_lane_routing_stage_attempt SET state = 'cancelled' WHERE execution_id = $execution_id RETURN AFTER;",
            "UPDATE model_lane_routing_outbox SET status = 'cancelled' WHERE execution_id = $execution_id RETURN AFTER;",
        ] {
            let bindings = RoutingAclBinding { execution_id: execution_id.into() };
            let denied = create.run_with_configured_registry(fixture.capabilities.clone(), async {
                Ok(fixture.isolated.storage().with_data_operation(|database| Box::pin(async move {
                    database.query_values::<RoutingAclRow, _>(query, bindings).await
                })).await?)
            }).await.expect("valid signed record-user ACL probe must settle without a query error");
            assert!(denied.is_empty(), "original Create must not mutate an existing routing row: {query}");
        }
        assert_eq!(read.run_with_configured_registry(fixture.capabilities.clone(), store.routing_execution_snapshot(execution_id)).await.expect("canonical after ACL probe"), before);
        assert_eq!(routing_receipts(fixture, execution_id).await, receipts,
            "denied authenticated ACL probes cannot append authority receipts");
    }
    async fn mounted_post(
        router: &Router, path: &str, body: &Value,
        session: Option<&str>, channel: Option<&str>, workspace_assertion: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method("POST").uri(path)
            .header("content-type", "application/json");
        if let Some(value) = session { request = request.header("x-hsk-session-token", value); }
        if let Some(value) = channel { request = request.header("x-hsk-channel-binding-token", value); }
        if let Some(value) = workspace_assertion {
            request = request.header(handshake_core::api::account_scope::WORKSPACE_HEADER, value);
        }
        let response = router.clone().oneshot(request.body(Body::from(
            serde_json::to_vec(body).expect("serialize actual lifecycle request"),
        )).expect("construct mounted request")).await.expect("dispatch existing mounted route");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 128 * 1024).await.expect("bounded mounted response");
        (status, serde_json::from_slice(&bytes).expect("mounted JSON contract"))
    }

    async fn promotion_receipts(
        fixture: &DiagnosticsFixture, run_id: &str, kind: &str, id: &str,
    ) -> Vec<handshake_core::swarm_orchestration::model_lane::ModelLaneLedgerReceipt> {
        let read = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
        let store = fixture.model_lane_store();
        read.run_with_configured_registry(fixture.capabilities.clone(),
            store.test_promotion_receipts(run_id, kind, id)).await
            .expect("actual selected native Read returns complete canonical promotion receipt history")
    }
    async fn mounted_witness(
        fixture: &DiagnosticsFixture, execution_id: &str,
    ) -> (Option<handshake_core::swarm_orchestration::routing_execution::ModelLaneRoutingExecutionState>, Vec<(String, i64)>) {
        let read = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
        let store = fixture.model_lane_store();
        let snapshot = read.run_with_configured_registry(fixture.capabilities.clone(),
            store.routing_execution_snapshot(execution_id)).await.expect("independent canonical mounted snapshot");
        let receipts = routing_receipts(fixture, execution_id).await;
        if snapshot.is_some() {
            assert!(!receipts.is_empty(), "positive canonical history prevents vacuous denial controls");
        }
        (snapshot, receipts)
    }

    fn mounted_selection(runtime: &ConfiguredRoutingRuntime, run: &ModelLaneRunRecord) -> OperatorChatSelection {
        OperatorChatSelection {
            engine_profile: None, engine_profile_session: None,
            lane_kind: OperatorChatLaneKind::Local, model_id: runtime.local.selected_model_id(),
            cloud_provider: None, cli_provider: None,
            working_dir: runtime._recorder_directory.path().to_str().expect("owned runtime directory is UTF-8").into(),
            worktree_id: None, prompt: "Use the actual persisted routing inputs to produce a short candidate.".into(),
            owner_session: run.owner_session.clone(), parent_session_id: run.coordinator_session_id.clone(),
            work_packet_id: run.work_packet_id.clone(), micro_task_id: run.micro_task_id.clone(),
        }
    }

    async fn assert_revoked_native_session_denial(
        fixture: &DiagnosticsFixture, router: &Router, body: &Value, execution_id: &str,
    ) {
        let before = mounted_witness(fixture, execution_id).await;
        let channel = &fixture.native_channel.as_ref().expect("owned native channel").token;
        let (bootstrap_router, activation) = fixture.router();
        let login = router_json(&bootstrap_router, "POST", "/authority/login", channel, None, json!({
            "account_name": "Synthetic isolated diagnostics operator",
            "password": "Synthetic isolated diagnostics password without external access",
        })).await;
        assert_eq!(login.0, StatusCode::OK, "real secondary login, no supplied grant or session identity");
        let issued = router_json(&bootstrap_router, "POST", "/authority/session", channel, None, json!({
            "account_id": string(&login.1, "account_id"),
            "principal_id": string(&login.1, "principal_id"),
            "access_space_id": string(&login.1, "access_space_id"),
            "authentication_token": string(&login.1, "token"),
        })).await;
        assert_eq!(issued.0, StatusCode::OK, "native exchange issued the actual secondary credential");
        let secondary_token = string(&issued.1, "session_token").to_owned();
        let original = ExactResourceScopeAttribution::try_from_resource_scope(
            fixture.authenticated.as_ref().unwrap().scope.as_ref().unwrap()).unwrap();
        assert_ne!(string(&issued.1, "session_id"), original.authenticated_session_id.to_string());
        let result = std::panic::AssertUnwindSafe(async {
            assert_eq!(router_json(&bootstrap_router, "GET", "/authority/session", channel,
                Some(&secondary_token), Value::Null).await.0, StatusCode::OK,
                "the counterfactual credential genuinely authenticates before revocation");
            let wrong_scope = mounted_post(router, "/operator-chat/routing/recover", body,
                Some(&secondary_token), Some(channel), None).await;
            assert_eq!(wrong_scope.0, StatusCode::FORBIDDEN,
                "authenticated different session cannot replace the mounted five-field scope");
            assert_eq!(mounted_witness(fixture, execution_id).await, before);
            let retired = router_json(&bootstrap_router, "POST", "/authority/logout", channel,
                Some(&secondary_token), Value::Null).await;
            assert_eq!(retired.0, StatusCode::OK, "native logout revokes the actual secondary session");
            let denied = mounted_post(router, "/operator-chat/routing/recover", body,
                Some(&secondary_token), Some(channel), None).await;
            assert_eq!(denied.0, StatusCode::FORBIDDEN,
                "the same revoked credential gets the constant native authority denial before scope or mutation");
            assert_eq!(denied.1, json!({"error": "HSK-403-PROTECTED-RESOURCE"}));
            assert_eq!(mounted_witness(fixture, execution_id).await, before);
        }).catch_unwind().await;
        let cleanup = std::panic::AssertUnwindSafe(router_json(&bootstrap_router, "POST", "/authority/logout",
            channel, Some(&secondary_token), Value::Null)).catch_unwind().await;
        if !matches!(&cleanup, Ok((status, body)) if *status == StatusCode::OK || (*status == StatusCode::FORBIDDEN && *body == json!({"error": "HSK-403-PROTECTED-RESOURCE"}))) {
            std::panic::panic_any(DiagnosticsFailure { primary: result.err(), cleanup: CleanupReport {
                failures: vec![CleanupFailure { stage: "secondary native session retirement",
                    cause: Box::new((bootstrap_router, channel.clone(), cleanup)) }],
                unresolved_vault: Some(AuthenticatedWorkspace { session_token: secondary_token,
                    workspace_id: fixture.authenticated.as_ref().unwrap().workspace_id.clone(), scope: None }),
            }});
        }
        drop(activation);
        if let Err(primary) = result { std::panic::resume_unwind(primary); }
    }

    async fn exercise_existing_mounted_routes(
        fixture: &DiagnosticsFixture,
        runtime: &ConfiguredRoutingRuntime,
        role_owner: &Ac9RoleAuthorityFixture,
    ) -> Vec<String> {
        use handshake_core::swarm_orchestration::model_lane::{
            ModelLaneAuthority, ModelLaneMessageKind, ModelLaneRoutingMetadata,
        };
        use handshake_core::swarm_orchestration::operator_chat::{
            OperatorChatRoutingAuthorityRequest, OperatorChatRoutingLifecycleRequest,
            OperatorChatRoutingStageRequest,
        };
        use handshake_core::swarm_orchestration::routing_execution::{
            ModelLaneRoutingDispatchBatch, ModelLaneRoutingStageStateKind,
        };
        let router = runtime.mounted_router(fixture);
        let session = &fixture.authenticated.as_ref().expect("actual issued native session").session_token;
        let channel = &fixture.native_channel.as_ref().expect("actual signed native channel").token;
        let bootstrap = fixture.bootstrap.as_ref().expect("same actual bootstrap");
        let store = fixture.model_lane_store();
        let create = fixture.authorized_operation(ResourceAction::Create, "fs.write").await;
        let read = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
        let mut completed = Vec::new();
        let mut previous_request: Option<OperatorChatRoutingLifecycleRequest> = None;
        for case in ["completed", "cancelled", "injected-post-ack-failure", "injected-final-service-validation-failure"] {
            let mut input = CanonicalDiagnosticsInputs::new(fixture);
            input.run.routing_policy = ModelLaneRoutingPolicy::OperatorLane.as_str().into();
            input.payload.payload_json = json!({"artifact_version": "1", "verdict": "approved"});
            let hash = hex::encode(Sha256::digest(serde_json::to_vec(&input.payload.payload_json).unwrap()));
            input.payload.artifact_sha256 = hash.clone();
            input.payload.content_hash = hash.clone();
            input.message.payload_sha256 = hash;
            record_and_replay_identical_inputs(fixture, &input).await;
            let seed = read.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(&input.run.run_id))
                .await.expect("actual new OperatorLane run");
            let run = seed.run;
            let lane = seed.lanes.iter().find(|lane| lane.lane_id == input.lane.lane_id).unwrap();
            let message = seed.messages.iter().find(|message| message.message_id == input.message.message_id).unwrap();
            let execution_id = format!("mounted-routing-{case}-{}", Uuid::now_v7());
            let local_lane_id = format!("mounted-candidate-{execution_id}");
            let mut launch = local_launch(runtime, &run.inner, &local_lane_id);
            launch.stage_id = "operator-candidate".into();
            let mut candidate = selecting_candidate(&run, message, &input.payload,
                &execution_id, &launch, &lane.lane_id);
            candidate.routing_policy = ModelLaneRoutingPolicy::OperatorLane;
            candidate.routing_launch_plan[0].stage_id = "operator-candidate".into();
            candidate.routing_launch_plan[1].stage_id = "operator-decision".into();
            candidate.routing_launch_plan[1].dispatch_target = ModelLaneRoutingDispatchTarget::Operator;
            let artifact = create.run_with_configured_registry(fixture.capabilities.clone(),
                store.record_context_bundle_artifact_binding(input.payload.clone())).await.unwrap();
            let policy = ".GOV/task_packets/WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1/MT-017.json#/ac9_current_surreal_two_author_source_admission_20261015/pure_role_authority_five_new_path_source_admission_20261015/actual_closed_handoff/exact_full_contract";
            let retention = handshake_role_authority::domain::RetentionBinding {
                policy_ref: policy.into(), authority_class: "Owner".into(), replay_policy_ref: policy.into(),
                artifact_retention_ttl_days: None,
            };
            let task = json!({"format_version": 1, "task_id": execution_id, "claimed_revision": 1,
                "operations": [
                    {"tool": "delegate_workspace_read", "resource_kind": "workspace",
                     "external_resource_id": fixture.authenticated.as_ref().unwrap().workspace_id,
                     "action": "read", "capability_id": "fs.read"},
                    {"tool": "delegate_workspace_create", "resource_kind": "workspace",
                     "external_resource_id": fixture.authenticated.as_ref().unwrap().workspace_id,
                     "action": "create", "capability_id": "fs.write"}
                ]});
            let roles = create.run_with_configured_registry(fixture.capabilities.clone(),
                role_owner.produce_for_candidate(bootstrap, store.clone(), owner_creation_request(fixture),
                    &run, lane, &artifact, &candidate, retention.clone(), retention, task)).await
                .expect("same retained CLI runtime produces real evidence for this OperatorLane plan");
            let selectors = roles.selectors();
            candidate.operator_authority_ref = Some(selectors.operator.evidence_ref.as_str().into());
            candidate.validator_authority_ref = Some(selectors.validator.evidence_ref.as_str().into());
            let promotion_operation = Uuid::now_v7();
            let decision = create.run_with_configured_registry(fixture.capabilities.clone(),
                roles.record_promotion_decision(bootstrap, owner_creation_request(fixture), promotion_operation,
                    candidate.clone())).await.expect("sealed genuine selecting-decision producer");
            assert_eq!(decision.outcome, ModelLanePromotionOutcome::Approved);
            assert!(decision.event_ledger_seq > 0);
            let promotion_history = promotion_receipts(fixture, &run.run_id, "promotion_decision", &decision.decision_id).await;
            assert!(promotion_history.iter().any(|event| event.event_id == decision.event_ledger_event_id
                && event.event_sequence == decision.event_ledger_seq),
                "actual selecting-decision receipt is independently visible before denial controls");
            let current_consumption_history = promotion_receipts(fixture, &run.run_id, "role_evidence_consumption", &promotion_operation.to_string()).await;
            assert_eq!(current_consumption_history.len(), 1, "one actual CURRENT consumption is canonically published for the real selecting producer");
            let decision_receipt = promotion_history.iter().find(|event| event.event_id == decision.event_ledger_event_id)
                .expect("canonical selecting receipt remains present");
            assert_eq!(decision_receipt.payload["promotion_consumption_operation_id"], promotion_operation.to_string());
            assert_eq!(decision_receipt.payload["promotion_consumption_event_id"], current_consumption_history[0].event_id,
                "canonical decision ledger binds the newly published current consumption, independently from initial lineage");
            let current = &current_consumption_history[0].payload;
            assert_eq!(current["schema_id"], "handshake.role-promotion-consumption@1");
            assert_eq!(current["operation_id"], promotion_operation.to_string());
            assert_eq!(current["decision_id"], decision.decision_id);
            let targets = current["targets"].as_array().expect("actual two TxChecked role targets");
            assert_eq!(targets.len(), 2);
            for selector in [&selectors.operator, &selectors.validator] {
                let target_event = selector.evidence_ref.as_str().strip_prefix("eventledger://role-authority/")
                    .expect("real canonical role receipt reference");
                assert!(targets.iter().any(|target| target["event_id"] == target_event));
            }
            if case == "completed" {
                assert!(create.run_with_configured_registry(fixture.capabilities.clone(), store.record_promotion_decision(
                    bootstrap, owner_creation_request(fixture), Uuid::now_v7(), selectors.clone(), candidate.clone(),
                )).await.is_err(), "plain selectors cannot replace opaque protected-read custody");
                assert_eq!(promotion_receipts(fixture, &run.run_id, "promotion_decision", &decision.decision_id).await, promotion_history,
                    "unsealed promotion cannot append canonical decision history");
                let mut wrong_action = owner_creation_request(fixture);
                wrong_action.action = ResourceAction::Read;
                wrong_action.capability_id = "fs.read".into();
                assert!(read.run_with_configured_registry(fixture.capabilities.clone(), roles.record_promotion_decision(
                    bootstrap, wrong_action, Uuid::now_v7(), candidate.clone(),
                )).await.is_err(), "genuine Read cannot create a promotion decision");
                assert_eq!(promotion_receipts(fixture, &run.run_id, "promotion_decision", &decision.decision_id).await, promotion_history,
                    "wrong-authority promotion cannot append canonical decision history");
                let wrong_operation = Uuid::now_v7();
                let mut wrong_operation_candidate = candidate.clone();
                wrong_operation_candidate.decision_id = format!("wrong-current-operation-{}", Uuid::now_v7());
                wrong_operation_candidate.decision_span_id = format!("span-{}", wrong_operation_candidate.decision_id);
                wrong_operation_candidate.idempotency_key = format!("idem-{}", wrong_operation_candidate.decision_id);
                wrong_operation_candidate.replay_order_key = wrong_operation_candidate.decision_id.clone();
                let denied_decision_id = wrong_operation_candidate.decision_id.clone();
                let before_wrong_decision = promotion_receipts(fixture, &run.run_id, "promotion_decision", &denied_decision_id).await;
                let before_wrong_consumption = promotion_receipts(fixture, &run.run_id, "role_evidence_consumption", &wrong_operation.to_string()).await;
                assert!(before_wrong_decision.is_empty() && before_wrong_consumption.is_empty(),
                    "fresh unique attempted decision and current consumption have no prior canonical receipts");
                let wrong_operation_result = create.run_with_configured_registry(fixture.capabilities.clone(),
                    roles.record_promotion_decision_with_wrong_current_operation_for_test(
                        bootstrap, owner_creation_request(fixture), wrong_operation, wrong_operation_candidate,
                    )).await;
                assert!(wrong_operation_result.is_err(),
                    "real TxChecked current-consumption A cannot authorize the decision write under freshly authorized operation B");
                assert_eq!(promotion_receipts(fixture, &run.run_id, "promotion_decision", &denied_decision_id).await, before_wrong_decision);
                assert_eq!(promotion_receipts(fixture, &run.run_id, "role_evidence_consumption", &wrong_operation.to_string()).await, before_wrong_consumption,
                    "failed wrong-operation decision write rolls back the actual newly persisted current consumption A");
                let canonical_decisions = read.run_with_configured_registry(fixture.capabilities.clone(),
                    store.replay_promotion_decisions(&run.run_id)).await
                    .expect("independent canonical promotion readback after denied producers");
                assert_eq!(canonical_decisions, vec![decision.clone()],
                    "denied producer controls leave the sole real selecting decision unchanged");
                assert_eq!(promotion_receipts(fixture, &run.run_id, "promotion_decision", &decision.decision_id).await, promotion_history);
                assert_eq!(promotion_receipts(fixture, &run.run_id, "role_evidence_consumption", &promotion_operation.to_string()).await,
                    current_consumption_history, "all denied producer controls preserve the actual positive current-consumption history");
            }
            let request = OperatorChatRoutingLifecycleRequest {
                execution_id: execution_id.clone(), selecting_decision_id: decision.decision_id.clone(),
                authority: ModelLaneRoutingAuthority { cloud_consent_receipt_ref: None,
                    validator_authority_ref: decision.validator_authority_ref.clone(),
                    operator_authority_ref: decision.operator_authority_ref.clone() },
                context: ModelLaneRoutingExecutionContext {
                    run_id: run.run_id.clone(), trace_id: run.trace_id.clone(), run_span_id: run.run_span_id.clone(),
                    coordinator_session_id: run.coordinator_session_id.clone(),
                    locus_ref: run.locus_binding.as_ref().unwrap().locus_binding_ref.clone(),
                    work_packet_id: run.work_packet_id.clone().unwrap(), micro_task_id: run.micro_task_id.clone(),
                    task_board_id: run.task_board_id.clone().unwrap(), owner_session: run.owner_session.clone(),
                    initial_input_ref: format!("model-lane-message://{}", message.message_id),
                    initial_input_sha256: message.payload_sha256.clone(),
                },
                stages: vec![
                    OperatorChatRoutingStageRequest { stage_id: "operator-candidate".into(),
                        lane_id: Some(local_lane_id), selection: Some(mounted_selection(runtime, &run)), authority_lane_id: None },
                    OperatorChatRoutingStageRequest { stage_id: "operator-decision".into(),
                        lane_id: Some(lane.lane_id.clone()), selection: None, authority_lane_id: Some(lane.lane_id.clone()) },
                ],
            };
            let body = serde_json::to_value(&request).unwrap();
            let absent = mounted_witness(fixture, &execution_id).await;
            assert!(absent.0.is_none() && absent.1.is_empty());
            for (token, binding) in [(None, Some(channel.as_str())), (Some(session.as_str()), None),
                (Some(session.as_str()), Some("not-a-signed-native-channel"))] {
                let denied = mounted_post(&router, "/operator-chat/routing/lifecycle", &body, token, binding, None).await;
                assert_eq!(denied.0, StatusCode::FORBIDDEN);
                assert_eq!(denied.1, json!({"error": "HSK-403-PROTECTED-RESOURCE"}));
                assert_eq!(mounted_witness(fixture, &execution_id).await, absent);
            }
            let wrong_workspace = Uuid::now_v7().to_string();
            let denied = mounted_post(&router, "/operator-chat/routing/lifecycle", &body,
                Some(session), Some(channel), Some(&wrong_workspace)).await;
            assert_eq!(denied.0, StatusCode::FORBIDDEN);
            assert_eq!(denied.1["error"], handshake_core::api::account_scope::MISMATCHED_SCOPE_CODE);
            assert_eq!(mounted_witness(fixture, &execution_id).await, absent);

            // HTTP calls are outside every test-installed record-user operation.
            let executed = mounted_post(&router, "/operator-chat/routing/lifecycle", &body,
                Some(session), Some(channel), None).await;
            assert_eq!(executed.0, StatusCode::OK, "real mounted Create+Update lifecycle");
            let executed: ModelLaneRoutingDispatchBatch = serde_json::from_value(executed.1).unwrap();
            assert_eq!(executed.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
            let before = mounted_witness(fixture, &execution_id).await;
            assert_eq!(before.0.as_ref(), Some(&executed.execution));
            for (path, denied_body) in [
                ("/operator-chat/routing/recover", body.clone()),
                ("/operator-chat/routing/cancel", json!({"execution_id": execution_id, "reason": "native denial control"})),
            ] {
                let denied = mounted_post(&router, path, &denied_body, None, Some(channel), None).await;
                assert_eq!(denied.0, StatusCode::FORBIDDEN);
                assert_eq!(denied.1, json!({"error": "HSK-403-PROTECTED-RESOURCE"}));
                assert_eq!(mounted_witness(fixture, &execution_id).await, before);
            }
            assert_revoked_native_session_denial(fixture, &router, &body, &execution_id).await;
            let recovered = mounted_post(&router, "/operator-chat/routing/recover", &body,
                Some(session), Some(channel), None).await;
            assert_eq!(recovered.0, StatusCode::OK);
            let recovered: ModelLaneRoutingDispatchBatch = serde_json::from_value(recovered.1).unwrap();
            assert_eq!(recovered.execution, before.0.clone().unwrap(), "recovery preserves an unexpired authority wait");
            assert_eq!(mounted_witness(fixture, &execution_id).await, before);
            if case == "cancelled" {
                let reason = "operator cancelled actual mounted lifecycle";
                let cancelled = mounted_post(&router, "/operator-chat/routing/cancel",
                    &json!({"execution_id": execution_id, "reason": reason}), Some(session), Some(channel), None).await;
                assert_eq!(cancelled.0, StatusCode::OK);
                let cancelled: handshake_core::swarm_orchestration::routing_execution::ModelLaneRoutingExecutionState =
                    serde_json::from_value(cancelled.1).unwrap();
                assert_eq!(cancelled.status, ModelLaneRoutingExecutionStatus::Cancelled);
                assert_eq!(cancelled.cancel_reason.as_deref(), Some(reason));
                assert_eq!(cancelled.stages["operator-decision"].state, ModelLaneRoutingStageStateKind::Cancelled);
                assert!(cancelled.revision > before.0.as_ref().unwrap().revision);
                assert_eq!(mounted_witness(fixture, &execution_id).await.0, Some(cancelled));
            } else {
                let waiting = before.0.as_ref().unwrap();
                let stage = &waiting.stages["operator-decision"];
                let request_id = stage.authority_request_message_ref.as_ref().expect("real causal authority request");
                let current = read.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(&run.run_id))
                    .await.expect("canonical causal message read");
                let causal = current.messages.iter().find(|message| &message.message_id == request_id).unwrap();
                let mut response = input.message.clone();
                response.message_id = format!("mounted-owner-response-{}", Uuid::now_v7());
                response.message_span_id = format!("span-{}", response.message_id);
                response.parent_span_id = Some(causal.message_span_id.clone());
                response.linked_span_contexts = vec![causal.message_span_id.clone()];
                response.from_lane_id = stage.lane_id.clone().expect("actual HumanOperator destination");
                response.kind = ModelLaneMessageKind::Status;
                response.authority = ModelLaneAuthority::OperatorDecision;
                response.operator_decision_ref = decision.operator_authority_ref.clone();
                response.routing = Some(ModelLaneRoutingMetadata {
                    target_role: "coordinator".into(), target_session: run.coordinator_session_id.clone(),
                    correlation_id: causal.routing.as_ref().expect("actual causal routing metadata").correlation_id.clone(),
                    requires_ack: false, ack_for: Some(request_id.clone()),
                });
                response.idempotency_key = format!("idem-{}", response.message_id);
                response.replay_order_key = response.message_id.clone();
                response.created_at_utc = chrono::Utc::now().to_rfc3339();
                response.diagnostic_payload = json!({"execution_id": execution_id, "stage_id": "operator-decision"});
                let response = create.run_with_configured_registry(fixture.capabilities.clone(), store.record_message(response))
                    .await.expect("real authenticated human response reuses the genuinely approved canonical artifact");
                let authority = serde_json::to_value(OperatorChatRoutingAuthorityRequest {
                    execution_id: execution_id.clone(), stage_id: "operator-decision".into(),
                    message_id: response.message_id.clone(), routing_request: request.clone(),
                }).unwrap();
                if case == "completed" {
                    let before_capture = mounted_witness(fixture, &execution_id).await;
                    let mut native_update = owner_creation_request(fixture);
                    native_update.action = ResourceAction::Update;
                    let observation_read = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
                    let update = fixture.authorized_operation(ResourceAction::Update, "fs.write").await;
                    let observed = update.run_with_configured_registry(fixture.capabilities.clone(),
                        handshake_core::test_harness::swarm_lane_diagnostics::consume_routing_authority_after_real_revision_advance(
                            bootstrap, runtime.service.coordinator(), native_update,
                            &observation_read, fixture.capabilities.clone(),
                            &execution_id, "operator-decision", &response.message_id,
                        )).await.expect("actual protected capture, genuine stage transition and old-controller consumption");
                    assert_eq!(Some(&observed.captured), before_capture.0.as_ref());
                    assert!(observed.advanced.revision > observed.captured.revision);
                    assert_ne!(observed.advanced.event_ledger_event_id, observed.captured.event_ledger_event_id);
                    let old = &observed.captured.stages["operator-decision"];
                    let advanced = &observed.advanced.stages["operator-decision"];
                    assert_eq!(advanced.state, ModelLaneRoutingStageStateKind::AwaitingAuthority);
                    assert_eq!(advanced.authority_ref, old.authority_ref);
                    assert_eq!(advanced.authority_request_message_ref, old.authority_request_message_ref);
                    assert_eq!(advanced.input_refs, old.input_refs);
                    assert_eq!(advanced.output_ref, old.output_ref);
                    assert_eq!(advanced.output_message_ref, old.output_message_ref);
                    assert_eq!(advanced.output_sha256, old.output_sha256);
                    assert_eq!(advanced.output_payload, old.output_payload);
                    assert_eq!(advanced.detail, old.detail);
                    assert_eq!(advanced.attempt, old.attempt);
                    assert_eq!(advanced.lease_owner, old.lease_owner);
                    assert_eq!(advanced.fencing_token, old.fencing_token);
                    assert!(matches!(observed.consumption, Err(ModelLaneError::AuthorityDenied(ref reason))
                        if reason == "routing acknowledgement captured execution fence is stale or differs"),
                        "the old real controller must reach the captured execution fence and fail there");
                    assert!(!observed.advanced_receipts.is_empty());
                    assert!(observed.advanced_receipts.len() > before_capture.1.len());
                    assert_eq!(mounted_witness(fixture, &execution_id).await,
                        (Some(observed.advanced), observed.advanced_receipts),
                        "old captured consumption cannot append ACK/history or change the genuinely advanced execution");
                    let decisions = read.run_with_configured_registry(fixture.capabilities.clone(),
                        store.replay_promotion_decisions(&run.run_id)).await.unwrap();
                    assert_eq!(decisions, vec![decision.clone()]);
                    assert_eq!(promotion_receipts(fixture, &run.run_id, "promotion_decision", &decision.decision_id).await, promotion_history);
                }
                let before_ack = mounted_witness(fixture, &execution_id).await;
                let denied = mounted_post(&router, "/operator-chat/routing/authority", &authority,
                    None, Some(channel), None).await;
                assert_eq!(denied.0, StatusCode::FORBIDDEN);
                assert_eq!(denied.1, json!({"error": "HSK-403-PROTECTED-RESOURCE"}));
                assert_eq!(mounted_witness(fixture, &execution_id).await, before_ack);
                if let Some(other) = previous_request.as_ref() {
                    let other_before = mounted_witness(fixture, &other.execution_id).await;
                    let mut mismatched = authority.clone();
                    mismatched["routing_request"] = serde_json::to_value(other).unwrap();
                    let rejected = mounted_post(&router, "/operator-chat/routing/authority", &mismatched,
                        Some(session), Some(channel), None).await;
                    assert!(!rejected.0.is_success(), "another real execution cannot supply this ACK continuation plan");
                    assert_eq!(mounted_witness(fixture, &execution_id).await, before_ack);
                    assert_eq!(mounted_witness(fixture, &other.execution_id).await, other_before);
                }
                if case == "injected-post-ack-failure" {
                    runtime.service.coordinator().set_routing_ack_continuation_failure_for_test(
                        &execution_id, "operator-decision", &response.message_id);
                }
                if case == "injected-final-service-validation-failure" {
                    runtime.service.coordinator().set_routing_ack_service_validation_failure_for_test(
                        &execution_id, "operator-decision", &response.message_id);
                }
                let acknowledged = mounted_post(&router, "/operator-chat/routing/authority", &authority,
                    Some(session), Some(channel), None).await;
                runtime.service.coordinator().clear_routing_ack_continuation_failure_for_test();
                runtime.service.coordinator().clear_routing_ack_service_validation_failure_for_test();
                let committed = mounted_witness(fixture, &execution_id).await;
                let committed_state = committed.0.as_ref().expect("ACK remains canonically committed");
                assert_eq!(committed_state.status, ModelLaneRoutingExecutionStatus::Succeeded);
                assert_eq!(committed_state.stages["operator-decision"].state, ModelLaneRoutingStageStateKind::Succeeded);
                assert_eq!(committed_state.stages["operator-decision"].output_message_ref.as_deref(), Some(response.message_id.as_str()));
                assert!(committed_state.revision > before_ack.0.as_ref().unwrap().revision);
                assert!(committed.1.len() > before_ack.1.len());
                let canonical_ack = read.run_with_configured_registry(fixture.capabilities.clone(),
                    store.test_routing_authority_ack_receipt(&execution_id, "operator-decision")).await
                    .expect("independent selected canonical Role ACK receipt and issuance operation");
                assert!(canonical_ack.0.event.event_seq > 0);
                assert_ne!(canonical_ack.0.event.event_id, committed_state.event_ledger_event_id,
                    "Role ACK publication and routing execution receipt retain their distinct canonical identities");
                let handshake_role_authority::domain::Purpose::StageAcknowledgement(key) = &canonical_ack.0.body.purpose else {
                    panic!("canonical role receipt must be the actual stage acknowledgement");
                };
                assert_eq!(key.execution_id, execution_id);
                assert_eq!(key.stage_id, "operator-decision");
                assert_eq!(Some(key.lane_id.as_str()), committed_state.stages["operator-decision"].lane_id.as_deref());
                assert_eq!(Some(key.prior_receipt_ref.as_str()), decision.operator_authority_ref.as_deref());
                assert_eq!(key.selecting_decision_id.as_deref(), Some(decision.decision_id.as_str()));
                let prior_base = &selectors.operator.expectation.expected;
                let ack_base = &canonical_ack.0.body.expected;
                assert_eq!(ack_base.aggregate_id, prior_base.aggregate_id);
                assert_eq!(ack_base.schema_id, prior_base.schema_id);
                assert_eq!(ack_base.base_ref, prior_base.base_ref);
                assert_eq!(ack_base.base_vector_ref, prior_base.base_vector_ref);
                if matches!(case, "injected-post-ack-failure" | "injected-final-service-validation-failure") {
                    assert_eq!(acknowledged.0, StatusCode::INTERNAL_SERVER_ERROR,
                        "{case} preserves actual committed ACK identities; neither injected fault is authentication denial or unknown commit");
                    assert_eq!(acknowledged.1["error"], "routing_acknowledgement_committed_continuation_failed");
                    assert_eq!(acknowledged.1["committed_execution_event_id"], committed_state.event_ledger_event_id,
                        "bounded HTTP identity is the canonical execution receipt, distinct from the Role ACK receipt");
                    let fields = acknowledged.1.as_object().expect("bounded committed continuation error");
                    assert_eq!(fields.len(), 3, "raw provider errors, credentials and diagnostic text are not published");
                    assert_eq!(acknowledged.1["operation_id"], canonical_ack.1.to_string(),
                        "bounded operation identity matches the independently read Role ACK issuance operation");
                } else {
                    assert_eq!(acknowledged.0, StatusCode::OK);
                    let batch: ModelLaneRoutingDispatchBatch = serde_json::from_value(acknowledged.1).unwrap();
                    assert_eq!(&batch.execution, committed_state);
                }

                let stale = mounted_post(&router, "/operator-chat/routing/authority", &authority,
                    Some(session), Some(channel), None).await;
                assert!(!stale.0.is_success(), "the original response tuple is stale after its real stage committed");
                assert_eq!(mounted_witness(fixture, &execution_id).await, committed,
                    "stale stage replay cannot duplicate or roll back the committed ACK");
                let resumed = mounted_post(&router, "/operator-chat/routing/recover", &body,
                    Some(session), Some(channel), None).await;
                assert_eq!(resumed.0, StatusCode::OK);
                let resumed: ModelLaneRoutingDispatchBatch = serde_json::from_value(resumed.1).unwrap();
                assert_eq!(&resumed.execution, committed_state);
                assert_eq!(mounted_witness(fixture, &execution_id).await, committed,
                    "resume cannot duplicate or roll back the real ACK or its three-family receipt history");
                assert_eq!(read.run_with_configured_registry(fixture.capabilities.clone(),
                    store.test_routing_authority_ack_receipt(&execution_id, "operator-decision")).await.unwrap(), canonical_ack,
                    "recover retains the same canonical Role ACK receipt and actual issuance operation");
            }
            previous_request = Some(request);
            completed.push(execution_id);
            drop(roles);
        }
        runtime.service.coordinator().clear_routing_ack_continuation_failure_for_test();
        runtime.service.coordinator().clear_routing_ack_service_validation_failure_for_test();
        completed
    }
    #[tokio::test]
    async fn authenticated_routing_diagnostics_preserve_lifecycle_receipts_and_reject_corrupt_outbox() {
        with_fixture(|fixture| Box::pin(async move {
            fixture.authenticate_workspace().await;
            fixture.activate_router(fixture.app_state()).await;
            let mut input = CanonicalDiagnosticsInputs::new(fixture);
            input.run.routing_policy = ModelLaneRoutingPolicy::ValidatorLane.as_str().into();
            input.payload.payload_json = json!({"artifact_version": "1"});
            let payload_hash = hex::encode(Sha256::digest(
                serde_json::to_vec(&input.payload.payload_json).expect("actual canonical one-key payload bytes"),
            ));
            input.payload.artifact_sha256 = payload_hash.clone();
            input.payload.content_hash = payload_hash.clone();
            input.message.payload_sha256 = payload_hash;
            record_and_replay_identical_inputs(fixture, &input).await;
            record_diagnostic_posture_and_status(fixture, &input).await;
            let (foreign_run_id, _) = assert_genuine_foreign_run_http_denial(fixture, &input.run.run_id).await;
            let (status, scoped_latest) = fixture.public_diagnostics(&fixture.diagnostics_router(), None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(scoped_latest["run"]["run_id"], input.run.run_id,
                "latest must select this actual active workspace even when a newer foreign run exists");
            assert!(!serde_json::to_string(&scoped_latest).expect("scope-local latest JSON").contains(&foreign_run_id));

            let runtime = ConfiguredRoutingRuntime::open(fixture).await
                .expect("genuine configured local runtime must be available; missing runtime inputs are a failure, not a skipped proof");
            let mut role_owners = Vec::new();
            let result = std::panic::AssertUnwindSafe(async {
                let store = fixture.model_lane_store();
                let create = fixture.authorized_operation(ResourceAction::Create, "fs.write").await;
                let update = fixture.authorized_operation(ResourceAction::Update, "fs.write").await;
                let read = fixture.authorized_operation(ResourceAction::Read, "fs.read").await;
                let seed = read.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(&input.run.run_id)).await.expect("actual persisted input run");
                let message = seed.messages.iter().find(|message| message.message_id == input.message.message_id)
                    .expect("actual persisted selected input").clone();
                let mut execution_ids = Vec::new();
                let mut awaiting_validator_ref = None;
                for case in ["authority-failed", "cancelled", "awaiting"] {
                    let current = read.run_with_configured_registry(fixture.capabilities.clone(), store.replay_run(&input.run.run_id)).await.expect("current canonical run before real role production");
                    let run = current.run;
                    let lane = current.lanes.iter().find(|lane| lane.lane_id == input.lane.lane_id)
                        .expect("actual same-run input lane").clone();
                    let execution_id = format!("routing-diagnostics-{case}-{}", Uuid::now_v7());
                    let destination_id = format!("validator-destination-{execution_id}");
                    let model_lane_id = format!("candidate-lane-{execution_id}");
                    let model_launch = local_launch(&runtime, &run.inner, &model_lane_id);
                    let mut candidate = selecting_candidate(&run, &message, &input.payload,
                        &execution_id, &model_launch, &destination_id);
                    let artifact = create.run_with_configured_registry(fixture.capabilities.clone(), store.record_context_bundle_artifact_binding(input.payload.clone()))
                        .await.expect("actual immutable payload authority retry");
                    let policy = ".GOV/task_packets/WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1/MT-017.json#/ac9_current_surreal_two_author_source_admission_20261015/pure_role_authority_five_new_path_source_admission_20261015/actual_closed_handoff/exact_full_contract";
                    let retention = handshake_role_authority::domain::RetentionBinding {
                        policy_ref: policy.into(), authority_class: "Owner".into(),
                        replay_policy_ref: policy.into(), artifact_retention_ttl_days: None,
                    };
                    let task = json!({"format_version": 1, "task_id": execution_id, "claimed_revision": 1,
                        "operations": [
                            {"tool": "delegate_workspace_read", "resource_kind": "workspace",
                             "external_resource_id": fixture.authenticated.as_ref().expect("actual workspace").workspace_id,
                             "action": "read", "capability_id": "fs.read"},
                            {"tool": "delegate_workspace_create", "resource_kind": "workspace",
                             "external_resource_id": fixture.authenticated.as_ref().expect("actual workspace").workspace_id,
                             "action": "create", "capability_id": "fs.write"}
                        ]});
                    let borrowed_roles = if role_owners.is_empty() {
                        let owner = create.run_with_configured_registry(fixture.capabilities.clone(), Ac9RoleAuthorityFixture::produce(
                            fixture.bootstrap.as_ref().expect("same actual bootstrap"), store.clone(),
                            owner_creation_request(fixture), &run, &lane, &artifact, &candidate,
                            retention.clone(), retention, task,
                        )).await.expect("actual configured registered Validator review and authenticated Owner approval");
                        role_owners.push(owner);
                        None
                    } else {
                        let owner = role_owners.last().expect("same retained actual CLI runtime");
                        Some(create.run_with_configured_registry(fixture.capabilities.clone(), owner.produce_for_candidate(
                            fixture.bootstrap.as_ref().expect("same actual bootstrap"), store.clone(),
                            owner_creation_request(fixture), &run, &lane, &artifact, &candidate,
                            retention.clone(), retention, task,
                        )).await.expect("real new candidate designation and evidence under the original runtime"))
                    };
                    let owner = role_owners.last().expect("retain actual CLI owner through assertions and cleanup");
                    let selectors = borrowed_roles.as_ref().map(|roles| roles.selectors())
                        .unwrap_or_else(|| owner.selectors());
                    candidate.operator_authority_ref = Some(selectors.operator.evidence_ref.as_str().into());
                    candidate.validator_authority_ref = Some(selectors.validator.evidence_ref.as_str().into());
                    let producer_instance = selectors.validator.producer.as_ref()
                        .expect("retained actual registered CLI review producer").producer_instance_ref.clone();
                    let decision = create.run_with_configured_registry(fixture.capabilities.clone(), async {
                        match borrowed_roles.as_ref() {
                            Some(roles) => roles.record_promotion_decision(
                                fixture.bootstrap.as_ref().expect("same actual bootstrap"), owner_creation_request(fixture),
                                Uuid::now_v7(), candidate,
                            ).await,
                            None => owner.record_promotion_decision(
                                fixture.bootstrap.as_ref().expect("same actual bootstrap"), owner_creation_request(fixture),
                                Uuid::now_v7(), candidate,
                            ).await,
                        }
                    }).await.expect("canonical final decision consumes actual matching role receipts");
                    assert_eq!(decision.outcome, ModelLanePromotionOutcome::Approved);
                    let destination = create.run_with_configured_registry(fixture.capabilities.clone(), async {
                        let request = destination_request(&run, &input, &destination_id, &producer_instance);
                        match borrowed_roles.as_ref() {
                            Some(roles) => roles.launch_validator_destination(request).await,
                            None => owner.launch_validator_destination(request).await,
                        }
                    }).await.expect("opaque same-live-coordinator no-OS authorization creates the distinct Validator destination").1;
                    assert_eq!(destination.kind,
                        handshake_core::swarm_orchestration::model_lane::ModelLaneKind::Validator);
                    assert_eq!(destination.no_os_process_reason_ref.as_deref(), Some("no-os-process://validator-runner-owned"));
                    let authority = ModelLaneRoutingAuthority {
                        cloud_consent_receipt_ref: None,
                        validator_authority_ref: decision.validator_authority_ref.clone(),
                        operator_authority_ref: decision.operator_authority_ref.clone(),
                    };
                    let context = ModelLaneRoutingExecutionContext {
                        run_id: run.run_id.clone(), trace_id: run.trace_id.clone(), run_span_id: run.run_span_id.clone(),
                        coordinator_session_id: run.coordinator_session_id.clone(),
                        locus_ref: run.locus_binding.as_ref().expect("actual current run locus").locus_binding_ref.clone(),
                        work_packet_id: run.work_packet_id.clone().expect("actual WP"), micro_task_id: run.micro_task_id.clone(),
                        task_board_id: run.task_board_id.clone().expect("actual board"), owner_session: run.owner_session.clone(),
                        initial_input_ref: format!("model-lane-message://{}", message.message_id), initial_input_sha256: message.payload_sha256.clone(),
                    };
                    let authority_launch = ModelLaneRoutingStageLaunch {
                        stage_id: "validator-verdict".into(), request: None, generate_request: None,
                        authority_lane_id: Some(if case == "authority-failed" { input.lane.lane_id.clone() } else { destination.lane_id.clone() }),
                        expected_run_id: run.run_id.clone(), expected_lane_id: destination.lane_id.clone(),
                        expected_model_id: String::new(), expected_provider: None,
                    };
                    let launches = vec![model_launch, authority_launch];
                    let mismatched_execution_id = format!("default-authority-rejected-{execution_id}");
                    let before_mismatch = routing_receipts(fixture, &mismatched_execution_id).await;
                    assert!(before_mismatch.is_empty());
                    assert!(read.run_with_configured_registry(fixture.capabilities.clone(), store.routing_execution_snapshot(&mismatched_execution_id))
                        .await.expect("canonical snapshot before default-authority control").is_none());
                    assert!(create.run_with_configured_registry(fixture.capabilities.clone(), async {
                        runtime.service.coordinator().execute_routing_lifecycle(
                            &mismatched_execution_id, &decision.decision_id, &ModelLaneRoutingAuthority::default(),
                            context.clone(), launches.clone(),
                        ).await.map_err(|error| ModelLaneError::InvalidInput(error.to_string()))
                    }).await.is_err(), "default authority must fail real selecting-decision validation before admission");
                    assert!(read.run_with_configured_registry(fixture.capabilities.clone(), store.routing_execution_snapshot(&mismatched_execution_id))
                        .await.expect("canonical snapshot after default-authority rejection").is_none());
                    assert_eq!(routing_receipts(fixture, &mismatched_execution_id).await, before_mismatch,
                        "pre-admission authority rejection must not emit execution, stage, or outbox receipts");
                    let denied_execution_id = format!("read-cannot-create-{execution_id}");
                    assert!(read.run_with_configured_registry(fixture.capabilities.clone(), async {
                        runtime.service.coordinator().execute_routing_lifecycle(
                            &denied_execution_id, &decision.decision_id, &authority, context.clone(), launches.clone(),
                        ).await.map_err(|error| ModelLaneError::InvalidInput(error.to_string()))
                    }).await.is_err());
                    assert!(read.run_with_configured_registry(fixture.capabilities.clone(), store.routing_execution_snapshot(&denied_execution_id)).await
                        .expect("canonical read after denied begin").is_none());
                    assert!(routing_receipts(fixture, &denied_execution_id).await.is_empty());

                    assert!(create.run_with_configured_registry(fixture.capabilities.clone(), async {
                        runtime.service.coordinator().execute_routing_lifecycle(
                            &execution_id, &decision.decision_id, &authority, context.clone(), launches.clone(),
                        ).await.map_err(|error| ModelLaneError::InvalidInput(error.to_string()))
                    }).await.is_err(), "original Create may create the execution but must not claim an existing transition");
                    let begun = read.run_with_configured_registry(fixture.capabilities.clone(), store.routing_execution_snapshot(&execution_id)).await
                        .expect("read actual canonical begin").expect("original Create committed only initial creation");
                    assert_eq!(begun.revision, 1);
                    assert_eq!(begun.selecting_decision_event_id, decision.event_ledger_event_id);
                    assert_eq!(begun.selecting_decision_event_seq, decision.event_ledger_seq);
                    let before_denial = routing_receipts(fixture, &execution_id).await;
                    assert!(create.run_with_configured_registry(fixture.capabilities.clone(), async {
                        runtime.service.coordinator().recover_routing_execution(&execution_id, launches.clone())
                            .await.map_err(|error| ModelLaneError::InvalidInput(error.to_string()))
                    }).await.is_err());
                    assert_eq!(read.run_with_configured_registry(fixture.capabilities.clone(), store.routing_execution_snapshot(&execution_id)).await.expect("read after Create transition denial"), Some(begun));
                    assert_eq!(routing_receipts(fixture, &execution_id).await, before_denial);
                    let driven = update.run_with_configured_registry(fixture.capabilities.clone(), async {
                        runtime.service.coordinator().recover_routing_execution(&execution_id, launches)
                            .await.map_err(|error| ModelLaneError::InvalidInput(error.to_string()))
                    }).await.expect("independently authorized Update resumes actual local generation and routing");
                    if case == "authority-failed" {
                        assert_eq!(driven.execution.status, ModelLaneRoutingExecutionStatus::Failed);
                        assert_eq!(driven.execution.failure_reason.as_deref(), Some(FAILED_STAGE_REASON));
                        assert_eq!(driven.execution.stages["validator-verdict"].detail,
                            Some(format!("authority lane {} does not match Validator", input.lane.lane_id)));
                    } else {
                        assert_eq!(driven.execution.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority);
                    }
                    if case == "cancelled" {
                        let before = routing_receipts(fixture, &execution_id).await;
                        assert!(create.run_with_configured_registry(fixture.capabilities.clone(), async {
                            runtime.service.coordinator().cancel_routing_execution(&execution_id, "operator cancelled MT-017 diagnostics execution")
                                .await.map_err(|error| ModelLaneError::InvalidInput(error.to_string()))
                        }).await.is_err());
                        assert_eq!(routing_receipts(fixture, &execution_id).await, before);
                        let cancelled = update.run_with_configured_registry(fixture.capabilities.clone(), async {
                            runtime.service.coordinator().cancel_routing_execution(&execution_id, "operator cancelled MT-017 diagnostics execution")
                                .await.map_err(|error| ModelLaneError::InvalidInput(error.to_string()))
                        }).await.expect("original Update authorizes canonical cancellation");
                        assert_eq!(cancelled.status, ModelLaneRoutingExecutionStatus::Cancelled);
                    }
                    if case == "awaiting" {
                        awaiting_validator_ref = decision.validator_authority_ref.clone();
                        assert_original_create_cannot_mutate_routing_rows(fixture, &store, &execution_id).await;
                    }
                    execution_ids.push(execution_id);
                }
                let projection = assert_public_projection_matches_canonical(fixture, &fixture.diagnostics_router(), &input.run.run_id).await;
                assert_three_routing_families(&projection, &execution_ids, awaiting_validator_ref.as_deref().expect("actual prior Validator receipt"));
                let by_id = fixture.public_diagnostics(&fixture.diagnostics_router(), Some(&input.run.run_id)).await;
                assert_eq!(by_id.0, StatusCode::OK);
                let by_id: ModelLaneDiagnosticsProjection = serde_json::from_value(by_id.1)
                    .expect("actual by-ID HTTP diagnostics contract");
                assert_three_routing_families(&by_id, &execution_ids, awaiting_validator_ref.as_deref().unwrap());
                let latest = fixture.public_diagnostics(&fixture.diagnostics_router(), None).await;
                assert_eq!(latest.0, StatusCode::OK);
                assert_eq!(latest.1["run"]["run_id"], input.run.run_id);
                let latest: ModelLaneDiagnosticsProjection = serde_json::from_value(latest.1)
                    .expect("actual exact-scope latest diagnostics contract");
                assert_three_routing_families(&latest, &execution_ids, awaiting_validator_ref.as_deref().unwrap());
                assert_five_independent_scope_denials(fixture, &input.run.run_id).await;
                assert_stale_and_revoked_contexts(fixture, &input.run.run_id).await;

                update.run_with_configured_registry(fixture.capabilities.clone(), store.test_corrupt_routing_authority(
                    &execution_ids[2], "validator-verdict", 1, ModelLaneRoutingTestCorruption::OutboxEventSequence,
                )).await.expect("enumerated exact-scope routing outbox lineage counterfactual");
                for run_id in [Some(input.run.run_id.as_str()), None] {
                    let (status, error) = fixture.public_diagnostics(&fixture.diagnostics_router(), run_id).await;
                    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR,
                        "canonical outbox lineage corruption must fail the complete by-ID/latest projection");
                    assert_eq!(error["error"], "MODEL_LANE_DIAGNOSTICS_INTEGRITY_FAILURE");
                    assert!(error.get("run").is_none());
                    assert!(error.get("routing_executions").is_none());
                }
                let mounted = exercise_existing_mounted_routes(fixture, &runtime,
                    role_owners.last().expect("retain the actual CLI owner through all mounted cases")).await;
                json!({"routing_executions": execution_ids, "mounted_executions": mounted})
            }).catch_unwind().await;
            let mut cleanup_errors = Vec::new();
            for roles in role_owners {
                if let Err(error) = roles.shutdown().await { cleanup_errors.push(error.to_string()); }
            }
            if let Err(error) = runtime.shutdown().await { cleanup_errors.push(error); }
            if !cleanup_errors.is_empty() {
                std::panic::panic_any(DiagnosticsFailure {
                    primary: result.err(), cleanup: CleanupReport {
                        failures: vec![CleanupFailure { stage: "routing and genuine role runtime retirement",
                            cause: Box::new(cleanup_errors) }], unresolved_vault: None,
                    },
                });
            }
            match result {
                Ok(value) => value,
                Err(primary) => std::panic::resume_unwind(primary),
            }
        })).await;
    }
}

/// The producer of the projection file that the native proof
/// `native_consumes_backend_generated_schema_v3_projection_artifact` reads. It needs
/// `HANDSHAKE_MT017_DIAGNOSTICS_PROOF_NONCE` and `HANDSHAKE_ARTIFACTS_DIR`, as that proof does.
#[cfg(all(feature = "runtime-full", feature = "duckdb-flight-recorder"))]
#[test]
fn swarm_lane_diagnostics_backend_projection_matches_eventledger() {
    large_stack_support::run_on_large_stack(
        "swarm-lane-diagnostics-producer",
        large_stack_support::Flavor::MultiThread { worker_threads: 2 },
        || async {
            backend_projection::assert_canonical_artifact_root();
            let wire = with_fixture(|fixture| Box::pin(backend_projection::prove(fixture))).await;
            // Only here: every assertion has passed and the store is closed.
            emit_completed_projection(wire);
        },
    );
}

/// Stored lanes and three routing executions, produced signed in over the mounted routes. The models of the
/// routing stages answer in this process: no real model and no outside program takes part.
#[cfg(all(feature = "runtime-full", feature = "duckdb-flight-recorder"))]
mod backend_projection {
    use super::*;
    use std::future::Future;
    use std::path::PathBuf;
    use std::time::Duration;

    use async_trait::async_trait;
    use axum::Extension;
    use futures::stream;
    use handshake_core::api::operator_chat;
    use handshake_core::flight_recorder::duckdb::DuckDbFlightRecorder;
    use handshake_core::kernel::context_bundle::ContextBundle;
    use handshake_core::kernel::crdt::actor_site::{
        derive_knowledge_site_id, KnowledgeActorIdV1, KnowledgeActorKind,
    };
    use handshake_core::kernel::crdt::persistence::CRDT_UPDATE_RECORD_SCHEMA_ID;
    use handshake_core::kernel::crdt::snapshot::CRDT_SNAPSHOT_RECORD_SCHEMA_ID;
    use handshake_core::kernel::crdt::state_vector::KnowledgeStateVectorV1;
    use handshake_core::llm::{
        CompletionRequest, CompletionResponse, InMemoryLlmClient, LlmClient, LlmError, ModelProfile,
    };
    use handshake_core::model_runtime::registry::RuntimeBinding as EngineBinding;
    use handshake_core::model_runtime::{
        BaseModelTag, CancellationToken, Embedding, GenerateRequest, GeneratedToken, KvCacheHandle, LoadSpec,
        LoraStackHandle, ModelCapabilities, ModelCatalog, ModelId, ModelRegistration, ModelRegistry,
        ModelRegistryStore, ModelRuntime, ModelRuntimeError, OperatorId, ProviderKind, Score, SteeringHookHandle,
        TokenStream, UNKNOWN_MODEL_LABEL,
    };
    use handshake_core::process_ledger::{
        drain_and_join_ledger_writer, LedgerBatcher, LedgerBatcherConfig, LedgerDrainJoinOutcome, NoopOverflowSink,
        ProcessLedgerError, ProcessOwnershipRecordId, ProcessStart, ReclaimResourceScope,
    };
    use handshake_core::storage::surreal::{
        RowFilter, SurrealProcessLedgerStore, TestFieldMutation, TestMutationValue,
    };
    use handshake_core::swarm_orchestration::model_lane::{
        diagnostics_model_identity_label, LaunchAuthority, ModelLaneAuthority, ModelLaneCrdtLeaseClaimOutcome,
        ModelLaneCrdtProposalDecision, ModelLaneCrdtUpdateAppendOutcome, ModelLaneCrdtUpdateRecord,
        ModelLaneDiagnosticTier, ModelLaneDiagnosticTierState, ModelLaneKind, ModelLaneLeaseScope,
        ModelLaneLeaseState, ModelLaneLocusBinding, ModelLaneMessageKind, ModelLaneMessageRecord,
        ModelLaneMtRuntimeStatus, ModelLanePromotionOutcome, ModelLaneProviderKind, ModelLaneRecoveryState,
        ModelLaneRoutingMetadata, ModelLaneRoutingPolicy, ModelLaneStatus, ModelLaneTarget, NewModelLaneCrdtLease,
        NewModelLaneCrdtProposal, NewModelLaneCrdtSnapshot, NewModelLaneCrdtUpdate,
        NewModelLaneDiagnosticTierStatus, NewModelLaneLease, NewModelLaneMtRuntimeStatus,
        NewModelLanePromotionDecision, RuntimeBinding,
    };
    use handshake_core::swarm_orchestration::operator_chat::{
        OperatorChatLaneKind, OperatorChatLaunchService, OperatorChatRoutingLifecycleRequest,
        OperatorChatRoutingStageRequest, OperatorChatSelection,
    };
    use handshake_core::swarm_orchestration::routing::{
        ModelLaneRoutingAuthority, ModelLaneRoutingDispatchTarget, ModelLaneRoutingStageLaunchPlan,
    };
    use handshake_core::swarm_orchestration::routing_execution::{
        ModelLaneRoutingDispatchBatch, ModelLaneRoutingExecutionContext, ModelLaneRoutingExecutionState,
        ModelLaneRoutingExecutionStatus,
    };
    use handshake_core::swarm_orchestration::{
        LiveSession, ModelSessionFactory, RecordingSwarmSink, RunBudget, SessionTeardown, SpawnRequest, SwarmConfig,
        SwarmCoordinator, SwarmError,
    };
    use handshake_core::test_harness::crdt_workspace::{
        AuthenticatedModelLaneFixture, AuthenticatedModelLaneIdentity,
    };
    use yrs::updates::decoder::Decode;
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact, Update};

    const WP_ID: &str = "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1";
    const OWNER: &str = "KERNEL_BUILDER-20260630-045713";
    const RUN: &str = "run-mt008-diag";
    const KNOWN_LANE: &str = "lane-mt008-local";
    const STALE_LANE: &str = "lane-mt014-stale";
    const VALIDATOR_LANE: &str = "lane-mt017-validator";
    const FAILED_LANE: &str = "lane-mt017-routing-authority-failed";
    const CANCELLED_LANE: &str = "lane-mt017-routing-local";
    const AWAITING_LANE: &str = "lane-mt017-routing-awaiting";
    const MESSAGE: &str = "msg-mt008-001";
    const FAILED: &str = "execution-mt017-diagnostics-authority-failed";
    const CANCELLED: &str = "execution-mt017-diagnostics-cancelled";
    const AWAITING: &str = "execution-mt017-diagnostics-awaiting";
    const CANCEL_REASON: &str = "operator cancelled MT-017 diagnostics execution";
    const VALIDATOR_REF: &str = "validator://mt017/diagnostics";
    const CANDIDATE_STAGE: &str = "validation-candidate";
    const VERDICT_STAGE: &str = "validator-verdict";
    /// Hex of the artifact hash of the one local model.
    const MODEL_SHA256: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";
    const BY_ID: &str = "/swarm/model-lanes/diagnostics/run-mt008-diag";
    const LATEST: &str = "/swarm/model-lanes/diagnostics/latest";

    /// The native proof accepts only the folder that `HANDSHAKE_ARTIFACTS_ROOT` names, or without that variable the
    /// one beside the worktree. [`emit_completed_projection`] must write into the same one.
    pub(super) fn assert_canonical_artifact_root() {
        let written = std::fs::canonicalize(
            surreal_test_store_support::canonical_artifacts_root_for_proof().expect("verified artifact root"),
        ).expect("resolve the artifact root of the producer");
        if let Some(root) = std::env::var_os("HANDSHAKE_ARTIFACTS_ROOT").filter(|root| !root.is_empty()) {
            let root = std::fs::canonicalize(root).expect("HANDSHAKE_ARTIFACTS_ROOT must resolve to an existing directory");
            assert_eq!(written, root, "the projection must be written where the native proof reads it");
            return;
        }
        let configured = std::env::var("HANDSHAKE_ARTIFACTS_DIR")
            .expect("HANDSHAKE_ARTIFACTS_DIR must point at the Handshake_Artifacts directory");
        let configured = std::fs::canonicalize(configured)
            .expect("HANDSHAKE_ARTIFACTS_DIR must resolve to an existing directory");
        let manifest = std::fs::canonicalize(env!("CARGO_MANIFEST_DIR")).expect("backend crate directory");
        let worktree = manifest.ancestors().nth(3).expect("the crate lives below the worktree src directory");
        let sibling = std::fs::canonicalize(
            worktree.parent().expect("the worktree has a parent").join("Handshake_Artifacts"),
        ).expect("canonical sibling Handshake_Artifacts directory must exist");
        assert_eq!(configured, sibling, "artifact root must be the canonical sibling Handshake_Artifacts directory");
        assert_eq!(written, sibling, "the projection must be written where the native proof reads it");
    }

    fn exact_scope(fixture: &DiagnosticsFixture) -> ExactResourceScopeAttribution {
        let scope = fixture.authenticated.as_ref().expect("public session").scope.as_ref().expect("public workspace");
        ExactResourceScopeAttribution::try_from_resource_scope(scope).expect("complete public scope")
    }

    async fn signed_in<T>(
        fixture: &DiagnosticsFixture,
        action: ResourceAction,
        capability: &str,
        work: impl Future<Output = Result<T, ModelLaneError>>,
    ) -> Result<T, ModelLaneError> {
        let operation = fixture.authorized_operation(action, capability).await;
        operation.run_with_configured_registry(fixture.capabilities.clone(), work).await
    }

    /// A signed-in request, with one more header if `assertion` names it.
    async fn send(
        fixture: &DiagnosticsFixture,
        router: &Router,
        method: &str,
        path: &str,
        body: Value,
        assertion: Option<(&str, String)>,
    ) -> (StatusCode, String) {
        let mut request = Request::builder().method(method).uri(path)
            .header("content-type", "application/json")
            .header("x-hsk-channel-binding-token", &fixture.native_channel.as_ref().expect("owned channel").token)
            .header("x-hsk-session-token",
                &fixture.authenticated.as_ref().expect("genuine session").session_token);
        if let Some((name, value)) = assertion {
            request = request.header(name, value);
        }
        let request = request.body(Body::from(serde_json::to_vec(&body).expect("serialize the request")))
            .expect("construct the request");
        let response = router.clone().oneshot(request).await.expect("the mounted route responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await.expect("bounded response");
        (status, String::from_utf8(bytes.to_vec()).expect("UTF-8 response"))
    }

    fn parsed(text: &str) -> Value {
        serde_json::from_str(text).unwrap_or_else(|error| panic!("JSON response, not {text}: {error}"))
    }

    fn assert_no_leak(text: &str, step: &str) {
        for protected in [RUN, KNOWN_LANE, "msg-mt008"] {
            assert!(!text.contains(protected), "{step}: the denial leaked {protected}");
        }
    }

    /// Registers the one local artifact under a new model id, stores the registration, and publishes it in a
    /// catalog of its own.
    async fn published_catalog(fixture: &DiagnosticsFixture, path: &str) -> (ModelId, Arc<ModelCatalog>) {
        let model_id = ModelId::new_v7();
        let registration = ModelRegistration {
            model_id,
            artifact_path: PathBuf::from(path),
            sha256: [0x5a; 32],
            runtime_binding: EngineBinding::LlamaCpp,
            declared_capabilities: ModelCapabilities::default(),
            base_model_tag: BaseModelTag::new("mt014-diagnostics-base"),
            registered_at_utc: chrono::Utc::now(),
            registered_by: OperatorId::new("mt014-diagnostics-proof"),
            provider: ProviderKind::Local,
        };
        let store = ModelRegistryStore::new(fixture.isolated.storage().clone());
        fixture.authorized_operation(ResourceAction::Create, "fs.write").await
            .run_with_session_receipt(store.persist_and_read_back(&exact_scope(fixture), &registration)).await
            .expect("the model list is stored signed in")
            .expect("persist the stable anchor of the diagnostics model");
        let mut registry = ModelRegistry::default();
        registry.register(registration).expect("register the diagnostics model");
        registry.mark_loaded(model_id).expect("mark the diagnostics model ready");
        (model_id, ModelCatalog::from_registry(Arc::new(registry)))
    }

    /// Gives the diagnostics route the catalog that names the models. It never generates.
    struct CatalogClient {
        inner: InMemoryLlmClient,
        catalog: Arc<ModelCatalog>,
    }

    #[async_trait]
    impl LlmClient for CatalogClient {
        async fn completion(&self, request: CompletionRequest) -> Result<CompletionResponse, LlmError> {
            self.inner.completion(request).await
        }
        fn profile(&self) -> &ModelProfile { self.inner.profile() }
        fn model_catalog(&self) -> Option<Arc<ModelCatalog>> { Some(self.catalog.clone()) }
    }

    /// Starts no program: a stage gets [`CandidateRuntime`] and a stored process lifecycle.
    struct CandidateFactory {
        ledger: LedgerBatcher,
        scope: ReclaimResourceScope,
    }

    #[async_trait]
    impl ModelSessionFactory for CandidateFactory {
        async fn cancel_pending_create(&self, _request: &SpawnRequest) -> Result<(), SwarmError> { Ok(()) }
        async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
            let process = ProcessOwnershipRecordId::new_v7();
            let os_pid = 63_000 + request.instance_id.instance;
            let start = ProcessStart::new(request.runtime_binding.process_engine_kind(), request.owner_role.clone(),
                request.owner_wp.clone())
                .with_process_uuid(process.as_uuid())
                .with_os_pid(os_pid)
                .with_parent_session_id(request.parent_session_id.clone())
                .with_wp_id(request.wp_id.clone().expect("routing stage work packet"))
                .with_mt_id(request.mt_id.clone().expect("routing stage microtask"))
                .with_metadata_jsonb(json!({
                    "owner_account_id": self.scope.account_uuid.to_string(),
                    "actor_principal_id": self.scope.actor_uuid.to_string(),
                    "authenticated_session_id": self.scope.session_uuid.to_string(),
                    "access_space_id": self.scope.access_space_uuid.to_string(),
                    "workspace_id": self.scope.workspace_id,
                }));
            self.ledger.record_start(start).map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;
            let teardown: SessionTeardown = Arc::new(|| Box::pin(async { Ok(()) }));
            // As in the real adapters, every load has an id of its own.
            let loaded = ModelId::new_v7();
            Ok(LiveSession::new(Arc::new(CandidateRuntime::new(loaded)), loaded, CancellationToken::new(), teardown,
                process, os_pid))
        }
    }

    struct CandidateRuntime {
        loaded: ModelId,
        capabilities: ModelCapabilities,
        kv: KvCacheHandle,
        lora: LoraStackHandle,
        steering: SteeringHookHandle,
    }

    impl CandidateRuntime {
        fn new(loaded: ModelId) -> Self {
            Self {
                loaded,
                capabilities: ModelCapabilities::default(),
                kv: KvCacheHandle::new("diagnostics-candidate-kv"),
                lora: LoraStackHandle::new("diagnostics-candidate-lora"),
                steering: SteeringHookHandle::new("diagnostics-candidate-steering"),
            }
        }
    }

    #[async_trait]
    impl ModelRuntime for CandidateRuntime {
        async fn load(&mut self, _spec: LoadSpec) -> Result<ModelId, ModelRuntimeError> { Ok(self.loaded) }
        async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> { Ok(()) }
        fn generate(&self, request: GenerateRequest) -> TokenStream {
            let answer = if request.id == self.loaded {
                Ok(GeneratedToken { token_id: 1, text: "MT-017 diagnostics candidate".into(), logprob: None,
                    finish_reason: None })
            } else {
                Err(ModelRuntimeError::GenerateError(format!("model {} is not loaded", request.id)))
            };
            Box::pin(stream::once(async move { answer }))
        }
        async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
            Ok(Score { token_logprobs: Vec::new(), mean_logprob: 0.0 })
        }
        async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
            Ok(Embedding { vector: Vec::new() })
        }
        fn capabilities(&self, _id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> { Ok(&self.capabilities) }
        fn kv_cache(&self, _id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> { Ok(self.kv.clone()) }
        fn lora_stack(&self, _id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> { Ok(self.lora.clone()) }
        fn steering_hooks(&self, _id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> { Ok(self.steering.clone()) }
        fn cancel(&self, token: CancellationToken) { token.cancel(); }
    }

    /// The mounted routing routes with their coordinator and its durable process ledger.
    struct Routing {
        router: Router,
        service: Arc<OperatorChatLaunchService>,
        coordinator: Arc<SwarmCoordinator>,
        ledger: LedgerBatcher,
        writer: tokio::task::JoinHandle<Result<(), ProcessLedgerError>>,
        checkout: tempfile::TempDir,
    }

    impl Routing {
        async fn mount(fixture: &DiagnosticsFixture, catalog: &Arc<ModelCatalog>) -> Self {
            let storage = fixture.isolated.storage().clone();
            let exact = exact_scope(fixture);
            let root = fixture.isolated.scope_path().parent().expect("owned test store root").to_owned();
            let checkout = tempfile::tempdir_in(&root).expect("own checkout of the routing stages");
            let processes = Arc::new(SurrealProcessLedgerStore::open(storage.clone()).await
                .expect("open the ProcessLedger on the same storage"));
            let (ledger, writer) =
                LedgerBatcher::spawn(processes, Arc::new(NoopOverflowSink), LedgerBatcherConfig::default());
            let factory = CandidateFactory {
                ledger: ledger.clone(),
                scope: ReclaimResourceScope::from_exact(&exact).expect("process scope of the login"),
            };
            let coordinator = Arc::new(SwarmCoordinator::new_with_model_lane_store(
                SwarmConfig::new(RunBudget::defaulted(8)),
                Arc::new(factory),
                Arc::new(RecordingSwarmSink::new()),
                ledger.clone(),
                fixture.model_lane_store().with_model_catalog(catalog.clone()),
            ));
            let recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7).expect("own test recorder"));
            let service =
                Arc::new(OperatorChatLaunchService::new(coordinator.clone(), catalog.clone(), recorder.clone()));
            let state = operator_chat::OperatorChatState::production()
                .with_account_bootstrap(fixture.bootstrap.as_ref().expect("open bootstrap authority").clone())
                .with_launch_service(service.clone())
                .with_recorder(recorder);
            let router = operator_chat::scoped_routes(state)
                .layer(Extension(ProductLocalResourceScope::from_exact(exact).expect("mount the exact owner context")))
                .layer(Extension(storage.resource_access_lifecycle()));
            Self { router, service, coordinator, ledger, writer, checkout }
        }

        async fn execute(&self, fixture: &DiagnosticsFixture, request: &OperatorChatRoutingLifecycleRequest)
            -> ModelLaneRoutingExecutionState {
            let (status, body) = send(fixture, &self.router, "POST", "/operator-chat/routing/lifecycle",
                serde_json::to_value(request).expect("serialize the routing request"), None).await;
            assert_eq!(status, StatusCode::OK, "{}: {body}", request.execution_id);
            let batch: ModelLaneRoutingDispatchBatch =
                serde_json::from_str(&body).expect("typed routing dispatch batch");
            assert!(batch.cleanup_pending_instance_ids.is_empty(), "{body}");
            batch.execution
        }

        async fn cancel(&self, fixture: &DiagnosticsFixture, execution_id: &str, reason: &str)
            -> ModelLaneRoutingExecutionState {
            let (status, body) = send(fixture, &self.router, "POST", "/operator-chat/routing/cancel",
                json!({"execution_id": execution_id, "reason": reason}), None).await;
            assert_eq!(status, StatusCode::OK, "{execution_id}: {body}");
            serde_json::from_str(&body).expect("typed cancelled execution")
        }

        async fn retire(self) {
            let Self { router, service, coordinator, ledger, writer, checkout } = self;
            coordinator.drain_all().await.expect("release the routing runtime after the projection capture");
            drop(router);
            drop(service);
            drop(coordinator);
            let flushed = drain_and_join_ledger_writer(&ledger, writer, Duration::from_secs(5)).await;
            assert!(matches!(flushed, LedgerDrainJoinOutcome::Flushed), "{flushed:?}");
            drop(checkout);
        }
    }

    /// The four references of the approved and applied change that the source message cites.
    struct CrdtPosture {
        update_ref: String,
        base_snapshot_ref: String,
        state_vector: String,
        proposal_ref: String,
    }

    fn append_text(canonical: &Doc, client_id: u64, text: &str) -> Vec<u8> {
        let state = canonical.transact().encode_state_as_update_v1(&StateVector::default());
        let author = Doc::with_client_id(client_id);
        let content = author.get_or_insert_text("mt018-shared-document");
        author.transact_mut().apply_update(Update::decode_v1(&state).expect("decode the canonical Yjs state"))
            .expect("apply the canonical Yjs state");
        let before = author.transact().state_vector();
        {
            let mut transaction = author.transact_mut();
            let end = content.len(&transaction);
            content.insert(&mut transaction, end, text);
        }
        let update = author.transact().encode_diff_v1(&before);
        canonical.transact_mut().apply_update(Update::decode_v1(&update).expect("decode the new Yjs update"))
            .expect("apply the new Yjs update");
        update
    }

    fn stored_update(outcome: ModelLaneCrdtUpdateAppendOutcome) -> ModelLaneCrdtUpdateRecord {
        match outcome {
            ModelLaneCrdtUpdateAppendOutcome::Stored(update)
            | ModelLaneCrdtUpdateAppendOutcome::AlreadyStored(update) => update,
            _ => panic!("the first writer of the document stores its update"),
        }
    }

    /// Creates a document over its route and changes it on the session of [`KNOWN_LANE`]: base update, snapshot,
    /// lease, proposal, approval by the signed-in owner, applied update, and the bond between the last two.
    async fn approved_crdt_change(fixture: &DiagnosticsFixture) -> CrdtPosture {
        let workspace_id = fixture.authenticated.as_ref().expect("public session").workspace_id.clone();
        let document_id = fixture.create_document().await;
        let edit = fixture.document_update_operation(&document_id).await;
        let store = fixture.model_lane_store();
        let registry = || fixture.capabilities.clone();
        let crdt_document_id = format!("crdt-mt008-diag-{workspace_id}");
        let session_id = format!("session-{KNOWN_LANE}");
        let trace_id = format!("trace-{RUN}");
        let actor = KnowledgeActorIdV1::new(KnowledgeActorKind::LocalModel, "mt008-diag-local".to_owned())
            .expect("local model actor");
        let (actor_id, actor_kind) = (actor.canonical(), actor.kind().as_str().to_owned());
        let site = derive_knowledge_site_id(&workspace_id, &crdt_document_id, &actor);
        let client_id = u64::from(site.yjs_client_id);
        let canonical = Doc::new();
        let mut vector = KnowledgeStateVectorV1::new();

        let update = |update_id: &str, update_seq, update_bytes, before: &str, after: &str, dependencies: Vec<String>| {
            NewModelLaneCrdtUpdate {
                schema_id: CRDT_UPDATE_RECORD_SCHEMA_ID.into(),
                document_id: document_id.clone(),
                crdt_document_id: crdt_document_id.clone(),
                update_id: update_id.into(),
                update_seq,
                update_bytes,
                actor_id: actor_id.clone(),
                actor_kind: actor_kind.clone(),
                session_id: session_id.clone(),
                trace_id: trace_id.clone(),
                state_vector_before: before.into(),
                state_vector_after: after.into(),
                replay_order_key: format!("{update_seq:04}-mt008-diag"),
                dependency_update_ids: dependencies,
                site_id: site.site_id.clone(),
                kernel_task_run_id: RUN.into(),
                idempotency_key: format!("idem-{update_id}"),
            }
        };

        const BASE: &str = "update-mt008-diag-base";
        const APPLIED: &str = "update-mt008-diag-applied";
        const PROPOSAL: &str = "proposal-mt008-diag";
        let base_bytes = append_text(&canonical, client_id, "[mt008-diag-base]");
        let empty = vector.encode();
        vector.increment(&site.site_id);
        let covered = vector.encode();
        stored_update(edit.run_with_configured_registry(registry(), store.append_crdt_update(
            update(BASE, 1, base_bytes, &empty, &covered, Vec::new()))).await.expect("append the base update"));
        let snapshot = edit.run_with_configured_registry(registry(), store.append_crdt_snapshot(
            NewModelLaneCrdtSnapshot {
                schema_id: CRDT_SNAPSHOT_RECORD_SCHEMA_ID.into(),
                snapshot_id: "snapshot-mt008-diag".into(),
                document_id: document_id.clone(),
                crdt_document_id: crdt_document_id.clone(),
                covered_update_seq: 1,
                state_vector: covered.clone(),
                snapshot_bytes: canonical.transact().encode_state_as_update_v1(&StateVector::default()),
                actor_id: actor_id.clone(),
                actor_kind: actor_kind.clone(),
                promotion_evidence_update_ids: vec![BASE.into()],
                session_id: session_id.clone(),
                kernel_task_run_id: RUN.into(),
                idempotency_key: "idem-snapshot-mt008-diag".into(),
            })).await.expect("append the base snapshot");
        let lease = match edit.run_with_configured_registry(registry(), store.claim_crdt_lease(NewModelLaneCrdtLease {
            lease_id: "lease-mt008-diag-crdt".into(),
            lane_id: KNOWN_LANE.into(),
            document_id: document_id.clone(),
            crdt_document_id: crdt_document_id.clone(),
            actor_id: actor_id.clone(),
            actor_kind: actor_kind.clone(),
            session_id: session_id.clone(),
            correlation_id: trace_id.clone(),
            ttl_seconds: 3600,
            kernel_task_run_id: RUN.into(),
            idempotency_key: "idem-lease-mt008-diag-crdt".into(),
        })).await.expect("claim the document") {
            ModelLaneCrdtLeaseClaimOutcome::Claimed(lease)
            | ModelLaneCrdtLeaseClaimOutcome::AlreadyClaimed(lease) => lease,
            ModelLaneCrdtLeaseClaimOutcome::ScopeHeld(_) => panic!("nobody else holds the new document"),
        };
        const APPROVED_TEXT: &str = "[mt008-diag-approved]";
        let recorded = edit.run_with_configured_registry(registry(), store.record_crdt_proposal(
            NewModelLaneCrdtProposal {
                proposal_id: PROPOSAL.into(),
                document_id: document_id.clone(),
                crdt_document_id: crdt_document_id.clone(),
                base_update_seq: 1,
                base_state_vector: covered.clone(),
                proposed_diff: json!({"op": "append_text", "path": ["mt018-shared-document"], "value": APPROVED_TEXT}),
                source_span_citations: vec!["span://mt008/diagnostics/source".into()],
                actor_id: actor_id.clone(),
                actor_kind: actor_kind.clone(),
                session_id: session_id.clone(),
                correlation_id: trace_id.clone(),
                lease_id: lease.lease_id.clone(),
                kernel_task_run_id: RUN.into(),
                idempotency_key: "idem-proposal-mt008-diag".into(),
            })).await.expect("record the proposal");
        let (reviewer, reviewer_session) = edit.run_with_configured_registry(registry(),
            store.authenticated_crdt_proposal_reviewer()).await.expect("the signed-in owner may review");
        let approved = edit.run_with_configured_registry(registry(), store.decide_crdt_proposal(PROPOSAL,
            ModelLaneCrdtProposalDecision::Approved, &reviewer, Some("approved for exact Yjs application".into()),
            RUN, &reviewer_session, "idem-proposal-approve-mt008-diag")).await
            .expect("approve the proposal").expect("the proposal is stored");
        assert_eq!(approved.diff_sha256, recorded.diff_sha256, "the approval keeps the proposed change");
        let applied_bytes = append_text(&canonical, client_id, APPROVED_TEXT);
        vector.increment(&site.site_id);
        let applied_vector = vector.encode();
        let applied = stored_update(edit.run_with_configured_registry(registry(), store.append_crdt_update(
            update(APPLIED, 2, applied_bytes, &covered, &applied_vector, vec![BASE.into()]))).await
            .expect("append the approved update"));
        let bound = edit.run_with_configured_registry(registry(), store.bind_crdt_proposal_update(PROPOSAL,
            &applied.update_id, RUN, "idem-proposal-apply-mt008-diag")).await
            .expect("bind the approved update").expect("the proposal is stored");
        assert_eq!(bound.applied_update_id.as_deref(), Some(APPLIED));
        CrdtPosture {
            update_ref: applied.update_bytes_ref,
            base_snapshot_ref: snapshot.snapshot_bytes_ref,
            state_vector: applied_vector,
            proposal_ref: format!("crdt-proposal://{PROPOSAL}"),
        }
    }

    fn sample_run() -> NewModelLaneRun {
        let run_id = RUN;
        NewModelLaneRun {
            run_id: run_id.into(),
            trace_id: format!("trace-{run_id}"),
            run_span_id: format!("span-{run_id}"),
            coordinator_session_id: format!("coordinator-{run_id}"),
            routing_policy: "mixed_local_cloud_subagent".into(),
            context_bundle_id: format!("ctx-{run_id}"),
            lane_ids: [KNOWN_LANE, STALE_LANE, VALIDATOR_LANE, FAILED_LANE, CANCELLED_LANE, AWAITING_LANE]
                .map(str::to_owned).to_vec(),
            event_ledger_stream_id: format!("mlane-stream-{run_id}"),
            artifact_namespace: format!("artifact://model-lane/{run_id}"),
            projection_plan_ref: None,
            consent_receipt_ref: None,
            work_packet_id: Some(WP_ID.into()),
            micro_task_id: Some("MT-008".into()),
            task_board_id: Some("task-board://wp-1".into()),
            owner_session: OWNER.into(),
            idempotency_key: format!("idem-{run_id}"),
            replay_order_key: "00000001/run".into(),
            replay_after_event_ledger_seq: None,
            recovery_state: ModelLaneRecoveryState::Restartable,
            failstate_code: None,
            reason_ref: None,
            recovery_hint_ref: Some("usermanual://dexterity/diagnostics".into()),
            locus_binding: Some(sample_locus(run_id, &format!("coordinator-{run_id}"))),
            memory_pack_ref: format!("memory-pack://fems/{run_id}"),
            memory_pack_hash: sample_sha256(),
            determinism_mode: "deterministic_replay".into(),
            budget_summary_ref: "budget://mt008".into(),
            selected_model_id: Some("model://mt008/local".into()),
            candidate_model_ids: vec!["model://mt008/local".into()],
            procedural_review_status: "reviewed_by_kernel_builder".into(),
            truncation_warning_ref: None,
            rejection_reason_refs: vec![],
            engine_profile: None,
        }
    }

    fn sample_lane(lane_id: &str) -> NewModelLane {
        let run_id = RUN;
        NewModelLane {
            lane_id: lane_id.into(),
            run_id: run_id.into(),
            trace_id: format!("trace-{run_id}"),
            lane_span_id: format!("span-{lane_id}"),
            event_ledger_stream_id: format!("mlane-stream-{run_id}"),
            kind: ModelLaneKind::LocalModel,
            role: "implementer".into(),
            backend: RuntimeBinding::Local.as_str().into(),
            model_id: Some("model://mt008/local".into()),
            session_id: format!("session-{lane_id}"),
            model_session_id: format!("model-session-{lane_id}"),
            adapter_id: "local-runtime".into(),
            runtime_binding: RuntimeBinding::Local,
            launch_authority: LaunchAuthority::ModelRuntime,
            provider_kind: ModelLaneProviderKind::LocalRuntime,
            capability_token_ids: vec!["capability://mt008/read".into()],
            effective_capability_snapshot_ref: Some("capability-snapshot://mt008".into()),
            capability_negotiation_ref: Some("capability-negotiation://mt008".into()),
            provider_feature_profile_ref: Some("provider-feature-profile://mt008".into()),
            requested_execution_policy_ref: Some("execution-policy://requested/mt008".into()),
            effective_execution_policy_ref: Some("execution-policy://effective/mt008".into()),
            projection_plan_ref: None,
            consent_receipt_ref: None,
            tool_gate_decision_refs: vec!["toolgate://mt008/allow".into()],
            status: ModelLaneStatus::Running,
            recovery_state: ModelLaneRecoveryState::Restartable,
            heartbeat_at_utc: Some("2026-06-30T00:00:00Z".into()),
            lease_expires_at_utc: Some("2099-01-01T00:00:00Z".into()),
            reclaim_after_utc: Some("2099-01-01T00:01:00Z".into()),
            restart_generation: 0,
            cancellation_ref: Some(format!("cancel-token://mt008/{lane_id}")),
            reclaim_policy_ref: Some("reclaim-policy://mt008".into()),
            terminal_status_mapping_ref: Some("terminal-status://mt008".into()),
            process_ownership_ref: Some(format!("process-ledger://mt008/{lane_id}")),
            no_os_process_reason_ref: None,
            backpressure_ref: None,
            loop_counter_ref: Some("loop-counter://mt008".into()),
            last_runtime_status_ref: Some("runtime-status://mt008/running".into()),
            last_recovery_event_ref: Some("recovery://mt008/running".into()),
            failstate_code: None,
            startup_failure_ref: None,
            reason_ref: None,
            recovery_hint_ref: Some("usermanual://dexterity/diagnostics#lane".into()),
            work_packet_id: Some(WP_ID.into()),
            micro_task_id: Some("MT-008".into()),
            task_board_id: Some("task-board://wp-1".into()),
            owner_session: OWNER.into(),
            locus_binding: Some(sample_locus(run_id, &format!("session-{lane_id}"))),
            engine_profile: None,
        }
    }

    fn sample_message() -> NewModelLaneMessage {
        let (message_id, run_id, lane_id) = (MESSAGE, RUN, KNOWN_LANE);
        NewModelLaneMessage {
            message_id: message_id.into(),
            run_id: run_id.into(),
            trace_id: format!("trace-{run_id}"),
            message_span_id: format!("span-{message_id}"),
            parent_span_id: Some(format!("span-{lane_id}")),
            // The trace of the cited change must be among them.
            linked_span_contexts: vec![format!("trace-link://{run_id}/{lane_id}"), format!("trace-{run_id}")],
            from_lane_id: lane_id.into(),
            to_lane: ModelLaneTarget::Coordinator,
            routing: Some(ModelLaneRoutingMetadata {
                target_role: "coordinator".into(),
                target_session: format!("coordinator-{run_id}"),
                correlation_id: format!("corr-{run_id}-{message_id}"),
                requires_ack: true,
                ack_for: None,
            }),
            kind: ModelLaneMessageKind::Proposal,
            payload_ref: format!("artifact://model-lane/messages/{message_id}"),
            payload_sha256: sample_sha256(),
            event_ledger_stream_id: format!("mlane-stream-{run_id}"),
            summary: "MT-008 diagnostics payload".into(),
            authority: ModelLaneAuthority::PromotionCandidate,
            promotion_decision_id: Some(format!("promotion://{message_id}")),
            promotion_gate_ref: Some(format!("promotion-gate://{message_id}")),
            promotion_receipt_ref: Some(format!("promotion-receipt://{message_id}")),
            validator_verdict_ref: None,
            operator_decision_ref: None,
            promoted_artifact_ref: Some(format!("artifact://promoted/{message_id}")),
            promoted_artifact_sha256: Some(sample_sha256()),
            promoted_artifact_version: Some("1".into()),
            tool_gate_decision_refs: vec!["toolgate://mt008/allow".into()],
            coordinator_session_id: format!("coordinator-{run_id}"),
            work_packet_id: Some(WP_ID.into()),
            micro_task_id: Some("MT-008".into()),
            task_board_id: Some("task-board://wp-1".into()),
            owner_session: OWNER.into(),
            locus_binding: Some(sample_locus(run_id, &format!("session-{lane_id}"))),
            idempotency_key: format!("idem-{message_id}"),
            replay_order_key: "00000002/message".into(),
            replay_after_event_ledger_seq: Some(1),
            proposal_ref: Some(format!("proposal://mt008/{message_id}")),
            // Filled from the applied change, see `approved_crdt_change`.
            crdt_update_ref: None,
            crdt_base_snapshot_ref: None,
            crdt_state_vector: None,
            crdt_proposal_ref: None,
            crdt_stale_base_ref: None,
            failstate_code: None,
            reason_ref: None,
            recovery_hint_ref: Some("usermanual://dexterity/diagnostics#message".into()),
            created_at_utc: "2026-06-30T00:00:00Z".into(),
            diagnostic_payload: json!({
                "artifact_ref": format!("artifact://model-lane/messages/{message_id}"),
                "loom_ref": format!("loom://{run_id}/{message_id}"),
                "fems_ref": format!("fems://{run_id}/{message_id}"),
                "payload_error": null
            }),
        }
    }

    fn routing_input_payload(message: &NewModelLaneMessage) -> Value {
        json!({
            "schema_id": "hsk.model_lane_message_payload@1",
            "message_id": message.message_id,
            "run_id": message.run_id,
            "payload_ref": message.payload_ref,
            "crdt_update_ref": message.crdt_update_ref,
            "locus": message
                .diagnostic_payload
                .get("locus_ref")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        })
    }

    fn routing_input_binding(
        message: &NewModelLaneMessage,
    ) -> NewModelLaneContextBundleArtifactBinding {
        NewModelLaneContextBundleArtifactBinding {
            artifact_binding_id: format!("artifact-binding-{}", message.message_id),
            run_id: message.run_id.clone(),
            trace_id: message.trace_id.clone(),
            artifact_ref: message.payload_ref.clone(),
            artifact_sha256: message.payload_sha256.clone(),
            content_hash: message.payload_sha256.clone(),
            artifact_kind: "model_lane_message_payload".into(),
            artifact_manifest_ref: format!(
                "artifact-store://model-lane/mt017/{}/artifact.json",
                message.message_id
            ),
            artifact_payload_ref: message.payload_ref.clone(),
            payload_json: routing_input_payload(message),
            event_ledger_stream_id: message.event_ledger_stream_id.clone(),
            work_packet_id: WP_ID.into(),
            micro_task_id: "MT-008".into(),
            task_board_id: "task-board://wp-1".into(),
            owner_session: OWNER.into(),
            idempotency_key: format!("idem-routing-input-binding-{}", message.message_id),
            created_at_utc: "2026-07-18T00:00:00Z".into(),
            diagnostic_payload: json!({
                "flight_recorder": "ArtifactStore/EventLedger binding for MT-017 routing diagnostics",
                "internal_diagnostics": "hbr-int-009",
            }),
        }
    }

    fn expired_lease() -> NewModelLaneLease {
        let (lease_id, run_id, lane_id) = ("lease-mt008-expired", RUN, KNOWN_LANE);
        NewModelLaneLease {
            lease_id: lease_id.into(),
            run_id: run_id.into(),
            lane_id: Some(lane_id.into()),
            scope: ModelLaneLeaseScope::Lane,
            scope_ref: format!("model-lane://{run_id}/{lane_id}"),
            holder_actor_id: "actor://kernel-builder/mt008".into(),
            holder_session_id: OWNER.into(),
            lease_expires_at_utc: "2020-01-01T00:00:00Z".into(),
            takeover_policy_ref: "lease-policy://mt008/recover-or-reclaim".into(),
            state: ModelLaneLeaseState::Active,
            event_ledger_stream_id: format!("mlane-stream-{run_id}"),
            work_packet_id: WP_ID.into(),
            micro_task_id: "MT-008".into(),
            task_board_id: "task-board://wp-1".into(),
            owner_session: OWNER.into(),
            idempotency_key: format!("idem-{lease_id}"),
            recovery_hint_ref: Some("usermanual://dexterity/diagnostics#lease".into()),
            diagnostic_payload: json!({"tier": "internal_diagnostics"}),
        }
    }

    fn sample_tier(
        tier: ModelLaneDiagnosticTier,
        state: ModelLaneDiagnosticTierState,
        evidence_ref: &str,
    ) -> NewModelLaneDiagnosticTierStatus {
        let run_id = RUN;
        NewModelLaneDiagnosticTierStatus {
            diagnostic_status_id: format!("diag-{run_id}-mt008-{}", tier.as_str()),
            behavior_id: "HBR-INT-009".into(),
            run_id: run_id.into(),
            tier,
            state,
            reason: format!("MT-008 diagnostics posture for {run_id}"),
            evidence_ref: evidence_ref.into(),
            follow_up_ref: Some("palmistry://external-worktree/in-progress".into()),
            event_ledger_stream_id: format!("mlane-stream-{run_id}"),
            work_packet_id: WP_ID.into(),
            micro_task_id: "MT-008".into(),
            task_board_id: "task-board://wp-1".into(),
            owner_session: OWNER.into(),
            idempotency_key: format!("idem-diag-{run_id}-mt008-{}", tier.as_str()),
            diagnostic_payload: json!({"behavior_id": "HBR-INT-009", "run_id": run_id}),
        }
    }

    fn sample_mt_status() -> NewModelLaneMtRuntimeStatus {
        let run_id = RUN;
        NewModelLaneMtRuntimeStatus {
            mt_status_id: "mt-status-mt008-rfv".into(),
            run_id: run_id.into(),
            work_packet_id: WP_ID.into(),
            micro_task_id: "MT-008".into(),
            task_board_id: "task-board://wp-1".into(),
            status: ModelLaneMtRuntimeStatus::ReadyForValidation,
            claimed_by_ref: Some(format!("session://{OWNER}")),
            blocker_ref: None,
            missing_resource_ref: None,
            proof_status_ref: Some("proof://mt008/swarm_lane_diagnostics_surreal_tests".into()),
            hbr_status_ref: Some("hbr-int-009://dexterity/diagnostics".into()),
            last_recovery_event_ref: None,
            last_runtime_status_ref: Some("runtime-status://mt008/ready-for-validation".into()),
            event_ledger_stream_id: format!("mlane-stream-{run_id}"),
            owner_session: OWNER.into(),
            idempotency_key: "idem-mt-status-mt008-rfv".into(),
            diagnostic_payload: json!({"state_recovery": true}),
        }
    }

    fn sample_locus(run_id: &str, session_id: &str) -> ModelLaneLocusBinding {
        let model_session_id = if let Some(lane_suffix) = session_id.strip_prefix("session-") {
            format!("model-session-{lane_suffix}")
        } else {
            format!("model-session-{session_id}")
        };
        ModelLaneLocusBinding {
            work_packet_id: WP_ID.into(),
            micro_task_id: "MT-008".into(),
            task_board_id: Some("task-board://wp-1".into()),
            coordinator_session_id: format!("coordinator-{run_id}"),
            session_id: session_id.into(),
            model_session_id,
            owner_session: OWNER.into(),
            locus_binding_ref: format!("locus://wp1/mt008/{run_id}/{session_id}"),
        }
    }

    fn sample_sha256() -> String {
        hex::encode(Sha256::digest(b"mt008-diagnostics"))
    }

    /// The known, the stale and the validator lane, the source message with its applied change, one expired lease,
    /// the three diagnostic tiers and the microtask status.
    async fn store_display_rows(
        fixture: &DiagnosticsFixture,
        catalog: &Arc<ModelCatalog>,
        model_id: &str,
        stale_model_id: &str,
    ) -> (ModelLaneMessageRecord, CrdtPosture) {
        // The lane keeps the anchor that the catalog names when the lane is stored.
        let store = fixture.model_lane_store().with_model_catalog(catalog.clone());
        let mut known = sample_lane(KNOWN_LANE);
        known.model_id = Some(model_id.to_owned());
        let mut stale = sample_lane(STALE_LANE);
        stale.model_id = Some(stale_model_id.to_owned());
        let mut validator = sample_lane(VALIDATOR_LANE);
        validator.kind = ModelLaneKind::Validator;
        validator.role = "validator".into();
        validator.backend = RuntimeBinding::Validator.as_str().into();
        validator.model_id = None;
        validator.runtime_binding = RuntimeBinding::Validator;
        validator.launch_authority = LaunchAuthority::ValidatorRunner;
        validator.provider_kind = ModelLaneProviderKind::Validator;
        validator.process_ownership_ref = None;
        validator.no_os_process_reason_ref = Some("no-os://mt017-diagnostics/validator-runner".into());
        signed_in(fixture, ResourceAction::Create, "fs.write", store.record_run(sample_run())).await
            .expect("record the diagnostics run");
        for lane in [known, stale, validator] {
            signed_in(fixture, ResourceAction::Create, "fs.write", store.record_lane(lane)).await
                .expect("record a display lane");
        }

        let crdt = approved_crdt_change(fixture).await;
        let mut message = sample_message();
        message.crdt_update_ref = Some(crdt.update_ref.clone());
        message.crdt_base_snapshot_ref = Some(crdt.base_snapshot_ref.clone());
        message.crdt_state_vector = Some(crdt.state_vector.clone());
        message.crdt_proposal_ref = Some(crdt.proposal_ref.clone());
        message.payload_sha256 = ContextBundle::new("mt017-diagnostics-routing-input", RUN, routing_input_payload(&message))
            .expect("canonicalize the routing input through the public ContextBundle contract")
            .context_hash;
        let binding = routing_input_binding(&message);
        let source = signed_in(fixture, ResourceAction::Create, "fs.write",
            store.record_message_with_payload_binding(message, binding)).await
            .expect("record the source message with its canonical payload binding");
        signed_in(fixture, ResourceAction::Create, "fs.write", store.record_lane_lease(expired_lease())).await
            .expect("record the expired lease");
        for (tier, state, evidence) in [
            (ModelLaneDiagnosticTier::FlightRecorder, ModelLaneDiagnosticTierState::Wired,
                "eventledger://kernel/model-lane/diagnostics"),
            (ModelLaneDiagnosticTier::InternalDiagnostics, ModelLaneDiagnosticTierState::DeferredWithReason,
                "internal-diagnostics://separate-worktree/panic-heartbeat-frame-resource-open-event"),
            (ModelLaneDiagnosticTier::Palmistry, ModelLaneDiagnosticTierState::DeferredWithReason,
                "palmistry://external-worktree/in-progress"),
        ] {
            signed_in(fixture, ResourceAction::Create, "fs.write",
                store.record_diagnostic_tier_status(sample_tier(tier, state, evidence))).await
                .expect("record a diagnostic tier");
        }
        signed_in(fixture, ResourceAction::Create, "fs.write", store.record_mt_runtime_status(sample_mt_status())).await
            .expect("record the microtask status");
        (source, crdt)
    }

    fn validator_authority() -> ModelLaneRoutingAuthority {
        ModelLaneRoutingAuthority {
            cloud_consent_receipt_ref: None,
            validator_authority_ref: Some(VALIDATOR_REF.into()),
            operator_authority_ref: None,
        }
    }

    /// Seeds the Approved decision `decision-…` for `execution_id` and returns the request that executes it. The
    /// production writer of a decision needs the evidence of a real validator; that approval is not proven here.
    async fn planned_execution(
        fixture: &DiagnosticsFixture,
        source: &ModelLaneMessageRecord,
        catalog_model: &str,
        checkout: &Path,
        decision_id: &str,
        execution_id: &str,
        candidate_lane: &str,
        authority_lane: &str,
    ) -> OperatorChatRoutingLifecycleRequest {
        let authenticated = fixture.authenticated.as_ref().expect("public session");
        let exact = exact_scope(fixture);
        let channel = &fixture.native_channel.as_ref().expect("owned native channel").token;
        let seeder = AuthenticatedModelLaneFixture::attach(AuthenticatedModelLaneIdentity {
            scope: authenticated.scope.clone().expect("public workspace"),
            session_token: authenticated.session_token.clone(),
            channel_binding_hash: hex::encode(Sha256::digest(channel.as_bytes())),
            account_id: exact.owner_account_id.to_string(),
            principal_id: exact.actor_principal_id.to_string(),
            access_space_id: exact.access_space_id.to_string(),
            session_id: exact.authenticated_session_id.to_string(),
            actor_kind: "operator".into(),
            actor_id: exact.actor_principal_id.to_string(),
            workspace_id: authenticated.workspace_id.clone(),
            exact,
        }, fixture.isolated.storage()).await.expect("attach the signed-in owner for the seeded decision");

        let suffix = decision_id.strip_prefix("decision-").expect("decision id");
        let source_ref = format!("model-lane-message://{MESSAGE}");
        let crdt = |value: &Option<String>| value.clone().expect("the source message cites its applied change");
        let decision = seeder.seed_selecting_decision(NewModelLanePromotionDecision {
            decision_id: decision_id.into(),
            run_id: RUN.into(),
            trace_id: format!("trace-{RUN}"),
            decision_span_id: format!("span-{decision_id}"),
            parent_span_id: Some(source.message_span_id.clone()),
            linked_span_contexts: vec![source.message_span_id.clone()],
            coordinator_session_id: format!("coordinator-{RUN}"),
            routing_policy: ModelLaneRoutingPolicy::ValidatorLane,
            routing_launch_plan: vec![
                ModelLaneRoutingStageLaunchPlan {
                    stage_id: CANDIDATE_STAGE.into(),
                    dispatch_target: ModelLaneRoutingDispatchTarget::LocalModel,
                    lane_id: Some(candidate_lane.into()),
                    // The planned session, not the id of the catalog.
                    model_id: Some(ModelId::new_v7().to_string()),
                    provider: None,
                },
                ModelLaneRoutingStageLaunchPlan {
                    stage_id: VERDICT_STAGE.into(),
                    dispatch_target: ModelLaneRoutingDispatchTarget::Validator,
                    lane_id: Some(authority_lane.into()),
                    model_id: None,
                    provider: None,
                },
            ],
            input_refs: vec![source_ref.clone()],
            selected_input_refs: vec![source_ref.clone()],
            rejected_input_refs: Vec::new(),
            validator_authority_ref: Some(VALIDATOR_REF.into()),
            operator_authority_ref: None,
            expected_event_ledger_aggregate_type: "model_lane_message".into(),
            expected_event_ledger_aggregate_id: MESSAGE.into(),
            expected_event_ledger_version: source.event_stream_version,
            base_snapshot_ref: crdt(&source.crdt_base_snapshot_ref),
            current_base_snapshot_ref: crdt(&source.crdt_base_snapshot_ref),
            state_vector: crdt(&source.crdt_state_vector),
            current_state_vector: crdt(&source.crdt_state_vector),
            schema_id: "hsk.model_lane_message@1".into(),
            deterministic_tie_break_rule: "event_ledger_seq_then_message_id".into(),
            promotion_gate_ref: format!("promotion-gate://{suffix}"),
            promotion_receipt_ref: Some(format!("promotion-receipt://{suffix}")),
            promoted_artifact_ref: Some(format!("artifact://promoted/{suffix}")),
            promoted_artifact_sha256: Some(sample_sha256()),
            promoted_artifact_version: Some("1".into()),
            direct_authority_mutation_attempt_ref: None,
            event_ledger_stream_id: format!("mlane-stream-{RUN}"),
            work_packet_id: Some(WP_ID.into()),
            micro_task_id: Some("MT-008".into()),
            task_board_id: Some("task-board://wp-1".into()),
            owner_session: OWNER.into(),
            idempotency_key: format!("idem-{decision_id}"),
            replay_order_key: format!("00000090/promotion/{suffix}"),
            recovery_hint_ref: Some("usermanual://model-lane-validation-harness#recovery".into()),
            created_at_utc: "2026-07-18T00:00:00Z".into(),
            diagnostic_payload: json!({
                "fixture": "mt017-routing-lifecycle-diagnostics",
                "routing_stage_models": {CANDIDATE_STAGE: {"artifact_sha256": MODEL_SHA256}},
            }),
        }).await;
        assert_eq!(decision.outcome, ModelLanePromotionOutcome::Approved);

        let working_dir = checkout.join(suffix);
        std::fs::create_dir(&working_dir).expect("own checkout of the candidate stage");
        OperatorChatRoutingLifecycleRequest {
            execution_id: execution_id.into(),
            selecting_decision_id: decision.decision_id.clone(),
            authority: validator_authority(),
            context: ModelLaneRoutingExecutionContext {
                run_id: RUN.into(),
                trace_id: format!("trace-{RUN}"),
                run_span_id: format!("span-{RUN}"),
                coordinator_session_id: format!("coordinator-{RUN}"),
                locus_ref: format!("locus://wp1/mt008/{RUN}/coordinator-{RUN}"),
                work_packet_id: WP_ID.into(),
                micro_task_id: Some("MT-008".into()),
                task_board_id: "task-board://wp-1".into(),
                owner_session: OWNER.into(),
                initial_input_ref: source_ref,
                initial_input_sha256: source.payload_sha256.clone(),
            },
            stages: vec![
                OperatorChatRoutingStageRequest {
                    stage_id: CANDIDATE_STAGE.into(),
                    lane_id: Some(candidate_lane.into()),
                    selection: Some(OperatorChatSelection {
                        engine_profile: None,
                        engine_profile_session: None,
                        lane_kind: OperatorChatLaneKind::Local,
                        model_id: catalog_model.into(),
                        cloud_provider: None,
                        cli_provider: None,
                        working_dir: working_dir.to_str().expect("UTF-8 checkout path").into(),
                        worktree_id: None,
                        prompt: "produce MT-017 diagnostics candidate".into(),
                        owner_session: OWNER.into(),
                        parent_session_id: format!("coordinator-{RUN}"),
                        work_packet_id: Some(WP_ID.into()),
                        micro_task_id: Some("MT-008".into()),
                    }),
                    authority_lane_id: None,
                },
                OperatorChatRoutingStageRequest {
                    stage_id: VERDICT_STAGE.into(),
                    lane_id: Some(authority_lane.into()),
                    selection: None,
                    authority_lane_id: Some(authority_lane.into()),
                },
            ],
        }
    }

    /// One failed, one cancelled and one waiting execution of the run.
    async fn run_executions(
        fixture: &DiagnosticsFixture,
        routing: &Routing,
        source: &ModelLaneMessageRecord,
        catalog_model: &str,
    ) {
        let checkout = routing.checkout.path();
        // The planned authority lane is a model lane, so nobody may give the verdict.
        let failing = planned_execution(fixture, source, catalog_model, checkout,
            "decision-mt017-diagnostics-authority-failed", FAILED, FAILED_LANE, STALE_LANE).await;

        // Without the authority of the decision an execution does not begin, and nothing is stored.
        let mut unauthorized = failing.clone();
        unauthorized.execution_id = "execution-mt017-diagnostics-without-authority".into();
        unauthorized.authority = ModelLaneRoutingAuthority::default();
        let (status, body) = send(fixture, &routing.router, "POST", "/operator-chat/routing/lifecycle",
            serde_json::to_value(&unauthorized).expect("serialize the routing request"), None).await;
        assert!(!status.is_success(), "an execution without its authority must not begin: {status} {body}");
        let store = fixture.model_lane_store();
        let absent = signed_in(fixture, ResourceAction::Read, "fs.read",
            store.routing_execution_snapshot(&unauthorized.execution_id)).await.expect("read the refused execution");
        assert!(absent.is_none(), "a refused execution leaves no row");

        let failed = routing.execute(fixture, &failing).await;
        assert_eq!(failed.status, ModelLaneRoutingExecutionStatus::Failed);
        assert!(failed.failure_reason.is_some());
        assert!(failed.stages[VERDICT_STAGE].detail.as_deref().is_some_and(|detail| detail.contains("authority")),
            "{:?}", failed.stages[VERDICT_STAGE]);

        let cancelled = planned_execution(fixture, source, catalog_model, checkout,
            "decision-mt017-diagnostics-awaiting", CANCELLED, CANCELLED_LANE, VALIDATOR_LANE).await;
        let waiting = routing.execute(fixture, &cancelled).await;
        assert_eq!(waiting.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority,
            "routing failure={:?}; stages={:?}", waiting.failure_reason, waiting.stages);
        let ended = routing.cancel(fixture, CANCELLED, CANCEL_REASON).await;
        assert_eq!(ended.status, ModelLaneRoutingExecutionStatus::Cancelled);
        assert_eq!(ended.cancel_reason.as_deref(), Some(CANCEL_REASON));

        let awaiting = planned_execution(fixture, source, catalog_model, checkout,
            "decision-mt017-diagnostics-retained-awaiting", AWAITING, AWAITING_LANE, VALIDATOR_LANE).await;
        let waiting = routing.execute(fixture, &awaiting).await;
        assert_eq!(waiting.status, ModelLaneRoutingExecutionStatus::AwaitingAuthority,
            "routing failure={:?}; stages={:?}", waiting.failure_reason, waiting.stages);
    }

    /// The projected row names one stored receipt of its own aggregate, with the same sequence.
    async fn assert_receipt(fixture: &DiagnosticsFixture, kind: &str, id: &str, event_id: &str, event_seq: i64) {
        assert!(!event_id.is_empty() && event_seq > 0, "{kind} {id} names its event");
        let receipts = fixture.account_events(kind, id).await;
        let own = receipts.iter().filter(|receipt| receipt.event_id == event_id).collect::<Vec<_>>();
        assert_eq!(own.len(), 1, "{kind} {id}: one EventLedger receipt {event_id}");
        assert_eq!(own[0].event_sequence, event_seq, "{kind} {id}: the sequence of the EventLedger");
        assert_eq!((own[0].aggregate_type.as_str(), own[0].aggregate_id.as_str()), (kind, id));
    }

    /// The same for the rows of a routing execution. The waiting stage renews its lease, so its newest receipt may
    /// already be a later one than the projection names.
    async fn assert_routing_receipt(fixture: &DiagnosticsFixture, execution_id: &str, kind: &str, id: &str,
        event_id: &str, event_seq: i64) {
        assert!(!event_id.is_empty() && event_seq > 0, "{kind} {id} names its event");
        let store = fixture.model_lane_store();
        let receipts = signed_in(fixture, ResourceAction::Read, "fs.read",
            store.test_routing_execution_receipts(execution_id, kind, id)).await.expect("read the routing receipts");
        let own = receipts.iter().filter(|receipt| receipt.event_id == event_id).collect::<Vec<_>>();
        assert_eq!(own.len(), 1, "{kind} {id}: one EventLedger receipt {event_id}");
        assert_eq!(own[0].event_sequence, event_seq, "{kind} {id}: the sequence of the EventLedger");
        assert_eq!((own[0].aggregate_type.as_str(), own[0].aggregate_id.as_str()), (kind, id));
    }

    /// Every event reference of the projection against the EventLedger.
    async fn assert_projection_matches_event_ledger(
        fixture: &DiagnosticsFixture, projection: &ModelLaneDiagnosticsProjection,
    ) {
        let run = &projection.run;
        assert_receipt(fixture, "run", &run.run_id, &run.event_ledger_event_id, run.event_ledger_seq).await;
        assert_eq!(run.flight_recorder_correlation_id, run.event_ledger_event_id);
        for lane in &projection.lanes {
            assert_receipt(fixture, "lane", &lane.lane_id, &lane.event_ledger_event_id, lane.event_ledger_seq).await;
            assert_eq!(lane.flight_recorder_correlation_id, lane.event_ledger_event_id);
        }
        for message in &projection.messages {
            assert_receipt(fixture, "message", &message.message_id, &message.event_ledger_event_id,
                message.event_ledger_seq).await;
            assert_eq!(message.flight_recorder_correlation_id, message.event_ledger_event_id);
        }
        let [status] = projection.mt_runtime_statuses.as_slice() else {
            panic!("one microtask status: {:?}", projection.mt_runtime_statuses);
        };
        assert_receipt(fixture, "mt_runtime_status", "mt-status-mt008-rfv", &status.event_ledger_event_id,
            status.event_ledger_seq).await;
        for execution in &projection.routing_executions {
            let id = execution.execution_id.as_str();
            assert_receipt(fixture, "promotion_decision", &execution.selecting_decision_id,
                &execution.selecting_decision_event_id, execution.selecting_decision_event_seq).await;
            assert_routing_receipt(fixture, id, "model_lane_routing_execution", id,
                &execution.event_ledger_event_id, execution.event_ledger_seq).await;
            for stage in &execution.stages {
                assert_routing_receipt(fixture, id, "model_lane_routing_stage_attempt",
                    &format!("{id}:{}:{}", stage.stage_id, stage.attempt),
                    &stage.event_ledger_event_id, stage.event_ledger_seq).await;
                assert_routing_receipt(fixture, id, "model_lane_routing_outbox", &stage.outbox.command_id,
                    &stage.outbox.event_ledger_event_id, stage.outbox.event_ledger_seq).await;
            }
        }
    }

    fn assert_run_and_lanes(projection: &ModelLaneDiagnosticsProjection, model_id: &str, stale_model_id: &str) {
        assert_eq!(projection.schema_id, "hsk.model_lane_diagnostics_projection@3");
        assert_eq!(projection.surface_contract_id, "native_swarm_lane_diagnostics");
        let run = &projection.run;
        assert_eq!(run.run_id, RUN);
        assert_eq!(run.coordinator_session_id, "coordinator-run-mt008-diag");
        assert_eq!(run.routing_policy, "mixed_local_cloud_subagent");
        assert_eq!(run.artifact_namespace, "artifact://model-lane/run-mt008-diag");
        assert_eq!(run.work_packet_id.as_deref(), Some(WP_ID));
        assert_eq!(run.micro_task_id.as_deref(), Some("MT-008"));
        assert_eq!(run.task_board_id.as_deref(), Some("task-board://wp-1"));
        assert_eq!(run.owner_session, OWNER);
        assert_eq!(run.context_bundle_id, "ctx-run-mt008-diag");
        assert_eq!(run.memory_pack_ref, "memory-pack://fems/run-mt008-diag");

        assert_eq!(projection.lanes.len(), 6, "three display lanes plus three real routing-execution lanes");
        let lane = |id: &str| projection.lanes.iter().find(|lane| lane.lane_id == id)
            .unwrap_or_else(|| panic!("lane {id} is projected"));
        // Each sent its output. The two that reached the validator also sent the request for its verdict.
        for (routed, sent) in [(FAILED_LANE, 1), (CANCELLED_LANE, 2), (AWAITING_LANE, 2)] {
            assert_eq!(lane(routed).message_count, sent, "{routed}");
        }
        let known = lane(KNOWN_LANE);
        assert_eq!(known.model_id.as_deref(), Some(model_id));
        assert_eq!(known.model_display_name, "mt014-diagnostics-base");
        assert_eq!(known.model_stable_anchor.as_deref(), Some(MODEL_SHA256));
        assert!(known.model_anchor_unavailable_reason.is_none());
        let stale = lane(STALE_LANE);
        assert_eq!(stale.model_id.as_deref(), Some(stale_model_id));
        assert_eq!(stale.model_display_name, UNKNOWN_MODEL_LABEL);
        assert!(stale.model_anchor_unavailable_reason.as_deref().is_some_and(|reason| reason.contains("legacy")));
        assert_eq!(known.message_count, 1, "lane message_count is scoped to messages originating from this lane");
        assert_eq!(known.role, "implementer");
        assert_eq!(known.session_id, "session-lane-mt008-local");
        assert_eq!(known.model_session_id, "model-session-lane-mt008-local");
        assert_eq!(known.launch_authority, "model_runtime");
        assert_eq!(known.locus_ref.as_deref(), Some("locus://wp1/mt008/run-mt008-diag/session-lane-mt008-local"));
        assert_eq!(known.last_runtime_status_ref.as_deref(), Some("runtime-status://mt008/running"));
        assert_eq!(known.recovery_hint_ref.as_deref(), Some("usermanual://dexterity/diagnostics#lane"));
        assert_eq!(known.orphan_state, "reclaimable");
        assert_eq!(projection.reclaimable_lease_ids, vec!["lease-mt008-expired"]);
    }

    fn assert_messages_and_status(
        projection: &ModelLaneDiagnosticsProjection, source: &ModelLaneMessageRecord, crdt: &CrdtPosture,
    ) {
        assert_eq!(projection.messages.len(), 6, "the source, three candidate outputs and two authority requests");
        let first = &projection.messages[0];
        assert_eq!(first.message_id, MESSAGE);
        assert_eq!((&first.event_ledger_event_id, first.event_ledger_seq),
            (&source.event_ledger_event_id, source.event_ledger_seq));
        assert_eq!(first.payload_sha256, source.payload_sha256);
        assert_eq!(first.payload_ref, "artifact://model-lane/messages/msg-mt008-001");
        assert_eq!(first.to_lane, "coordinator");
        assert_eq!(first.routing_target_role.as_deref(), Some("coordinator"));
        assert_eq!(first.routing_correlation_id.as_deref(), Some("corr-run-mt008-diag-msg-mt008-001"));
        assert!(first.routing_requires_ack);
        assert_eq!(first.promotion_decision_id.as_deref(), Some("promotion://msg-mt008-001"));
        assert_eq!(first.promotion_gate_ref.as_deref(), Some("promotion-gate://msg-mt008-001"));
        assert_eq!(first.promotion_receipt_ref.as_deref(), Some("promotion-receipt://msg-mt008-001"));
        assert_eq!(first.proposal_ref.as_deref(), Some("proposal://mt008/msg-mt008-001"));
        assert_eq!(first.crdt_update_ref.as_deref(), Some(crdt.update_ref.as_str()));
        assert_eq!(first.crdt_base_snapshot_ref.as_deref(), Some(crdt.base_snapshot_ref.as_str()));
        assert_eq!(first.crdt_state_vector.as_deref(), Some(crdt.state_vector.as_str()));
        assert_eq!(first.crdt_proposal_ref.as_deref(), Some(crdt.proposal_ref.as_str()));
        assert_eq!(first.recovery_hint_ref.as_deref(), Some("usermanual://dexterity/diagnostics#message"));
        assert_eq!(first.loom_ref.as_deref(), Some("loom://run-mt008-diag/msg-mt008-001"));
        assert_eq!(first.fems_ref.as_deref(), Some("fems://run-mt008-diag/msg-mt008-001"));

        assert_eq!(projection.diagnostic_tiers.len(), 3);
        assert!(projection.diagnostic_tiers.iter().any(|tier| tier.tier == "flight_recorder" && tier.state == "wired"));
        assert_eq!(projection.mt_runtime_statuses.len(), 1);
        assert_eq!(projection.mt_runtime_statuses[0].micro_task_id, "MT-008");
    }

    fn assert_routing_executions(projection: &ModelLaneDiagnosticsProjection) {
        assert_eq!(projection.routing_executions.len(), 3);
        let execution = |id: &str| projection.routing_executions.iter().find(|row| row.execution_id == id)
            .unwrap_or_else(|| panic!("execution {id} is projected"));
        let stage_of = |id: &str, stage_id: &str| execution(id).stages.iter().find(|stage| stage.stage_id == stage_id)
            .unwrap_or_else(|| panic!("stage {stage_id} of {id} is projected"));

        let failed = execution(FAILED);
        assert_eq!(failed.status, "failed");
        // The execution has one fixed reason for every failed stage. The stage itself names the authority.
        assert!(failed.failure_reason.is_some());
        let refused = stage_of(FAILED, VERDICT_STAGE);
        assert_eq!(refused.state, "failed");
        assert!(refused.detail.as_deref().is_some_and(|detail| detail.contains("authority")), "{refused:?}");

        let cancelled = execution(CANCELLED);
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.cancel_reason.as_deref(), Some(CANCEL_REASON));
        assert!(cancelled.stages.iter()
            .all(|stage| stage.outbox.status == "acked" || stage.outbox.status == "cancelled"));

        let routing = execution(AWAITING);
        assert_eq!(routing.status, "awaiting_authority");
        assert!(routing.revision >= 4);
        assert!(routing.failure_reason.is_none());
        assert!(routing.cancel_reason.is_none());
        assert_eq!(routing.validator_authority_ref.as_deref(), Some(VALIDATOR_REF));
        let candidate = stage_of(AWAITING, CANDIDATE_STAGE);
        assert_eq!(candidate.state, "succeeded");
        assert_eq!(candidate.outbox.status, "acked");
        assert!(candidate.output_ref.is_some());
        assert!(candidate.output_message_ref.is_some());
        assert!(candidate.output_sha256.is_some());
        let verdict = stage_of(AWAITING, VERDICT_STAGE);
        assert_eq!(verdict.state, "awaiting_authority");
        assert_eq!(verdict.dependency_stage_ids, vec![CANDIDATE_STAGE]);
        assert_eq!(verdict.outbox.status, "claimed");
        assert_eq!(verdict.outbox.lease_owner, verdict.lease_owner);
        assert_eq!(verdict.outbox.fencing_token, verdict.fencing_token);
        assert_eq!(verdict.outbox.lease_expires_at_unix_ms, verdict.lease_expires_at_unix_ms);
        assert!(verdict.authority_request_message_ref.is_some());
        assert!(verdict.authority_ref.is_some());
    }

    fn assert_identity_labels(wire: &Value, model_id: &str, catalog: &ModelCatalog) {
        let known = wire["lanes"].as_array().and_then(|lanes| lanes.iter().find(|lane| lane["lane_id"] == KNOWN_LANE))
            .expect("serialized known-model lane");
        assert_eq!(known["model_id"], model_id);
        assert_eq!(known["model_display_name"], "mt014-diagnostics-base");
        assert_eq!(known["model_stable_anchor"], MODEL_SHA256);
        let (cloud, reason) = diagnostics_model_identity_label("cloud_model", "cloud", "openai", Some("gpt-4o-mini"),
            None, Some(catalog));
        assert_eq!(cloud, "openai / gpt-4o-mini");
        assert!(reason.is_none());
        let (subagent, reason) = diagnostics_model_identity_label("subagent", "subagent", "subagent",
            Some("subagent://coder"), None, Some(catalog));
        assert_eq!(subagent, "subagent / subagent://coder");
        assert!(reason.is_none());
    }

    /// The diagnostics routes behind another workspace selection of the host.
    fn mounted_for(state: &AppState, exact: ExactResourceScopeAttribution) -> Router {
        handshake_core::api::diagnostics::routes(state.clone())
            .layer(Extension(ProductLocalResourceScope::from_exact(exact).expect("complete host selection")))
    }

    /// Nobody can select another owner or workspace, also not while the owner reads.
    async fn assert_scope_is_bound_to_the_login(fixture: &DiagnosticsFixture, state: &AppState, scope: &Value) {
        let router = fixture.diagnostics_router();
        let exact = exact_scope(fixture);
        let get = |router: Router, assertion: Option<(&'static str, String)>| async move {
            send(fixture, &router, "GET", BY_ID, Value::Null, assertion).await
        };
        let own_owner = ("x-handshake-owner-account", exact.owner_account_id.as_uuid().to_string());
        let foreign_owner = ("x-handshake-owner-account", OwnerAccountId::mint().as_uuid().to_string());
        let foreign_workspace = ("x-handshake-workspace", "workspace-mt008-foreign".to_owned());
        let mut elsewhere = exact.clone();
        elsewhere.workspace_id = WorkspaceScopeRef::new("workspace-mt008-foreign").expect("foreign workspace");
        let elsewhere = mounted_for(state, elsewhere);

        let (status, text) = get(router.clone(), Some(own_owner)).await;
        assert_eq!(status, StatusCode::OK, "the own account may be named: {text}");
        let (own, owner, workspace, selection) = tokio::join!(
            get(router.clone(), None),
            get(router.clone(), Some(foreign_owner)),
            get(router.clone(), Some(foreign_workspace)),
            get(elsewhere, None),
        );
        assert_eq!(own.0, StatusCode::OK, "{}", own.1);
        assert_eq!(&parsed(&own.1)["resource_scope"], scope,
            "concurrent foreign reads cannot change the authorized privacy-safe scope commitment");
        assert_public_scope_fingerprints(&parsed(&own.1),
            fixture.authenticated.as_ref().expect("session").scope.as_ref().expect("workspace"));
        for (dimension, (status, text)) in
            [("owner header", owner), ("workspace header", workspace), ("mounted workspace", selection)] {
            assert_eq!(status, StatusCode::FORBIDDEN, "foreign {dimension}: {text}");
            assert!(parsed(&text).get("run").is_none(), "foreign {dimension}");
            assert_no_leak(&text, dimension);
        }

        // The other four dimensions come from the login alone. A host selection that differs in one of them gives
        // the login its own rows under its own scope.
        let mut mounts = std::array::from_fn::<_, 4, _>(|_| exact.clone());
        mounts[0].owner_account_id = OwnerAccountId::mint();
        mounts[1].actor_principal_id = ActorPrincipalId::mint();
        mounts[2].authenticated_session_id = AuthenticatedSessionRef::mint();
        mounts[3].access_space_id = AccessSpaceRef::mint();
        for mount in mounts {
            let (status, text) = get(mounted_for(state, mount), None).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert_eq!(&parsed(&text)["resource_scope"], scope, "the scope is that of the login");
        }
    }

    /// A store of another owner, actor, session, access space or workspace finds nothing, alone and beside the owner.
    async fn assert_five_foreign_stores_find_nothing(fixture: &DiagnosticsFixture) {
        let own = fixture.authenticated.as_ref().expect("session").scope.as_ref().expect("workspace");
        let mut scopes = std::array::from_fn::<_, 5, _>(|_| own.clone());
        scopes[0].owner_account_id = OwnerAccountId::mint();
        scopes[1].actor_principal_id = ActorPrincipalId::mint();
        scopes[2].authenticated_session = Some(AuthenticatedSessionRef::mint());
        scopes[3].access_space = Some(AccessSpaceRef::mint());
        scopes[4].workspace = Some(WorkspaceScopeRef::new("workspace-mt008-foreign").expect("foreign workspace"));
        let store = fixture.model_lane_store();
        let before = signed_in(fixture, ResourceAction::Read, "diagnostics.read", store.diagnostics_projection(RUN)).await
            .expect("the owner reads the run");
        for scope in scopes {
            let foreign = ModelLaneStore::new_scoped_with_lifecycle(fixture.isolated.storage().clone(), scope,
                fixture.isolated.storage().resource_access_lifecycle());
            let (authorized, denied) = tokio::join!(
                signed_in(fixture, ResourceAction::Read, "diagnostics.read", store.diagnostics_projection(RUN)),
                signed_in(fixture, ResourceAction::Read, "diagnostics.read", foreign.diagnostics_projection(RUN)),
            );
            assert_eq!(authorized.expect("the owner reads beside a foreign store"), before);
            assert_scope_denial(denied);
            assert_scope_denial(signed_in(fixture, ResourceAction::Read, "diagnostics.read",
                foreign.latest_diagnostics_projection()).await);
        }
    }

    /// Changes one stored value as the store owner, expects the typed integrity failure, and restores the value.
    async fn assert_tamper_fails_closed(
        fixture: &DiagnosticsFixture, table: &str, key: (&str, &str), column: &str,
        change: impl Fn(&Value) -> (TestMutationValue, TestMutationValue), detail: Option<&str>,
    ) {
        let storage = fixture.isolated.storage();
        let inspector = storage.test_inspector();
        let table = inspector.table_selector(table).await.expect("select the authority table");
        let field = |name: &str| table.field(name).expect("cataloged field");
        let rows = inspector.project(&table, &[field(column)],
            RowFilter::FieldEquals { field: field(key.0), value: key.1.into() }).await.expect("read the stored row");
        let [row] = rows.as_slice() else { panic!("one row {key:?}: {}", rows.len()) };
        let record_id = row.record_id.key_string().expect("text key");
        let (tampered, original) = change(&row.values[column]);

        storage.test_mutator().update_row(&table, record_id, &[TestFieldMutation::new(field(column), tampered)]).await
            .expect("tamper the stored lineage for the fail-closed proof");
        let router = fixture.diagnostics_router();
        let (status, text) = send(fixture, &router, "GET", BY_ID, Value::Null, None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{column}: {text}");
        let error = parsed(&text);
        assert_eq!(error["error"], "MODEL_LANE_DIAGNOSTICS_INTEGRITY_FAILURE", "{column}: {text}");
        assert!(error.get("run").is_none(), "{column}: no partial projection");
        if let Some(detail) = detail {
            assert!(string(&error, "detail").contains(detail), "{column}: {text}");
        }

        storage.test_mutator().update_row(&table, record_id, &[TestFieldMutation::new(field(column), original)]).await
            .expect("restore the stored lineage");
        let (status, text) = send(fixture, &router, "GET", BY_ID, Value::Null, None).await;
        assert_eq!(status, StatusCode::OK, "{column}: the restored run is read again: {text}");
    }

    async fn assert_closed_store_is_an_outage(fixture: &mut DiagnosticsFixture) {
        let (before, direct, latest) = {
            let operation = fixture.authorized_operation(ResourceAction::Read, "diagnostics.read").await;
            let store = fixture.model_lane_store();
            let router = fixture.diagnostics_router();
            let before = operation.run_with_configured_registry(fixture.capabilities.clone(),
                store.diagnostics_projection(RUN)).await.expect("projection before the store is closed");
            let direct = operation.run_with_configured_registry(fixture.capabilities.clone(), async {
                fixture.isolated.storage().shutdown().await.expect("close the store after a genuine authorization");
                store.latest_diagnostics_projection().await
            }).await;
            let latest = send(fixture, &router, "GET", LATEST, Value::Null, None).await;
            (before, direct, latest)
        };
        // Open again before the first assertion: the clean-up of the fixture needs the store.
        fixture.reopen().await;
        assert!(matches!(direct, Err(ModelLaneError::Surreal(_)) | Err(ModelLaneError::Storage(_))),
            "a closed store is a typed storage failure");
        let (status, text) = latest;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
        let error = parsed(&text);
        // The login is checked first, and it needs the same store.
        assert!(["MODEL_LANE_DIAGNOSTICS_AUTHORITY_UNAVAILABLE", "store_unavailable"].contains(&string(&error, "error")),
            "{text}");
        assert!(error.get("run").is_none(), "no partial projection");
        assert_no_leak(&text, "closed store");
        let store = fixture.model_lane_store();
        let after = signed_in(fixture, ResourceAction::Read, "diagnostics.read", store.diagnostics_projection(RUN)).await
            .expect("projection after the store is open again");
        assert_eq!(after, before);
    }

    /// Returns the answer of the diagnostics route while one execution waits for its validator.
    pub(super) async fn prove(fixture: &mut DiagnosticsFixture) -> Value {
        fixture.authenticate_workspace().await;
        let (model_id, first_catalog) = published_catalog(fixture, "models/mt014-diagnostics-model.gguf").await;
        let (model_id, stale_model_id) = (model_id.to_string(), ModelId::new_v7().to_string());
        let (source, crdt) = store_display_rows(fixture, &first_catalog, &model_id, &stale_model_id).await;
        let routing = Routing::mount(fixture, &first_catalog).await;
        run_executions(fixture, &routing, &source, &model_id).await;

        // The same artifact under a new model id and at a new path: only its hash still names the model of the lane.
        let (_, catalog) = published_catalog(fixture, "models/mt014-diagnostics-model-moved.gguf").await;
        let mut state = fixture.app_state();
        state.llm_client = Arc::new(CatalogClient {
            inner: InMemoryLlmClient::new("mounted-diagnostics-proof".into()),
            catalog: catalog.clone(),
        });
        fixture.activate_router(state.clone()).await;
        let router = fixture.diagnostics_router();

        let (status, text) = send(fixture, &router, "GET", BY_ID, Value::Null, None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let wire = parsed(&text);
        assert_public_scope_fingerprints(&wire,
            fixture.authenticated.as_ref().expect("session").scope.as_ref().expect("workspace"));
        assert_eq!(wire["resource_scope"].as_object().expect("typed privacy-safe scope").len(), 7,
            "the privacy-safe scope has no raw-id fields");
        let projection: ModelLaneDiagnosticsProjection =
            serde_json::from_value(wire.clone()).expect("typed diagnostics projection");
        assert_run_and_lanes(&projection, &model_id, &stale_model_id);
        assert_messages_and_status(&projection, &source, &crdt);
        assert_routing_executions(&projection);
        assert_identity_labels(&wire, &model_id, &catalog);
        assert_projection_matches_event_ledger(fixture, &projection).await;

        // The store gives the same rows as the route. The routing rows are left out: the waiting stage renews its lease.
        let store = fixture.model_lane_store();
        let stored = signed_in(fixture, ResourceAction::Read, "diagnostics.read",
            store.diagnostics_projection_with_model_catalog(RUN, Some(catalog.as_ref()))).await
            .expect("projection of the stored rows");
        assert_eq!(
            (&stored.run, &stored.lanes, &stored.messages, &stored.diagnostic_tiers, &stored.mt_runtime_statuses),
            (&projection.run, &projection.lanes, &projection.messages, &projection.diagnostic_tiers,
                &projection.mt_runtime_statuses),
        );
        assert_routing_executions(&stored);
        let latest = signed_in(fixture, ResourceAction::Read, "diagnostics.read",
            store.latest_diagnostics_projection_with_model_catalog(Some(catalog.as_ref()))).await
            .expect("the newest run of the owner");
        assert_eq!(latest.run.run_id, RUN);
        let (status, text) = send(fixture, &router, "GET", LATEST, Value::Null, None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(parsed(&text)["run"]["run_id"], RUN);
        assert_scope_is_bound_to_the_login(fixture, &state, &wire["resource_scope"]).await;

        // The projection is captured. From here on no lease may be renewed between two reads.
        routing.cancel(fixture, AWAITING, "the projection is captured").await;
        routing.retire().await;

        let (status, text) = send(fixture, &router, "GET", "/swarm/model-lanes/diagnostics/run-does-not-exist",
            Value::Null, Some(("x-handshake-owner-account",
                exact_scope(fixture).owner_account_id.as_uuid().to_string()))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        let error = parsed(&text);
        assert_eq!(error["error"], "MODEL_LANE_DIAGNOSTICS_NOT_FOUND");
        assert!(!string(&error, "detail").contains("run-does-not-exist"),
            "the detail must not name the run, or absence and denial stop being one answer: {text}");

        assert_tamper_fails_closed(fixture, "model_lane_routing_outbox",
            ("command_id", "routing-command:execution-mt017-diagnostics-awaiting:validator-verdict:1"),
            "event_ledger_seq", |stored| {
                let stored = stored.as_i64().expect("stored event sequence");
                (TestMutationValue::i64(stored + 1_000_000), TestMutationValue::i64(stored))
            }, Some("routing outbox")).await;
        assert_tamper_fails_closed(fixture, "model_lane_authority", ("aggregate_id", KNOWN_LANE), "record_json",
            |stored| {
                let stored = stored.as_str().expect("stored lane");
                let mut lane = parsed(stored);
                assert_eq!(lane["role"], "implementer");
                lane["role"] = "tampered-role".into();
                (TestMutationValue::string(lane.to_string()), TestMutationValue::string(stored))
            }, None).await;

        assert_five_foreign_stores_find_nothing(fixture).await;
        // The store can only be closed when no other handle is left.
        drop((router, store, state));
        assert_genuine_foreign_run_http_denial(fixture, RUN).await;
        assert_closed_store_is_an_outage(fixture).await;
        wire
    }
}

#[cfg(not(all(feature = "runtime-full", feature = "duckdb-flight-recorder")))]
#[test]
fn routing_diagnostics_conservation_requires_real_runtime_features() {
    panic!("routing diagnostics conservation requires existing runtime-full and duckdb-flight-recorder features plus genuine configured local and Validator CLI inputs; no skipped or synthetic proof");
}
