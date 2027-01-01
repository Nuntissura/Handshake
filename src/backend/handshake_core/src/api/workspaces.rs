use axum::{
    extract::{Path, Request, State},
    http::{HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, time::Instant};
use uuid::Uuid;

use super::authority::CreationObject;
use crate::ace::validators::atelier_scope::{
    apply_selection_bounded_patchsets, sha256_hex, AtelierScopeError, DocPatchsetV1,
    SelectionRangeV1,
};
use crate::flight_recorder::{FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType};
use crate::runtime_governance::RuntimeGovernancePaths;
use crate::storage::surreal::{
    SurrealWorkspaceSettingsError, SurrealWorkspaceSettingsStore, SurrealWorkspaceSettingsWrite,
};
use crate::workflows::build_dcc_control_plane_snapshot;
use crate::{
    diagnostics::{
        DiagnosticInput, DiagnosticSeverity, DiagnosticSource, DiagnosticSurface, LinkConfidence,
    },
    models::{
        BlockResponse, CreateWorkspaceRequest, DocumentWithBlocksResponse, ErrorResponse,
        UpsertBlocksRequest, WorkspaceResponse,
    },
    storage::{
        Block, JobKind, JobState, NewBlock, NewWorkspace, StorageError, WorkbenchLayoutStateInput,
        WorkspaceSearchBookmarkStateInput, WriteActorKind,
        WriteContext,
    },
    AppState,
};

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route(
            "/workspaces",
            post(create_workspace::<CreationObject<WorkspaceCreationInput>>).get(list_workspaces),
        )
        // MT-154 D-154-1 (Master Spec 02-system-architecture.md:2680-2705): the legacy
        // POST/GET /workspaces/:workspace_id/documents route is retired; RichDocument
        // (/knowledge/documents) is the canonical document surface.
        .route(
            "/documents/:document_id",
            get(get_document).delete(delete_document),
        )
        .route("/documents/:document_id/blocks", put(replace_blocks))
        .route(
            "/documents/:document_id/atelier/apply",
            post(apply_atelier_patchsets),
        )
        .route(
            "/atelier/roles",
            get(list_atelier_roles).route_layer(middleware::from_fn_with_state(
                state.clone(),
                crate::api::authority::require_authenticated_session,
            )),
        )
        .route(
            "/workspaces/:workspace_id/workbench/layout",
            get(get_workbench_layout).put(save_workbench_layout),
        )
        .route(
            "/workspaces/:workspace_id/settings",
            get(get_workspace_settings).put(save_workspace_settings),
        )
        .route(
            "/workspaces/:workspace_id/search-bookmarks",
            get(get_workspace_search_bookmarks).put(save_workspace_search_bookmarks),
        )
        .route("/workspaces/:workspace_id", delete(delete_workspace))
        .route(
            "/dcc/control-plane",
            crate::api::authority::mounted_caller_only(
                Some(crate::AccountBootstrapState::from(&state)),
                "fs.read",
                crate::storage::surreal::resource_authority::ResourceAction::Read,
                get(dcc_control_plane_snapshot),
            ),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            workspace_authority,
        ))
        .with_state(state)
}

pub fn bootstrap_routes(state: crate::AccountBootstrapState) -> Router {
    Router::new()
        .route("/workspaces", post(create_workspace_bootstrap).get(list_workspaces_bootstrap))
        .with_state(state)
}

/// Workspace-specific routes run under the same exact resource grant and record-user boundary.
async fn workspace_authority(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    if request.uri().path().starts_with("/documents/") {
        return protected_workspace_denial().into_response();
    }
    let Some(path) = request.uri().path().strip_prefix("/workspaces/") else {
        // Collection handlers authenticate internally; this boundary covers workspace-specific routes.
        return next.run(request).await;
    };
    let workspace = path.split('/').next().unwrap_or("");
    if workspace.is_empty() {
        return protected_workspace_denial().into_response();
    }
    let read = request.method() == Method::GET;
    let action = if read {
        ResourceAction::Read
    } else if request.method() == Method::DELETE {
        ResourceAction::Delete
    } else if request.method() == Method::POST {
        ResourceAction::Create
    } else {
        ResourceAction::Update
    };
    let authority = match crate::api::authority::authorize_request(
        &state,
        request.headers(),
        if read { "fs.read" } else { "fs.write" },
        ResourceKind::Workspace,
        workspace,
        action,
    )
    .await
    {
        Ok(authority) => authority,
        Err(_) => return protected_workspace_denial().into_response(),
    };
    request.extensions_mut().insert(authority.clone());
    state
        .surreal
        .with_record_user_scope(authority.record_user_scope, next.run(request))
        .await
}

const HSK_HEADER_ACTOR_KIND: &str = "x-hsk-actor-kind";
const HSK_HEADER_ACTOR_ID: &str = "x-hsk-actor-id";
const HSK_HEADER_JOB_ID: &str = "x-hsk-job-id";
const HSK_HEADER_WORKFLOW_ID: &str = "x-hsk-workflow-id";

const ATELIER_ROLE_SUGGESTIONS_SCHEMA_V1: &str = "hsk.atelier.role_suggestions@v1";
const ERR_ATELIER_STALE_SELECTION: &str = "HSK-409-ATELIER-STALE-SELECTION";
const ERR_ATELIER_PROVENANCE_MISMATCH: &str = "HSK-403-ATELIER-PROVENANCE-MISMATCH";

fn is_silent_edit(err: &StorageError) -> bool {
    matches!(
        err,
        StorageError::Guard("HSK-403-SILENT-EDIT")
            | StorageError::Validation("HSK-403-SILENT-EDIT")
    )
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

fn parse_actor_kind(raw: Option<&str>) -> Result<WriteActorKind, StorageError> {
    let Some(value) = raw else {
        return Ok(WriteActorKind::Human);
    };

    let normalized = value.trim().to_ascii_uppercase();
    match normalized.as_str() {
        "HUMAN" => Ok(WriteActorKind::Human),
        "AI" => Ok(WriteActorKind::Ai),
        "SYSTEM" => Ok(WriteActorKind::System),
        _ => Err(StorageError::Validation("invalid_actor_kind")),
    }
}

fn parse_uuid(raw: Option<&str>) -> Option<Uuid> {
    raw.and_then(|value| Uuid::parse_str(value.trim()).ok())
}

fn expected_contract_id(role_id: &str) -> String {
    format!("ROLE:{role_id}:C:1")
}

fn bad_request_error() -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse {
            error: "bad_request",
        }),
    )
}

fn atelier_stale_selection_error() -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::CONFLICT,
        Json(ErrorResponse {
            error: ERR_ATELIER_STALE_SELECTION,
        }),
    )
}

fn atelier_provenance_mismatch_error() -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: ERR_ATELIER_PROVENANCE_MISMATCH,
        }),
    )
}

