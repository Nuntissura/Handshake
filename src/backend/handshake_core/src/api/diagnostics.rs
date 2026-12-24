use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::get,
    Extension, Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    str::FromStr,
    sync::OnceLock,
};
use surrealdb::types::{RecordId, SurrealValue};
use uuid::Uuid;

use crate::api::account_scope::{
    ProductLocalResourceScope, RequestAccountScope, OWNER_ACCOUNT_HEADER, WORKSPACE_HEADER,
};
use crate::api::authority;
use crate::api::flight_recorder::{
    authenticated_actor_lane, own_login_sessions, session_keys, NativeEditorActorKind,
    FR_INGEST_NATIVE_EDITOR_CAPABILITY, FR_READ_CAPABILITY,
};
use crate::diagnostics::{
    DiagFilter, Diagnostic, DiagnosticActor, DiagnosticInput, DiagnosticSeverity,
    DiagnosticSurface, ProblemGroup,
};
use crate::flight_recorder::surreal::{DiagnosticOwner, SurrealFlightRecorder};
use crate::storage::surreal::resource_authority::{RecordUserScope, ResourceAction, ResourceKind};
use crate::storage::StorageError;
use crate::swarm_orchestration::model_lane::{ModelLaneDiagnosticsProjection, ModelLaneStore};
use crate::AppState;

#[derive(Debug, Serialize)]
struct ScopedModelLaneDiagnosticsProjection {
    #[serde(flatten)]
    projection: ModelLaneDiagnosticsProjection,
    resource_scope: PrivacySafeResourceScope,
}

#[derive(Debug, Serialize)]
struct PrivacySafeResourceScope {
    owner_account_fingerprint: String,
    actor_principal_fingerprint: String,
    authenticated_session_fingerprint: String,
    access_space_fingerprint: String,
    workspace_fingerprint: String,
    visibility: &'static str,
    denial_posture: &'static str,
}

#[derive(Debug)]
struct ScopeFingerprintError;

impl std::fmt::Display for ScopeFingerprintError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("scope fingerprint key unavailable")
    }
}

fn initialize_scope_fingerprint_key(
    fill: impl FnOnce(&mut [u8; 32]) -> Result<(), ()>,
) -> Result<[u8; 32], ScopeFingerprintError> {
    let mut key = [0_u8; 32];
    fill(&mut key).map_err(|()| ScopeFingerprintError)?;
    Ok(key)
}

fn scope_process_key() -> Result<&'static [u8; 32], ScopeFingerprintError> {
    static PROCESS_KEY: OnceLock<Result<[u8; 32], ScopeFingerprintError>> = OnceLock::new();
    PROCESS_KEY
        .get_or_init(|| {
            initialize_scope_fingerprint_key(|key| getrandom::getrandom(key).map_err(|_| ()))
        })
        .as_ref()
        .map_err(|_| ScopeFingerprintError)
}

fn scope_fingerprint(value: &str) -> Result<String, ScopeFingerprintError> {
    Ok(blake3::keyed_hash(scope_process_key()?, value.as_bytes())
        .to_hex()
        .to_string())
}

