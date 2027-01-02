//! Shared authenticated identity and exact protected-resource authorization.
//!
//! Native process binding proves only the local transport channel. Persisted account, principal,
//! session, access-space, capability, and ResourceGrant state are resolved independently by the
//! Surreal-backed ResourceBroker before any protected product query is allowed.

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
    Json, Router,
};
use chrono::Duration;
use futures::future::BoxFuture;
use handshake_account_activation::WorkspaceActivationInput;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::kernel::KernelActor;
use crate::preferences::AccountSessionDuration;
use crate::storage::surreal::local_accounts::LocalSessionLifetime;
use crate::storage::surreal::resource_authority::{
    AuthorizationRequest, IssuedSession, ProvisionedPrincipal, RecordUserScope, ResourceAction,
    ResourceAuthorityError, ResourceGrantSpec, ResourceKind,
};
use crate::swarm_orchestration::model_lane::session_clean_up::{LoginAuthority, PassEnd, SessionCleanUp, StepResult};
use crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution;
use crate::{AccountBootstrapState, AppState};

pub(crate) async fn configured_registry_context(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    crate::storage::surreal::with_configured_capability_registry(
        state.capability_registry.clone(), next.run(request),
    ).await
}

const HSK_HEADER_SESSION_TOKEN: &str = "x-hsk-session-token";
const LOCAL_SESSION_TTL_HOURS: i64 = 12;
#[cfg(feature = "os-keychain")]
static SESSION_VAULT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(feature = "os-keychain")]
async fn run_session_vault_operation<T: Send + 'static>(
    operation: impl FnOnce() -> T + Send + 'static,
) -> Result<T, (StatusCode, Json<Value>)> {
    let guard = SESSION_VAULT_LOCK.lock().await;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        operation()
    })
    .await
    .map_err(|error| {
        tracing::error!(target: "handshake_core::resource_authority",
            phase = "vault_worker", cancelled = error.is_cancelled(), panicked = error.is_panic(),
            "local_authority_session_bootstrap_failed");
        constant_denial()
    })
}

#[derive(Clone, Debug)]
pub(crate) struct AuthorizedResourceContext {
    pub(crate) policy_version: i64,
    pub(crate) decision_id: String,
    pub(crate) account_id: String,
    pub(crate) principal_id: String,
    pub(crate) session_id: String,
    pub(crate) access_space_id: String,
    pub(crate) resource_id: String,
    pub(crate) actor_kind: String,
    pub(crate) actor_id: String,
    pub(crate) capability_profile_id: String,
    pub(crate) capability_id: String,
    pub(crate) delegation_chain: Vec<String>,
    pub(crate) record_user_scope: RecordUserScope,
}

#[derive(Clone, Debug)]
pub(crate) struct ReconciliationAuthority {
    session: IssuedSession,
    pub(crate) record_user_scope: RecordUserScope,
}

pub(crate) async fn reconciliation_authority(
    state: &AppState,
    capability_id: &'static str,
) -> Result<ReconciliationAuthority, ResourceAuthorityError> {
    let principal = state.surreal.issue_reconciliation_session().await?;
    let decision = authorize_reconciliation_queue(state, &principal.session, capability_id).await?;
    Ok(ReconciliationAuthority {
        record_user_scope: RecordUserScope {
            grant_id: Some(decision.grant_id.clone()),
            workspace_id: None,
            session_token: principal.session.token.clone(),
            channel_binding_hash: None,
            resource_id: decision.resource_id,
            session_id: decision.session_id,
            capability_id: capability_id.to_owned(),
            action: ResourceAction::Reconcile,
        },
        session: principal.session,
    })
}

async fn authorize_reconciliation_queue(
    state: &AppState,
    session: &IssuedSession,
    capability_id: &'static str,
) -> Result<
    crate::storage::surreal::resource_authority::AuthorizationDecision,
    ResourceAuthorityError,
> {
    state
        .surreal
        .authorize_protected_resource(AuthorizationRequest {
            session_token: session.token.clone(),
            channel_binding_hash: None,
            capability_id: capability_id.to_owned(),
            resource_kind: ResourceKind::ReconciliationQueue,
            external_resource_id: "mt109-protected-reconciliation".to_owned(),
            action: ResourceAction::Reconcile,
        })
        .await
}

/// Checks a kept authority against the stored session and grant, so that a withdrawal holds at
/// once. Opens no session.
pub(crate) async fn confirm_reconciliation_authority(
    state: &AppState,
    authority: &ReconciliationAuthority,
    capability_id: &'static str,
) -> Result<(), ResourceAuthorityError> {
    authorize_reconciliation_queue(state, &authority.session, capability_id)
        .await
        .map(|_| ())
}

pub(crate) async fn authorize_reconciliation_workspace(
    state: &AppState,
    authority: &ReconciliationAuthority,
    workspace_id: &str,
    capability_id: &'static str,
) -> Result<RecordUserScope, ResourceAuthorityError> {
    state
        .surreal
        .authorize_protected_resource(AuthorizationRequest {
            session_token: authority.session.token.clone(),
            channel_binding_hash: None,
            capability_id: capability_id.to_owned(),
            resource_kind: ResourceKind::ReconciliationQueue,
            external_resource_id: format!(
                "{}:{workspace_id}",
                crate::storage::surreal::resource_authority::RECONCILIATION_QUEUE_ID
            ),
            action: ResourceAction::Reconcile,
        })
        .await
        .map(|decision| RecordUserScope {
            grant_id: Some(decision.grant_id.clone()),
            workspace_id: Some(workspace_id.to_owned()),
            session_token: authority.session.token.clone(),
            channel_binding_hash: None,
            resource_id: decision.resource_id,
            session_id: decision.session_id,
            capability_id: capability_id.to_owned(),
            action: ResourceAction::Reconcile,
        })
}

impl AuthorizedResourceContext {
    pub(crate) fn capture_context(&self) -> crate::api::stage::CaptureContext {
        crate::api::stage::CaptureContext {
            actor_kind: self.actor_kind.clone(),
            actor_id: self.actor_id.clone(),
            limiter_principal: self.principal_id.clone(),
            actor: KernelActor::Operator(self.actor_id.clone()),
            kernel_task_run_id: format!("authority-task:{}", self.decision_id),
            session_run_id: self.session_id.clone(),
            // A channel credential is never copied into the authenticated identity context.
            binding_token: String::new(),
        }
    }
}

#[derive(Serialize)]
struct LocalSessionResponse {
    session_token: String,
    #[serde(flatten)]
    metadata: SessionMetadata,
}

#[derive(Serialize)]
struct SessionMetadata {
    schema_version: &'static str,
    account_id: String,
    principal_id: String,
    session_id: String,
    access_space_id: String,
    #[serde(flatten)]
    timing: LocalSessionLifetime,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalSessionExchange {
    account_id: String,
    principal_id: String,
    access_space_id: String,
    authentication_token: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LocalSessionOperation {
    Exchange(LocalSessionExchange),
    Activate(WorkspaceActivationInput),
}

pub struct WorkspaceActivationAcknowledgement {
    pub schema_version: &'static str,
    pub operation_id: uuid::Uuid,
    pub scope: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
}

impl Serialize for WorkspaceActivationAcknowledgement {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let acknowledgement = handshake_account_activation::WorkspaceActivationAcknowledgement {
            operation_id: self.operation_id,
            owner_account_id: self.scope.owner_account_id.to_string(),
            actor_principal_id: self.scope.actor_principal_id.to_string(),
            authenticated_session_id: self.scope.authenticated_session_id.to_string(),
            access_space_id: self.scope.access_space_id.to_string(),
            workspace_id: self.scope.workspace_id.to_string(),
        };
        handshake_account_activation::serialize_workspace_activation_ack(&acknowledgement, self.schema_version, serializer)
    }
}

pub struct WorkspaceActivationRequest {
    state: AccountBootstrapState,
    headers: HeaderMap,
    scope: crate::api::account_scope::ProductLocalResourceScope,
    operation_id: uuid::Uuid,
    original_scope: RecordUserScope,
    activation_authority: crate::storage::surreal::resource_authority::CapturedActivationAuthority,
    association: crate::swarm_orchestration::resource_scope::ResourceAccessGrantAssociation,
    reply: tokio::sync::oneshot::Sender<Result<WorkspaceActivationAcknowledgement, (StatusCode, Json<Value>)>>,
}

impl WorkspaceActivationRequest {
    pub fn scope(&self) -> &crate::api::account_scope::ProductLocalResourceScope {
        &self.scope
    }

    pub fn operation_id(&self) -> uuid::Uuid {
        self.operation_id
    }

    pub async fn authorize_for_publication(&self) -> Result<(), (StatusCode, Json<Value>)> {
        let session = authenticated_session_credentials_bootstrap(&self.state, &self.headers).await?;
        let lifecycle = self.state.surreal.resource_access_lifecycle();
        let (scope, association) = crate::api::model_lane_navigation::resolve_navigation_authorization(
            &self.state.surreal, &self.state.capability_registry, session,
            self.scope.exact().workspace_id.as_str(), &lifecycle,
        ).await?;
        if association != self.association
            || scope.session_id != self.original_scope.session_id
            || scope.resource_id != self.original_scope.resource_id
            || scope.grant_id != self.original_scope.grant_id
            || scope.capability_id != self.original_scope.capability_id
            || scope.action != self.original_scope.action
        {
            return Err(constant_denial());
        }
        lifecycle.authorize_association(&self.association).map_err(|_| constant_denial())
    }

    /// The request privately carries its original issued credentials across the activation
    /// channel. Navigation and publication authority do not authorize registry creation.
    pub(crate) async fn run_registry_initializer<T>(
        &self,
        operation: impl std::future::Future<Output = T>,
    ) -> Result<T, (StatusCode, Json<Value>)> {
        self.authorize_for_publication().await?;
        with_registry_initializer_authority(
            &self.state, &self.headers, self.scope.exact(), operation,
        ).await
    }

    /// The indexing of older documents for this activation. Take it before `acknowledge_with` consumes the request.
    pub(crate) fn document_index_catch_up(&self) -> DocumentIndexCatchUp {
        DocumentIndexCatchUp {
            state: self.state.clone(),
            headers: self.headers.clone(),
            scope: self.scope.exact().clone(),
        }
    }

    /// The clean-up after a crash for this activation. Take it before `acknowledge_with` consumes the request.
    pub(crate) fn earlier_session_clean_up(
        &self,
        runtime_instance: uuid::Uuid,
        stop: tokio_util::sync::CancellationToken,
    ) -> EarlierSessionCleanUp {
        EarlierSessionCleanUp {
            state: self.state.clone(),
            headers: self.headers.clone(),
            scope: self.scope.exact().clone(),
            runtime_instance,
            stop,
        }
    }

    pub async fn acknowledge_with<R, F>(self, runtime: &R, publication: F) -> Result<(), (StatusCode, Json<Value>)>
    where
        R: serde::Serialize + Sync,
        F: FnOnce() -> Result<(), (StatusCode, Json<Value>)> + Send,
    {
        use crate::storage::surreal::resource_authority::ResourceAuthorityError;
        let acknowledgement = WorkspaceActivationAcknowledgement {
            schema_version: "hsk.workspace_activation@1",
            operation_id: self.operation_id,
            scope: self.scope.exact().clone(),
        };
        let mut reply = Some(self.reply);
        let result = self.state.surreal.settle_activation_and_publish(
            &self.activation_authority, &self.state.capability_registry, runtime,
            || publication().map_err(|_| ResourceAuthorityError::InvalidInput("activation protected publication uncertain")),
            |_| {
                if let Some(reply) = reply.take() {
                    let _ = reply.send(Ok(acknowledgement));
                }
                Ok(())
            },
        ).await;
        if let Err(error) = result {
            tracing::warn!(error = ?error.cause, "workspace activation settlement remains uncertain");
            let error = activation_unavailable();
            if let Some(reply) = reply.take() { let _ = reply.send(Err(error.clone())); }
            return Err(error);
        }
        Ok(())
    }

    pub fn deny(self) {
        let _ = self.reply.send(Err(constant_denial()));
    }

    pub fn unavailable(self) {
        let _ = self.reply.send(Err(activation_unavailable()));
    }
}

const DOCUMENT_INDEX_BATCH: u32 = 16;

/// Indexes the documents, the saved views and the blocks without a document that the signed-in person created before
/// they wrote a search receipt, first the documents. The counts of the report cover all of them. It holds the
/// issued credentials of the activation, never the service client, and checks them again before every batch, so a
/// logout or a withdrawn right ends it. No `Debug`: the headers carry the session token.
pub(crate) struct DocumentIndexCatchUp {
    state: AccountBootstrapState,
    headers: HeaderMap,
    scope: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
}

/// What the whole run did, in counts, and why it ended.
#[derive(Debug, PartialEq)]
struct DocumentIndexReport {
    outcome: &'static str,
    indexed: u64,
    of_others: u64,
    skipped: u64,
    failed: u64,
}

impl DocumentIndexCatchUp {
    /// Runs until every document and block was looked at, `stop` is cancelled or the authority ends. `stop` takes effect
    /// between two of them, so whoever cancels it waits for this future. A failure is logged and goes no further.
    pub(crate) async fn run(self, stop: tokio_util::sync::CancellationToken) {
        let report = self.index_batches(&stop, DOCUMENT_INDEX_BATCH).await;
        if matches!(report.outcome, "complete" | "stopped") && report.failed == 0 {
            tracing::info!(target: "handshake_core::document_index", outcome = report.outcome,
                indexed = report.indexed, of_others = report.of_others, skipped = report.skipped,
                "indexing of older documents and blocks ended");
        } else {
            tracing::warn!(target: "handshake_core::document_index", outcome = report.outcome,
                indexed = report.indexed, of_others = report.of_others, skipped = report.skipped,
                failed = report.failed, "indexing of older documents and blocks ended with failures");
        }
    }

