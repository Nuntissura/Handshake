use crate::{
    jobs::{create_job, create_job_from_input, JobError},
    models::{AiJob, ErrorResponse, JobKind, WorkflowRun},
    storage::{AccessMode, EntityRef, JobMetrics, JobState, NewAiJob, SafetyMode},
    workflows::{record_cloud_escalation_consent_v0_4, WorkflowError},
    AppState,
};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::str::FromStr;
use tracing::Instrument;
use uuid::Uuid;

type ApiError = (StatusCode, Json<ErrorResponse>);

const FEMS_PROTOCOL_MEMORY_EXTRACT_V0_1: &str = "memory_extract_v0.1";
const FEMS_PROTOCOL_MEMORY_CONSOLIDATE_V0_1: &str = "memory_consolidate_v0.1";
const FEMS_PROTOCOL_MEMORY_FORGET_V0_1: &str = "memory_forget_v0.1";
const FEMS_PROTOCOL_MEMORY_HYGIENE_V0_1: &str = "memory_hygiene_v0.1";

fn is_fems_protocol(protocol_id: &str) -> bool {
    matches!(
        protocol_id,
        FEMS_PROTOCOL_MEMORY_EXTRACT_V0_1
            | FEMS_PROTOCOL_MEMORY_CONSOLIDATE_V0_1
            | FEMS_PROTOCOL_MEMORY_FORGET_V0_1
            | FEMS_PROTOCOL_MEMORY_HYGIENE_V0_1
    )
}

#[derive(Debug)]
enum ParseJobKindRequestError {
    ContractMismatch {
        job_kind: String,
        protocol_id: String,
    },
    InvalidJobKind(crate::storage::StorageError),
}

impl std::fmt::Display for ParseJobKindRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseJobKindRequestError::ContractMismatch {
                job_kind,
                protocol_id: _,
            } => {
                write!(
                    f,
                    "invalid job contract: job_kind {job_kind} requires matching protocol_id"
                )
            }
            ParseJobKindRequestError::InvalidJobKind(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for ParseJobKindRequestError {}

fn parse_job_kind_request(
    job_kind: &str,
    protocol_id: &str,
) -> Result<JobKind, ParseJobKindRequestError> {
    let trimmed = job_kind.trim();
    if is_fems_protocol(trimmed) {
        if trimmed != protocol_id {
            return Err(ParseJobKindRequestError::ContractMismatch {
                job_kind: trimmed.to_string(),
                protocol_id: protocol_id.to_string(),
            });
        }
        return Ok(JobKind::WorkflowRun);
    }

    JobKind::from_str(trimmed).map_err(ParseJobKindRequestError::InvalidJobKind)
}

fn parse_job_kind_filter(job_kind: &str) -> Result<JobKind, String> {
    let trimmed = job_kind.trim();
    if is_fems_protocol(trimmed) {
        return Ok(JobKind::WorkflowRun);
    }
    JobKind::from_str(trimmed).map_err(|e| e.to_string())
}

fn job_not_resumable() -> ApiError {
    (
        StatusCode::CONFLICT,
        Json(ErrorResponse {
            error: "HSK-409-JOB-NOT-RESUMABLE",
        }),
    )
}

/// The optional body of `POST /jobs/:id/resume`. MT-208: a micro-task step whose outcome is not proven
/// runs again only when the signed-in person names its attempt here.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResumeJobRequest {
    #[serde(default)]
    retry_unconfirmed_attempt: Option<uuid::Uuid>,
}

fn job_not_awaiting_user_consent() -> ApiError {
    (
        StatusCode::CONFLICT,
        Json(ErrorResponse {
            error: "HSK-409-JOB-NOT-AWAITING-USER",
        }),
    )
}

fn workflow_error(err: WorkflowError) -> ApiError {
    if let WorkflowError::Terminal(code) = &err {
        if code == crate::workflows::JOB_ALREADY_RUNNING || code == crate::workflows::JOB_ALREADY_ENDED {
            return job_not_resumable();
        }
        if code == crate::workflows::JOB_NOT_STOPPABLE {
            return (StatusCode::CONFLICT, Json(ErrorResponse { error: crate::workflows::JOB_NOT_STOPPABLE }));
        }
        if code == crate::workflows::ATTEMPT_NOT_UNCONFIRMED {
            return (
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    error: crate::workflows::ATTEMPT_NOT_UNCONFIRMED,
                }),
            );
        }
    }
    tracing::error!(target: "handshake_core", error = %err, "jobs_api_workflow_error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: "HSK-500-WORKFLOW",
        }),
    )
}