fn scoped_model_lane_diagnostics(
    projection: ModelLaneDiagnosticsProjection,
    scope: &RequestAccountScope,
) -> Result<ScopedModelLaneDiagnosticsProjection, ModelLaneDiagnosticsApiError> {
    let exact = scope.exact();
    let raw_values = [
        exact.owner_account_id.to_string(),
        exact.actor_principal_id.to_string(),
        exact.authenticated_session_id.to_string(),
        exact.access_space_id.to_string(),
        exact.workspace_id.to_string(),
    ];
    let fingerprints = raw_values
        .iter()
        .map(|raw| scope_fingerprint(raw))
        .collect::<Result<Vec<_>, _>>()
        .map_err(ModelLaneDiagnosticsApiError::integrity)?;
    let mut projection_value =
        serde_json::to_value(projection).map_err(ModelLaneDiagnosticsApiError::integrity)?;
    fn redact_text(text: &mut String, replacements: &[(&str, &str)]) {
        for (raw, fingerprint) in replacements {
            *text = text.replace(raw, &format!("[scope-fingerprint:{fingerprint}]"));
        }
    }
    fn redact(value: &mut serde_json::Value, replacements: &[(&str, &str)]) {
        match value {
            serde_json::Value::String(text) => redact_text(text, replacements),
            serde_json::Value::Array(values) => {
                for value in values {
                    redact(value, replacements);
                }
            }
            serde_json::Value::Object(values) => {
                let previous = std::mem::take(values);
                for (mut key, mut value) in previous {
                    redact_text(&mut key, replacements);
                    redact(&mut value, replacements);
                    values.insert(key, value);
                }
            }
            _ => {}
        }
    }
    let replacements = raw_values
        .iter()
        .zip(fingerprints.iter())
        .map(|(raw, fingerprint)| (raw.as_str(), fingerprint.as_str()))
        .collect::<Vec<_>>();
    redact(&mut projection_value, &replacements);
    let projection = serde_json::from_value(projection_value)
        .map_err(ModelLaneDiagnosticsApiError::integrity)?;
    Ok(ScopedModelLaneDiagnosticsProjection {
        projection,
        resource_scope: PrivacySafeResourceScope {
            owner_account_fingerprint: fingerprints[0].clone(),
            actor_principal_fingerprint: fingerprints[1].clone(),
            authenticated_session_fingerprint: fingerprints[2].clone(),
            access_space_fingerprint: fingerprints[3].clone(),
            workspace_fingerprint: fingerprints[4].clone(),
            visibility: "private_exact_scope_only",
            denial_posture: "foreign_scope_is_absent_restricted_metadata_withheld",
        },
    })
}

#[derive(Debug, Deserialize, Default)]
pub struct DiagnosticsQuery {
    pub severity: Option<String>,
    pub source: Option<String>,
    pub surface: Option<String>,
    pub wsid: Option<String>,
    pub job_id: Option<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub fingerprint: Option<String>,
    pub limit: Option<u32>,
}

fn parse_severity(raw: Option<String>) -> Result<Option<DiagnosticSeverity>, String> {
    raw.map(|s| DiagnosticSeverity::from_str(s.as_str()).map_err(|e| e.to_string()))
        .transpose()
}

fn parse_surface(raw: Option<String>) -> Result<Option<DiagnosticSurface>, String> {
    raw.map(|s| DiagnosticSurface::from_str(s.as_str()).map_err(|e| e.to_string()))
        .transpose()
}

fn parse_job_id(raw: Option<String>) -> Result<Option<Uuid>, String> {
    raw.map(|s| Uuid::parse_str(&s).map_err(|e| e.to_string()))
        .transpose()
}

fn into_filter(query: DiagnosticsQuery) -> Result<DiagFilter, String> {
    let severity = parse_severity(query.severity)?;
    let surface = parse_surface(query.surface)?;
    let job_id = parse_job_id(query.job_id)?;

    Ok(DiagFilter {
        severity,
        source: query.source,
        surface,
        wsid: query.wsid,
        job_id,
        from: query.from,
        to: query.to,
        fingerprint: query.fingerprint,
        limit: query.limit,
    })
}

type PersonResult<T> = Result<T, (StatusCode, Json<serde_json::Value>)>;

fn invalid_diagnostics_input(detail: String) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error": "HSK-400-DIAGNOSTICS-INPUT", "detail": detail})),
    )
}

/// One answer for "does not exist" and "belongs to somebody else".
fn diagnostic_not_found() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({"error": "HSK-404-DIAGNOSTIC"})),
    )
}

/// The step that failed is logged in a fixed word. The text of the error can hold stored values, so
/// it goes neither to the caller nor to the log.
fn diagnostics_failure(step: &'static str) -> (StatusCode, Json<serde_json::Value>) {
    tracing::error!(target: "handshake_core::diagnostics_api", step, "diagnostics_store_failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({"error": "HSK-500-DIAGNOSTICS"})),
    )
}