async fn verify_atelier_applied_suggestion_v1(
    state: &AppState,
    document_id: &str,
    payload_selection: &SelectionRangeV1,
    incoming: &AtelierSuggestionToApplyV1,
) -> Result<VerifiedAppliedSuggestionV1, (StatusCode, Json<ErrorResponse>)> {
    if incoming.role_id.trim().is_empty()
        || incoming.suggestion_id.trim().is_empty()
        || incoming.source_job_id.trim().is_empty()
    {
        return Err(bad_request_error());
    }

    let source_job_uuid = match Uuid::parse_str(incoming.source_job_id.trim()) {
        Ok(uuid) => uuid,
        Err(_) => return Err(bad_request_error()),
    };

    let job = match state.storage.get_ai_job(&source_job_uuid.to_string()).await {
        Ok(job) => job,
        Err(StorageError::NotFound(_)) => return Err(bad_request_error()),
        Err(err) => return Err(map_storage_error(err)),
    };

    if job.job_kind != JobKind::DocEdit {
        return Err(bad_request_error());
    }

    if job.state != JobState::Completed {
        return Err(bad_request_error());
    }

    let outputs = job.job_outputs.ok_or_else(bad_request_error)?;
    let parsed: AtelierRoleSuggestionsJobOutputV1 =
        serde_json::from_value(outputs).map_err(|_| bad_request_error())?;

    if parsed.schema_version != ATELIER_ROLE_SUGGESTIONS_SCHEMA_V1 {
        return Err(bad_request_error());
    }

    if parsed.doc_id != document_id {
        return Err(atelier_provenance_mismatch_error());
    }

    if parsed.selection != *payload_selection {
        return Err(atelier_stale_selection_error());
    }

    let mut matched: Option<&AtelierRoleSuggestionV1> = None;
    for by_role in parsed.by_role.iter() {
        if by_role.role_id != incoming.role_id {
            continue;
        }
        for suggestion in by_role.suggestions.iter() {
            if suggestion.suggestion_id == incoming.suggestion_id {
                matched = Some(suggestion);
                break;
            }
        }
        if matched.is_some() {
            break;
        }
    }

    let matched = match matched {
        Some(value) => value,
        None => return Err(atelier_provenance_mismatch_error()),
    };

    if matched.role_id != incoming.role_id {
        return Err(atelier_provenance_mismatch_error());
    }

    if matched.patchset != incoming.patchset {
        return Err(atelier_provenance_mismatch_error());
    }

    let expected_contract_id = expected_contract_id(&incoming.role_id);
    match matched
        .contract_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(value) if value == expected_contract_id.as_str() => {}
        _ => return Err(atelier_provenance_mismatch_error()),
    }

    let suggested_job_uuid = match Uuid::parse_str(matched.source_job_id.trim()) {
        Ok(uuid) => uuid,
        Err(_) => return Err(atelier_provenance_mismatch_error()),
    };
    if suggested_job_uuid != source_job_uuid || suggested_job_uuid != job.job_id {
        return Err(atelier_provenance_mismatch_error());
    }

    let suggested_trace_uuid = match Uuid::parse_str(matched.source_trace_id.trim()) {
        Ok(uuid) => uuid,
        Err(_) => return Err(atelier_provenance_mismatch_error()),
    };
    if suggested_trace_uuid != job.trace_id {
        return Err(atelier_provenance_mismatch_error());
    }

    if matched.protocol_id != job.protocol_id {
        return Err(atelier_provenance_mismatch_error());
    }

    if matched.source_model_id.trim().is_empty() {
        return Err(atelier_provenance_mismatch_error());
    }

    Ok(VerifiedAppliedSuggestionV1 {
        role_id: incoming.role_id.clone(),
        contract_id: expected_contract_id,
        suggestion_id: incoming.suggestion_id.clone(),
        patchset: matched.patchset.clone(),
        protocol_id: job.protocol_id.clone(),
        source_job_id: source_job_uuid.to_string(),
        source_trace_id: job.trace_id.to_string(),
        source_model_id: matched.source_model_id.clone(),
    })
}

#[derive(Debug, Deserialize)]
struct AtelierApplyRequestV1 {
    pub doc_id: String,
    pub selection: SelectionRangeV1,
    pub suggestions_to_apply: Vec<AtelierSuggestionToApplyV1>,
}

#[derive(Debug, Deserialize)]
struct AtelierSuggestionToApplyV1 {
    pub role_id: String,
    pub suggestion_id: String,
    pub source_job_id: String,
    pub patchset: DocPatchsetV1,
}

#[derive(Debug, Deserialize)]
struct AtelierRoleSuggestionsJobOutputV1 {
    pub schema_version: String,
    pub doc_id: String,
    pub selection: SelectionRangeV1,
    pub by_role: Vec<AtelierRoleSuggestionsByRoleV1>,
}

#[derive(Debug, Deserialize)]
struct AtelierRoleSuggestionsByRoleV1 {
    pub role_id: String,
    pub suggestions: Vec<AtelierRoleSuggestionV1>,
}

#[derive(Debug, Deserialize)]
struct AtelierRoleSuggestionV1 {
    pub suggestion_id: String,
    pub role_id: String,
    #[serde(default)]
    pub contract_id: Option<String>,
    pub patchset: DocPatchsetV1,
    pub protocol_id: String,
    pub source_job_id: String,
    pub source_trace_id: String,
    pub source_model_id: String,
}

#[derive(Debug, Clone)]
struct VerifiedAppliedSuggestionV1 {
    pub role_id: String,
    pub contract_id: String,
    pub suggestion_id: String,
    pub patchset: DocPatchsetV1,
    pub protocol_id: String,
    pub source_job_id: String,
    pub source_trace_id: String,
    pub source_model_id: String,
}

#[derive(Debug, Deserialize)]
struct RolePackV1 {
    pub roles: Vec<RolePackRoleV1>,
}

#[derive(Debug, Deserialize)]
struct RolePackRoleV1 {
    pub role_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Serialize)]
struct AtelierRolesResponseV1 {
    pub roles: Vec<AtelierRoleSummaryV1>,
}

#[derive(Debug, Serialize)]
struct AtelierRoleSummaryV1 {
    pub role_id: String,
    pub display_name: String,
}

async fn list_atelier_roles(
    State(_state): State<AppState>,
) -> Result<Json<AtelierRolesResponseV1>, (StatusCode, Json<ErrorResponse>)> {
    let repo_root = crate::api::paths::repo_root().map_err(internal_error)?;
    let rolepack_path = repo_root
        .join("assets")
        .join("atelier_rolepack_digital_production_studio_v1.json");

    let raw = fs::read_to_string(&rolepack_path).map_err(internal_error)?;
    let parsed: RolePackV1 = serde_json::from_str(&raw).map_err(internal_error)?;

    let roles = parsed
        .roles
        .into_iter()
        .map(|role| AtelierRoleSummaryV1 {
            role_id: role.role_id.clone(),
            display_name: role.display_name.unwrap_or(role.role_id),
        })
        .collect();

    Ok(Json(AtelierRolesResponseV1 { roles }))
}

/// The job that a refused write names, if the login of the request may read it. The debug bundle of
/// a job collects every diagnostic that names it, so a job of anybody else must not be named. Without
/// a login nobody can tell, and the store would answer as the system.
async fn readable_job_id(state: &AppState, job_id: Uuid) -> Option<String> {
    crate::storage::surreal::current_record_user_scope()?;
    let job_id = job_id.to_string();
    state.storage.get_ai_job(&job_id).await.ok().map(|_| job_id)
}

