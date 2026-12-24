use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use serde::Serialize;

use crate::api::authority::{
    authorize_account_session, constant_denial, mounted_caller_only, AuthorizedResourceContext,
};
use crate::capabilities::GOVERNANCE_PACK_EXPORT_PROTOCOL_ID;
use crate::governance_pack::GovernancePackExportRequest;
use crate::jobs::{create_job, JobError};
use crate::models::JobKind;
use crate::storage::{surreal::resource_authority::ResourceAction, EntityRef, StorageError};
use crate::workflows::start_workflow_for_job;
use crate::{AccountBootstrapState, AppState};

/// Lets its holder choose the folder on this computer that an export writes to.
pub(crate) const EXPORT_CAPABILITY: &str = "export.governance_pack";

#[derive(Debug, Serialize)]
pub struct GovernancePackExportResponse {
    pub export_job_id: String,
    pub status: String,
}

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/governance_pack/export",
            mounted_caller_only(
                Some(AccountBootstrapState::from(&state)),
                "fs.write",
                ResourceAction::Create,
                post(export_governance_pack),
            ),
        )
        .with_state(state)
}

/// The export belongs to the open workspace and runs as the account that asked for it.
async fn export_governance_pack(
    State(state): State<AppState>,
    Extension(caller): Extension<AuthorizedResourceContext>,
    headers: HeaderMap,
    Json(request): Json<GovernancePackExportRequest>,
) -> Result<(StatusCode, Json<GovernancePackExportResponse>), Response> {
    authorize_account_session(&state, &headers, EXPORT_CAPABILITY, ResourceAction::Create)
        .await
        .map_err(IntoResponse::into_response)?;
    let failed = |status: StatusCode, error: String| (status, error).into_response();
    let job_kind = JobKind::WorkflowRun;
    let capability_profile = state
        .capability_registry
        .profile_for_job_request(job_kind.as_str(), GOVERNANCE_PACK_EXPORT_PROTOCOL_ID)
        .map_err(|e| failed(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let job_inputs = serde_json::to_value(&request)
        .map_err(|e| failed(StatusCode::BAD_REQUEST, e.to_string()))?;
    let scope = caller.record_user_scope;
    let workspace = scope
        .workspace_id
        .clone()
        .ok_or_else(|| constant_denial().into_response())?;

    let job = state
        .surreal
        .with_record_user_scope(
            scope.clone(),
            create_job(
                &state,
                job_kind,
                GOVERNANCE_PACK_EXPORT_PROTOCOL_ID,
                // Server-enforced capability profile to prevent client-side escalation.
                capability_profile.id.as_str(),
                Some(job_inputs),
                vec![EntityRef {
                    entity_id: workspace,
                    entity_kind: "workspace".to_string(),
                }],
            ),
        )
        .await
        .map_err(|error| match error {
            JobError::Storage(StorageError::Guard("HSK-403-PROTECTED-RESOURCE")) => {
                constant_denial().into_response()
            }
            other => failed(StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
        })?;

    let export_job_id = job.job_id.to_string();
    let state_clone = state.clone();
    // A spawned task does not inherit the account of the request.
    tokio::spawn(async move {
        let _ = state_clone
            .surreal
            .with_record_user_scope(scope, start_workflow_for_job(&state_clone, job, None))
            .await;
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(GovernancePackExportResponse {
            export_job_id,
            status: "queued".to_string(),
        }),
    ))
}