/// The capability that a request for the diagnostics of a person needs on the recorder of the
/// workspace. A diagnostic is stored in the recorder, together with an event of its own.
fn person_diagnostics_capability(method: &Method) -> (&'static str, ResourceAction) {
    if method == Method::GET {
        (FR_READ_CAPABILITY, ResourceAction::Read)
    } else {
        (FR_INGEST_NATIVE_EDITOR_CAPABILITY, ResourceAction::Create)
    }
}

/// Refuses a caller without a login or without the capability before anything of the request is
/// read. The handler then authorizes the workspace.
async fn require_person_diagnostics_capability(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let session =
        match authority::authenticated_session_credentials(&state, request.headers()).await {
            Ok(session) => session,
            Err(denial) => return denial.into_response(),
        };
    let (capability_id, _) = person_diagnostics_capability(request.method());
    if !authority::session_holds_capability(&session.context, capability_id) {
        return authority::constant_denial().into_response();
    }
    next.run(request).await
}

type HostSelection = Option<Extension<ProductLocalResourceScope>>;

/// Authorizes the caller for the workspace that the request names or, if it names none, for the one
/// that the host selected.
async fn authorize_person_diagnostics(
    state: &AppState,
    headers: &HeaderMap,
    named: Option<&str>,
    host: &HostSelection,
    method: &Method,
) -> PersonResult<(authority::AuthorizedResourceContext, String)> {
    let workspace_id = named
        .or_else(|| {
            host.as_ref()
                .map(|Extension(selected)| selected.exact().workspace_id.as_str())
        })
        .ok_or_else(authority::constant_denial)?
        .to_owned();
    let (capability_id, action) = person_diagnostics_capability(method);
    let broker = authority::authorize_request(
        state,
        headers,
        capability_id,
        ResourceKind::FlightRecorder,
        &workspace_id,
        action,
    )
    .await?;
    let scope = authorized_scope(&broker, &workspace_id).ok_or_else(authority::constant_denial)?;
    if !diagnostics_scope_assertions_match(headers, &scope) {
        return Err(authority::constant_denial());
    }
    Ok((broker, workspace_id))
}

/// The store, the owner whose diagnostics the caller may read and the login that reads them. All
/// logins of the same person in the same access space count, ended ones included.
async fn person_diagnostics_reader(
    state: &AppState,
    headers: &HeaderMap,
    named: Option<&str>,
    host: &HostSelection,
) -> PersonResult<(SurrealFlightRecorder, DiagnosticOwner, RecordUserScope)> {
    let (broker, workspace_id) =
        authorize_person_diagnostics(state, headers, named, host, &Method::GET).await?;
    let sessions = own_login_sessions(
        state,
        &broker.account_id,
        &broker.principal_id,
        &broker.access_space_id,
    )
    .await
    .map_err(|_| diagnostics_failure("read_login_sessions"))?;
    let store = state
        .flight_recorder
        .recorder_store()
        .ok_or_else(|| diagnostics_failure("open_diagnostics_store"))?;
    let owner = DiagnosticOwner {
        sessions: session_keys(&sessions),
        workspace_id,
    };
    Ok((store, owner, broker.record_user_scope))
}

/// An empty selector names no workspace.
fn named_workspace(wsid: Option<String>) -> Option<String> {
    wsid.filter(|wsid| !wsid.trim().is_empty())
}

async fn list_diagnostics(
    State(state): State<AppState>,
    headers: HeaderMap,
    host: HostSelection,
    Query(mut query): Query<DiagnosticsQuery>,
) -> PersonResult<Json<Vec<Diagnostic>>> {
    query.wsid = named_workspace(query.wsid);
    let filter = into_filter(query).map_err(invalid_diagnostics_input)?;
    let (store, owner, login) =
        person_diagnostics_reader(&state, &headers, filter.wsid.as_deref(), &host).await?;
    state
        .surreal
        .with_record_user_scope(login, store.own_diagnostics(filter, &owner))
        .await
        .map(Json)
        .map_err(|_| diagnostics_failure("list_diagnostics"))
}