    async fn index_batches(
        &self,
        stop: &tokio_util::sync::CancellationToken,
        limit: u32,
    ) -> DocumentIndexReport {
        let database = crate::storage::surreal::SurrealDatabase::new(self.state.surreal.clone());
        let mut report = DocumentIndexReport {
            outcome: "complete", indexed: 0, of_others: 0, skipped: 0, failed: 0,
        };
        let workspace = self.scope.workspace_id.as_str();
        let mut after = String::new();
        let mut blocks = false;
        loop {
            if stop.is_cancelled() {
                report.outcome = "stopped";
                return report;
            }
            let batch = with_registry_initializer_authority(
                &self.state, &self.headers, &self.scope,
                Box::pin(async {
                    if blocks {
                        database.index_own_blocks_batch(workspace, &after, limit, stop).await
                    } else {
                        database.index_own_documents_batch(workspace, &after, limit, stop).await
                    }
                }),
            ).await;
            let batch = match batch {
                Ok(Ok(batch)) => batch,
                Ok(Err(_)) if !blocks => {
                    // The blocks do not wait for documents that cannot be read.
                    report.outcome = "batch_failed";
                    blocks = true;
                    after.clear();
                    continue;
                }
                Ok(Err(_)) => { report.outcome = "batch_failed"; return report; }
                Err(_) => { report.outcome = "authority_ended"; return report; }
            };
            report.indexed += batch.indexed;
            report.of_others += batch.of_others;
            report.skipped += batch.skipped;
            report.failed += batch.failed;
            match batch.next {
                Some(next) => after = next,
                None if !blocks && !stop.is_cancelled() => {
                    blocks = true;
                    after.clear();
                }
                None => {
                    if stop.is_cancelled() { report.outcome = "stopped"; }
                    return report;
                }
            }
        }
    }
}

/// Ends the sessions that earlier logins of the person who activated left open when their program was killed. See
/// [`SessionCleanUp`]. It holds the issued credentials of the activation, never the service client, and checks them
/// again before every search and every write, so a logout or a withdrawn right ends it. No `Debug`: the headers carry
/// the session token.
pub(crate) struct EarlierSessionCleanUp {
    state: AccountBootstrapState,
    headers: HeaderMap,
    scope: ExactResourceScopeAttribution,
    /// The running program, for the log.
    runtime_instance: uuid::Uuid,
    stop: tokio_util::sync::CancellationToken,
}

struct CleanUpWaits {
    /// A program counts as dead after two looks at least 30 seconds apart. Before the second there is nothing to end.
    first: std::time::Duration,
    between: std::time::Duration,
    /// After this time the rest waits for the next login.
    limit: std::time::Duration,
}

impl EarlierSessionCleanUp {
    /// Runs until nothing is open that a pass could end, the time is over, `stop` is cancelled or the authority ends. The
    /// session that is being ended is finished first, so whoever cancels `stop` waits for this future.
    pub(crate) async fn run(self) {
        self.state.surreal.set_session_clean_up_works(true);
        self.rounds(CleanUpWaits {
            first: std::time::Duration::from_secs(35),
            between: std::time::Duration::from_secs(30),
            limit: std::time::Duration::from_secs(600),
        })
        .await;
        self.state.surreal.set_session_clean_up_works(false);
    }

    async fn rounds(&self, waits: CleanUpWaits) -> &'static str {
        let started = tokio::time::Instant::now();
        let mut wait = waits.first;
        let mut closed = 0;
        let mut last = None;
        let outcome = loop {
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => break "stopped",
                _ = tokio::time::sleep(wait) => {}
            }
            if started.elapsed() >= waits.limit {
                break "time_over";
            }
            wait = waits.between;
            // The search reads with the rights of the program, so the right of the login is checked right before it.
            match with_registry_initializer_authority(&self.state, &self.headers, &self.scope, async {}).await {
                Ok(()) => {}
                Err((StatusCode::SERVICE_UNAVAILABLE, _)) => continue,
                Err(_) => break "authority_ended",
            }
            // Every round searches anew, because another login may have ended a session in the meantime.
            let found = tokio::select! {
                biased;
                _ = self.stop.cancelled() => break "stopped",
                found = SessionCleanUp::find(self.state.surreal.clone(), self.scope.clone(), self.runtime_instance) => found,
            };
            let mut clean_up = match found {
                Ok(clean_up) => clean_up,
                Err(error) => {
                    tracing::warn!(target: "handshake_core::session_clean_up", %error, "the search for interrupted sessions failed");
                    continue;
                }
            };
            let end = clean_up.pass(self).await;
            closed += clean_up.closed;
            last = Some(clean_up);
            match end {
                // Also when nothing was open at all: there is no second search before the next login.
                PassEnd::Done => break "complete",
                PassEnd::Waiting => {}
                PassEnd::LoginEnded if self.stop.is_cancelled() => break "stopped",
                PassEnd::LoginEnded => break "authority_ended",
            }
        };
        match last {
            Some(clean_up) => clean_up.log_summary(outcome, closed),
            None => tracing::info!(target: "handshake_core::session_clean_up", outcome, "no search for interrupted sessions ended"),
        }
        outcome
    }
}

impl LoginAuthority for EarlierSessionCleanUp {
    fn run<'a>(&'a self, step: BoxFuture<'a, StepResult>) -> BoxFuture<'a, Option<StepResult>> {
        Box::pin(async move {
            match with_registry_initializer_authority(&self.state, &self.headers, &self.scope, step).await {
                Ok(done) => Some(done),
                // The store did not answer. That says nothing about the login.
                Err((StatusCode::SERVICE_UNAVAILABLE, _)) => Some(Err("store_error")),
                Err(_) => None,
            }
        })
    }

    fn stopped(&self) -> bool {
        self.stop.is_cancelled()
    }
}

/// Independently admits the original request as a registry producer. This is not a
/// constructor from attribution: every call rechecks the signed channel, issued session,
/// canonical workspace and current Create grant before polling the producer future.
pub(crate) async fn with_registry_initializer_authority<T>(
    state: &AccountBootstrapState,
    headers: &HeaderMap,
    expected: &crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
    operation: impl std::future::Future<Output = T>,
) -> Result<T, (StatusCode, Json<Value>)> {
    use crate::swarm_orchestration::resource_scope::{
        ResourceAccessLifecycleDecision, ResourceAccessLifecycleState,
    };
    match state.surreal.resource_access_lifecycle().decision(expected) {
        Ok(ResourceAccessLifecycleDecision::Unknown)
        | Ok(ResourceAccessLifecycleDecision::Known { state: ResourceAccessLifecycleState::Active, .. }) => {},
        _ => return Err(constant_denial()),
    }
    let session = authenticated_session_credentials_bootstrap(state, headers).await?;
    if session.context.identity.account_id != expected.owner_account_id.as_uuid().to_string()
        || session.context.identity.principal_id != expected.actor_principal_id.as_uuid().to_string()
        || session.context.session_id != expected.authenticated_session_id.as_uuid().to_string()
        || session.context.identity.access_space_id != expected.access_space_id.as_uuid().to_string()
    {
        return Err(constant_denial());
    }
    let resource = state.surreal.canonical_resource_locator(
        ResourceKind::Workspace, expected.workspace_id.as_str(),
    ).await.map_err(|_| constant_denial())?.ok_or_else(constant_denial)?;
    if resource.owner_account_id != surrealdb::types::RecordId::new(
        "local_accounts", session.context.identity.account_id,
    ) || resource.access_space_id != surrealdb::types::RecordId::new(
        "access_spaces", session.context.identity.access_space_id,
    ) || resource.external_resource_id != expected.workspace_id.as_str() {
        return Err(constant_denial());
    }
    let admission = authorize_bootstrap_request(
        state, headers, "fs.write", ResourceKind::Workspace,
        expected.workspace_id.as_str(), ResourceAction::Create,
    ).await?;
    if admission.account_id != expected.owner_account_id.as_uuid().to_string()
        || admission.principal_id != expected.actor_principal_id.as_uuid().to_string()
        || admission.session_id != expected.authenticated_session_id.as_uuid().to_string()
        || admission.access_space_id != expected.access_space_id.as_uuid().to_string()
    {
        return Err(constant_denial());
    }
    let actor = match admission.actor_kind.as_str() {
        "operator" => KernelActor::Operator(admission.actor_id),
        "system" => KernelActor::System(admission.actor_id),
        "session_broker" => KernelActor::SessionBroker(admission.actor_id),
        "model_adapter" => KernelActor::ModelAdapter(admission.actor_id),
        "toolgate" => KernelActor::ToolGate(admission.actor_id),
        "validation_runner" => KernelActor::ValidationRunner(admission.actor_id),
        "promotion_gate" => KernelActor::PromotionGate(admission.actor_id),
        _ => return Err(constant_denial()),
    };
    Ok(state.surreal.with_record_user_scope(
        admission.record_user_scope,
        crate::storage::surreal::event_ledger::with_loom_session_receipt(
            actor, expected.workspace_id.as_str().to_owned(), operation,
        ),
    ).await)
}
fn activation_unavailable() -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "activation_unavailable"})),
    )
}

async fn session_operation(
    State(state): State<AccountBootstrapState>,
    axum::Extension(activation): axum::Extension<Option<tokio::sync::mpsc::Sender<WorkspaceActivationRequest>>>,
    headers: HeaderMap,
    Json(operation): Json<LocalSessionOperation>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match operation {
        LocalSessionOperation::Exchange(exchange) => {
            let Json(response) = exchange_local_session(State(state), headers, Json(exchange)).await?;
            serde_json::to_value(response).map(Json).map_err(|_| constant_denial())
        }
        LocalSessionOperation::Activate(input) => {
            if input.operation_id.is_nil() || input.workspace_id.trim().is_empty() {
                return Err(constant_denial());
            }
            let sender = activation.ok_or_else(activation_unavailable)?;
            let session = authenticated_session_credentials_bootstrap(&state, &headers).await?;
            let lifecycle = state.surreal.resource_access_lifecycle();
            let (original_scope, association) = crate::api::model_lane_navigation::resolve_navigation_authorization(
                &state.surreal, &state.capability_registry, session, &input.workspace_id, &lifecycle,
            ).await?;
            let scope = crate::api::account_scope::ProductLocalResourceScope::from_exact(association.exact.clone())
                .map_err(|_| constant_denial())?;
            let activation_authority = state.surreal.capture_activation_authority(
                input.operation_id, original_scope.clone(), association.clone(), &state.capability_registry,
            ).await.map_err(|error| match error {
                crate::storage::surreal::resource_authority::ResourceAuthorityError::Storage(_) => activation_unavailable(),
                _ => constant_denial(),
            })?;
            let (reply, result) = tokio::sync::oneshot::channel();
            sender.send(WorkspaceActivationRequest {
                state, headers, scope, operation_id: input.operation_id,
                original_scope, activation_authority, association, reply,
            }).await.map_err(|_| activation_unavailable())?;
            let acknowledgement = result.await.map_err(|_| activation_unavailable())??;
            serde_json::to_value(acknowledgement).map(Json).map_err(|_| constant_denial())
        }
    }
}

pub(crate) fn activation_observation_error_response(
    error: crate::storage::surreal::resource_authority::ActivationObservationError,
) -> (StatusCode, Json<Value>) {
    use crate::storage::surreal::resource_authority::ActivationObservationError;
    match error {
        ActivationObservationError::Authentication => constant_denial(),
        ActivationObservationError::NotFound => (StatusCode::NOT_FOUND, Json(json!({"error":"not_found"}))),
        ActivationObservationError::Unavailable => activation_unavailable(),
    }
}

async fn workspace_activation_observation(
    State(state): State<AccountBootstrapState>,
    Path((workspace_id, operation_id)): Path<(String, uuid::Uuid)>,
    mounted: Option<axum::Extension<crate::api::workspace_activation_readiness::MountedApiState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let session=authenticated_session_credentials_bootstrap(&state,&headers).await?;
    let axum::Extension(mounted)=mounted.ok_or_else(activation_unavailable)?;
    crate::api::workspace_activation_readiness::observe_workspace_activation(
        &mounted,&state,&session.session_token,&session.channel_binding_hash,&workspace_id,operation_id,
    ).await
}

pub fn routes(state: AppState) -> Router {
    account_routes(AccountBootstrapState::from(&state), None)
}

pub fn bootstrap_routes(
    state: AccountBootstrapState,
    activation: tokio::sync::mpsc::Sender<WorkspaceActivationRequest>,
) -> Router {
    account_routes(state, Some(activation))
}

