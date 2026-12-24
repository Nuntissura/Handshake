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
use serde::Deserialize;
use serde_json::{json, Value};
use std::str::FromStr;
use tracing::Instrument;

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

fn job_not_awaiting_user_consent() -> ApiError {
    (
        StatusCode::CONFLICT,
        Json(ErrorResponse {
            error: "HSK-409-JOB-NOT-AWAITING-USER",
        }),
    )
}

fn workflow_error(err: WorkflowError) -> ApiError {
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
        // Only the two routes above.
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
) -> Result<Json<WorkflowRun>, Response> {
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

#[cfg(all(test, feature = "duckdb-flight-recorder"))]
mod tests {
    use super::*;
    use crate::capabilities::CapabilityRegistry;
    use crate::flight_recorder::duckdb::DuckDbFlightRecorder;
    use crate::jobs::create_job;
    use crate::llm::in_memory::InMemoryLlmClient;
    use crate::storage::{
        tests::embedded_test_backend, AiJob, JobKind, JobState, ModelSessionState,
        SessionMessageRole,
    };
    use axum::extract::State;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::time::{sleep, timeout, Duration};

    /// WP-KERNEL-012 MT-144. This helper is unconditional: `embedded_test_backend` creates its own
    /// isolated authoritative store, so there is nothing to resolve and nothing to skip. These
    /// tests either prove behavior against the real embedded engine or fail. That is a
    /// strengthening rather than a port-for-port translation.
    /// The `EmbeddedTestBackend` is RETURNED so the caller owns the store for the test's lifetime;
    /// dropping it here closes the database (WP-KERNEL-012 MT-144).
    async fn setup_state(
    ) -> Result<(AppState, crate::storage::tests::EmbeddedTestBackend), Box<dyn std::error::Error>>
    {
        let backend = embedded_test_backend().await?;

        let flight_recorder = Arc::new(DuckDbFlightRecorder::new_in_memory(7)?);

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

    /// MT-159: every /jobs route requires the account session; the in-crate route tests
    /// authenticate as an Owner and name an owned workspace. The returned fixture holds the
    /// native binding for the lifetime of the test.
    async fn authenticated_workspace(
        state: &AppState,
    ) -> Result<
        (
            crate::api::workspaces::tests::WorkspaceBindingFixture,
            HeaderMap,
            String,
        ),
        Box<dyn std::error::Error>,
    > {
        let binding = crate::api::workspaces::tests::WorkspaceBindingFixture::new()?;
        let (_principal, headers) = crate::api::workspaces::tests::workspace_test_principal(
            state,
            &binding,
            "jobs-route-owner",
        )
        .await?;
        let workspace =
            crate::api::workspaces::tests::create_owned_test_workspace(state, &headers).await?;
        Ok((binding, headers, workspace.id))
    }

    /// MT-165 (CX-GIT-001/003): removes the exact session worktree a launched MT-101 model_run
    /// allocates (`workspace_safety::session_worktree_path`, default root
    /// `Handshake_Artifacts/handshake-tool/session_worktrees`) when the test ends, on pass or on
    /// panic unwinding. The product already removes it on the job's terminal path; this covers a
    /// test that fails before that point. It never touches the shared root or another session:
    /// only its own recorded path, verified inside its recorded root by canonical path, and no
    /// recursive delete through a reparse point (AC-165-3).
    struct SessionWorktreeGuard {
        repo: std::path::PathBuf,
        root: std::path::PathBuf,
        worktree: std::path::PathBuf,
    }

    impl SessionWorktreeGuard {
        fn for_session(session_id: &str) -> Result<Self, Box<dyn std::error::Error>> {
            let repo = crate::capability_registry_workflow::repo_root_from_manifest_dir()?;
            let worktree = crate::workspace_safety::session_worktree_path(&repo, session_id);
            let root = worktree
                .parent()
                .ok_or("session worktree path has no parent root")?
                .to_path_buf();
            Ok(Self {
                repo,
                root,
                worktree,
            })
        }

        fn git_worktree(&self, args: &[&str]) {
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(&self.repo)
                .args(["-c", "core.longpaths=true", "worktree"])
                .args(args)
                .output();
        }
    }

    fn is_reparse_point(path: &std::path::Path) -> bool {
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return false;
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return true;
            }
        }
        metadata.file_type().is_symlink()
    }

    fn tree_has_reparse_point(dir: &std::path::Path) -> bool {
        if is_reparse_point(dir) {
            return true;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let path = entry.path();
            is_reparse_point(&path) || (path.is_dir() && tree_has_reparse_point(&path))
        })
    }

    impl Drop for SessionWorktreeGuard {
        fn drop(&mut self) {
            if !self.worktree.exists() {
                self.git_worktree(&["prune"]);
                return;
            }
            let contained = match (
                std::fs::canonicalize(&self.root),
                std::fs::canonicalize(&self.worktree),
            ) {
                (Ok(root), Ok(worktree)) => worktree.starts_with(&root) && worktree != root,
                _ => false,
            };
            if !contained || is_reparse_point(&self.root) || is_reparse_point(&self.worktree) {
                eprintln!(
                    "MT-165 cleanup refused for {}: outside its recorded root or a reparse point",
                    self.worktree.display()
                );
                return;
            }
            let worktree = self.worktree.display().to_string();
            self.git_worktree(&["remove", "--force", worktree.as_str()]);
            self.git_worktree(&["prune"]);
            if self.worktree.exists() {
                if tree_has_reparse_point(&self.worktree) {
                    eprintln!(
                        "MT-165 cleanup refused: {} contains a reparse point",
                        self.worktree.display()
                    );
                } else if let Err(error) = std::fs::remove_dir_all(&self.worktree) {
                    eprintln!(
                        "MT-165 cleanup could not remove {}: {error}",
                        self.worktree.display()
                    );
                }
            }
        }
    }

    async fn require_mt101_runtime_state(
        proof_name: &str,
    ) -> Result<(AppState, crate::storage::tests::EmbeddedTestBackend), Box<dyn std::error::Error>>
    {
        let state = timeout(Duration::from_secs(300), setup_state())
            .await
            .map_err(|_| format!("ENVIRONMENT_BLOCKED: {proof_name} setup_state timed out"))?
            .map_err(|err| {
                format!("ENVIRONMENT_BLOCKED: {proof_name} setup_state failed: {err}")
            })?;
        eprintln!("MT-101 proof {proof_name}: setup_state ready");
        Ok(state)
    }

    fn terminal_command() -> (String, Vec<String>) {
        if cfg!(target_os = "windows") {
            (
                "cmd".to_string(),
                vec!["/C".into(), "echo".into(), "hello".into()],
            )
        } else {
            ("echo".to_string(), vec!["hello".into()])
        }
    }

    /// A request that starts an ordinary job of about three seconds.
    fn slow_job(workspace_id: &str) -> Value {
        let (program, args) = if cfg!(target_os = "windows") {
            ("cmd", json!(["/C", "ping", "-n", "4", "127.0.0.1"]))
        } else {
            ("sleep", json!(["3"]))
        };
        json!({
            "job_kind": "terminal_exec",
            "protocol_id": "protocol-default",
            "workspace_id": workspace_id,
            "job_inputs": { "program": program, "args": args },
        })
    }

    /// The only job of the store, as soon as it runs.
    async fn running_job(state: &AppState) -> Result<String, Box<dyn std::error::Error>> {
        for _ in 0..600 {
            let jobs = state.storage.list_ai_jobs(Default::default()).await?;
            if let Some(job) = jobs.iter().find(|job| matches!(job.state, JobState::Running)) {
                return Ok(job.job_id.to_string());
            }
            sleep(Duration::from_millis(20)).await;
        }
        Err("no job began to run".into())
    }

    async fn wait_for_job_terminal(
        state: &AppState,
        job_id: &str,
    ) -> Result<AiJob, Box<dyn std::error::Error>> {
        let mut last_job = None;
        for _ in 0..1_200 {
            let job = state.storage.get_ai_job(job_id).await?;
            if matches!(
                job.state,
                JobState::Stalled
                    | JobState::AwaitingValidation
                    | JobState::AwaitingUser
                    | JobState::Completed
                    | JobState::CompletedWithIssues
                    | JobState::Failed
                    | JobState::Cancelled
                    | JobState::Poisoned
            ) {
                return Ok(job);
            }
            last_job = Some(job);
            sleep(Duration::from_millis(50)).await;
        }
        let detail = last_job
            .map(|job| {
                format!(
                    "last observed state={:?}, status_reason={}, error={:?}",
                    job.state, job.status_reason, job.error_message
                )
            })
            .unwrap_or_else(|| "job was never observed".to_string());
        Err(format!("timed out waiting for job {job_id} to leave queued/running; {detail}").into())
    }

    #[tokio::test]
    async fn create_job_rejects_unknown_job_kind() -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = setup_state().await?;
        let request = CreateJobRequest {
            job_kind: "unknown_job".to_string(),
            protocol_id: "protocol-default".to_string(),
            doc_id: None,
            job_inputs: None,
            workspace_id: None,
        };

        let result = create_new_job(State(state), HeaderMap::new(), Json(request)).await;
        assert!(result.is_err(), "expected unknown job_kind to be rejected");
        Ok(())
    }

    #[tokio::test]
    async fn create_job_allows_terminal_when_authorized() -> Result<(), Box<dyn std::error::Error>>
    {
        let (state, _store) = setup_state().await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let (program, args) = terminal_command();

        let request = CreateJobRequest {
            job_kind: "terminal_exec".to_string(),
            protocol_id: "protocol-default".to_string(),
            doc_id: None,
            job_inputs: Some(json!({ "program": program, "args": args })),
            workspace_id: Some(workspace_id.clone()),
        };

        let response = create_new_job(State(state.clone()), headers.clone(), Json(request)).await?;
        let workflow_run = response.0;

        let job = state
            .storage
            .get_ai_job(&workflow_run.job_id.to_string())
            .await?;
        assert!(matches!(job.state, JobState::Completed));

        let outputs = job.job_outputs.as_ref().ok_or("missing job outputs")?;
        let stdout = outputs
            .get("stdout")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        assert!(
            stdout.contains("hello"),
            "expected terminal output to contain 'hello', got '{}'",
            stdout
        );

        Ok(())
    }

    #[tokio::test]
    async fn a_job_reaches_its_end_when_its_caller_goes_away(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::api::workspaces::tests::owned_route_json;
        let (state, _store) = setup_state().await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let body = slow_job(&workspace_id);

        // The first branch that is ready wins and the other one is dropped, as the server drops the
        // request of a lost caller.
        let job_id = tokio::select! {
            answer = owned_route_json(routes(state.clone()), "POST", "/jobs", &headers, Some(body)) => {
                return Err(format!("the job ended too early: {answer:?}").into());
            }
            job_id = running_job(&state) => job_id?,
        };
        let job = wait_for_job_terminal(&state, &job_id).await?;
        assert!(matches!(job.state, JobState::Completed), "{:?}", job.error_message);
        Ok(())
    }

    /// The task of a run works as the signed-in user and as nobody else: after a sign-out it can no longer
    /// store how the job ended.
    #[tokio::test]
    async fn a_run_in_its_own_task_has_no_right_after_the_sign_out(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::api::workspaces::tests::owned_route_json;
        let (state, _store) = setup_state().await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let session_id = job_session_scope(&state, &headers).await?.session_id;
        let body = slow_job(&workspace_id);

        let (answer, job_id) = tokio::join!(
            owned_route_json(routes(state.clone()), "POST", "/jobs", &headers, Some(body)),
            async {
                let job_id = running_job(&state).await?;
                state.surreal.revoke_session(&session_id).await?;
                Ok::<_, Box<dyn std::error::Error>>(job_id)
            }
        );
        // The answer comes when the run is over.
        let (_, answer) = answer?;
        assert_eq!(answer, Value::Null, "no workflow run is reported");
        let job = state.storage.get_ai_job(&job_id?).await?;
        assert!(matches!(job.state, JobState::Running), "{:?}", job.state);
        Ok(())
    }

    /// MT-204/MT-205 through the login: a job reaches a configured MCP server for the account that
    /// the host belongs to, only a signed-in request sees the servers, and the grant of the job is
    /// asked again before a call.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "signs in and writes Windows password-storage entries; needs the Operator's approval"]
    async fn mcp_tool_call_job_runs_for_its_login_and_not_after_the_grant_is_revoked(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::api::workspaces::tests::owned_route_json;
        let (state, _store) = setup_state().await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let session = crate::api::authority::authenticated_session(&state, &headers)
            .await
            .map_err(|_| "no session")?;
        let (host, _rows) = crate::mcp::host::tests::probe_host_for(
            crate::process_ledger::ReclaimResourceScope {
                account_uuid: uuid::Uuid::parse_str(&session.identity.account_id)?,
                actor_uuid: uuid::Uuid::now_v7(),
                session_uuid: uuid::Uuid::now_v7(),
                workspace_id: workspace_id.clone(),
                access_space_uuid: uuid::Uuid::parse_str(&session.identity.access_space_id)?,
            },
            true,
        );
        state.session_registry.mcp_host.mount(Arc::clone(&host));

        let body = json!({
            "job_kind": "workflow_run",
            "protocol_id": crate::mcp::host::MCP_TOOL_CALL_PROTOCOL_ID,
            "workspace_id": workspace_id,
            "job_inputs": {"server_id": "probe", "tool": "act", "arguments": {"act": "answer"}},
        });
        owned_route_json(routes(state.clone()), "POST", "/jobs", &headers, Some(body)).await?;
        let jobs = state.storage.list_ai_jobs(Default::default()).await?;
        assert_eq!(jobs.len(), 1);
        assert!(
            matches!(jobs[0].state, JobState::Completed),
            "{:?} {:?}",
            jobs[0].state,
            jobs[0].error_message
        );
        assert_eq!(
            jobs[0].job_outputs.as_ref().ok_or("no output")?["server_id"],
            "probe"
        );

        let status = crate::mcp::host::routes(Arc::clone(&host), state.clone());
        let (seen, _) =
            owned_route_json(status.clone(), "GET", "/mcp/status", &headers, None).await?;
        assert_eq!(seen, StatusCode::OK);
        let (denied, _) =
            owned_route_json(status, "GET", "/mcp/status", &HeaderMap::new(), None).await?;
        assert_ne!(denied, StatusCode::OK);

        let (_, scope) = job_workspace_authority(
            &state,
            &headers,
            Some(workspace_id),
            crate::storage::surreal::resource_authority::ResourceAction::Create,
        )
        .await
        .map_err(|_| "no rights on the workspace")?;
        let grant_id = scope.grant_id.clone().ok_or("the scope names no grant")?;
        let recheck = crate::mcp::host::grant_recheck(
            state.surreal.clone(),
            state.capability_registry.clone(),
            scope,
        );
        assert!(recheck().await.is_ok());
        state.surreal.revoke_grant(&grant_id).await?;
        assert!(matches!(
            recheck().await,
            Err(crate::mcp::errors::McpError::CapabilityDenied(_))
        ));

        host.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn create_model_run_job_binds_workflow_before_workflow_start(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = setup_state().await?;
        let session_id = format!("native-mt101-prestart-{}", uuid::Uuid::now_v7());
        let workspace_folder = "D:/Projects/Handshake/repo";

        let job = create_job(
            &state,
            JobKind::ModelRun,
            "protocol-default",
            "workflow_run",
            Some(json!({
                "launch_surface": "handshake_native",
                "launch_mode": "workspace_model_session",
                "wp_id": "WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1",
                "mt_id": "MT-101",
                "session_id": session_id.as_str(),
                "workspace_id": "default-project",
                "workspace_folder": workspace_folder,
                "working_dir": workspace_folder,
                "model_provider": "local",
                "model_id": "qwen2.5-coder:7b",
                "backend": "local",
                "wrapper": "repo-folder-wrapper-v1",
                "prompt": "MT-101 pre-start workflow binding proof",
                "role": "assistant",
                "lane": "PRIMARY",
                "priority": 50,
                "retry_backoff": "exponential",
                "timeout_ms": 120000,
                "max_tokens_budget": 4096,
                "max_retries": 3,
                "parameter_class": "default",
                "execution_mode": "STANDARD",
                "memory_policy": "EPHEMERAL",
                "capability_grants": [],
                "capability_token_ids": [],
                "session_messages": [],
                "simulate_duration_ms": 0
            })),
            Vec::new(),
        )
        .await?;
        let workflow_run_id = job
            .workflow_run_id
            .ok_or("model_run job must be born with workflow_run_id")?;
        assert!(
            matches!(job.state, JobState::Queued),
            "new model_run job should remain queued until dispatcher runs"
        );

        let persisted = state.storage.get_ai_job(&job.job_id.to_string()).await?;
        assert_eq!(persisted.workflow_run_id, Some(workflow_run_id));
        let run = state
            .storage
            .update_workflow_run_status(workflow_run_id, JobState::Queued, None)
            .await?;
        assert_eq!(run.job_id, job.job_id);
        assert!(matches!(run.status, JobState::Queued));

        Ok(())
    }

    #[tokio::test]
    async fn create_model_run_job_launches_runtime_session_and_preserves_native_binding(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = require_mt101_runtime_state(
            "create_model_run_job_launches_runtime_session_and_preserves_native_binding",
        )
        .await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let session_id = format!("native-mt101-{}", uuid::Uuid::now_v7());
        let _session_worktree = SessionWorktreeGuard::for_session(&session_id)?;
        let workspace_folder = "D:/Projects/Handshake/repo";
        let wrapper = "repo-folder-wrapper-v1";

        let request = CreateJobRequest {
            job_kind: "model_run".to_string(),
            protocol_id: "protocol-default".to_string(),
            doc_id: None,
            job_inputs: Some(json!({
                "launch_surface": "handshake_native",
                "launch_mode": "workspace_model_session",
                "wp_id": "WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1",
                "mt_id": "MT-101",
                "session_id": session_id.as_str(),
                "workspace_id": "default-project",
                "workspace_folder": workspace_folder,
                "working_dir": workspace_folder,
                "model_provider": "local",
                "model_id": "qwen2.5-coder:7b",
                "backend": "local",
                "wrapper": wrapper,
                "prompt": "MT-101 runtime proof",
                "role": "assistant",
                "lane": "PRIMARY",
                "priority": 50,
                "retry_backoff": "exponential",
                "timeout_ms": 120000,
                "max_tokens_budget": 4096,
                "max_retries": 3,
                "parameter_class": "default",
                "execution_mode": "STANDARD",
                "memory_policy": "EPHEMERAL",
                "capability_grants": [],
                "capability_token_ids": [],
                "session_messages": [],
                "simulate_duration_ms": 0
            })),
            workspace_id: Some(workspace_id.clone()),
        };

        eprintln!("MT-101 local runtime proof: create_new_job begin");
        let response = timeout(
            Duration::from_secs(30),
            create_new_job(State(state.clone()), headers.clone(), Json(request)),
        )
        .await
        .map_err(|_| "MT-101 local model_run proof timed out before create_new_job returned")??;
        let workflow_run = response.0;
        eprintln!(
            "MT-101 local runtime proof: create_new_job returned job_id={}",
            workflow_run.job_id
        );
        let job = wait_for_job_terminal(&state, &workflow_run.job_id.to_string()).await?;

        assert!(
            matches!(job.state, JobState::Completed),
            "local model_run should complete through the runtime path, got {:?}: {:?}",
            job.state,
            job.error_message
        );
        assert_eq!(job.workflow_run_id, Some(workflow_run.id));
        let inputs = job.job_inputs.as_ref().ok_or("missing job_inputs")?;
        assert_eq!(inputs["session_id"], json!(session_id.as_str()));
        assert_eq!(inputs["workspace_folder"], json!(workspace_folder));
        assert_eq!(inputs["working_dir"], json!(workspace_folder));
        assert_eq!(inputs["wrapper"], json!(wrapper));

        let outputs = job.job_outputs.as_ref().ok_or("missing job_outputs")?;
        assert_eq!(outputs["session_id"], json!(session_id.as_str()));

        let session = state.storage.get_model_session(&session_id).await?;
        assert!(matches!(session.state, ModelSessionState::Completed));
        assert_eq!(session.job_id, Some(workflow_run.job_id));
        assert_eq!(session.model_id, "qwen2.5-coder:7b");
        assert_eq!(session.backend, "local");
        assert_eq!(
            session.wp_id.as_deref(),
            Some("WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1")
        );
        assert_eq!(session.mt_id.as_deref(), Some("MT-101"));

        let messages = state.storage.list_session_messages(&session_id).await?;
        assert!(
            messages.iter().any(|message| {
                message.role == SessionMessageRole::Assistant
                    && message.content_artifact_id.contains(session_id.as_str())
                    && message.token_count.unwrap_or_default() > 0
            }),
            "local runtime path must append an assistant message for {session_id}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn create_cloud_model_run_without_consent_blocks_runtime_session(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = require_mt101_runtime_state(
            "create_cloud_model_run_without_consent_blocks_runtime_session",
        )
        .await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let session_id = format!("native-mt101-cloud-{}", uuid::Uuid::now_v7());

        let request = CreateJobRequest {
            job_kind: "model_run".to_string(),
            protocol_id: "protocol-default".to_string(),
            doc_id: None,
            job_inputs: Some(json!({
                "launch_surface": "handshake_native",
                "launch_mode": "workspace_model_session",
                "wp_id": "WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1",
                "mt_id": "MT-101",
                "session_id": session_id.as_str(),
                "workspace_id": "default-project",
                "workspace_folder": "D:/Projects/Handshake/repo",
                "working_dir": "D:/Projects/Handshake/repo",
                "model_provider": "cloud",
                "model_id": "gpt-5.4",
                "backend": "cloud",
                "wrapper": "repo-folder-wrapper-v1",
                "prompt": "MT-101 cloud consent blocker proof",
                "role": "assistant",
                "lane": "PRIMARY",
                "priority": 50,
                "retry_backoff": "exponential",
                "timeout_ms": 120000,
                "max_tokens_budget": 4096,
                "max_retries": 3,
                "parameter_class": "default",
                "execution_mode": "STANDARD",
                "memory_policy": "EPHEMERAL",
                "session_messages": []
            })),
            workspace_id: Some(workspace_id.clone()),
        };

        eprintln!("MT-101 cloud runtime proof: create_new_job begin");
        let response = timeout(
            Duration::from_secs(30),
            create_new_job(State(state.clone()), headers.clone(), Json(request)),
        )
        .await
        .map_err(|_| "MT-101 cloud model_run proof timed out before create_new_job returned")??;
        let workflow_run = response.0;
        eprintln!(
            "MT-101 cloud runtime proof: create_new_job returned job_id={}",
            workflow_run.job_id
        );
        let job = wait_for_job_terminal(&state, &workflow_run.job_id.to_string()).await?;

        assert!(
            matches!(job.state, JobState::AwaitingUser),
            "cloud launch without consent must block, not claim running/completed: {:?}",
            job.state
        );
        assert_eq!(job.status_reason, "paused_cloud_consent");
        assert_eq!(job.error_message.as_deref(), Some("cloud_consent_required"));

        let session = state.storage.get_model_session(&session_id).await?;
        assert!(matches!(session.state, ModelSessionState::Blocked));
        assert_eq!(session.job_id, Some(workflow_run.job_id));
        assert_eq!(session.backend, "cloud");
        assert!(
            state
                .session_registry
                .get_session_worktree_path(&session_id)
                .await
                .is_none(),
            "cloud launch blocked before consent must not allocate a session worktree"
        );

        Ok(())
    }

    #[tokio::test]
    async fn create_job_accepts_fems_job_kind_alias() -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = setup_state().await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let request = CreateJobRequest {
            job_kind: "memory_extract_v0.1".to_string(),
            protocol_id: "memory_extract_v0.1".to_string(),
            doc_id: None,
            job_inputs: Some(json!({
                "memory_policy": "EPHEMERAL",
                "memory_ids": ["mem_001"]
            })),
            workspace_id: Some(workspace_id.clone()),
        };

        let response = create_new_job(State(state.clone()), headers.clone(), Json(request)).await?;
        let job = state
            .storage
            .get_ai_job(&response.0.job_id.to_string())
            .await?;
        assert_eq!(job.job_kind.as_str(), "workflow_run");
        assert_eq!(job.protocol_id, "memory_extract_v0.1");
        Ok(())
    }

    #[tokio::test]
    async fn create_job_rejects_mismatched_fems_alias_protocol(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, _store) = setup_state().await?;
        let request = CreateJobRequest {
            job_kind: "memory_extract_v0.1".to_string(),
            protocol_id: "memory_forget_v0.1".to_string(),
            doc_id: None,
            job_inputs: Some(json!({ "memory_ids": ["mem_001"] })),
            workspace_id: None,
        };

        let result = create_new_job(State(state), HeaderMap::new(), Json(request)).await;
        assert!(
            result.is_err(),
            "expected mismatched FEMS alias/protocol to be rejected"
        );
        Ok(())
    }

    /// MT-172 PT020. The job route stores the MemoryPack of a memory job while the person holds
    /// `memory.commit` on the packs of the workspace. After that one grant is withdrawn the route
    /// refuses the next job, and a workflow that still carries the former right is refused as well;
    /// neither stores a pack. The right to write in the workspace stays the whole time.
    #[tokio::test]
    async fn a_memory_job_stores_its_pack_only_with_the_memory_commit_right(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        const MEMORY_JOB: &str = "memory_extract_v0.1";
        const DENIED: &str = "HSK-403-PROTECTED-RESOURCE";

        let (state, _store) = setup_state().await?;
        let binding = crate::api::workspaces::tests::WorkspaceBindingFixture::new()?;
        let (_principal, mut headers) = crate::api::workspaces::tests::workspace_test_principal(
            &state,
            &binding,
            "jobs-memory-setup",
        )
        .await?;
        // That person has every right of the next one except memory.commit.
        let channel = headers
            .get("x-hsk-channel-binding-token")
            .ok_or("missing channel binding")?
            .clone();
        let owner = state
            .surreal
            .provision_principal(
                "jobs-memory-owner",
                "jobs-memory-owner",
                "human_account",
                "jobs-memory-owner",
                "Operator",
                &[
                    "fs.read",
                    "fs.write",
                    "fr.read",
                    "fr.ingest.runtime_chat",
                    "fr.ingest.native_editor",
                    "memory.read",
                    "memory.propose",
                    "memory.commit",
                ]
                .map(str::to_owned),
                "jobs-memory-owner",
                Some(&crate::storage::artifacts::sha256_hex(channel.as_bytes())),
                Duration::from_secs(3600),
            )
            .await?;
        headers.insert("x-hsk-session-token", owner.session.token.parse()?);
        let workspace_id =
            crate::api::workspaces::tests::create_owned_test_workspace(&state, &headers)
                .await?
                .id;

        let request = |memory_id: &str| CreateJobRequest {
            job_kind: MEMORY_JOB.to_string(),
            protocol_id: MEMORY_JOB.to_string(),
            doc_id: None,
            job_inputs: Some(json!({
                "memory_policy": "WORKSPACE_SCOPED",
                "memory_items": [{
                    "memory_id": memory_id,
                    "memory_class": "working",
                    "trust_level": "trusted",
                    "classification": "medium",
                    "content": "project preference: keep concise action items",
                    "source_ref_id": uuid::Uuid::from_u128(500).to_string(),
                    "source_hash": "f".repeat(64),
                    "requires_review": true
                }]
            })),
            workspace_id: Some(workspace_id.clone()),
        };
        let stored_packs = || async {
            let mut answer = state
                .surreal
                .test_admin_query(
                    "SELECT pack_id, pack.memory_pack_hash AS hash, record::id(workspace_id) AS workspace FROM fems_memory_packs;"
                        .to_owned(),
                )
                .await?
                .check()?;
            let rows: Vec<Value> = answer.take(0)?;
            Ok::<_, Box<dyn std::error::Error>>(rows)
        };
        assert!(stored_packs().await?.is_empty(), "no pack before the first job");

        let run = create_new_job(State(state.clone()), headers.clone(), Json(request("mem_first")))
            .await?
            .0;
        let job = state.storage.get_ai_job(&run.job_id.to_string()).await?;
        assert!(matches!(job.state, JobState::Completed), "{:?}", job.error_message);
        let outputs = job.job_outputs.ok_or("missing job outputs")?;
        let pack_id = outputs["memory_pack"]["pack_id"].as_str().ok_or("missing pack id")?;
        let pack_hash = outputs["memory_pack_hash"].as_str().ok_or("missing pack hash")?;
        // The reference in the output is made only from the witness that the store returned.
        assert_eq!(outputs["memory_state_ref"], json!(format!("{pack_id}:{pack_hash}")));
        let stored = stored_packs().await?;
        assert_eq!(
            stored,
            [json!({"pack_id": pack_id, "hash": pack_hash, "workspace": workspace_id})]
        );

        // The right is taken along here, as a job does that starts just before the withdrawal.
        let commit_right = || {
            crate::api::authority::authorize_request(
                &state,
                &headers,
                "memory.commit",
                ResourceKind::MemoryPack,
                &workspace_id,
                ResourceAction::Create,
            )
        };
        let former = commit_right().await.map_err(|_| "the owner has memory.commit")?;
        let grant_id = former
            .record_user_scope
            .grant_id
            .clone()
            .ok_or("missing memory.commit grant")?;
        state.surreal.revoke_grant(&grant_id).await?;
        assert!(commit_right().await.is_err(), "no other memory.commit grant remains");
        let (_, scope) = job_workspace_authority(
            &state,
            &headers,
            Some(workspace_id.clone()),
            ResourceAction::Create,
        )
        .await?;

        let refused =
            create_new_job(State(state.clone()), headers.clone(), Json(request("mem_refused")))
                .await;
        assert!(matches!(refused, Err(JobRouteError::Denied)), "the route refuses the job");
        assert_eq!(stored_packs().await?, stored, "a refused job stores no pack");

        let profile_id = state
            .capability_registry
            .profile_for_job_request("workflow_run", MEMORY_JOB)
            .map_err(|error| error.to_string())?
            .id
            .clone();
        let late = request("mem_late");
        let (late_job_id, late_run) = state
            .surreal
            .with_record_user_scope(scope, async {
                let input = prepare_job_input(
                    &state,
                    &late,
                    workspace_id.clone(),
                    JobKind::WorkflowRun,
                    profile_id,
                )
                .await
                .map_err(|error| error.to_string())?;
                let job = create_job_from_input(&state, input)
                    .await
                    .map_err(|error| error.to_string())?;
                let job_id = job.job_id.to_string();
                let run = crate::workflows::start_workflow_for_job(
                    &state,
                    job,
                    Some(crate::workflows::WorkflowMemoryPackAuthority::from_authorized(former)),
                )
                .await;
                Ok::<_, String>((job_id, run))
            })
            .await?;
        assert!(
            matches!(&late_run, Err(WorkflowError::Terminal(reason)) if reason == DENIED),
            "the workflow is refused"
        );
        let late_job = state.storage.get_ai_job(&late_job_id).await?;
        assert!(matches!(late_job.state, JobState::Failed), "the refused job ends as failed");
        assert_eq!(stored_packs().await?, stored, "a refused workflow stores no pack");
        Ok(())
    }

    /// A job whose stored row no longer decodes is a fault on every route that reads a job. An
    /// unknown job and a missing login stay the constant denial.
    #[tokio::test]
    async fn job_routes_report_a_store_fault_as_500_and_an_unknown_job_as_403(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::api::workspaces::tests::{break_stored_field, forged_login, owned_route_json};
        let (state, _store) = setup_state().await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let trace_id = uuid::Uuid::now_v7();
        let job = state
            .storage
            .create_ai_job(NewAiJob {
                trace_id,
                job_kind: JobKind::ModelRun,
                protocol_id: "p1".into(),
                profile_id: "profile1".into(),
                capability_profile_id: "cap1".into(),
                access_mode: AccessMode::AnalysisOnly,
                safety_mode: SafetyMode::Normal,
                entity_refs: vec![EntityRef {
                    entity_id: workspace_id,
                    entity_kind: "workspace".into(),
                }],
                planned_operations: Vec::new(),
                status_reason: "queued".to_string(),
                metrics: JobMetrics::zero(),
                job_inputs: None,
            })
            .await?;
        let uri = format!("/jobs/{}", job.job_id);
        let consent = json!({"request_id": "request", "approved": true, "user_id": "user"});
        let routes_of = |uri: &str| {
            [
                ("GET", uri.to_owned(), None),
                ("POST", format!("{uri}/resume"), None),
                (
                    "POST",
                    format!("{uri}/cloud_escalation/consent"),
                    Some(consent.clone()),
                ),
            ]
        };
        let (status, body) =
            owned_route_json(routes(state.clone()), "GET", &uri, &headers, None).await?;
        assert_eq!(status, StatusCode::OK, "the healthy job is read: {body}");

        break_stored_field(&state, "ai_jobs", "trace_id", "trace_id", &trace_id.to_string()).await?;
        let denial = (
            StatusCode::FORBIDDEN,
            json!({"error": "HSK-403-PROTECTED-RESOURCE"}),
        );
        for (method, uri, body) in routes_of(&uri) {
            let answer =
                owned_route_json(routes(state.clone()), method, &uri, &headers, body.clone()).await?;
            assert_eq!(
                answer,
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "HSK-500-DB"})
                ),
                "{method} {uri}"
            );
            let forged = forged_login(&headers);
            let answer =
                owned_route_json(routes(state.clone()), method, &uri, &forged, body).await?;
            assert_eq!(answer, denial, "without a login: {method} {uri}");
        }
        for (method, uri, body) in routes_of(&format!("/jobs/{}", uuid::Uuid::now_v7())) {
            let answer = owned_route_json(routes(state.clone()), method, &uri, &headers, body).await?;
            assert_eq!(answer, denial, "unknown job: {method} {uri}");
        }
        Ok(())
    }

    /// The same storage error is a fault while the login lives and a refusal once it ended.
    #[tokio::test]
    async fn a_read_error_is_a_fault_only_while_the_login_lives(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::api::authority::read_refusal_or_fault;
        use crate::storage::StorageError;
        let (state, _store) = setup_state().await?;
        let (_binding, headers, _workspace_id) = authenticated_workspace(&state).await?;
        let scope = job_session_scope(&state, &headers).await?;
        let error = StorageError::Database("a text that nobody may see".to_owned());

        for hidden in [StorageError::NotFound("ai job"), StorageError::Guard("guard")] {
            let (status, _) = read_refusal_or_fault(&state.surreal, &scope, "test", &hidden).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{hidden:?}");
        }
        let (status, Json(body)) =
            read_refusal_or_fault(&state.surreal, &scope, "test", &error).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "internal_error"})
            )
        );

        state.surreal.revoke_session(&scope.session_id).await?;
        let (status, Json(body)) =
            read_refusal_or_fault(&state.surreal, &scope, "test", &error).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::FORBIDDEN,
                json!({"error": "HSK-403-PROTECTED-RESOURCE"})
            )
        );
        Ok(())
    }

    /// A prepared job whose workspace rights cannot be read fails with the fault of the store. An
    /// unknown workspace and a missing login stay the denial.
    #[tokio::test]
    async fn preparing_a_job_tells_a_store_fault_from_a_refusal(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::api::workspaces::tests::{break_rights_audit, forged_login};
        use crate::jobs::JobAdmissionError;
        let (state, _store) = setup_state().await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let state = Arc::new(state);
        let prepare = |headers: &HeaderMap, workspace_id: &str| {
            let payload = CreateJobRequest {
                job_kind: "model_run".to_owned(),
                protocol_id: "protocol-default".to_owned(),
                doc_id: None,
                job_inputs: None,
                workspace_id: Some(workspace_id.to_owned()),
            };
            let prepared = prepare_job_admission(state.clone(), headers.clone(), payload);
            async move { prepared.await.err() }
        };
        let unknown = uuid::Uuid::now_v7().to_string();
        let error = prepare(&headers, &unknown).await;
        assert!(matches!(error, Some(JobAdmissionError::Denied)), "{error:?}");
        let error = prepare(&headers, &workspace_id).await;
        assert!(
            !matches!(
                error,
                Some(JobAdmissionError::Denied | JobAdmissionError::Storage(_))
            ),
            "{error:?}"
        );

        break_rights_audit(&state).await?;
        let error = prepare(&headers, &workspace_id).await;
        assert!(
            matches!(
                &error,
                Some(JobAdmissionError::Storage(crate::storage::StorageError::Database(text)))
                    if text == "HSK-500-DB"
            ),
            "{error:?}"
        );
        let error = prepare(&forged_login(&headers), &workspace_id).await;
        assert!(matches!(error, Some(JobAdmissionError::Denied)), "{error:?}");
        Ok(())
    }

    /// A document job whose document the account cannot read is refused and stored nowhere, also when
    /// only `job_inputs` names the document. A document in `job_inputs` of another kind stays unread
    /// and refuses nothing.
    #[tokio::test]
    async fn a_document_job_is_refused_when_its_document_cannot_be_read(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::api::workspaces::tests::owned_route_json;
        use crate::storage::{AiJobListFilter, NewDocument, WriteContext};
        let (state, _store) = setup_state().await?;
        let (_binding, headers, workspace_id) = authenticated_workspace(&state).await?;
        let stored_jobs = || async {
            let filter = AiJobListFilter {
                status: None,
                job_kind: None,
                wsid: None,
                from: None,
                to: None,
            };
            let jobs = state.storage.list_ai_jobs(filter).await?;
            Ok::<_, crate::storage::StorageError>(jobs.len())
        };
        // No account has rights on this table (D-154-1): the document exists and stays unreadable.
        let document = state
            .storage
            .create_document(
                &WriteContext::human(None),
                NewDocument {
                    workspace_id: workspace_id.clone(),
                    title: "a document that no account may read".to_owned(),
                },
            )
            .await?
            .id;
        let unknown = uuid::Uuid::now_v7().to_string();
        let cases = [
            ("doc_id only", json!({"doc_id": document})),
            ("inputs only", json!({"job_inputs": {"doc_id": document}})),
            (
                "both",
                json!({"doc_id": document, "job_inputs": {"doc_id": document}}),
            ),
            ("unknown, inputs only", json!({"job_inputs": {"doc_id": unknown}})),
            (
                "two documents",
                json!({"doc_id": document, "job_inputs": {"doc_id": unknown}}),
            ),
            (
                "inputs without the document",
                json!({"doc_id": document, "job_inputs": {"view_mode": "SFW"}}),
            ),
            ("not a text", json!({"job_inputs": {"doc_id": 7}})),
            ("no document", json!({})),
        ];
        assert_eq!(stored_jobs().await?, 0);
        for job_kind in ["doc_summarize", "doc_edit"] {
            for (what, case) in &cases {
                let mut body = case.clone();
                body["job_kind"] = json!(job_kind);
                body["protocol_id"] = json!("protocol-default");
                body["workspace_id"] = json!(workspace_id);
                let answer =
                    owned_route_json(routes(state.clone()), "POST", "/jobs", &headers, Some(body))
                        .await?;
                assert_eq!(
                    answer,
                    (
                        StatusCode::FORBIDDEN,
                        json!({"error": "HSK-403-PROTECTED-RESOURCE"})
                    ),
                    "{job_kind}: {what}"
                );
                assert_eq!(stored_jobs().await?, 0, "{job_kind}: {what}");
            }
        }

        let (program, args) = terminal_command();
        let body = json!({
            "job_kind": "terminal_exec",
            "protocol_id": "protocol-default",
            "workspace_id": workspace_id,
            "job_inputs": {"program": program, "args": args, "doc_id": unknown},
        });
        let (status, run) =
            owned_route_json(routes(state.clone()), "POST", "/jobs", &headers, Some(body)).await?;
        assert_eq!(status, StatusCode::OK, "a kind that needs no document: {run}");
        assert_eq!(stored_jobs().await?, 1);
        Ok(())
    }

    /// The route answers every refusal alike, so the rule about the named document is proven here.
    #[test]
    fn a_document_job_names_the_one_document_that_its_runner_reads() {
        let document = |job_kind: JobKind, doc_id: Option<&str>, job_inputs: Option<Value>| {
            let payload = CreateJobRequest {
                job_kind: job_kind.as_str().to_owned(),
                protocol_id: "protocol-default".to_owned(),
                doc_id: doc_id.map(str::to_owned),
                job_inputs,
                workspace_id: None,
            };
            job_document(&payload, &job_kind)
                .map(|document| document.map(str::to_owned))
                .map_err(|error| matches!(error, JobRouteError::Denied))
        };
        let a = || Some(json!({"doc_id": "a"}));
        for job_kind in [JobKind::DocSummarize, JobKind::DocEdit] {
            let read = Ok(Some("a".to_owned()));
            assert_eq!(document(job_kind.clone(), Some("a"), None), read);
            assert_eq!(document(job_kind.clone(), None, a()), read);
            assert_eq!(document(job_kind.clone(), Some("a"), a()), read);
            for (doc_id, job_inputs) in [
                (Some("b"), a()),
                (Some("a"), Some(json!({"view_mode": "SFW"}))),
                (None, Some(json!({"doc_id": 7}))),
                (None, None),
            ] {
                let refused = document(job_kind.clone(), doc_id, job_inputs.clone());
                assert_eq!(refused, Err(true), "{job_kind:?} {doc_id:?} {job_inputs:?}");
            }
        }
        let other = JobKind::DocRewrite;
        assert_eq!(document(other.clone(), None, a()), Ok(None));
        assert_eq!(
            document(other, Some("b"), a()),
            Ok(Some("b".to_owned())),
            "another kind keeps only the document that doc_id names"
        );
    }

    #[test]
    fn every_job_route_error_keeps_its_kind_in_the_admission() {
        use crate::jobs::JobAdmissionError;
        assert!(matches!(admission_error(JobRouteError::Denied), JobAdmissionError::Denied));
        assert!(matches!(
            admission_error(JobRouteError::StoreFault),
            JobAdmissionError::Storage(_)
        ));
        assert!(matches!(
            admission_error(JobRouteError::Message("a text that nobody may see".to_owned())),
            JobAdmissionError::InvalidCommand("invalid job input")
        ));
    }
}