#[derive(Deserialize)]
pub struct CreateJobRequest {
    pub job_kind: String,
    pub protocol_id: String,
    #[serde(default)]
    pub doc_id: Option<String>,
    #[serde(default)]
    pub job_inputs: Option<Value>,
    /// MT-158/MT-159: the workspace the job is authorized against (falls back to
    /// `job_inputs.workspace_id` / `job_inputs.wsid`).
    #[serde(default)]
    pub workspace_id: Option<String>,
}

/// MT-158/MT-159 (Master Spec 02-system-architecture.md:2758/:2759/:2773): the constant denial for
/// every job request that is anonymous, names no workspace, is not authorized on it, or names a job
/// the account cannot see (indistinguishable from an unknown id).
fn job_denied() -> JobRouteError {
    JobRouteError::Denied
}

/// Error of the job-creation routes. `Message` keeps the previous plain-text body shape of the
/// non-Locus paths; `Denied` is the MT-158 constant denial; `StoreFault` is a fault of the store,
/// logged where it was found.
#[derive(Debug)]
pub enum JobRouteError {
    Message(String),
    Denied,
    StoreFault,
}

impl std::fmt::Display for JobRouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobRouteError::Message(message) => f.write_str(message),
            JobRouteError::Denied => f.write_str("HSK-403-PROTECTED-RESOURCE"),
            JobRouteError::StoreFault => f.write_str("HSK-500-DB"),
        }
    }
}

impl std::error::Error for JobRouteError {}

impl IntoResponse for JobRouteError {
    fn into_response(self) -> Response {
        match self {
            JobRouteError::Message(message) => message.into_response(),
            JobRouteError::Denied => crate::api::authority::constant_denial().into_response(),
            JobRouteError::StoreFault => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "HSK-500-DB",
                }),
            )
                .into_response(),
        }
    }
}

/// The job route's form of an answer that `api::authority` already decided and logged.
fn refusal_or_fault((status, _): (StatusCode, Json<Value>)) -> JobRouteError {
    if status.is_server_error() {
        JobRouteError::StoreFault
    } else {
        JobRouteError::Denied
    }
}

/// The admission form of a [`JobRouteError`]: a fault of the store stays one, with the fixed word of
/// the job routes as its text.
fn admission_error(error: JobRouteError) -> crate::jobs::JobAdmissionError {
    use crate::jobs::JobAdmissionError;
    match error {
        JobRouteError::Denied => JobAdmissionError::Denied,
        JobRouteError::StoreFault => JobAdmissionError::Storage(
            crate::storage::StorageError::Database(error.to_string()),
        ),
        JobRouteError::Message(_) => JobAdmissionError::InvalidCommand("invalid job input"),
    }
}