async fn record_silent_edit_diagnostic(
    state: &AppState,
    headers: &HeaderMap,
    wsid_hint: Option<&str>,
    ctx_hint: Option<&WriteContext>,
    err: &StorageError,
    route_tag: &'static str,
) {
    if !is_silent_edit(err) {
        return;
    }

    let ctx_job_id = ctx_hint.and_then(|ctx| ctx.job_id);
    let header_job_id = parse_uuid(header_str(headers, HSK_HEADER_JOB_ID));
    let job_id = match ctx_job_id.or(header_job_id) {
        Some(named) => readable_job_id(state, named).await,
        None => None,
    };

    let ctx_workflow_id = ctx_hint.and_then(|ctx| ctx.workflow_id);
    let header_workflow_id = parse_uuid(header_str(headers, HSK_HEADER_WORKFLOW_ID));
    let workflow_id = ctx_workflow_id.or(header_workflow_id);

    let missing_context = ctx_hint.is_some_and(|ctx| {
        ctx.actor_kind == WriteActorKind::Ai && (ctx.job_id.is_none() || ctx.workflow_id.is_none())
    });

    let failure_mode_tag = if missing_context {
        "silent_edit:missing_context"
    } else {
        "silent_edit:context_invalid"
    };

    let message = if missing_context {
        "AI write rejected by StorageGuard: missing required job/workflow context."
    } else {
        "AI write rejected by StorageGuard: job/workflow context invalid."
    };

    let mut tags = vec![
        "hsk:guard".to_string(),
        "hsk:silent_edit".to_string(),
        failure_mode_tag.to_string(),
        format!("route:{}", route_tag),
    ];
    if let Some(workflow_id) = workflow_id {
        tags.push(format!("workflow_id:{}", workflow_id));
    }

    let input = DiagnosticInput {
        title: "No Silent Edits: StorageGuard blocked AI write".to_string(),
        message: message.to_string(),
        severity: DiagnosticSeverity::Error,
        source: DiagnosticSource::Engine,
        surface: DiagnosticSurface::System,
        tool: Some("storage_guard".to_string()),
        code: Some("HSK-403-SILENT-EDIT".to_string()),
        tags: Some(tags),
        wsid: wsid_hint.map(str::to_string),
        job_id,
        model_id: None,
        actor: None,
        capability_id: None,
        policy_decision_id: None,
        locations: None,
        evidence_refs: None,
        link_confidence: LinkConfidence::Unlinked,
        status: None,
        count: None,
        first_seen: None,
        last_seen: None,
        timestamp: None,
        updated_at: None,
    };

    let diagnostic = match input.into_diagnostic() {
        Ok(diagnostic) => diagnostic,
        Err(error) => {
            tracing::error!(
                target: "handshake_core",
                route = route_tag,
                error = %error,
                "failed to build silent-edit diagnostic"
            );
            return;
        }
    };

    if let Err(error) = state.diagnostics.record_diagnostic(diagnostic).await {
        tracing::error!(
            target: "handshake_core",
            route = route_tag,
            error = %error,
            "failed to record silent-edit diagnostic"
        );
    }
}

/// The job an AI names has to exist and to belong to the workflow it names. An unknown job and one
/// of another workflow get the same refusal; every other fault of the store keeps its own answer.
async fn require_ai_job(
    storage: &dyn crate::storage::Database,
    job_id: Uuid,
    workflow_id: Uuid,
) -> Result<(), StorageError> {
    match storage.get_ai_job(&job_id.to_string()).await {
        Ok(job) if job.workflow_run_id == Some(workflow_id) => Ok(()),
        Ok(_) | Err(StorageError::NotFound(_)) => Err(StorageError::Guard("HSK-403-SILENT-EDIT")),
        Err(error) => Err(error),
    }
}

async fn write_context_from_headers(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<WriteContext, StorageError> {
    let actor_kind = parse_actor_kind(header_str(headers, HSK_HEADER_ACTOR_KIND))?;
    let actor_id = header_str(headers, HSK_HEADER_ACTOR_ID).map(ToOwned::to_owned);

    match actor_kind {
        WriteActorKind::Human => Ok(WriteContext::human(actor_id)),
        WriteActorKind::System => Ok(WriteContext::system(actor_id)),
        WriteActorKind::Ai => {
            let job_id = parse_uuid(header_str(headers, HSK_HEADER_JOB_ID));
            let workflow_id = parse_uuid(header_str(headers, HSK_HEADER_WORKFLOW_ID));

            let (job_id, workflow_id) = match (job_id, workflow_id) {
                (Some(job_id), Some(workflow_id)) => (job_id, workflow_id),
                (job_id, workflow_id) => {
                    return Ok(WriteContext::ai(actor_id, job_id, workflow_id));
                }
            };

            require_ai_job(state.storage.as_ref(), job_id, workflow_id).await?;
            Ok(WriteContext::ai(actor_id, Some(job_id), Some(workflow_id)))
        }
    }
}

fn offset_to_line_col(text: &str, offset: usize) -> Result<(usize, usize), StorageError> {
    if offset > text.len() || !text.is_char_boundary(offset) {
        return Err(StorageError::Validation("invalid_selection_offset"));
    }

    let prefix = &text[..offset];
    let mut line = 1usize;
    let mut last_newline = None;
    for (idx, ch) in prefix.char_indices() {
        if ch == '\n' {
            line += 1;
            last_newline = Some(idx);
        }
    }

    let col_start = match last_newline {
        Some(idx) => idx + 1,
        None => 0,
    };
    let col = text[col_start..offset].chars().count() + 1;
    Ok((line, col))
}

async fn record_atelier_scope_violation_diagnostic(
    state: &AppState,
    doc: &crate::storage::Document,
    job_id: Option<String>,
    message: &str,
) {
    let input = DiagnosticInput {
        title: "Atelier selection scope violation".to_string(),
        message: message.to_string(),
        severity: DiagnosticSeverity::Error,
        source: DiagnosticSource::Engine,
        surface: DiagnosticSurface::System,
        tool: Some("atelier_scope".to_string()),
        code: Some("ATELIER-LENS-VAL-SCOPE-001".to_string()),
        tags: Some(vec!["hsk:atelier".to_string(), "hsk:scope".to_string()]),
        wsid: Some(doc.workspace_id.clone()),
        job_id,
        model_id: None,
        actor: None,
        capability_id: None,
        policy_decision_id: None,
        locations: None,
        evidence_refs: None,
        link_confidence: LinkConfidence::Unlinked,
        status: None,
        count: None,
        first_seen: None,
        last_seen: None,
        timestamp: None,
        updated_at: None,
    };

    let diagnostic = match input.into_diagnostic() {
        Ok(diagnostic) => diagnostic,
        Err(error) => {
            tracing::error!(target: "handshake_core", error = %error, "failed to build atelier scope diagnostic");
            return;
        }
    };

    if let Err(error) = state.diagnostics.record_diagnostic(diagnostic).await {
        tracing::error!(target: "handshake_core", error = %error, "failed to record atelier scope diagnostic");
    }
}

fn protected_workspace_denial() -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: "HSK-403-PROTECTED-RESOURCE",
        }),
    )
}

/// Says whether a store error is a refusal, and names its cause without the text of the error.
/// That text can hold record ids or stored values, so it goes neither to the caller nor to the log.
pub(crate) fn workspace_store_cause(
    error: &crate::storage::surreal::resource_authority::ResourceAuthorityError,
) -> (bool, &'static str) {
    use crate::storage::surreal::resource_authority::ResourceAuthorityError;
    use crate::storage::surreal::SurrealStorageError;
    match error {
        ResourceAuthorityError::Denied { .. } => (true, "denied"),
        ResourceAuthorityError::InvalidInput(_) => (true, "authority_input_refused"),
        ResourceAuthorityError::Entropy(_) => (false, "entropy"),
        ResourceAuthorityError::Storage(error) => match error {
            SurrealStorageError::Database(error)
            | SurrealStorageError::TransactionCommit(error)
            | SurrealStorageError::TransactionCancel(error) => (
                error.is_thrown() || super::authority::is_login_refusal(error),
                error.kind_str(),
            ),
            SurrealStorageError::TransactionAuthorityRequired => (true, "authority_required"),
            // The creation worker reports every failure this way, a refused grant included, so it
            // has to stay a refusal. Its own log line names the phase and the class.
            SurrealStorageError::TransactionSettlementPending { .. } => {
                (true, "settlement_pending")
            }
            SurrealStorageError::Closed => (false, "storage_closed"),
            SurrealStorageError::StatementTimeout { .. } => (false, "statement_timeout"),
            SurrealStorageError::StatementBudgetExhausted { .. } => (false, "budget_exhausted"),
            SurrealStorageError::InvalidWorkspaceRecord { .. } => {
                (false, "invalid_workspace_record")
            }
            _ => (false, "storage_error"),
        },
    }
}

pub(crate) fn is_not_found(error: &crate::storage::surreal::resource_authority::ResourceAuthorityError) -> bool {
    use crate::storage::surreal::{resource_authority::ResourceAuthorityError, SurrealStorageError};
    matches!(error, ResourceAuthorityError::Storage(SurrealStorageError::Database(error)) if error.is_not_found())
}

