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
            #[cfg(test)]
            eprintln!("workspace-create credentialsfailed: {error:?}");
            #[cfg(not(test))]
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
                #[cfg(test)]
                eprintln!("workspace-create atomic-createfailed: {error}");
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

#[cfg(test)]
mod workspace_settings_error_tests {
    use super::*;

    /// Red when both conflicts share one code: the caller of a stale generation reads again,
    /// the caller of a used idempotency key needs a new key.
    #[test]
    fn a_stale_generation_and_an_idempotency_conflict_have_their_own_codes() {
        for (error, code) in [
            (
                SurrealWorkspaceSettingsError::StaleGeneration {
                    expected: 1,
                    actual: 2,
                },
                "workspace_settings_stale_generation",
            ),
            (
                SurrealWorkspaceSettingsError::IdempotencyConflict,
                "workspace_settings_idempotency_conflict",
            ),
        ] {
            let (status, Json(body)) = map_workspace_settings_error(error);
            assert_eq!((status, body.error), (StatusCode::CONFLICT, code));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::api::MountedRequestExt;
    use crate::capabilities::CapabilityRegistry;
    use crate::diagnostics::DiagFilter;
    use crate::flight_recorder::{
        surreal::SurrealFlightRecorder, EventFilter, FlightRecorderEventType,
    };
    use crate::llm::in_memory::InMemoryLlmClient;
    use crate::storage::knowledge::{
        KnowledgeRichDocument, KnowledgeStore, NewKnowledgeRichDocument,
    };
    use crate::storage::{
        fems_memory, tests::embedded_test_backend, AccessMode, Database, EntityRef, JobKind,
        JobMetrics, JobState, JobStatusUpdate, NewAiJob, NewDocument, PlannedOperation, SafetyMode,
    };
    use axum::extract::{Path, State};
    use serde_json::json;
    use std::sync::Arc;
    use surrealdb::types::SurrealValue;

    /// WP-KERNEL-012 MT-144: see the equivalent helper in `api::jobs`. The state is now created
    /// unconditionally from an isolated authoritative store, so there is no skip branch.
    pub(crate) async fn setup_state(
    ) -> Result<(AppState, crate::storage::tests::EmbeddedTestBackend), Box<dyn std::error::Error>>
    {
        let backend = embedded_test_backend().await?;

        let flight_recorder = Arc::new(SurrealFlightRecorder::new(backend.storage.clone(), 7)?);

        let state = AppState {
            storage: backend.database.clone(),
            surreal: backend.storage.clone(),
            flight_recorder: flight_recorder.clone(),
            diagnostics: flight_recorder,
            llm_client: Arc::new(InMemoryLlmClient::new("ok".into())),
            capability_registry: Arc::new(CapabilityRegistry::new()),
            session_registry: Arc::new(crate::workflows::SessionRegistry::new(
                crate::workflows::SessionSchedulerConfig::default(),
            )),
        };
        Ok((state, backend))
    }

    fn selection_v1(doc_text: &str, start: usize, end: usize) -> SelectionRangeV1 {
        let doc_hash = sha256_hex(doc_text.as_bytes());
        let selection_hash = sha256_hex(&doc_text.as_bytes()[start..end]);
        SelectionRangeV1 {
            schema_version: "hsk.selection_range@v1".to_string(),
            surface: "docs".to_string(),
            coordinate_space: "doc_text_utf8_v1".to_string(),
            start_utf8: start,
            end_utf8: end,
            doc_preimage_sha256: doc_hash,
            selection_preimage_sha256: selection_hash,
        }
    }

    /// MT-159: shared with the api::jobs tests (account-session fixtures).
    pub(crate) struct WorkspaceBindingFixture {
        _lock: std::sync::MutexGuard<'static, ()>,
        _directory: tempfile::TempDir,
        previous: Option<std::ffi::OsString>,
        token: String,
    }
    impl WorkspaceBindingFixture {
        /// The channel token that a request of this fixture presents.
        pub(crate) fn token(&self) -> &str {
            &self.token
        }
        pub(crate) fn new() -> Result<Self, Box<dyn std::error::Error>> {
            let lock = crate::api::stage::NATIVE_BINDING_ENV_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("workspace-binding.json");
            let token = "c7".repeat(32);
            std::fs::write(
                &path,
                serde_json::to_vec(&crate::api::stage::current_process_native_binding(&token))?,
            )?;
            let previous = std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE");
            std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", path);
            Ok(Self {
                _lock: lock,
                _directory: directory,
                previous,
                token,
            })
        }
    }
    impl Drop for WorkspaceBindingFixture {
        fn drop(&mut self) {
            if let Some(previous) = &self.previous {
                std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", previous);
            } else {
                std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE");
            }
        }
    }
    pub(crate) async fn workspace_test_principal(
        state: &AppState,
        binding: &WorkspaceBindingFixture,
        key: &str,
    ) -> Result<
        (
            crate::storage::surreal::resource_authority::ProvisionedPrincipal,
            HeaderMap,
        ),
        Box<dyn std::error::Error>,
    > {
        if !state
            .surreal
            .reconciliation_principal_is_provisioned()
            .await?
        {
            state
                .surreal
                .provision_reconciliation_principal(&[], None)
                .await?;
        }
        let capabilities = [
            "fs.read",
            "fs.write",
            "fr.read",
            "fr.ingest.runtime_chat",
            "fr.ingest.native_editor",
            "memory.read",
            "memory.propose",
        ]
        .map(str::to_owned)
        .to_vec();
        let principal = state
            .surreal
            .provision_principal(
                key,
                key,
                "human_account",
                key,
                "Operator",
                &capabilities,
                key,
                Some(&sha256_hex(binding.token.as_bytes())),
                std::time::Duration::from_secs(3600),
            )
            .await?;
        let mut headers = HeaderMap::new();
        headers.insert("x-hsk-session-token", principal.session.token.parse()?);
        headers.insert("x-hsk-channel-binding-token", binding.token.parse()?);
        Ok((principal, headers))
    }
    /// Stores a number in a field that the product reads as something else, so that every read of the
    /// row with this key is a fault of the store and not a refusal.
    pub(crate) async fn break_stored_field(
        state: &AppState,
        table: &str,
        field: &str,
        key_field: &str,
        key: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        state
            .surreal
            .test_admin_query(format!("DEFINE FIELD OVERWRITE {field} ON TABLE {table} TYPE any;"))
            .await?
            .check()?;
        let mut response = state
            .surreal
            .test_admin_query_bound(
                format!("UPDATE {table} SET {field} = 7 WHERE {key_field} = $key RETURN VALUE {field};"),
                json!({"key": key}),
            )
            .await?
            .check()?;
        let changed: Vec<i64> = response.take(0)?;
        assert!(!changed.is_empty(), "no row of {table} was broken");
        Ok(())
    }

    /// The audit row of a rights check can no longer be stored, so every rights check ends in a
    /// fault of the store.
    pub(crate) async fn break_rights_audit(
        state: &AppState,
    ) -> Result<(), Box<dyn std::error::Error>> {
        state
            .surreal
            .test_admin_query(
                "DEFINE FIELD OVERWRITE requested_resource_hash ON TABLE authorization_audit_events TYPE int;"
                    .to_owned(),
            )
            .await?
            .check()?;
        Ok(())
    }

    /// The same request with a login that does not exist.
    pub(crate) fn forged_login(headers: &HeaderMap) -> HeaderMap {
        let mut forged = headers.clone();
        forged.insert("x-hsk-session-token", "0".repeat(64).parse().expect("header value"));
        forged
    }

    pub(crate) async fn create_owned_test_workspace(
        state: &AppState,
        headers: &HeaderMap,
    ) -> Result<WorkspaceResponse, String> {
        create_workspace(
            State(state.clone()),
            headers.clone(),
            Json(CreateWorkspaceRequest {
                name: "owned-delete-proof".to_owned(),
            }),
        )
        .await
        .map(|(_, Json(row))| row)
        .map_err(|(status, Json(error))| format!("{status}: {}", error.error))
    }

    pub(crate) async fn post_owned_rich_document(
        state: &AppState,
        headers: &HeaderMap,
        workspace_id: &str,
        title: &str,
    ) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri("/knowledge/documents")
            .header("content-type", "application/json")
            .header("x-hsk-actor-kind", "operator")
            .header("x-hsk-actor-id", "workspace-document-proof")
            .header("x-hsk-kernel-task-run-id", "workspace-document-proof")
            .header("x-hsk-session-run-id", "workspace-document-proof");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = crate::api::knowledge_documents::routes(state.clone())
            .oneshot(request.body(axum::body::Body::from(serde_json::to_vec(
                &json!({"workspace_id": workspace_id, "title": title}),
            )?))?)
            .await?;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        Ok((status, serde_json::from_slice(&body)?))
    }

    #[derive(Debug, PartialEq, SurrealValue)]
    struct OwnedRichDocumentRows {
        documents: i64,
        resources: i64,
        grants: i64,
        versions: i64,
        loom_blocks: i64,
        loom_search_rows: i64,
        title_anchors: i64,
    }

    async fn owned_rich_document_rows(
        state: &AppState,
    ) -> Result<OwnedRichDocumentRows, Box<dyn std::error::Error>> {
        let mut result = state
            .surreal
            .test_admin_query_bound(
                "RETURN { documents: array::len(SELECT VALUE id FROM knowledge_rich_documents), resources: array::len(SELECT VALUE id FROM protected_resources), grants: array::len(SELECT VALUE id FROM resource_grants), versions: array::len(SELECT VALUE id FROM knowledge_rich_document_versions), loom_blocks: array::len(SELECT VALUE id FROM loom_blocks), loom_search_rows: array::len(SELECT VALUE id FROM loom_block_search_index), title_anchors: array::len(SELECT VALUE id FROM knowledge_rich_document_title_anchors) };".to_owned(),
                json!({}),
            )
            .await?
            .check()?;
        result
            .take::<Option<OwnedRichDocumentRows>>(0)?
            .ok_or_else(|| "owned rich document row snapshot missing".into())
    }

    async fn owned_rich_document_authority_lineage(
        state: &AppState,
        document_id: &str,
        workspace_id: &str,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let mut result = state
            .surreal
            .test_admin_query_bound(
                "RETURN array::len((SELECT VALUE id FROM protected_resources WHERE resource_kind = 'rich_document' AND external_resource_id = $document_id AND parent_resource_id.resource_kind = 'workspace' AND parent_resource_id.external_resource_id = $workspace_id AND lifecycle_state = 'active')) = 1 AND array::len((SELECT VALUE id FROM resource_grants WHERE resource_id = (SELECT VALUE id FROM protected_resources WHERE resource_kind = 'rich_document' AND external_resource_id = $document_id)[0] AND actions = ['read', 'create', 'update', 'delete'] AND capability_ids = ['fs.read', 'fs.write'] AND status = 'active')) = 1;".to_owned(),
                json!({"document_id": document_id, "workspace_id": workspace_id}),
            )
            .await?
            .check()?;
        result
            .take::<Option<bool>>(0)?
            .ok_or_else(|| "owned rich document authority lineage result missing".into())
    }

    async fn resource_grant_capabilities(
        state: &AppState,
        grant_id: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut result = state
            .surreal
            .test_admin_query_bound(
                "SELECT VALUE capability_ids FROM type::record('resource_grants', $grant_id);"
                    .to_owned(),
                json!({"grant_id": grant_id}),
            )
            .await?
            .check()?;
        let rows = result.take::<Vec<Vec<String>>>(0)?;
        match rows.as_slice() {
            [capabilities] => Ok(capabilities.clone()),
            _ => Err("workspace create grant capabilities must have exactly one row".into()),
        }
    }

    async fn scoped_owned_rich_document(
        state: &AppState,
        scope: crate::storage::surreal::resource_authority::RecordUserScope,
        workspace_id: &str,
        title: &str,
    ) -> crate::storage::StorageResult<KnowledgeRichDocument> {
        let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
        state
            .surreal
            .with_record_user_scope(
                scope,
                database.create_knowledge_rich_document(NewKnowledgeRichDocument {
                    workspace_id: workspace_id.to_owned(),
                    document_id: None,
                    title: title.to_owned(),
                    schema_version: crate::knowledge_document::block_tree::DOCUMENT_SCHEMA_VERSION
                        .to_owned(),
                    content_json: json!({"type": "doc", "content": []}),
                    crdt_document_id: None,
                    crdt_snapshot_id: None,
                    promotion_receipt_event_id: None,
                    project_ref: None,
                    folder_ref: None,
                    authority_label: Some("promoted".to_owned()),
                    owner_actor_kind: Some("operator".to_owned()),
                    owner_actor_id: Some("workspace-document-proof".to_owned()),
                }),
            )
            .await
            .map_err(Into::into)
    }

    #[tokio::test]
    async fn delete_workspace_route_atomically_cascades_fems_and_retries_not_found(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) =
            workspace_test_principal(&state, &binding, "workspace-delete-owner").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let create_scope = crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            ResourceKind::Workspace,
            &workspace.id,
            ResourceAction::Create,
        )
        .await
        .map_err(|_| "workspace create grant missing")?
        .record_user_scope;
        let create_grant = create_scope
            .grant_id
            .clone()
            .ok_or("workspace create grant missing")?;
        let original_capabilities = resource_grant_capabilities(&state, &create_grant).await?;
        let narrowed = original_capabilities
            .iter()
            .filter(|capability| capability.as_str() != "fs.write")
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            narrowed.len() < original_capabilities.len(),
            "workspace create grant must contain fs.write before narrowing"
        );
        let (foreign, foreign_headers) =
            workspace_test_principal(&state, &binding, "workspace-document-foreign").await?;
        let foreign_scope = crate::storage::surreal::resource_authority::RecordUserScope {
            grant_id: Some(create_grant.clone()),
            workspace_id: Some(workspace.id.clone()),
            session_token: foreign.session.token,
            channel_binding_hash: Some(sha256_hex(binding.token.as_bytes())),
            resource_id: create_scope.resource_id.clone(),
            session_id: foreign.session.session_id,
            capability_id: "fs.write".to_owned(),
            action: ResourceAction::Create,
        };
        let before_rows = owned_rich_document_rows(&state).await?;
        state.surreal.test_admin_query_bound(
            "UPDATE type::record('resource_grants', $grant_id) SET capability_ids = $capabilities RETURN NONE;".to_owned(),
            json!({"grant_id": create_grant.clone(), "capabilities": narrowed}),
        ).await?.check()?;
        let narrowed_error = scoped_owned_rich_document(
            &state,
            create_scope.clone(),
            &workspace.id,
            "scoped denied narrowed capability",
        )
        .await
        .expect_err("narrowed capability must fail at the record-user producer boundary");
        assert!(
            narrowed_error
                .to_string()
                .contains("HSK-403-PROTECTED-RESOURCE"),
            "narrowed producer failure must come from protected storage: {narrowed_error}"
        );
        assert_eq!(
            owned_rich_document_rows(&state).await?,
            before_rows,
            "narrowed capability must roll back source, authority, and projection rows"
        );
        let (status, _) = post_owned_rich_document(
            &state,
            &headers,
            &workspace.id,
            "denied narrowed capability",
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            owned_rich_document_rows(&state).await?,
            before_rows,
            "narrowed route denial must not create rows"
        );
        state.surreal.test_admin_query_bound(
            "UPDATE type::record('resource_grants', $grant_id) SET capability_ids = $capabilities RETURN NONE;".to_owned(),
            json!({"grant_id": create_grant.clone(), "capabilities": original_capabilities}),
        ).await?.check()?;
        let scoped_document = scoped_owned_rich_document(
            &state,
            create_scope.clone(),
            &workspace.id,
            "Scoped source and Loom projection",
        )
        .await?;
        assert!(
            crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                .get_knowledge_rich_document(&scoped_document.rich_document_id)
                .await?
                .is_some()
        );
        assert!(
            owned_rich_document_authority_lineage(
                &state,
                &scoped_document.rich_document_id,
                &workspace.id,
            )
            .await?,
            "record-user rich-document creation must persist its exact protected-resource and grant lineage"
        );
        let established_rows = owned_rich_document_rows(&state).await?;
        state.surreal.test_admin_query_bound(
            "UPDATE type::record('resource_grants', $grant_id) SET status = 'revoked', revoked_at = time::now() RETURN NONE;".to_owned(),
            json!({"grant_id": create_grant.clone()}),
        ).await?.check()?;
        let revoked_error = scoped_owned_rich_document(
            &state,
            create_scope.clone(),
            &workspace.id,
            "scoped denied revoked grant",
        )
        .await
        .expect_err("revoked grant must fail at the record-user producer boundary");
        let revoked_rendered = revoked_error.to_string();
        assert!(
            revoked_rendered.contains("knowledge_rich_documents")
                && revoked_rendered.contains("field `workspace_id`")
                && revoked_rendered.contains("record::exists($value)"),
            "revoked producer failure must fail closed at the rich-document workspace field boundary: {revoked_error}"
        );
        assert_eq!(
            owned_rich_document_rows(&state).await?,
            established_rows,
            "revoked grant must roll back source, authority, and projection rows"
        );
        let (status, _) =
            post_owned_rich_document(&state, &headers, &workspace.id, "denied revoked grant")
                .await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            owned_rich_document_rows(&state).await?,
            established_rows,
            "revoked route denial must not create rows"
        );
        state.surreal.test_admin_query_bound(
            "UPDATE type::record('resource_grants', $grant_id) SET status = 'active', revoked_at = NONE RETURN NONE;".to_owned(),
            json!({"grant_id": create_grant.clone()}),
        ).await?.check()?;
        let foreign_error = scoped_owned_rich_document(
            &state,
            foreign_scope,
            &workspace.id,
            "scoped denied foreign workspace",
        )
        .await
        .expect_err("foreign principal must fail at the record-user producer boundary");
        let foreign_rendered = foreign_error.to_string();
        assert!(
            foreign_rendered.contains("knowledge_rich_documents")
                && foreign_rendered.contains("field `workspace_id`")
                && foreign_rendered.contains("record::exists($value)"),
            "foreign producer failure must fail closed at the rich-document workspace field boundary: {foreign_error}"
        );
        assert_eq!(
            owned_rich_document_rows(&state).await?,
            established_rows,
            "foreign principal must roll back source, authority, and projection rows"
        );
        let (status, _) = post_owned_rich_document(
            &state,
            &foreign_headers,
            &workspace.id,
            "denied foreign owner",
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            owned_rich_document_rows(&state).await?,
            established_rows,
            "foreign route denial must not create rows"
        );
        #[derive(SurrealValue)]
        struct RichDocumentTombstoneBindings {
            document: String,
        }
        let document_id = scoped_document.rich_document_id.clone();
        let live_document_authority = crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            ResourceKind::RichDocument,
            &document_id,
            ResourceAction::Update,
        )
        .await
        .map_err(|_| "owned rich document update grant missing")?;
        let live_update_count = state
            .surreal
            .with_record_user_scope(
                live_document_authority.record_user_scope,
                state.surreal.with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .execute_returning(
                                "UPDATE type::record('knowledge_rich_documents', $document) SET updated_at = time::now() RETURN AFTER;",
                                RichDocumentTombstoneBindings { document: document_id },
                            )
                            .await
                    })
                }),
            )
            .await?;
        assert_eq!(
            live_update_count, 1,
            "authorized live-document update must pass its record-user event guard"
        );
        let canonical_after_live_update =
            crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                .get_knowledge_rich_document(&scoped_document.rich_document_id)
                .await?
                .ok_or("live document missing after authorized update")?;
        let mut document_delete_authority = crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            ResourceKind::RichDocument,
            &scoped_document.rich_document_id,
            ResourceAction::Delete,
        )
        .await
        .map_err(|_| "owned rich document delete grant missing")?;
        document_delete_authority.record_user_scope.workspace_id = Some(
            state
                .surreal
                .authorized_document_workspace(
                    &document_delete_authority.resource_id,
                    &document_delete_authority.account_id,
                    &document_delete_authority.access_space_id,
                )
                .await?
                .ok_or("owned rich document workspace missing")?,
        );
        let document_id = scoped_document.rich_document_id.clone();
        let malformed_tombstone = state
            .surreal
            .with_record_user_scope(
                document_delete_authority.record_user_scope,
                state.surreal.with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .execute_returning(
                                "UPDATE type::record('knowledge_rich_documents', $document) SET deleted_at = time::now() RETURN AFTER;",
                                RichDocumentTombstoneBindings {
                                    document: document_id,
                                },
                            )
                            .await
                    })
                }),
            )
            .await
            .expect_err("malformed rich-document tombstone must fire the delete guard");
        assert!(
            malformed_tombstone
                .to_string()
                .contains("HSK-403-PROTECTED-RESOURCE"),
            "malformed tombstone must fail at the document update guard: {malformed_tombstone}"
        );
        assert_eq!(
            crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                .get_knowledge_rich_document(&scoped_document.rich_document_id)
                .await?,
            Some(canonical_after_live_update),
            "rejected tombstone must leave the canonical rich document unchanged"
        );
        let (status, created) = post_owned_rich_document(
            &state,
            &headers,
            &workspace.id,
            "Owned source and Loom projection",
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "real document create failed: {created}"
        );
        let document_id = created["document"]["rich_document_id"]
            .as_str()
            .ok_or("created document id missing")?
            .to_owned();
        assert!(
            crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                .get_knowledge_rich_document(&document_id)
                .await?
                .is_some()
        );
        use crate::storage::surreal::resource_authority::ResourceGrantSpec;
        let root = crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            ResourceKind::Workspace,
            &workspace.id,
            ResourceAction::Delete,
        )
        .await
        .map_err(|_| "workspace grant missing")?;
        let memory = state
            .surreal
            .register_protected_resource(
                &owner.identity,
                ResourceKind::MemoryItem,
                &workspace.id,
                Some(&root.resource_id),
                "account_private",
            )
            .await?;
        state
            .surreal
            .grant_resource(
                &owner.identity.account_id,
                &owner.identity.access_space_id,
                ResourceGrantSpec {
                    principal_id: owner.identity.principal_id.clone(),
                    resource_id: memory.resource_id,
                    actions: vec![ResourceAction::Delete],
                    capability_ids: vec!["fs.write".to_owned()],
                    expires_at: None,
                    delegation_chain: Vec::new(),
                },
            )
            .await?;
        fems_memory::upsert_memory_item(
            &state.surreal,
            &workspace.id,
            &format!("MEM-DELETE-ROUTE-{}", Uuid::now_v7()),
            &json!({"content": "cascade me"}),
        )
        .await?;
        // A revoked descendant grant must abort the entire workspace cascade.
        let descendant_grant = crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            ResourceKind::RichDocument,
            &document_id,
            ResourceAction::Delete,
        )
        .await
        .map_err(|_| "rich-document delete grant missing")?
        .record_user_scope
        .grant_id
        .ok_or("rich-document delete grant missing")?;
        #[derive(Clone, Debug, SurrealValue, PartialEq)]
        struct DescendantGrantSnapshot {
            status: String,
            revoked_at: Option<surrealdb::types::Datetime>,
            grant_version: i64,
            policy_version: i64,
            updated_at: surrealdb::types::Datetime,
        }
        #[derive(SurrealValue)]
        struct DescendantGrantRestoreBindings {
            grant_id: String,
            status: String,
            revoked_at: Option<surrealdb::types::Datetime>,
            grant_version: i64,
            policy_version: i64,
            updated_at: surrealdb::types::Datetime,
        }
        let mut original_descendant = state
            .surreal
            .test_admin_query_bound(
                "SELECT status, revoked_at, grant_version, policy_version, updated_at FROM type::record('resource_grants', $grant_id);".to_owned(),
                json!({"grant_id": descendant_grant.clone()}),
            )
            .await?
            .check()?;
        let original_descendant_rows =
            original_descendant.take::<Vec<DescendantGrantSnapshot>>(0)?;
        let original_descendant = match original_descendant_rows.as_slice() {
            [grant] => grant.clone(),
            _ => return Err("exact descendant grant canonical read must return one row".into()),
        };
        assert_eq!(original_descendant.status, "active");
        assert_eq!(original_descendant.revoked_at, None);
        state.surreal.revoke_grant(&descendant_grant).await?;
        let mut revoked_descendant = state
            .surreal
            .test_admin_query_bound(
                "SELECT status, revoked_at, grant_version, policy_version, updated_at FROM type::record('resource_grants', $grant_id);".to_owned(),
                json!({"grant_id": descendant_grant.clone()}),
            )
            .await?
            .check()?;
        let revoked_descendant_rows = revoked_descendant.take::<Vec<DescendantGrantSnapshot>>(0)?;
        let revoked_descendant = match revoked_descendant_rows.as_slice() {
            [grant] => grant,
            _ => return Err("revoked descendant canonical read must return one row".into()),
        };
        assert_eq!(revoked_descendant.status, "revoked");
        assert!(revoked_descendant.revoked_at.is_some());
        assert_eq!(
            revoked_descendant.grant_version,
            original_descendant.grant_version + 1
        );
        assert_eq!(
            revoked_descendant.policy_version,
            original_descendant.policy_version + 1
        );
        assert_eq!(
            delete_workspace(
                State(state.clone()),
                Path(workspace.id.clone()),
                headers.clone()
            )
            .await
            .expect_err("revoked descendant")
            .0,
            StatusCode::FORBIDDEN
        );
        assert!(
            crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                .get_knowledge_rich_document(&document_id)
                .await?
                .is_some()
        );
        state.surreal.test_admin_query_bound(
            "UPDATE type::record('resource_grants', $grant_id) SET status = $status, revoked_at = $revoked_at, grant_version = $grant_version, policy_version = $policy_version, updated_at = $updated_at RETURN NONE;".to_owned(),
            DescendantGrantRestoreBindings {
                grant_id: descendant_grant.clone(),
                status: original_descendant.status.clone(),
                revoked_at: original_descendant.revoked_at.clone(),
                grant_version: original_descendant.grant_version,
                policy_version: original_descendant.policy_version,
                updated_at: original_descendant.updated_at.clone(),
            },
        ).await?.check()?;
        let mut restored_descendant = state
            .surreal
            .test_admin_query_bound(
                "SELECT status, revoked_at, grant_version, policy_version, updated_at FROM type::record('resource_grants', $grant_id);".to_owned(),
                json!({"grant_id": descendant_grant}),
            )
            .await?
            .check()?;
        assert_eq!(
            restored_descendant.take::<Vec<DescendantGrantSnapshot>>(0)?,
            vec![original_descendant]
        );
        // A draft in another workspace would be removed transitively via its document reference.
        let foreign = create_owned_test_workspace(&state, &headers).await?;
        let params = json!({"document": document_id, "workspace": foreign.id});
        state.surreal.test_admin_query_bound("CREATE type::record('knowledge_rich_document_drafts', $document) SET rich_document_id = type::record('knowledge_rich_documents', $document), workspace_id = type::record('workspaces', $workspace), base_doc_version = 1, base_content_sha256 = string::repeat('a', 64), draft_content_json = {}, draft_content_sha256 = string::repeat('b', 64), actor_kind = 'operator', actor_id = 'cross-workspace-fixture', kernel_task_run_id = 'cascade-proof', session_run_id = 'cascade-proof';".to_owned(), params).await?;
        assert_eq!(
            delete_workspace(
                State(state.clone()),
                Path(workspace.id.clone()),
                headers.clone()
            )
            .await
            .expect_err("cross-workspace cascade")
            .0,
            StatusCode::FORBIDDEN
        );
        assert!(state.storage.get_workspace(&workspace.id).await?.is_some());
        let doc_external = document_id.clone();
        state
            .surreal
            .test_admin_query_bound(
                "DELETE type::record('knowledge_rich_document_drafts', $document);".to_owned(),
                json!({"document": doc_external}),
            )
            .await?;
        let status = delete_workspace(
            State(state.clone()),
            Path(workspace.id.clone()),
            headers.clone(),
        )
        .await
        .map_err(|(status, Json(body))| format!("delete route failed: {status} {}", body.error))?;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(
            crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                .get_knowledge_rich_document(&document_id)
                .await?
                .is_none()
        );
        assert!(
            crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                .get_knowledge_rich_document(&scoped_document.rich_document_id)
                .await?
                .is_none()
        );
        assert_eq!(
            fems_memory::count_memory_items(&state.surreal, &workspace.id).await?,
            0
        );
        let retry = delete_workspace(State(state.clone()), Path(workspace.id.clone()), headers)
            .await
            .expect_err("deleted and unauthorized targets use the same denial");
        assert_eq!(retry.0, StatusCode::FORBIDDEN);
        assert_eq!(retry.1 .0.error, "HSK-403-PROTECTED-RESOURCE");
        Ok(())
    }

    #[tokio::test]
    async fn owned_workspace_create_narrowed_session_rolls_back_every_row(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) =
            workspace_test_principal(&state, &binding, "workspace-create-rollback").await?;
        let snapshot = "RETURN { workspaces: (SELECT VALUE id FROM workspaces ORDER BY id), resources: (SELECT VALUE id FROM protected_resources ORDER BY id), grants: (SELECT VALUE id FROM resource_grants ORDER BY id) };";
        let mut before = state.surreal.test_admin_query(snapshot.to_owned()).await?;
        let before = before
            .take::<Option<serde_json::Value>>(0)?
            .expect("pre-mutation snapshot");
        state.surreal.test_admin_query_bound(
            "UPDATE authenticated_sessions SET delegated_capabilities = ['fs.write'] WHERE account_id = type::record('local_accounts', $account);".to_owned(),
            json!({"account": owner.identity.account_id}),
        ).await?;
        assert!(
            create_owned_test_workspace(&state, &headers).await.is_err(),
            "narrowed session cannot mint the full creator grants"
        );
        let mut after = state.surreal.test_admin_query(snapshot.to_owned()).await?;
        let after = after
            .take::<Option<serde_json::Value>>(0)?
            .expect("post-mutation snapshot");
        assert_eq!(
            after, before,
            "rejected grants must roll back source, resources, and both grants"
        );
        Ok(())
    }

    #[tokio::test]
    async fn owned_workspace_create_issues_exact_service_queue_and_revoked_root_rolls_back(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "workspace-service-queue-proof").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        let mut issued = state
            .surreal
            .test_admin_query_bound(
                "LET $account = (SELECT * FROM ONLY local_accounts WHERE account_key = 'mt109-reconciliation-service-account' LIMIT 1); LET $principal = (SELECT * FROM ONLY principals WHERE account_id = $account.id AND principal_key = 'mt109-reconciliation-service-principal' AND principal_kind = 'service_identity' AND status = 'enabled' LIMIT 1); LET $space = (SELECT * FROM ONLY access_spaces WHERE account_id = $account.id AND space_key = 'mt109-reconciliation-space' AND status = 'active' LIMIT 1); LET $root = (SELECT * FROM ONLY protected_resources WHERE resource_kind = 'reconciliation_queue' AND external_resource_id = 'mt109-protected-reconciliation' AND owner_account_id = $account.id AND created_by_principal_id = $principal.id AND access_space_id = $space.id AND lifecycle_state = 'active' LIMIT 1); LET $child = (SELECT * FROM ONLY protected_resources WHERE resource_kind = 'reconciliation_queue' AND external_resource_id = 'mt109-protected-reconciliation:' + $workspace AND parent_resource_id = $root.id AND owner_account_id = $account.id AND created_by_principal_id = $principal.id AND access_space_id = $space.id AND lifecycle_state = 'active' LIMIT 1); RETURN { child: array::len(SELECT VALUE id FROM protected_resources WHERE resource_kind = 'reconciliation_queue' AND external_resource_id = 'mt109-protected-reconciliation:' + $workspace AND parent_resource_id = $root.id AND owner_account_id = $account.id AND created_by_principal_id = $principal.id AND access_space_id = $space.id AND lifecycle_state = 'active'), owner: record::id($child.owner_account_id), expected_owner: record::id($account.id), principal: record::id($child.created_by_principal_id), expected_principal: record::id($principal.id), space: record::id($child.access_space_id), expected_space: record::id($space.id), root: record::id($root.id), grant: array::len(SELECT VALUE id FROM resource_grants WHERE resource_id = $child.id AND account_id = $account.id AND principal_id = $principal.id AND access_space_id = $space.id AND actions = ['reconcile'] AND capability_ids = ['fr.ingest.native_editor','memory.commit'] AND delegation_chain = [record::id($principal.id)] AND status = 'active' AND revoked_at = NONE AND expires_at = NONE) };".to_owned(),
                json!({"workspace": workspace.id.clone()}),
            )
            .await?;
        let issued = issued
            .take::<Option<serde_json::Value>>(5)?
            .expect("service queue result");
        assert_eq!(
            issued["child"], 1,
            "workspace event creates one exact child queue resource"
        );
        assert_eq!(
            issued["grant"], 1,
            "workspace event creates one exact child queue grant"
        );
        assert_eq!(
            issued["owner"], issued["expected_owner"],
            "child queue belongs to the canonical service account record"
        );
        assert_eq!(
            issued["principal"], issued["expected_principal"],
            "child queue uses the canonical service principal record"
        );
        assert_eq!(
            issued["space"], issued["expected_space"],
            "child queue uses the canonical service access-space record"
        );
        assert!(issued["root"].is_string());

        let mut root = state.surreal.test_admin_query(
            "RETURN (SELECT VALUE record::id(id) FROM resource_grants WHERE resource_id.resource_kind = 'reconciliation_queue' AND resource_id.external_resource_id = 'mt109-protected-reconciliation' AND status = 'active' AND revoked_at = NONE AND actions = ['reconcile'] AND capability_ids = ['fr.ingest.native_editor','memory.commit'] LIMIT 1)[0];".to_owned(),
        ).await?;
        let root_grant = root
            .take::<Option<String>>(0)?
            .expect("canonical active root grant");
        state.surreal.revoke_grant(&root_grant).await?;
        let snapshot = "RETURN { workspaces: (SELECT VALUE id FROM workspaces ORDER BY id), resources: (SELECT VALUE id FROM protected_resources ORDER BY id), grants: (SELECT VALUE id FROM resource_grants ORDER BY id) };";
        let mut before = state.surreal.test_admin_query(snapshot.to_owned()).await?;
        let before = before
            .take::<Option<serde_json::Value>>(0)?
            .expect("before revoked-root create");
        assert!(
            create_owned_test_workspace(&state, &headers).await.is_err(),
            "a revoked canonical root grant must deny a new real workspace route"
        );
        let mut after = state.surreal.test_admin_query(snapshot.to_owned()).await?;
        assert_eq!(
            after.take::<Option<serde_json::Value>>(0)?.expect("after revoked-root create"),
            before,
            "the event fence must roll back workspace, human authority, and child queue issuance after root revocation"
        );
        let mut root_after = state.surreal.test_admin_query_bound(
            "RETURN { revoked: array::len(SELECT VALUE id FROM resource_grants WHERE id = type::record('resource_grants', $grant) AND status = 'revoked' AND revoked_at != NONE), active_equivalent: array::len(SELECT VALUE id FROM resource_grants WHERE resource_id.resource_kind = 'reconciliation_queue' AND resource_id.external_resource_id = 'mt109-protected-reconciliation' AND actions = ['reconcile'] AND capability_ids = ['fr.ingest.native_editor','memory.commit'] AND status = 'active' AND revoked_at = NONE) };".to_owned(),
            json!({"grant": root_grant}),
        ).await?;
        assert_eq!(
            root_after.take::<Option<serde_json::Value>>(0)?,
            Some(json!({"revoked": 1, "active_equivalent": 0})),
            "revoked root grant is never recreated or revived by workspace creation"
        );
        Ok(())
    }

    #[test]
    fn workspace_store_error_separates_a_fault_from_a_refusal() {
        use crate::storage::surreal::resource_authority::ResourceAuthorityError as Authority;
        use crate::storage::surreal::SurrealStorageError as Storage;
        use surrealdb::types::{AuthError, NotAllowedError};
        const SECRET: &str = "workspaces:protected-id";
        let text = || SECRET.to_owned();
        let refused = (StatusCode::FORBIDDEN, "HSK-403-PROTECTED-RESOURCE");
        let fault = (StatusCode::INTERNAL_SERVER_ERROR, "db_error");
        for (error, expected) in [
            (
                Authority::Denied {
                    decision_id: text(),
                },
                refused,
            ),
            (Authority::InvalidInput("authentication denied"), refused),
            (
                Storage::Database(surrealdb::Error::thrown(text())).into(),
                refused,
            ),
            (
                Storage::Database(surrealdb::Error::not_allowed(
                    text(),
                    NotAllowedError::Auth(AuthError::InvalidAuth),
                ))
                .into(),
                refused,
            ),
            (
                // How a retryable engine error arrives at the sign-in.
                Storage::Database(surrealdb::Error::not_allowed(
                    text(),
                    NotAllowedError::Auth(AuthError::UnexpectedAuth),
                ))
                .into(),
                fault,
            ),
            (Storage::TransactionAuthorityRequired.into(), refused),
            (
                Storage::TransactionSettlementPending {
                    operation_id: Uuid::nil(),
                }
                .into(),
                refused,
            ),
            (
                Storage::Database(surrealdb::Error::internal(text())).into(),
                fault,
            ),
            (Storage::Closed.into(), fault),
            (Storage::StatementTimeout { waited_ms: 1 }.into(), fault),
            (Authority::Entropy(text()), fault),
        ] {
            let (_, cause) = workspace_store_cause(&error);
            assert!(
                !cause.contains(SECRET),
                "the logged cause holds the text of the error"
            );
            let (status, Json(body)) = workspace_store_error("list", &error);
            assert_eq!((status, body.error), expected, "{error:?}");
        }
    }

    #[tokio::test]
    async fn workspace_list_reports_a_store_fault_as_500_and_a_missing_login_as_403(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "workspace-list-fault").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        let listed = list_workspaces(State(state.clone()), headers.clone())
            .await
            .map_err(|_| "the healthy listing failed")?
            .0;
        assert!(listed.iter().any(|row| row.id == workspace.id));

        // A stored row that no longer decodes is a fault of the store, not a refusal.
        state
            .surreal
            .test_admin_query(
                "DEFINE FIELD OVERWRITE name ON TABLE workspaces TYPE string | int;".to_owned(),
            )
            .await?
            .check()?;
        state
            .surreal
            .test_admin_query_bound(
                "UPDATE type::record('workspaces', $id) SET name = 7;".to_owned(),
                json!({"id": workspace.id}),
            )
            .await?
            .check()?;
        let (status, Json(body)) = list_workspaces(State(state.clone()), headers.clone())
            .await
            .err()
            .ok_or("a row that cannot be decoded was listed")?;
        assert_eq!(
            (status, body.error),
            (StatusCode::INTERNAL_SERVER_ERROR, "db_error")
        );

        // The same store without a proven login shows nothing of the fault.
        let mut forged = headers;
        forged.insert("x-hsk-session-token", "0".repeat(64).parse()?);
        let (status, Json(body)) = list_workspaces(State(state.clone()), forged)
            .await
            .err()
            .ok_or("a forged login was accepted")?;
        assert_eq!(
            (status, body.error),
            (StatusCode::FORBIDDEN, "HSK-403-PROTECTED-RESOURCE")
        );
        Ok(())
    }

    #[derive(Debug, PartialEq, SurrealValue)]
    struct StoredAuthor {
        last_actor_kind: String,
        last_job_id: Option<String>,
        last_workflow_id: Option<String>,
        last_actor_id: Option<String>,
    }

    #[tokio::test]
    async fn workspace_creation_refuses_a_silent_ai_and_an_empty_name(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) =
            workspace_test_principal(&state, &binding, "workspace-silent-create").await?;
        let create = |marks: &[(&'static str, String)], name: &str| {
            let mut headers = headers.clone();
            for (header, value) in marks {
                headers.insert(*header, value.parse().expect("header value"));
            }
            let request = CreateWorkspaceRequest { name: name.to_owned() };
            create_workspace(State(state.clone()), headers, Json(request))
        };
        let kind = |value: &str| (HSK_HEADER_ACTOR_KIND, value.to_owned());
        let id = |header: &'static str| (header, Uuid::now_v7().to_string());
        let silent = (StatusCode::FORBIDDEN, "HSK-403-SILENT-EDIT");
        for marks in [
            vec![kind("AI")],
            vec![kind("ai"), id(HSK_HEADER_JOB_ID)],
            vec![kind("AI"), id(HSK_HEADER_WORKFLOW_ID)],
            vec![kind("AI"), id(HSK_HEADER_WORKFLOW_ID), (HSK_HEADER_JOB_ID, "job-1".to_owned())],
        ] {
            let (status, Json(body)) = create(&marks, "silent").await.err().ok_or("a silent AI was accepted")?;
            assert_eq!((status, body.error), silent, "{marks:?}");
        }
        let diagnostics = state.diagnostics.list_diagnostics(DiagFilter::default()).await?;
        assert!(diagnostics.iter().any(|row| row.code.as_deref() == Some("HSK-403-SILENT-EDIT")
            && row.tags.as_ref().is_some_and(|tags| {
                ["silent_edit:missing_context", "route:/workspaces"]
                    .iter()
                    .all(|expected| tags.iter().any(|tag| tag == expected))
            })));

        let (status, Json(body)) = create(&[], "").await.err().ok_or("an empty name was accepted")?;
        assert_eq!((status, body.error), (StatusCode::BAD_REQUEST, "bad_request"));
        // The login comes first: without one, neither the mark nor the name is answered.
        let forged = ("x-hsk-session-token", "0".repeat(64));
        for (marks, name) in [(vec![forged.clone(), kind("AI")], "silent"), (vec![forged], "")] {
            let (status, Json(body)) = create(&marks, name).await.err().ok_or("a forged login was accepted")?;
            assert_eq!((status, body.error), (StatusCode::FORBIDDEN, "HSK-403-PROTECTED-RESOURCE"));
        }

        let listed = list_workspaces(State(state.clone()), headers.clone()).await
            .map_err(|_| "the listing failed")?.0;
        assert!(listed.is_empty(), "a refused creation stored a workspace");

        // Both ids are there: the job has to be known to this login and to belong to the workflow.
        let (_other, other_headers) =
            workspace_test_principal(&state, &binding, "workspace-silent-other").await?;
        let job_marks = |job: &crate::storage::AiJob| -> Result<Vec<(&'static str, String)>, &'static str> {
            let workflow = job.workflow_run_id.ok_or("the job has no workflow")?;
            Ok(vec![
                kind("AI"),
                (HSK_HEADER_JOB_ID, job.job_id.to_string()),
                (HSK_HEADER_WORKFLOW_ID, workflow.to_string()),
            ])
        };
        let mut jobs = Vec::new();
        for login in [&headers, &other_headers] {
            let workspace = create_owned_test_workspace(&state, login).await?;
            jobs.push(state.storage.create_ai_job(NewAiJob {
                trace_id: Uuid::now_v7(),
                job_kind: JobKind::ModelRun,
                protocol_id: "p1".into(),
                profile_id: "profile1".into(),
                capability_profile_id: "cap1".into(),
                access_mode: AccessMode::AnalysisOnly,
                safety_mode: SafetyMode::Normal,
                entity_refs: vec![EntityRef { entity_id: workspace.id, entity_kind: "workspace".into() }],
                planned_operations: Vec::new(),
                status_reason: "queued".to_string(),
                metrics: JobMetrics::zero(),
                job_inputs: None,
            }).await?);
        }
        let own = job_marks(&jobs[0])?;
        let foreign = job_marks(&jobs[1])?;
        // The diagnostic names only a job which the login may read.
        let own_job = Some(own[1].1.as_str());
        for (case, marks, named_job) in [
            ("unknown job", vec![kind("AI"), id(HSK_HEADER_JOB_ID), id(HSK_HEADER_WORKFLOW_ID)], None),
            ("wrong workflow", vec![own[0].clone(), own[1].clone(), id(HSK_HEADER_WORKFLOW_ID)], own_job),
            ("workflow of another job", vec![own[0].clone(), own[1].clone(), foreign[2].clone()], own_job),
            ("job of another account", foreign.clone(), None),
        ] {
            let (status, Json(body)) = create(&marks, "silent").await.err().ok_or(case)?;
            assert_eq!((status, body.error), silent, "{case}");
            let workflow = format!("workflow_id:{}", marks[2].1);
            let diagnostics = state.diagnostics.list_diagnostics(DiagFilter::default()).await?;
            assert!(diagnostics.iter().any(|row| row.job_id.as_deref() == named_job
                && row.tags.as_ref().is_some_and(|tags| {
                    ["silent_edit:context_invalid", "route:/workspaces", workflow.as_str()]
                        .iter()
                        .all(|expected| tags.iter().any(|tag| tag == expected))
                })), "{case}: no diagnostic");
        }
        let diagnostics = state.diagnostics.list_diagnostics(DiagFilter::default()).await?;
        assert!(diagnostics.iter().all(|row| row.job_id.is_none() || row.job_id.as_deref() == own_job));
        let listed = list_workspaces(State(state.clone()), headers.clone()).await
            .map_err(|_| "the second listing failed")?.0;
        assert_eq!(listed.len(), 1, "a refused creation stored a workspace");

        // Each person finds the own refusals in the own workspace, and nobody else does.
        let mut other_ai = other_headers.clone();
        other_ai.insert(HSK_HEADER_ACTOR_KIND, "AI".parse()?);
        let request = CreateWorkspaceRequest { name: "silent".to_owned() };
        let (status, Json(body)) = create_workspace(State(state.clone()), other_ai, Json(request))
            .await.err().ok_or("a silent AI of another person was accepted")?;
        assert_eq!((status, body.error), silent);
        let other_listed = list_workspaces(State(state.clone()), other_headers.clone()).await
            .map_err(|_| "the listing of the other person failed")?.0;
        let read = |login: &HeaderMap, path: String| {
            let mut request = axum::http::Request::builder().uri(path);
            for (name, value) in login {
                request = request.header(name, value);
            }
            let app = crate::api::diagnostics::routes(state.clone());
            async move {
                let response = app.oneshot(request.body(axum::body::Body::empty())?).await?;
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
                Ok::<(StatusCode, Value), Box<dyn std::error::Error>>((status, serde_json::from_slice(&body)?))
            }
        };
        let mut ids = Vec::new();
        for (case, login, workspace, refused) in [
            ("own", &headers, &listed[0].id, 8),
            ("other person", &other_headers, &other_listed[0].id, 1),
        ] {
            let (status, rows) = read(login, format!("/diagnostics?wsid={workspace}")).await?;
            assert_eq!(status, StatusCode::OK, "{case}: {rows}");
            let rows = rows.as_array().ok_or("no list")?;
            assert_eq!(rows.len(), refused, "{case}: {rows:?}");
            assert!(rows.iter().all(|row| row["code"] == "HSK-403-SILENT-EDIT" && row["wsid"].is_null()));
            ids.push(rows[0]["id"].as_str().ok_or("no id")?.to_owned());
        }
        for (login, workspace, id, expected) in [
            (&headers, &listed[0].id, &ids[0], StatusCode::OK),
            (&other_headers, &other_listed[0].id, &ids[0], StatusCode::NOT_FOUND),
            (&other_headers, &listed[0].id, &ids[0], StatusCode::FORBIDDEN),
        ] {
            let (status, body) = read(login, format!("/diagnostics/{id}?wsid={workspace}")).await?;
            assert_eq!(status, expected, "{body}");
        }

        // The stored author is the one of the request, but under the actor id of the login: a mark cannot
        // name another person. Only an AI has a job and a workflow; those of the other kinds are not stored.
        let login = state.surreal
            .authenticate_local_session(&owner.session.token, &sha256_hex(binding.token.as_bytes()))
            .await?;
        let actor = (HSK_HEADER_ACTOR_ID, "somebody-else".to_owned());
        assert_ne!(login.actor_id, actor.1);
        let (job, workflow) = (own[1].1.clone(), own[2].1.clone());
        let made_by_ai = [Some(job), Some(workflow)];
        for (marks, stored_kind, [job, workflow]) in [
            (vec![], "HUMAN", [None, None]),
            (vec![actor.clone()], "HUMAN", [None, None]),
            (vec![kind("operator"), actor.clone()], "HUMAN", [None, None]),
            (vec![kind("HUMAN"), actor.clone()], "HUMAN", [None, None]),
            (vec![kind("HUMAN"), own[1].clone(), own[2].clone()], "HUMAN", [None, None]),
            (vec![kind("system"), actor.clone()], "SYSTEM", [None, None]),
            (own.iter().cloned().chain([actor]).collect(), "AI", made_by_ai),
        ] {
            let created = create(&marks, "named").await;
            let (_, Json(created)) = created.map_err(|(status, _)| format!("{marks:?}: {status}"))?;
            let mut response = state.surreal.test_admin_query_bound(
                "SELECT last_actor_kind, last_job_id, last_workflow_id, last_actor_id \
                 FROM type::record('workspaces', $id);".to_owned(),
                json!({"id": created.id}),
            ).await?.check()?;
            let stored: Vec<StoredAuthor> = response.take(0)?;
            let expected = StoredAuthor {
                last_actor_kind: stored_kind.to_owned(),
                last_job_id: job,
                last_workflow_id: workflow,
                last_actor_id: Some(login.actor_id.clone()),
            };
            assert_eq!(stored, [expected], "{marks:?}");
        }
        // The refused foreign job is a valid one: its own account creates with it.
        let mut owner_headers = other_headers.clone();
        for (header, value) in &foreign {
            owner_headers.insert(*header, value.parse()?);
        }
        let request = CreateWorkspaceRequest { name: "named".to_owned() };
        assert!(create_workspace(State(state.clone()), owner_headers, Json(request)).await.is_ok());

        // A job that cannot be read is a fault of the store and not a silent edit.
        state.surreal.test_admin_query(format!(
            "UPDATE type::record('ai_jobs', '{}') SET workflow_run_id = 'broken';", jobs[0].job_id
        )).await?;
        let (status, Json(body)) = create(&own, "broken").await.err().ok_or("a broken job was accepted")?;
        assert_eq!((status, body.error), (StatusCode::BAD_REQUEST, "bad_request"));
        Ok(())
    }

    #[tokio::test]
    async fn native_layout_comes_back_for_its_person_only() -> Result<(), Box<dyn std::error::Error>> {
        use crate::preferences::{
            native_worksurface_layout_entry, native_worksurface_layout_scope, NATIVE_WORKSURFACE_LAYOUT_SCHEMA_ID,
        };
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) = workspace_test_principal(&state, &binding, "native-layout-owner").await?;
        let (_, other) = workspace_test_principal(&state, &binding, "native-layout-other").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?.id;
        let layout = json!({
            "schema_id": NATIVE_WORKSURFACE_LAYOUT_SCHEMA_ID, "version": 1, "project_id": workspace,
            "split_weights": {"vertical": 0.42, "horizontal": 0.5}, "active_pane": "pane-a", "pop_outs": {},
            "panes": {"pane-a": {"pane_id": "pane-a"}},
            "tab_bars": {"pane-a": {"tabs": [{"content_id": "KRD-1"}, {"content_id": null}], "active_index": 1}},
        });
        let uri = format!("/workspaces/{workspace}/workbench/layout");
        let send = |method: &'static str, headers: &HeaderMap, native: bool, body: Option<Value>| {
            let mut headers = headers.clone();
            if native {
                headers.insert(super::LAYOUT_SCHEMA_HEADER, NATIVE_WORKSURFACE_LAYOUT_SCHEMA_ID.parse().unwrap());
            }
            let (router, uri) = (routes(state.clone()), uri.clone());
            async move { owned_route_json(router, method, &uri, &headers, body).await }
        };
        let put = Some(json!({"layout_state": layout}));
        let (status, body) = send("PUT", &headers, true, put.clone()).await?;
        assert_eq!((status, &body["layout_state"]), (StatusCode::OK, &layout), "{body}");
        let (status, body) = send("GET", &headers, true, None).await?;
        assert_eq!((status, &body["layout_state"]), (StatusCode::OK, &layout), "{body}");
        let (_, body) = send("GET", &headers, false, None).await?;
        assert_eq!(body["layout_state"], Value::Null, "the shared web layout stays its own record");

        let mut broken = layout.clone();
        broken["tab_bars"]["pane-a"]["active_index"] = json!(2);
        let (status, _) = send("PUT", &headers, true, Some(json!({"layout_state": broken}))).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        for (method, body) in [("GET", None), ("PUT", put)] {
            assert_eq!(send(method, &other, true, body).await?.0, StatusCode::FORBIDDEN);
        }
        let stranger = crate::api::authority::authorize_account_session(
            &state, &other, "fs.read", crate::storage::surreal::resource_authority::ResourceAction::Read,
        )
        .await
        .map_err(|(status, _)| format!("the other account is logged in: {status}"))?;
        let scope = native_worksurface_layout_scope(&workspace, &owner.identity.principal_id);
        let seen = stranger
            .run(&state, state.surreal.preference_get(&scope, &native_worksurface_layout_entry()))
            .await?;
        assert_eq!(seen.revision, 0, "the row itself is hidden from another account");

        let own = crate::api::authority::authorize_account_session(
            &state, &headers, "fs.read", crate::storage::surreal::resource_authority::ResourceAction::Read,
        )
        .await
        .map_err(|(status, _)| format!("the owner is logged in: {status}"))?;
        let history = own
            .run(&state, state.surreal.preference_history(&scope, crate::preferences::PREF_NATIVE_WORKSURFACE_LAYOUT))
            .await?;
        assert_eq!(history.len(), 1, "one receipt for the one stored layout");
        assert_eq!(history[0].new_value, json!({"value_ref": crate::preferences::value_hash_ref(&layout)}));
        Ok(())
    }

    #[tokio::test]
    async fn owned_workspace_state_routes_roundtrip_and_deny_other_account(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::api::MountedRequestExt;
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) =
            workspace_test_principal(&state, &binding, "workspace-state-owner").await?;
        let (_, other_headers) =
            workspace_test_principal(&state, &binding, "workspace-state-other").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        let colleague_headers = colleague_of(
            &state,
            &binding,
            (&owner, &headers),
            "workspace-state-owner",
            &[(
                crate::storage::surreal::resource_authority::ResourceKind::Workspace,
                &workspace.id,
                "fs.read",
                &["fs.read", "fs.write"],
            )],
        )
        .await?;
        let foreign_workspace = create_owned_test_workspace(&state, &other_headers).await?;
        let authority = crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            crate::storage::surreal::resource_authority::ResourceKind::Workspace,
            &workspace.id,
            crate::storage::surreal::resource_authority::ResourceAction::Update,
        )
        .await
        .map_err(|(status, body)| {
            std::io::Error::other(format!(
                "owner workspace update scope: {status}; {}",
                body.0
            ))
        })?;
        #[derive(surrealdb::types::SurrealValue)]
        struct StateSwapBindings {
            workspace: String,
            foreign_workspace: String,
        }
        let panes: Vec<Value> = ["pane-a", "pane-b", "pane-c", "pane-d"].into_iter().map(|id| json!({"id":id,"module":"MAIN","activeTab":"workspace","tabs":["workspace"],"locked":false,"projectRef":"","activeDocumentId":null,"activeCanvasId":null,"openDocuments":[]})).collect();
        for (route, field, value) in [
            (
                "workbench/layout",
                "layout_state",
                json!({"schema_id":"hsk.workbench_layout_state@1","activePaneId":"pane-a","activeModule":"MAIN","splitWeights":{"vertical":0.5,"horizontal":0.5},"drawers":{"project":true,"file":true,"bottom":false},"panes":panes}),
            ),
            (
                "settings",
                "settings_state",
                json!({"schema_id":"hsk.workspace_settings_state@1","theme":"dark","custom_theme_tokens":{},"keybindings":{"app.quick_switcher.open":"Mod-k","app.command_palette.open":"Mod-p"},"settings":{"view_mode":"SFW","swarm_board_default_open":false}}),
            ),
            (
                "search-bookmarks",
                "bookmark_state",
                json!({"schema_id":"hsk.workspace_search_bookmark_state@1","bookmarks":[]}),
            ),
        ] {
            let uri = format!("/workspaces/{}/{route}", workspace.id);
            for method in ["PUT", "PUT", "GET"] {
                let mut request = axum::http::Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header("content-type", "application/json");
                for (name, value) in &headers {
                    request = request.header(name, value);
                }
                let payload = if method == "PUT" {
                    serde_json::to_vec(&json!({field:value}))?
                } else {
                    Vec::new()
                };
                let response = routes(state.clone())
                    .oneshot(request.body(axum::body::Body::from(payload))?)
                    .await?;
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
                let body: Value = serde_json::from_slice(&body)?;
                assert_eq!(status, StatusCode::OK, "{method} {route}: {body}");
                assert_eq!(body[field], value);
            }
            if route == "workbench/layout" {
                // Each person of the workspace has an own layout. The last read below shows that the owner's one stayed.
                let mut own = value.clone();
                own["activePaneId"] = json!("pane-b");
                for (method, expected) in [("GET", &Value::Null), ("PUT", &own), ("GET", &own)] {
                    let mut request = axum::http::Request::builder()
                        .method(method)
                        .uri(&uri)
                        .header("content-type", "application/json");
                    for (name, value) in &colleague_headers {
                        request = request.header(name, value);
                    }
                    let payload = serde_json::to_vec(&json!({field:own}))?;
                    let response = routes(state.clone())
                        .oneshot(request.body(axum::body::Body::from(payload))?)
                        .await?;
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
                    let body: Value = serde_json::from_slice(&body)?;
                    assert_eq!(status, StatusCode::OK, "{method} of a colleague: {body}");
                    assert_eq!(&body[field], expected, "{method} of a colleague");
                }
            }
            for method in ["GET", "PUT"] {
                let mut request = axum::http::Request::builder()
                    .method(method)
                    .uri(&uri)
                    .header("content-type", "application/json");
                for (name, value) in &other_headers {
                    request = request.header(name, value);
                }
                let response = routes(state.clone())
                    .oneshot(request.body(axum::body::Body::from(serde_json::to_vec(
                        &json!({field:value}),
                    )?))?)
                    .await?;
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
            let scope = authority.record_user_scope.clone();
            let bindings = StateSwapBindings {
                workspace: workspace.id.clone(),
                foreign_workspace: foreign_workspace.id.clone(),
            };
            let (statement, state_table) = match route {
                "workbench/layout" => ("UPDATE knowledge_workbench_layout_states SET workspace_id = type::record('workspaces', $foreign_workspace) WHERE workspace_id = type::record('workspaces', $workspace) RETURN AFTER;", "knowledge_workbench_layout_states"),
                // DX-172-WS-SETTINGS-AUTHORITY-02: native settings live in workspace_settings_authority.
                "settings" => ("UPDATE workspace_settings_authority SET workspace_id = $foreign_workspace WHERE workspace_id = $workspace RETURN AFTER;", "workspace_settings_authority"),
                "search-bookmarks" => ("UPDATE type::record('knowledge_workspace_search_bookmark_states', $workspace) SET workspace_id = type::record('workspaces', $foreign_workspace) RETURN AFTER;", "knowledge_workspace_search_bookmark_states"),
                _ => unreachable!("state route fixture is exhaustive"),
            };
            let error = state
                .surreal
                .with_record_user_scope(
                    scope,
                    state.surreal.with_data_operation(move |database| {
                        Box::pin(
                            async move { database.execute_returning(statement, bindings).await },
                        )
                    }),
                )
                .await
                .expect_err("record-user workspace swap must fail at the immutable field boundary");
            let rendered = error.to_string();
            if state_table == "workspace_settings_authority" {
                // This table's contract (WP012-P2-AUTH-R2-007): the stamped tuple and workspace are
                // READONLY, so the swap is refused and an administrative reread proves the
                // canonical row is unchanged.
                let mut reread = state
                    .surreal
                    .test_admin_query(format!(
                        "SELECT owner_account_id, actor_principal_id, authenticated_session_id, access_space_id, workspace_id, generation FROM workspace_settings_authority WHERE workspace_id = '{}' OR workspace_id = '{}';",
                        workspace.id, foreign_workspace.id
                    ))
                    .await?;
                let rows: Vec<Value> = reread.take(0)?;
                assert_eq!(rows.len(), 1, "exactly one settings row after the refused swap: {rows:?} ({rendered})");
                assert_eq!(rows[0]["workspace_id"], json!(workspace.id), "refused swap must not move the row ({rendered})");
            } else {
                assert!(
                    rendered.contains(state_table)
                        && rendered.contains("record::exists($value) AND "),
                    "workspace swap must be rejected by the immutable workspace field boundary: {error}"
                );
            }
            let mut request = axum::http::Request::builder().method("GET").uri(&uri);
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            let response = routes(state.clone())
                .oneshot(request.body(axum::body::Body::empty())?)
                .await?;
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
            let body: Value = serde_json::from_slice(&body)?;
            assert_eq!(
                status,
                StatusCode::OK,
                "canonical state reread {route}: {body}"
            );
            assert_eq!(
                body[field], value,
                "rejected workspace swap must not persist"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn owned_workspace_delete_denies_other_account_ownerless_and_foreign_descendants(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, owner_headers) =
            workspace_test_principal(&state, &binding, "workspace-owner-a").await?;
        let (other, other_headers) =
            workspace_test_principal(&state, &binding, "workspace-owner-b").await?;
        let workspace = create_owned_test_workspace(&state, &owner_headers).await?;
        let other_list = list_workspaces(State(state.clone()), other_headers.clone())
            .await
            .map_err(|_| "other-account listing failed")?
            .0;
        assert!(!other_list.iter().any(|row| row.id == workspace.id));
        let denied = delete_workspace(
            State(state.clone()),
            Path(workspace.id.clone()),
            other_headers,
        )
        .await
        .expect_err("other account cannot delete");
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        assert!(state.storage.get_workspace(&workspace.id).await?.is_some());
        let legacy = create_owned_test_workspace(&state, &owner_headers).await?;
        let owner_account_id = owner.identity.account_id.clone();
        let owner_principal_id = owner.identity.principal_id.clone();
        let owner_space_id = owner.identity.access_space_id.clone();
        state
            .surreal
            .test_admin_query_bound(
                "BEGIN TRANSACTION; \
                 LET $account = type::record('local_accounts', $account_id); \
                 LET $principal = type::record('principals', $principal_id); \
                 LET $space = type::record('access_spaces', $space_id); \
                 LET $resources = SELECT VALUE id FROM protected_resources WHERE resource_kind = 'workspace' AND external_resource_id = $workspace_id AND owner_account_id = $account AND created_by_principal_id = $principal AND access_space_id = $space AND lifecycle_state = 'active' LIMIT 2; \
                 IF array::len($resources) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
                 LET $resource = $resources[0]; \
                 LET $grants = SELECT VALUE id FROM resource_grants WHERE resource_id = $resource AND account_id = $account AND principal_id = $principal AND access_space_id = $space AND status = 'active' AND revoked_at = NONE LIMIT 2; \
                 IF array::len($grants) != 1 { THROW 'HSK-403-PROTECTED-RESOURCE'; }; \
                 LET $grant = $grants[0]; \
                 DELETE $grant RETURN NONE; \
                 DELETE $resource RETURN NONE; \
                COMMIT TRANSACTION;"
                    .to_owned(),
                json!({
                    "workspace_id": legacy.id.clone(),
                    "account_id": owner_account_id.clone(),
                    "principal_id": owner_principal_id.clone(),
                    "space_id": owner_space_id.clone(),
                }),
            )
            .await?
            .check()?;
        let mut ownerless_authority = state
            .surreal
            .test_admin_query_bound(
                "RETURN { human_resources: array::len(SELECT VALUE id FROM protected_resources WHERE resource_kind = 'workspace' AND external_resource_id = $workspace_id AND owner_account_id = type::record('local_accounts', $account_id) AND created_by_principal_id = type::record('principals', $principal_id) AND access_space_id = type::record('access_spaces', $space_id)), human_grants: array::len(SELECT VALUE id FROM resource_grants WHERE resource_id.resource_kind = 'workspace' AND resource_id.external_resource_id = $workspace_id AND account_id = type::record('local_accounts', $account_id) AND principal_id = type::record('principals', $principal_id) AND access_space_id = type::record('access_spaces', $space_id)), service_queue_resources: array::len(SELECT VALUE id FROM protected_resources WHERE resource_kind = 'reconciliation_queue' AND external_resource_id = 'mt109-protected-reconciliation:' + $workspace_id AND lifecycle_state = 'active'), service_queue_grants: array::len(SELECT VALUE id FROM resource_grants WHERE resource_id.resource_kind = 'reconciliation_queue' AND resource_id.external_resource_id = 'mt109-protected-reconciliation:' + $workspace_id AND status = 'active' AND revoked_at = NONE) };".to_owned(),
                json!({
                    "workspace_id": legacy.id.clone(),
                    "account_id": owner_account_id,
                    "principal_id": owner_principal_id,
                    "space_id": owner_space_id,
                }),
            )
            .await?
            .check()?;
        let ownerless_authority = ownerless_authority
            .take::<Option<Value>>(0)?
            .expect("ownerless authority snapshot");
        assert_eq!(ownerless_authority["human_resources"], json!(0));
        assert_eq!(ownerless_authority["human_grants"], json!(0));
        assert_eq!(ownerless_authority["service_queue_resources"], json!(1));
        assert_eq!(ownerless_authority["service_queue_grants"], json!(1));
        assert_eq!(
            delete_workspace(
                State(state.clone()),
                Path(legacy.id.clone()),
                owner_headers.clone()
            )
            .await
            .expect_err("ownerless cannot be claimed")
            .0,
            StatusCode::FORBIDDEN
        );
        assert!(state.storage.get_workspace(&legacy.id).await?.is_some());
        let authority = crate::api::authority::authorize_request(
            &state,
            &owner_headers,
            "fs.write",
            ResourceKind::Workspace,
            &workspace.id,
            ResourceAction::Delete,
        )
        .await
        .map_err(|_| "owner grant missing")?;
        state
            .surreal
            .register_protected_resource(
                &other.identity,
                ResourceKind::RichDocument,
                "foreign-descendant",
                Some(&authority.resource_id),
                "account_private",
            )
            .await?;
        assert_eq!(
            delete_workspace(
                State(state.clone()),
                Path(workspace.id.clone()),
                owner_headers
            )
            .await
            .expect_err("foreign descendant must prevent cascade")
            .0,
            StatusCode::FORBIDDEN
        );
        assert!(state.storage.get_workspace(&workspace.id).await?.is_some());
        Ok(())
    }

    pub(crate) async fn owned_route_json(
        router: axum::Router,
        method: &str,
        uri: &str,
        headers: &HeaderMap,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("x-hsk-actor-kind", "operator")
            .header("x-hsk-actor-id", "workspace-cascade-proof")
            .header("x-hsk-kernel-task-run-id", "workspace-cascade-proof")
            .header("x-hsk-session-run-id", "workspace-cascade-proof");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let payload = match body {
            Some(body) => serde_json::to_vec(&body)?,
            None => Vec::new(),
        };
        let response = router
            .oneshot(request.body(axum::body::Body::from(payload))?)
            .await?;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        Ok((status, value))
    }

    /// MT-109 C2 items 6 and 8: the production workspace create provisions the owner's memory
    /// surfaces (Master Spec 02:2776), and the EventLedger aggregate, debug-session and
    /// source-control routes deny an unauthenticated caller (02:2758 deny by default).
    #[tokio::test]
    async fn mt109_c2_memory_surfaces_provisioned_and_process_routes_deny_by_default(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "mt109-c2-owner").await?;
        let (_other, other_headers) =
            workspace_test_principal(&state, &binding, "mt109-c2-other").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        let ws = workspace.id.clone();
        for (capability, kind, action) in [
            (
                "memory.read",
                ResourceKind::MemoryPack,
                ResourceAction::Read,
            ),
            (
                "memory.read",
                ResourceKind::MemoryProposal,
                ResourceAction::Read,
            ),
            (
                "memory.propose",
                ResourceKind::MemoryProposal,
                ResourceAction::Create,
            ),
            (
                "memory.read",
                ResourceKind::MemoryCommitReport,
                ResourceAction::Read,
            ),
            (
                "memory.read",
                ResourceKind::MemoryItemCount,
                ResourceAction::Read,
            ),
        ] {
            let owner = crate::api::authority::authorize_request(
                &state, &headers, capability, kind, &ws, action,
            )
            .await;
            assert!(
                owner.is_ok(),
                "owner {capability} {} must be provisioned by the production workspace create",
                kind.as_str()
            );
            let other = crate::api::authority::authorize_request(
                &state,
                &other_headers,
                capability,
                kind,
                &ws,
                action,
            )
            .await;
            assert!(
                other.is_err(),
                "another account stays denied on {}",
                kind.as_str()
            );
        }
        let (status, body) = owned_route_json(
            crate::api::memory::routes(state.clone()),
            "GET",
            &format!("/workspaces/{ws}/memory/proposals"),
            &headers,
            None,
        )
        .await?;
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "owner memory read route: {body}"
        );

        // Item 2 (diagnosis b): an owner rename of a standalone block commits with its
        // KNOWLEDGE_LOOM_BLOCK_MUTATED receipt stamped with the session principal.
        let (status, note) = owned_route_json(
            crate::api::loom::routes(state.clone()),
            "POST",
            &format!("/workspaces/{ws}/loom/blocks"),
            &headers,
            Some(json!({"content_type": "note", "title": "C2 rename source"})),
        )
        .await?;
        assert!(
            status.is_success(),
            "create standalone note -> {status}: {note}"
        );
        let note_id = note["block_id"].as_str().ok_or("note block_id")?.to_owned();
        let (status, renamed) = owned_route_json(
            crate::api::loom::routes(state.clone()),
            "PATCH",
            &format!("/workspaces/{ws}/loom/blocks/{note_id}"),
            &headers,
            Some(json!({"title": "C2 renamed"})),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "owner rename PATCH: {renamed}");
        assert_eq!(renamed["title"], "C2 renamed");

        // Item 7: tag, mention and unresolved-wikilink backlinks no longer fail the create.
        let (status, created) = owned_route_json(
            crate::api::knowledge_documents::routes(state.clone()),
            "POST",
            "/knowledge/documents",
            &headers,
            Some(json!({
                "workspace_id": ws,
                "title": "C2 link kinds",
                "content_json": {"type": "doc", "content": [{"type": "paragraph", "content": [
                    {"type": "text", "text": "see [[C2 Missing Target]] and #ops"}
                ]}]}
            })),
        )
        .await?;
        assert!(
            status.is_success(),
            "record-user document create with non-document links -> {status}: {created}"
        );

        let anonymous = HeaderMap::new();
        let aggregate = format!("/kernel/events/aggregates/workspace/{ws}");
        let (status, _) = owned_route_json(
            crate::api::kernel::routes(state.clone()),
            "GET",
            &aggregate,
            &anonymous,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "anonymous aggregate read");
        let (status, body) = owned_route_json(
            crate::api::kernel::routes(state.clone()),
            "GET",
            &aggregate,
            &headers,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "owner aggregate read: {body}");
        let (status, events) = owned_route_json(
            crate::api::kernel::routes(state.clone()),
            "GET",
            &format!("/kernel/events/aggregates/loom_block/{note_id}"),
            &headers,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "owner block ledger read: {events}");
        assert!(
            events.as_array().is_some_and(|rows| rows.iter().any(|row| {
                row["event_type"] == "KNOWLEDGE_LOOM_BLOCK_MUTATED"
                    && row["actor"]["kind"] == "operator"
            })),
            "the rename receipt is visible to its owner with the session actor: {events}"
        );
        let (status, other_events) = owned_route_json(
            crate::api::kernel::routes(state.clone()),
            "GET",
            &format!("/kernel/events/aggregates/loom_block/{note_id}"),
            &other_headers,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            other_events.as_array().map(Vec::len),
            Some(0),
            "another account reads none of the owner's receipts: {other_events}"
        );
        let (status, _) = owned_route_json(
            crate::api::debug_adapter::routes(state.clone()),
            "POST",
            "/debug/sessions",
            &anonymous,
            Some(json!({})),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "anonymous debug launch");
        let (status, _) = owned_route_json(
            crate::api::source_control::routes(state.clone()),
            "GET",
            "/source-control/status?repo_path=.",
            &anonymous,
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "anonymous source-control read"
        );
        Ok(())
    }

    /// A second person of the owner's account, with only the listed grants. Each grant names the resource, a
    /// right by which the owner reaches it, and the rights the colleague gets for reading, creating and changing.
    async fn colleague_of(
        state: &AppState,
        binding: &WorkspaceBindingFixture,
        (owner, headers): (
            &crate::storage::surreal::resource_authority::ProvisionedPrincipal,
            &HeaderMap,
        ),
        account_key: &str,
        grants: &[(
            crate::storage::surreal::resource_authority::ResourceKind,
            &str,
            &'static str,
            &[&str],
        )],
    ) -> Result<HeaderMap, Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};
        let name = format!("{account_key}-colleague");
        // Only the rights that the grants name, so a rule that looks at the login alone cannot let more through.
        let mut rights: Vec<String> = grants
            .iter()
            .flat_map(|grant| grant.3.iter().map(|right| right.to_string()))
            .collect();
        rights.sort();
        rights.dedup();
        let colleague = state
            .surreal
            .provision_principal(
                account_key,
                &name,
                "human_account",
                &name,
                "Operator",
                &rights,
                account_key,
                Some(&sha256_hex(binding.token.as_bytes())),
                std::time::Duration::from_secs(3600),
            )
            .await?;
        assert_eq!(colleague.identity.account_id, owner.identity.account_id);
        for &(kind, id, own_right, granted) in grants {
            let resource = crate::api::authority::authorize_request(
                state,
                headers,
                own_right,
                kind,
                id,
                ResourceAction::Read,
            )
            .await
            .map_err(|_| "the owner holds the right on the resource")?;
            state
                .surreal
                .grant_resource(
                    &colleague.identity.account_id,
                    &colleague.identity.access_space_id,
                    ResourceGrantSpec {
                        principal_id: colleague.identity.principal_id.clone(),
                        resource_id: resource.resource_id,
                        actions: vec![
                            ResourceAction::Read,
                            ResourceAction::Create,
                            ResourceAction::Update,
                        ],
                        capability_ids: granted.iter().map(|right| right.to_string()).collect(),
                        expires_at: None,
                        delegation_chain: Vec::new(),
                    },
                )
                .await?;
        }
        let mut colleague_headers = headers.clone();
        colleague_headers.insert("x-hsk-session-token", colleague.session.token.parse()?);
        Ok(colleague_headers)
    }

    /// A colleague who may propose memory but not write files indexes a file that imports a module nobody has
    /// indexed before. Then two people index the same new module at the same moment and neither gets an error.
    #[tokio::test]
    async fn mt167_a_colleague_indexes_an_import_also_at_the_same_moment_as_the_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::ResourceKind;
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) = workspace_test_principal(&state, &binding, "mt167-pair").await?;
        let ws = create_owned_test_workspace(&state, &headers).await?.id;
        let colleague_headers = colleague_of(
            &state,
            &binding,
            (&owner, &headers),
            "mt167-pair",
            &[(
                ResourceKind::Workspace,
                &ws,
                "fs.read",
                &["fs.read", "memory.read", "memory.propose"],
            )],
        )
        .await?;
        let index = |headers: HeaderMap, folder: std::path::PathBuf| {
            let router = crate::api::code_nav_index::routes(state.clone());
            let uri = format!("/workspaces/{ws}/code-nav/index");
            async move {
                owned_route_json(
                    router,
                    "POST",
                    &uri,
                    &headers,
                    Some(json!({"root_path": folder})),
                )
                .await
            }
        };
        let (own, colleagues) = (tempfile::tempdir()?, tempfile::tempdir()?);
        std::fs::write(
            colleagues.path().join("first.rs"),
            "use std::fmt::Debug;\npub fn first() -> u32 { 1 }\n",
        )?;
        let (status, indexed) =
            index(colleague_headers.clone(), colleagues.path().to_owned()).await?;
        assert_eq!(status, StatusCode::OK, "the colleague alone: {indexed}");
        assert_eq!(indexed["files_indexed"], 1, "{indexed}");

        for (folder, name) in [(&own, "owner"), (&colleagues, "colleague")] {
            std::fs::write(
                folder.path().join(format!("{name}.rs")),
                format!("use std::collections::BTreeMap;\npub fn {name}() -> u32 {{ 1 }}\n"),
            )?;
        }
        let (by_owner, by_colleague) = tokio::join!(
            index(headers.clone(), own.path().to_owned()),
            index(colleague_headers, colleagues.path().to_owned()),
        );
        for (who, result) in [("the owner", by_owner), ("the colleague", by_colleague)] {
            let (status, indexed) = result?;
            assert_eq!(status, StatusCode::OK, "{who}: {indexed}");
        }
        let mut stored = state
            .surreal
            .test_admin_query(format!(
                "SELECT VALUE entity_key FROM knowledge_entities \
                   WHERE workspace_id = type::record('workspaces', '{ws}') \
                     AND detection_provenance.kind = 'import_module';"
            ))
            .await?
            .check()?;
        let modules: Vec<String> = stored.take(0)?;
        assert_eq!(modules.len(), 2, "one node for each module: {modules:?}");
        Ok(())
    }

    /// A path names one file in the graph of a workspace. A colleague who indexes a file with the path of somebody
    /// else's file hears what to do, and doing that works: a folder of its own around it gives the file a path of its own.
    #[tokio::test]
    async fn mt167_a_colleague_with_a_file_of_the_same_path_indexes_a_folder_around_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::ResourceKind;
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) = workspace_test_principal(&state, &binding, "mt167-path").await?;
        let ws = create_owned_test_workspace(&state, &headers).await?.id;
        let colleague_headers = colleague_of(
            &state,
            &binding,
            (&owner, &headers),
            "mt167-path",
            &[(
                ResourceKind::Workspace,
                &ws,
                "fs.read",
                &["fs.read", "memory.read", "memory.propose"],
            )],
        )
        .await?;
        let index = |headers: HeaderMap, folder: std::path::PathBuf| {
            let router = crate::api::code_nav_index::routes(state.clone());
            let uri = format!("/workspaces/{ws}/code-nav/index");
            async move {
                owned_route_json(
                    router,
                    "POST",
                    &uri,
                    &headers,
                    Some(json!({"root_path": folder})),
                )
                .await
            }
        };
        let (own, colleagues) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let project = colleagues.path().join("project");
        std::fs::create_dir(&project)?;
        std::fs::write(own.path().join("main.rs"), "pub fn mine() -> u32 { 1 }\n")?;
        std::fs::write(project.join("main.rs"), "pub fn theirs() -> u32 { 2 }\n")?;

        let (status, indexed) = index(headers, own.path().to_owned()).await?;
        assert_eq!(status, StatusCode::OK, "the owner: {indexed}");
        let (status, refused) = index(colleague_headers.clone(), project).await?;
        assert_eq!(status, StatusCode::CONFLICT, "the same path: {refused}");
        assert_eq!(refused["error"], "path_already_indexed");
        let (status, indexed) = index(colleague_headers, colleagues.path().to_owned()).await?;
        assert_eq!(status, StatusCode::OK, "the folder around it: {indexed}");
        assert_eq!(indexed["files_indexed"], 1, "{indexed}");
        Ok(())
    }

    #[tokio::test]
    async fn mt167_a_shared_module_connects_only_the_files_the_reader_may_see(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::ResourceKind;
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) = workspace_test_principal(&state, &binding, "mt167-owner").await?;
        let ws = create_owned_test_workspace(&state, &headers).await?.id;
        let files = tempfile::tempdir()?;
        for name in ["a", "b"] {
            std::fs::write(
                files.path().join(format!("{name}.rs")),
                format!("use std::fmt::Debug;\npub fn {name}_only() -> u32 {{ 1 }}\n"),
            )?;
        }
        let (status, indexed) = owned_route_json(
            crate::api::code_nav_index::routes(state.clone()),
            "POST",
            &format!("/workspaces/{ws}/code-nav/index"),
            &headers,
            Some(json!({"root_path": files.path()})),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "index two importing files: {indexed}"
        );
        assert_eq!(indexed["files_indexed"], 2, "{indexed}");

        let mut stored = state
            .surreal
            .test_admin_query(format!(
                "LET $ws = type::record('workspaces', '{ws}'); \
                 SELECT VALUE record::id(id) FROM knowledge_entities WHERE workspace_id = $ws \
                   AND detection_provenance.kind = 'import_module'; \
                 SELECT VALUE [record::id(id), record::id(primary_source_id)] FROM knowledge_entities \
                   WHERE workspace_id = $ws AND entity_kind = 'file';"
            ))
            .await?
            .check()?;
        let modules: Vec<String> = stored.take(1)?;
        assert_eq!(modules.len(), 1, "one node for one module: {modules:?}");
        let file_rows: Vec<Vec<String>> = stored.take(2)?;
        let [file_a, file_b] = file_rows.as_slice() else {
            return Err(format!("two file entities: {file_rows:?}").into());
        };

        let colleague_headers = colleague_of(
            &state,
            &binding,
            (&owner, &headers),
            "mt167-owner",
            &[
                (
                    ResourceKind::Workspace,
                    &ws,
                    "fs.read",
                    &["fs.read", "memory.read", "memory.propose"],
                ),
                (
                    ResourceKind::KnowledgeSource,
                    &file_a[1],
                    "memory.propose",
                    &["memory.propose"],
                ),
            ],
        )
        .await?;
        for (who, headers, expected) in [
            ("the owner", &headers, vec![&file_a[0], &file_b[0]]),
            (
                "the reader of one file",
                &colleague_headers,
                vec![&file_a[0]],
            ),
        ] {
            let (status, read) = owned_route_json(
                crate::api::knowledge_memory::routes(state.clone()),
                "GET",
                &format!(
                    "/knowledge/memory/entities/{}/neighborhood?workspace_id={ws}",
                    modules[0]
                ),
                headers,
                None,
            )
            .await?;
            assert_eq!(status, StatusCode::OK, "{who}: {read}");
            let mut importers: Vec<&str> = read["edges"]
                .as_array()
                .ok_or("edges")?
                .iter()
                .filter_map(|view| view["edge"]["source_entity_id"].as_str())
                .collect();
            importers.sort_unstable();
            let mut expected: Vec<&str> = expected.into_iter().map(String::as_str).collect();
            expected.sort_unstable();
            assert_eq!(importers, expected, "importing files for {who}: {read}");
            assert_eq!(read["count"], json!(importers.len()), "{who}: {read}");
        }
        Ok(())
    }

    /// MT-064: a person proposes a memory from an own note and from an own Loom block and reads both back. A
    /// colleague of the same account who may read the note and may propose does not see that proposal.
    #[tokio::test]
    async fn mt064_only_the_proposer_reads_back_a_proposal_from_an_own_note_or_block(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::ResourceKind;
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) = workspace_test_principal(&state, &binding, "mt064-owner").await?;
        let ws = create_owned_test_workspace(&state, &headers).await?.id;
        let text = "a fact from my own note";
        let (status, note) = owned_route_json(
            crate::api::knowledge_documents::routes(state.clone()),
            "POST",
            "/knowledge/documents",
            &headers,
            Some(json!({"workspace_id": ws, "title": "MT-064 note", "content_json": {"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": text}]}
            ]}})),
        )
        .await?;
        assert!(status.is_success(), "create note -> {status}: {note}");
        let note_id = note["document"]["rich_document_id"]
            .as_str()
            .ok_or("note id")?
            .to_owned();
        let (status, block) = owned_route_json(
            crate::api::loom::routes(state.clone()),
            "POST",
            &format!("/workspaces/{ws}/loom/blocks"),
            &headers,
            Some(json!({"content_type": "note", "title": "MT-064 block"})),
        )
        .await?;
        assert!(status.is_success(), "create block -> {status}: {block}");
        let block_id = block["block_id"].as_str().ok_or("block id")?.to_owned();

        let mut proposals = Vec::new();
        for (source, content) in [
            (&note_id, text.to_owned()),
            (&block_id, format!("loom://{block_id}")),
        ] {
            let hash = sha256_hex(&crate::kernel::context_bundle::canonical_json_bytes(
                &json!(content),
            ));
            let (status, ack) = owned_route_json(
                crate::api::memory::routes(state.clone()),
                "POST",
                &format!("/workspaces/{ws}/memory/proposals"),
                &headers,
                Some(json!({"class": "semantic", "content": content, "review_gated": true, "source": {
                    "document_id": source, "selection_start": 0, "selection_end": content.len(),
                    "content_hash": hash, "pane_id": "pane", "workspace_id": ws,
                }})),
            )
            .await?;
            assert_eq!(status, StatusCode::OK, "propose from {source}: {ack}");
            let id = ack["proposal_id"].as_str().ok_or("proposal id")?.to_owned();
            let uri = format!("/workspaces/{ws}/memory/proposals/{id}");
            let (status, read) = owned_route_json(
                crate::api::memory::routes(state.clone()),
                "GET",
                &uri,
                &headers,
                None,
            )
            .await?;
            assert_eq!(
                status,
                StatusCode::OK,
                "the proposer reads {source} back: {read}"
            );
            assert_eq!(read["document_id"], json!(source));
            proposals.push(uri);
        }

        let memory = ["memory.read", "memory.propose"];
        let colleague_headers = colleague_of(
            &state,
            &binding,
            (&owner, &headers),
            "mt064-owner",
            &[
                (
                    ResourceKind::Workspace,
                    &ws,
                    "fs.read",
                    &["fs.read", "memory.read", "memory.propose"],
                ),
                (
                    ResourceKind::RichDocument,
                    &note_id,
                    "fs.read",
                    &["fs.read"],
                ),
                (ResourceKind::LoomBlock, &block_id, "fs.read", &["fs.read"]),
                (ResourceKind::MemoryProposal, &ws, "memory.read", &memory),
            ],
        )
        .await?;
        let (status, read) = owned_route_json(
            crate::api::knowledge_documents::routes(state.clone()),
            "GET",
            &format!("/knowledge/documents/{note_id}"),
            &colleague_headers,
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "the colleague reads the note: {read}"
        );
        let (status, read) = owned_route_json(
            crate::api::loom::routes(state.clone()),
            "GET",
            &format!("/workspaces/{ws}/loom/blocks/{block_id}"),
            &colleague_headers,
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "the colleague reads the block: {read}"
        );
        for uri in &proposals {
            let (status, read) = owned_route_json(
                crate::api::memory::routes(state.clone()),
                "GET",
                uri,
                &colleague_headers,
                None,
            )
            .await?;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "a colleague reads no proposal of another person: {read}"
            );
        }
        Ok(())
    }

    async fn workspace_cascade_rows(
        state: &AppState,
        workspace_id: &str,
        document_id: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let mut result = state
            .surreal
            .test_admin_query_bound(
                "LET $ws = type::record('workspaces', $workspace_id); \
                 RETURN { \
                   workspace: array::len(SELECT VALUE id FROM $ws), \
                   documents: array::len(SELECT VALUE id FROM knowledge_rich_documents WHERE workspace_id = $ws), \
                   versions: array::len(SELECT VALUE id FROM knowledge_rich_document_versions WHERE rich_document_id = type::record('knowledge_rich_documents', $document_id)), \
                   boards: array::len(SELECT VALUE id FROM loom_canvas_boards WHERE workspace_id = $ws), \
                   placements: array::len(SELECT VALUE id FROM loom_canvas_placements WHERE workspace_id = $ws), \
                   visual_edges: array::len(SELECT VALUE id FROM loom_canvas_visual_edges WHERE workspace_id = $ws), \
                   loom_blocks: array::len(SELECT VALUE id FROM loom_blocks WHERE workspace_id = $ws) \
                 };"
                .to_owned(),
                json!({"workspace_id": workspace_id, "document_id": document_id}),
            )
            .await?
            .check()?;
        Ok(result
            .take::<Option<Value>>(1)?
            .ok_or("workspace cascade row snapshot missing")?)
    }

    /// MT-109 C1-FDELETE (Operator decision 2026-09-22): an owner-authorized workspace delete cascades
    /// to its rich documents, their immutable version history and its Canvas boards with zero residue
    /// and one audit event; a non-owner delete is 403 and leaves every row intact. Canvas visual-edge
    /// routes return the constant 403 both without a session and for an authenticated non-owner
    /// (MT-153 AC-153-5, Operator decision 2026-09-30).
    #[tokio::test]
    async fn owned_workspace_delete_cascades_documents_versions_and_canvas_with_audit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (headers, _) = crate::api::loom::loom_owner_session(
            &crate::api::authority::routes(state.clone()),
            &binding.token,
        )
        .await;
        let (_other, other_headers) =
            workspace_test_principal(&state, &binding, "workspace-cascade-other").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        let ws = workspace.id.clone();

        // Created with content, as the native editor does (see MT-109 finding C1-EMPTY-SAVE).
        let (status, created) = owned_route_json(
            crate::api::knowledge_documents::routes(state.clone()),
            "POST",
            "/knowledge/documents",
            &headers,
            Some(json!({
                "workspace_id": ws,
                "title": "Cascade source document",
                "content_json": {"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": "first version"}]}]}
            })),
        )
        .await?;
        assert!(
            status.is_success(),
            "create rich document -> {status}: {created}"
        );
        let document_id = created["document"]["rich_document_id"]
            .as_str()
            .ok_or("created rich_document_id")?
            .to_owned();
        // Version history is proven by the create-time version row. A route-level save in this
        // embedded harness returns 500 (MT-109 finding C1-SAVE-500); not needed for the cascade proof.

        let loom = || crate::api::loom::routes(state.clone());
        let mut note_ids = Vec::new();
        for title in ["Cascade note A", "Cascade note B"] {
            let (status, note) = owned_route_json(
                loom(),
                "POST",
                &format!("/workspaces/{ws}/loom/blocks"),
                &headers,
                Some(json!({"content_type": "note", "title": title})),
            )
            .await?;
            assert!(status.is_success(), "create note block -> {status}: {note}");
            note_ids.push(note["block_id"].as_str().ok_or("note block_id")?.to_owned());
        }
        let (status, canvas) = owned_route_json(
            loom(),
            "POST",
            &format!("/workspaces/{ws}/loom/canvas-boards"),
            &headers,
            Some(json!({"title": "Cascade canvas"})),
        )
        .await?;
        assert!(status.is_success(), "create canvas -> {status}: {canvas}");
        let canvas_id = canvas["block_id"]
            .as_str()
            .ok_or("canvas block_id")?
            .to_owned();
        let mut placements = Vec::new();
        for (note_id, x) in note_ids.iter().zip([0.0, 300.0]) {
            let (status, placed) = owned_route_json(
                loom(),
                "POST",
                &format!("/workspaces/{ws}/loom/canvas-boards/{canvas_id}/placements"),
                &headers,
                Some(json!({"placed_block_id": note_id, "x": x, "y": 0.0, "w": 200.0, "h": 120.0})),
            )
            .await?;
            assert!(status.is_success(), "place block -> {status}: {placed}");
            placements.push(
                placed["placement"]["placement_id"]
                    .as_str()
                    .or_else(|| placed["placement_id"].as_str())
                    .ok_or_else(|| format!("placement id in {placed}"))?
                    .to_owned(),
            );
        }
        let edge_uri = format!("/workspaces/{ws}/loom/canvas-boards/{canvas_id}/visual-edges");
        let edge_body =
            json!({"from_placement_id": placements[0], "to_placement_id": placements[1]});

        // Visual edges: no session -> 403, authenticated non-owner -> 403, owner -> created.
        let (status, body) = owned_route_json(
            loom(),
            "POST",
            &edge_uri,
            &HeaderMap::new(),
            Some(edge_body.clone()),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "HSK-403-PROTECTED-RESOURCE");
        let (status, body) = owned_route_json(
            loom(),
            "POST",
            &edge_uri,
            &other_headers,
            Some(edge_body.clone()),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "HSK-403-PROTECTED-RESOURCE");
        let (status, edge) =
            owned_route_json(loom(), "POST", &edge_uri, &headers, Some(edge_body)).await?;
        assert!(status.is_success(), "owner visual edge -> {status}: {edge}");
        let edge_id = edge["visual_edge_id"]
            .as_str()
            .ok_or("visual_edge_id")?
            .to_owned();
        let edge_delete_uri = format!("/workspaces/{ws}/loom/canvas-visual-edges/{edge_id}");
        let (status, _) =
            owned_route_json(loom(), "DELETE", &edge_delete_uri, &HeaderMap::new(), None).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) =
            owned_route_json(loom(), "DELETE", &edge_delete_uri, &other_headers, None).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let unknown_uri = format!(
            "/workspaces/{ws}/loom/canvas-visual-edges/LCV-00000000000000000000000000000000"
        );
        let (status, _) = owned_route_json(loom(), "DELETE", &unknown_uri, &headers, None).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "unknown edge uses the constant denial"
        );

        // MT-153 AC-8: keep all of these rows in the workspace until the owner deletes it.
        let seed = async |method: &str,
                          path: &str,
                          input: Value|
               -> Result<Value, Box<dyn std::error::Error>> {
            let (status, body) = owned_route_json(
                loom(),
                method,
                &format!("/workspaces/{ws}/loom/{path}"),
                &headers,
                Some(input),
            )
            .await?;
            assert!(status.is_success(), "{method} {path} -> {status}: {body}");
            Ok(body)
        };
        let note = &note_ids[0];
        let folder = seed("POST", "folders", json!({"name": "Cascade folder"})).await?;
        let folder_id = folder["folder_id"].as_str().ok_or("folder_id")?;
        seed(
            "PUT",
            &format!("folders/{folder_id}/blocks/{note}"),
            json!({}),
        )
        .await?;
        let wiki = seed(
            "POST",
            "wiki",
            json!({"title": "Cascade wiki", "block_ids": [note]}),
        )
        .await?;
        let page = wiki["projection_id"].as_str().ok_or("projection_id")?;
        let overlay = seed(
            "POST",
            &format!("wiki/{page}/overlays"),
            json!({"annotation": "Cascade overlay"}),
        )
        .await?;
        let hub = seed(
            "POST",
            "blocks",
            json!({"content_type": "tag_hub", "title": "cascade-hub"}),
        )
        .await?;
        let tag = seed(
            "POST",
            "edges",
            json!({
                "source_block_id": note, "target_block_id": hub["block_id"],
                "edge_type": "tag", "created_by": "user"
            }),
        )
        .await?;
        let asset = seed("POST", "import", json!({
            "bytes_b64": "Y2FzY2FkZQ==", "original_filename": "cascade.txt", "mime": "text/plain"
        })).await?;
        let collection = seed(
            "POST",
            "collections",
            json!({
                "title": "Cascade album", "asset_ids": [asset["asset_id"]]
            }),
        )
        .await?;
        seed(
            "POST",
            "quick-switcher/recents",
            json!({
                "result_kind": "loom_block", "source_kind": "loom_block",
                "ref_id": note, "title": "Cascade note A"
            }),
        )
        .await?;
        let job = seed(
            "POST",
            "ai-jobs",
            json!({"kind": "auto_tag", "block_ids": [note]}),
        )
        .await?;
        let view = Uuid::now_v7().to_string();
        seed(
            "POST",
            "views/definitions",
            json!({
                "block_id": view, "title": "Cascade view",
                "definition": {"kind": "table", "columns": ["title"]}
            }),
        )
        .await?;

        // Read independent snapshots only. Keep the collection identity after its parent is gone.
        let loom_rows = async || -> Result<Value, Box<dyn std::error::Error>> {
            let mut rows = state.surreal.test_admin_query_bound(
                "LET $w = type::record('workspaces', $ws);
                 RETURN {
                   folders: (SELECT * FROM loom_folders WHERE workspace_id = $w AND folder_id = $folder),
                   members: (SELECT * FROM loom_folder_members WHERE workspace_id = $w AND folder_id = type::record('loom_folders', $folder) AND block_id = type::record('loom_blocks', $note)),
                   pages: (SELECT * FROM knowledge_wiki_projections WHERE workspace_id = $w AND projection_id = $page),
                   overlays: (SELECT * FROM loom_wiki_overlays WHERE workspace_id = $w AND overlay_id = $overlay),
                   tags: (SELECT * FROM loom_edges WHERE workspace_id = $w AND edge_id = $tag),
                   collections: (SELECT * FROM loom_collections WHERE workspace_id = $w AND collection_id = $collection),
                   assets: (SELECT * FROM assets WHERE workspace_id = $w AND asset_id = $asset),
                   collection_members: (SELECT * FROM loom_collection_members WHERE collection_id = type::record('loom_collections', $collection) AND asset_id = type::record('assets', $asset)),
                   recents: (SELECT * FROM knowledge_quick_switcher_recents WHERE workspace_id = $w AND ref_id = $note),
                   suggestions: (SELECT * FROM loom_ai_suggestions WHERE workspace_id = $w AND suggestion_id = $suggestion),
                   views: (SELECT * FROM loom_blocks WHERE workspace_id = $w AND block_id = $view),
                   search: (SELECT * FROM loom_block_search_index WHERE workspace_id = $w AND block_id = type::record('loom_blocks', $view)),
                   bridges: (SELECT * FROM loom_block_knowledge_bridge WHERE workspace_id = $w AND block_id = type::record('loom_blocks', $view)),
                   outbox: (SELECT * FROM loom_block_view_fr_outbox WHERE workspace_id = $w AND block_id = type::record('loom_blocks', $view))
                 };".to_owned(),
                json!({
                    "ws": ws, "note": note, "folder": folder_id, "page": page,
                    "overlay": overlay["overlay_id"], "tag": tag["edge_id"],
                    "collection": collection["collection_id"], "asset": asset["asset_id"],
                    "suggestion": job["suggestions"][0]["suggestion_id"], "view": view
                }),
            ).await?.check()?;
            Ok(rows
                .take::<Option<Value>>(1)?
                .ok_or("missing Loom cascade snapshot")?)
        };
        let seeded = loom_rows().await?;
        let seeded_rows = seeded.as_object().ok_or("invalid Loom cascade snapshot")?;
        assert_eq!(seeded_rows.len(), 14);
        for (table, rows) in seeded_rows {
            assert_eq!(
                rows.as_array().map(Vec::len),
                Some(1),
                "missing or duplicate {table}"
            );
        }

        let before = workspace_cascade_rows(&state, &ws, &document_id).await?;
        assert_eq!(before["workspace"], json!(1), "{before}");
        assert_eq!(before["documents"], json!(1), "{before}");
        assert!(
            before["versions"].as_i64().unwrap_or(0) >= 1,
            "document keeps its version history: {before}"
        );
        assert_eq!(before["boards"], json!(1), "{before}");
        assert_eq!(before["placements"], json!(2), "{before}");
        assert_eq!(before["visual_edges"], json!(1), "{before}");

        // A non-owner delete is denied and leaves every row intact.
        let denied = delete_workspace(State(state.clone()), Path(ws.clone()), other_headers)
            .await
            .expect_err("non-owner cannot delete");
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        assert_eq!(
            workspace_cascade_rows(&state, &ws, &document_id).await?,
            before
        );

        assert_eq!(
            loom_rows().await?,
            seeded,
            "denial changed seeded Loom rows"
        );

        // MT-157 C1-FDELETE: install a diagnostic copy in this test's database. The failing
        // anchor-delete path evaluates it after rollback on the same record-user connection;
        // the production predicate and transaction remain unchanged.
        {
            let schema = include_str!("../storage/surreal/schema.surql");
            let start = schema
                .find("DEFINE FUNCTION OVERWRITE fn::mt120_workspace_delete($external: string) {")
                .ok_or("guard start")?;
            let rest = &schema[start..];
            let end = rest[1..].find("\nDEFINE ").ok_or("guard end")? + 1;
            let mut clauses = 0usize;
            let mut probe = String::new();
            let source_line = schema[..start].lines().count() + 1;
            for (offset, line) in rest[..end].lines().enumerate() {
                let mut line = line.replace(
                    "fn::mt120_workspace_delete($external",
                    "fn::c1_probe_workspace_delete($external",
                );
                while let Some(at) = line.find("RETURN false;") {
                    clauses += 1;
                    eprintln!(
                        "C1_FDELETE_CLAUSE {clauses} schema.surql:{}: {}",
                        source_line + offset,
                        line.trim()
                    );
                    line.replace_range(
                        at..at + "RETURN false;".len(),
                        &format!("THROW 'C1_FDELETE_CLAUSE_{clauses}';"),
                    );
                }
                probe.push_str(&line.replace("RETURN true;", "THROW 'C1_FDELETE_ALLOWED';"));
                probe.push('\n');
            }
            // Permission-predicate evaluation retains the broker identity but can read hidden
            // fields. A top-level function call cannot reproduce that context (MT-157 F2).
            probe.push_str(
                "DEFINE TABLE c1_workspace_delete_probe SCHEMAFULL
                    PERMISSIONS FOR select WHERE fn::c1_probe_workspace_delete(workspace_key)
                    FOR create, update, delete NONE;
                 DEFINE FIELD workspace_key ON c1_workspace_delete_probe TYPE string;
                 CREATE type::record('c1_workspace_delete_probe', $workspace)
                    SET workspace_key = $workspace;",
            );
            state
                .surreal
                .test_admin_query_bound(probe, json!({"workspace": ws.clone()}))
                .await?
                .check()?;
        }

        // The owner delete cascades with zero residue.
        let status = delete_workspace(State(state.clone()), Path(ws.clone()), headers.clone())
            .await
            .map_err(|(status, Json(body))| format!("owner delete: {status} {}", body.error))?;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let after = workspace_cascade_rows(&state, &ws, &document_id).await?;
        assert_eq!(
            after,
            json!({"workspace": 0, "documents": 0, "versions": 0, "boards": 0, "placements": 0, "visual_edges": 0, "loom_blocks": 0}),
            "workspace delete must leave zero residue"
        );
        let remaining = loom_rows().await?;
        for table in seeded_rows.keys() {
            assert_eq!(
                remaining[table].as_array().map(Vec::len),
                Some(0),
                "residue in {table}"
            );
        }
        let audit_id = format!("{WORKSPACE_DELETE_AUDIT_PREFIX}{ws}");
        let audits = state
            .flight_recorder
            .list_events(crate::flight_recorder::EventFilter {
                wsid: Some(ws.clone()),
                ..Default::default()
            })
            .await?;
        assert_eq!(
            audits
                .iter()
                .filter(|event| event.policy_decision_id.as_deref() == Some(audit_id.as_str()))
                .count(),
            1,
            "exactly one workspace-delete audit event survives the purge"
        );
        Ok(())
    }

    /// MT-154 AC-154-6 / MT-153 AC-153-8 (Operator decision 2026-09-22 extended as C2 did): an owner's
    /// DELETE /workspaces/:id succeeds when the workspace holds calendar, Stage, Canvas and Loom folder
    /// rows created through the account-scoped routes, and removes every one of them; a non-owner delete
    /// is denied and leaves them intact.
    #[tokio::test]
    async fn mt154_owner_workspace_delete_removes_calendar_stage_canvas_rows(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use base64::Engine as _;
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "mt154-delete-owner").await?;
        let (_other, other_headers) =
            workspace_test_principal(&state, &binding, "mt154-delete-other").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        let ws = workspace.id.clone();

        let (status, source) = owned_route_json(
            crate::api::calendar::routes(state.clone()),
            "PUT",
            &format!("/workspaces/{ws}/calendar/sources/mt154-delete-src"),
            &headers,
            Some(json!({
                "display_name": "MT-154 delete calendar",
                "provider_type": "local",
                "write_policy": "read_only_import",
                "default_tzid": "UTC",
            })),
        )
        .await?;
        assert!(status.is_success(), "calendar source -> {status}: {source}");
        let (status, canvas) = owned_route_json(
            crate::api::canvases::routes(state.clone()),
            "POST",
            &format!("/workspaces/{ws}/canvases"),
            &headers,
            Some(json!({"title": "MT-154 delete canvas"})),
        )
        .await?;
        assert!(status.is_success(), "canvas -> {status}: {canvas}");
        let (status, artifact) = owned_route_json(
            crate::api::stage::routes(state.clone()),
            "POST",
            &format!("/workspaces/{ws}/stage/artifacts"),
            &headers,
            Some(json!({
                "schema_version": crate::api::stage::STAGE_CAPTURE_SCHEMA,
                "idempotency_key": format!("mt154-delete-{}", Uuid::now_v7()),
                "correlation_id": format!("mt154-delete-corr-{}", Uuid::now_v7()),
                "content_kind": "selection",
                "label": "MT-154 delete capture",
                "content_type": "text/plain",
                "content_base64": base64::engine::general_purpose::STANDARD.encode(b"mt154 capture"),
            })),
        )
        .await?;
        assert!(
            status.is_success(),
            "stage artifact -> {status}: {artifact}"
        );
        let (status, folder) = owned_route_json(
            crate::api::loom::routes(state.clone()),
            "POST",
            &format!("/workspaces/{ws}/loom/folders"),
            &headers,
            Some(json!({"name": "MT-154 delete folder"})),
        )
        .await?;
        assert!(status.is_success(), "loom folder -> {status}: {folder}");

        let rows = |state: AppState, ws: String| async move {
            let mut result = state
                .surreal
                .test_admin_query_bound(
                    "LET $ws = type::record('workspaces', $workspace_id); \
                     RETURN { \
                       workspace: array::len(SELECT VALUE id FROM $ws), \
                       calendar_sources: array::len(SELECT VALUE id FROM calendar_sources WHERE workspace_id = $ws), \
                       canvases: array::len(SELECT VALUE id FROM canvases WHERE workspace_id = $ws), \
                       stage_artifacts: array::len(SELECT VALUE id FROM stage_capture_artifacts WHERE workspace_id = $ws), \
                       loom_folders: array::len(SELECT VALUE id FROM loom_folders WHERE workspace_id = $ws) \
                     };"
                    .to_owned(),
                    json!({"workspace_id": ws}),
                )
                .await?
                .check()?;
            result
                .take::<Option<Value>>(1)?
                .ok_or_else(|| "MT-154 delete row snapshot missing".into())
        };
        let before: Value = rows(state.clone(), ws.clone())
            .await
            .map_err(|error: Box<dyn std::error::Error>| error.to_string())?;
        assert_eq!(
            before,
            json!({"workspace": 1, "calendar_sources": 1, "canvases": 1, "stage_artifacts": 1, "loom_folders": 1}),
            "every scoped surface wrote its row: {before}"
        );

        let denied = delete_workspace(State(state.clone()), Path(ws.clone()), other_headers)
            .await
            .expect_err("non-owner cannot delete");
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        let unchanged: Value = rows(state.clone(), ws.clone())
            .await
            .map_err(|error: Box<dyn std::error::Error>| error.to_string())?;
        assert_eq!(unchanged, before, "a denied delete leaves every row intact");

        let status = delete_workspace(State(state.clone()), Path(ws.clone()), headers.clone())
            .await
            .map_err(|(status, Json(body))| format!("owner delete: {status} {}", body.error))?;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let after: Value = rows(state.clone(), ws.clone())
            .await
            .map_err(|error: Box<dyn std::error::Error>| error.to_string())?;
        assert_eq!(
            after,
            json!({"workspace": 0, "calendar_sources": 0, "canvases": 0, "stage_artifacts": 0, "loom_folders": 0}),
            "the owner's workspace delete removes calendar, Stage, Canvas and Loom folder rows"
        );
        Ok(())
    }

    async fn mt172_search(
        state: &AppState,
        headers: &HeaderMap,
        ws: &str,
        query: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (status, found) = owned_route_json(
            crate::api::loom::routes(state.clone()),
            "POST",
            &format!("/workspaces/{ws}/loom/search-v2"),
            headers,
            Some(json!({"query": query})),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "search -> {found}");
        Ok(())
    }

    async fn mt172_note(
        state: &AppState,
        headers: &HeaderMap,
        ws: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (status, note) = owned_route_json(
            crate::api::loom::routes(state.clone()),
            "POST",
            &format!("/workspaces/{ws}/loom/blocks"),
            headers,
            Some(json!({"content_type": "note", "title": "Quasarfield note"})),
        )
        .await?;
        assert!(status.is_success(), "create note -> {status}: {note}");
        Ok(())
    }

    async fn mt172_delete_rows(
        state: &AppState,
        ws: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let mut rows = state
            .surreal
            .test_admin_query_bound(
                "LET $ws = type::record('workspaces', $workspace_id); \
                 RETURN { \
                   workspace: array::len(SELECT VALUE id FROM $ws), \
                   traces: array::len(SELECT VALUE id FROM knowledge_retrieval_traces WHERE workspace_id = $ws), \
                   result_sets: array::len(SELECT VALUE id FROM loom_search_result_sets WHERE workspace_id = $ws), \
                   results: array::len(SELECT VALUE id FROM loom_search_results WHERE workspace_id = $ws), \
                   receipts: array::len(SELECT VALUE id FROM kernel_event_ledger WHERE workspace_id = $workspace_id \
                     AND source_component = 'loom_search::surreal_search'), \
                   artifacts: array::len(SELECT VALUE id FROM protected_resources WHERE resource_kind = 'artifact' \
                     AND lifecycle_state = 'active' AND parent_resource_id.external_resource_id = $workspace_id) \
                 };"
                .to_owned(),
                json!({"workspace_id": ws}),
            )
            .await?
            .check()?;
        rows.take::<Option<Value>>(1)?
            .ok_or_else(|| "MT-172 delete row snapshot missing".into())
    }

    /// The row that a job registers for a stored artifact: child of the workspace, no grant.
    async fn mt172_job_artifact(
        state: &AppState,
        ws: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let artifact = Uuid::now_v7().to_string();
        state
            .surreal
            .test_admin_query_bound(
                "LET $parent = (SELECT * FROM protected_resources WHERE resource_kind = 'workspace' \
                   AND external_resource_id = $workspace_id)[0]; \
                 CREATE type::record('protected_resources', $artifact) SET resource_kind = 'artifact', \
                   external_resource_id = $artifact, owner_account_id = $parent.owner_account_id, \
                   created_by_principal_id = $parent.created_by_principal_id, \
                   access_space_id = $parent.access_space_id, parent_resource_id = $parent.id, schema_version = 1, \
                   lifecycle_state = 'active', policy_version = 1, classification = 'high', \
                   storage_locator_hash = $locator_hash, created_at = time::now(), updated_at = time::now();"
                    .to_owned(),
                json!({
                    "workspace_id": ws,
                    "locator_hash": sha256_hex(artifact.as_bytes()),
                    "artifact": artifact,
                }),
            )
            .await?
            .check()?;
        Ok(artifact)
    }

    /// MT-172: every search stores a trace, a result set and its results. They go with the workspace of the
    /// owner, the receipts in the ledger stay, and nothing of another workspace is touched.
    #[tokio::test]
    async fn mt172_owner_deletes_a_searched_workspace(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "mt172-search-owner").await?;
        let (_other, other_headers) =
            workspace_test_principal(&state, &binding, "mt172-search-other").await?;
        let ws = create_owned_test_workspace(&state, &headers).await?.id;
        let kept = create_owned_test_workspace(&state, &headers).await?.id;
        for workspace in [&ws, &kept] {
            mt172_note(&state, &headers, workspace).await?;
            mt172_search(&state, &headers, workspace, "Quasarfield").await?;
            mt172_search(&state, &headers, workspace, "zzyzxunmatched").await?;
        }
        let before = mt172_delete_rows(&state, &ws).await?;
        assert_eq!(before["traces"], json!(2), "{before}");
        assert_eq!(before["result_sets"], json!(2), "{before}");
        assert!(before["results"].as_i64().unwrap_or(0) >= 1, "{before}");
        assert_eq!(before["receipts"], json!(2), "{before}");
        let kept_before = mt172_delete_rows(&state, &kept).await?;

        let denied = delete_workspace(State(state.clone()), Path(ws.clone()), other_headers)
            .await
            .expect_err("a foreign person cannot delete");
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        assert_eq!(mt172_delete_rows(&state, &ws).await?, before);

        let status = delete_workspace(State(state.clone()), Path(ws.clone()), headers.clone())
            .await
            .map_err(|(status, Json(body))| format!("owner delete: {status} {}", body.error))?;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            mt172_delete_rows(&state, &ws).await?,
            json!({"workspace": 0, "traces": 0, "result_sets": 0, "results": 0, "receipts": 2, "artifacts": 0})
        );
        assert_eq!(mt172_delete_rows(&state, &kept).await?, kept_before);
        Ok(())
    }

    /// MT-172: a trace that is not from the search of this account still stops the delete.
    #[tokio::test]
    async fn mt172_other_traces_still_refuse_the_workspace_delete(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "mt172-trace-owner").await?;
        for change in [
            "CREATE type::record('knowledge_retrieval_traces', $trace) SET trace_id = $trace, \
               workspace_id = type::record('workspaces', $workspace_id), retrieval_mode = 'direct_load', \
               mode_reason = 'mt172 trace of another writer', decisions = [];",
            "UPDATE knowledge_retrieval_traces SET owner_account_id = $trace \
               WHERE workspace_id = type::record('workspaces', $workspace_id);",
        ] {
            let ws = create_owned_test_workspace(&state, &headers).await?.id;
            mt172_note(&state, &headers, &ws).await?;
            mt172_search(&state, &headers, &ws, "Quasarfield").await?;
            state
                .surreal
                .test_admin_query_bound(
                    change.to_owned(),
                    json!({"workspace_id": ws, "trace": Uuid::now_v7().to_string()}),
                )
                .await?
                .check()?;
            let before = mt172_delete_rows(&state, &ws).await?;
            let denied = delete_workspace(State(state.clone()), Path(ws.clone()), headers.clone())
                .await
                .expect_err("the other trace stops the delete");
            assert_eq!(denied.0, StatusCode::FORBIDDEN);
            assert_eq!(mt172_delete_rows(&state, &ws).await?, before);
        }
        Ok(())
    }

    /// The rows of a crash watcher that `person` registered for the workspace, with the only right it has.
    async fn mt172_watcher_of(
        state: &AppState,
        ws: &str,
        person: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        state
            .surreal
            .test_admin_query_bound(
                "LET $parent = (SELECT * FROM protected_resources WHERE resource_kind = 'workspace' \
                   AND external_resource_id = $workspace_id)[0]; \
                 LET $watcher = type::record('protected_resources', $watcher_id); \
                 LET $person = type::record('principals', $person_id); \
                 CREATE type::record('protected_resources', $watcher_id) SET resource_kind = 'palmistry_watcher', \
                   external_resource_id = $watcher_id, owner_account_id = $parent.owner_account_id, \
                   created_by_principal_id = $person, access_space_id = $parent.access_space_id, \
                   parent_resource_id = $parent.id, schema_version = 1, lifecycle_state = 'active', \
                   policy_version = 1, classification = 'account_private', storage_locator_hash = $locator_hash, \
                   created_at = time::now(), updated_at = time::now(); \
                 CREATE type::record('resource_grants', $watcher_id) SET account_id = $parent.owner_account_id, \
                   principal_id = $person, access_space_id = $parent.access_space_id, resource_id = $watcher, \
                   actions = ['reconcile'], capability_ids = ['diagnostics.watcher.adopt_existing'], \
                   delegation_chain = [], status = 'active', grant_version = 1, policy_version = 1, \
                   created_at = time::now(), updated_at = time::now();"
                    .to_owned(),
                json!({
                    "workspace_id": ws,
                    "person_id": person,
                    "watcher_id": Uuid::now_v7().to_string(),
                    "locator_hash": sha256_hex(ws.as_bytes()),
                }),
            )
            .await?
            .check()?;
        Ok(())
    }

    /// MT-172: an artifact that a job stored without any grant does not stop the owner. A grant of anybody on
    /// it does, and a foreign person is refused. A crash watcher that a colleague registered does not stop the owner.
    #[tokio::test]
    async fn mt172_owner_deletes_a_workspace_with_a_job_artifact(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) =
            workspace_test_principal(&state, &binding, "mt172-artifact-owner").await?;
        let (other, other_headers) =
            workspace_test_principal(&state, &binding, "mt172-artifact-other").await?;

        let shared = create_owned_test_workspace(&state, &headers).await?.id;
        let artifact = mt172_job_artifact(&state, &shared).await?;
        state
            .surreal
            .grant_resource(
                &other.identity.account_id,
                &other.identity.access_space_id,
                ResourceGrantSpec {
                    principal_id: other.identity.principal_id.clone(),
                    resource_id: artifact,
                    actions: vec![ResourceAction::Read],
                    capability_ids: vec!["fs.read".to_owned()],
                    expires_at: None,
                    delegation_chain: Vec::new(),
                },
            )
            .await?;
        let before = mt172_delete_rows(&state, &shared).await?;
        assert_eq!(before["artifacts"], json!(1), "{before}");
        let denied = delete_workspace(State(state.clone()), Path(shared.clone()), headers.clone())
            .await
            .expect_err("a grant of somebody else on the artifact stops the delete");
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        assert_eq!(mt172_delete_rows(&state, &shared).await?, before);

        let ws = create_owned_test_workspace(&state, &headers).await?.id;
        mt172_job_artifact(&state, &ws).await?;
        let colleague = state
            .surreal
            .provision_principal(
                "mt172-artifact-owner", "mt172-watcher-colleague", "human_account", "mt172-watcher-colleague",
                "Operator", &["fs.read".to_owned()], "mt172-artifact-owner",
                Some(&sha256_hex(binding.token.as_bytes())), std::time::Duration::from_secs(3600),
            )
            .await?
            .identity;
        assert_eq!(colleague.account_id, owner.identity.account_id, "a colleague of the same account");
        mt172_watcher_of(&state, &ws, &colleague.principal_id).await?;
        let denied = delete_workspace(State(state.clone()), Path(ws.clone()), other_headers)
            .await
            .expect_err("a foreign person cannot delete");
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        let status = delete_workspace(State(state.clone()), Path(ws.clone()), headers.clone())
            .await
            .map_err(|(status, Json(body))| format!("owner delete: {status} {}", body.error))?;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let after = mt172_delete_rows(&state, &ws).await?;
        assert_eq!(after["workspace"], json!(0), "{after}");
        assert_eq!(after["artifacts"], json!(1), "the resource row stays as for every kind: {after}");
        Ok(())
    }

    /// A note of the workspace and an Atelier item of `account` that is linked to it, written by the administrator.
    /// PUT /atelier/intake/items/:item_id/loom-projection links only a block with a source document or an asset and
    /// refuses a plain note; the delete does not look at that. The link by the route, to an imported file, is deleted in
    /// tests/atelier_loom_projection_api_tests.rs.
    async fn mt172_atelier_link(
        state: &AppState,
        headers: &HeaderMap,
        ws: &str,
        account: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (status, note) = owned_route_json(
            crate::api::loom::routes(state.clone()),
            "POST",
            &format!("/workspaces/{ws}/loom/blocks"),
            headers,
            Some(json!({"content_type": "note", "title": "Linked note"})),
        )
        .await?;
        assert!(status.is_success(), "create note -> {status}: {note}");
        state
            .surreal
            .test_admin_query_bound(
                "LET $owner = type::record('local_accounts', $account_id); \
                 LET $batch = rand::uuid(); \
                 LET $item = rand::uuid(); \
                 CREATE type::record('atelier_intake_batch', $batch) CONTENT { batch_id: $batch, \
                   owner_account_id: $owner, idempotency_key: <string>$batch, source_label: $workspace_id, \
                   source_ref: 'mt172', profile_mode: 'loose_profile' }; \
                 CREATE type::record('atelier_intake_item', $item) CONTENT { item_id: $item, owner_account_id: $owner, \
                   batch_id: type::record('atelier_intake_batch', $batch), source_path: 'mt172.png', \
                   file_name: 'mt172.png' }; \
                 CREATE type::record('atelier_intake_item_loom_projection', $item) CONTENT { \
                   item_id: type::record('atelier_intake_item', $item), owner_account_id: $owner, \
                   loom_block_id: type::record('loom_blocks', $block_id), \
                   workspace_id: type::record('workspaces', $workspace_id), linked_by: 'mt172' };"
                    .to_owned(),
                json!({
                    "account_id": account,
                    "workspace_id": ws,
                    "block_id": note["block_id"].as_str().ok_or("note block_id")?,
                }),
            )
            .await?
            .check()?;
        Ok(())
    }

    async fn mt172_link_rows(
        state: &AppState,
        ws: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let mut rows = state
            .surreal
            .test_admin_query_bound(
                "LET $ws = type::record('workspaces', $workspace_id); \
                 RETURN { \
                   workspace: array::len(SELECT VALUE id FROM $ws), \
                   blocks: array::len(SELECT VALUE id FROM loom_blocks WHERE workspace_id = $ws), \
                   links: array::len(SELECT VALUE id FROM atelier_intake_item_loom_projection WHERE workspace_id = $ws), \
                   items: array::len(SELECT VALUE id FROM atelier_intake_item WHERE batch_id.source_label = $workspace_id) \
                 };"
                .to_owned(),
                json!({"workspace_id": ws}),
            )
            .await?
            .check()?;
        rows.take::<Option<Value>>(1)?
            .ok_or_else(|| "MT-172 link row snapshot missing".into())
    }

    /// MT-172: links of Atelier items to blocks of the workspace, of the owner and of another account, go with the
    /// workspace and the items stay. A foreign person, and the owner without the delete right, are refused at the route,
    /// before the store; so these two parts do not prove the rule in the database.
    #[tokio::test]
    async fn mt172_owner_deletes_a_workspace_with_atelier_links(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (owner, headers) =
            workspace_test_principal(&state, &binding, "mt172-link-owner").await?;
        let (other, other_headers) =
            workspace_test_principal(&state, &binding, "mt172-link-other").await?;
        let ws = create_owned_test_workspace(&state, &headers).await?.id;
        let kept = create_owned_test_workspace(&state, &headers).await?.id;
        let linked = json!({"workspace": 1, "blocks": 2, "links": 2, "items": 2});
        for workspace in [&ws, &kept] {
            for account in [&owner.identity.account_id, &other.identity.account_id] {
                mt172_atelier_link(&state, &headers, workspace, account).await?;
            }
            assert_eq!(mt172_link_rows(&state, workspace).await?, linked);
        }

        let denied = delete_workspace(State(state.clone()), Path(ws.clone()), other_headers)
            .await
            .expect_err("a foreign person cannot delete, also with a link of its own");
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        assert_eq!(mt172_link_rows(&state, &ws).await?, linked);

        let status = delete_workspace(State(state.clone()), Path(ws.clone()), headers.clone())
            .await
            .map_err(|(status, Json(body))| format!("owner delete: {status} {}", body.error))?;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            mt172_link_rows(&state, &ws).await?,
            json!({"workspace": 0, "blocks": 0, "links": 0, "items": 2})
        );
        assert_eq!(mt172_link_rows(&state, &kept).await?, linked);

        state
            .surreal
            .test_admin_query_bound(
                "UPDATE resource_grants SET actions = array::complement(actions, ['delete']) \
                   WHERE resource_id.resource_kind = 'workspace' AND resource_id.external_resource_id = $workspace_id;"
                    .to_owned(),
                json!({"workspace_id": kept}),
            )
            .await?
            .check()?;
        let denied = delete_workspace(State(state.clone()), Path(kept.clone()), headers.clone())
            .await
            .expect_err("without the delete right the owner is refused");
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        assert_eq!(mt172_link_rows(&state, &kept).await?, linked);
        Ok(())
    }

    /// DX-172-SETTLEMENT-RECONCILE-01 negative: when the canonical reread cannot prove that the
    /// failed delete did not commit (the workspace row is gone, as after a commit), the writer
    /// fence is kept and every retry is refused; uncertainty is never resolved as no-commit.
    #[tokio::test]
    async fn owned_workspace_delete_retry_is_refused_while_reread_cannot_prove_no_commit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_, headers) =
            workspace_test_principal(&state, &binding, "workspace-reconcile-negative").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        state.surreal.test_admin_query("DEFINE EVENT OVERWRITE workspace_delete_proof_failure ON TABLE workspaces WHEN $event = 'DELETE' THEN { THROW 'INJECTED_WORKSPACE_DELETE_ROLLBACK'; };".to_owned()).await?;
        assert_eq!(
            delete_workspace(State(state.clone()), Path(workspace.id.clone()), headers.clone())
                .await
                .expect_err("injected cascade failure")
                .0,
            StatusCode::FORBIDDEN
        );
        // Canonical state as if the operation had committed: the workspace row is gone.
        state
            .surreal
            .test_admin_query(format!(
                "REMOVE EVENT workspace_delete_proof_failure ON TABLE workspaces; DELETE type::record('workspaces', '{}');",
                workspace.id
            ))
            .await?;
        for attempt in 0..2 {
            assert_eq!(
                delete_workspace(State(state.clone()), Path(workspace.id.clone()), headers.clone())
                    .await
                    .expect_err("retry must stay refused while the reread cannot prove no commit")
                    .0,
                StatusCode::FORBIDDEN,
                "retry {attempt}"
            );
        }
        // The refusal is the retained writer fence, not an authorization failure.
        assert!(matches!(
            state.surreal.authority_publication_read().await,
            Err(crate::storage::surreal::SurrealStorageError::TransactionSettlementPending { .. })
        ));
        Ok(())
    }

    /// Runs `delete` while a second writer commits the workspace's write anchor, as a FEMS write does, inside
    /// each of the first `conflicts` attempts. Returns the result and the number of attempts.
    ///
    /// An event in the store makes every attempt slow and visible: it takes a number from a sequence, which
    /// other connections see before the attempt commits, and then sleeps for 2.5 seconds.
    async fn delete_against_conflicts<T>(
        state: &AppState,
        workspace_id: &str,
        conflicts: u32,
        delete: impl std::future::Future<Output = T>,
    ) -> Result<(T, u32), Box<dyn std::error::Error>> {
        async fn next(state: &AppState) -> Result<i64, Box<dyn std::error::Error>> {
            let mut row = state
                .surreal
                .test_admin_query("RETURN sequence::nextval('workspace_delete_attempts');".to_owned())
                .await?;
            Ok(row.take::<Option<i64>>(0)?.ok_or("sequence value")?)
        }
        state
            .surreal
            .test_admin_query(
                "DEFINE SEQUENCE IF NOT EXISTS workspace_delete_attempts; \
                 DEFINE EVENT OVERWRITE workspace_delete_slow_attempt ON TABLE workspaces WHEN $event = 'DELETE' \
                 THEN { LET $attempt = sequence::nextval('workspace_delete_attempts'); sleep(2500ms); };"
                    .to_owned(),
            )
            .await?;
        let mut last = next(state).await?;
        let mut attempts = 0;
        let mut delete = Box::pin(delete);
        loop {
            let value = tokio::select! {
                biased;
                result = &mut delete => return Ok((result, attempts)),
                value = async {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    next(state).await
                } => value?,
            };
            // A number between two of ours belongs to an attempt that is now asleep, before its commit.
            if value > last + 1 {
                attempts += 1;
                if attempts <= conflicts {
                    state
                        .surreal
                        .test_admin_query_bound(
                            fems_memory::WORKSPACE_WRITE_ANCHOR_UPSERT.to_owned(),
                            json!({"anchor": {"key": workspace_id, "nonce": Uuid::now_v7().to_string()}}),
                        )
                        .await?;
                }
            }
            last = value;
        }
    }

    /// A commit conflict on an attempt slower than the 2 s of the retry policy is replayed: the delete ends in
    /// one deletion. A conflict that never ends stops at the policy's attempts and leaves the workspace whole.
    #[tokio::test]
    async fn owned_workspace_delete_replays_a_slow_conflict_and_stops_at_a_permanent_one(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        use crate::storage::surreal::retry::RetryPolicy;
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_, headers) =
            workspace_test_principal(&state, &binding, "workspace-delete-conflict").await?;
        let mut targets = Vec::new();
        for title in ["one slow conflict", "permanent conflict"] {
            let workspace = create_owned_test_workspace(&state, &headers).await?;
            let (status, created) = owned_route_json(
                crate::api::knowledge_documents::routes(state.clone()),
                "POST",
                "/knowledge/documents",
                &headers,
                Some(json!({
                    "workspace_id": workspace.id,
                    "title": title,
                    "content_json": {"type": "doc", "content": [{"type": "paragraph", "content": [{"type": "text", "text": title}]}]}
                })),
            )
            .await?;
            assert!(status.is_success(), "create rich document -> {status}: {created}");
            let document_id = created["document"]["rich_document_id"]
                .as_str()
                .ok_or("created rich_document_id")?
                .to_owned();
            let before = workspace_cascade_rows(&state, &workspace.id, &document_id).await?;
            assert_eq!((&before["workspace"], &before["documents"]), (&json!(1), &json!(1)), "{before}");
            targets.push((workspace.id, document_id, before));
        }

        let (slow, slow_document, _) = &targets[0];
        let (deleted, attempts) = delete_against_conflicts(
            &state,
            slow,
            1,
            delete_workspace(State(state.clone()), Path(slow.clone()), headers.clone()),
        )
        .await?;
        assert_eq!(
            deleted.map_err(|(status, Json(error))| format!("{status}: {}", error.error)),
            Ok(StatusCode::NO_CONTENT),
            "a slow first attempt that conflicts must be replayed (attempts: {attempts})"
        );
        assert_eq!(attempts, 2, "one conflict, one replay");
        let after = workspace_cascade_rows(&state, slow, slow_document).await?;
        assert_eq!((&after["workspace"], &after["documents"]), (&json!(0), &json!(0)), "{after}");

        let (permanent, permanent_document, before) = &targets[1];
        let authority = crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            ResourceKind::Workspace,
            permanent,
            ResourceAction::Delete,
        )
        .await
        .map_err(|_| "owner delete authority")?;
        let started = std::time::Instant::now();
        let (refused, attempts) = delete_against_conflicts(
            &state,
            permanent,
            u32::MAX,
            state.surreal.delete_account_workspace(&authority.record_user_scope, permanent),
        )
        .await?;
        let refused = refused.expect_err("a permanent conflict must not delete").to_string();
        assert!(refused.contains("Transaction conflict"), "{refused}");
        assert_eq!(attempts, RetryPolicy::CONTRACT.effective_maximum_attempts());
        assert!(started.elapsed() < state.surreal.config().statement_timeout());
        assert_eq!(
            workspace_cascade_rows(&state, permanent, permanent_document).await?,
            *before,
            "a refused delete leaves the workspace whole"
        );
        // The engine rejected every attempt, so the delete leaves no writer fence behind: another
        // session can still be revoked.
        let (other, _) =
            workspace_test_principal(&state, &binding, "workspace-delete-bystander").await?;
        state.surreal.revoke_session(&other.session.session_id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn owned_workspace_delete_rolls_back_source_and_grant_revocation_on_cascade_failure(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_, headers) =
            workspace_test_principal(&state, &binding, "workspace-rollback-owner").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        state.surreal.test_admin_query("DEFINE EVENT OVERWRITE workspace_delete_proof_failure ON TABLE workspaces WHEN $event = 'DELETE' THEN { THROW 'INJECTED_WORKSPACE_DELETE_ROLLBACK'; };".to_owned()).await?;
        assert_eq!(
            delete_workspace(
                State(state.clone()),
                Path(workspace.id.clone()),
                headers.clone()
            )
            .await
            .expect_err("injected cascade failure")
            .0,
            StatusCode::FORBIDDEN
        );
        assert!(state.storage.get_workspace(&workspace.id).await?.is_some());
        crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            ResourceKind::Workspace,
            &workspace.id,
            ResourceAction::Delete,
        )
        .await
        .map_err(|_| "rolled-back deletion must retain active grant")?;
        state
            .surreal
            .test_admin_query(
                "REMOVE EVENT workspace_delete_proof_failure ON TABLE workspaces;".to_owned(),
            )
            .await?;
        assert_eq!(
            delete_workspace(State(state.clone()), Path(workspace.id), headers)
                .await
                .map_err(|_| "retry deletion failed")?,
            StatusCode::NO_CONTENT
        );
        Ok(())
    }

    #[tokio::test]
    async fn verify_atelier_apply_provenance_accepts_matching_job_output(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = setup_state().await?;

        let doc_id = "doc-1".to_string();
        let doc_text = "Hello world\nSecond line";
        let role_id = "role-a".to_string();
        let selection = selection_v1(doc_text, 6, 11);
        let selection_len_utf8 = selection.end_utf8.saturating_sub(selection.start_utf8);

        let patchset = DocPatchsetV1 {
            schema_version: "hsk.doc_patchset@v1".to_string(),
            doc_id: doc_id.clone(),
            selection: selection.clone(),
            boundary_normalization: "disabled".to_string(),
            ops: vec![
                crate::ace::validators::atelier_scope::PatchOpV1::ReplaceRange {
                    range_utf8: crate::ace::validators::atelier_scope::RangeUtf8 {
                        start: 0,
                        end: selection_len_utf8,
                    },
                    insert_text: "earth".to_string(),
                },
            ],
            summary: None,
        };

        let job = state
            .storage
            .create_ai_job(NewAiJob {
                trace_id: Uuid::now_v7(),
                job_kind: JobKind::DocEdit,
                protocol_id: "atelier-doc-suggest-v1".into(),
                profile_id: "profile1".into(),
                capability_profile_id: "cap1".into(),
                access_mode: AccessMode::AnalysisOnly,
                safety_mode: SafetyMode::Normal,
                entity_refs: Vec::new(),
                planned_operations: Vec::new(),
                status_reason: "queued".to_string(),
                metrics: JobMetrics::zero(),
                job_inputs: Some(json!({
                    "doc_id": doc_id,
                    "role_id": role_id,
                    "selection": selection,
                })),
            })
            .await?;

        let suggestion_id = Uuid::now_v7().to_string();
        let output = json!({
            "schema_version": ATELIER_ROLE_SUGGESTIONS_SCHEMA_V1,
            "doc_id": "doc-1",
            "selection": patchset.selection.clone(),
            "by_role": [
                {
                    "role_id": "role-a",
                    "suggestions": [
                        {
                            "suggestion_id": suggestion_id.clone(),
                            "role_id": "role-a",
                            "contract_id": "ROLE:role-a:C:1",
                            "title": "Suggested edit",
                            "rationale": null,
                            "patchset": patchset.clone(),
                            "protocol_id": job.protocol_id.clone(),
                            "source_job_id": job.job_id,
                            "source_trace_id": job.trace_id,
                            "source_model_id": "test-model",
                        }
                    ]
                }
            ]
        });

        state
            .storage
            .update_ai_job_status(JobStatusUpdate {
                job_id: job.job_id,
                state: JobState::Completed,
                error_message: None,
                status_reason: "completed".into(),
                metrics: None,
                workflow_run_id: None,
                trace_id: Some(job.trace_id),
                job_outputs: Some(output),
            })
            .await?;

        let incoming = AtelierSuggestionToApplyV1 {
            role_id: "role-a".to_string(),
            suggestion_id: suggestion_id.clone(),
            source_job_id: job.job_id.to_string(),
            patchset: patchset.clone(),
        };

        let verified =
            verify_atelier_applied_suggestion_v1(&state, "doc-1", &patchset.selection, &incoming)
                .await
                .map_err(|(status, _body)| {
                    std::io::Error::new(
                        std::io::ErrorKind::Other,
                        format!("expected verification to succeed, got status {status}"),
                    )
                })?;

        assert_eq!(verified.role_id, "role-a");
        assert_eq!(verified.contract_id, "ROLE:role-a:C:1");
        assert_eq!(verified.suggestion_id, suggestion_id);
        assert_eq!(verified.source_job_id, job.job_id.to_string());
        assert_eq!(verified.source_trace_id, job.trace_id.to_string());
        assert_eq!(verified.source_model_id, "test-model");
        assert_eq!(verified.patchset, patchset);

        Ok(())
    }

    #[tokio::test]
    async fn verify_atelier_apply_provenance_rejects_selection_mismatch_as_stale(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = setup_state().await?;

        let doc_text = "Hello world\nSecond line";
        let selection = selection_v1(doc_text, 6, 11);
        let selection_len_utf8 = selection.end_utf8.saturating_sub(selection.start_utf8);

        let patchset = DocPatchsetV1 {
            schema_version: "hsk.doc_patchset@v1".to_string(),
            doc_id: "doc-1".to_string(),
            selection: selection.clone(),
            boundary_normalization: "disabled".to_string(),
            ops: vec![
                crate::ace::validators::atelier_scope::PatchOpV1::ReplaceRange {
                    range_utf8: crate::ace::validators::atelier_scope::RangeUtf8 {
                        start: 0,
                        end: selection_len_utf8,
                    },
                    insert_text: "earth".to_string(),
                },
            ],
            summary: None,
        };

        let job = state
            .storage
            .create_ai_job(NewAiJob {
                trace_id: Uuid::now_v7(),
                job_kind: JobKind::DocEdit,
                protocol_id: "atelier-doc-suggest-v1".into(),
                profile_id: "profile1".into(),
                capability_profile_id: "cap1".into(),
                access_mode: AccessMode::AnalysisOnly,
                safety_mode: SafetyMode::Normal,
                entity_refs: Vec::new(),
                planned_operations: Vec::new(),
                status_reason: "queued".to_string(),
                metrics: JobMetrics::zero(),
                job_inputs: Some(json!({"doc_id": "doc-1"})),
            })
            .await?;

        let suggestion_id = Uuid::now_v7().to_string();
        let output = json!({
            "schema_version": ATELIER_ROLE_SUGGESTIONS_SCHEMA_V1,
            "doc_id": "doc-1",
            "selection": patchset.selection.clone(),
            "by_role": [
                {
                    "role_id": "role-a",
                    "suggestions": [
                        {
                            "suggestion_id": suggestion_id.clone(),
                            "role_id": "role-a",
                            "contract_id": "ROLE:role-a:C:1",
                            "patchset": patchset.clone(),
                            "protocol_id": job.protocol_id.clone(),
                            "source_job_id": job.job_id,
                            "source_trace_id": job.trace_id,
                            "source_model_id": "test-model",
                        }
                    ]
                }
            ]
        });

        state
            .storage
            .update_ai_job_status(JobStatusUpdate {
                job_id: job.job_id,
                state: JobState::Completed,
                error_message: None,
                status_reason: "completed".into(),
                metrics: None,
                workflow_run_id: None,
                trace_id: Some(job.trace_id),
                job_outputs: Some(output),
            })
            .await?;

        let mut mismatched_selection = selection.clone();
        mismatched_selection.end_utf8 = mismatched_selection.end_utf8.saturating_add(1);

        let incoming = AtelierSuggestionToApplyV1 {
            role_id: "role-a".to_string(),
            suggestion_id,
            source_job_id: job.job_id.to_string(),
            patchset,
        };

        let Err((status, Json(err))) =
            verify_atelier_applied_suggestion_v1(&state, "doc-1", &mismatched_selection, &incoming)
                .await
        else {
            unreachable!("expected a selection mismatch error");
        };

        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(err.error, ERR_ATELIER_STALE_SELECTION);

        Ok(())
    }

    #[tokio::test]
    async fn verify_atelier_apply_provenance_rejects_patchset_mismatch_as_provenance_mismatch(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = setup_state().await?;

        let doc_text = "Hello world\nSecond line";
        let selection = selection_v1(doc_text, 6, 11);
        let selection_len_utf8 = selection.end_utf8.saturating_sub(selection.start_utf8);

        let patchset = DocPatchsetV1 {
            schema_version: "hsk.doc_patchset@v1".to_string(),
            doc_id: "doc-1".to_string(),
            selection: selection.clone(),
            boundary_normalization: "disabled".to_string(),
            ops: vec![
                crate::ace::validators::atelier_scope::PatchOpV1::ReplaceRange {
                    range_utf8: crate::ace::validators::atelier_scope::RangeUtf8 {
                        start: 0,
                        end: selection_len_utf8,
                    },
                    insert_text: "earth".to_string(),
                },
            ],
            summary: None,
        };

        let job = state
            .storage
            .create_ai_job(NewAiJob {
                trace_id: Uuid::now_v7(),
                job_kind: JobKind::DocEdit,
                protocol_id: "atelier-doc-suggest-v1".into(),
                profile_id: "profile1".into(),
                capability_profile_id: "cap1".into(),
                access_mode: AccessMode::AnalysisOnly,
                safety_mode: SafetyMode::Normal,
                entity_refs: Vec::new(),
                planned_operations: Vec::new(),
                status_reason: "queued".to_string(),
                metrics: JobMetrics::zero(),
                job_inputs: Some(json!({"doc_id": "doc-1"})),
            })
            .await?;

        let suggestion_id = Uuid::now_v7().to_string();
        let output = json!({
            "schema_version": ATELIER_ROLE_SUGGESTIONS_SCHEMA_V1,
            "doc_id": "doc-1",
            "selection": patchset.selection.clone(),
            "by_role": [
                {
                    "role_id": "role-a",
                    "suggestions": [
                        {
                            "suggestion_id": suggestion_id.clone(),
                            "role_id": "role-a",
                            "contract_id": "ROLE:role-a:C:1",
                            "patchset": patchset.clone(),
                            "protocol_id": job.protocol_id.clone(),
                            "source_job_id": job.job_id,
                            "source_trace_id": job.trace_id,
                            "source_model_id": "test-model",
                        }
                    ]
                }
            ]
        });

        state
            .storage
            .update_ai_job_status(JobStatusUpdate {
                job_id: job.job_id,
                state: JobState::Completed,
                error_message: None,
                status_reason: "completed".into(),
                metrics: None,
                workflow_run_id: None,
                trace_id: Some(job.trace_id),
                job_outputs: Some(output),
            })
            .await?;

        let mut mismatched_patchset = patchset.clone();
        if let Some(crate::ace::validators::atelier_scope::PatchOpV1::ReplaceRange {
            insert_text,
            ..
        }) = mismatched_patchset.ops.get_mut(0)
        {
            *insert_text = "mars".to_string();
        }

        let incoming = AtelierSuggestionToApplyV1 {
            role_id: "role-a".to_string(),
            suggestion_id,
            source_job_id: job.job_id.to_string(),
            patchset: mismatched_patchset,
        };

        let Err((status, Json(err))) =
            verify_atelier_applied_suggestion_v1(&state, "doc-1", &selection, &incoming).await
        else {
            unreachable!("expected a provenance mismatch error");
        };

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(err.error, ERR_ATELIER_PROVENANCE_MISMATCH);

        Ok(())
    }

    #[tokio::test]
    async fn replace_blocks_rejects_ai_when_context_missing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = setup_state().await?;

        let seed_ctx = WriteContext::human(Some("tester".into()));
        let workspace = state
            .storage
            .create_workspace(&seed_ctx, NewWorkspace { name: "w1".into() })
            .await?;
        let document = state
            .storage
            .create_document(
                &seed_ctx,
                NewDocument {
                    workspace_id: workspace.id,
                    title: "Doc".into(),
                },
            )
            .await?;

        let payload = UpsertBlocksRequest {
            blocks: vec![crate::models::IncomingBlock {
                id: None,
                kind: "paragraph".into(),
                sequence: 0,
                raw_content: "hello".into(),
                display_content: None,
                derived_content: None,
            }],
        };

        let mut headers = HeaderMap::new();
        headers.insert(HSK_HEADER_ACTOR_KIND, "AI".parse()?);

        let result = replace_blocks(
            State(state.clone()),
            Path(document.id),
            headers,
            Json(payload),
        )
        .await;

        let Err((status, Json(err))) = result else {
            unreachable!("expected replace_blocks to be rejected");
        };
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(err.error, "HSK-403-SILENT-EDIT");

        let diagnostics = state
            .diagnostics
            .list_diagnostics(DiagFilter::default())
            .await?;
        let silent_edit_diag = diagnostics
            .into_iter()
            .find(|diag| diag.code.as_deref() == Some("HSK-403-SILENT-EDIT"))
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "expected a recorded diagnostic for HSK-403-SILENT-EDIT",
                )
            })?;

        let diagnostic_id = silent_edit_diag.id.to_string();
        let events = state
            .flight_recorder
            .list_events(EventFilter::default())
            .await?;
        let maybe_event = events.iter().find(|event| {
            event.event_type == FlightRecorderEventType::Diagnostic
                && event.payload.get("diagnostic_id").and_then(|v| v.as_str())
                    == Some(diagnostic_id.as_str())
        });
        assert!(
            maybe_event.is_some(),
            "expected FR-EVT-003 Diagnostic event with payload.diagnostic_id matching the recorded diagnostic"
        );
        if let Some(event) = maybe_event {
            assert!(
                event.payload.get("title").is_none() && event.payload.get("message").is_none(),
                "FR-EVT-003 payload must not duplicate full diagnostic fields"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn replace_blocks_accepts_ai_and_persists_traceability(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = setup_state().await?;

        let seed_ctx = WriteContext::human(Some("tester".into()));
        let workspace = state
            .storage
            .create_workspace(&seed_ctx, NewWorkspace { name: "w1".into() })
            .await?;
        let document = state
            .storage
            .create_document(
                &seed_ctx,
                NewDocument {
                    workspace_id: workspace.id,
                    title: "Doc".into(),
                },
            )
            .await?;

        let job = state
            .storage
            .create_ai_job(NewAiJob {
                trace_id: Uuid::now_v7(),
                job_kind: JobKind::WorkflowRun,
                protocol_id: "p1".into(),
                profile_id: "profile1".into(),
                capability_profile_id: "cap1".into(),
                access_mode: AccessMode::AnalysisOnly,
                safety_mode: SafetyMode::Normal,
                entity_refs: vec![EntityRef {
                    entity_id: document.id.clone(),
                    entity_kind: "document".into(),
                }],
                planned_operations: vec![PlannedOperation {
                    op_type: crate::storage::OperationType::Write,
                    target: EntityRef {
                        entity_id: document.id.clone(),
                        entity_kind: "document".into(),
                    },
                    description: None,
                }],
                status_reason: "queued".to_string(),
                metrics: JobMetrics::zero(),
                job_inputs: Some(json!({"input": true})),
            })
            .await?;
        let run = state
            .storage
            .create_workflow_run(job.job_id, JobState::Queued, None)
            .await?;
        state
            .storage
            .update_ai_job_status(JobStatusUpdate {
                job_id: job.job_id,
                state: JobState::Running,
                error_message: None,
                status_reason: "running".into(),
                metrics: None,
                workflow_run_id: Some(run.id),
                trace_id: None,
                job_outputs: None,
            })
            .await?;

        let payload = UpsertBlocksRequest {
            blocks: vec![crate::models::IncomingBlock {
                id: None,
                kind: "paragraph".into(),
                sequence: 0,
                raw_content: "hello".into(),
                display_content: None,
                derived_content: None,
            }],
        };

        let mut headers = HeaderMap::new();
        headers.insert(HSK_HEADER_ACTOR_KIND, "AI".parse()?);
        headers.insert(HSK_HEADER_JOB_ID, job.job_id.to_string().parse()?);
        headers.insert(HSK_HEADER_WORKFLOW_ID, run.id.to_string().parse()?);

        let result = replace_blocks(
            State(state.clone()),
            Path(document.id.clone()),
            headers,
            Json(payload),
        )
        .await;
        assert!(
            result.is_ok(),
            "expected replace_blocks to accept a valid AI write context"
        );

        let blocks = state.storage.get_blocks(&document.id).await?;
        assert_eq!(blocks.len(), 1, "expected one inserted block");

        Ok(())
    }

    /// MT-258 saved-search durability: the search-bookmarks route must persist to
    /// the durable store + EventLedger (NOT localStorage), survive a re-read, replace the
    /// blob on a second save, reject a malformed blob, and emit a kernel
    /// EventLedger receipt per save. This proves saved searches are canonical
    /// state and the UI is a projection.
    #[tokio::test]
    async fn mt258_search_bookmarks_persist_to_surreal_and_event_ledger(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::kernel::KernelEventType;

        let (state, _store) = setup_state().await?;
        let workspace = state
            .storage
            .create_workspace(
                &WriteContext::human(Some("tester".into())),
                NewWorkspace {
                    name: "search-bookmark-ws".into(),
                },
            )
            .await?;
        let workspace_id = workspace.id.clone();

        // No saved searches yet: GET returns an empty projection.
        let empty =
            get_workspace_search_bookmarks(State(state.clone()), Path(workspace_id.clone()))
                .await
                .map_err(|(status, Json(body))| format!("get failed {status}: {}", body.error))?
                .0;
        assert!(
            empty.bookmark_state.is_none(),
            "fresh workspace has no saved searches"
        );

        let bookmark = json!({
            "schema_id": "hsk.workspace_search_bookmark_state@1",
            "bookmarks": [{
                "id": "bm-1",
                "label": "TODO blocks",
                "query": "TODO",
                "kind": "all",
                "tagFilter": "",
                "pathFilter": "",
                "caseSensitive": false,
                "wholeWord": true,
                "isRegex": false,
                "savedAt": "2026-06-17T00:00:00Z"
            }]
        });
        let saved = save_workspace_search_bookmarks(
            State(state.clone()),
            Path(workspace_id.clone()),
            Json(SaveWorkspaceSearchBookmarksRequest {
                bookmark_state: bookmark.clone(),
            }),
        )
        .await
        .map_err(|(status, Json(body))| format!("save failed {status}: {}", body.error))?
        .0;
        let first_event_id = saved
            .event_ledger_event_id
            .clone()
            .expect("save returns an EventLedger receipt id");
        assert!(!first_event_id.trim().is_empty());

        // Re-read straight from the embedded store (new GET) confirms durability.
        let reread =
            get_workspace_search_bookmarks(State(state.clone()), Path(workspace_id.clone()))
                .await
                .map_err(|(status, Json(body))| format!("re-read failed {status}: {}", body.error))?
                .0;
        assert_eq!(
            reread.bookmark_state.as_ref(),
            Some(&bookmark),
            "saved searches must round-trip through the embedded store"
        );

        // Second save replaces the blob (the route is the canonical authority).
        let updated = json!({
            "schema_id": "hsk.workspace_search_bookmark_state@1",
            "bookmarks": []
        });
        let cleared = save_workspace_search_bookmarks(
            State(state.clone()),
            Path(workspace_id.clone()),
            Json(SaveWorkspaceSearchBookmarksRequest {
                bookmark_state: updated.clone(),
            }),
        )
        .await
        .map_err(|(status, Json(body))| format!("update failed {status}: {}", body.error))?
        .0;
        assert_eq!(cleared.bookmark_state.as_ref(), Some(&updated));
        assert_ne!(
            cleared.event_ledger_event_id, saved.event_ledger_event_id,
            "each save must append a fresh EventLedger receipt"
        );

        // A malformed blob (missing required schema_id) is rejected, not stored.
        let bad = save_workspace_search_bookmarks(
            State(state.clone()),
            Path(workspace_id.clone()),
            Json(SaveWorkspaceSearchBookmarksRequest {
                bookmark_state: json!({ "bookmarks": [] }),
            }),
        )
        .await;
        assert!(bad.is_err(), "blob without schema_id must be rejected");

        // The EventLedger holds a durable receipt for this workspace aggregate.
        let events = state
            .storage
            .list_kernel_events_for_aggregate("workspace_search_bookmark_state", &workspace_id)
            .await?;
        let receipts: Vec<_> = events
            .iter()
            .filter(|event| {
                event.event_type == KernelEventType::KnowledgeWorkspaceSearchBookmarkStateRecorded
            })
            .collect();
        assert!(
            receipts.len() >= 2,
            "two successful saves must yield at least two EventLedger receipts, got {}",
            receipts.len()
        );

        Ok(())
    }
}