fn request_workspace(payload: &CreateJobRequest) -> Option<String> {
    payload
        .workspace_id
        .clone()
        .or_else(|| {
            payload.job_inputs.as_ref().and_then(|inputs| {
                inputs
                    .get("workspace_id")
                    .or_else(|| inputs.get("wsid"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
        })
        .map(|workspace| workspace.trim().to_owned())
        .filter(|workspace| !workspace.is_empty())
}

/// MT-158/MT-159: authorizes a job on its workspace (fs.write) BEFORE any table access and returns
/// the workspace id plus the account's record-user scope the job must be created and run under.
async fn job_workspace_authority(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: Option<String>,
    action: crate::storage::surreal::resource_authority::ResourceAction,
) -> Result<
    (
        String,
        crate::storage::surreal::resource_authority::RecordUserScope,
    ),
    JobRouteError,
> {
    let (workspace_id, authority) =
        job_workspace_context(state, headers, workspace_id, action).await?;
    Ok((workspace_id, authority.record_user_scope))
}

/// [`job_workspace_authority`] keeping the whole authorization context (the authenticated
/// principal, account and session) for writes that record who acted.
async fn job_workspace_context(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: Option<String>,
    action: crate::storage::surreal::resource_authority::ResourceAction,
) -> Result<(String, crate::api::authority::AuthorizedResourceContext), JobRouteError> {
    let workspace_id = workspace_id.ok_or_else(job_denied)?;
    let authority = crate::api::authority::authorize_request_or_fault(
        "jobs.workspace_rights",
        state,
        headers,
        "fs.write",
        crate::storage::surreal::resource_authority::ResourceKind::Workspace,
        &workspace_id,
        action,
    )
    .await
    .map_err(refusal_or_fault)?;
    Ok((workspace_id, authority))
}

/// MT-159: the account session's record-user scope (no workspace) for reading jobs. The `ai_jobs`
/// select predicate (`fn::mt154_job_access`) then admits only jobs of workspaces the session reads.
async fn job_session_scope(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<crate::storage::surreal::resource_authority::RecordUserScope, JobRouteError> {
    crate::api::authority::authorize_account_session(
        state,
        headers,
        "fs.read",
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await
    .map(|authority| authority.record_user_scope)
    .map_err(|_| job_denied())
}

/// MT-159 (02:2759): resolves a job as the account record user. An unknown id and another account's
/// job are the same constant denial; a fault of the store is a 500.
async fn visible_job(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<AiJob, JobRouteError> {
    let scope = job_session_scope(state, headers).await?;
    let read = state
        .surreal
        .with_record_user_scope(scope.clone(), state.storage.get_ai_job(id))
        .await;
    match read {
        Ok(job) => Ok(job),
        Err(error) => Err(refusal_or_fault(
            crate::api::authority::read_refusal_or_fault(&state.surreal, &scope, "jobs.read", &error)
                .await,
        )),
    }
}

fn job_workspace(job: &AiJob) -> Option<String> {
    let mut workspaces = job
        .entity_refs
        .iter()
        .filter(|entity| entity.entity_kind == "workspace")
        .map(|entity| entity.entity_id.clone());
    let workspace = workspaces.next()?;
    workspaces.next().is_none().then_some(workspace)
}

async fn job_artifact_publication_authority(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: &str,
) -> Result<
    std::sync::Arc<
        crate::storage::surreal::resource_authority::WorkspaceArtifactPublicationAuthorization,
    >,
    JobRouteError,
> {
    let session = crate::api::authority::authenticated_session_credentials(state, headers)
        .await
        .map_err(|_| job_denied())?;
    let operation_id = uuid::Uuid::now_v7();
    state
        .surreal
        .capture_workspace_artifact_publication_authorization(
            operation_id,
            &state.capability_registry,
            crate::storage::surreal::resource_authority::RoleAuthorityAuthInput::new(
                session.session_token,
                session.channel_binding_hash,
            ),
            workspace_id,
        )
        .await
        .map_err(|_| job_denied())
}

#[derive(Deserialize)]
pub struct CloudEscalationConsentRequest {
    pub request_id: String,
    pub approved: bool,
    /// Client-supplied selector only (Master Spec 02-system-architecture.md:2774). The recorded
    /// consent names the authenticated session's principal, never this value.
    pub user_id: String,
    #[serde(default)]
    pub ui_surface: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

// We will improve error handling later. For now, we combine the possible
// errors from the jobs and workflows modules.
#[derive(Debug)]
pub enum ApiJobError {
    Job(JobError),
    Workflow(WorkflowError),
}

impl From<JobError> for ApiJobError {
    fn from(err: JobError) -> Self {
        ApiJobError::Job(err)
    }
}
impl From<WorkflowError> for ApiJobError {
    fn from(err: WorkflowError) -> Self {
        ApiJobError::Workflow(err)
    }
}

/// Runs a request that starts or continues a job in a task of its own and waits for its answer. Most
/// kinds of jobs run inside this request, and the server drops a request whose caller goes away: a time
/// limit of the caller would end the job in the middle and leave it as running.
///
/// The whole request moves into the task: the proof of the login, the workspace right and the scope of the
/// user are made and kept there, as before. From outside it takes along the capability registry and the
/// tracing span, all that surrounds these routes. Every access to the store signs in again with the session
/// of the request, so a sign-out in the meantime is refused in the task too.
///
/// While the caller waits, nothing ends the run that did not end it before. A run without a caller ends when
/// its mount ends: at a change of workspace and at the end of the backend.
async fn in_own_task(
    mount: Option<Extension<super::MountedStreamsEnd>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // Dropped together with this function when the caller goes away.
    let (_caller, caller_gone) = tokio::sync::oneshot::channel::<()>();
    let run = crate::storage::surreal::with_captured_capability_registry(
        crate::storage::surreal::configured_capability_registry(),
        next.run(request),
    );
    let nobody_waits_at_the_end = async move {
        let _ = caller_gone.await;
        match mount {
            Some(Extension(mount)) => mount.reached().await,
            None => std::future::pending().await,
        }
    };
    let task = tokio::spawn(
        async move {
            tokio::select! {
                answer = run => Some(answer),
                () = nobody_waits_at_the_end => None,
            }
        }
        .in_current_span(),
    );
    match task.await {
        Ok(Some(answer)) => answer,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        // No caller reads this one: the run ended without a caller, or the runtime itself ends.
        Ok(None) | Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route("/jobs", post(create_new_job))
        .route("/jobs/:id/resume", post(resume_job))
        .route("/jobs/:id/cancel", post(cancel_job))
        // Only the three routes above.
        .route_layer(axum::middleware::from_fn(in_own_task))
        .route("/jobs", get(list_jobs))
        .route("/jobs/:id", get(get_job))
        .route(
            "/jobs/:id/cloud_escalation/consent",
            post(record_cloud_escalation_consent),
        )
        .with_state(state)
}

/// The document that the job names. The runner of `doc_summarize` and `doc_edit` reads the one in
/// `job_inputs.doc_id` and ends as completed when that names none, so these two kinds are refused
/// unless it names a document and `doc_id` names no other. For every other kind `doc_id` alone counts.
fn job_document<'a>(
    payload: &'a CreateJobRequest,
    job_kind: &JobKind,
) -> Result<Option<&'a str>, JobRouteError> {
    let named = payload.doc_id.as_deref();
    if !matches!(job_kind, JobKind::DocSummarize | JobKind::DocEdit) {
        return Ok(named);
    }
    let read = match payload.job_inputs.as_ref() {
        Some(inputs) => inputs.get("doc_id").and_then(Value::as_str),
        None => named,
    };
    match read {
        Some(read) if named.unwrap_or(read) == read => Ok(Some(read)),
        _ => Err(job_denied()),
    }
}

async fn prepare_job_input(
    state: &AppState,
    payload: &CreateJobRequest,
    workspace_id: String,
    job_kind: JobKind,
    capability_profile_id: String,
) -> Result<NewAiJob, JobRouteError> {
    // A model run takes the session that its inputs name. The lasting chat session of a person is no model run.
    if ["session_id", "parent_session_id"].iter().any(|field| {
        payload.job_inputs.as_ref()
            .and_then(|inputs| inputs.get(field)?.as_str())
            .is_some_and(super::own_chat_session::is_chat_session_id)
    }) {
        return Err(job_denied());
    }
    let mut entity_refs = vec![EntityRef {
        entity_id: workspace_id.clone(),
        entity_kind: "workspace".to_string(),
    }];
    if let Some(doc_id) = job_document(payload, &job_kind)? {
        let doc = state
            .storage
            .get_document(doc_id)
            .await
            .map_err(|_| job_denied())?;
        if doc.workspace_id != workspace_id {
            return Err(job_denied());
        }
        entity_refs.push(EntityRef {
            entity_id: doc.id,
            entity_kind: "document".to_string(),
        });
    }
    Ok(NewAiJob {
        trace_id: uuid::Uuid::now_v7(),
        job_kind,
        protocol_id: payload.protocol_id.clone(),
        profile_id: "default".to_string(),
        capability_profile_id,
        access_mode: AccessMode::AnalysisOnly,
        safety_mode: SafetyMode::Normal,
        entity_refs,
        planned_operations: Vec::new(),
        status_reason: "queued".to_string(),
        metrics: JobMetrics::zero(),
        job_inputs: payload
            .job_inputs
            .clone()
            .or_else(|| payload.doc_id.as_ref().map(|id| json!({ "doc_id": id }))),
    })
}

pub async fn prepare_job_admission(
    state: std::sync::Arc<AppState>,
    headers: HeaderMap,
    payload: CreateJobRequest,
) -> Result<crate::jobs::JobAdmission, crate::jobs::JobAdmissionError> {
    use crate::jobs::JobAdmissionError;
    let job_kind = parse_job_kind_request(&payload.job_kind, &payload.protocol_id)
        .map_err(|_| JobAdmissionError::InvalidCommand("invalid job kind or protocol"))?;
    let session = crate::api::authority::authenticated_session_credentials(&state, &headers)
        .await
        .map_err(|_| JobAdmissionError::Denied)?;
    let (workspace_id, scope) = job_workspace_authority(
        &state,
        &headers,
        request_workspace(&payload),
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await
    .map_err(admission_error)?;
    let profile_kind = if matches!(job_kind, JobKind::ModelRun) {
        JobKind::WorkflowRun
    } else {
        job_kind.clone()
    };
    let profile_id = state
        .capability_registry
        .profile_for_job_request(profile_kind.as_str(), &payload.protocol_id)
        .map_err(|_| JobAdmissionError::InvalidCommand("capability profile unavailable"))?
        .id
        .clone();
    let input = state
        .surreal
        .with_record_user_scope(
            scope,
            prepare_job_input(&state, &payload, workspace_id, job_kind, profile_id),
        )
        .await
        .map_err(admission_error)?;
    crate::jobs::prepare_job_admission(state, session, input).await
}

/// This is the API handler. It receives a request, calls the jobs and
/// workflows modules, and returns a response.
///
/// MT-158/MT-159 (02:2758/:2773): every job kind requires the account session and the named
/// workspace's write grant, checked before any table access; the job row and its run are written
/// by that account's record user (the spawned run re-enters the captured account authority,
/// workflows.rs start_workflow_for_job). Non-denial error bodies keep their previous plain-text
/// shape.
async fn create_new_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<CreateJobRequest>,
) -> Result<Json<WorkflowRun>, JobRouteError> {
    let job_kind = parse_job_kind_request(payload.job_kind.as_str(), payload.protocol_id.as_str())
        .map_err(|e| JobRouteError::Message(e.to_string()))?;

    let (workspace_id, record_user_scope) = job_workspace_authority(
        &state,
        &headers,
        request_workspace(&payload),
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;

    let capability_job_kind = if matches!(job_kind, JobKind::ModelRun) {
        JobKind::WorkflowRun
    } else {
        job_kind.clone()
    };

    let capability_profile_id = state
        .capability_registry
        .profile_for_job_request(capability_job_kind.as_str(), payload.protocol_id.as_str())
        .map_err(|e| JobRouteError::Message(e.to_string()))?;

    let workflow_run = state
        .surreal
        .with_record_user_scope(record_user_scope, async {
            let memory_workspace_id = workspace_id.clone();
            let input = prepare_job_input(
                &state,
                &payload,
                workspace_id,
                job_kind,
                capability_profile_id.id.clone(),
            )
            .await?;
            let memory_pack_authority = if crate::workflows::fems_memory_pack_persistence_required(
                &input.job_kind,
                &input.protocol_id,
                input.job_inputs.as_ref(),
                None,
            )
            .map_err(|error| JobRouteError::Message(error.to_string()))?
            {
                use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
                let original = crate::api::authority::authorize_request(
                    &state,
                    &headers,
                    "fs.write",
                    ResourceKind::Workspace,
                    &memory_workspace_id,
                    ResourceAction::Create,
                )
                .await
                .map_err(|_| job_denied())?;
                let child = crate::api::authority::authorize_request(
                    &state,
                    &headers,
                    "memory.commit",
                    ResourceKind::MemoryPack,
                    &memory_workspace_id,
                    ResourceAction::Create,
                )
                .await
                .map_err(|_| job_denied())?;
                if child.account_id != original.account_id
                    || child.principal_id != original.principal_id
                    || child.session_id != original.session_id
                    || child.access_space_id != original.access_space_id
                    || child.record_user_scope.session_token
                        != original.record_user_scope.session_token
                    || child.record_user_scope.channel_binding_hash
                        != original.record_user_scope.channel_binding_hash
                    || child.delegation_chain != original.delegation_chain
                {
                    return Err(job_denied());
                }
                Some(crate::workflows::WorkflowMemoryPackAuthority::from_authorized(child))
            } else {
                None
            };
            let artifact_authority = if matches!(&input.job_kind, JobKind::SpecRouter) {
                Some(
                    job_artifact_publication_authority(&state, &headers, &memory_workspace_id)
                        .await?,
                )
            } else {
                None
            };
            let job = create_job_from_input(&state, input)
                .await
                .map_err(|error| match error {
                    JobError::Storage(crate::storage::StorageError::Guard(
                        "HSK-403-PROTECTED-RESOURCE",
                    )) => job_denied(),
                    other => JobRouteError::Message(other.to_string()),
                })?;
            let run = match artifact_authority {
                Some(authority) => {
                    crate::workflows::start_workflow_for_job_with_artifact_authority(
                        &state,
                        job,
                        memory_pack_authority,
                        authority,
                    )
                    .await
                }
                None => {
                    crate::workflows::start_workflow_for_job(&state, job, memory_pack_authority)
                        .await
                }
            };
            run.map_err(|e| JobRouteError::Message(e.to_string()))
        })
        .await?;

    Ok(Json(workflow_run))
}

async fn get_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<AiJob>, JobRouteError> {
    Ok(Json(visible_job(&state, &headers, &id).await?))
}

async fn resume_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<WorkflowRun>, Response> {
    let retry_attempt = if body.is_empty() {
        None
    } else {
        serde_json::from_slice::<ResumeJobRequest>(&body)
            .map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorResponse {
                        error: "HSK-400-JOB-RESUME-BODY",
                    }),
                )
                    .into_response()
            })?
            .retry_unconfirmed_attempt
    };
    // MT-159: resolved as the record user (unknown and foreign ids answer alike), then the job's
    // workspace write grant is re-checked and the resume runs as that account's record user.
    let job = visible_job(&state, &headers, &id)
        .await
        .map_err(IntoResponse::into_response)?;
    let (workspace_id, record_user_scope) = job_workspace_authority(
        &state,
        &headers,
        job_workspace(&job),
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await
    .map_err(IntoResponse::into_response)?;

    match job.state {
        JobState::AwaitingUser | JobState::Stalled => {}
        _ => {
            tracing::warn!(
                target: "handshake_core",
                job_id = %job.job_id,
                state = job.state.as_str(),
                "job_not_resumable"
            );
            return Err(job_not_resumable().into_response());
        }
    }

    let memory_pack_authority = if crate::workflows::fems_memory_pack_persistence_required(
        &job.job_kind,
        &job.protocol_id,
        job.job_inputs.as_ref(),
        job.job_outputs.as_ref(),
    )
    .map_err(|error| workflow_error(error).into_response())?
    {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let original = crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            ResourceKind::Workspace,
            &workspace_id,
            ResourceAction::Update,
        )
        .await
        .map_err(IntoResponse::into_response)?;
        let child = crate::api::authority::authorize_request(
            &state,
            &headers,
            "memory.commit",
            ResourceKind::MemoryPack,
            &workspace_id,
            ResourceAction::Create,
        )
        .await
        .map_err(IntoResponse::into_response)?;
        if child.account_id != original.account_id
            || child.principal_id != original.principal_id
            || child.session_id != original.session_id
            || child.access_space_id != original.access_space_id
            || child.record_user_scope.session_token != original.record_user_scope.session_token
            || child.record_user_scope.channel_binding_hash
                != original.record_user_scope.channel_binding_hash
            || child.delegation_chain != original.delegation_chain
        {
            return Err(job_denied().into_response());
        }
        Some(crate::workflows::WorkflowMemoryPackAuthority::from_authorized(child))
    } else {
        None
    };
    let artifact_authority = if matches!(&job.job_kind, JobKind::SpecRouter) {
        Some(
            job_artifact_publication_authority(&state, &headers, &workspace_id)
                .await
                .map_err(IntoResponse::into_response)?,
        )
    } else {
        None
    };
    if let Some(attempt_id) = retry_attempt {
        state
            .surreal
            .with_record_user_scope(
                record_user_scope.clone(),
                crate::workflows::allow_unconfirmed_retry(&state, &job, attempt_id),
            )
            .await
            .map_err(|error| workflow_error(error).into_response())?;
    }
    let workflow_run = state
        .surreal
        .with_record_user_scope(record_user_scope, async {
            match artifact_authority {
                Some(authority) => {
                    crate::workflows::start_workflow_for_job_with_artifact_authority(
                        &state,
                        job,
                        memory_pack_authority,
                        authority,
                    )
                    .await
                }
                None => {
                    crate::workflows::start_workflow_for_job(&state, job, memory_pack_authority)
                        .await
                }
            }
        })
        .await
        .map_err(|error| workflow_error(error).into_response())?;
    Ok(Json(workflow_run))
}

#[derive(Serialize)]
struct CancelJobResponse {
    job_id: Uuid,
    /// `stop_requested`, `already_stopping`, `ended` or `already_ended`.
    outcome: &'static str,
}

/// Stops a running job or ends one that waits, with the rights a resume needs.
async fn cancel_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let job = visible_job(&state, &headers, &id)
        .await
        .map_err(IntoResponse::into_response)?;
    let (_, record_user_scope) = job_workspace_authority(
        &state,
        &headers,
        job_workspace(&job),
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await
    .map_err(IntoResponse::into_response)?;
    let outcome = state
        .surreal
        .with_record_user_scope(record_user_scope, crate::workflows::stop_job(&state, &job))
        .await
        .map_err(|error| workflow_error(error).into_response())?;
    let (status, outcome) = match outcome {
        crate::workflows::JobStopOutcome::StopRequested => (StatusCode::ACCEPTED, "stop_requested"),
        crate::workflows::JobStopOutcome::Ended => (StatusCode::OK, "ended"),
        crate::workflows::JobStopOutcome::AlreadyEnded => (StatusCode::OK, "already_ended"),
        crate::workflows::JobStopOutcome::AlreadyStopping => (StatusCode::ACCEPTED, "already_stopping"),
    };
    Ok((status, Json(CancelJobResponse { job_id: job.job_id, outcome })).into_response())
}

async fn record_cloud_escalation_consent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(payload): Json<CloudEscalationConsentRequest>,
) -> Result<Json<Value>, Response> {
    // MT-159: same resolution and re-authorization as resume; the consent is written by the
    // account record user. The receipt's approver is the authenticated principal of this session:
    // client-supplied identifiers are selectors only and never authorization (Master Spec
    // 02-system-architecture.md:2774), so the request body's `user_id` is not recorded.
    let job = visible_job(&state, &headers, &id)
        .await
        .map_err(IntoResponse::into_response)?;
    let (_, authority) = job_workspace_context(
        &state,
        &headers,
        job_workspace(&job),
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await
    .map_err(IntoResponse::into_response)?;
    let approver_principal_id = authority.principal_id.clone();
    let record_user_scope = authority.record_user_scope;

    if !matches!(job.state, JobState::AwaitingUser) {
        tracing::warn!(
            target: "handshake_core",
            job_id = %job.job_id,
            state = job.state.as_str(),
            "job_not_awaiting_user_consent"
        );
        return Err(job_not_awaiting_user_consent().into_response());
    }

    state
        .surreal
        .with_record_user_scope(
            record_user_scope,
            record_cloud_escalation_consent_v0_4(
                &state,
                &job,
                payload.request_id,
                payload.approved,
                approver_principal_id,
                payload.ui_surface,
                payload.notes,
            ),
        )
        .await
        .map_err(|error| workflow_error(error).into_response())?;

    Ok(Json(json!({ "status": "recorded" })))
}

#[derive(Deserialize, Default)]
struct JobListFilters {
    status: Option<String>,
    job_kind: Option<String>,
    wsid: Option<String>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

/// MT-159: lists only the jobs the account session can read (record-user `ai_jobs` predicate).
async fn list_jobs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(filters): Query<JobListFilters>,
) -> Result<Json<Vec<AiJob>>, JobRouteError> {
    let scope = job_session_scope(&state, &headers).await?;
    let status = filters
        .status
        .as_deref()
        .map(JobState::try_from)
        .transpose()
        .map_err(|e| JobRouteError::Message(e.to_string()))?;
    let job_kind = filters
        .job_kind
        .as_deref()
        .map(parse_job_kind_filter)
        .transpose()
        .map_err(JobRouteError::Message)?;

    let items = state
        .surreal
        .with_record_user_scope(
            scope,
            state.storage.list_ai_jobs(crate::storage::AiJobListFilter {
                status,
                job_kind,
                wsid: filters.wsid,
                from: filters.from,
                to: filters.to,
            }),
        )
        .await
        .map_err(|e| JobRouteError::Message(e.to_string()))?;

    Ok(Json(items))
}