/// Answer for a caller whose login is proven: a refusal stays the constant denial, a fault of the
/// store is a 500. The native app ends its login on a 403, so a fault must not look like one.
fn workspace_store_error(
    operation: &'static str,
    error: &crate::storage::surreal::resource_authority::ResourceAuthorityError,
) -> (StatusCode, Json<ErrorResponse>) {
    let (refused, cause) = workspace_store_cause(error);
    if refused {
        tracing::warn!(target: "handshake_core", route = "/workspaces", operation, cause, "workspace request refused by the store");
        return protected_workspace_denial();
    }
    tracing::error!(target: "handshake_core", route = "/workspaces", operation, cause, "workspace store failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse { error: "db_error" }),
    )
}

/// The author that a creation names. A missing mark is a human; an unknown one is accepted as before and
/// is one too. The store replaces the actor id by the one of the login.
fn creation_context(headers: &HeaderMap) -> WriteContext {
    let actor_id = header_str(headers, HSK_HEADER_ACTOR_ID).map(ToOwned::to_owned);
    match parse_actor_kind(header_str(headers, HSK_HEADER_ACTOR_KIND)) {
        Ok(WriteActorKind::Ai) => WriteContext::ai(
            actor_id,
            parse_uuid(header_str(headers, HSK_HEADER_JOB_ID)),
            parse_uuid(header_str(headers, HSK_HEADER_WORKFLOW_ID)),
        ),
        Ok(WriteActorKind::System) => WriteContext::system(actor_id),
        Ok(WriteActorKind::Human) | Err(_) => WriteContext::human(actor_id),
    }
}

/// A creation by an AI has to name its job and its workflow. The job is read as the record user of
/// the proven login, never as the system: the store then shows only jobs of workspaces which this
/// login may read, so a job of anybody else is answered like an unknown one.
async fn require_ai_creation_job(
    state: &crate::AccountBootstrapState,
    credentials: &crate::api::authority::AuthenticatedLocalSession,
    context: &WriteContext,
) -> Result<(), StorageError> {
    let (Some(job_id), Some(workflow_id)) = (context.job_id, context.workflow_id) else {
        return Err(StorageError::Guard("HSK-403-SILENT-EDIT"));
    };
    state
        .surreal
        .with_record_user_scope(
            creation_login_scope(credentials),
            require_ai_job(state.storage.as_ref(), job_id, workflow_id),
        )
        .await
}

/// The scope of a proven login while the workspace it wants to create does not exist yet.
fn creation_login_scope(
    credentials: &crate::api::authority::AuthenticatedLocalSession,
) -> crate::storage::surreal::resource_authority::RecordUserScope {
    use crate::storage::surreal::resource_authority::{RecordUserScope, ResourceAction};
    RecordUserScope {
        grant_id: None,
        workspace_id: None,
        resource_id: credentials.context.identity.account_id.clone(),
        session_id: credentials.context.session_id.clone(),
        session_token: credentials.session_token.clone(),
        channel_binding_hash: Some(credentials.channel_binding_hash.clone()),
        capability_id: "fs.read".to_owned(),
        action: ResourceAction::Read,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceCreationInput {
    name: String,
    #[serde(
        default,
        deserialize_with = "super::authority::diagnostics_read_intent"
    )]
    diagnostics_read: Option<Uuid>,
}

impl From<CreateWorkspaceRequest> for CreationObject<WorkspaceCreationInput> {
    fn from(request: CreateWorkspaceRequest) -> Self {
        Self(WorkspaceCreationInput {
            name: request.name,
            diagnostics_read: None,
        })
    }
}

async fn create_workspace<T: Into<CreationObject<WorkspaceCreationInput>> + Send>(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<T>,
) -> Result<(StatusCode, Json<WorkspaceResponse>), (StatusCode, Json<ErrorResponse>)> {
    let created = create_workspace_bootstrap(
        State(crate::AccountBootstrapState::from(&state)),
        headers.clone(),
        Json(payload.into()),
    )
    .await;
    // Only this route has the store of the diagnostics; the account route can only log.
    if matches!(&created, Err((_, Json(body))) if body.error == "HSK-403-SILENT-EDIT") {
        let context = creation_context(&headers);
        let refusal = StorageError::Guard("HSK-403-SILENT-EDIT");
        let record = record_silent_edit_diagnostic(&state, &headers, None, Some(&context), &refusal, "/workspaces");
        // The refusal proves the login of this request; under it the diagnostic belongs to the person.
        match crate::api::authority::authenticated_session_credentials(&state, &headers).await {
            Ok(login) => state.surreal.with_record_user_scope(creation_login_scope(&login), record).await,
            // The login ended since. The diagnostic is kept, but without an owner.
            Err(_) => record.await,
        }
    }
    created
}

async fn create_workspace_bootstrap(
    State(state): State<crate::AccountBootstrapState>,
    headers: HeaderMap,
    Json(CreationObject(payload)): Json<CreationObject<WorkspaceCreationInput>>,
) -> Result<(StatusCode, Json<WorkspaceResponse>), (StatusCode, Json<ErrorResponse>)> {
    let started = Instant::now();
    tracing::info!(target: "handshake_core", route = "/workspaces", "workspace create request entered");
    let credentials = crate::api::authority::authenticated_session_credentials_bootstrap(&state, &headers)
        .await
        .map_err(|error| {
            tracing::warn!(
                target: "handshake_core",
                route = "/workspaces",
                elapsed_ms = started.elapsed().as_millis(),
                "workspace create session authentication denied"
            );
            let _ = error;
            protected_workspace_denial()
        })?;
    tracing::info!(
        target: "handshake_core",
        route = "/workspaces",
        elapsed_ms = started.elapsed().as_millis(),
        "workspace create session authentication completed"
    );
    let author = creation_context(&headers);
    if author.actor_kind == WriteActorKind::Ai {
        if let Err(error) = require_ai_creation_job(&state, &credentials, &author).await {
            if is_silent_edit(&error) {
                tracing::warn!(target: "handshake_core", route = "/workspaces", code = "HSK-403-SILENT-EDIT",
                    "workspace creation by an AI without a valid job and workflow refused");
            }
            return Err(map_storage_error(error));
        }
    }
    // The ordinary creation stores a name of blanks; the one with diagnostics refuses it as a denial.
    if payload.name.is_empty() || (payload.diagnostics_read.is_some() && payload.name.trim().is_empty()) {
        return Err(bad_request_error());
    }
    let workspace = if let Some(request_id) = payload.diagnostics_read {
        state
            .surreal
            .create_diagnostics_workspace(
                &credentials.context,
                credentials.session_token,
                credentials.channel_binding_hash,
                NewWorkspace { name: payload.name },
                &author,
                request_id,
                &state.capability_registry,
            )
            .await
            .map_err(|error| workspace_store_error("create_with_diagnostics", &error))?
    } else {
        let scope = crate::storage::surreal::resource_authority::RecordUserScope {
            workspace_id: Some(uuid::Uuid::now_v7().to_string()),
            resource_id: uuid::Uuid::now_v7().to_string(),
            session_id: credentials.context.session_id.clone(),
            session_token: credentials.session_token,
            channel_binding_hash: Some(credentials.channel_binding_hash),
            capability_id: "fs.write".to_owned(),
            action: crate::storage::surreal::resource_authority::ResourceAction::Create,
            grant_id: None,
        };

        state
            .surreal
            .create_account_workspace_by(
                &credentials.context,
                &scope,
                NewWorkspace { name: payload.name },
                &author,
            )
            .await
            .map_err(|error| {
                tracing::warn!(
                    target: "handshake_core",
                    route = "/workspaces",
                    elapsed_ms = started.elapsed().as_millis(),
                    "workspace create atomic transaction failed"
                );
                workspace_store_error("create", &error)
            })?
    };
    tracing::info!(
        target: "handshake_core",
        route = "/workspaces",
        elapsed_ms = started.elapsed().as_millis(),
        "workspace create atomic transaction completed"
    );
    Ok((
        StatusCode::CREATED,
        Json(WorkspaceResponse {
            id: workspace.id,
            name: workspace.name,
            created_at: workspace.created_at,
            updated_at: workspace.updated_at,
        }),
    ))
}