async fn list_problems(
    State(state): State<AppState>,
    headers: HeaderMap,
    host: HostSelection,
    Query(mut query): Query<DiagnosticsQuery>,
) -> PersonResult<Json<Vec<ProblemGroup>>> {
    query.wsid = named_workspace(query.wsid);
    let filter = into_filter(query).map_err(invalid_diagnostics_input)?;
    let (store, owner, login) =
        person_diagnostics_reader(&state, &headers, filter.wsid.as_deref(), &host).await?;
    state
        .surreal
        .with_record_user_scope(login, store.own_problems(filter, &owner))
        .await
        .map(Json)
        .map_err(|_| diagnostics_failure("list_problems"))
}

#[derive(Debug, Deserialize)]
struct DiagnosticWorkspaceQuery {
    wsid: Option<String>,
}

async fn get_diagnostic(
    State(state): State<AppState>,
    headers: HeaderMap,
    host: HostSelection,
    Path(id): Path<Uuid>,
    Query(query): Query<DiagnosticWorkspaceQuery>,
) -> PersonResult<Json<Diagnostic>> {
    let named = named_workspace(query.wsid);
    let (store, owner, login) =
        person_diagnostics_reader(&state, &headers, named.as_deref(), &host).await?;
    state
        .surreal
        .with_record_user_scope(login, store.own_diagnostic(id, &owner))
        .await
        .map_err(|_| diagnostics_failure("read_diagnostic"))?
        .map(Json)
        .ok_or_else(diagnostic_not_found)
}

/// The actor of a diagnostic is the one of the login. The body may only confirm it. `system` counts
/// as no claim: the automatic reports of the web client send it, whoever is signed in.
fn bind_diagnostic_actor(
    claimed: &mut Option<DiagnosticActor>,
    actor_kind: &str,
) -> PersonResult<()> {
    let actor = match authenticated_actor_lane(actor_kind) {
        NativeEditorActorKind::Human => DiagnosticActor::Human,
        NativeEditorActorKind::Agent => DiagnosticActor::Agent,
        NativeEditorActorKind::System => DiagnosticActor::System,
    };
    if claimed.as_ref().is_some_and(|claimed| {
        *claimed != DiagnosticActor::System && claimed.as_str() != actor.as_str()
    }) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "HSK-403-FR-ACTOR-SPOOF"})),
        ));
    }
    *claimed = Some(actor);
    Ok(())
}

#[derive(SurrealValue)]
struct NamedJobBindings {
    jobs: Vec<RecordId>,
    workspace_id: String,
}

/// Those of `job_ids` that a diagnostic of `workspace_id` may name. The debug bundle collects
/// diagnostics by their job and reads the workflow run from it, so the job has to belong to the
/// workspace, and the login of the request has to be able to read it. An unknown job is left out like
/// any other. One query reads all of them; the size of a request body limits their number.
async fn jobs_a_diagnostic_may_name(
    state: &AppState,
    broker: &authority::AuthorizedResourceContext,
    workspace_id: &str,
    job_ids: HashSet<Uuid>,
) -> PersonResult<HashSet<String>> {
    if job_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let bindings = NamedJobBindings {
        jobs: job_ids
            .into_iter()
            .map(|job_id| RecordId::new("ai_jobs", job_id.to_string()))
            .collect(),
        workspace_id: workspace_id.to_owned(),
    };
    let found: Vec<String> = state
        .surreal
        .with_record_user_scope(
            broker.record_user_scope.clone(),
            state.surreal.with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(
                            "SELECT VALUE record::id(id) FROM $jobs \
                             WHERE fn::mt154_job_workspace(entity_refs, job_inputs) = $workspace_id;",
                            bindings,
                        )
                        .await
                })
            }),
        )
        .await
        .map_err(|_| diagnostics_failure("read_jobs"))?;
    Ok(found.into_iter().collect())
}