fn account_routes(
    state: AccountBootstrapState,
    activation: Option<tokio::sync::mpsc::Sender<WorkspaceActivationRequest>>,
) -> Router {
    let router = Router::new()
        .route("/authority/setup", get(setup_status).post(setup_owner))
        .route("/authority/login", post(login_owner))
        .route("/authority/session", get(current_session).post(session_operation))
        .route("/authority/session/lifetime", put(set_session_lifetime))
        .route("/authority/workspaces/:workspace_id/activation/:operation_id", get(workspace_activation_observation))
        .route("/authority/logout", post(logout))
        ;
    #[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
    let router = router
        .route("/authority/member-enrollments", post(issue_member_enrollment))
        .route("/authority/member-enrollments/:operation_id", get(observe_member_enrollment))
        .route("/authority/member-enrollments/:operation_id/redeem", post(redeem_member_enrollment))
        .route("/authority/member-enrollments/:operation_id/revoke", post(revoke_member_enrollment))
        .route("/authority/member-enrollment-administrator/confirmation", post(confirm_first_owner_administration));
    router.layer(axum::Extension(activation)).with_state(state)
}


// NEW authority.rs input boundary for the four selected enrollment routes.
// No route is mounted by this candidate. Account's server-current constructors,
// canonical recipient descriptor lookup and Update revocation are dependencies.
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
struct MemberEnrollmentSecret(zeroize::Zeroizing<String>);

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
impl<'de> serde::Deserialize<'de> for MemberEnrollmentSecret {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = <String as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self(zeroize::Zeroizing::new(value)))
    }
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
impl MemberEnrollmentSecret {
    fn into_zeroizing(self) -> zeroize::Zeroizing<String> {
        self.0
    }