async fn list_workspaces(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<WorkspaceResponse>>, (StatusCode, Json<ErrorResponse>)> {
    list_workspaces_bootstrap(State(crate::AccountBootstrapState::from(&state)), headers).await
}

async fn list_workspaces_bootstrap(
    State(state): State<crate::AccountBootstrapState>,
    headers: HeaderMap,
) -> Result<Json<Vec<WorkspaceResponse>>, (StatusCode, Json<ErrorResponse>)> {
    crate::api::authority::authenticated_session_bootstrap(&state, &headers)
        .await
        .map_err(|_| protected_workspace_denial())?;
    let channel = crate::api::stage::capture_channel_binding(&headers)
        .map_err(|_| protected_workspace_denial())?;
    let token = headers
        .get("x-hsk-session-token")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(protected_workspace_denial)?;
    let rows = match state.surreal.list_account_workspaces(token, &channel.binding_hash).await {
        Ok(rows) => rows,
        Err(error) => {
            // A login that ended after the check above is "not found" at the store's sign-in, and so
            // is a missing table. Only a second look at the login tells them apart.
            if is_not_found(&error)
                && crate::api::authority::login_is_over(&state.surreal, token, &channel.binding_hash).await
            {
                return Err(protected_workspace_denial());
            }
            return Err(workspace_store_error("list", &error));
        }
    };
    Ok(Json(
        rows.into_iter()
            .map(|row| WorkspaceResponse {
                id: row.id,
                name: row.name,
                created_at: row.created_at,
                updated_at: row.updated_at,
            })
            .collect(),
    ))
}

/// `policy_decision_id` prefix of the one Flight Recorder audit event a workspace delete emits.
pub(crate) const WORKSPACE_DELETE_AUDIT_PREFIX: &str = "workspace-delete:";

async fn delete_workspace(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    let authority = crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.write",
        ResourceKind::Workspace,
        &workspace_id,
        ResourceAction::Delete,
    )
    .await
    .map_err(|_| protected_workspace_denial())?;
    state
        .surreal
        .delete_account_workspace(&authority.record_user_scope, &workspace_id)
        .await
        .map_err(|_| protected_workspace_denial())?;

    if let Err(error) = state
        .flight_recorder
        .delete_workspace_events(&workspace_id)
        .await
    {
        // The durable delete is already committed. Keep DELETE idempotent/successful and leave an
        // attributable recovery log instead of returning a false 500 after the workspace is gone.
        tracing::error!(target: "handshake_core", %workspace_id, %error, "workspace deleted but Flight Recorder workspace purge failed");
    }

    // Operator decision 2026-09-22 (MT-109 C1-FDELETE): an owner-authorized workspace delete
    // cascades to its rich documents, their version history and its Canvas boards, and is recorded
    // as one auditable capability decision. Written AFTER the workspace purge so it survives it.
    let audit = FlightRecorderEvent::new(
        FlightRecorderEventType::CapabilityAction,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "capability_id": "fs.write",
            "actor_id": authority.actor_id,
            "job_id": null,
            "decision_outcome": "allow",
        }),
    )
    .with_actor_id(authority.actor_id.clone())
    .with_capability_id("fs.write")
    .with_policy_decision_id(format!("{WORKSPACE_DELETE_AUDIT_PREFIX}{workspace_id}"))
    .with_wsids(vec![workspace_id.clone()]);
    if let Err(error) = state.flight_recorder.record_event(audit).await {
        // The durable delete is committed; keep DELETE idempotent and log the audit gap loudly.
        tracing::error!(target: "handshake_core", %workspace_id, %error, "workspace deleted but delete audit event failed");
    }

    tracing::info!(target: "handshake_core", route = "/workspaces/:workspace_id", status = "deleted", workspace_id = %workspace_id, "workspace deleted");

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize)]
struct WorkbenchLayoutResponse {
    workspace_id: String,
    layout_state: Option<Value>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
    event_ledger_event_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SaveWorkbenchLayoutRequest {
    layout_state: Value,
}

/// Which layout a GET asks for. Without this header it is the shared layout of the web workbench.
const LAYOUT_SCHEMA_HEADER: &str = "x-hsk-layout-schema";

/// Reads (`layout` is `None`) or stores the native window layout of the calling person. The middleware has
/// checked the right to the workspace; the record belongs to the account, so it is touched as the account.
async fn native_worksurface_layout(
    state: &AppState,
    caller: &crate::api::authority::AuthorizedResourceContext,
    headers: &HeaderMap,
    workspace_id: String,
    layout: Option<Value>,
) -> Result<Json<WorkbenchLayoutResponse>, (StatusCode, Json<ErrorResponse>)> {
    use crate::preferences::{
        native_worksurface_layout_entry, native_worksurface_layout_scope, PreferenceSource,
    };
    use crate::storage::surreal::resource_authority::ResourceAction;
    if layout.as_ref().is_some_and(|layout| layout["project_id"] != workspace_id.as_str()) {
        return Err(bad_request_error());
    }
    let (capability, action) = match layout {
        Some(_) => ("fs.write", ResourceAction::Update),
        None => ("fs.read", ResourceAction::Read),
    };
    let account = crate::api::authority::authorize_account_session(state, headers, capability, action)
        .await
        .map_err(|(status, _)| {
            if status == StatusCode::FORBIDDEN {
                protected_workspace_denial()
            } else {
                (status, Json(ErrorResponse { error: "store_unavailable" }))
            }
        })?;
    let entry = native_worksurface_layout_entry();
    let scope = native_worksurface_layout_scope(&workspace_id, &caller.principal_id);
    let record = account
        .run(state, async {
            match layout {
                Some(layout) => state
                    .surreal
                    .preference_set(&scope, &entry, layout, PreferenceSource::Operator, &account.actor_id)
                    .await
                    .map(|(record, _)| record),
                None => state.surreal.preference_get(&scope, &entry).await,
            }
        })
        .await
        .map_err(|error| match error {
            StorageError::Guard("HSK-403-PROTECTED-RESOURCE") => protected_workspace_denial(),
            error => map_storage_error(error),
        })?;
    let stored = record.revision > 0;
    Ok(Json(WorkbenchLayoutResponse {
        workspace_id,
        layout_state: stored.then_some(record.value),
        updated_at: None,
        event_ledger_event_id: stored.then_some(record.event_ledger_event_id),
    }))
}

async fn get_workbench_layout(
    State(state): State<AppState>,
    Extension(caller): Extension<crate::api::authority::AuthorizedResourceContext>,
    headers: HeaderMap,
    Path(workspace_id): Path<String>,
) -> Result<Json<WorkbenchLayoutResponse>, (StatusCode, Json<ErrorResponse>)> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    if headers.get(LAYOUT_SCHEMA_HEADER).is_some_and(|schema| {
        schema.as_bytes() == crate::preferences::NATIVE_WORKSURFACE_LAYOUT_SCHEMA_ID.as_bytes()
    }) {
        return native_worksurface_layout(&state, &caller, &headers, workspace_id, None).await;
    }
    let record = state
        .storage
        .get_workbench_layout_state(&workspace_id)
        .await
        .map_err(map_storage_error)?;

    Ok(Json(match record {
        Some(record) => WorkbenchLayoutResponse {
            workspace_id: record.workspace_id,
            layout_state: Some(record.layout_state),
            updated_at: Some(record.updated_at),
            event_ledger_event_id: Some(record.event_ledger_event_id),
        },
        None => WorkbenchLayoutResponse {
            workspace_id,
            layout_state: None,
            updated_at: None,
            event_ledger_event_id: None,
        },
    }))
}