/// Keeps only the job links that a report may have: its job and the related jobs of its evidence.
/// The report itself is stored in any case, because the web client reports a job that it did not find
/// with exactly that id. The answer does not tell whether the job exists.
async fn bind_diagnostic_jobs(
    state: &AppState,
    broker: &authority::AuthorizedResourceContext,
    workspace_id: &str,
    payload: &mut DiagnosticInput,
) -> PersonResult<()> {
    let named = match payload.job_id.take() {
        Some(named) => Some(
            Uuid::parse_str(&named).map_err(|error| invalid_diagnostics_input(error.to_string()))?,
        ),
        None => None,
    };
    let related = payload
        .evidence_refs
        .as_mut()
        .and_then(|refs| refs.related_job_ids.as_mut());
    let related_ids: Vec<Uuid> = related
        .iter()
        .flat_map(|ids| ids.iter())
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect();
    let asked = related_ids.iter().copied().chain(named).collect();
    let allowed = jobs_a_diagnostic_may_name(state, broker, workspace_id, asked).await?;
    let link = |job_id: Uuid| Some(job_id.to_string()).filter(|id| allowed.contains(id));
    payload.job_id = named.and_then(link);
    if let Some(related) = related {
        *related = related_ids.into_iter().filter_map(link).collect();
    }
    Ok(())
}

async fn create_diagnostic(
    State(state): State<AppState>,
    headers: HeaderMap,
    host: HostSelection,
    Json(mut payload): Json<DiagnosticInput>,
) -> PersonResult<Json<Diagnostic>> {
    let named = named_workspace(payload.wsid.take());
    let (broker, workspace_id) =
        authorize_person_diagnostics(&state, &headers, named.as_deref(), &host, &Method::POST)
            .await?;
    bind_diagnostic_actor(&mut payload.actor, &broker.actor_kind)?;
    bind_diagnostic_jobs(&state, &broker, &workspace_id, &mut payload).await?;
    payload.wsid = Some(workspace_id);
    let mut diagnostic = payload
        .into_diagnostic()
        .map_err(|error| invalid_diagnostics_input(error.to_string()))?;
    if diagnostic.first_seen.is_none() {
        diagnostic.first_seen = Some(diagnostic.timestamp);
    }
    if diagnostic.last_seen.is_none() {
        diagnostic.last_seen = Some(diagnostic.timestamp);
    }

    // Recorded under the login of the request, which makes this person the owner.
    state
        .surreal
        .with_record_user_scope(
            broker.record_user_scope,
            state.diagnostics.record_diagnostic(diagnostic.clone()),
        )
        .await
        .map_err(|error| match error {
            StorageError::Validation(detail) => invalid_diagnostics_input(detail.to_owned()),
            _ => diagnostics_failure("record_diagnostic"),
        })?;

    Ok(Json(diagnostic))
}

/// The scope of an authorized login in `workspace_id`.
fn authorized_scope(
    broker: &authority::AuthorizedResourceContext,
    workspace_id: &str,
) -> Option<RequestAccountScope> {
    serde_json::from_value(serde_json::json!({
        "owner_account_id": broker.account_id,
        "actor_principal_id": broker.principal_id,
        "authenticated_session_id": broker.session_id,
        "access_space_id": broker.access_space_id,
        "workspace_id": workspace_id,
    }))
    .ok()
    .map(RequestAccountScope::from_exact)
}

#[derive(Clone)]
struct DiagnosticsAdmission(RequestAccountScope);

fn diagnostics_scope_assertions_match(headers: &HeaderMap, scope: &RequestAccountScope) -> bool {
    let exact = scope.exact();
    if let Some(value) = headers.get(OWNER_ACCOUNT_HEADER) {
        let Some(owner) = value
            .to_str()
            .ok()
            .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
        else {
            return false;
        };
        if owner != exact.owner_account_id.as_uuid() {
            return false;
        }
    }
    if let Some(value) = headers.get(WORKSPACE_HEADER) {
        let Ok(workspace) = value.to_str() else {
            return false;
        };
        if workspace.trim().is_empty() || workspace.trim() != exact.workspace_id.as_str() {
            return false;
        }
    }
    true
}