    fn into_owned(self) -> String {
        let mut value = self.0;
        std::mem::take(&mut *value)
    }
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberEnrollmentIssueRequest {
    // Untrusted candidate operation UUID. Account admits the immutable
    // original once and compares complete selectors and credentials on replay.
    request_id: uuid::Uuid,
    account_name: String,
    workspace_id: String,
    administrator_resource: String,
    current_password: MemberEnrollmentSecret,
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberEnrollmentRedeemRequest {
    invitation_secret: MemberEnrollmentSecret,
    password: MemberEnrollmentSecret,
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberEnrollmentRevokeRequest {
    request_id: uuid::Uuid,
    workspace_id: String,
    administrator_resource: String,
    current_password: MemberEnrollmentSecret,
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
fn member_enrollment_request<T>(
    request: Result<axum::Json<T>, axum::extract::rejection::JsonRejection>,
) -> Result<T, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    match request {
        Ok(axum::Json(request)) => Ok(request),
        // Never display/debug/log decoder errors or reflect submitted values.
        Err(_) => Err(member_enrollment_refused("input", "the body is not a valid request")),
    }
}

/// The log line of a refused member enrollment. The caller still gets only the constant answer.
/// `reason` is the text of an error; it passes `without_values` first.
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
fn member_enrollment_refused(step: &'static str, reason: &str) -> (StatusCode, Json<Value>) {
    tracing::warn!(target: "handshake_core::resource_authority", step,
        reason = %without_values(reason), "a member enrollment request was refused");
    constant_denial()
}

/// An engine error can repeat a submitted or stored value. Quoted parts and every word with a digit, `:` inside, `@`
/// or more than 40 characters are left out, which covers ids, tokens, hashes and quoted names.
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
fn without_values(text: &str) -> String {
    let (mut open, mut plain) = (None, String::new());
    for c in text.chars() {
        match open {
            Some(end) if c == end => open = None,
            Some(_) => {}
            None => match c {
                // An apostrophe inside a word opens nothing.
                '\'' if plain.ends_with(char::is_alphanumeric) => plain.push(c),
                '\'' | '"' | '`' => { open = Some(c); plain.push('*'); }
                '\u{27e8}' => { open = Some('\u{27e9}'); plain.push('*'); }
                // A stored row: it can be nested, so nothing after it is kept.
                '{' => { plain.push('*'); break; }
                _ => plain.push(c),
            },
        }
    }
    let words: Vec<&str> = plain.split_whitespace().map(|word| {
        let inner = word.trim_end_matches(|c: char| c.is_ascii_punctuation());
        if inner.len() > 40 || inner.contains([':', '@']) || inner.chars().any(|c| c.is_ascii_digit()) { "*" } else { word }
    }).collect();
    words.join(" ").chars().take(300).collect()
}

// NEW retained HTTP caller owner for api::authority.rs.
// One instance per actual storage owner, supplied as a mandatory Extension.
// No public auth constructor, caller proof map, new credential or global registry.
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
mod member_enrollment_http_owner {
    use super::*;
    use crate::model_runtime::cloud::member_enrollment as invitation;
    use crate::storage::surreal::{SurrealStorage, resource_authority as account};
    use std::{collections::HashMap, future::Future, sync::{Arc, Mutex, OnceLock}};

    pub(crate) enum WorkerFailure<E> { Outcome(E), Join(tokio::task::JoinError), Unobserved }
    impl<E> WorkerFailure<E> {
        /// Step and text for the log line of the refusal.
        pub(super) fn reason(&self, of: impl FnOnce(&E) -> (&'static str, String)) -> (&'static str, String) {
            match self {
                Self::Outcome(failure) => of(failure),
                Self::Join(error) if error.is_panic() => ("worker", "the worker panicked".into()),
                Self::Join(_) => ("worker", "the worker was cancelled".into()),
                Self::Unobserved => ("worker", "the worker was not started".into()),
            }
        }
    }
    /// For the drain of the shutdown: a finished worker, and `settled` for its failure. A lost worker is not settled.
    fn worker_settled<T, E>(outcome: &Result<T, WorkerFailure<E>>, settled: impl FnOnce(&E) -> bool) -> bool {
        match outcome {
            Ok(_) => true,
            Err(WorkerFailure::Outcome(failure)) => settled(failure),
            Err(WorkerFailure::Join(_) | WorkerFailure::Unobserved) => false,
        }
    }
    struct WorkerState<T, E> {
        handle: Option<tokio::task::JoinHandle<Result<T, E>>>,
        outcome: Option<Arc<Result<T, WorkerFailure<E>>>>,
    }
    pub(crate) struct Worker<T, E> { state: tokio::sync::Mutex<WorkerState<T, E>> }
    impl<T: Send + Sync + 'static, E: Send + Sync + 'static> Worker<T, E> {
        fn unstarted() -> Self {
            Self { state: tokio::sync::Mutex::new(WorkerState { handle: None, outcome: None }) }
        }
        fn start(&self, future: impl Future<Output = Result<T, E>> + Send + 'static) {
            let mut state = self.state.try_lock().expect("new retained HTTP worker");
            assert!(state.handle.is_none() && state.outcome.is_none());
            state.handle = Some(tokio::spawn(future));
        }
        pub(crate) async fn wait(&self) -> Arc<Result<T, WorkerFailure<E>>> {
            let mut state = self.state.lock().await;
            if let Some(outcome) = &state.outcome { return outcome.clone(); }
            let outcome = match state.handle.as_mut() {
                Some(handle) => match handle.await {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(error)) => Err(WorkerFailure::Outcome(error)),
                    Err(error) => Err(WorkerFailure::Join(error)),
                },
                None => Err(WorkerFailure::Unobserved),
            };
            state.handle.take();
            let outcome = Arc::new(outcome);
            state.outcome = Some(outcome.clone());
            outcome
        }
    }

    struct IssueInput {
        operation: uuid::Uuid,
        account_name: String,
        workspace: String,
        administrator_resource: String,
        credentials: account::RoleAuthorityAuthInput,
        password: zeroize::Zeroizing<String>,
    }
    impl IssueInput {
        fn selectors(&self) -> account::MemberInvitationIssueSelectors {
            account::MemberInvitationIssueSelectors {
                operation_id: self.operation, account_name: self.account_name.clone(),
                workspace_id: self.workspace.clone(), administrator_resource: self.administrator_resource.clone(),
            }
        }
    }
    pub(crate) enum IssueFailure {
        Capture(account::MemberInvitationIssueSeedError),
        Admission(account::MemberInvitationIssueBoundaryError),
        DifferentOriginal { retained: invitation::Ticket },
        RegistryPoisoned { retained: invitation::Ticket },
    }
    fn admission_reason<E>(error: &invitation::InvitationAdmissionError<E>, writer: impl FnOnce(&E) -> String) -> String {
        use invitation::InvitationAdmissionError as Refused;
        match error {
            Refused::Closed { .. } => "the invitation service is closed".into(),
            Refused::RegistryPoisoned { .. } => "the invitation registry is poisoned".into(),
            Refused::Writer { failure, .. } => writer(failure),
            Refused::Service(_) => "the invitation service refused the original".into(),
        }
    }
    impl IssueFailure {
        pub(super) fn reason(&self) -> (&'static str, String) {
            use account::MemberInvitationIssueBoundaryError as Boundary;
            match self {
                Self::Capture(failure) => ("capture of the request", failure.error.to_string()),
                Self::Admission(Boundary::Authentication { error, .. }) => ("password check", error.to_string()),
                Self::Admission(Boundary::Observation { error }) =>
                    ("look up of the original", admission_reason(error, |never| match *never {})),
                Self::Admission(Boundary::Capture { error, .. }) => ("capture of the original", error.to_string()),
                Self::Admission(Boundary::Configuration { error, .. }) => ("configuration of the writer", error.to_string()),
                Self::Admission(Boundary::Admission(error)) => ("admission", admission_reason(error, |error| error.to_string())),
                Self::DifferentOriginal { .. } => ("admission", "another original has this request".into()),
                Self::RegistryPoisoned { .. } => ("admission", "the request registry is poisoned".into()),
            }
        }
        /// The capture only reads. Where a ticket exists, the drain of the invitation lifecycle judges its worker.
        fn settled_for_shutdown(&self) -> bool {
            match self {
                Self::Capture(_) | Self::DifferentOriginal { .. } => true,
                Self::Admission(error) => error.settled_for_shutdown(),
                Self::RegistryPoisoned { .. } => false,
            }
        }
    }
    pub(crate) struct IssueFrame {
        input: IssueInput,
        seed: Arc<account::MemberInvitationIssueSeed>,
        pub(crate) worker: Worker<invitation::Ticket, IssueFailure>,
        submission: OnceLock<invitation::OriginalSubmission>,
        delivery: OnceLock<Result<Arc<account::MemberInvitationDeliveryFrame>, Arc<invitation::AccountError>>>,
    }
    impl IssueFrame {
        pub(crate) fn operation_id(&self) -> uuid::Uuid { self.input.operation }
        fn matches(&self, storage: &SurrealStorage, input: &IssueInput) -> bool {
            self.seed.matches_redelivery(storage, &input.selectors(), &input.credentials)
                && self.input.password.as_str() == input.password.as_str()
        }
        async fn issue(self: Arc<Self>, owner: Arc<MemberEnrollmentHttpRuntime>)
            -> Result<invitation::Ticket, IssueFailure> {
            let captured = owner.storage.capture_member_invitation_submission(
                self.seed.clone(), owner.registry.clone(),
            ).await.map_err(IssueFailure::Capture)?;
            let original = captured.original().clone();
            let _ = self.submission.set(original.clone());
            let ticket = owner.storage.admit_original_member_invitation(
                &owner.lifecycle, owner.registry.clone(), self.input.credentials.clone(),
                original, self.input.password.as_str().to_owned(),
            ).await.map_err(IssueFailure::Admission)?;
            owner.note_issued(&self, &ticket)?;
            Ok(ticket)
        }
    }

    pub(crate) enum ReadOutput {
        Issuer(account::MemberInvitationMetadata),
        RevokeMetadata(account::MemberRevocationMetadata),
        RevokeReceipt(account::MemberRevocationObserved),
    }
    pub(crate) enum ReadFailure {
        Issuer(invitation::AccountError),
        Authority(account::ResourceAuthorityError),
        Deadline,
    }
    impl ReadFailure {
        pub(super) fn reason(&self) -> (&'static str, String) {
            match self {
                Self::Issuer(error) => ("read of the invitation", error.to_string()),
                Self::Authority(error) => ("read of the revocation", error.to_string()),
                Self::Deadline => ("read", "the time was over before the start".into()),
            }
        }
    }
    enum ReadInput {
        Issuer { operation: uuid::Uuid, credentials: account::RoleAuthorityAuthInput },
        RevokeMetadata { operation: uuid::Uuid, workspace: String, administrator_resource: String,
            credentials: account::RoleAuthorityAuthInput },
        RevokeReceipt { operation: uuid::Uuid, request: uuid::Uuid, workspace: String,
            administrator_resource: String, credentials: account::RoleAuthorityAuthInput },
    }
    pub(crate) struct ReadFrame {
        input: ReadInput,
        deadline: tokio::time::Instant,
        pub(crate) worker: Worker<ReadOutput, ReadFailure>,
    }
    impl ReadFrame {
        async fn read(self: Arc<Self>, owner: Arc<MemberEnrollmentHttpRuntime>)
            -> Result<ReadOutput, ReadFailure> {
            if tokio::time::Instant::now() >= self.deadline { return Err(ReadFailure::Deadline); }
            SurrealStorage::with_operation_deadline(self.deadline.into_std(), async {
                match &self.input {
                    ReadInput::Issuer { operation, credentials } =>
                        owner.storage.current_member_invitation_metadata(
                            *operation, owner.registry.clone(), credentials.clone(), self.deadline,
                        ).await.map(ReadOutput::Issuer).map_err(ReadFailure::Issuer),
                    ReadInput::RevokeMetadata { operation, workspace, administrator_resource, credentials } =>
                        owner.storage.current_member_revocation_metadata(
                            &owner.registry, credentials.clone(), *operation, workspace, administrator_resource,
                        ).await.map(ReadOutput::RevokeMetadata).map_err(ReadFailure::Authority),
                    ReadInput::RevokeReceipt { operation, request, workspace, administrator_resource, credentials } =>
                        owner.storage.observe_server_member_revocation(
                            &owner.registry, credentials.clone(), *request, *operation, workspace, administrator_resource,
                        ).await.map(ReadOutput::RevokeReceipt).map_err(ReadFailure::Authority),
                }
            }).await
        }
    }

    enum RejectionReason { Closing, Poisoned, DifferentOriginal, Seed(invitation::AccountError), Deadline }
    enum RejectedInput { Issue(IssueInput), Read(ReadInput) }
    pub(crate) struct Rejected { _input: RejectedInput, _reason: RejectionReason }
    impl Rejected {
        pub(super) fn reason(&self) -> String {
            match &self._reason {
                RejectionReason::Closing => "the store is closing".into(),
                RejectionReason::Poisoned => "the request registry is poisoned".into(),
                RejectionReason::DifferentOriginal => "another original has this request".into(),
                RejectionReason::Seed(error) => error.to_string(),
                RejectionReason::Deadline => "no time limit could be set".into(),
            }
        }
    }
    struct Admissions {
        closing: bool,
        issues: HashMap<uuid::Uuid, Arc<IssueFrame>>,
        submissions: Vec<Arc<IssueFrame>>,
        reads: Vec<Arc<ReadFrame>>,
        deliveries: Vec<Arc<account::MemberInvitationDeliveryFrame>>,
        rejected: Vec<Arc<Rejected>>,
    }
    pub(crate) struct MemberEnrollmentHttpRuntime {
        storage: SurrealStorage,
        registry: Arc<crate::capabilities::CapabilityRegistry>,
        lifecycle: Arc<invitation::InvitationLifecycle>,
        admission: Mutex<Admissions>,
    }
    pub(crate) struct MemberEnrollmentHttpShutdownInventory {
        pub(crate) healthy: bool,
        pub(crate) issues: Vec<Arc<IssueFrame>>,
        pub(crate) reads: Vec<Arc<ReadFrame>>,
        pub(crate) deliveries: Vec<Arc<account::MemberInvitationDeliveryFrame>>,
    }
    impl MemberEnrollmentHttpRuntime {
        pub(crate) fn new(storage: SurrealStorage,
            registry: Arc<crate::capabilities::CapabilityRegistry>,
            lifecycle: Arc<invitation::InvitationLifecycle>) -> Arc<Self> {
            Arc::new(Self { storage, registry, lifecycle, admission: Mutex::new(Admissions {
                closing: false, issues: HashMap::new(), submissions: Vec::new(), reads: Vec::new(),
                deliveries: Vec::new(), rejected: Vec::new(),
            }) })
        }
        pub(crate) fn begin_shutdown(&self) -> MemberEnrollmentHttpShutdownInventory {
            let (mut gate, healthy) = match self.admission.lock() {
                Ok(gate) => (gate, true), Err(poisoned) => (poisoned.into_inner(), false),
            };
            gate.closing = true;
            MemberEnrollmentHttpShutdownInventory {
                healthy, issues: gate.submissions.clone(),
                reads: gate.reads.clone(), deliveries: gate.deliveries.clone(),
            }
        }
        pub(super) fn registry(&self) -> Arc<crate::capabilities::CapabilityRegistry> {
            self.registry.clone()
        }
        pub(super) fn begin_issue(self: &Arc<Self>, request: MemberEnrollmentIssueRequest,
            credentials: account::RoleAuthorityAuthInput) -> Result<Arc<IssueFrame>, Arc<Rejected>> {
            let input = IssueInput {
                operation: request.request_id, account_name: request.account_name, workspace: request.workspace_id,
                administrator_resource: request.administrator_resource, credentials,
                password: request.current_password.into_zeroizing(),
            };
            let (mut gate, poisoned) = match self.admission.lock() {
                Ok(gate) => (gate, false), Err(poisoned) => (poisoned.into_inner(), true),
            };
            let reason = if poisoned { Some(RejectionReason::Poisoned) }
                else if gate.closing { Some(RejectionReason::Closing) }
                else { None };
            if let Some(reason) = reason {
                gate.closing |= poisoned;
                let rejected = Arc::new(Rejected { _input: RejectedInput::Issue(input), _reason: reason });
                gate.rejected.push(rejected.clone()); return Err(rejected);
            }
            if let Some(frame) = gate.issues.get(&input.operation) {
                if frame.matches(&self.storage, &input) { return Ok(frame.clone()); }
                let rejected = Arc::new(Rejected {
                    _input: RejectedInput::Issue(input), _reason: RejectionReason::DifferentOriginal,
                });
                gate.rejected.push(rejected.clone()); return Err(rejected);
            }
            if let Some(frame) = gate.submissions.iter().find(|frame| frame.matches(&self.storage, &input)) {
                return Ok(frame.clone());
            }
            let seed = match account::MemberInvitationIssueSeed::new(
                &self.storage, input.selectors(), input.credentials.clone(),
            ) {
                Ok(seed) => seed,
                Err(error) => {
                    let rejected = Arc::new(Rejected {
                        _input: RejectedInput::Issue(input), _reason: RejectionReason::Seed(error),
                    });
                    gate.rejected.push(rejected.clone()); return Err(rejected);
                }
            };
            let frame = Arc::new(IssueFrame {
                input, seed, worker: Worker::unstarted(), submission: OnceLock::new(), delivery: OnceLock::new(),
            });
            gate.submissions.push(frame.clone());
            // The strong original frame is registered before the first worker poll.
            frame.worker.start(frame.clone().issue(self.clone()));
            Ok(frame)
        }

        fn note_issued(&self, frame: &Arc<IssueFrame>, ticket: &invitation::Ticket)
            -> Result<(), IssueFailure> {
            let mut gate = match self.admission.lock() {
                Ok(gate) => gate,
                Err(poisoned) => {
                    poisoned.into_inner().closing = true;
                    return Err(IssueFailure::RegistryPoisoned { retained: ticket.clone() });
                }
            };
            if !gate.submissions.iter().any(|old| Arc::ptr_eq(old, frame)) {
                return Err(IssueFailure::DifferentOriginal { retained: ticket.clone() });
            }
            if let Some(original) = gate.issues.get(&frame.operation_id()) {
                if !Arc::ptr_eq(original, frame) {
                    return Err(IssueFailure::DifferentOriginal { retained: ticket.clone() });
                }
            } else {
                // Only genuine Account admission can promote a canonical issue.
                // Unauthenticated/failed submissions never claim this UUID.
                gate.issues.insert(frame.operation_id(), frame.clone());
            }
            Ok(())
        }

        fn begin_read(self: &Arc<Self>, input: ReadInput) -> Result<Arc<ReadFrame>, Arc<Rejected>> {
            let (mut gate, poisoned) = match self.admission.lock() {
                Ok(gate) => (gate, false), Err(poisoned) => (poisoned.into_inner(), true),
            };
            let budget = self.storage.config().statement_timeout().min(std::time::Duration::from_secs(60));
            let deadline = tokio::time::Instant::now().checked_add(budget);
            let reason = if poisoned { Some(RejectionReason::Poisoned) }
                else if gate.closing { Some(RejectionReason::Closing) }
                else if deadline.is_none() { Some(RejectionReason::Deadline) } else { None };
            if let Some(reason) = reason {
                gate.closing |= poisoned;
                let rejected = Arc::new(Rejected { _input: RejectedInput::Read(input), _reason: reason });
                gate.rejected.push(rejected.clone()); return Err(rejected);
            }
            let frame = Arc::new(ReadFrame {
                input, deadline: deadline.expect("checked HTTP read deadline"), worker: Worker::unstarted(),
            });
            gate.reads.push(frame.clone());
            frame.worker.start(frame.clone().read(self.clone()));
            Ok(frame)
        }
        pub(super) fn issuer_metadata(self: &Arc<Self>, operation: uuid::Uuid,
            credentials: account::RoleAuthorityAuthInput) -> Result<Arc<ReadFrame>, Arc<Rejected>> {
            self.begin_read(ReadInput::Issuer { operation, credentials })
        }
        pub(super) fn revoke_metadata(self: &Arc<Self>, operation: uuid::Uuid, workspace: String,
            administrator_resource: String, credentials: account::RoleAuthorityAuthInput)
            -> Result<Arc<ReadFrame>, Arc<Rejected>> {
            self.begin_read(ReadInput::RevokeMetadata { operation, workspace, administrator_resource, credentials })
        }
        pub(super) fn revoke_receipt(self: &Arc<Self>, operation: uuid::Uuid, request: uuid::Uuid,
            workspace: String, administrator_resource: String, credentials: account::RoleAuthorityAuthInput)
            -> Result<Arc<ReadFrame>, Arc<Rejected>> {
            self.begin_read(ReadInput::RevokeReceipt { operation, request, workspace, administrator_resource, credentials })
        }
        pub(super) fn delivery(&self, frame: &Arc<IssueFrame>)
            -> Option<Result<Arc<account::MemberInvitationDeliveryFrame>, Arc<invitation::AccountError>>> {
            let mut gate = self.admission.lock().ok()?;
            if gate.closing || !gate.issues.get(&frame.operation_id()).is_some_and(|old| Arc::ptr_eq(old, frame)) {
                return None;
            }
            let original = frame.submission.get()?;
            let delivery = frame.delivery.get_or_init(|| account::MemberInvitationDeliveryFrame::start(
                &self.storage, self.registry.clone(), frame.input.credentials.clone(),
                frame.operation_id(), original.original_deadline,
            ).map_err(Arc::new));
            match delivery {
                Ok(delivery) => {
                    if !gate.deliveries.iter().any(|old| Arc::ptr_eq(old, delivery)) {
                        gate.deliveries.push(delivery.clone());
                    }
                    Some(Ok(delivery.clone()))
                }
                Err(error) => Some(Err(error.clone())),
            }
        }
    }
    pub(crate) struct MemberEnrollmentHttpShutdownReport {
        pub(crate) complete: bool,
        _issues: Vec<Arc<Result<invitation::Ticket, WorkerFailure<IssueFailure>>>>,
        _reads: Vec<Arc<Result<ReadOutput, WorkerFailure<ReadFailure>>>>,
        _deliveries: Vec<Result<(), Arc<tokio::task::JoinError>>>,
    }
    impl MemberEnrollmentHttpShutdownInventory {
        pub(crate) async fn drain(&self) -> Arc<MemberEnrollmentHttpShutdownReport> {
            let mut complete = self.healthy;
            let mut issues = Vec::with_capacity(self.issues.len());
            for issue in &self.issues {
                let outcome = issue.worker.wait().await;
                complete &= worker_settled(&outcome, IssueFailure::settled_for_shutdown);
                issues.push(outcome);
            }
            let mut reads = Vec::with_capacity(self.reads.len());
            for read in &self.reads {
                let outcome = read.worker.wait().await;
                // A read that fails wrote nothing.
                complete &= worker_settled(&outcome, |_| true);
                reads.push(outcome);
            }
            let mut deliveries = Vec::with_capacity(self.deliveries.len());
            for delivery in &self.deliveries {
                // This joins the retained recovery worker; never publish a
                // secret or run fresh delivery authorization during shutdown.
                let outcome = delivery.drain_worker().await.clone();
                complete &= outcome.is_ok();
                deliveries.push(outcome);
            }
            Arc::new(MemberEnrollmentHttpShutdownReport {
                complete, _issues: issues, _reads: reads, _deliveries: deliveries,
            })
        }
    }

}
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
pub(crate) use member_enrollment_http_owner::{
    MemberEnrollmentHttpRuntime, MemberEnrollmentHttpShutdownInventory, MemberEnrollmentHttpShutdownReport,
};


#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
fn member_enrollment_credentials(headers: &axum::http::HeaderMap)
    -> Result<crate::storage::surreal::resource_authority::RoleAuthorityAuthInput,
        (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    let channel = match crate::api::stage::capture_channel_binding(headers) {
        Ok(channel) => channel, Err(_) => return Err(member_enrollment_refused("headers", "no valid channel token")),
    };
    let token = headers.get(HSK_HEADER_SESSION_TOKEN).and_then(|value| value.to_str().ok())
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let Some(token) = token else { return Err(member_enrollment_refused("headers", "no valid session token")); };
    Ok(crate::storage::surreal::resource_authority::RoleAuthorityAuthInput::new(
        token.to_owned(), channel.binding_hash,
    ))
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Serialize)]
struct MemberEnrollmentMetadataResponse {
    operation_id: uuid::Uuid,
    account_id: String,
    principal_id: String,
    access_space_id: String,
    account_name: String,
    status: String,
    vault_state: String,
}
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
impl From<&crate::storage::surreal::resource_authority::MemberInvitationMetadata>
    for MemberEnrollmentMetadataResponse {
    fn from(value: &crate::storage::surreal::resource_authority::MemberInvitationMetadata) -> Self {
        Self { operation_id: value.operation_id, account_id: value.account_id.clone(),
            principal_id: value.principal_id.clone(), access_space_id: value.access_space_id.clone(),
            account_name: value.account_name.clone(), status: value.status.clone(), vault_state: value.vault_state.clone() }
    }
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
async fn observe_member_enrollment(
    owner: Option<axum::Extension<std::sync::Arc<MemberEnrollmentHttpRuntime>>>,
    path: Result<axum::extract::Path<uuid::Uuid>, axum::extract::rejection::PathRejection>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<MemberEnrollmentMetadataResponse>,
    (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    let Some(axum::Extension(owner)) = owner else {
        return Err(member_enrollment_refused("start", "no enrollment service in this backend"));
    };
    let axum::extract::Path(operation) = match path {
        Ok(path) => path, Err(_) => return Err(member_enrollment_refused("input", "the path is not a valid id")),
    };
    let credentials = match member_enrollment_credentials(&headers) {
        Ok(credentials) => credentials, Err(denial) => return Err(denial),
    };
    let frame = match owner.issuer_metadata(operation, credentials) {
        Ok(frame) => frame,
        Err(rejected) => return Err(member_enrollment_refused("start", &rejected.reason())),
    };
    let result = frame.worker.wait().await;
    match result.as_ref() {
        Ok(member_enrollment_http_owner::ReadOutput::Issuer(metadata)) => Ok(axum::Json(metadata.into())),
        Ok(_) => Err(member_enrollment_refused("read", "another kind of answer")),
        Err(failure) => {
            let (step, reason) = failure.reason(member_enrollment_http_owner::ReadFailure::reason);
            Err(member_enrollment_refused(step, &reason))
        }
    }
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
struct MemberEnrollmentIssuedResponse {
    operation_id: uuid::Uuid,
    delivery: crate::storage::surreal::resource_authority::MemberInvitationDelivery,
}
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
impl serde::Serialize for MemberEnrollmentIssuedResponse {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where S: serde::Serializer {
        use serde::ser::SerializeStruct;
        let expiry = self.delivery.descriptor().expires_at();
        let mut value = serializer.serialize_struct("MemberEnrollmentIssuedResponse", 4)?;
        value.serialize_field("operation_id", &self.operation_id)?;
        value.serialize_field("invitation_secret", self.delivery.recipient_token())?;
        value.serialize_field("expires_at_unix_seconds", &expiry.unix_seconds())?;
        value.serialize_field("expires_at_nanoseconds", &expiry.nanoseconds())?;
        value.end()
    }
}
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Serialize)]
#[serde(untagged)]
enum MemberEnrollmentIssueResponse {
    Metadata(MemberEnrollmentMetadataResponse),
    Issued(MemberEnrollmentIssuedResponse),
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
async fn issue_member_enrollment(
    owner: Option<axum::Extension<std::sync::Arc<MemberEnrollmentHttpRuntime>>>,
    headers: axum::http::HeaderMap,
    request: Result<axum::Json<MemberEnrollmentIssueRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<(axum::http::StatusCode, axum::Json<MemberEnrollmentIssueResponse>),
    (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    use crate::model_runtime::cloud::member_enrollment::CustodyObservation;
    let Some(axum::Extension(owner)) = owner else {
        return Err(member_enrollment_refused("start", "no enrollment service in this backend"));
    };
    let request = match member_enrollment_request(request) {
        Ok(request) => request, Err(denial) => return Err(denial),
    };
    let credentials = match member_enrollment_credentials(&headers) {
        Ok(credentials) => credentials, Err(denial) => return Err(denial),
    };
    let frame = match owner.begin_issue(request, credentials.clone()) {
        Ok(frame) => frame,
        Err(rejected) => return Err(member_enrollment_refused("start", &rejected.reason())),
    };
    let admitted = frame.worker.wait().await;
    let ticket = match admitted.as_ref() {
        Ok(ticket) => ticket,
        Err(failure) => {
            let (step, reason) = failure.reason(member_enrollment_http_owner::IssueFailure::reason);
            return Err(member_enrollment_refused(step, &reason));
        }
    };
    let custody = ticket.drain().await;
    let metadata_frame = match owner.issuer_metadata(frame.operation_id(), credentials) {
        Ok(frame) => frame,
        Err(rejected) => return Err(member_enrollment_refused("start", &rejected.reason())),
    };
    let metadata_result = metadata_frame.worker.wait().await;
    let metadata = match metadata_result.as_ref() {
        Ok(member_enrollment_http_owner::ReadOutput::Issuer(metadata)) => metadata,
        Ok(_) => return Err(member_enrollment_refused("read", "another kind of answer")),
        Err(failure) => {
            let (step, reason) = failure.reason(member_enrollment_http_owner::ReadFailure::reason);
            return Err(member_enrollment_refused(step, &reason));
        }
    };
    match custody.observation {
        CustodyObservation::Unknown { .. } => Ok((axum::http::StatusCode::ACCEPTED,
            axum::Json(MemberEnrollmentIssueResponse::Metadata(metadata.into())))),
        CustodyObservation::Completed(_) => {
            let delivery_frame = match owner.delivery(&frame) {
                Some(Ok(frame)) => frame,
                Some(Err(error)) => return Err(member_enrollment_refused("delivery", &error.to_string())),
                None => return Err(member_enrollment_refused("delivery", "the request is not registered")),
            };
            let delivery = match delivery_frame.deliver().await {
                Ok(delivery) => delivery,
                Err(denied) => return Err(member_enrollment_refused("delivery", &denied.error().to_string())),
            };
            Ok((axum::http::StatusCode::OK, axum::Json(MemberEnrollmentIssueResponse::Issued(
                MemberEnrollmentIssuedResponse { operation_id: frame.operation_id(), delivery },
            ))))
        }
    }
}


#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum MemberEnrollmentRedemptionObservation {
    ConsumedNow,
    SameAttemptAlreadyConsumed,
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Serialize)]
struct MemberEnrollmentRedemptionResponse {
    operation_id: uuid::Uuid,
    outcome: MemberEnrollmentRedemptionObservation,
}

// Handler candidate only. Coherent four-route registration is separate.
// Actual runtime Extension is mandatory; never create/reload a per-request owner.
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
async fn redeem_member_enrollment(
    runtime: Option<axum::Extension<std::sync::Arc<
        crate::storage::surreal::resource_authority::MemberRecipientRedemptionRuntime,
    >>>,
    path: Result<axum::extract::Path<uuid::Uuid>, axum::extract::rejection::PathRejection>,
    request: Result<axum::Json<MemberEnrollmentRedeemRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<
    (axum::http::StatusCode, axum::Json<MemberEnrollmentRedemptionResponse>),
    (axum::http::StatusCode, axum::Json<serde_json::Value>),
> {
    use crate::storage::surreal::resource_authority::{MemberRecipientFailure, MemberRecipientOutcome};
    let Some(axum::Extension(runtime)) = runtime else {
        return Err(member_enrollment_refused("start", "no redemption service in this backend"));
    };
    let axum::extract::Path(operation_id) = match path {
        Ok(path) => path,
        Err(_) => return Err(member_enrollment_refused("input", "the path is not a valid id")),
    };
    let request = match member_enrollment_request(request) {
        Ok(request) => request,
        Err(denial) => return Err(denial),
    };
    let retained = match runtime.begin_operation(
        operation_id, request.invitation_secret.into_zeroizing(), request.password.into_owned(),
    ) {
        Ok(retained) => retained,
        // This is a borrowed projection of an Arc also retained by the runtime.
        // The complete rejected input/error remains in the same runtime owner.
        Err(_retained_rejection) => return Err(member_enrollment_refused("start", "the redemption was not accepted")),
    };
    let admitted = retained.wait().await;
    let controller = match admitted.as_ref() {
        Ok(controller) => controller,
        // The original request still owns the actual preparation/admission/join
        // outcome, and it is private: the log names the step only.
        Err(_retained_failure) => return Err(member_enrollment_refused("redemption", "the preparation failed")),
    };
    let completed = controller.wait().await;
    let outcome = match completed.as_ref() {
        Ok(MemberRecipientOutcome::ConsumedNow) =>
            MemberEnrollmentRedemptionObservation::ConsumedNow,
        Ok(MemberRecipientOutcome::SameAttemptAlreadyConsumed) =>
            MemberEnrollmentRedemptionObservation::SameAttemptAlreadyConsumed,
        // Includes genuine unknown settlement. Denial asserts neither rollback
        // nor retry permission; the same controller retains the whole outcome.
        Err(failure) => return Err(member_enrollment_refused("redemption", &match failure {
            MemberRecipientFailure::Authority(error) => error.to_string(),
            MemberRecipientFailure::Storage(error) => error.to_string(),
            MemberRecipientFailure::Rollback { original, .. } => original.to_string(),
            MemberRecipientFailure::RetainedTransaction(_) => "the end of the transaction is not known".into(),
            MemberRecipientFailure::Join(_) => "the worker did not finish".into(),
        })),
    };
    Ok((axum::http::StatusCode::OK, axum::Json(MemberEnrollmentRedemptionResponse {
        operation_id, outcome,
    })))
}


#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Serialize)]
struct MemberEnrollmentRevocationResponse {
    operation_id: uuid::Uuid,
    request_id: uuid::Uuid,
    event_id: String,
    event_sequence: i64,
}
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
async fn revoke_member_enrollment(
    owner: Option<axum::Extension<std::sync::Arc<MemberEnrollmentHttpRuntime>>>,
    revocations: Option<axum::Extension<std::sync::Arc<
        crate::storage::surreal::resource_authority::MemberRevocationRuntime,
    >>>,
    headers: axum::http::HeaderMap,
    path: Result<axum::extract::Path<uuid::Uuid>, axum::extract::rejection::PathRejection>,
    request: Result<axum::Json<MemberEnrollmentRevokeRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::Json<MemberEnrollmentRevocationResponse>,
    (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    use crate::storage::surreal::resource_authority::{MemberRevocationFailure, MemberRevocationSeedFailure, MemberRevocationServerInput};
    let Some(axum::Extension(owner)) = owner else {
        return Err(member_enrollment_refused("start", "no enrollment service in this backend"));
    };
    let Some(axum::Extension(revocations)) = revocations else {
        return Err(member_enrollment_refused("start", "no revocation service in this backend"));
    };
    let axum::extract::Path(operation) = match path {
        Ok(path) => path, Err(_) => return Err(member_enrollment_refused("input", "the path is not a valid id")),
    };
    let request = match member_enrollment_request(request) {
        Ok(request) => request, Err(denial) => return Err(denial),
    };
    let credentials = match member_enrollment_credentials(&headers) {
        Ok(credentials) => credentials, Err(denial) => return Err(denial),
    };
    let metadata = match owner.revoke_metadata(operation, request.workspace_id.clone(),
        request.administrator_resource.clone(), credentials.clone()) {
        Ok(frame) => frame,
        Err(rejected) => return Err(member_enrollment_refused("start", &rejected.reason())),
    };
    let current = metadata.worker.wait().await;
    let status = match current.as_ref() {
        Ok(member_enrollment_http_owner::ReadOutput::RevokeMetadata(value)) => value.status(),
        Ok(_) => return Err(member_enrollment_refused("read", "another kind of answer")),
        Err(failure) => {
            let (step, reason) = failure.reason(member_enrollment_http_owner::ReadFailure::reason);
            return Err(member_enrollment_refused(step, &reason));
        }
    };
    if status == "active" {
        let seed = match revocations.begin(owner.registry(), MemberRevocationServerInput {
            request_selector: request.request_id, enrollment_operation_id: operation,
            workspace: request.workspace_id.clone(), administrator_resource: request.administrator_resource.clone(),
            credentials: credentials.clone(), password: request.current_password.into_zeroizing(),
        }) {
            Ok(seed) => seed,
            Err(_retained) => return Err(member_enrollment_refused("start", "the revocation was not accepted")),
        };
        let prepared = seed.wait().await;
        let controller = match prepared.as_ref() {
            Ok(controller) => controller,
            Err(failure) => return Err(member_enrollment_refused("revocation", &match failure {
                MemberRevocationSeedFailure::Preparation(error) => error.to_string(),
                MemberRevocationSeedFailure::Admission(_) => "the revocation was not admitted".into(),
                MemberRevocationSeedFailure::Join(_) => "the worker did not finish".into(),
            })),
        };
        let result = controller.wait().await;
        if let Err(failure) = result.as_ref() {
            return Err(member_enrollment_refused("revocation", &match failure {
                MemberRevocationFailure::Authority(error) | MemberRevocationFailure::ReadbackMismatch(error) => error.to_string(),
                MemberRevocationFailure::Storage(error) | MemberRevocationFailure::Readback(error) => error.to_string(),
                MemberRevocationFailure::Join(_) => "the worker did not finish".into(),
            }));
        }
    } else if status != "revoked" {
        return Err(member_enrollment_refused("revocation", "the enrollment is not active"));
    }
    // Every outward observation uses current Update authorization. The
    // canonical receipt read also handles an already-revoked original on restart.
    let frame = match owner.revoke_receipt(operation, request.request_id, request.workspace_id,
        request.administrator_resource, credentials) {
        Ok(frame) => frame,
        Err(rejected) => return Err(member_enrollment_refused("start", &rejected.reason())),
    };
    let result = frame.worker.wait().await;
    match result.as_ref() {
        Ok(member_enrollment_http_owner::ReadOutput::RevokeReceipt(value)) => Ok(axum::Json(
            MemberEnrollmentRevocationResponse {
                operation_id: value.enrollment_operation_id(), request_id: value.request_id(),
                event_id: value.event_id().to_owned(), event_sequence: value.event_sequence(),
            },
        )),
        Ok(_) => Err(member_enrollment_refused("read", "another kind of answer")),
        Err(failure) => {
            let (step, reason) = failure.reason(member_enrollment_http_owner::ReadFailure::reason);
            Err(member_enrollment_refused(step, &reason))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FirstOwnerSetupInput {
    account_name: String,
    password: String,
    #[serde(default, deserialize_with = "diagnostics_read_intent")]
    diagnostics_read: Option<uuid::Uuid>,
}

// Derived struct deserialization also accepts positional arrays. Require named fields
// at both boundaries without losing duplicate keys through an intermediate JSON value.
pub(super) struct CreationObject<T>(pub(super) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for CreationObject<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = CreationObject<T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(CreationObject)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

pub(super) fn diagnostics_read_intent<'de, D>(
    deserializer: D,
) -> Result<Option<uuid::Uuid>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Intent {
        enabled: bool,
        request_id: String,
    }

    let CreationObject(intent) = CreationObject::<Intent>::deserialize(deserializer)?;
    uuid::Uuid::parse_str(&intent.request_id)
        .ok()
        .filter(|id| {
            intent.enabled
                && !id.is_nil()
                && id.to_string().eq_ignore_ascii_case(&intent.request_id)
        })
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("invalid diagnostics_read"))
}

// Account-selected fixed confirmation caller; real controller implementation
// and atomic bootstrap/registration proof remain required before adoption.
#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum FirstOwnerAdministrationLifetimeSelection {
    // An empty struct variant enforces unknown-field rejection in Serde 1.0.228.
    NoExpiry {},
    ExpiresAt { expires_at: chrono::DateTime<chrono::Utc> },
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FirstOwnerAdministrationConfirmationBody {
    operation_id: uuid::Uuid,
    first_workspace_operation_id: uuid::Uuid,
    parent_workspace_external_id: String,
    lifetime: FirstOwnerAdministrationLifetimeSelection,
    password: MemberEnrollmentSecret,
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
struct FirstOwnerAdministrationConfirmationResponse {
    outcome: std::sync::Arc<Result<
        crate::storage::surreal::resource_authority::IssuedSessionCredential,
        crate::storage::surreal::local_accounts::FirstOwnerAdministrationConfirmationFailure,
    >>,
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
impl serde::Serialize for FirstOwnerAdministrationConfirmationResponse {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where S: serde::Serializer {
        match self.outcome.as_ref() {
            // Serialize the actual immutable canonical credential by borrow.
            // No caller-provided IDs, profile, grants or nonce are constructed.
            Ok(credential) => serde::Serialize::serialize(credential, serializer),
            Err(_) => Err(<S::Error as serde::ser::Error>::custom("confirmation denied")),
        }
    }
}

#[cfg(all(feature = "runtime-full", feature = "os-keychain"))]
async fn confirm_first_owner_administration(
    State(state): State<AccountBootstrapState>,
    headers: HeaderMap,
    request: Result<Json<FirstOwnerAdministrationConfirmationBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<FirstOwnerAdministrationConfirmationResponse>, (StatusCode, Json<Value>)> {
    use crate::storage::surreal::local_accounts::{
        FirstOwnerAdministrationConfirmationLifetime as Lifetime,
        FirstOwnerAdministrationConfirmationObservation as Observation,
        FirstOwnerAdministrationConfirmationRequest,
    };
    let request = match member_enrollment_request(request) {
        Ok(request) => request,
        Err(denial) => return Err(denial),
    };
    let authenticated = match authenticated_session_credentials_bootstrap(&state, &headers).await {
        Ok(authenticated) => authenticated,
        Err(denial) => return Err(denial),
    };
    let lifetime = match request.lifetime {
        FirstOwnerAdministrationLifetimeSelection::NoExpiry {} => Lifetime::NoExpiry,
        FirstOwnerAdministrationLifetimeSelection::ExpiresAt { expires_at } =>
            Lifetime::ExpiresAt { expires_at },
    };
    let operation = state.surreal.begin_first_owner_administration_confirmation(
        FirstOwnerAdministrationConfirmationRequest {
            operation_id: request.operation_id,
            first_workspace_operation_id: request.first_workspace_operation_id,
            parent_workspace_external_id: request.parent_workspace_external_id,
            lifetime,
            // This genuine session read is still data. Account freshly
            // reauthenticates and compares the prospective origin in its frame.
            actor: authenticated.context,
            session_token: zeroize::Zeroizing::new(authenticated.session_token),
            channel_hash: authenticated.channel_binding_hash,
            password: request.password.into_zeroizing(),
        },
    );
    match operation.wait().await {
        Observation::Complete(outcome) => {
            if outcome.as_ref().is_err() { return Err(constant_denial()); }
            Ok(Json(FirstOwnerAdministrationConfirmationResponse { outcome }))
        }
        // The original controller retains the whole join failure and every
        // uncertain engine result. This response grants no retry authority.
        Observation::Join(_retained_join) => Err(constant_denial()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetedPasswordLogin {
    account_name: String,
    password: String,
    target: Option<crate::storage::surreal::local_accounts::LocalAccountLoginTarget>,
}

async fn setup_status(
    State(state): State<AccountBootstrapState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    crate::api::stage::capture_channel_binding(&headers).map_err(|_| constant_denial())?;
    let required = state
        .surreal
        .local_owner_setup_required()
        .await
        .map_err(|_| constant_denial())?;
    Ok(Json(
        json!({"schema_version": "hsk.local_account_setup@1", "setup_required": required}),
    ))
}

async fn setup_owner(
    State(state): State<AccountBootstrapState>,
    headers: HeaderMap,
    request: Result<
        Json<CreationObject<FirstOwnerSetupInput>>,
        axum::extract::rejection::JsonRejection,
    >,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Json(CreationObject(input)) = request.map_err(|_| constant_denial())?;
    let channel =
        crate::api::stage::capture_channel_binding(&headers).map_err(|_| constant_denial())?;
    if let Some(request_id) = input.diagnostics_read {
        state
            .surreal
            .setup_diagnostics_owner(
                &input.account_name,
                input.password,
                &state.capability_registry,
                request_id,
                channel.binding_hash,
            )
            .await
            .map_err(|_| constant_denial())?;
        if !state
            .surreal
            .reconciliation_principal_is_provisioned()
            .await
            .map_err(|_| constant_denial())?
        {
            state
                .surreal
                .provision_reconciliation_principal(&[], None)
                .await
                .map_err(|_| constant_denial())?;
        }
    } else if state
        .surreal
        .local_owner_setup_required()
        .await
        .map_err(|_| constant_denial())?
    {
        let capabilities = state
            .capability_registry
            .profile_by_id("Operator")
            .map_err(|_| constant_denial())?
            .allowed
            .clone();
        let verifier =
            crate::storage::surreal::local_accounts::new_password_verifier(input.password.clone())
                .await
                .map_err(|_| constant_denial())?;
        state
            .surreal
            .setup_local_owner(&input.account_name, verifier, capabilities)
            .await
            .map_err(|_| constant_denial())?;
        state
            .surreal
            .provision_reconciliation_principal(&[], None)
            .await
            .map_err(|_| constant_denial())?;
    } else if !state
        .surreal
        .reconciliation_principal_is_provisioned()
        .await
        .map_err(|_| constant_denial())?
    {
        // Only an interrupted setup can be recovered. A completed setup stays
        // one-time and never mints a session credential on a repeat request.
        state
            .surreal
            .verify_local_owner_password(&input.account_name, input.password)
            .await
            .map_err(|_| constant_denial())?;
        state
            .surreal
            .provision_reconciliation_principal(&[], None)
            .await
            .map_err(|_| constant_denial())?;
    } else {
        return Err(constant_denial());
    }
    Ok(Json(
        json!({"schema_version": "hsk.local_account_setup@1", "setup_required": false}),
    ))
}

async fn login_owner(
    State(state): State<AccountBootstrapState>,
    headers: HeaderMap,
    request: Result<Json<TargetedPasswordLogin>, axum::extract::rejection::JsonRejection>,
) -> Result<
    Json<crate::storage::surreal::resource_authority::IssuedSessionCredential>,
    (StatusCode, Json<Value>),
> {
    crate::api::stage::capture_channel_binding(&headers).map_err(|_| constant_denial())?;
    let input = match request {
        Ok(Json(input)) => input,
        Err(_) => return Err(constant_denial()),
    };
    let target = input.target.unwrap_or(
        crate::storage::surreal::local_accounts::LocalAccountLoginTarget::Default,
    );
    match state
        .surreal
        .login_local_account_target(&input.account_name, input.password, target)
        .await
    {
        Ok(credential) => Ok(Json(credential)),
        Err(_) => {
            let attempt = uuid::Uuid::now_v7().to_string();
            let event = crate::kernel::NewKernelEvent::builder(format!("local-account:{attempt}"), attempt,
                crate::kernel::KernelEventType::LocalAccountLoginDenied,
                KernelActor::System("local_account_authority".into()))
                .aggregate("local_account", "unresolved").source_component("local_account_authority")
                .payload(json!({"schema_version":"hsk.local_account_event@1", "account_id":null,
                    "principal_id":null,"session_id":null,"access_space_id":null,"delegation_chain":[],
                    "resource_refs":[],"action":"LOCAL_ACCOUNT_LOGIN","result":"deny","policy_version":null}))
                .build().map_err(|_| constant_denial())?;
            state
                .storage
                .append_kernel_event(event)
                .await
                .map_err(|_| constant_denial())?;
            Err(constant_denial())
        }
    }
}

pub(crate) async fn authenticated_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<crate::storage::surreal::local_accounts::LocalSessionContext, (StatusCode, Json<Value>)>
{
    authenticated_session_credentials(state, headers)
        .await
        .map(|session| session.context)
}

/// MT-109 C2 (Master Spec 02-system-architecture:2758 deny by default): gate for routes that start
/// processes or touch repository state and have no protected-resource row. Only a persisted account
/// session bound to the live native channel passes; everything else gets the constant denial.
pub(crate) async fn require_authenticated_session(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    match authenticated_session(&state, request.headers()).await {
        Ok(_) => next.run(request).await,
        Err(denial) => denial.into_response(),
    }
}

/// MT-155 (Master Spec 02-system-architecture:2758 deny by default, :2776 capability checks): true
/// only when the authenticated session's delegated capabilities contain exactly `capability_id`.
/// An empty list, an empty id and the `*` wildcard never pass.
pub(crate) fn session_holds_capability(
    context: &crate::storage::surreal::local_accounts::LocalSessionContext,
    capability_id: &str,
) -> bool {
    !capability_id.is_empty()
        && capability_id != "*"
        && context
            .delegated_capabilities
            .iter()
            .any(|held| held == capability_id)
}

pub(crate) struct AuthenticatedLocalSession {
    pub context: crate::storage::surreal::local_accounts::LocalSessionContext,
    pub session_token: String,
    pub channel_binding_hash: String,
}

pub(crate) async fn authenticated_session_credentials(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<AuthenticatedLocalSession, (StatusCode, Json<Value>)> {
    authenticated_session_credentials_bootstrap(&AccountBootstrapState::from(state), headers).await
}

/// The login itself was refused. Every other refusal of the store's sign-in is a fault: a
/// retryable error of the engine arrives there as "not allowed" too.
pub(crate) fn is_login_refusal(error: &surrealdb::Error) -> bool {
    use surrealdb::types::{AuthError, NotAllowedError};
    matches!(
        error.not_allowed_details(),
        Some(NotAllowedError::Auth(
            AuthError::TokenExpired
                | AuthError::SessionExpired
                | AuthError::InvalidAuth
                | AuthError::MissingUserOrPass
                | AuthError::InvalidPass
                | AuthError::NotAllowed { .. }
        ))
    )
}

pub(crate) async fn authenticated_session_bootstrap(
    state: &AccountBootstrapState,
    headers: &HeaderMap,
) -> Result<crate::storage::surreal::local_accounts::LocalSessionContext, (StatusCode, Json<Value>)> {
    authenticated_session_credentials_bootstrap(state, headers).await.map(|session| session.context)
}

pub(crate) async fn authenticated_session_credentials_bootstrap(
    state: &AccountBootstrapState,
    headers: &HeaderMap,
) -> Result<AuthenticatedLocalSession, (StatusCode, Json<Value>)> {
    check_local_session(state, headers).await.map_err(|error| match error {
        Some(error) if !login_refused(&error) => store_unavailable(
            "login",
            super::workspaces::workspace_store_cause(&error).1,
        ),
        _ => constant_denial(),
    })
}

/// Checks the login of a request. `None` is a refusal before the store was asked; [`login_refused`]
/// tells whether an error of the store is a refusal.
pub(crate) async fn check_local_session(
    state: &AccountBootstrapState,
    headers: &HeaderMap,
) -> Result<AuthenticatedLocalSession, Option<ResourceAuthorityError>> {
    let channel = crate::api::stage::capture_channel_binding(headers)
        .map_err(|_| None::<ResourceAuthorityError>)?;
    let token = headers
        .get(HSK_HEADER_SESSION_TOKEN)
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or(None::<ResourceAuthorityError>)?;
    let context = state
        .surreal
        .authenticate_local_session(token, &channel.binding_hash)
        .await
        .map_err(Some)?;
    Ok(AuthenticatedLocalSession {
        context,
        session_token: token.to_owned(),
        channel_binding_hash: channel.binding_hash,
    })
}

/// MT-154 (D-154-3; Master Spec 02-system-architecture.md:2740/:2751/:2758/:2773/:2776): authority
/// for account-owned surfaces that have no workspace and no protected-resource row (Atelier,
/// account-global/surface preferences). The live account session is authenticated through the
/// record access method, the capability is rechecked against the session's delegated capabilities,
/// and the request then runs as the account's record user, so the per-row
/// `owner_account_id = $auth.account_id` table permissions are the data boundary. The scope has no
/// workspace: receipts written inside it carry `wsids = []` and are accepted only by
/// `fn::mt154_account_receipt`.
#[derive(Clone, Debug)]
pub(crate) struct AccountSessionAuthority {
    pub(crate) actor_id: String,
    pub(crate) record_user_scope: RecordUserScope,
}

impl AccountSessionAuthority {
    /// The session principal every receipt written by this request carries.
    pub(crate) fn session_actor(&self) -> KernelActor {
        KernelActor::Operator(self.actor_id.clone())
    }

    /// Runs `operation` as the account's record user (table permissions apply).
    pub(crate) async fn run<T>(
        &self,
        state: &AppState,
        operation: impl std::future::Future<Output = T>,
    ) -> T {
        state
            .surreal
            .with_record_user_scope(self.record_user_scope.clone(), operation)
            .await
    }
}

/// MT-154: authenticates the account session and rechecks `capability_id` for an account-owned
/// surface. Every refusal is the constant denial and happens before any product table is touched; a
/// store that fails at the login is [`store_unavailable`].
pub(crate) async fn authorize_account_session(
    state: &AppState,
    headers: &HeaderMap,
    capability_id: &'static str,
    action: ResourceAction,
) -> Result<AccountSessionAuthority, (StatusCode, Json<Value>)> {
    let session = authenticated_session_credentials(state, headers).await?;
    if !session_holds_capability(&session.context, capability_id) {
        return Err(constant_denial());
    }
    let record_user_scope = RecordUserScope {
        grant_id: None,
        workspace_id: None,
        // No protected-resource row exists for an account-owned surface; the receipt authority
        // anchor is the owning account (checked by `fn::mt154_account_receipt`).
        resource_id: session.context.identity.account_id.clone(),
        session_id: session.context.session_id.clone(),
        session_token: session.session_token,
        channel_binding_hash: Some(session.channel_binding_hash),
        capability_id: capability_id.to_owned(),
        action,
    };
    Ok(AccountSessionAuthority {
        actor_id: session.context.actor_id,
        record_user_scope,
    })
}

fn invalid_session_lifetime() -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_session_lifetime"})))
}

async fn set_session_lifetime(
    State(state): State<AccountBootstrapState>,
    headers: HeaderMap,
    request: Result<Json<AccountSessionDuration>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<SessionMetadata>, (StatusCode, Json<Value>)> {
    let session = authenticated_session_credentials_bootstrap(&state, &headers).await?;
    let Json(lifetime) = request.map_err(|_| invalid_session_lifetime())?;
    // A shorter limit can end this login. Own the write and cleanup even if the caller disconnects.
    tokio::spawn(async move {
        let timing = state.surreal.apply_local_session_lifetime(
            &session.session_token, &session.channel_binding_hash, Some(lifetime),
        ).await.map_err(|error| match error {
            ResourceAuthorityError::InvalidInput("invalid session lifetime") => invalid_session_lifetime(),
            error if login_refused(&error) => constant_denial(),
            error => store_unavailable("session_lifetime", super::workspaces::workspace_store_cause(&error).1),
        })?;
        let context = session.context;
        if timing.ended {
            delete_session_secret_with_retry(&state, &context.session_id).await?;
        }
        Ok(Json(SessionMetadata {
            schema_version: "hsk.session_lifetime@1",
            account_id: context.identity.account_id,
            principal_id: context.identity.principal_id,
            session_id: context.session_id,
            access_space_id: context.identity.access_space_id,
            timing,
        }))
    })
    .await
    .map_err(|_| constant_denial())?
}

async fn logout(
    State(state): State<AccountBootstrapState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Own completion before revocation so cancellation cannot drop vault cleanup.
    tokio::spawn(async move {
        let context = match authenticated_session_bootstrap(&state, &headers).await {
            Ok(context) => context,
            Err(denial) => {
                let channel = crate::api::stage::capture_channel_binding(&headers)
                    .map_err(|_| constant_denial())?;
                let token = headers
                    .get(HSK_HEADER_SESSION_TOKEN)
                    .and_then(|value| value.to_str().ok())
                    .filter(|value| {
                        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                    .ok_or_else(constant_denial)?;
                if let Some(id) = state
                    .surreal
                    .retired_session_cleanup_id(token, &channel.binding_hash)
                    .await
                    .map_err(|_| denial.clone())?
                {
                    delete_session_secret_with_retry(&state, &id).await?;
                }
                // This authority deletes one retired secret; it never authenticates content.
                return Err(denial);
            }
        };
        state
            .surreal
            .logout_local_account(&context)
            .await
            .map_err(|_| constant_denial())?;
        delete_session_secret_with_retry(&state, &context.session_id).await?;
        Ok(Json(
            json!({"schema_version": "hsk.local_logout@1", "logged_out": true}),
        ))
    })
    .await
    .map_err(|_| constant_denial())?
}

async fn current_session(
    State(state): State<AccountBootstrapState>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let session = authenticated_session_credentials_bootstrap(&state, &headers).await?;
    let context = &session.context;
    let mut current = json!({"schema_version": "hsk.current_account@1",
        "account_id": context.identity.account_id, "principal_id": context.identity.principal_id,
        "access_space_id": context.identity.access_space_id, "session_id": context.session_id});
    // An invitation names the administration resource, so its administrator learns the id here, as
    // often as needed. The answer of every other login stays without the field.
    if session_holds_capability(context, "account.identity.enroll") {
        let resource = state
            .surreal
            .own_enrollment_administration_resource(
                &session.session_token,
                &session.channel_binding_hash,
            )
            .await
            .map_err(|error| {
                if login_refused(&error) {
                    constant_denial()
                } else {
                    store_unavailable(
                        "current_session",
                        super::workspaces::workspace_store_cause(&error).1,
                    )
                }
            })?;
        if let Some(resource) = resource {
            current["administration_resource_id"] = json!(resource);
        }
    }
    Ok(Json(current))
}

async fn record_login_event(
    state: &AccountBootstrapState,
    session: &IssuedSession,
    channel_hash: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    let context = state
        .surreal
        .authenticate_local_session(&session.token, channel_hash)
        .await
        .map_err(|error| {
            tracing::error!(target: "handshake_core::resource_authority",
                phase = "login_event_identity", cause = session_authority_error_kind(&error),
                "local_authority_session_bootstrap_failed");
            constant_denial()
        })?;
    let event = crate::storage::surreal::local_accounts::account_event(
        crate::kernel::KernelEventType::LocalAccountLogin,
        &context.identity,
        Some(&context.session_id),
        context.policy_version,
        context.delegation_chain,
    )
    .map_err(|error| {
        tracing::error!(target: "handshake_core::resource_authority",
            phase = "login_event_build", cause = session_authority_error_kind(&error),
            "local_authority_session_bootstrap_failed");
        constant_denial()
    })?;
    state
        .storage
        .append_kernel_event(event)
        .await
        .map_err(|error| {
            tracing::error!(target: "handshake_core::resource_authority",
                phase = "login_event_append", cause_type = std::any::type_name_of_val(&error),
                cause = ?std::mem::discriminant(&error),
                "local_authority_session_bootstrap_failed");
            constant_denial()
        })?;
    Ok(())
}

// Revocation stays immediate; transient vault errors do not require a discarded UI context.
// Permanent failure remains an error and the exact retired-session cleanup route remains retryable.
async fn delete_session_secret_with_retry(
    state: &AccountBootstrapState,
    session_id: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    for attempt in 0..3 {
        match delete_session_secret(state, session_id).await {
            Ok(()) => return Ok(()),
            Err(error) if attempt == 2 => return Err(error),
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    }
    Err(constant_denial())
}
/// A login stores its bearer nowhere: the database holds the hash and the caller keeps the token. Builds
/// before this one kept it in the OS vault, and a logout still removes that entry.
async fn delete_session_secret(
    state: &AccountBootstrapState,
    session_id: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    #[cfg(feature = "os-keychain")]
    {
        use crate::model_runtime::cloud::secrets_vault::{OsKeychainSecretsVault, SecretsVault};
        use sha2::{Digest, Sha256};
        // Namespace includes this installation's storage root; independent installations and
        // proof databases cannot delete each other's OS credentials.
        let config = state.surreal.config();
        let identity = serde_json::to_vec(&(
            config.path().to_string_lossy(),
            config.namespace(),
            config.database(),
        ))
        .map_err(|_| {
            tracing::error!(target: "handshake_core::resource_authority",
                phase = "vault_namespace", cause = "serialization",
                "local_authority_session_cleanup_failed");
            constant_denial()
        })?;
        let installation = hex::encode(Sha256::digest(identity));
        let namespace = format!("handshake-local-accounts-{installation}");
        let key = session_id.to_owned();
        run_session_vault_operation(move || OsKeychainSecretsVault::new(namespace).delete(&key))
            .await?
            .map_err(|error| {
                let _ = error;
                constant_denial()
            })
    }
    #[cfg(not(feature = "os-keychain"))]
    {
        // Without the feature no build ever kept a bearer.
        let _ = (state, session_id);
        Ok(())
    }
}

pub(crate) fn constant_denial() -> (StatusCode, Json<Value>) {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": "HSK-403-PROTECTED-RESOURCE"})),
    )
}

/// The answer when the store failed at the login or at the rights, so that nobody was refused. The
/// native app ends its login on a 403 of `/authority/session`, and a fault must not do that. The text
/// is fixed, and `operation` and `cause` in the log are fixed words.
fn store_unavailable(operation: &'static str, cause: &'static str) -> (StatusCode, Json<Value>) {
    tracing::error!(target: "handshake_core::resource_authority", operation, cause,
        "protected_resource_store_failed");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "store_unavailable"})),
    )
}

pub(crate) async fn authorize_request(
    state: &AppState,
    headers: &HeaderMap,
    capability_id: &'static str,
    resource_kind: ResourceKind,
    external_resource_id: &str,
    action: ResourceAction,
) -> Result<AuthorizedResourceContext, (StatusCode, Json<Value>)> {
    authorize_resource_request(&state.surreal, &state.capability_registry, headers,
        capability_id, resource_kind, external_resource_id, action).await
}

/// [`authorize_request`] for a route that tells a refusal from a fault of the store: the refusal
/// stays the [`constant_denial`], the fault is a 500. A caller whose login is known to be over gets the
/// refusal. If the store cannot answer that question either, a caller with a false token gets the 500
/// too: it depends on no id and shows only that the store fails.
pub(crate) async fn authorize_request_or_fault(
    operation: &'static str,
    state: &AppState,
    headers: &HeaderMap,
    capability_id: &'static str,
    resource_kind: ResourceKind,
    external_resource_id: &str,
    action: ResourceAction,
) -> Result<AuthorizedResourceContext, (StatusCode, Json<Value>)> {
    let error = match decide_resource_request(&state.surreal, &state.capability_registry, headers,
        capability_id, resource_kind, external_resource_id, action).await {
        Ok(authority) => return Ok(authority),
        Err(Some(error)) => error,
        Err(None) => return Err(constant_denial()),
    };
    let answer = store_refusal_or_fault(operation, &error);
    let token = headers.get(HSK_HEADER_SESSION_TOKEN).and_then(|value| value.to_str().ok());
    let channel = crate::api::stage::capture_channel_binding(headers);
    if let (true, Some(token), Ok(channel)) = (answer.0.is_server_error(), token, channel) {
        if login_is_over(&state.surreal, token.trim(), &channel.binding_hash).await {
            return Err(constant_denial());
        }
    }
    Err(answer)
}

/// Whether the store refused the login itself. At its sign-in an ended login is "not found" too.
pub(crate) fn login_refused(error: &ResourceAuthorityError) -> bool {
    super::workspaces::is_not_found(error) || super::workspaces::workspace_store_cause(error).0
}

/// A second look at a login that was proven before, for an error that does not tell whether the
/// login ended in between. A fault of this look is not an ended login.
pub(crate) async fn login_is_over(
    surreal: &crate::storage::surreal::SurrealStorage,
    token: &str,
    channel_binding_hash: &str,
) -> bool {
    surreal
        .authenticate_local_session(token, channel_binding_hash)
        .await
        .is_err_and(|error| login_refused(&error))
}

/// The answer for a fault of the store.
pub(crate) fn internal_error() -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "internal_error"})),
    )
}

/// Logs a fault of the store and answers it. `operation` and `cause` are fixed words: the text of
/// the error can hold record ids or stored values and goes neither to the caller nor to the log.
fn store_fault(operation: &'static str, cause: &'static str) -> (StatusCode, Json<Value>) {
    tracing::error!(target: "handshake_core::resource_authority", operation, cause,
        "protected_resource_store_failed");
    internal_error()
}

/// The answer to an error of the rights store: a refusal is the [`constant_denial`], everything
/// else is a fault.
pub(crate) fn store_refusal_or_fault(
    operation: &'static str,
    error: &ResourceAuthorityError,
) -> (StatusCode, Json<Value>) {
    let (refused, cause) = super::workspaces::workspace_store_cause(error);
    if refused {
        tracing::warn!(target: "handshake_core::resource_authority", operation, cause,
            "protected_resource_authorization_denied");
        return constant_denial();
    }
    store_fault(operation, cause)
}

/// The kind of a storage error as a fixed word, without its text.
pub(crate) fn storage_error_cause(error: &crate::storage::StorageError) -> &'static str {
    use crate::storage::StorageError;
    match error {
        StorageError::NotFound(_) => "not_found",
        StorageError::Guard(_) => "guard",
        StorageError::Validation(_) => "validation",
        StorageError::Conflict(_) | StorageError::ConflictDetails { .. } => "conflict",
        StorageError::NotImplemented(_) => "not_implemented",
        StorageError::Serialization(_) => "serialization",
        StorageError::Database(_) => "database",
        StorageError::Migration(_) => "migration",
    }
}

/// The answer to an error of a read under `scope`: a row that is missing or hidden is the
/// [`constant_denial`], everything else is a fault. A login that ended since its check arrives here
/// as a plain database error, so only a second look at the login tells it apart.
pub(crate) async fn read_refusal_or_fault(
    surreal: &crate::storage::surreal::SurrealStorage,
    scope: &RecordUserScope,
    operation: &'static str,
    error: &crate::storage::StorageError,
) -> (StatusCode, Json<Value>) {
    use crate::storage::StorageError;
    if matches!(error, StorageError::NotFound(_) | StorageError::Guard(_)) {
        return constant_denial();
    }
    let channel = scope.channel_binding_hash.as_deref().unwrap_or_default();
    if login_is_over(surreal, &scope.session_token, channel).await {
        return constant_denial();
    }
    store_fault(operation, storage_error_cause(error))
}

/// The answer to a request whose input is wrong: a proven login learns the reason, every other
/// caller gets the [`constant_denial`].
pub(crate) async fn bad_input_after_login(
    state: &AppState,
    headers: &HeaderMap,
    detail: String,
) -> (StatusCode, Json<Value>) {
    match authenticated_session(state, headers).await {
        Ok(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "bad_request", "detail": detail})),
        ),
        Err(denial) => denial,
    }
}

pub(crate) async fn authorize_bootstrap_request(
    state: &AccountBootstrapState,
    headers: &HeaderMap,
    capability_id: &'static str,
    resource_kind: ResourceKind,
    external_resource_id: &str,
    action: ResourceAction,
) -> Result<AuthorizedResourceContext, (StatusCode, Json<Value>)> {
    authorize_resource_request(&state.surreal, &state.capability_registry, headers,
        capability_id, resource_kind, external_resource_id, action).await
}

/// Whether an authenticated identity is the one `exact` was mounted for. The workspace is not part
/// of an identity; the callers prove it separately.
fn is_mounted_identity(
    exact: &ExactResourceScopeAttribution,
    account_id: &str,
    principal_id: &str,
    session_id: &str,
    access_space_id: &str,
) -> bool {
    account_id == exact.owner_account_id.as_uuid().to_string()
        && principal_id == exact.actor_principal_id.as_uuid().to_string()
        && session_id == exact.authenticated_session_id.as_uuid().to_string()
        && access_space_id == exact.access_space_id.as_uuid().to_string()
}

/// The caller holds the mounted session, and that session may use `capability_id` for `action` on
/// the mounted workspace. Every other caller gets the same [`constant_denial`].
pub(crate) async fn authorize_mounted_scope(
    state: &AccountBootstrapState,
    headers: &HeaderMap,
    exact: &ExactResourceScopeAttribution,
    capability_id: &'static str,
    action: ResourceAction,
) -> Result<AuthorizedResourceContext, (StatusCode, Json<Value>)> {
    if let Some(owner) = headers.get(crate::api::account_scope::OWNER_ACCOUNT_HEADER) {
        let owner = owner.to_str().ok().and_then(|value| uuid::Uuid::parse_str(value.trim()).ok());
        if owner.map(|value| value.to_string()) != Some(exact.owner_account_id.as_uuid().to_string()) {
            return Err(constant_denial());
        }
    }
    if let Some(workspace) = headers.get(crate::api::account_scope::WORKSPACE_HEADER) {
        if workspace.to_str().ok().map(str::trim) != Some(exact.workspace_id.as_str()) {
            return Err(constant_denial());
        }
    }
    let caller = authorize_bootstrap_request(state, headers, capability_id,
        ResourceKind::Workspace, exact.workspace_id.as_str(), action).await?;
    if !is_mounted_identity(exact, &caller.account_id, &caller.principal_id,
        &caller.session_id, &caller.access_space_id) {
        return Err(constant_denial());
    }
    Ok(caller)
}

/// Repeats the session half of [`authorize_mounted_scope`] for a request that is still open: the
/// presented session is valid and is the mounted one. Writes no authorization audit row.
pub(crate) async fn mounted_session_is_current(
    state: &AccountBootstrapState,
    headers: &HeaderMap,
    exact: &ExactResourceScopeAttribution,
) -> bool {
    match authenticated_session_bootstrap(state, headers).await {
        Ok(session) => is_mounted_identity(exact, &session.identity.account_id,
            &session.identity.principal_id, &session.session_id, &session.identity.access_space_id),
        Err(_) => false,
    }
}

#[derive(Clone)]
struct MountedCallerRule {
    state: Option<AccountBootstrapState>,
    capability_id: &'static str,
    action: ResourceAction,
}

/// Puts [`authorize_mounted_scope`] in front of every handler of `route`, before the path or the
/// body is parsed, so a refusal never depends on either. The handler finds the decision as an
/// `Extension<AuthorizedResourceContext>`.
pub(crate) fn mounted_caller_only<S>(
    state: Option<AccountBootstrapState>,
    capability_id: &'static str,
    action: ResourceAction,
    route: axum::routing::MethodRouter<S>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    route.route_layer(axum::middleware::from_fn_with_state(
        MountedCallerRule { state, capability_id, action },
        require_mounted_caller,
    ))
}

async fn require_mounted_caller(
    State(rule): State<MountedCallerRule>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let headers = request.headers().clone();
    let scope = request.extensions()
        .get::<crate::api::account_scope::ProductLocalResourceScope>().cloned();
    let (Some(state), Some(scope)) = (rule.state.as_ref(), scope) else {
        return constant_denial().into_response();
    };
    match authorize_mounted_scope(state, &headers, scope.exact(), rule.capability_id, rule.action).await {
        Ok(caller) => {
            request.extensions_mut().insert(caller);
            next.run(request).await
        }
        Err(denial) => denial.into_response(),
    }
}

async fn authorize_resource_request(
    storage: &crate::storage::surreal::SurrealStorage,
    registry: &crate::capabilities::CapabilityRegistry,
    headers: &HeaderMap,
    capability_id: &'static str,
    resource_kind: ResourceKind,
    external_resource_id: &str,
    action: ResourceAction,
) -> Result<AuthorizedResourceContext, (StatusCode, Json<Value>)> {
    use crate::storage::surreal::SurrealStorageError;
    let error = match decide_resource_request(storage, registry, headers,
        capability_id, resource_kind, external_resource_id, action).await {
        Ok(authority) => return Ok(authority),
        Err(None) => return Err(constant_denial()),
        Err(Some(error)) => error,
    };
    let (refused, cause) = super::workspaces::workspace_store_cause(&error);
    // These errors do not come from the content of a row.
    let whole_store = matches!(&error, ResourceAuthorityError::Storage(
        SurrealStorageError::Closed
            | SurrealStorageError::StatementTimeout { .. }
            | SurrealStorageError::StatementBudgetExhausted { .. }
    ));
    if !refused
        && store_failed_for_everybody(storage, headers, whole_store, resource_kind, external_resource_id).await
    {
        return Err(store_unavailable("rights", cause));
    }
    tracing::warn!(
        target: "handshake_core::resource_authority",
        error = %error,
        capability_id,
        "protected_resource_authorization_denied"
    );
    Err(constant_denial())
}

/// Whether a fault of a rights check may be told to the caller. It may not if the login is over, or if
/// only the row of the named resource is damaged: that row is looked up before any right is known, so
/// the answer would show that it exists. Only reads, each of them at most once.
async fn store_failed_for_everybody(
    storage: &crate::storage::surreal::SurrealStorage,
    headers: &HeaderMap,
    whole_store: bool,
    resource_kind: ResourceKind,
    external_resource_id: &str,
) -> bool {
    let token = headers.get(HSK_HEADER_SESSION_TOKEN).and_then(|value| value.to_str().ok());
    let (Some(token), Ok(channel)) = (token, crate::api::stage::capture_channel_binding(headers)) else {
        return false;
    };
    if login_is_over(storage, token.trim(), &channel.binding_hash).await {
        return false;
    }
    if whole_store
        || storage.canonical_resource_locator(resource_kind, external_resource_id).await.is_ok()
    {
        return true;
    }
    let unknown_id = uuid::Uuid::now_v7().to_string();
    storage.canonical_resource_locator(resource_kind, &unknown_id).await.is_err()
}

/// Checks the rights of a request. `None` is a refusal before the store was asked.
pub(crate) async fn decide_resource_request(
    storage: &crate::storage::surreal::SurrealStorage,
    registry: &crate::capabilities::CapabilityRegistry,
    headers: &HeaderMap,
    capability_id: &'static str,
    resource_kind: ResourceKind,
    external_resource_id: &str,
    action: ResourceAction,
) -> Result<AuthorizedResourceContext, Option<ResourceAuthorityError>> {
    let session_token = headers
        .get(HSK_HEADER_SESSION_TOKEN)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or(None::<ResourceAuthorityError>)?
        .to_owned();
    let channel =
        crate::api::stage::capture_channel_binding(headers).map_err(|_| None::<ResourceAuthorityError>)?;
    let channel_binding_hash = channel.binding_hash;
    let decision = storage
        .authorize_profiled_resource(registry, AuthorizationRequest {
            session_token: session_token.clone(),
            channel_binding_hash: Some(channel_binding_hash.clone()),
            capability_id: capability_id.to_owned(),
            resource_kind,
            external_resource_id: external_resource_id.to_owned(),
            action,
        })
        .await
        .map_err(Some)?;

    Ok(AuthorizedResourceContext {
        policy_version: decision.policy_version,
        decision_id: decision.decision_id,
        account_id: decision.account_id,
        principal_id: decision.principal_id,
        session_id: decision.session_id.clone(),
        access_space_id: decision.access_space_id,
        resource_id: decision.resource_id.clone(),
        actor_kind: decision.actor_kind,
        actor_id: decision.actor_id,
        capability_profile_id: decision.capability_profile_id,
        capability_id: capability_id.to_owned(),
        delegation_chain: decision.delegation_chain,
        record_user_scope: RecordUserScope {
            grant_id: Some(decision.grant_id.clone()),
            workspace_id: Some(external_resource_id.to_owned()),
            session_token,
            channel_binding_hash: Some(channel_binding_hash),
            resource_id: decision.resource_id,
            session_id: decision.session_id,
            capability_id: capability_id.to_owned(),
            action,
        },
    })
}

fn session_authority_error_kind(
    error: &crate::storage::surreal::resource_authority::ResourceAuthorityError,
) -> &'static str {
    use crate::storage::surreal::resource_authority::ResourceAuthorityError;
    match error {
        ResourceAuthorityError::Storage(_) => "Storage",
        ResourceAuthorityError::InvalidInput(_) => "InvalidInput",
        ResourceAuthorityError::Denied { .. } => "Denied",
        ResourceAuthorityError::Entropy(_) => "Entropy",
    }
}

async fn exchange_local_session(
    State(state): State<AccountBootstrapState>,
    headers: HeaderMap,
    Json(exchange): Json<LocalSessionExchange>,
) -> Result<Json<LocalSessionResponse>, (StatusCode, Json<Value>)> {
    let channel = crate::api::stage::capture_channel_binding(&headers).map_err(|error| {
        tracing::error!(target: "handshake_core::resource_authority",
            phase = "channel_binding", cause = ?error,
            "local_authority_session_bootstrap_failed");
        constant_denial()
    })?;
    // Own completion before consuming the credential or creating durable authority.
    tokio::spawn(async move {
        let session = state
            .surreal
            .exchange_session_credential(
                &exchange.account_id,
                &exchange.principal_id,
                &exchange.access_space_id,
                &exchange.authentication_token,
                &channel.binding_hash,
                std::time::Duration::from_secs(LOCAL_SESSION_TTL_HOURS as u64 * 60 * 60),
            )
            .await
            .map_err(|error| {
                tracing::error!(
                    target: "handshake_core::resource_authority",
                    phase = "credential_exchange", cause = session_authority_error_kind(&error),
                    "local_authority_session_bootstrap_failed"
                );
                constant_denial()
            })?;
        let timing = match state.surreal.apply_local_session_lifetime(
            &session.token, &channel.binding_hash, None,
        ).await {
            Ok(timing) if !timing.ended => timing,
            _ => {
                let _ = state.surreal.revoke_session(&session.session_id).await;
                return Err(constant_denial());
            }
        };
        if let Err(error) = record_login_event(&state, &session, &channel.binding_hash).await {
            let _ = state.surreal.revoke_session(&session.session_id).await;
            return Err(error);
        }
        Ok(Json(LocalSessionResponse {
            session_token: session.token,
            metadata: SessionMetadata {
                schema_version: "hsk.authenticated_session@1",
                account_id: session.account_id,
                principal_id: session.principal_id,
                session_id: session.session_id,
                access_space_id: session.access_space_id,
                timing,
            },
        }))
    })
    .await
    .map_err(|error| {
        tracing::error!(target: "handshake_core::resource_authority",
            phase = "session_worker", cancelled = error.is_cancelled(), panicked = error.is_panic(),
            "local_authority_session_bootstrap_failed");
        constant_denial()
    })?
}