async fn save_workbench_layout(
    State(state): State<AppState>,
    Extension(caller): Extension<crate::api::authority::AuthorizedResourceContext>,
    headers: HeaderMap,
    Path(workspace_id): Path<String>,
    Json(payload): Json<SaveWorkbenchLayoutRequest>,
) -> Result<Json<WorkbenchLayoutResponse>, (StatusCode, Json<ErrorResponse>)> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    if payload.layout_state["schema_id"] == crate::preferences::NATIVE_WORKSURFACE_LAYOUT_SCHEMA_ID {
        let layout = Some(payload.layout_state);
        return native_worksurface_layout(&state, &caller, &headers, workspace_id, layout).await;
    }
    let record = state
        .storage
        .save_workbench_layout_state(
            &workspace_id,
            WorkbenchLayoutStateInput {
                layout_state: payload.layout_state,
            },
        )
        .await
        .map_err(|err| match err {
            // The app saves its layout by itself, so nobody sees a refusal that names no reason.
            StorageError::Validation(reason) if reason.starts_with("workbench layout_state ") => {
                tracing::warn!(target: "handshake_core", route = "/workspaces/:workspace_id/workbench/layout", status = "refused", workspace_id = %workspace_id, reason, "workbench layout refused");
                (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: reason }))
            }
            err => map_storage_error(err),
        })?;

    Ok(Json(WorkbenchLayoutResponse {
        workspace_id: record.workspace_id,
        layout_state: Some(record.layout_state),
        updated_at: Some(record.updated_at),
        event_ledger_event_id: Some(record.event_ledger_event_id),
    }))
}

#[derive(Debug, Serialize)]
struct WorkspaceSettingsResponse {
    workspace_id: String,
    settings_state: Option<Value>,
    generation: i64,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
    event_ledger_event_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SaveWorkspaceSettingsRequest {
    settings_state: Value,
    #[serde(default)]
    expected_generation: Option<i64>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

fn workspace_settings_scope(
    authority: &crate::api::authority::AuthorizedResourceContext,
    workspace_id: &str,
) -> Result<crate::swarm_orchestration::resource_scope::ResourceScope, (StatusCode, Json<ErrorResponse>)> {
    use crate::swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId, ResourceScope,
        WorkspaceScopeRef,
    };
    if authority.record_user_scope.workspace_id.as_deref() != Some(workspace_id) {
        return Err(protected_workspace_denial());
    }
    let scope = (|| {
        Some(ResourceScope::new(
            OwnerAccountId::from_uuid(Uuid::parse_str(&authority.account_id).ok()?),
            ActorPrincipalId::from_uuid(Uuid::parse_str(&authority.principal_id).ok()?),
        )
        .with_session(AuthenticatedSessionRef::from_uuid(
            Uuid::parse_str(&authority.session_id).ok()?,
        ))
        .with_access_space(AccessSpaceRef::from_uuid(
            Uuid::parse_str(&authority.access_space_id).ok()?,
        ))
        .with_workspace(WorkspaceScopeRef::new(workspace_id).ok()?))
    })();
    scope.ok_or_else(protected_workspace_denial)
}

fn map_workspace_settings_error(
    error: SurrealWorkspaceSettingsError,
) -> (StatusCode, Json<ErrorResponse>) {
    match error {
        SurrealWorkspaceSettingsError::IncompleteScope
        | SurrealWorkspaceSettingsError::WorkspaceScopeMismatch => protected_workspace_denial(),
        SurrealWorkspaceSettingsError::Validation(_) => bad_request_error(),
        SurrealWorkspaceSettingsError::StaleGeneration { .. } => (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: "workspace_settings_stale_generation",
            }),
        ),
        SurrealWorkspaceSettingsError::IdempotencyConflict => (
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: "workspace_settings_idempotency_conflict",
            }),
        ),
        error => internal_error(error),
    }
}

/// Run limits hold models back: every login reads them, only the person at this computer changes them.
/// An absent and a `null` key are both "no limit".
fn changes_run_limits(stored: Option<&Value>, sent: &Value) -> bool {
    use crate::swarm_orchestration::ids::PersonRunLimits as Limits;
    fn limit<'a>(state: Option<&'a Value>, key: &str) -> Option<&'a Value> {
        state?.get("settings")?.get(key).filter(|value| !value.is_null())
    }
    [
        Limits::MAX_CONCURRENT_KEY,
        Limits::MAX_MEMORY_BYTES_KEY,
        Limits::MAX_TOKENS_KEY,
        Limits::MAX_COST_MICROS_KEY,
        Limits::MAX_LIFETIME_SPAWNS_KEY,
        Limits::MAX_COLD_STARTS_KEY,
        Limits::MAX_WORK_UNITS_KEY,
        // How many actions of models one frame of the app takes; only the app reads it.
        "swarm_max_actions_per_frame",
    ]
    .into_iter()
    .any(|key| limit(stored, key) != limit(Some(sent), key))
}

async fn get_workspace_settings(
    State(state): State<AppState>,
    Extension(authority): Extension<crate::api::authority::AuthorizedResourceContext>,
    Path(workspace_id): Path<String>,
) -> Result<Json<WorkspaceSettingsResponse>, (StatusCode, Json<ErrorResponse>)> {
    let scope = workspace_settings_scope(&authority, &workspace_id)?;
    ensure_workspace_exists(&state, &workspace_id).await?;
    let record = SurrealWorkspaceSettingsStore::new(state.surreal.clone())
        .get(&scope, &workspace_id)
        .await
        .map_err(map_workspace_settings_error)?;

    Ok(Json(match record {
        Some(record) => WorkspaceSettingsResponse {
            workspace_id: record.workspace_id,
            settings_state: Some(record.settings_state),
            generation: record.generation,
            updated_at: Some(record.updated_at),
            event_ledger_event_id: Some(record.event_ledger_event_id),
        },
        None => WorkspaceSettingsResponse {
            workspace_id,
            settings_state: None,
            generation: 0,
            updated_at: None,
            event_ledger_event_id: None,
        },
    }))
}

async fn save_workspace_settings(
    State(state): State<AppState>,
    Extension(authority): Extension<crate::api::authority::AuthorizedResourceContext>,
    Path(workspace_id): Path<String>,
    Json(payload): Json<SaveWorkspaceSettingsRequest>,
) -> Result<Json<WorkspaceSettingsResponse>, (StatusCode, Json<ErrorResponse>)> {
    let scope = workspace_settings_scope(&authority, &workspace_id)?;
    ensure_workspace_exists(&state, &workspace_id).await?;
    let store = SurrealWorkspaceSettingsStore::new(state.surreal.clone());
    let expected_generation = if authority.actor_kind == "operator" {
        match payload.expected_generation {
            Some(generation) => generation,
            None => store
                .get(&scope, &workspace_id)
                .await
                .map_err(map_workspace_settings_error)?
                .map_or(0, |record| record.generation),
        }
    } else {
        let stored = store
            .get(&scope, &workspace_id)
            .await
            .map_err(map_workspace_settings_error)?;
        if changes_run_limits(stored.as_ref().map(|record| &record.settings_state), &payload.settings_state) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(ErrorResponse {
                    error: "Only the person at this computer changes the run limits.",
                }),
            ));
        }
        // The write is tied to the settings that were just compared: a change in between is a conflict.
        let generation = stored.map_or(0, |record| record.generation);
        if payload.expected_generation.is_some_and(|expected| expected != generation) {
            return Err((
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    error: "workspace_settings_stale_generation",
                }),
            ));
        }
        generation
    };
    let record = store
        .save(
            &scope,
            &workspace_id,
            SurrealWorkspaceSettingsWrite {
                settings_state: payload.settings_state,
                expected_generation: Some(expected_generation),
                idempotency_key: payload.idempotency_key.unwrap_or_else(|| Uuid::new_v4().to_string()),
            },
        )
        .await
        .map_err(map_workspace_settings_error)?;

    Ok(Json(WorkspaceSettingsResponse {
        workspace_id: record.workspace_id,
        settings_state: Some(record.settings_state),
        generation: record.generation,
        updated_at: Some(record.updated_at),
        event_ledger_event_id: Some(record.event_ledger_event_id),
    }))
}