async fn authorize_diagnostics_request(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let session =
        match authority::authenticated_session_credentials(&state, request.headers()).await {
            Ok(session) => session,
            Err(denial) => return denial.into_response(),
        };
    // These routes only read. A read grant never authorizes a write.
    if request.method() != Method::GET {
        return authority::constant_denial().into_response();
    }
    if !authority::session_holds_capability(&session.context, "diagnostics.read") {
        return authority::constant_denial().into_response();
    }
    let Some(host_selection) = request.extensions().get::<ProductLocalResourceScope>() else {
        return ModelLaneDiagnosticsApiError::authority_unavailable(
            "workspace selection unavailable",
        )
        .into_response();
    };
    let workspace_id = host_selection.exact().workspace_id.as_str().to_owned();
    let broker = match authority::authorize_request(
        &state,
        request.headers(),
        "diagnostics.read",
        ResourceKind::Workspace,
        &workspace_id,
        ResourceAction::Read,
    )
    .await
    {
        Ok(broker) => broker,
        Err(denial) => return denial.into_response(),
    };
    let Some(scope) = authorized_scope(&broker, &workspace_id) else {
        return authority::constant_denial().into_response();
    };
    if !diagnostics_scope_assertions_match(request.headers(), &scope) {
        return authority::constant_denial().into_response();
    }
    request.extensions_mut().insert(DiagnosticsAdmission(scope));
    let subject = crate::storage::surreal::ModelLaneOperationSubject {
        kind: ResourceKind::Workspace,
        external_id: workspace_id,
    };
    crate::storage::surreal::with_configured_capability_registry(
        state.capability_registry.clone(),
        crate::storage::surreal::with_model_lane_subject(
            subject,
            state.surreal.with_record_user_scope(broker.record_user_scope, next.run(request)),
        ),
    )
    .await
}

/// Server-authoritative exact scope retains actor, session, AccessSpace, and
/// required workspace through both durable predicates and post-decode authorization.
fn model_lane_store(state: &AppState, scope: &RequestAccountScope) -> ModelLaneStore {
    ModelLaneStore::new_scoped_with_lifecycle(state.surreal.clone(), scope.resource_scope(), state.surreal.resource_access_lifecycle())
}

async fn latest_model_lane_diagnostics(
    State(state): State<AppState>,
    Extension(DiagnosticsAdmission(scope)): Extension<DiagnosticsAdmission>,
) -> Result<Json<ScopedModelLaneDiagnosticsProjection>, ModelLaneDiagnosticsApiError> {
    // The inline "globally newest run" probe that used to live here disclosed
    // another account's run id before any store-level scoping applied. Resolving
    // "latest" now happens inside the scoped store, so "latest" means "latest
    // that this account owns".
    let store = model_lane_store(&state, &scope);
    let model_catalog = state.llm_client.model_catalog();
    let projection = store
        .latest_diagnostics_projection_with_model_catalog(model_catalog.as_deref())
        .await
        .map_err(map_model_lane_diagnostics_error)?;
    Ok(Json(scoped_model_lane_diagnostics(projection, &scope)?))
}

async fn get_model_lane_diagnostics(
    State(state): State<AppState>,
    Extension(DiagnosticsAdmission(scope)): Extension<DiagnosticsAdmission>,
    Path(run_id): Path<String>,
) -> Result<Json<ScopedModelLaneDiagnosticsProjection>, ModelLaneDiagnosticsApiError> {
    // The previous inline `SELECT EXISTS(... WHERE run_id = $1)` probe was an
    // unscoped existence oracle: it told any caller whether a run id belonged to
    // somebody. Existence is now decided by the scoped store, which reports a
    // run this account may not read as absent.
    let store = model_lane_store(&state, &scope);
    let model_catalog = state.llm_client.model_catalog();
    let projection = store
        .diagnostics_projection_with_model_catalog(&run_id, model_catalog.as_deref())
        .await
        .map_err(map_model_lane_diagnostics_error)?;
    Ok(Json(scoped_model_lane_diagnostics(projection, &scope)?))
}

