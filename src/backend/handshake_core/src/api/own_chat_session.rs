//! The lasting chat session of one person in one workspace.
//!
//! A chat needs an owner session that is registered and active. In a new workspace there is none, so the launch
//! route opens this one for the signed-in caller. It has no parent: its depth is 0, and a chat of it names it as
//! owner and as parent. The id is derived from the account, the principal, the access space and the workspace of the
//! caller, so another person or workspace has another session, and the same person finds it again after a new login.

use axum::{http::StatusCode, Json};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::operator_chat::ResolvedOperatorChatLineage;
use crate::storage::{
    surreal::{resource_authority::RecordUserScope, SurrealDatabase, SurrealStorage},
    AccessMode, Database, EntityRef, JobKind, JobMetrics, ModelSession, ModelSessionState, NewAiJob, NewModelSession,
    SafetyMode, StorageError, StorageResult,
};
use crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution;
use crate::workflows::SessionRegistry;

/// Every session id with this beginning is the chat session of somebody.
const CHAT_SESSION_PREFIX: &str = "operator-chat-session-";

/// Two launches at the same time must not both create the session.
static OPENING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) fn is_chat_session_id(session_id: &str) -> bool {
    session_id.trim().starts_with(CHAT_SESSION_PREFIX)
}

pub(crate) fn own_chat_session_id(scope: &ExactResourceScopeAttribution) -> String {
    let owner = [
        "handshake.operator-chat-session.v1".to_owned(),
        scope.owner_account_id.to_string(),
        scope.actor_principal_id.to_string(),
        scope.access_space_id.to_string(),
        scope.workspace_id.to_string(),
    ];
    format!("{CHAT_SESSION_PREFIX}{}", hex::encode(Sha256::digest(owner.join("\0").as_bytes())))
}

/// Whether the caller in `scope` may name `session_id` as an owner or a parent. The chat session of somebody else is
/// refused; every other id is judged where it is used.
pub(crate) fn may_name_session(scope: &ExactResourceScopeAttribution, session_id: &str) -> bool {
    !is_chat_session_id(session_id) || session_id.trim() == own_chat_session_id(scope)
}

/// Opens the chat session of the caller when it is not open yet. All reads and writes run with the rights of
/// `caller`.
#[cfg_attr(not(feature = "runtime-full"), allow(dead_code))]
pub(crate) async fn open_own_chat_session(
    surreal: &SurrealStorage,
    registry: &SessionRegistry,
    caller: RecordUserScope,
    scope: &ExactResourceScopeAttribution,
) -> Result<ResolvedOperatorChatLineage, (StatusCode, Json<Value>)> {
    let _opening = OPENING.lock().await;
    let database = SurrealDatabase::new(surreal.clone());
    let session = surreal
        .with_record_user_scope(caller, stored_session(&database, scope))
        .await
        .map_err(|error| {
            tracing::warn!(target: "handshake_core::operator_chat", %error, "could not open the chat session");
            match error {
                StorageError::Guard(_) => super::authority::constant_denial(),
                _ => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "chat_session_not_opened"}))),
            }
        })?;
    let session_id = session.session_id.clone();
    registry.upsert_session(session).await;
    Ok(ResolvedOperatorChatLineage {
        owner_spawn_depth: 0,
        owner_session_id: session_id.clone(),
        parent_session_id: session_id,
    })
}

async fn stored_session(
    database: &SurrealDatabase,
    scope: &ExactResourceScopeAttribution,
) -> StorageResult<ModelSession> {
    let session_id = own_chat_session_id(scope);
    match database.get_model_session(&session_id).await {
        Ok(session) if session.state == ModelSessionState::Active => return Ok(session),
        // Something ended or paused it. It is the only chat session of its person, so it opens again.
        Ok(session) => {
            return database
                .update_model_session_state(&session_id, ModelSessionState::Active, session.job_id)
                .await
        }
        Err(StorageError::NotFound(_)) => {}
        Err(error) => return Err(error),
    }
    // The rights to a model session are those of the workspace of its job. Nothing runs this job.
    let job = database
        .create_ai_job(NewAiJob {
            trace_id: Uuid::now_v7(),
            job_kind: JobKind::WorkflowRun,
            protocol_id: "hsk.operator_chat.session@v1".to_owned(),
            profile_id: "default".to_owned(),
            capability_profile_id: "Operator".to_owned(),
            access_mode: AccessMode::AnalysisOnly,
            safety_mode: SafetyMode::Normal,
            entity_refs: vec![EntityRef {
                entity_id: scope.workspace_id.to_string(),
                entity_kind: "workspace".to_owned(),
            }],
            planned_operations: Vec::new(),
            status_reason: "operator_chat_session".to_owned(),
            metrics: JobMetrics::zero(),
            job_inputs: None,
        })
        .await?;
    database
        .upsert_model_session(NewModelSession {
            engine_profile_binding: None,
            session_id,
            parent_session_id: None,
            spawn_depth: 0,
            state: ModelSessionState::Active,
            model_id: "chosen-per-message".to_owned(),
            backend: "operator_chat".to_owned(),
            parameter_class: "PUnknown".to_owned(),
            role: "operator_chat".to_owned(),
            wp_id: None,
            mt_id: None,
            work_profile_id: None,
            execution_mode: "SINGLE_MODEL_MULTI_ROLE".to_owned(),
            memory_policy: "EPHEMERAL".to_owned(),
            consent_receipt_id: None,
            capability_grants: Vec::new(),
            capability_token_ids: None,
            job_id: Some(job.job_id),
            checkpoint_artifact_id: None,
            last_checkpoint_at: None,
            checkpoint_count: 0,
            agent: Some(format!("principal://{}", scope.actor_principal_id)),
            purpose: Some("operator_chat_session".to_owned()),
        })
        .await
}