#[derive(Debug, Serialize)]
struct WorkspaceSearchBookmarksResponse {
    workspace_id: String,
    bookmark_state: Option<Value>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
    event_ledger_event_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SaveWorkspaceSearchBookmarksRequest {
    bookmark_state: Value,
}

async fn get_workspace_search_bookmarks(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
) -> Result<Json<WorkspaceSearchBookmarksResponse>, (StatusCode, Json<ErrorResponse>)> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    let record = state
        .storage
        .get_workspace_search_bookmark_state(&workspace_id)
        .await
        .map_err(map_storage_error)?;

    Ok(Json(match record {
        Some(record) => WorkspaceSearchBookmarksResponse {
            workspace_id: record.workspace_id,
            bookmark_state: Some(record.bookmark_state),
            updated_at: Some(record.updated_at),
            event_ledger_event_id: Some(record.event_ledger_event_id),
        },
        None => WorkspaceSearchBookmarksResponse {
            workspace_id,
            bookmark_state: None,
            updated_at: None,
            event_ledger_event_id: None,
        },
    }))
}

async fn save_workspace_search_bookmarks(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Json(payload): Json<SaveWorkspaceSearchBookmarksRequest>,
) -> Result<Json<WorkspaceSearchBookmarksResponse>, (StatusCode, Json<ErrorResponse>)> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    let record = state
        .storage
        .save_workspace_search_bookmark_state(
            &workspace_id,
            WorkspaceSearchBookmarkStateInput {
                bookmark_state: payload.bookmark_state,
            },
        )
        .await
        .map_err(map_storage_error)?;

    Ok(Json(WorkspaceSearchBookmarksResponse {
        workspace_id: record.workspace_id,
        bookmark_state: Some(record.bookmark_state),
        updated_at: Some(record.updated_at),
        event_ledger_event_id: Some(record.event_ledger_event_id),
    }))
}

async fn get_document(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
) -> Result<Json<DocumentWithBlocksResponse>, (StatusCode, Json<ErrorResponse>)> {
    let document = state
        .storage
        .get_document(&document_id)
        .await
        .map_err(map_storage_error)?;

    let blocks = state
        .storage
        .get_blocks(&document_id)
        .await
        .map_err(map_storage_error)?;

    tracing::info!(target: "handshake_core", route = "/documents/:document_id", status = "ok", document_id = %document.id, "get document");

    let blocks: Vec<BlockResponse> = blocks.into_iter().map(block_to_response).collect();

    Ok(Json(DocumentWithBlocksResponse {
        id: document.id,
        workspace_id: document.workspace_id,
        title: document.title,
        created_at: document.created_at,
        updated_at: document.updated_at,
        blocks,
    }))
}

async fn delete_document(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<ErrorResponse>)> {
    let ctx = match write_context_from_headers(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(err) => {
            record_silent_edit_diagnostic(
                &state,
                &headers,
                None,
                None,
                &err,
                "/documents/:document_id",
            )
            .await;
            return Err(map_storage_error(err));
        }
    };

    if let Err(err) = state.storage.delete_document(&ctx, &document_id).await {
        record_silent_edit_diagnostic(
            &state,
            &headers,
            None,
            Some(&ctx),
            &err,
            "/documents/:document_id",
        )
        .await;
        return Err(map_storage_error(err));
    }

    tracing::info!(target: "handshake_core", route = "/documents/:document_id", status = "deleted", document_id = %document_id, "document deleted");

    Ok(StatusCode::NO_CONTENT)
}

async fn replace_blocks(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<UpsertBlocksRequest>,
) -> Result<Json<Vec<BlockResponse>>, (StatusCode, Json<ErrorResponse>)> {
    // Ensure document exists first to provide 404 instead of recreating.
    let doc = state
        .storage
        .get_document(&document_id)
        .await
        .map_err(map_storage_error)?;

    let ctx = match write_context_from_headers(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(err) => {
            record_silent_edit_diagnostic(
                &state,
                &headers,
                Some(&doc.workspace_id),
                None,
                &err,
                "/documents/:document_id/blocks",
            )
            .await;
            return Err(map_storage_error(err));
        }
    };

    let incoming_blocks: Vec<NewBlock> = payload
        .blocks
        .into_iter()
        .map(|incoming| NewBlock {
            id: incoming.id,
            document_id: document_id.clone(),
            kind: incoming.kind,
            sequence: incoming.sequence,
            raw_content: incoming.raw_content.clone(),
            display_content: incoming.display_content,
            derived_content: incoming.derived_content,
            sensitivity: None,
            exportable: None,
        })
        .collect();

    let result_blocks = match state
        .storage
        .replace_blocks(&ctx, &document_id, incoming_blocks)
        .await
    {
        Ok(blocks) => blocks,
        Err(err) => {
            record_silent_edit_diagnostic(
                &state,
                &headers,
                Some(&doc.workspace_id),
                Some(&ctx),
                &err,
                "/documents/:document_id/blocks",
            )
            .await;
            return Err(map_storage_error(err));
        }
    };

    tracing::info!(target: "handshake_core", route = "/documents/:document_id/blocks", status = "ok", document_id = %document_id, blocks = result_blocks.len(), "replace blocks");

    Ok(Json(
        result_blocks.into_iter().map(block_to_response).collect(),
    ))
}