/// Map a store error to an API error without letting a scope denial leak the
/// withheld resource's metadata (HBR-PRIV-004).
fn map_model_lane_diagnostics_error(
    error: crate::swarm_orchestration::model_lane::ModelLaneError,
) -> ModelLaneDiagnosticsApiError {
    use crate::swarm_orchestration::model_lane::ModelLaneError;
    match error {
        ModelLaneError::NotFound(_) => {
            ModelLaneDiagnosticsApiError::not_found("model lane run not found")
        }
        ModelLaneError::ScopeDenied(denied) => ModelLaneDiagnosticsApiError::scope_denied(&denied),
        // An unavailable embedded authority is not an integrity failure. Keep a
        // transient storage outage distinct from a corrupt durable record.
        ModelLaneError::Surreal(err) => ModelLaneDiagnosticsApiError::authority_unavailable(err),
        ModelLaneError::Storage(err) => ModelLaneDiagnosticsApiError::authority_unavailable(err),
        other => ModelLaneDiagnosticsApiError::integrity(other),
    }
}

#[derive(Debug, Serialize)]
struct ModelLaneDiagnosticsErrorBody {
    error: &'static str,
    detail: String,
}

#[derive(Debug)]
struct ModelLaneDiagnosticsApiError {
    status: StatusCode,
    code: &'static str,
    detail: String,
}

impl ModelLaneDiagnosticsApiError {
    fn not_found(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "MODEL_LANE_DIAGNOSTICS_NOT_FOUND",
            detail: detail.into(),
        }
    }

    /// The storage-unavailable contract for the injected embedded authority.
    fn authority_unavailable(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "MODEL_LANE_DIAGNOSTICS_AUTHORITY_UNAVAILABLE",
            detail: error.to_string(),
        }
    }

    fn integrity(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "MODEL_LANE_DIAGNOSTICS_INTEGRITY_FAILURE",
            detail: error.to_string(),
        }
    }

    /// The denial reason code only. `ScopeDenied`'s own Display carries no
    /// identifiers, and the stored owner is never echoed.
    fn scope_denied(denied: &crate::swarm_orchestration::resource_scope::ScopeDenied) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: "MODEL_LANE_DIAGNOSTICS_SCOPE_DENIED",
            detail: denied.reason_code().to_owned(),
        }
    }
}

impl IntoResponse for ModelLaneDiagnosticsApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ModelLaneDiagnosticsErrorBody {
                error: self.code,
                detail: self.detail,
            }),
        )
            .into_response()
    }
}

pub fn routes(state: AppState) -> Router {
    let person_diagnostics = Router::new()
        .route(
            "/diagnostics",
            get(list_diagnostics).post(create_diagnostic),
        )
        .route("/diagnostics/problems", get(list_problems))
        .route("/diagnostics/:id", get(get_diagnostic))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_person_diagnostics_capability,
        ))
        .with_state(state.clone());
    Router::new()
        .route(
            "/swarm/model-lanes/diagnostics/latest",
            get(latest_model_lane_diagnostics),
        )
        .route(
            "/swarm/model-lanes/diagnostics/:run_id",
            get(get_model_lane_diagnostics),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authorize_diagnostics_request,
        ))
        .with_state(state)
        .merge(person_diagnostics)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_fingerprint_key_failure_maps_to_fail_closed_internal_error() {
        let error = initialize_scope_fingerprint_key(|_| Err(()))
            .expect_err("CSPRNG failure must not fabricate a fingerprint key");
        let api_error = ModelLaneDiagnosticsApiError::integrity(error);

        assert_eq!(api_error.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(api_error.code, "MODEL_LANE_DIAGNOSTICS_INTEGRITY_FAILURE");
        assert_eq!(api_error.detail, "scope fingerprint key unavailable");
    }
}