async fn apply_atelier_patchsets(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<AtelierApplyRequestV1>,
) -> Result<Json<Vec<BlockResponse>>, (StatusCode, Json<ErrorResponse>)> {
    let doc = state
        .storage
        .get_document(&document_id)
        .await
        .map_err(map_storage_error)?;

    if payload.doc_id != document_id {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "bad_request",
            }),
        ));
    }

    let ctx = match write_context_from_headers(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(err) => {
            record_silent_edit_diagnostic(
                &state,
                &headers,
                Some(&doc.workspace_id),
                None,
                &err,
                "/documents/:document_id/atelier/apply",
            )
            .await;
            return Err(map_storage_error(err));
        }
    };

    let blocks = state
        .storage
        .get_blocks(&document_id)
        .await
        .map_err(map_storage_error)?;

    let mut sorted_blocks = blocks;
    sorted_blocks.sort_by_key(|b| b.sequence);

    let doc_text_before = sorted_blocks
        .iter()
        .map(|b| b.raw_content.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    if payload.suggestions_to_apply.is_empty() {
        return Err(bad_request_error());
    }

    let mut verified_suggestions: Vec<VerifiedAppliedSuggestionV1> =
        Vec::with_capacity(payload.suggestions_to_apply.len());
    for incoming in payload.suggestions_to_apply.iter() {
        let verified = verify_atelier_applied_suggestion_v1(
            &state,
            document_id.as_str(),
            &payload.selection,
            incoming,
        )
        .await?;
        verified_suggestions.push(verified);
    }

    let patchsets: Vec<DocPatchsetV1> = verified_suggestions
        .iter()
        .map(|s| s.patchset.clone())
        .collect();

    let doc_text_after = match apply_selection_bounded_patchsets(
        &doc_text_before,
        &payload.selection,
        patchsets.as_slice(),
    ) {
        Ok(value) => value,
        Err(err) => {
            let message = err.to_string();
            match err {
                AtelierScopeError::ScopeViolation(_) => {
                    let job_id_hint = payload
                        .suggestions_to_apply
                        .first()
                        .map(|s| s.source_job_id.trim().to_string());
                    record_atelier_scope_violation_diagnostic(&state, &doc, job_id_hint, &message)
                        .await;
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(ErrorResponse {
                            error: "ATELIER-LENS-VAL-SCOPE-001",
                        }),
                    ));
                }
                AtelierScopeError::HashMismatch(_) => return Err(atelier_stale_selection_error()),
                AtelierScopeError::InvalidSelection(_) | AtelierScopeError::InvalidPatchset(_) => {
                    return Err(bad_request_error());
                }
            }
        }
    };

    let next_texts: Vec<&str> = doc_text_after.split('\n').collect();
    let mut incoming_blocks: Vec<NewBlock> = Vec::with_capacity(next_texts.len());
    for (idx, text) in next_texts.iter().enumerate() {
        let existing = sorted_blocks.get(idx);
        incoming_blocks.push(NewBlock {
            id: existing.map(|b| b.id.to_string()),
            document_id: document_id.clone(),
            kind: existing
                .map(|b| b.kind.clone())
                .unwrap_or_else(|| "paragraph".to_string()),
            sequence: idx as i64,
            raw_content: (*text).to_string(),
            display_content: Some((*text).to_string()),
            derived_content: None,
            sensitivity: None,
            exportable: None,
        });
    }

    let result_blocks = match state
        .storage
        .replace_blocks(&ctx, &document_id, incoming_blocks)
        .await
    {
        Ok(blocks) => blocks,
        Err(err) => {
            record_silent_edit_diagnostic(
                &state,
                &headers,
                Some(&doc.workspace_id),
                Some(&ctx),
                &err,
                "/documents/:document_id/atelier/apply",
            )
            .await;
            return Err(map_storage_error(err));
        }
    };

    // Emit FR-EVT-002 editor_edit (selection-scoped apply) with hashes, no raw text.
    let before_hash = sha256_hex(doc_text_before.as_bytes());
    let after_hash = sha256_hex(doc_text_after.as_bytes());
    let diff_hash = {
        let patch_json = serde_json::to_string(&patchsets).unwrap_or_default();
        sha256_hex(patch_json.as_bytes())
    };

    let (start_line, start_col) =
        offset_to_line_col(&doc_text_before, payload.selection.start_utf8)
            .map_err(map_storage_error)?;
    let (end_line, end_col) = offset_to_line_col(&doc_text_before, payload.selection.end_utf8)
        .map_err(map_storage_error)?;

    let after_selection_len = {
        let prefix_len = payload.selection.start_utf8;
        let suffix_len = doc_text_before
            .len()
            .saturating_sub(payload.selection.end_utf8);
        doc_text_after
            .len()
            .saturating_sub(prefix_len.saturating_add(suffix_len))
    };
    let after_end_utf8 = payload
        .selection
        .start_utf8
        .saturating_add(after_selection_len);

    let (after_start_line, after_start_col) =
        offset_to_line_col(&doc_text_after, payload.selection.start_utf8)
            .map_err(map_storage_error)?;
    let (after_end_line, after_end_col) =
        offset_to_line_col(&doc_text_after, after_end_utf8).map_err(map_storage_error)?;

    let applied_suggestions: Vec<Value> = verified_suggestions
        .iter()
        .map(|s| {
            json!({
                "role_id": s.role_id.as_str(),
                "contract_id": s.contract_id.as_str(),
                "suggestion_id": s.suggestion_id.as_str(),
                "source_job_id": s.source_job_id.as_str(),
                "source_trace_id": s.source_trace_id.as_str(),
                "source_model_id": s.source_model_id.as_str(),
                "source_tool_id": null,
                "protocol_id": s.protocol_id.as_str(),
                "evidence_refs": [],
                "before_span": {
                    "start_line": start_line,
                    "start_col": start_col,
                    "end_line": end_line,
                    "end_col": end_col,
                },
                "after_span": {
                    "start_line": after_start_line,
                    "start_col": after_start_col,
                    "end_line": after_end_line,
                    "end_col": after_end_col,
                },
            })
        })
        .collect();

    let event_payload = json!({
        "editor_surface": "monaco",
        "document_uri": format!("hsk://documents/{}", document_id),
        "path": null,
        "before_hash": before_hash,
        "after_hash": after_hash,
        "diff_hash": diff_hash,
        "applied_suggestions": applied_suggestions,
        "ops": [
            {
                "range": {
                    "startLine": start_line,
                    "startColumn": start_col,
                    "endLine": end_line,
                    "endColumn": end_col
                }
            }
        ]
    });

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::EditorEdit,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        event_payload,
    )
    .with_wsids(vec![doc.workspace_id.clone()]);

    state
        .flight_recorder
        .record_event(event)
        .await
        .map_err(internal_error)?;

    Ok(Json(
        result_blocks.into_iter().map(block_to_response).collect(),
    ))
}

fn block_to_response(block: Block) -> BlockResponse {
    BlockResponse {
        id: block.id,
        kind: block.kind,
        sequence: block.sequence,
        raw_content: block.raw_content,
        display_content: block.display_content,
        derived_content: block.derived_content,
        created_at: block.created_at,
        updated_at: block.updated_at,
    }
}

async fn ensure_workspace_exists(
    state: &AppState,
    workspace_id: &str,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    match state.storage.get_workspace(workspace_id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(not_found("workspace_not_found")),
        Err(err) => Err(map_storage_error(err)),
    }
}

fn map_storage_error(err: StorageError) -> (StatusCode, Json<ErrorResponse>) {
    match err {
        StorageError::NotFound(code) => not_found(code),
        StorageError::Guard(_) | StorageError::Validation("HSK-403-SILENT-EDIT") => (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-SILENT-EDIT",
            }),
        ),
        StorageError::Validation(_) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "bad_request",
            }),
        ),
        _ => internal_error(err),
    }
}

fn internal_error(err: impl std::fmt::Display) -> (StatusCode, Json<ErrorResponse>) {
    tracing::error!(target: "handshake_core", error = %err, "db_error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse { error: "db_error" }),
    )
}

fn not_found(code: &'static str) -> (StatusCode, Json<ErrorResponse>) {
    (StatusCode::NOT_FOUND, Json(ErrorResponse { error: code }))
}

/// GET /dcc/control-plane — thin read-only projection endpoint. The session registry holds the model
/// sessions of the whole program; only those of the open workspace that the caller may read are shown.
async fn dcc_control_plane_snapshot(
    State(state): State<AppState>,
    Extension(caller): Extension<crate::api::authority::AuthorizedResourceContext>,
) -> Result<Json<Value>, (StatusCode, Json<ErrorResponse>)> {
    let runtime_paths = RuntimeGovernancePaths::resolve().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: "HSK-500-DCC-RESOLVE",
            }),
        )
    })?;
    let scope = caller.record_user_scope;
    let workspace = scope.workspace_id.clone().unwrap_or_default();
    let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let snapshot = state.surreal.with_record_user_scope(scope, async {
        let mut snapshot = build_dcc_control_plane_snapshot(
            &state.session_registry,
            &runtime_paths,
            &state.capability_registry,
            state.storage.as_ref(),
        )
        .await?;
        let bindings = &mut snapshot.session_state.bindings;
        let listed = bindings.iter().map(|binding| binding.session_id.clone()).collect();
        let kept = database.model_sessions_of_workspace(&workspace, listed).await?;
        bindings.retain(|binding| kept.contains(&binding.session_id));
        for summary in &mut snapshot.work_state.active_workflow_summaries {
            if summary.model_session_id.as_ref().is_some_and(|session| !kept.contains(session)) {
                summary.model_session_id = None;
                summary.workflow_run_id = None;
            }
        }
        Ok::<_, crate::workflows::WorkflowError>(snapshot)
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: "HSK-500-DCC-BUILD",
            }),
        )
    })?;
    let value = serde_json::to_value(&snapshot).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                error: "HSK-500-DCC-SERIALIZE",
            }),
        )
    })?;
    Ok(Json(value))
}
