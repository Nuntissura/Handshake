//! Flight Recorder HTTP surface.
//!
//! # Authorization boundary (WP-KERNEL-012 MT-109, FAIL_V4 remediation)
//!
//! Every route in this group is behind [`authorize_flight_recorder_request`], a fail-closed
//! `axum` middleware that mirrors the boundary already proven in [`crate::api::memory`]:
//!
//! * The caller is authenticated as a persisted account session (`x-hsk-session-token`) bound to
//!   the live native-MCP channel. No session, a forged, revoked, expired, or disabled session, or a
//!   missing channel binding is `401 HSK-401-FR-SESSION` (audited deny) and performs no recorder or
//!   EventLedger mutation. An authenticated caller the ResourceBroker denies is
//!   `403 HSK-403-PROTECTED-RESOURCE`.
//! * The route class maps to exactly one capability, resolved through
//!   `capability_registry.profile_can("Operator", ..)`. A denied capability is
//!   `403 HSK-403-FR-CAPABILITY` with no mutation.
//!   - `GET /flight_recorder` / `GET /events` require `fr.read`, and additionally
//!     `fr.read.global` when the caller omits `?wsid=` (unscoped cross-workspace enumeration).
//!   - `POST /workspaces/:workspace_id/flight_recorder/runtime_chat_event` requires
//!     `fr.ingest.runtime_chat`.
//!   - `POST /workspaces/:workspace_id/flight_recorder/native_editor_event` requires
//!     `fr.ingest.native_editor`.
//!   - `POST /diagnostics` ([`crate::api::diagnostics`]) stores a diagnostic and its event in this
//!     recorder. It has a middleware of its own, requires `fr.ingest.native_editor` as well and
//!     takes the actor from the login by the same rule as below.
//! * Every allow and every deny emits one redacted `capability_action` Flight Recorder event
//!   (`capability_id` / `actor_id` / `job_id` / `decision_outcome` only — never the session token,
//!   the request body, or the queried event payloads). If the audit write fails the request fails
//!   closed with `500`.
//!
//! # Canonical native-editor envelope contract
//!
//! `actor_id`, `actor_kind` and `workspace_id` are NO LONGER client authority:
//!
//! * `actor_id` is optional. When present it MUST equal the authenticated
//!   [`crate::api::stage::CaptureContext::actor_id`] exactly; otherwise the request is rejected
//!   with `403 HSK-403-FR-ACTOR-SPOOF` before any durable write. When absent the server fills it.
//! * `actor_kind` is optional and is derived from the authenticated context (the native-MCP
//!   binding authenticates an operator, so the lane is always `human`). A client-supplied value
//!   that disagrees is rejected with `403 HSK-403-FR-ACTOR-SPOOF`.
//! * `workspace_id` is optional. When present it MUST equal the `:workspace_id` path segment;
//!   otherwise the request is rejected with `403 HSK-403-FR-WORKSPACE` before any durable write.
//!   When absent the server fills it from the path. The path workspace must resolve to a real
//!   canonical workspace row; an unknown workspace is also `403 HSK-403-FR-WORKSPACE` (the same
//!   status as an unauthorized one, so the route never discloses workspace existence).
//!
//! # Workspace-partitioned idempotency
//!
//! The durable Flight Recorder / EventLedger identity of a native-editor event is
//! [`workspace_scoped_fr_event_id`] — a deterministic digest of
//! `(namespace, authenticated workspace_id, client event_id)`. Two workspaces that submit the same
//! client `event_id` therefore own two disjoint aggregates, so a caller cannot pre-seed another
//! workspace's `event_id`, turn its honest retry into a `409`, read its row back, or complete /
//! reconcile its pending receipt. The ingestion ack returns both `event_id` (the client id, echoed
//! canonicalized) and `fr_event_id` (the durable server-derived id used by `GET /flight_recorder`).

use crate::flight_recorder::RecorderError;
use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::models::ErrorResponse;
use crate::storage::surreal::resource_authority::ResourceAuthorityError;
use crate::storage::StorageError;
use crate::AppState;
use axum::{
    extract::{Path, Query, Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use surrealdb::types::{RecordId, RecordIdKey, SurrealValue};
use uuid::Uuid;

type ApiError = (StatusCode, Json<ErrorResponse>);
type ApiResult<T> = Result<T, ApiError>;

/// Recorder read, scoped to one workspace named by `?wsid=`.
pub(crate) const FR_READ_CAPABILITY: &str = "fr.read";
/// Strictly higher capability required to omit `?wsid=` and enumerate every workspace.
const FR_READ_GLOBAL_CAPABILITY: &str = "fr.read.global";
const FR_INGEST_RUNTIME_CHAT_CAPABILITY: &str = "fr.ingest.runtime_chat";
/// Also admits the diagnostics that a person stores over `POST /diagnostics`.
pub(crate) const FR_INGEST_NATIVE_EDITOR_CAPABILITY: &str = "fr.ingest.native_editor";
/// The capability profile the authenticated native-MCP binding resolves to. `capture_context`
/// only ever mints `actor_kind = "operator"`, so this mirrors `api::memory`'s proven boundary.
const FR_CAPABILITY_PROFILE: &str = "Operator";

/// Recorder-relative ingestion paths. Named so the workspace-scoped route, the middleware's
/// capability router, and the native client all share exactly one spelling.
pub const NATIVE_EDITOR_INGEST_PATH: &str = "/flight_recorder/native_editor_event";
pub const RUNTIME_CHAT_INGEST_PATH: &str = "/flight_recorder/runtime_chat_event";

fn invalid_event() -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse {
            error: "HSK-400-INVALID-EVENT",
        }),
    )
}

fn unauthenticated_recorder() -> ApiError {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse {
            error: "HSK-401-FR-SESSION",
        }),
    )
}

fn capability_denied() -> ApiError {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: "HSK-403-FR-CAPABILITY",
        }),
    )
}

/// One status for "workspace does not exist" and "workspace is not yours", so the route never
/// discloses which workspaces exist.
fn workspace_denied() -> ApiError {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: "HSK-403-FR-WORKSPACE",
        }),
    )
}

fn actor_spoof_denied() -> ApiError {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: "HSK-403-FR-ACTOR-SPOOF",
        }),
    )
}

fn audit_failed_closed() -> ApiError {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: "HSK-500-FR-CAPABILITY-AUDIT",
        }),
    )
}

fn event_conflict() -> ApiError {
    (
        StatusCode::CONFLICT,
        Json(ErrorResponse {
            error: "HSK-409-EVENT-ID-CONFLICT",
        }),
    )
}

/// Maps EventLedger append failures for the native-editor ingestion path. Only the
/// idempotency-content conflict is a caller-visible `409`; the ledger raises it as either the
/// bare `Conflict(code)` variant or `ConflictDetails { code, .. }` (from `ensure_same_event`,
/// which carries the payload-hash/aggregate diagnostic), so both spellings of the same code
/// must map identically. Every other storage failure stays an opaque `500`.
fn map_native_editor_ledger_error(error: crate::storage::StorageError) -> ApiError {
    match error {
        crate::storage::StorageError::Validation(_) => event_conflict(),
        crate::storage::StorageError::Guard("HSK-403-PROTECTED-RESOURCE") => capability_denied(),
        crate::storage::StorageError::Conflict(code)
        | crate::storage::StorageError::ConflictDetails { code, .. }
            if code.starts_with(
                "kernel event idempotency key was reused with different event content",
            ) =>
        {
            event_conflict()
        }
        other => db_error(other),
    }
}

fn db_error(err: impl std::fmt::Display) -> ApiError {
    tracing::error!(target: "handshake_core", error = %err, "flight_recorder_db_error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: "HSK-500-DB",
        }),
    )
}

#[derive(Serialize, Deserialize, Debug)]
pub struct FlightEvent {
    pub event_id: String,
    pub trace_id: String,
    pub timestamp: String,
    pub actor: String,
    pub actor_id: String,
    pub event_type: String,
    pub job_id: Option<String>,
    pub workflow_id: Option<String>,
    pub model_id: Option<String>,
    pub model_session_id: Option<String>,
    pub wsids: Vec<String>,
    pub activity_span_id: Option<String>,
    pub session_span_id: Option<String>,
    pub capability_id: Option<String>,
    pub policy_decision_id: Option<String>,
    pub payload: Value,
}

#[derive(Deserialize, Debug, Default)]
pub struct EventFilter {
    pub event_id: Option<Uuid>,
    pub job_id: Option<String>,
    pub trace_id: Option<Uuid>,
    pub model_session_id: Option<String>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub actor: Option<String>,
    pub actor_id: Option<String>,
    pub surface: Option<String>,
    pub event_type: Option<String>,
    pub wsid: Option<String>,
}

pub fn routes(state: AppState) -> Router {
    spawn_native_editor_reconciler(state.clone());
    let middleware_state = state.clone();
    Router::new()
        .route("/flight_recorder", get(list_events))
        .route("/events", get(list_events)) // backward-compatible path
        // Both ingestion routes are workspace-scoped: the PATH is the workspace authority, so a
        // body field can never widen it. The unscoped `/flight_recorder/{runtime_chat,
        // native_editor}_event` paths are deliberately gone — they had no bindable workspace
        // authority and were the FAIL_V4 unauthenticated write surface.
        .route(
            concat!(
                "/workspaces/:workspace_id",
                "/flight_recorder/runtime_chat_event"
            ),
            post(record_runtime_chat_event),
        )
        .route(
            concat!(
                "/workspaces/:workspace_id",
                "/flight_recorder/native_editor_event"
            ),
            post(record_native_editor_event),
        )
        .layer(middleware::from_fn_with_state(
            middleware_state,
            authorize_flight_recorder_request,
        ))
        .with_state(state)
}

/// The authenticated recorder authority the middleware hands to every handler. Handlers read
/// identity ONLY from here — never from headers or the request body, both of which the caller
/// controls.
#[derive(Clone)]
pub(crate) struct RecorderAuthority {
    pub(crate) ctx: crate::api::stage::CaptureContext,
    /// The `:workspace_id` path segment, present for the ingestion routes.
    pub(crate) workspace_id: Option<String>,
    pub(crate) attribution:
        crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
    /// Every login session of this person in this access space, filled for a read only. They prove
    /// who caused an event that carries no scope of its own. `Err` is the reason why they could not
    /// be read; it is for the log and never for an answer.
    own_sessions: Result<Vec<RecordId>, String>,
}

impl RecorderAuthority {
    fn resource_scope(&self) -> crate::swarm_orchestration::resource_scope::ResourceScopeQuery {
        crate::swarm_orchestration::resource_scope::ResourceScopeQuery::for_owner(
            self.attribution.owner_account_id,
        )
        .within_workspace(self.attribution.workspace_id.clone())
    }

    /// Whether this caller may read a recorded event: account, principal, access space and workspace
    /// must be those of the caller. The session may differ, so that a person still sees the own
    /// events after a new login. An event without complete attribution belongs to nobody.
    fn recorded(&self, event: &crate::flight_recorder::FlightRecorderEvent) -> bool {
        serde_json::from_value::<
            crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution,
        >(event.payload.clone())
        .is_ok_and(|stored| {
            stored.owner_account_id == self.attribution.owner_account_id
                && stored.actor_principal_id == self.attribution.actor_principal_id
                && stored.access_space_id == self.attribution.access_space_id
                && stored.workspace_id == self.attribution.workspace_id
        })
    }
}

impl RecorderAuthority {
    /// The bounded native-editor actor lane the authenticated context maps to. `capture_context`
    /// authenticates the native shell as an operator, so the lane is `human`; agent/system lanes
    /// have no authenticating binding today and must not be reachable from a request body.
    fn native_editor_actor_kind(&self) -> NativeEditorActorKind {
        authenticated_actor_lane(&self.ctx.actor_kind)
    }
}

/// The recorder actor lane of an authenticated `actor_kind`.
pub(crate) fn authenticated_actor_lane(actor_kind: &str) -> NativeEditorActorKind {
    match actor_kind {
        "operator" => NativeEditorActorKind::Human,
        "agent" | "local_model" | "cloud_model" => NativeEditorActorKind::Agent,
        _ => NativeEditorActorKind::System,
    }
}

/// Route class -> required capability. Fail-closed: an unmapped path under this router is denied.
fn flight_recorder_capability_for_request(method: &Method, path: &str) -> Option<&'static str> {
    if method == Method::POST {
        if path.ends_with(NATIVE_EDITOR_INGEST_PATH) {
            return Some(FR_INGEST_NATIVE_EDITOR_CAPABILITY);
        }
        if path.ends_with(RUNTIME_CHAT_INGEST_PATH) {
            return Some(FR_INGEST_RUNTIME_CHAT_CAPABILITY);
        }
        return None;
    }
    if method == Method::GET && matches!(path, "/flight_recorder" | "/events") {
        return Some(FR_READ_CAPABILITY);
    }
    None
}

/// `/workspaces/{workspace_id}/flight_recorder/...` -> the path workspace segment.
fn workspace_id_from_recorder_path(path: &str) -> Option<String> {
    let mut segments = path.trim_start_matches('/').split('/');
    match (segments.next(), segments.next(), segments.next()) {
        (Some("workspaces"), Some(workspace_id), Some("flight_recorder"))
            if !workspace_id.is_empty() =>
        {
            Some(workspace_id.to_owned())
        }
        _ => None,
    }
}

/// The single redacted audit shape for every recorder authorization decision. Matches the
/// `capability_action` FR contract exactly (`capability_id` / `actor_id` / `job_id` /
/// `decision_outcome`), so no token, path, query, or event payload can leak through the audit.
async fn record_flight_recorder_capability_decision(
    state: &AppState,
    ctx: Option<&crate::api::stage::CaptureContext>,
    capability_id: &'static str,
    decision_outcome: &'static str,
    workspace_id: Option<String>,
) -> Result<(), crate::flight_recorder::RecorderError> {
    let trace_id = Uuid::now_v7();
    let policy_decision_id = format!("native-fr-capability:{trace_id}");
    let actor_id = ctx
        .map(|ctx| ctx.actor_id.as_str())
        .unwrap_or("unauthenticated-native-client");
    let actor = if ctx.is_some() {
        crate::flight_recorder::FlightRecorderActor::Human
    } else {
        crate::flight_recorder::FlightRecorderActor::System
    };
    let mut event = crate::flight_recorder::FlightRecorderEvent::new(
        crate::flight_recorder::FlightRecorderEventType::CapabilityAction,
        actor,
        trace_id,
        json!({
            "capability_id": capability_id,
            "actor_id": actor_id,
            "job_id": null,
            "decision_outcome": decision_outcome,
        }),
    )
    .with_actor_id(actor_id)
    .with_capability_id(capability_id)
    .with_policy_decision_id(policy_decision_id);
    if let Some(workspace_id) = workspace_id {
        event = event.with_wsids(vec![workspace_id]);
    }
    state.flight_recorder.record_event(event).await
}

/// Audit an in-handler decision (the unscoped-read escalation) and map an audit failure to a
/// fail-closed `500`.
async fn audit_recorder_decision(
    state: &AppState,
    ctx: Option<&crate::api::stage::CaptureContext>,
    capability_id: &'static str,
    decision_outcome: &'static str,
    workspace_id: Option<String>,
) -> ApiResult<()> {
    record_flight_recorder_capability_decision(
        state,
        ctx,
        capability_id,
        decision_outcome,
        workspace_id,
    )
    .await
    .map_err(|error| {
        tracing::error!(
            target: "handshake_core::flight_recorder_api",
            capability_id,
            error = ?error,
            "flight_recorder_capability_audit_failed"
        );
        audit_failed_closed()
    })
}

/// Fail-closed authorization for the WHOLE flight-recorder route group.
async fn authorize_flight_recorder_request(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let workspace_id = workspace_id_from_recorder_path(&path).or_else(|| {
        request.uri().query().and_then(|query| {
            query.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                (key == "wsid" && !value.trim().is_empty()).then(|| value.trim().to_owned())
            })
        })
    });
    let Some(capability_id) = flight_recorder_capability_for_request(request.method(), &path)
    else {
        // An unmapped path under this router has no capability contract; deny rather than
        // silently pass an unclassified recorder request through.
        return capability_denied().into_response();
    };

    // An omitted selector is still sent through the broker as a non-existent exact resource so
    // the denial is durable and constant-shape rather than becoming an unaudited early return.
    let workspace_id = workspace_id.unwrap_or_else(|| "__unscoped__".to_owned());
    let action = if request.method() == Method::GET {
        crate::storage::surreal::resource_authority::ResourceAction::Read
    } else {
        crate::storage::surreal::resource_authority::ResourceAction::Create
    };
    // MT-111 AC-111-2 (Operator ruling 2026-09-22): 401 = no valid authentication, 403 =
    // authenticated but not permitted. Authenticate the session before any resource resolution, so
    // a missing, malformed, forged, revoked, expired, or disabled session is one uniform 401 that
    // cannot disclose whether the selected recorder resource exists (Master Spec §2.3.13.12.3(7)).
    // The gate is unchanged: an authenticated caller still passes the full ResourceBroker check.
    if crate::api::authority::authenticated_session_credentials(&state, request.headers())
        .await
        .is_err()
    {
        if record_flight_recorder_capability_decision(
            &state,
            None,
            capability_id,
            "deny",
            Some(workspace_id.clone()),
        )
        .await
        .is_err()
        {
            return audit_failed_closed().into_response();
        }
        return unauthenticated_recorder().into_response();
    }
    let authority = match crate::api::authority::authorize_request(
        &state,
        request.headers(),
        capability_id,
        crate::storage::surreal::resource_authority::ResourceKind::FlightRecorder,
        &workspace_id,
        action,
    )
    .await
    {
        Ok(authority) => authority,
        Err(error) => {
            if record_flight_recorder_capability_decision(
                &state,
                None,
                capability_id,
                "deny",
                Some(workspace_id.clone()),
            )
            .await
            .is_err()
            {
                return audit_failed_closed().into_response();
            }
            return error.into_response();
        }
    };
    let ctx = authority.capture_context();
    // Recorded under the granted login, so that this person can read the own decision.
    if state
        .surreal
        .with_record_user_scope(
            authority.record_user_scope.clone(),
            record_flight_recorder_capability_decision(
                &state,
                Some(&ctx),
                capability_id,
                "allow",
                Some(workspace_id.clone()),
            ),
        )
        .await
        .is_err()
    {
        return audit_failed_closed().into_response();
    }

    let attribution = match serde_json::from_value(json!({
        "owner_account_id": authority.account_id,
        "actor_principal_id": authority.principal_id,
        "authenticated_session_id": authority.session_id,
        "access_space_id": authority.access_space_id,
        "workspace_id": workspace_id,
    })) {
        Ok(attribution) => attribution,
        Err(_) => return workspace_denied().into_response(),
    };
    // A login may read only its own current session row, so the backend itself reads the others,
    // before the scope of the login starts. A failure goes on to the handler: the read that needs
    // the sessions answers for it.
    let own_sessions = if request.method() == Method::GET {
        own_login_sessions(
            &state,
            &authority.account_id,
            &authority.principal_id,
            &authority.access_space_id,
        )
        .await
        .map_err(|error| error.to_string())
    } else {
        Ok(Vec::new())
    };
    let record_user_scope = authority.record_user_scope.clone();
    request.extensions_mut().insert(RecorderAuthority {
        ctx,
        workspace_id: Some(workspace_id),
        attribution,
        own_sessions,
    });
    state
        .surreal
        .with_record_user_scope(record_user_scope, next.run(request))
        .await
}

#[derive(SurrealValue)]
struct OwnSessionBindings {
    account: RecordId,
    principal: RecordId,
    space: RecordId,
}

/// The ids of all login sessions of one person in one access space, ended ones included. Runs with
/// the rights of the backend: the arguments must come from the authorized login of the request.
pub(crate) async fn own_login_sessions(
    state: &AppState,
    account_id: &str,
    principal_id: &str,
    access_space_id: &str,
) -> Result<Vec<RecordId>, crate::storage::surreal::SurrealStorageError> {
    let bindings = OwnSessionBindings {
        account: RecordId::new("local_accounts", account_id.to_owned()),
        principal: RecordId::new("principals", principal_id.to_owned()),
        space: RecordId::new("access_spaces", access_space_id.to_owned()),
    };
    state
        .surreal
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values(
                        "SELECT VALUE id FROM authenticated_sessions WHERE principal_id = $principal \
                         AND account_id = $account AND access_space_id = $space;",
                        bindings,
                    )
                    .await
            })
        })
        .await
}

/// The ids of `sessions` as the recorder stores them.
pub(crate) fn session_keys(sessions: &[RecordId]) -> Vec<String> {
    sessions
        .iter()
        .filter_map(|session| match &session.key {
            RecordIdKey::String(id) => Some(id.clone()),
            _ => None,
        })
        .collect()
}

#[derive(SurrealValue)]
struct OwnReceiptBindings {
    keys: Vec<String>,
    workspace_id: String,
    sessions: Vec<RecordId>,
}

/// The result window of the recorder.
const RECORDER_READ_LIMIT: usize = 200;

/// The newest memory events among `candidates` that the caller caused: their receipt is stored
/// under one of `own_sessions`, the login sessions of the caller. The login of the request reads
/// the receipts, with its permissions. Reading goes on until a whole result window is proven or no
/// candidate is left, so the events of others never displace one of the caller.
async fn own_memory_events(
    state: &AppState,
    authority: &RecorderAuthority,
    own_sessions: &[RecordId],
    candidates: Vec<(Uuid, String)>,
) -> Result<Vec<Uuid>, crate::storage::surreal::SurrealStorageError> {
    let mut own = Vec::new();
    for page in candidates.chunks(RECORDER_READ_LIMIT) {
        let bindings = OwnReceiptBindings {
            keys: page.iter().map(|(_, key)| key.clone()).collect(),
            workspace_id: authority.attribution.workspace_id.as_str().to_owned(),
            sessions: own_sessions.to_vec(),
        };
        let receipts: Vec<String> = state
            .surreal
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .query_values(
                            "SELECT VALUE idempotency_key FROM kernel_event_ledger \
                             WHERE idempotency_key IN $keys \
                             AND aggregate_type IN ['fems_memory_proposal', 'fems_memory_commit'] \
                             AND wsids = [$workspace_id] AND authority_session_id IN $sessions;",
                            bindings,
                        )
                        .await
                })
            })
            .await?;
        let proven: HashSet<String> = receipts.into_iter().collect();
        own.extend(
            page.iter()
                .filter(|(_, key)| proven.contains(key))
                .map(|(event_id, _)| *event_id),
        );
        if own.len() >= RECORDER_READ_LIMIT {
            own.truncate(RECORDER_READ_LIMIT);
            break;
        }
    }
    Ok(own)
}

/// Bind the path workspace to canonical authority before any durable write. Authorization is the
/// conjunction of a live record-user session, the exact delegated capability, and an active grant
/// for the path workspace; the body can only confirm that workspace and cannot widen it.
/// A client-asserted workspace that does not resolve is denied, never created implicitly.
async fn authorize_recorder_workspace(state: &AppState, workspace_id: &str) -> ApiResult<()> {
    if workspace_id.trim().is_empty() {
        return Err(workspace_denied());
    }
    match state.storage.get_workspace(workspace_id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(workspace_denied()),
        Err(error) => Err(db_error(error)),
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeChatEventType {
    RuntimeChatMessageAppended,
    RuntimeChatAns001Validation,
    RuntimeChatSessionClosed,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeChatEventV0_1 {
    pub schema_version: String,
    pub event_id: String,
    pub ts_utc: String,
    pub session_id: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_packet_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wsid: Option<String>,

    #[serde(rename = "type")]
    pub event_type: RuntimeChatEventType,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_role: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ans001_sha256: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub ans001_compliant: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub violation_clauses: Option<Vec<String>>,
}

/// Namespace for the durable Flight Recorder identity of a runtime-chat event.
const RUNTIME_CHAT_EVENT_ID_NAMESPACE: &str = "hsk.runtime_chat.fr_event_id@1";

/// Build the recorder row of a runtime-chat event whose `wsid` is already bound to the path.
///
/// The client's `event_id` is the fixed code of the event kind (`FR-EVT-RUNTIME-CHAT-101` to `103`)
/// and identifies nothing. The durable identity is therefore a digest of the authenticated workspace
/// and of the payload exactly as it is stored: the five attribution fields and the whole content,
/// normalized and with sorted keys. A request that is sent again keeps its id, also after a restart;
/// any other content, a new `ts_utc` included, is a new event.
fn runtime_chat_fr_event(
    event: &RuntimeChatEventV0_1,
    workspace_id: &str,
    authority: &RecorderAuthority,
) -> ApiResult<crate::flight_recorder::FlightRecorderEvent> {
    let trace_id = match Uuid::parse_str(event.session_id.trim()) {
        Ok(parsed) if parsed != Uuid::nil() => parsed,
        _ => return Err(invalid_event()),
    };

    let event_type = match event.event_type {
        RuntimeChatEventType::RuntimeChatMessageAppended => {
            crate::flight_recorder::FlightRecorderEventType::RuntimeChatMessageAppended
        }
        RuntimeChatEventType::RuntimeChatAns001Validation => {
            crate::flight_recorder::FlightRecorderEventType::RuntimeChatAns001Validation
        }
        RuntimeChatEventType::RuntimeChatSessionClosed => {
            crate::flight_recorder::FlightRecorderEventType::RuntimeChatSessionClosed
        }
    };

    let mut payload = match serde_json::to_value(event) {
        Ok(value) => value,
        Err(err) => return Err(db_error(err)),
    };
    authority
        .attribution
        .stamp_json_object(&mut payload)
        .map_err(db_error)?;
    let mut fr_event = crate::flight_recorder::FlightRecorderEvent::new(
        event_type,
        crate::flight_recorder::FlightRecorderActor::System,
        trace_id,
        payload,
    )
    .with_actor_id("runtime_chat");

    if let Some(job_id) = event.job_id.clone() {
        fr_event = fr_event.with_job_id(job_id);
    }
    if let Some(wsid) = event.wsid.clone() {
        fr_event = fr_event.with_wsids(vec![wsid]);
    }
    fr_event.normalize_payload();
    let mut hasher = Sha256::new();
    hasher.update(RUNTIME_CHAT_EVENT_ID_NAMESPACE.as_bytes());
    hasher.update([0u8]);
    hasher.update(workspace_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(crate::kernel::context_bundle::canonical_json_bytes(
        &fr_event.payload,
    ));
    fr_event.event_id = event_uuid_from_digest(&hasher.finalize());
    Ok(fr_event)
}

/// Workspace-scoped runtime-chat ingestion.
///
/// The FR actor stays the canonical `system` / `runtime_chat` lane (the recorder contract requires
/// `runtime_chat_*` events to be system-actor, and that identifier was never client-supplied), but
/// the workspace attribution is now taken from the authenticated PATH: a body `wsid` may only
/// confirm it, never widen or redirect it.
async fn record_runtime_chat_event(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Extension(authority): Extension<RecorderAuthority>,
    Json(mut event): Json<RuntimeChatEventV0_1>,
) -> ApiResult<Json<Value>> {
    debug_assert_eq!(
        authority.workspace_id.as_deref(),
        Some(workspace_id.as_str())
    );
    if let Some(claimed) = event.wsid.as_deref() {
        if claimed.trim() != workspace_id {
            return Err(workspace_denied());
        }
    }
    authorize_recorder_workspace(&state, &workspace_id).await?;
    // Server-derived from here on; the client's spelling never reaches the recorder.
    event.wsid = Some(workspace_id.clone());

    let fr_event = runtime_chat_fr_event(&event, &workspace_id, &authority)?;
    let trace_id = fr_event.trace_id;
    let fr_event_id = fr_event.event_id.to_string();

    // The recorder refuses a repeat, because its row carries the time of the first arrival. When the
    // stored row holds this same content, the repeat continues to the receipt and gets the first
    // answer; this also repairs a row whose receipt was not written.
    if let Err(error) = state.flight_recorder.record_event(fr_event.clone()).await {
        let stored = state
            .flight_recorder
            .list_events(crate::flight_recorder::EventFilter {
                event_id: Some(fr_event.event_id),
                resource_scope: Some(authority.resource_scope()),
                ..Default::default()
            })
            .await
            .map_err(map_recorder_err)?;
        if !stored.first().is_some_and(|stored| {
            stored.event_type == fr_event.event_type && stored.payload == fr_event.payload
        }) {
            return Err(map_recorder_err(error));
        }
    }
    state
        .flight_recorder
        .confirm_recorded(fr_event.event_id)
        .await
        .map_err(map_recorder_err)?;

    // MT-154 AC-154-5 (Master Spec 02-system-architecture.md:2773/2774): the Flight Recorder
    // row is a diagnostic projection (D-154-2); the durable, session-attributed authority record of
    // this ingestion is a kernel_event_ledger receipt written by the account record user (the
    // middleware scope) with the session principal as actor, never the `runtime_chat` system lane.
    let mut receipt_payload = json!({
        "receipt_kind": "runtime_chat_flight_recorder_recorded",
        "workspace_id": workspace_id,
        "event_id": event.event_id.trim(),
        "fr_event_id": fr_event_id,
        "event_type": serde_json::to_value(&event.event_type).map_err(db_error)?,
    });
    authority
        .attribution
        .stamp_json_object(&mut receipt_payload)
        .map_err(db_error)?;
    let receipt = NewKernelEvent::builder(
        workspace_id.clone(),
        event.session_id.trim().to_owned(),
        KernelEventType::FlightRecorderMirrorRecorded,
        authority.ctx.actor.clone(),
    )
    .aggregate("runtime_chat_event", fr_event_id.clone())
    .idempotency_key(format!("runtime-chat-fr-recorded:{fr_event_id}"))
    .source_component("runtime_chat_fr_ingestion")
    .correlation_id(trace_id.to_string())
    .payload(receipt_payload)
    .build()
    .map_err(db_error)?;
    let appended = state
        .storage
        .append_kernel_event(receipt)
        .await
        .map_err(map_native_editor_ledger_error)?;
    if appended.actor.actor_id() != authority.ctx.actor_id {
        return Err(event_conflict());
    }

    Ok(Json(json!({
        "ok": true,
        "fr_event_id": fr_event_id,
        "receipt_event_id": appended.event_id,
    })))
}

/// The native-editor event schema version this ingestion endpoint accepts. Matches the
/// frontend MT-036 `NATIVE_EDITOR_SCHEMA_VERSION`.
pub const NATIVE_EDITOR_SCHEMA_VERSION: &str = "hsk.native_editor@0.1";

/// The CLOSED native-editor + interop event vocabulary this endpoint accepts. Unknown
/// kinds are rejected at decode (serde), keeping the typed-event discipline. Wire strings
/// are snake_case: the 8 `NativeEditorAction` kinds plus the 5 interop kinds the frontend
/// manifest names (its SCREAMING_SNAKE names map 1:1 to these snake_case wire kinds, e.g.
/// `STAGE_EMBED_BACK` -> `stage_embed_back`).
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NativeEditorFrEventKind {
    // NativeEditorAction kinds (MT-036 event_emitter.rs).
    DocumentSaved,
    CodeEdit,
    EmbedCreated,
    CanvasNodePlaced,
    CrossRefInserted,
    UndoFired,
    RouteToStage,
    // Interop kinds named by the frontend other-pillar interop manifest.
    StageEmbedBack,
    CalendarEventBound,
    ActivitySpanCorrelated,
    LocusRefResolved,
    LocusReverseLookup,
}

impl NativeEditorFrEventKind {
    /// The stable snake_case wire string carried in the FR payload `kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            NativeEditorFrEventKind::DocumentSaved => "document_saved",
            NativeEditorFrEventKind::CodeEdit => "code_edit",
            NativeEditorFrEventKind::EmbedCreated => "embed_created",
            NativeEditorFrEventKind::CanvasNodePlaced => "canvas_node_placed",
            NativeEditorFrEventKind::CrossRefInserted => "cross_ref_inserted",
            NativeEditorFrEventKind::UndoFired => "undo_fired",
            NativeEditorFrEventKind::RouteToStage => "route_to_stage",
            NativeEditorFrEventKind::StageEmbedBack => "stage_embed_back",
            NativeEditorFrEventKind::CalendarEventBound => "calendar_event_bound",
            NativeEditorFrEventKind::ActivitySpanCorrelated => "activity_span_correlated",
            NativeEditorFrEventKind::LocusRefResolved => "locus_ref_resolved",
            NativeEditorFrEventKind::LocusReverseLookup => "locus_reverse_lookup",
        }
    }
}

/// Which Flight Recorder actor lane a native-editor event belongs to (bounded). Defaults
/// to `human` (native editors are a human-facing surface); a swarm agent driving a native
/// editor passes `agent`.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NativeEditorActorKind {
    Human,
    Agent,
    System,
}

/// The versioned native-editor Flight Recorder ingestion envelope. Closed field set
/// (`deny_unknown_fields`) + closed `kind` vocabulary — free text is only allowed inside
/// the bounded, named `payload` object (rejected if it is not a JSON object).
///
/// `actor_id`, `actor_kind` and `workspace_id` are NOT client authority (see the module header):
/// they are optional confirmations of the authenticated request context. A value that disagrees
/// with the context is rejected with `403` before any durable write; an absent value is filled
/// server-side. Once canonicalized every stored envelope carries the server-derived identity, so
/// the durable EventLedger/Flight Recorder attribution can never be caller-forged.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct NativeEditorFrEventV0_1 {
    pub schema_version: String,
    pub event_id: String,
    pub ts_utc: String,
    pub kind: NativeEditorFrEventKind,
    #[serde(default)]
    pub actor_id: Option<String>,

    #[serde(default)]
    pub actor_kind: Option<NativeEditorActorKind>,
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_packet_id: Option<String>,

    /// The bounded, per-kind structured payload. When present it MUST be a JSON object
    /// (no top-level free-text/array smuggling).
    #[serde(default)]
    pub payload: Value,
}

impl NativeEditorFrEventV0_1 {
    /// The server-derived actor id. Only meaningful after the handler (or the reconciler reading a
    /// canonicalized stored envelope) has bound it to the authenticated context.
    pub fn canonical_actor_id(&self) -> &str {
        self.actor_id.as_deref().unwrap_or_default()
    }

    /// The server-derived workspace id (the authenticated `:workspace_id` path segment).
    pub fn canonical_workspace_id(&self) -> &str {
        self.workspace_id.as_deref().unwrap_or_default()
    }
}

/// Namespace for the workspace-partitioned durable Flight Recorder event identity.
const NATIVE_EDITOR_EVENT_ID_NAMESPACE: &str = "hsk.native_editor.fr_event_id@1";

/// Derive the durable Flight Recorder / EventLedger identity of a native-editor event from the
/// AUTHENTICATED workspace plus the client-supplied `event_id`.
///
/// This is what partitions idempotency and conflict ownership per workspace. The client `event_id`
/// alone is caller-controlled, so using it directly as the durable key let any caller pre-seed an
/// id another workspace would later submit and convert that workspace's honest retry into a `409`,
/// or read its row back through `GET /flight_recorder?event_id=`. Mixing the authenticated
/// workspace into the digest makes the two aggregates disjoint while staying deterministic, so
/// retries and restart reconciliation still converge on exactly one row.
pub fn workspace_scoped_fr_event_id(workspace_id: &str, client_event_id: Uuid) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(NATIVE_EDITOR_EVENT_ID_NAMESPACE.as_bytes());
    hasher.update([0u8]);
    hasher.update(workspace_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(client_event_id.as_bytes());
    event_uuid_from_digest(&hasher.finalize())
}

fn event_uuid_from_digest(digest: &[u8]) -> Uuid {
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 9562 version 8 (custom / name-based digest) + variant 10x.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn non_empty_string(map: &serde_json::Map<String, Value>, key: &str) -> bool {
    map.get(key)
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
}

fn optional_non_empty_string(map: &serde_json::Map<String, Value>, key: &str) -> bool {
    map.get(key)
        .is_none_or(|value| value.as_str().is_some_and(|text| !text.trim().is_empty()))
}

fn only_keys(map: &serde_json::Map<String, Value>, allowed: &[&str]) -> bool {
    map.keys().all(|key| allowed.contains(&key.as_str()))
}

fn non_empty_string_array(map: &serde_json::Map<String, Value>, key: &str) -> bool {
    map.get(key)
        .and_then(Value::as_array)
        .is_some_and(|values| {
            !values.is_empty()
                && values
                    .iter()
                    .all(|value| value.as_str().is_some_and(|text| !text.trim().is_empty()))
        })
}

fn sha256_string(map: &serde_json::Map<String, Value>, key: &str) -> bool {
    map.get(key)
        .and_then(Value::as_str)
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Validate the per-kind payload contract for [`NATIVE_EDITOR_SCHEMA_VERSION`]. Stage route and
/// embed-back receipts may carry the same `causal_action_id`; legacy uncorrelated 0.1 producers remain
/// valid, while a present correlation must be a non-blank string and every other field stays closed.
fn valid_native_editor_payload(kind: NativeEditorFrEventKind, payload: &Value) -> bool {
    let Some(map) = payload.as_object() else {
        return false;
    };
    match kind {
        NativeEditorFrEventKind::DocumentSaved => {
            only_keys(
                map,
                &[
                    "document_id",
                    "content_hash",
                    "save_receipt_event_id",
                    "actor_kind",
                    "kernel_task_run_id",
                    "session_run_id",
                    "correlation_id",
                ],
            ) && non_empty_string(map, "document_id")
                && sha256_string(map, "content_hash")
                && [
                    "save_receipt_event_id",
                    "actor_kind",
                    "kernel_task_run_id",
                    "session_run_id",
                ]
                .iter()
                .all(|key| non_empty_string(map, key))
                && non_empty_string(map, "correlation_id")
        }
        NativeEditorFrEventKind::CodeEdit => {
            only_keys(map, &["file_path", "line_delta"])
                && non_empty_string(map, "file_path")
                && map.get("line_delta").and_then(Value::as_i64).is_some()
        }
        NativeEditorFrEventKind::EmbedCreated => {
            only_keys(map, &["embed_kind", "item_id", "target_document_id"])
                && non_empty_string(map, "embed_kind")
                && non_empty_string(map, "item_id")
                && non_empty_string(map, "target_document_id")
        }
        NativeEditorFrEventKind::CanvasNodePlaced => {
            only_keys(map, &["canvas_id", "node_id", "node_kind"])
                && non_empty_string(map, "canvas_id")
                && non_empty_string(map, "node_id")
                && non_empty_string(map, "node_kind")
        }
        NativeEditorFrEventKind::CrossRefInserted => {
            only_keys(map, &["ref_kind", "symbol_entity_id", "target_document_id"])
                && non_empty_string(map, "ref_kind")
                && non_empty_string(map, "symbol_entity_id")
                && non_empty_string(map, "target_document_id")
        }
        NativeEditorFrEventKind::UndoFired => {
            only_keys(map, &["scope"])
                && matches!(
                    map.get("scope").and_then(Value::as_str),
                    Some("local" | "cross_pane")
                )
        }
        NativeEditorFrEventKind::RouteToStage => {
            only_keys(map, &["content_kind", "causal_action_id"])
                && non_empty_string(map, "content_kind")
                && optional_non_empty_string(map, "causal_action_id")
        }
        NativeEditorFrEventKind::StageEmbedBack => {
            only_keys(
                map,
                &[
                    "artifact_id",
                    "target_pane_id",
                    "sha256",
                    "manifest_ref",
                    "causal_action_id",
                ],
            ) && non_empty_string(map, "artifact_id")
                && non_empty_string(map, "target_pane_id")
                && sha256_string(map, "sha256")
                && non_empty_string(map, "manifest_ref")
                && optional_non_empty_string(map, "causal_action_id")
        }
        NativeEditorFrEventKind::CalendarEventBound => {
            only_keys(map, &["date", "document_id", "calendar_event_id"])
                && non_empty_string(map, "date")
                && NaiveDate::parse_from_str(
                    map.get("date").and_then(Value::as_str).unwrap_or_default(),
                    "%Y-%m-%d",
                )
                .is_ok()
                && non_empty_string(map, "document_id")
                && non_empty_string(map, "calendar_event_id")
        }
        NativeEditorFrEventKind::ActivitySpanCorrelated => {
            only_keys(
                map,
                &[
                    "calendar_event_id",
                    "activity_span_id",
                    "edited_document_ids",
                ],
            ) && non_empty_string(map, "calendar_event_id")
                && non_empty_string(map, "activity_span_id")
                && non_empty_string_array(map, "edited_document_ids")
        }
        NativeEditorFrEventKind::LocusRefResolved => {
            only_keys(map, &["locus_uri", "target_kind", "target_id"])
                && non_empty_string(map, "locus_uri")
                && matches!(
                    map.get("target_kind").and_then(Value::as_str),
                    Some("work_packet" | "microtask")
                )
                && non_empty_string(map, "target_id")
        }
        NativeEditorFrEventKind::LocusReverseLookup => {
            only_keys(map, &["locus_uri", "document_ids"])
                && non_empty_string(map, "locus_uri")
                && non_empty_string_array(map, "document_ids")
        }
    }
}

fn canonical_receipt_actor_kind(request_actor_kind: &str) -> Option<&'static str> {
    match request_actor_kind {
        "operator" => Some("operator"),
        "system" => Some("system"),
        "validator" => Some("validation_runner"),
        "local_model" | "cloud_model" => Some("model_adapter"),
        _ => None,
    }
}

/// Authenticate a native `document_saved` claim against the immutable EventLedger row minted by the
/// canonical knowledge-document save. A caller-provided UUID or a receipt for another document,
/// workspace, actor, run, correlation, or content hash is rejected before any native ledger/FR write.
async fn validate_document_save_receipt(
    state: &AppState,
    event: &NativeEditorFrEventV0_1,
) -> ApiResult<()> {
    let payload = event.payload.as_object().ok_or_else(invalid_event)?;
    let receipt_id = payload
        .get("save_receipt_event_id")
        .and_then(Value::as_str)
        .ok_or_else(invalid_event)?;
    let document_id = payload
        .get("document_id")
        .and_then(Value::as_str)
        .ok_or_else(invalid_event)?;
    let row = state
        .storage
        .list_kernel_events_for_aggregate("knowledge_rich_document", document_id)
        .await
        .map_err(db_error)?
        .into_iter()
        .find(|row| row.event_id == receipt_id)
        .ok_or_else(invalid_event)?;

    let receipt_payload = row.payload.as_object().ok_or_else(invalid_event)?;
    let request_actor_kind = payload
        .get("actor_kind")
        .and_then(Value::as_str)
        .and_then(canonical_receipt_actor_kind)
        .ok_or_else(invalid_event)?;
    let correlation = row.correlation_id.as_deref();
    let claimed_correlation = payload
        .get("correlation_id")
        .and_then(|value| value.as_str().map(str::to_owned));

    // WP-KERNEL-012 MT-120 — receipt OWNERSHIP anchor.
    //
    // This is a STRENGTHENING, not a relaxation. The comparison used to read the ledger `actor_id`
    // COLUMN, which is the CLIENT-declared per-agent attribution supplied by the save request header,
    // while `event.canonical_actor_id()` is the SERVER-derived `handshake-native:{pid}:{fingerprint}`
    // principal. Those two values can never be equal for a real product save, so the clause rejected
    // every legitimate save: a guard that always fails is an outage wearing a security costume, and it
    // enforces nothing. The comparison now reads a SERVER-WRITTEN receipt-payload field that only an
    // authenticated document-save can produce (`knowledge_documents::save_document` stamps it from
    // `stage::capture_context`, never from the request body). That makes the invariant MT-109 wants —
    // a save receipt is claimable only by the principal that minted it — actually enforceable, while
    // per-agent attribution survives untouched in the `actor_id` column.
    //
    // Fail-closed: an absent, non-string, or blank field is UNCLAIMABLE, and a blank claiming actor
    // can never match a blank minted principal. This stays an UNCONDITIONAL conjunct below.
    let minted_by_principal = receipt_payload
        .get(crate::api::knowledge_documents::SAVE_RECEIPT_MINTED_BY_PRINCIPAL_FIELD)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|principal| !principal.is_empty());
    let claiming_principal = Some(event.canonical_actor_id().trim()).filter(|id| !id.is_empty());
    let receipt_owned_by_claimant = matches!(
        (minted_by_principal, claiming_principal),
        (Some(minted), Some(claiming)) if minted == claiming
    );

    let authentic = row.event_type == KernelEventType::KnowledgeRichDocumentSaved
        && row.aggregate_type == "knowledge_rich_document"
        && row.aggregate_id == document_id
        && row.actor.actor_kind() == request_actor_kind
        // The canonical save receipt must belong to the SAME authenticated principal that is now
        // claiming it: `event.actor_id` is server-derived by this point, and `minted_by_principal`
        // is server-written by the save route, so a caller cannot bind its native event to another
        // principal's document-save receipt. See the MT-120 note above.
        && receipt_owned_by_claimant
        && row.kernel_task_run_id == payload["kernel_task_run_id"].as_str().unwrap_or_default()
        && row.session_run_id == payload["session_run_id"].as_str().unwrap_or_default()
        && correlation == claimed_correlation.as_deref()
        && receipt_payload.get("event").and_then(Value::as_str) == Some("saved")
        && receipt_payload.get("workspace_id").and_then(Value::as_str)
            == Some(event.canonical_workspace_id())
        && receipt_payload.get("content_hash").and_then(Value::as_str)
            == payload.get("content_hash").and_then(Value::as_str);
    if !authentic {
        return Err(invalid_event());
    }
    Ok(())
}

fn map_recorder_err(err: crate::flight_recorder::RecorderError) -> ApiError {
    match err {
        crate::flight_recorder::RecorderError::InvalidEvent(_) => invalid_event(),
        other => db_error(other),
    }
}

fn native_editor_fr_event_from_envelope(
    event: &NativeEditorFrEventV0_1,
) -> ApiResult<crate::flight_recorder::FlightRecorderEvent> {
    let client_event_uuid = Uuid::parse_str(event.event_id.trim()).map_err(|_| invalid_event())?;
    // A canonicalized envelope always carries the server-derived actor/workspace. If either is
    // missing the envelope never passed the authorization boundary and must not become an FR row.
    let workspace_id = event
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid_event)?;
    let actor_id = event
        .actor_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid_event)?;
    let event_uuid = workspace_scoped_fr_event_id(workspace_id, client_event_uuid);
    let timestamp = DateTime::parse_from_rfc3339(event.ts_utc.trim())
        .map_err(|_| invalid_event())?
        .with_timezone(&Utc);
    let trace_id = event
        .session_id
        .as_deref()
        .and_then(|session| Uuid::parse_str(session.trim()).ok())
        .filter(|id| *id != Uuid::nil())
        .unwrap_or(event_uuid);
    let actor = match event.actor_kind.unwrap_or(NativeEditorActorKind::Human) {
        NativeEditorActorKind::Human => crate::flight_recorder::FlightRecorderActor::Human,
        NativeEditorActorKind::Agent => crate::flight_recorder::FlightRecorderActor::Agent,
        NativeEditorActorKind::System => crate::flight_recorder::FlightRecorderActor::System,
    };
    let kind = event.kind.as_str();
    let surface = event
        .surface
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| event.pane_id.clone());
    let payload = json!({
        "event_family": "native_editor",
        "schema": NATIVE_EDITOR_SCHEMA_VERSION,
        "schema_version": NATIVE_EDITOR_SCHEMA_VERSION,
        "action": kind,
        "kind": kind,
        "editor_surface": surface,
        "ops": [ { "kind": kind, "payload": event.payload.clone() } ],
        "pane_id": event.pane_id,
        "workspace_id": workspace_id,
        "actor_id": actor_id,
        // The caller's own correlation id, preserved for client-side reconciliation. It is NOT the
        // durable identity: `fr_event.event_id` is the workspace-partitioned derivation.
        "client_event_id": client_event_uuid.to_string(),
        // Keep the payload spelling identical to the typed TIMESTAMPTZ identity. A partial FR write
        // built from an equivalent RFC3339 spelling (`Z` versus `+00:00`) must converge with the
        // canonical retry instead of conflicting with itself.
        "ts_utc": timestamp.to_rfc3339(),
        "native_payload": event.payload,
    });
    let mut fr_event = crate::flight_recorder::FlightRecorderEvent::new(
        crate::flight_recorder::FlightRecorderEventType::System,
        actor,
        trace_id,
        payload,
    )
    .with_actor_id(actor_id)
    .with_wsids(vec![workspace_id.to_owned()]);
    fr_event.event_id = event_uuid;
    fr_event.timestamp = timestamp;
    if let Some(session_id) = event.session_id.clone() {
        fr_event = fr_event.with_session_span(session_id);
    }
    // The recorder normalizes string content before insert. Normalize the comparison copy too,
    // otherwise a valid decomposed-Unicode envelope would insert successfully and conflict with its
    // own retry after the stored row had been normalized.
    fr_event.normalize_payload();
    Ok(fr_event)
}

fn native_editor_fr_event_matches(
    stored: &crate::flight_recorder::FlightRecorderEvent,
    expected: &crate::flight_recorder::FlightRecorderEvent,
) -> bool {
    stored.event_id == expected.event_id
        && stored.trace_id == expected.trace_id
        // The recorder stores microseconds, while RFC3339 inputs and chrono can
        // carry nanoseconds. Requiring nanosecond equality makes an event conflict with its own
        // readback whenever the caller supplied sub-microsecond precision because readback uses the
        // recorder's integer microsecond boundary. The immutable payload below still compares the
        // original `ts_utc` exactly, so comparing the typed timestamp at the recorder's actual
        // precision does not weaken envelope identity.
        && stored.timestamp.timestamp_micros() == expected.timestamp.timestamp_micros()
        && stored.actor == expected.actor
        && stored.actor_id == expected.actor_id
        && stored.event_type == expected.event_type
        && stored.job_id == expected.job_id
        && stored.workflow_id == expected.workflow_id
        && stored.model_id == expected.model_id
        && stored.model_session_id == expected.model_session_id
        && stored.wsids == expected.wsids
        && stored.activity_span_id == expected.activity_span_id
        && stored.session_span_id == expected.session_span_id
        && stored.capability_id == expected.capability_id
        && stored.policy_decision_id == expected.policy_decision_id
        && stored.payload == expected.payload
}

const NATIVE_EDITOR_RECONCILE_INTERVAL: Duration = Duration::from_secs(2);
const NATIVE_EDITOR_RECONCILE_MAX_PAUSE: Duration = Duration::from_secs(600);
/// A fault of a store passes, so what it stopped comes back sooner than what was refused.
const NATIVE_EDITOR_RECONCILE_MAX_FAULT_PAUSE: Duration = Duration::from_secs(30);
/// The login of the reconciler is valid for one hour; it is replaced before that.
const NATIVE_EDITOR_RECONCILE_LOGIN_AGE: Duration = Duration::from_secs(50 * 60);
const NATIVE_EDITOR_RECONCILE_PAGE: i64 = 1_000;
const NATIVE_EDITOR_RECONCILE_NO_WORKSPACE: &str = "the receipt names no workspace";

/// 2 seconds doubled for every earlier attempt, at most ten minutes.
fn native_editor_reconcile_pause(attempts: u32) -> Duration {
    NATIVE_EDITOR_RECONCILE_INTERVAL
        .saturating_mul(1 << attempts.min(16))
        .min(NATIVE_EDITOR_RECONCILE_MAX_PAUSE)
}

fn native_editor_reconcile_fault_pause(faults: u32) -> Duration {
    native_editor_reconcile_pause(faults).min(NATIVE_EDITOR_RECONCILE_MAX_FAULT_PAUSE)
}

fn spawn_native_editor_reconciler(state: AppState) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        let mut reconciler = NativeEditorReconciler::default();
        let mut failures = 0_u32;
        let mut logged: Option<String> = None;
        loop {
            match reconciler.pass(&state, Instant::now()).await {
                Ok(()) => {
                    failures = 0;
                    logged = None;
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    if logged.as_ref() != Some(&error) {
                        tracing::warn!(error = %error, "native-editor Flight Recorder reconciliation pass failed");
                        logged = Some(error);
                    }
                }
            }
            tokio::time::sleep(native_editor_reconcile_fault_pause(failures)).await;
        }
    });
}

/// When a row, or the login itself, may be tried again.
struct ReconcileRetry {
    attempts: u32,
    next: Instant,
    /// The reason that was logged last; an equal one is not logged again.
    logged: Option<String>,
}

impl ReconcileRetry {
    fn first(now: Instant) -> Self {
        Self {
            attempts: 0,
            next: now,
            logged: None,
        }
    }

    fn postpone(&mut self, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        self.next = now + native_editor_reconcile_pause(self.attempts);
    }

    /// Returns whether this refusal has to be logged.
    fn refuse(&mut self, now: Instant, reason: &str) -> bool {
        self.postpone(now);
        self.log_once(reason)
    }

    /// Like `refuse`, but without a long pause: not here and not at a later refusal.
    fn fault(&mut self, now: Instant, reason: &str) -> bool {
        self.attempts = self.attempts.min(3) + 1;
        self.next = now + native_editor_reconcile_fault_pause(self.attempts);
        self.log_once(reason)
    }

    fn log_once(&mut self, reason: &str) -> bool {
        if self.logged.as_deref() == Some(reason) {
            return false;
        }
        self.logged = Some(reason.to_owned());
        true
    }
}

/// Repairs pending native-editor mirrors. The state is kept in memory only: after a restart every
/// pending row is tried again at once. No row is deleted or marked as done here; a row leaves the
/// backlog only through its own completion receipt.
#[derive(Default)]
struct NativeEditorReconciler {
    login: Option<(crate::api::authority::ReconciliationAuthority, Instant)>,
    login_retry: Option<ReconcileRetry>,
    /// Logins that were replaced because a row was refused, since the last pass without one.
    replaced: u32,
    rows: HashMap<String, ReconcileRetry>,
    not_provisioned: bool,
}

impl NativeEditorReconciler {
    /// An error is a fault of the store that stopped the whole pass, never a refusal.
    async fn pass(&mut self, state: &AppState, now: Instant) -> Result<(), String> {
        // The backend itself reads which rows are pending. This only decides whether there is
        // work: no login and no audit row without it. Every row that is repaired is read again
        // below by the login of the reconciler, with its permissions.
        let pending: HashMap<String, Option<String>> = pending_native_editor_receipts(state)
            .await?
            .into_iter()
            .map(|row| {
                let workspace_id = native_editor_pending_workspace(&row);
                (row.event_id, workspace_id)
            })
            .collect();
        self.rows
            .retain(|event_id, _| pending.contains_key(event_id));
        let mut due = HashSet::new();
        for (event_id, workspace_id) in pending {
            if self.rows.get(&event_id).is_some_and(|row| row.next > now) {
                continue;
            }
            if workspace_id.is_some() {
                due.insert(event_id);
            } else {
                // No login may read such a receipt, and there is no workspace to authorize.
                self.refuse(&event_id, now, NATIVE_EDITOR_RECONCILE_NO_WORKSPACE);
            }
        }
        if due.is_empty() {
            return Ok(());
        }
        let Some((authority, since)) = self.current_login(state, now).await? else {
            return Ok(());
        };
        // A login can be older than a grant or a policy version. Such a refusal belongs to the
        // login, not to the row, so the row is tried once more with a new one before it waits.
        let may_replace =
            now.saturating_duration_since(since) >= native_editor_reconcile_pause(self.replaced);
        let mut replace = false;
        let mut refused = false;

        let readable = match state
            .surreal
            .with_record_user_scope(
                authority.record_user_scope.clone(),
                pending_native_editor_receipts(state),
            )
            .await
        {
            Ok(readable) => readable,
            Err(error) => {
                // The check of the login does not cover everything its scope needs, so a login that
                // cannot read is not kept.
                self.login = None;
                return Err(error);
            }
        };
        for row in readable {
            if !due.remove(&row.event_id) {
                continue;
            }
            let event_id = row.event_id.clone();
            let Some(workspace_id) = native_editor_pending_workspace(&row) else {
                self.refuse(&event_id, now, NATIVE_EDITOR_RECONCILE_NO_WORKSPACE);
                continue;
            };
            let scope = match crate::api::authority::authorize_reconciliation_workspace(
                state,
                &authority,
                &workspace_id,
                FR_INGEST_NATIVE_EDITOR_CAPABILITY,
            )
            .await
            {
                Ok(scope) => scope,
                Err(ResourceAuthorityError::Denied { .. }) if may_replace => {
                    replace = true;
                    continue;
                }
                Err(ResourceAuthorityError::Denied { .. }) => {
                    // The error text holds a new decision id every time.
                    refused = true;
                    self.refuse(&event_id, now, "the workspace authorization was refused");
                    continue;
                }
                Err(error) => {
                    self.fault(&event_id, now, &error.to_string());
                    continue;
                }
            };
            let repaired = state
                .surreal
                .with_record_user_scope(scope, reconcile_native_editor_pending_receipt(state, row))
                .await;
            match repaired {
                // A receipt from before the completion hash stays in the backlog although it is
                // complete, so it waits like every other row.
                Ok(()) => self
                    .rows
                    .entry(event_id)
                    .or_insert_with(|| ReconcileRetry::first(now))
                    .postpone(now),
                Err(NativeEditorRepairError::Refused(reason)) => {
                    self.refuse(&event_id, now, &reason)
                }
                Err(NativeEditorRepairError::Fault(reason)) => self.fault(&event_id, now, &reason),
            }
        }

        // What is left was not visible to the login. A row that its own request has completed in
        // the meantime is no longer pending and needs nothing.
        if !due.is_empty() {
            for row in pending_native_editor_receipts(state).await? {
                if !due.contains(&row.event_id) {
                    continue;
                }
                if may_replace {
                    replace = true;
                } else {
                    refused = true;
                    self.refuse(
                        &row.event_id,
                        now,
                        "the reconciliation login may not read the receipt",
                    );
                }
            }
        }
        if replace {
            self.replaced = self.replaced.saturating_add(1);
            self.login = None;
        } else if !refused {
            self.replaced = 0;
        }
        Ok(())
    }

    /// The kept login, checked against the stored session and grant, or a new one. `None` while
    /// there is none to be had.
    async fn current_login(
        &mut self,
        state: &AppState,
        now: Instant,
    ) -> Result<Option<(crate::api::authority::ReconciliationAuthority, Instant)>, String> {
        if let Some((authority, since)) = self.login.take() {
            if now.saturating_duration_since(since) < NATIVE_EDITOR_RECONCILE_LOGIN_AGE {
                match crate::api::authority::confirm_reconciliation_authority(
                    state,
                    &authority,
                    FR_INGEST_NATIVE_EDITOR_CAPABILITY,
                )
                .await
                {
                    Ok(()) => {
                        self.login = Some((authority, since));
                        return Ok(self.login.clone());
                    }
                    Err(ResourceAuthorityError::Denied { .. }) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
        }
        if self
            .login_retry
            .as_ref()
            .is_some_and(|retry| retry.next > now)
        {
            return Ok(None);
        }
        // Normal before the first owner is set up; also the state after the grant is withdrawn.
        if !state
            .surreal
            .reconciliation_principal_is_provisioned()
            .await
            .map_err(|error| error.to_string())?
        {
            if !self.not_provisioned {
                self.not_provisioned = true;
                tracing::info!("native-editor reconciliation waits for its service identity");
            }
            return Ok(None);
        }
        self.not_provisioned = false;
        match crate::api::authority::reconciliation_authority(
            state,
            FR_INGEST_NATIVE_EDITOR_CAPABILITY,
        )
        .await
        {
            Ok(authority) => {
                self.login_retry = None;
                self.login = Some((authority, now));
                Ok(self.login.clone())
            }
            Err(error @ ResourceAuthorityError::Denied { .. }) => {
                let retry = self
                    .login_retry
                    .get_or_insert_with(|| ReconcileRetry::first(now));
                if retry.refuse(now, "refused") {
                    tracing::warn!(error = %error, "native-editor reconciliation login refused; it is tried again with growing pauses");
                }
                Ok(None)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn refuse(&mut self, event_id: &str, now: Instant, reason: &str) {
        let row = self
            .rows
            .entry(event_id.to_owned())
            .or_insert_with(|| ReconcileRetry::first(now));
        if row.refuse(now, reason) {
            tracing::error!(
                event_id,
                reason,
                "native-editor pending mirror could not reconcile; it stays pending and is tried again with growing pauses"
            );
        }
    }

    fn fault(&mut self, event_id: &str, now: Instant, reason: &str) {
        let row = self
            .rows
            .entry(event_id.to_owned())
            .or_insert_with(|| ReconcileRetry::first(now));
        if row.fault(now, reason) {
            tracing::error!(
                event_id,
                reason,
                "native-editor pending mirror was stopped by a storage fault; it is tried again within 30 seconds"
            );
        }
    }
}

/// Every pending native-editor receipt that the current storage scope may read, in ledger order.
async fn pending_native_editor_receipts(
    state: &AppState,
) -> Result<Vec<crate::kernel::KernelEvent>, String> {
    let mut rows = Vec::new();
    let mut after_event_sequence = 0_i64;
    loop {
        let page = state
            .storage
            .list_pending_native_editor_mirrors(after_event_sequence, NATIVE_EDITOR_RECONCILE_PAGE)
            .await
            .map_err(|error| error.to_string())?;
        let last_page = (page.len() as i64) < NATIVE_EDITOR_RECONCILE_PAGE;
        for row in &page {
            after_event_sequence = after_event_sequence.max(row.event_sequence);
        }
        rows.extend(page);
        if last_page {
            return Ok(rows);
        }
        tokio::task::yield_now().await;
    }
}

fn native_editor_pending_workspace(row: &crate::kernel::KernelEvent) -> Option<String> {
    row.payload
        .get("envelope")
        .and_then(|value| value.get("workspace_id"))
        .and_then(Value::as_str)
        .filter(|workspace_id| !workspace_id.trim().is_empty())
        .map(str::to_owned)
}

fn native_editor_completion_matches(
    pending: &crate::kernel::KernelEvent,
    completed: &crate::kernel::KernelEvent,
) -> bool {
    let Some(envelope_value) = pending.payload.get("envelope") else {
        return false;
    };
    let Ok(envelope) = serde_json::from_value::<NativeEditorFrEventV0_1>(envelope_value.clone())
    else {
        return false;
    };
    let Ok(expected) = build_native_editor_completion(pending, &envelope) else {
        return false;
    };
    kernel_event_matches_new(completed, &expected)
}

fn kernel_event_matches_new(
    stored: &crate::kernel::KernelEvent,
    expected: &NewKernelEvent,
) -> bool {
    stored.event_version == expected.event_version
        && stored.kernel_task_run_id == expected.kernel_task_run_id
        && stored.session_run_id == expected.session_run_id
        && stored.aggregate_type == expected.aggregate_type
        && stored.aggregate_id == expected.aggregate_id
        && stored.idempotency_key == expected.idempotency_key
        && stored.event_type == expected.event_type
        && stored.actor == expected.actor
        && stored.causation_id == expected.causation_id
        && stored.correlation_id == expected.correlation_id
        && stored.payload_hash == expected.payload_hash
        && stored.source_component == expected.source_component
        && stored.payload == expected.payload
}

#[cfg(test)]
tokio::task_local! {
    static NATIVE_EDITOR_PENDING_APPEND_BARRIER: std::sync::Arc<tokio::sync::Barrier>;
}

fn native_editor_completion_payload(envelope: &NativeEditorFrEventV0_1) -> Value {
    // `fr_event_id` is the DURABLE workspace-partitioned id actually written to the recorder; the
    // caller's own id is preserved separately so client-side reconciliation still has its handle.
    let fr_event_id = Uuid::parse_str(envelope.event_id.trim())
        .map(|client_event_id| {
            workspace_scoped_fr_event_id(envelope.canonical_workspace_id(), client_event_id)
                .to_string()
        })
        .unwrap_or_default();
    json!({
        "receipt_kind": "native_editor_flight_recorder_recorded",
        "fr_event_id": fr_event_id,
        "client_event_id": envelope.event_id,
        "fr_event_type": "system",
        "envelope": envelope,
    })
}

fn native_editor_completion_payload_with_origin(
    envelope: &NativeEditorFrEventV0_1,
    origin: &Value,
) -> Result<Value, String> {
    let mut payload = native_editor_completion_payload(envelope);
    if origin.get("owner_account_id").is_some() {
        let attribution: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution =
            serde_json::from_value(origin.clone()).map_err(|e| e.to_string())?;
        attribution
            .stamp_json_object(&mut payload)
            .map_err(|e| e.to_string())?;
    }
    Ok(payload)
}

fn build_native_editor_pending(
    envelope: &NativeEditorFrEventV0_1,
    expected_fr: &crate::flight_recorder::FlightRecorderEvent,
) -> Result<NewKernelEvent, String> {
    let actor_id = envelope.canonical_actor_id().to_owned();
    let actor = match &expected_fr.actor {
        crate::flight_recorder::FlightRecorderActor::Human => KernelActor::Operator(actor_id),
        _ => KernelActor::System(actor_id),
    };
    let workspace_id = envelope.canonical_workspace_id().to_owned();
    let kernel_task_run_id = envelope
        .work_packet_id
        .clone()
        .unwrap_or_else(|| workspace_id.clone());
    let session_run_id = envelope
        .session_id
        .clone()
        .unwrap_or_else(|| envelope.event_id.clone());
    // Aggregate identity and idempotency are BOTH workspace-partitioned. `expected_fr.event_id` is
    // the workspace-scoped derivation, and the idempotency key names the authenticated workspace
    // explicitly so an operator reading the ledger can see the tenant boundary directly.
    let durable_event_id = expected_fr.event_id.to_string();

    let mut payload = json!({
        "receipt_kind": "native_editor_flight_recorder_pending",
        "expected_completion_payload_hash": crate::kernel::context_bundle::sha256_hex(
            &crate::kernel::context_bundle::canonical_json_bytes(
                &native_editor_completion_payload_with_origin(envelope, &expected_fr.payload)?)),
        "envelope": envelope,
    });
    if expected_fr.payload.get("owner_account_id").is_some() {
        let attribution: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution =
            serde_json::from_value(expected_fr.payload.clone()).map_err(|e| e.to_string())?;
        attribution
            .stamp_json_object(&mut payload)
            .map_err(|e| e.to_string())?;
    }
    NewKernelEvent::builder(
        kernel_task_run_id,
        session_run_id,
        KernelEventType::FlightRecorderMirrorPending,
        actor,
    )
    .aggregate("native_editor_event", durable_event_id)
    .idempotency_key(format!(
        "native-editor-fr-pending:{workspace_id}:{}",
        envelope.event_id
    ))
    .source_component("native_editor_fr_ingestion")
    .correlation_id(expected_fr.trace_id.to_string())
    .payload(payload)
    .build()
    .map_err(|error| error.to_string())
}

fn native_editor_pending_receipt_matches(
    pending: &crate::kernel::KernelEvent,
    envelope: &NativeEditorFrEventV0_1,
    expected_fr: &crate::flight_recorder::FlightRecorderEvent,
) -> bool {
    let Ok(mut expected) = build_native_editor_pending(envelope, expected_fr) else {
        return false;
    };
    if kernel_event_matches_new(pending, &expected) {
        return true;
    }
    // Pre-hardening pending receipts did not carry the expected completion hash.
    // Keep them recoverable without rewriting append-only rows: reconstruct their
    // original closed payload and require the same exact immutable-event match.
    if pending
        .payload
        .get("expected_completion_payload_hash")
        .is_none()
    {
        if let Value::Object(payload) = &mut expected.payload {
            payload.remove("expected_completion_payload_hash");
        }
        expected.payload_hash = crate::kernel::context_bundle::sha256_hex(
            &crate::kernel::context_bundle::canonical_json_bytes(&expected.payload),
        );
        return kernel_event_matches_new(pending, &expected);
    }
    false
}

fn build_native_editor_completion(
    pending_receipt: &crate::kernel::KernelEvent,
    envelope: &NativeEditorFrEventV0_1,
) -> Result<NewKernelEvent, String> {
    let payload = native_editor_completion_payload_with_origin(envelope, &pending_receipt.payload)?;
    NewKernelEvent::builder(
        pending_receipt.kernel_task_run_id.clone(),
        pending_receipt.session_run_id.clone(),
        KernelEventType::FlightRecorderMirrorRecorded,
        pending_receipt.actor.clone(),
    )
    // Reuse the pending receipt's already workspace-partitioned aggregate identity so a caller can
    // never complete or reconcile another workspace's pending mirror.
    .aggregate("native_editor_event", pending_receipt.aggregate_id.clone())
    .idempotency_key(format!(
        "native-editor-fr-complete:{}:{}",
        envelope.canonical_workspace_id(),
        envelope.event_id
    ))
    .source_component("native_editor_fr_ingestion")
    .causation_id(pending_receipt.event_id.clone())
    .correlation_id(
        pending_receipt
            .correlation_id
            .clone()
            .unwrap_or_else(|| envelope.event_id.clone()),
    )
    .payload(payload)
    .build()
    .map_err(|error| error.to_string())
}

/// Why a pending mirror could not be repaired.
#[derive(Debug, thiserror::Error)]
enum NativeEditorRepairError {
    /// The receipt, or what is stored for it, does not allow the repair.
    #[error("{0}")]
    Refused(String),
    /// The ledger or the recorder failed; the same repair can succeed later.
    #[error("{0}")]
    Fault(String),
}

impl From<StorageError> for NativeEditorRepairError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::Database(_) | StorageError::Migration(_) => {
                Self::Fault(error.to_string())
            }
            _ => Self::Refused(error.to_string()),
        }
    }
}

impl From<RecorderError> for NativeEditorRepairError {
    fn from(error: RecorderError) -> Self {
        let reason = format!("native-editor pending mirror remains queued: {error}");
        match error {
            RecorderError::InvalidEvent(_) => Self::Refused(reason),
            RecorderError::SinkError(_) | RecorderError::LockError => Self::Fault(reason),
        }
    }
}

async fn reconcile_native_editor_pending_receipt(
    state: &AppState,
    pending_receipt: crate::kernel::KernelEvent,
) -> Result<(), NativeEditorRepairError> {
    let refused = NativeEditorRepairError::Refused;
    let aggregate_events = state
        .storage
        .list_kernel_events_for_aggregate(
            &pending_receipt.aggregate_type,
            &pending_receipt.aggregate_id,
        )
        .await?;
    if aggregate_events
        .iter()
        .any(|event| native_editor_completion_matches(&pending_receipt, event))
    {
        return Ok(());
    }
    let envelope: NativeEditorFrEventV0_1 = serde_json::from_value(
        pending_receipt
            .payload
            .get("envelope")
            .cloned()
            .ok_or_else(|| refused("pending native-editor receipt lacks envelope".to_owned()))?,
    )
    .map_err(|error| refused(error.to_string()))?;
    let attribution: crate::swarm_orchestration::resource_scope::ExactResourceScopeAttribution =
        serde_json::from_value(pending_receipt.payload.clone()).map_err(|_| {
            refused("pending native-editor original attribution is unavailable".to_owned())
        })?;
    if attribution.workspace_id.as_str() != envelope.canonical_workspace_id() {
        return Err(refused(
            "pending native-editor original workspace conflicts with envelope".to_owned(),
        ));
    }
    let original_scope = crate::swarm_orchestration::resource_scope::ResourceScopeQuery::for_owner(
        attribution.owner_account_id,
    )
    .within_workspace(attribution.workspace_id.clone());
    let mut expected = native_editor_fr_event_from_envelope(&envelope)
        .map_err(|_| refused("pending native-editor envelope is invalid".to_owned()))?;
    attribution
        .stamp_json_object(&mut expected.payload)
        .map_err(|e| refused(e.to_string()))?;
    if !native_editor_pending_receipt_matches(&pending_receipt, &envelope, &expected) {
        return Err(refused(format!(
            "native-editor pending receipt {} is not authentic",
            pending_receipt.event_id
        )));
    }
    let existing = state
        .flight_recorder
        .list_events(crate::flight_recorder::EventFilter {
            event_id: Some(expected.event_id),
            resource_scope: Some(original_scope),
            ..Default::default()
        })
        .await?;
    if let Some(stored) = existing.first() {
        if !native_editor_fr_event_matches(stored, &expected) {
            return Err(refused(format!(
                "native-editor pending receipt {} conflicts with existing Flight Recorder row",
                envelope.event_id
            )));
        }
    } else {
        let event_id = expected.event_id;
        state.flight_recorder.record_event(expected).await?;
        state.flight_recorder.confirm_recorded(event_id).await?;
    }

    let completion =
        build_native_editor_completion(&pending_receipt, &envelope).map_err(refused)?;
    state.storage.append_kernel_event(completion).await?;
    Ok(())
}

/// AC-109-1: accept a versioned native-editor event envelope, land it in the FR authority
/// store (readable via the existing GET route), idempotent on the workspace-partitioned durable
/// event id, and durably mirror it into the kernel EventLedger.
///
/// Authorization is enforced twice over: [`authorize_flight_recorder_request`] already proved the
/// caller holds `fr.ingest.native_editor` on a live binding, and this handler then binds actor and
/// workspace attribution to that authenticated context BEFORE the first durable write.
async fn record_native_editor_event(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Extension(authority): Extension<RecorderAuthority>,
    Json(mut event): Json<NativeEditorFrEventV0_1>,
) -> ApiResult<Json<Value>> {
    debug_assert_eq!(
        authority.workspace_id.as_deref(),
        Some(workspace_id.as_str())
    );

    // ---- Attribution binding (before ANY durable mutation) --------------------------------
    // A body-supplied actor/workspace may only CONFIRM the authenticated context; it can never
    // set, widen, or redirect it.
    let authenticated_actor_id = authority.ctx.actor_id.clone();
    let authenticated_actor_kind = authority.native_editor_actor_kind();
    if let Some(claimed_actor_id) = event.actor_id.as_deref() {
        if claimed_actor_id.trim() != authenticated_actor_id {
            return Err(actor_spoof_denied());
        }
    }
    if let Some(claimed_actor_kind) = event.actor_kind {
        if claimed_actor_kind != authenticated_actor_kind {
            return Err(actor_spoof_denied());
        }
    }
    if let Some(claimed_workspace_id) = event.workspace_id.as_deref() {
        if claimed_workspace_id.trim() != workspace_id {
            return Err(workspace_denied());
        }
    }
    authorize_recorder_workspace(&state, &workspace_id).await?;

    if event.schema_version.trim() != NATIVE_EDITOR_SCHEMA_VERSION {
        return Err(invalid_event());
    }
    let event_uuid = match Uuid::parse_str(event.event_id.trim()) {
        Ok(id) if id != Uuid::nil() => id,
        _ => return Err(invalid_event()),
    };
    if event.pane_id.trim().is_empty() {
        return Err(invalid_event());
    }
    let timestamp = DateTime::parse_from_rfc3339(event.ts_utc.trim())
        .map_err(|_| invalid_event())?
        .with_timezone(&Utc);
    let session_id = match event.session_id.as_deref() {
        Some(raw) => match Uuid::parse_str(raw.trim()) {
            Ok(id) if id != Uuid::nil() => Some(id.to_string()),
            _ => return Err(invalid_event()),
        },
        None => None,
    };
    if !valid_native_editor_payload(event.kind, &event.payload) {
        return Err(invalid_event());
    }

    // Canonicalize every common envelope identity before the first durable write. Equivalent lexical
    // UUID/timestamp spellings must converge on one embedded aggregate/idempotency state machine and
    // one Flight Recorder UUID, never create parallel mirrors for the same logical event.
    //
    // Actor and workspace are OVERWRITTEN from the authenticated context here, so everything
    // downstream — the save-receipt authentication, the pending receipt, the FR row, the derived
    // durable id — reads server-derived identity only.
    event.schema_version = NATIVE_EDITOR_SCHEMA_VERSION.to_owned();
    event.event_id = event_uuid.to_string();
    event.ts_utc = timestamp.to_rfc3339();
    event.actor_id = Some(authenticated_actor_id);
    event.actor_kind = Some(authenticated_actor_kind);
    event.workspace_id = Some(workspace_id.clone());
    event.pane_id = event.pane_id.trim().to_owned();
    event.surface = event
        .surface
        .take()
        .and_then(|surface| (!surface.trim().is_empty()).then(|| surface.trim().to_owned()));
    event.session_id = session_id;
    event.work_packet_id = event.work_packet_id.take().and_then(|work_packet| {
        (!work_packet.trim().is_empty()).then(|| work_packet.trim().to_owned())
    });

    // Runs AFTER canonicalization so the receipt is authenticated against the server-derived
    // actor/workspace, not against anything the caller claimed.
    if event.kind == NativeEditorFrEventKind::DocumentSaved {
        validate_document_save_receipt(&state, &event).await?;
    }
    if serde_json::to_vec(&event.payload)
        .map(|bytes| bytes.len() > 64 * 1024)
        .unwrap_or(true)
    {
        return Err(invalid_event());
    }

    let kind_str = event.kind.as_str();
    let mut fr_event = native_editor_fr_event_from_envelope(&event)?;
    let mut original_attribution = authority.attribution.clone();
    let prior = state
        .storage
        .list_kernel_events_for_aggregate("native_editor_event", &fr_event.event_id.to_string())
        .await
        .map_err(map_native_editor_ledger_error)?;
    let prior_pending: Vec<_> = prior
        .into_iter()
        .filter(|row| row.event_type == KernelEventType::FlightRecorderMirrorPending)
        .collect();
    if prior_pending.len() > 1 {
        return Err(event_conflict());
    }
    if let Some(pending) = prior_pending.first() {
        original_attribution =
            serde_json::from_value(pending.payload.clone()).map_err(|_| event_conflict())?;
        original_attribution
            .authorize(&authority.resource_scope())
            .map_err(|_| workspace_denied())?;
    }
    original_attribution
        .stamp_json_object(&mut fr_event.payload)
        .map_err(db_error)?;
    // The durable, workspace-partitioned recorder identity. Every idempotency/conflict probe below
    // uses THIS id, never the caller-controlled `event_uuid`.
    let durable_event_uuid = fr_event.event_id;
    // Durable EventLedger mirror is written FIRST and is idempotent. If the subsequent FR write fails,
    // a retry converges by reusing this receipt and completing the missing FR row. The former FR-first
    // ordering could strand an FR row forever without its required EventLedger mirror.
    let pending_receipt = build_native_editor_pending(&event, &fr_event).map_err(db_error)?;

    #[cfg(test)]
    if prior_pending.is_empty() {
        if let Ok(barrier) = NATIVE_EDITOR_PENDING_APPEND_BARRIER.try_with(Clone::clone) {
            barrier.wait().await;
        }
    }

    let pending_receipt = if let Some(pending) = prior_pending.into_iter().next() {
        pending
    } else {
        match state.storage.append_kernel_event(pending_receipt).await {
            Ok(pending) => pending,
            Err(error)
                if matches!(&error,
                crate::storage::StorageError::Conflict(code)
                | crate::storage::StorageError::ConflictDetails { code, .. }
                    if *code == "kernel event idempotency key was reused with different event content") =>
            {
                let mut winners = state
                    .storage
                    .list_kernel_events_for_aggregate(
                        "native_editor_event",
                        &durable_event_uuid.to_string(),
                    )
                    .await
                    .map_err(map_native_editor_ledger_error)?
                    .into_iter()
                    .filter(|row| row.event_type == KernelEventType::FlightRecorderMirrorPending);
                let winner = winners.next().ok_or_else(event_conflict)?;
                if winners.next().is_some() {
                    return Err(event_conflict());
                }
                original_attribution =
                    serde_json::from_value(winner.payload.clone()).map_err(|_| event_conflict())?;
                original_attribution
                    .authorize(&authority.resource_scope())
                    .map_err(|_| workspace_denied())?;
                fr_event = native_editor_fr_event_from_envelope(&event)?;
                original_attribution
                    .stamp_json_object(&mut fr_event.payload)
                    .map_err(db_error)?;
                if !native_editor_pending_receipt_matches(&winner, &event, &fr_event) {
                    return Err(event_conflict());
                }
                winner
            }
            Err(error) => return Err(map_native_editor_ledger_error(error)),
        }
    };
    if !native_editor_pending_receipt_matches(&pending_receipt, &event, &fr_event) {
        return Err(event_conflict());
    }

    let original_scope = crate::swarm_orchestration::resource_scope::ResourceScopeQuery::for_owner(
        original_attribution.owner_account_id,
    )
    .within_workspace(original_attribution.workspace_id.clone());

    // Idempotency covers BOTH stores. After the ledger receipt exists, either reuse the existing FR row
    // or create it. A concurrent same-id insertion is re-observed and treated as idempotent.
    let existing = state
        .flight_recorder
        .list_events(crate::flight_recorder::EventFilter {
            event_id: Some(durable_event_uuid),
            resource_scope: Some(original_scope.clone()),
            ..Default::default()
        })
        .await
        .map_err(map_recorder_err)?;
    let mut idempotent = false;
    if let Some(stored) = existing.first() {
        if !native_editor_fr_event_matches(stored, &fr_event) {
            return Err(event_conflict());
        }
        idempotent = true;
    } else {
        if let Err(error) = state.flight_recorder.record_event(fr_event).await {
            let raced = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter {
                    event_id: Some(durable_event_uuid),
                    resource_scope: Some(original_scope.clone()),
                    ..Default::default()
                })
                .await
                .map_err(map_recorder_err)?;
            let Some(stored) = raced.first() else {
                return Err(map_recorder_err(error));
            };
            let mut expected = native_editor_fr_event_from_envelope(&event)?;
            original_attribution
                .stamp_json_object(&mut expected.payload)
                .map_err(db_error)?;
            if !native_editor_fr_event_matches(stored, &expected) {
                return Err(event_conflict());
            }
            idempotent = true;
        }
    }

    // Only the post-mirror completion receipt may claim `MIRROR_RECORDED`. A crash after the pending
    // row or after the FR write is repaired by the startup reconciler, which reuses the full immutable
    // envelope and appends this completion only after an exact FR row exists.
    state
        .flight_recorder
        .confirm_recorded(durable_event_uuid)
        .await
        .map_err(map_recorder_err)?;
    let completion = build_native_editor_completion(&pending_receipt, &event).map_err(db_error)?;
    state
        .storage
        .append_kernel_event(completion)
        .await
        .map_err(map_native_editor_ledger_error)?;

    Ok(Json(json!({
        "ok": true,
        // The caller's own id, echoed canonicalized...
        "event_id": event.event_id,
        // ...and the durable workspace-partitioned id the recorder actually stores. `GET
        // /flight_recorder?event_id=` reads back on THIS id.
        "fr_event_id": durable_event_uuid.to_string(),
        "workspace_id": workspace_id,
        "actor_id": event.canonical_actor_id(),
        "kind": kind_str,
        "idempotent": idempotent,
    })))
}

fn system_event_matches_surface(
    event: &crate::flight_recorder::FlightRecorderEvent,
    target: &str,
) -> bool {
    target == "system"
        || (event.payload.get("event_family").and_then(Value::as_str) == Some("native_editor")
            && event.payload.get("editor_surface").and_then(Value::as_str) == Some(target))
}

/// Recorder read.
///
/// The middleware already proved `fr.read`. This handler adds the SCOPE decision: a caller that
/// omits `?wsid=` is asking to enumerate every workspace, which requires the strictly higher
/// `fr.read.global`. Otherwise the authenticated workspace scope is applied unconditionally, after
/// every other filter, so no combination of `actor`/`surface`/`event_type`/`event_id` query
/// parameters can reach a row outside it. Within the workspace the caller reads only the events that
/// the same account and principal recorded in the same access space ([`RecorderAuthority::recorded`]);
/// the events of another person or space are left out in the same way. A cross-workspace `event_id`
/// therefore returns an empty list rather than an error, so the route never discloses that a
/// protected event exists. A read that fails is an error, never a shorter list.
async fn list_events(
    State(state): State<AppState>,
    Extension(authority): Extension<RecorderAuthority>,
    Query(filter): Query<EventFilter>,
) -> ApiResult<Json<Vec<FlightEvent>>> {
    let workspace_scope = filter
        .wsid
        .as_deref()
        .map(str::trim)
        .filter(|wsid| !wsid.is_empty())
        .map(str::to_owned);
    let workspace_scope = workspace_scope.ok_or_else(workspace_denied)?;
    if authority.workspace_id.as_deref() != Some(workspace_scope.as_str()) {
        return Err(workspace_denied());
    }

    let actor_lane = filter
        .actor
        .as_ref()
        .filter(|actor| matches!(actor.as_str(), "human" | "agent" | "system"))
        .cloned();
    let actor_id_from_legacy_actor = filter
        .actor
        .as_ref()
        .filter(|actor| !matches!(actor.as_str(), "human" | "agent" | "system"))
        .cloned();
    let internal_filter = crate::flight_recorder::EventFilter {
        event_id: filter.event_id,
        job_id: filter.job_id,
        trace_id: filter.trace_id,
        model_session_id: filter.model_session_id,
        from: filter.from,
        to: filter.to,
        actor: actor_lane,
        actor_id: filter.actor_id.clone().or(actor_id_from_legacy_actor),
        surface: filter.surface.clone(),
        event_type: filter.event_type.clone(),
        // Authoritative scope, not the raw query value (a blank `?wsid=` must not read as "all").
        wsid: Some(workspace_scope.clone()),
        resource_scope: Some(authority.resource_scope()),
    };

    // The recorder's result window is bounded, so its own query leaves out the events of others. A
    // recorder without that store has only the general filter; the check below holds for both.
    let mut own_events = Vec::new();
    let mut events = match state.flight_recorder.recorder_store() {
        Some(store) => {
            // Each read here proves events of the caller. If one fails, the whole list fails: without
            // these events it would look like the complete list of a workspace that has none.
            let own_sessions = authority.own_sessions.as_ref().map_err(|error| {
                db_error(format!("login sessions of the reader: {error}"))
            })?;
            if !own_sessions.is_empty() {
                let sessions = session_keys(own_sessions);
                own_events.extend(
                    store
                        .events_of_sessions(internal_filter.clone(), &sessions)
                        .await
                        .map_err(|error| db_error(format!("events of own requests: {error}")))?,
                );
                let candidates = store
                    .memory_event_receipts(internal_filter.clone())
                    .await
                    .map_err(|error| db_error(format!("memory events: {error}")))?;
                own_events.extend(
                    own_memory_events(&state, &authority, own_sessions, candidates)
                        .await
                        .map_err(|error| {
                            db_error(format!("receipts of memory events: {error}"))
                        })?,
                );
            }
            store
                .list_events_of_reader(internal_filter, &authority.attribution, &own_events)
                .await
        }
        None => state.flight_recorder.list_events(internal_filter).await,
    }
    .map_err(db_error)?;
    events.retain(|event| authority.recorded(event) || own_events.contains(&event.event_id));

    if let Some(actor) = filter.actor {
        // Backward-compatible query contract: canonical lane tokens filter the actor lane; any other
        // actor token is an actor-id lookup (the MT-036 proof uses `actor=native_editor_human`). New
        // callers may use the explicit `actor_id` parameter below.
        if matches!(actor.as_str(), "human" | "agent" | "system") {
            events.retain(|e| e.actor.to_string() == actor);
        } else {
            events.retain(|e| e.actor_id == actor);
        }
    }
    if let Some(actor_id) = filter.actor_id {
        events.retain(|e| e.actor_id == actor_id);
    }
    if let Some(kind) = filter.event_type {
        events.retain(|e| e.event_type.to_string() == kind);
    }
    if let Some(surface) = filter.surface {
        let target = surface.as_str();
        let mut filtered = Vec::new();
        for event in events {
            let surface_match = match event.event_type {
                crate::flight_recorder::FlightRecorderEventType::Diagnostic => {
                    let diag_id = event
                        .payload
                        .get("diagnostic_id")
                        .and_then(|v| v.as_str())
                        .and_then(|raw| Uuid::parse_str(raw).ok());

                    match diag_id {
                        Some(id) => match state.diagnostics.get_diagnostic(id).await {
                            Ok(diag) => diag.surface.as_str() == target,
                            Err(_) => false,
                        },
                        None => false,
                    }
                }
                crate::flight_recorder::FlightRecorderEventType::TerminalCommand => {
                    target == "system" || target == "terminal"
                }
                crate::flight_recorder::FlightRecorderEventType::EditorEdit => {
                    if target == "system" {
                        true
                    } else {
                        matches!(
                            event.payload.get("editor_surface").and_then(|v| v.as_str()),
                            Some(surface) if surface == target
                        )
                    }
                }
                crate::flight_recorder::FlightRecorderEventType::System => {
                    system_event_matches_surface(&event, target)
                }
                _ => target == "system",
            };

            if surface_match {
                filtered.push(event);
            }
        }
        events = filtered;
    }

    // LAST and unconditional: the authenticated workspace scope. Applying it after every other
    // filter is what makes filter-bypass impossible — a scoped caller cannot widen the result set
    // with any query parameter, and an event carrying no workspace attribution is excluded.
    events.retain(|event| {
        event
            .wsids
            .iter()
            .any(|candidate| candidate == &workspace_scope)
    });

    let api_events = events
        .into_iter()
        .map(|e| FlightEvent {
            event_id: e.event_id.to_string(),
            trace_id: e.trace_id.to_string(),
            timestamp: e.timestamp.to_rfc3339(),
            actor: e.actor.to_string(),
            actor_id: e.actor_id,
            event_type: e.event_type.to_string(),
            job_id: e.job_id,
            workflow_id: e.workflow_id,
            model_id: e.model_id,
            model_session_id: e.model_session_id,
            wsids: e.wsids,
            activity_span_id: e.activity_span_id,
            session_span_id: e.session_span_id,
            capability_id: e.capability_id,
            policy_decision_id: e.policy_decision_id,
            payload: e.payload,
        })
        .collect();

    Ok(Json(api_events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::CapabilityRegistry;
    use crate::flight_recorder::surreal::SurrealFlightRecorder;
    use crate::flight_recorder::{
        FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
        RecorderError,
    };
    use crate::llm::{
        CompletionRequest, CompletionResponse, LlmClient, LlmError, ModelProfile, TokenUsage,
    };
    use crate::storage::{tests::embedded_test_backend, Database};
    use crate::workflows::{SessionRegistry, SessionSchedulerConfig};
    use crate::AppState;
    use axum::http::{HeaderMap, HeaderValue};
    use std::sync::Arc;
    use uuid::Uuid;

    /// The canonical fixture workspace every unqualified native-editor fixture is bound to.
    const TEST_WORKSPACE_ID: &str = "WS-NE-1";
    /// A second real workspace used to prove the cross-workspace boundary.
    const OTHER_TEST_WORKSPACE_ID: &str = "WS-NE-2";
    /// The server-derived actor identity the authenticated context yields in these tests. Fixtures
    /// never set `actor_id` themselves — that is the point of the MT-109 remediation.
    const TEST_ACTOR_ID: &str = "handshake-native:mt109-fixture:0";

    #[derive(SurrealValue)]
    struct TestWorkspaceSeed {
        name: String,
        last_job_id: Option<String>,
        last_workflow_id: Option<String>,
        last_actor_id: Option<String>,
        edit_event_id: String,
        last_actor_kind: String,
    }

    #[derive(SurrealValue)]
    struct NoBindings {}

    #[derive(SurrealValue)]
    struct CountRow {
        count: i64,
    }

    #[derive(SurrealValue)]
    struct PayloadHashUpdate {
        record: RecordId,
        payload_hash: String,
    }

    #[derive(SurrealValue)]
    struct PayloadUpdate {
        record: RecordId,
        payload: Value,
    }

    /// `HANDSHAKE_STAGE_BINDING_FILE` is process-global, so the router-level authorization tests
    /// that install a real native-MCP binding must not race each other OR `api::memory`'s suite.
    use crate::api::stage::NATIVE_BINDING_ENV_LOCK as FR_AUTH_ENV_LOCK;

    struct BindingEnvGuard {
        previous: Option<std::ffi::OsString>,
        path: std::path::PathBuf,
    }

    impl Drop for BindingEnvGuard {
        fn drop(&mut self) {
            if let Some(previous) = self.previous.take() {
                std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", previous);
            } else {
                std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE");
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Install a REAL live native-MCP binding for the current process and return the token a
    /// client must present. Used by the router-level authorization proofs so they exercise
    /// `capture_context` itself rather than a hand-built context.
    fn install_native_binding() -> Result<(String, BindingEnvGuard), Box<dyn std::error::Error>> {
        let token = "a".repeat(64);
        let path = std::env::temp_dir().join(format!("hsk-fr-binding-{}.json", Uuid::now_v7()));
        std::fs::write(
            &path,
            serde_json::to_vec(&crate::api::stage::current_process_native_binding(&token))?,
        )?;
        let guard = BindingEnvGuard {
            previous: std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE"),
            path: path.clone(),
        };
        std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &path);
        Ok((token, guard))
    }

    /// The authenticated authority the middleware injects. Handler-level tests (which prove
    /// ingestion mechanics, not the auth boundary) construct it directly; the auth boundary itself
    /// is proven end-to-end through the mounted router in the dedicated authorization tests.
    fn test_recorder_authority(workspace_id: &str) -> RecorderAuthority {
        RecorderAuthority {
            ctx: crate::api::stage::CaptureContext {
                actor_kind: "operator".to_owned(),
                actor_id: TEST_ACTOR_ID.to_owned(),
                limiter_principal: "mt109-fixture-principal".to_owned(),
                actor: KernelActor::Operator(TEST_ACTOR_ID.to_owned()),
                kernel_task_run_id: "native-stage-task:mt109-fixture:0".to_owned(),
                session_run_id: "native-mcp-session:mt109-fixture:0".to_owned(),
                binding_token: "0".repeat(64),
            },
            workspace_id: Some(workspace_id.to_owned()),
            attribution: serde_json::from_value(fixture_attribution_json(workspace_id))
                .expect("handler fixture has explicit resource attribution"),
            own_sessions: Ok(Vec::new()),
        }
    }

    /// The flat five-field resource attribution of [`test_recorder_authority`].
    fn fixture_attribution_json(workspace_id: &str) -> Value {
        json!({
            "owner_account_id": "00000000-0000-0000-0000-000000000001",
            "actor_principal_id": "00000000-0000-0000-0000-000000000002",
            "authenticated_session_id": "00000000-0000-0000-0000-000000000003",
            "access_space_id": "00000000-0000-0000-0000-000000000004",
            "workspace_id": workspace_id,
        })
    }

    /// Stamp the fixture authority's attribution into a raw recorder payload, as ingestion
    /// does: scoped reads only return rows whose payload carries the reader's exact
    /// attribution (both privacy layers in `flight_recorder/surreal.rs` query_events).
    fn attributed_fixture_payload(mut payload: Value, workspace_id: &str) -> Value {
        if let (Some(target), Value::Object(fields)) =
            (payload.as_object_mut(), fixture_attribution_json(workspace_id))
        {
            target.extend(fields);
        }
        payload
    }

    /// Handler-level ingestion with the authenticated authority the middleware would inject. The
    /// signature mirrors the real handler's extractor prefix so the tests read the same.
    async fn ingest_native_editor(
        State(state): State<AppState>,
        Json(event): Json<NativeEditorFrEventV0_1>,
    ) -> ApiResult<Json<Value>> {
        let workspace_id = event.canonical_workspace_id().to_owned();
        super::record_native_editor_event(
            State(state),
            Path(workspace_id.clone()),
            Extension(test_recorder_authority(&workspace_id)),
            Json(event),
        )
        .await
    }

    /// Handler-level recorder read with the authenticated authority the middleware would inject.
    async fn list_events_scoped(
        State(state): State<AppState>,
        Query(filter): Query<EventFilter>,
    ) -> ApiResult<Json<Vec<FlightEvent>>> {
        let workspace = filter.wsid.clone().unwrap_or_default();
        super::list_events(
            State(state),
            Extension(test_recorder_authority(&workspace)),
            Query(filter),
        )
        .await
    }

    /// Seed a real canonical workspace row with a chosen id. Ingestion binds the path workspace to
    /// canonical authority, so fixtures must name workspaces that actually exist. Every test runs
    /// in its own isolated embedded store, so the fixed ids never collide.
    async fn ensure_test_workspace(
        state: &AppState,
        workspace_id: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let workspace_id = workspace_id.to_owned();
        state
            .surreal
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .upsert_one::<surrealdb::types::Value, _>(
                            "workspaces",
                            &workspace_id,
                            TestWorkspaceSeed {
                                name: format!("mt109-fr-{workspace_id}"),
                                last_job_id: None,
                                last_workflow_id: None,
                                last_actor_id: None,
                                edit_event_id: Uuid::nil().to_string(),
                                last_actor_kind: "system".to_owned(),
                            },
                        )
                        .await
                        .map(|_| ())
                })
            })
            .await?;
        Ok(())
    }

    /// Count only the native-editor residue. The capability audit events the authorization
    /// boundary is REQUIRED to emit are evidence, not residue, so a zero-residue assertion must
    /// measure the native-editor family specifically instead of the whole recorder.
    async fn native_editor_fr_row_count(state: &AppState) -> Result<usize, RecorderError> {
        Ok(state
            .flight_recorder
            .list_events(crate::flight_recorder::EventFilter::default())
            .await?
            .into_iter()
            .filter(|event| {
                event.payload.get("event_family").and_then(Value::as_str) == Some("native_editor")
            })
            .count())
    }

    async fn native_editor_ledger_row_count(
        state: &AppState,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        let rows = state
            .surreal
            .with_data_operation(|database| {
                Box::pin(async move {
                    database
                        .query_values::<CountRow, _>(
                            "SELECT count() AS count FROM kernel_event_ledger WHERE aggregate_type = 'native_editor_event' GROUP ALL;",
                            NoBindings {},
                        )
                        .await
                })
            })
            .await?;
        Ok(rows.first().map_or(0, |row| row.count))
    }

    async fn native_editor_ledger_events(
        state: &AppState,
        aggregate_id: impl AsRef<str>,
    ) -> Result<Vec<crate::kernel::KernelEvent>, Box<dyn std::error::Error>> {
        Ok(state
            .storage
            .list_kernel_events_for_aggregate("native_editor_event", aggregate_id.as_ref())
            .await?)
    }

    async fn set_event_payload_hash(
        state: &AppState,
        event_id: String,
        payload_hash: String,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let affected = state
            .surreal
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .execute_returning(
                            "UPDATE $record SET payload_hash = $payload_hash RETURN AFTER;",
                            PayloadHashUpdate {
                                record: RecordId::new("kernel_event_ledger", event_id),
                                payload_hash,
                            },
                        )
                        .await
                })
            })
            .await?;
        if affected != 1 {
            return Err(format!("payload_hash fault injection matched {affected} rows").into());
        }
        Ok(())
    }

    async fn set_event_payload(
        state: &AppState,
        event_id: String,
        payload: Value,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let affected = state
            .surreal
            .with_data_operation(move |database| {
                Box::pin(async move {
                    database
                        .execute_returning(
                            "UPDATE $record SET payload = $payload RETURN AFTER;",
                            PayloadUpdate {
                                record: RecordId::new("kernel_event_ledger", event_id),
                                payload,
                            },
                        )
                        .await
                })
            })
            .await?;
        if affected != 1 {
            return Err(format!("payload fault injection matched {affected} rows").into());
        }
        Ok(())
    }

    /// The exact redacted capability-decision audit rows this route group must emit.
    async fn capability_decisions(
        state: &AppState,
        capability_id: &str,
        outcome: &str,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Ok(state
            .flight_recorder
            .list_events(crate::flight_recorder::EventFilter {
                event_type: Some("capability_action".to_owned()),
                ..Default::default()
            })
            .await?
            .into_iter()
            .filter(|event| {
                event.payload.get("capability_id").and_then(Value::as_str) == Some(capability_id)
                    && event
                        .payload
                        .get("decision_outcome")
                        .and_then(Value::as_str)
                        == Some(outcome)
            })
            .collect())
    }

    struct TestLlmClient {
        profile: ModelProfile,
    }

    impl TestLlmClient {
        fn new() -> Self {
            Self {
                profile: ModelProfile::new("flight-recorder-api-test".to_string(), 4096),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmClient for TestLlmClient {
        async fn completion(
            &self,
            _req: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            Ok(CompletionResponse {
                text: "ok".to_string(),
                usage: TokenUsage {
                    prompt_tokens: 1,
                    completion_tokens: 1,
                    total_tokens: 2,
                },
                latency_ms: 0,
            })
        }

        fn profile(&self) -> &ModelProfile {
            &self.profile
        }
    }

    async fn setup_state(
    ) -> Result<(AppState, crate::storage::tests::EmbeddedTestBackend), Box<dyn std::error::Error>>
    {
        setup_state_provisioned(true).await
    }

    /// Without `provisioned` the store is as before the first owner setup.
    async fn setup_state_provisioned(
        provisioned: bool,
    ) -> Result<(AppState, crate::storage::tests::EmbeddedTestBackend), Box<dyn std::error::Error>>
    {
        let backend = embedded_test_backend().await?;

        let setup: Result<AppState, Box<dyn std::error::Error>> = async {
            let recorder = Arc::new(SurrealFlightRecorder::new(backend.storage.clone(), 32)?);

            let state = AppState {
                storage: backend.database.clone(),
                surreal: backend.storage.clone(),
                flight_recorder: recorder.clone(),
                diagnostics: recorder,
                llm_client: Arc::new(TestLlmClient::new()),
                capability_registry: Arc::new(CapabilityRegistry::new()),
                session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
            };
            // Ingestion binds the path workspace to canonical authority, so the fixture workspaces
            // must be real rows in this test's isolated schema.
            ensure_test_workspace(&state, TEST_WORKSPACE_ID)
                .await
                .map_err(|error| error.to_string())?;
            ensure_test_workspace(&state, OTHER_TEST_WORKSPACE_ID)
                .await
                .map_err(|error| error.to_string())?;
            if provisioned {
                state
                    .surreal
                    .provision_reconciliation_principal(
                        &[
                            TEST_WORKSPACE_ID.to_owned(),
                            OTHER_TEST_WORKSPACE_ID.to_owned(),
                        ],
                        None,
                    )
                    .await?;
            }
            Ok(state)
        }
        .await;
        match setup {
            Ok(state) => Ok((state, backend)),
            Err(error) => {
                let cleanup = backend.close_and_remove().await;
                Err(std::io::Error::other(match cleanup {
                    Ok(()) => format!("flight-recorder setup failed: {error}"),
                    Err(cleanup) => format!(
                        "flight-recorder setup failed: {error}; cleanup also failed: {cleanup}"
                    ),
                })
                .into())
            }
        }
    }

    async fn finish_flight_recorder_test(
        body: Result<Result<(), Box<dyn std::error::Error>>, Box<dyn std::any::Any + Send>>,
        store: crate::storage::tests::EmbeddedTestBackend,
        data_dir: std::path::PathBuf,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let body = match body {
            Ok(result) => result,
            Err(payload) => Err(std::io::Error::other(format!(
                "Flight Recorder body panicked: {}",
                payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("non-string panic")
            ))
            .into()),
        };
        let cleanup = store.close_and_remove().await;
        match (body, cleanup) {
            (Ok(()), Ok(())) => {
                assert!(
                    !data_dir.try_exists()?,
                    "Flight Recorder store survived cleanup: {}",
                    data_dir.display()
                );
                Ok(())
            }
            (Err(error), Ok(())) => Err(error),
            (Ok(()), Err(error)) => Err(error.into()),
            (Err(body), Err(cleanup)) => Err(std::io::Error::other(format!(
                "Flight Recorder body failed: {body}; cleanup also failed: {cleanup}"
            ))
            .into()),
        }
    }

    async fn run_flight_recorder_test<F, Fut>(body: F) -> Result<(), Box<dyn std::error::Error>>
    where
        F: FnOnce(AppState) -> Fut,
        Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
    {
        run_flight_recorder_test_provisioned(true, body).await
    }

    async fn run_flight_recorder_test_provisioned<F, Fut>(
        provisioned: bool,
        body: F,
    ) -> Result<(), Box<dyn std::error::Error>>
    where
        F: FnOnce(AppState) -> Fut,
        Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
    {
        let (state, store) = setup_state_provisioned(provisioned).await?;
        let data_dir = store.data_dir.clone();
        let body =
            futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(body(state.clone())))
                .await;
        drop(state);
        finish_flight_recorder_test(body, store, data_dir).await
    }

    async fn serve_test_router(
        app: axum::Router,
    ) -> (String, reqwest::Client, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind native-editor test router");
        let address = listener.local_addr().expect("native-editor test address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve native-editor test router");
        });
        (format!("http://{address}"), reqwest::Client::new(), server)
    }

    #[derive(Clone, Copy)]
    enum Mt109RecorderGrantMode {
        Full,
        WrongAction,
        WrongCapability,
        MismatchedDelegation,
    }

    fn mt109_recorder_capabilities() -> Vec<String> {
        [
            FR_READ_CAPABILITY,
            FR_INGEST_RUNTIME_CHAT_CAPABILITY,
            FR_INGEST_NATIVE_EDITOR_CAPABILITY,
        ]
        .map(str::to_owned)
        .to_vec()
    }

    async fn mt109_recorder_principal(
        state: &AppState,
        account: &str,
        principal: &str,
        space: &str,
        capabilities: &[String],
    ) -> Result<
        crate::storage::surreal::resource_authority::ProvisionedPrincipal,
        Box<dyn std::error::Error>,
    > {
        Ok(state
            .surreal
            .provision_principal(
                account,
                principal,
                "human_account",
                TEST_ACTOR_ID,
                "Operator",
                capabilities,
                space,
                None,
                std::time::Duration::from_secs(300),
            )
            .await
            .map_err(|error| format!("provision recorder principal {principal}: {error}"))?)
    }

    async fn mt109_register_recorder_resource(
        state: &AppState,
        principal: &crate::storage::surreal::resource_authority::ProvisionedPrincipal,
        workspace_id: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        Ok(state
            .surreal
            .register_protected_resource(
                &principal.identity,
                crate::storage::surreal::resource_authority::ResourceKind::FlightRecorder,
                workspace_id,
                None,
                "account_private",
            )
            .await
            .map_err(|error| format!("register recorder resource {workspace_id}: {error}"))?
            .resource_id)
    }

    async fn mt109_grant_recorder_resource(
        state: &AppState,
        principal: &crate::storage::surreal::resource_authority::ProvisionedPrincipal,
        resource_id: &str,
        mode: Mt109RecorderGrantMode,
    ) -> Result<String, Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceGrantSpec};
        let actions = match mode {
            Mt109RecorderGrantMode::WrongAction => vec![ResourceAction::Delete],
            _ => vec![ResourceAction::Read, ResourceAction::Create],
        };
        let capability_ids = match mode {
            Mt109RecorderGrantMode::WrongCapability => vec!["memory.read".to_owned()],
            _ => mt109_recorder_capabilities(),
        };
        let delegation_chain = match mode {
            Mt109RecorderGrantMode::MismatchedDelegation => {
                vec!["forged-delegation".to_owned()]
            }
            _ => Vec::new(),
        };
        Ok(state
            .surreal
            .grant_resource(
                &principal.identity.account_id,
                &principal.identity.access_space_id,
                ResourceGrantSpec {
                    principal_id: principal.identity.principal_id.clone(),
                    resource_id: resource_id.to_owned(),
                    actions,
                    capability_ids,
                    expires_at: None,
                    delegation_chain,
                },
            )
            .await
            .map_err(|error| format!("grant recorder resource {resource_id}: {error}"))?
            .grant_id)
    }

    async fn append_authorized_native_editor_events(
        state: &AppState,
        workspace_id: &str,
        events: Vec<NewKernelEvent>,
    ) -> Result<Vec<crate::kernel::KernelEvent>, Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{
            AuthorizationRequest, RecordUserScope, ResourceAction, ResourceKind,
        };

        let suffix = Uuid::now_v7();
        let capabilities = mt109_recorder_capabilities();
        let principal = mt109_recorder_principal(
            state,
            &format!("native-editor-pending-account-{suffix}"),
            &format!("native-editor-pending-principal-{suffix}"),
            &format!("native-editor-pending-space-{suffix}"),
            &capabilities,
        )
        .await?;
        let resource = mt109_register_recorder_resource(state, &principal, workspace_id).await?;
        mt109_grant_recorder_resource(state, &principal, &resource, Mt109RecorderGrantMode::Full)
            .await?;
        let decision = state
            .surreal
            .authorize_protected_resource(AuthorizationRequest {
                session_token: principal.session.token.clone(),
                channel_binding_hash: None,
                capability_id: FR_INGEST_NATIVE_EDITOR_CAPABILITY.to_owned(),
                resource_kind: ResourceKind::FlightRecorder,
                external_resource_id: workspace_id.to_owned(),
                action: ResourceAction::Create,
            })
            .await?;
        let scope = RecordUserScope {
            grant_id: None,
            workspace_id: Some(workspace_id.to_owned()),
            session_token: principal.session.token,
            channel_binding_hash: None,
            resource_id: decision.resource_id,
            session_id: decision.session_id,
            capability_id: FR_INGEST_NATIVE_EDITOR_CAPABILITY.to_owned(),
            action: ResourceAction::Create,
        };
        Ok(state
            .surreal
            .with_record_user_scope(scope, state.storage.append_kernel_events_atomic(events))
            .await?)
    }

    async fn append_authorized_native_editor_event(
        state: &AppState,
        event: NewKernelEvent,
    ) -> Result<crate::kernel::KernelEvent, Box<dyn std::error::Error>> {
        let workspace_id = event
            .payload
            .get("envelope")
            .and_then(|value| value.get("workspace_id"))
            .and_then(Value::as_str)
            .ok_or("native-editor pending fixture lacks workspace_id")?
            .to_owned();
        append_authorized_native_editor_events(state, &workspace_id, vec![event])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| "native-editor pending fixture was not persisted".into())
    }

    async fn mt109_exchange_recorder_session(
        state: &AppState,
        base: &str,
        client: &reqwest::Client,
        principal: &crate::storage::surreal::resource_authority::ProvisionedPrincipal,
        binding_token: &str,
    ) -> Result<(String, String), Box<dyn std::error::Error>> {
        let credential = state
            .surreal
            .provision_session_credential(&principal.identity, std::time::Duration::from_secs(300))
            .await
            .map_err(|error| {
                format!(
                    "provision recorder session credential for {}: {error}",
                    principal.identity.principal_id
                )
            })?;
        let response = client
            .post(format!("{base}/authority/session"))
            .header("x-hsk-channel-binding-token", binding_token)
            .json(&json!({
                "account_id": principal.identity.account_id.clone(),
                "principal_id": principal.identity.principal_id.clone(),
                "access_space_id": principal.identity.access_space_id.clone(),
                "authentication_token": credential.token,
            }))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "credential exchange");
        let body: Value = response.json().await?;
        Ok((
            body["session_token"]
                .as_str()
                .expect("session token")
                .to_owned(),
            body["session_id"].as_str().expect("session id").to_owned(),
        ))
    }

    fn state_with_recorder(state: &AppState, recorder: Arc<SurrealFlightRecorder>) -> AppState {
        AppState {
            storage: state.storage.clone(),
            surreal: state.surreal.clone(),
            flight_recorder: recorder.clone(),
            diagnostics: recorder,
            llm_client: state.llm_client.clone(),
            capability_registry: state.capability_registry.clone(),
            session_registry: state.session_registry.clone(),
        }
    }

    #[tokio::test]
    async fn list_events_preserves_model_session_id_filter_and_payload(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let trace_id = Uuid::now_v7();

            state
                .flight_recorder
                .record_event(
                    FlightRecorderEvent::new(
                        FlightRecorderEventType::System,
                        FlightRecorderActor::System,
                        trace_id,
                        attributed_fixture_payload(
                            json!({
                                "type": "system",
                                "event_id": "FR-EVT-SYS-001",
                            }),
                            TEST_WORKSPACE_ID,
                        ),
                    )
                    .with_model_session_id("sess-keep")
                    .with_wsids(vec![TEST_WORKSPACE_ID.to_owned()]),
                )
                .await?;

            state
                .flight_recorder
                .record_event(
                    FlightRecorderEvent::new(
                        FlightRecorderEventType::System,
                        FlightRecorderActor::System,
                        trace_id,
                        attributed_fixture_payload(
                            json!({
                                "type": "system",
                                "event_id": "FR-EVT-SYS-000",
                            }),
                            TEST_WORKSPACE_ID,
                        ),
                    )
                    .with_wsids(vec![TEST_WORKSPACE_ID.to_owned()]),
                )
                .await?;

            let response = list_events_scoped(
                State(state),
                Query(EventFilter {
                    model_session_id: Some("sess-keep".to_string()),
                    wsid: Some(TEST_WORKSPACE_ID.to_owned()),
                    ..Default::default()
                }),
            )
            .await;
            let Json(events) = match response {
                Ok(payload) => payload,
                Err(_) => panic!("filtered flight recorder api response failed"),
            };

            assert_eq!(events.len(), 1);
            assert_eq!(events[0].model_session_id.as_deref(), Some("sess-keep"));
            assert_eq!(events[0].event_type, "system");

            Ok(())
        })
        .await
    }

    fn native_editor_envelope(event_id: &str) -> NativeEditorFrEventV0_1 {
        native_editor_envelope_in(TEST_WORKSPACE_ID, event_id)
    }

    /// `actor_id`/`actor_kind` are deliberately left unset: they are no longer client authority,
    /// and the handler fills them from the authenticated context.
    fn native_editor_envelope_in(workspace_id: &str, event_id: &str) -> NativeEditorFrEventV0_1 {
        NativeEditorFrEventV0_1 {
            schema_version: NATIVE_EDITOR_SCHEMA_VERSION.to_string(),
            event_id: event_id.to_string(),
            ts_utc: "2026-07-02T04:08:05Z".to_string(),
            kind: NativeEditorFrEventKind::CodeEdit,
            actor_id: Some(TEST_ACTOR_ID.to_owned()),
            actor_kind: Some(NativeEditorActorKind::Human),
            pane_id: "pane-rich".to_owned(),
            surface: None,
            workspace_id: Some(workspace_id.to_owned()),
            session_id: None,
            work_packet_id: None,
            payload: json!({"file_path":"src/main.rs","line_delta":1}),
        }
    }

    /// The durable, workspace-partitioned recorder id for a fixture envelope.
    fn durable_id(event: &NativeEditorFrEventV0_1) -> Uuid {
        workspace_scoped_fr_event_id(
            event.canonical_workspace_id(),
            Uuid::parse_str(event.event_id.trim()).expect("uuid fixture event id"),
        )
    }

    /// The durable recorder id for a client event id submitted to the canonical test workspace.
    fn durable_id_for(event_id: &str) -> Uuid {
        workspace_scoped_fr_event_id(
            TEST_WORKSPACE_ID,
            Uuid::parse_str(event_id.trim()).expect("uuid fixture event id"),
        )
    }

    /// A pending receipt as ingestion writes it: the expected FR payload carries the
    /// authenticated five-field attribution, which the pending receipt inherits.
    fn native_editor_pending_event(event: &NativeEditorFrEventV0_1) -> NewKernelEvent {
        let expected = attributed_native_editor_fr_event(event);
        build_native_editor_pending(event, &expected).expect("valid native-editor pending fixture")
    }

    /// The FR row ingestion writes for `event`: the envelope projection stamped with the
    /// fixture authority's attribution (`record_native_editor_event` stamps before writing).
    fn attributed_native_editor_fr_event(
        event: &NativeEditorFrEventV0_1,
    ) -> crate::flight_recorder::FlightRecorderEvent {
        let mut expected = native_editor_fr_event_from_envelope(event)
            .unwrap_or_else(|_| panic!("valid native-editor Flight Recorder fixture"));
        test_recorder_authority(event.canonical_workspace_id())
            .attribution
            .stamp_json_object(&mut expected.payload)
            .expect("fixture attribution");
        expected
    }

    async fn authentic_document_saved_envelope(
        state: &AppState,
    ) -> Result<NativeEditorFrEventV0_1, Box<dyn std::error::Error>> {
        authentic_document_saved_envelope_minted_by(state, TEST_ACTOR_ID).await
    }

    /// Mint a canonical save receipt owned by `minted_by_principal` and return the native envelope
    /// that claims it.
    ///
    /// WP-KERNEL-012 MT-120: the ledger `actor_id` column is deliberately a DISTINCT client-declared
    /// per-agent id, exactly as a real save produces (`x-hsk-actor-id` is per-agent attribution, the
    /// native principal is server-derived). Ownership therefore lives in the server-written
    /// `minted_by_principal` payload field, which is what the claim is validated against.
    async fn authentic_document_saved_envelope_minted_by(
        state: &AppState,
        minted_by_principal: &str,
    ) -> Result<NativeEditorFrEventV0_1, Box<dyn std::error::Error>> {
        let document_id = format!("DOC-{}", Uuid::now_v7());
        let workspace_id = format!("WS-{}", Uuid::now_v7());
        ensure_test_workspace(state, &workspace_id).await?;
        let content_hash = "a".repeat(64);
        let task = format!("task-{}", Uuid::now_v7());
        let session = format!("session-{}", Uuid::now_v7());
        let correlation = format!("correlation-{}", Uuid::now_v7());
        // The CLIENT-declared per-agent save actor. It is NOT the native principal, and the ledger
        // column keeps it so swarm attribution survives (AC-120-2 / the MT-043 attribution assert).
        let actor_id = format!("mt120-agent-{}", Uuid::now_v7());
        let mut receipt_payload = json!({
            "event":"saved",
            "doc_version":2,
            "workspace_id":workspace_id,
            "content_hash":content_hash,
        });
        receipt_payload[crate::api::knowledge_documents::SAVE_RECEIPT_MINTED_BY_PRINCIPAL_FIELD] =
            json!(minted_by_principal);
        let receipt = state
            .storage
            .append_kernel_event(
                NewKernelEvent::builder(
                    task.clone(),
                    session.clone(),
                    KernelEventType::KnowledgeRichDocumentSaved,
                    KernelActor::Operator(actor_id),
                )
                .aggregate("knowledge_rich_document", document_id.clone())
                .source_component("knowledge_documents_api")
                .correlation_id(correlation.clone())
                .payload(receipt_payload)
                .build()?,
            )
            .await?;
        Ok(NativeEditorFrEventV0_1 {
            schema_version: NATIVE_EDITOR_SCHEMA_VERSION.to_owned(),
            event_id: Uuid::now_v7().to_string(),
            ts_utc: Utc::now().to_rfc3339(),
            kind: NativeEditorFrEventKind::DocumentSaved,
            actor_id: Some(TEST_ACTOR_ID.to_owned()),
            actor_kind: Some(NativeEditorActorKind::Human),
            pane_id: "pane-rich".to_owned(),
            surface: Some("rich-editor".to_owned()),
            workspace_id: Some(workspace_id),
            session_id: None,
            work_packet_id: Some("WP-KERNEL-012".to_owned()),
            payload: json!({
                "document_id":document_id,
                "content_hash":content_hash,
                "save_receipt_event_id":receipt.event_id,
                "actor_kind":"operator",
                "kernel_task_run_id":task,
                "session_run_id":session,
                "correlation_id":correlation,
            }),
        })
    }

    /// AC-109-1: a native-editor event lands in the FR store (readable via GET),
    /// idempotent on event_id, and durably mirrors into the kernel EventLedger.
    #[tokio::test]
    async fn native_editor_event_round_trips_and_mirrors_to_ledger(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let event_id = Uuid::now_v7().to_string();
            let uuid = Uuid::parse_str(&event_id)?;
            // The durable, workspace-partitioned identity the recorder actually stores.
            let durable_uuid = workspace_scoped_fr_event_id(TEST_WORKSPACE_ID, uuid);
            assert_ne!(
                durable_uuid, uuid,
                "the durable id must not be the caller-controlled id"
            );
            let body = json!({
                "schema_version": NATIVE_EDITOR_SCHEMA_VERSION,
                "event_id": event_id,
                "ts_utc": "2026-07-02T04:08:05Z",
                "kind": "stage_embed_back",
                // An envelope MAY confirm the authenticated identity; it may never set it.
                "actor_id": TEST_ACTOR_ID,
                "actor_kind": "human",
                "pane_id": "pane-rich",
                "surface": "stage",
                "workspace_id": TEST_WORKSPACE_ID,
                "payload": {
                    "artifact_id": "ART-1",
                    "target_pane_id": "pane-rich",
                    "sha256": "a".repeat(64),
                    "manifest_ref": "manifest-ART-1",
                    "causal_action_id": "stage-route-action-1"
                }
            });
            let event: NativeEditorFrEventV0_1 = serde_json::from_value(body.clone())?;

            let Json(ack) = ingest_native_editor(State(state.clone()), Json(event))
                .await
                .map_err(|(code, _body)| format!("ingest failed: {code}"))?;
            assert_eq!(ack["ok"], true);
            assert_eq!(ack["kind"], "stage_embed_back");
            assert_eq!(ack["event_id"], event_id, "the caller id is echoed back");
            assert_eq!(
                ack["fr_event_id"],
                durable_uuid.to_string(),
                "the ack names the durable workspace-partitioned recorder id"
            );
            assert_eq!(
                ack["actor_id"], TEST_ACTOR_ID,
                "attribution is server-derived, never caller-declared"
            );

            // Readable back via the existing GET route, keyed on event_id.
            let Json(events) = list_events_scoped(
                State(state.clone()),
                Query(EventFilter {
                    event_id: Some(durable_uuid),
                    wsid: Some(TEST_WORKSPACE_ID.to_owned()),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|_| "list failed")?;
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event_type, "system");
            assert_eq!(events[0].event_id, durable_uuid.to_string());
            assert_eq!(events[0].actor_id, TEST_ACTOR_ID);
            assert_eq!(events[0].payload["client_event_id"], event_id);
            assert_eq!(events[0].payload["actor_id"], TEST_ACTOR_ID);
            assert_eq!(events[0].payload["kind"], "stage_embed_back");
            assert_eq!(events[0].payload["action"], "stage_embed_back");
            assert_eq!(events[0].payload["schema"], NATIVE_EDITOR_SCHEMA_VERSION);
            assert_eq!(events[0].payload["event_family"], "native_editor");
            assert_eq!(
                events[0].payload["native_payload"]["causal_action_id"],
                "stage-route-action-1"
            );
            assert!(events[0].wsids.contains(&TEST_WORKSPACE_ID.to_string()));

            // Durable EventLedger mirror in the embedded authority store.
            let ledger_count = native_editor_ledger_events(&state, durable_uuid.to_string())
                .await?
                .into_iter()
                .filter(|row| row.event_type == KernelEventType::FlightRecorderMirrorRecorded)
                .count();
            assert_eq!(
                ledger_count, 1,
                "one durable native-editor FR ledger receipt"
            );

            // Idempotent re-POST of the same event_id.
            let event_again: NativeEditorFrEventV0_1 = serde_json::from_value(body)?;
            let Json(ack2) = ingest_native_editor(State(state.clone()), Json(event_again))
                .await
                .map_err(|(code, _body)| format!("re-ingest failed: {code}"))?;
            assert_eq!(ack2["idempotent"], true);

            let Json(events_after) = list_events_scoped(
                State(state.clone()),
                Query(EventFilter {
                    event_id: Some(durable_uuid),
                    wsid: Some(TEST_WORKSPACE_ID.to_owned()),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|_| "list failed")?;
            assert_eq!(
                events_after.len(),
                1,
                "idempotent: still exactly one FR row"
            );

            let ledger_after = native_editor_ledger_events(&state, durable_uuid.to_string())
                .await?
                .into_iter()
                .filter(|row| row.event_type == KernelEventType::FlightRecorderMirrorRecorded)
                .count();
            assert_eq!(
                ledger_after, 1,
                "idempotent: still exactly one ledger receipt"
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_same_id_mutated_envelope_conflicts(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            for mutation in ["pane", "surface", "timestamp"] {
                let event_id = Uuid::now_v7().to_string();
                let mut original = native_editor_envelope(&event_id);
                original.surface = Some("pane-rich".to_owned());
                let Json(first_ack) =
                    ingest_native_editor(State(state.clone()), Json(original.clone()))
                        .await
                        .map_err(|(status, _)| format!("initial ingest failed: {status}"))?;
                assert_eq!(first_ack["idempotent"], false);
                let Json(replay_ack) =
                    ingest_native_editor(State(state.clone()), Json(original.clone()))
                        .await
                        .map_err(|(status, _)| format!("unchanged replay failed: {status}"))?;
                assert_eq!(replay_ack["idempotent"], true);
                let mut changed = original;
                match mutation {
                    "pane" => changed.pane_id = "pane-other".to_owned(),
                    "surface" => changed.surface = Some("surface-other".to_owned()),
                    "timestamp" => changed.ts_utc = "2026-07-02T04:08:06Z".to_owned(),
                    _ => unreachable!(),
                }
                let changed_result =
                    ingest_native_editor(State(state.clone()), Json(changed)).await;
                assert!(
                    matches!(changed_result, Err((StatusCode::CONFLICT, _))),
                    "same event_id with changed {mutation} must conflict"
                );
            }
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_concurrent_same_id_converges_once_in_both_stores(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let event_id = Uuid::now_v7().to_string();
            let event = native_editor_envelope(&event_id);

            let left_authority = test_recorder_authority(TEST_WORKSPACE_ID);
            let mut right_authority = left_authority.clone();
            right_authority.attribution.authenticated_session_id =
                crate::swarm_orchestration::resource_scope::AuthenticatedSessionRef::from_uuid(
                    Uuid::now_v7(),
                );
            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
            let (left, right) = tokio::join!(
                NATIVE_EDITOR_PENDING_APPEND_BARRIER.scope(
                    barrier.clone(),
                    super::record_native_editor_event(
                        State(state.clone()),
                        Path(TEST_WORKSPACE_ID.to_owned()),
                        Extension(left_authority.clone()),
                        Json(event.clone())
                    )
                ),
                NATIVE_EDITOR_PENDING_APPEND_BARRIER.scope(
                    barrier,
                    super::record_native_editor_event(
                        State(state.clone()),
                        Path(TEST_WORKSPACE_ID.to_owned()),
                        Extension(right_authority.clone()),
                        Json(event.clone())
                    )
                ),
            );
            assert!(left.is_ok(), "first concurrent ingest failed");
            assert!(right.is_ok(), "second concurrent ingest failed");

            let recorder_rows = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter {
                    event_id: Some(durable_id_for(&event_id)),
                    ..Default::default()
                })
                .await?;
            assert_eq!(recorder_rows.len(), 1, "exactly one Flight Recorder row");

            let ledger_rows =
                native_editor_ledger_events(&state, durable_id_for(&event_id).to_string())
                    .await?
                    .into_iter()
                    .filter(|row| {
                        matches!(
                            row.event_type,
                            KernelEventType::FlightRecorderMirrorPending
                                | KernelEventType::FlightRecorderMirrorRecorded
                        )
                    })
                    .count();
            assert_eq!(ledger_rows, 2, "one pending and one completion receipt");
            let receipts =
                native_editor_ledger_events(&state, durable_id_for(&event_id).to_string()).await?;
            let pending = receipts
                .iter()
                .find(|row| row.event_type == KernelEventType::FlightRecorderMirrorPending)
                .expect("pending winner");
            let completion = receipts
                .iter()
                .find(|row| row.event_type == KernelEventType::FlightRecorderMirrorRecorded)
                .expect("completion winner");
            assert_eq!(
                pending.payload["authenticated_session_id"],
                completion.payload["authenticated_session_id"]
            );
            assert_eq!(
                pending.payload["authenticated_session_id"],
                recorder_rows[0].payload["authenticated_session_id"]
            );
            assert!(!state
                .storage
                .list_pending_native_editor_mirrors(0, 100)
                .await?
                .iter()
                .any(|row| row.event_id == pending.event_id));
            let mut first_changed = native_editor_envelope(&Uuid::now_v7().to_string());
            let mut second_changed = first_changed.clone();
            first_changed.payload["line_delta"] = json!(2);
            second_changed.payload["line_delta"] = json!(3);
            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
            let (first_result, second_result) = tokio::join!(
                NATIVE_EDITOR_PENDING_APPEND_BARRIER.scope(
                    barrier.clone(),
                    super::record_native_editor_event(
                        State(state.clone()),
                        Path(TEST_WORKSPACE_ID.to_owned()),
                        Extension(left_authority),
                        Json(first_changed)
                    )
                ),
                NATIVE_EDITOR_PENDING_APPEND_BARRIER.scope(
                    barrier,
                    super::record_native_editor_event(
                        State(state.clone()),
                        Path(TEST_WORKSPACE_ID.to_owned()),
                        Extension(right_authority),
                        Json(second_changed)
                    )
                ),
            );
            assert_eq!(
                usize::from(first_result.is_ok()) + usize::from(second_result.is_ok()),
                1,
                "changed-envelope race must have only one successful winner"
            );
            let conflict = if let Err(error) = first_result {
                error
            } else {
                second_result.unwrap_err()
            };
            assert_eq!(conflict.0, StatusCode::CONFLICT);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_canonical_uuid_and_timestamp_spellings_converge(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let uuid = Uuid::now_v7();
            let mut first =
                native_editor_envelope(&format!("  {}  ", uuid.to_string().to_uppercase()));
            first.ts_utc = "2026-07-02T06:08:05.123456789+02:00".to_owned();
            let mut retry = native_editor_envelope(&uuid.to_string());
            retry.ts_utc = "2026-07-02T04:08:05.123456789Z".to_owned();
            let expected_timestamp =
                DateTime::parse_from_rfc3339(&retry.ts_utc)?.with_timezone(&Utc);

            ingest_native_editor(State(state.clone()), Json(first))
                .await
                .map_err(|(status, _)| format!("canonical initial ingest failed: {status}"))?;
            let Json(ack) = ingest_native_editor(State(state.clone()), Json(retry))
                .await
                .map_err(|(status, _)| format!("canonical retry failed: {status}"))?;
            assert_eq!(ack["idempotent"], true);

            let durable_uuid = workspace_scoped_fr_event_id(TEST_WORKSPACE_ID, uuid);
            let aggregate_id = durable_uuid.to_string();
            let ledger_rows = native_editor_ledger_events(&state, &aggregate_id)
                .await?
                .into_iter()
                .filter(|row| {
                    matches!(
                        row.event_type,
                        KernelEventType::FlightRecorderMirrorPending
                            | KernelEventType::FlightRecorderMirrorRecorded
                    )
                })
                .count();
            assert_eq!(
                ledger_rows, 2,
                "one canonical pending/completion state machine"
            );
            let recorder_rows = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter {
                    event_id: Some(durable_uuid),
                    ..Default::default()
                })
                .await?;
            assert_eq!(recorder_rows.len(), 1);
            assert_eq!(
                recorder_rows[0].timestamp.timestamp_micros(),
                expected_timestamp.timestamp_micros(),
                "the readback must preserve the canonical storage microsecond"
            );
            assert_eq!(
                recorder_rows[0].payload["ts_utc"],
                json!("2026-07-02T04:08:05.123456789+00:00"),
                "the immutable envelope retains the canonical nanosecond spelling"
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_decomposed_unicode_retry_matches_normalized_store(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let event_id = Uuid::now_v7().to_string();
            let mut event = native_editor_envelope(&event_id);
            event.kind = NativeEditorFrEventKind::CodeEdit;
            event.payload = json!({"file_path": "Cafe\u{301}.rs", "line_delta": 1});
            ingest_native_editor(State(state.clone()), Json(event.clone()))
                .await
                .map_err(|(status, _)| format!("unicode initial ingest failed: {status}"))?;
            let Json(ack) = ingest_native_editor(State(state), Json(event))
                .await
                .map_err(|(status, _)| format!("unicode retry failed: {status}"))?;
            assert_eq!(ack["idempotent"], true);
            Ok(())
        })
        .await
    }

    #[test]
    fn native_editor_exact_fr_matcher_rejects_each_unrelated_row() {
        let event = native_editor_envelope(&Uuid::now_v7().to_string());
        let expected = native_editor_fr_event_from_envelope(&event)
            .unwrap_or_else(|_| panic!("expected FR event"));
        let mut changed = expected.clone();
        changed.actor_id = "other-actor".to_owned();
        assert!(!native_editor_fr_event_matches(&changed, &expected));
        let mut changed = expected.clone();
        changed.wsids = vec!["other-workspace".to_owned()];
        assert!(!native_editor_fr_event_matches(&changed, &expected));
        let mut changed = expected.clone();
        changed.payload["pane_id"] = json!("other-pane");
        assert!(!native_editor_fr_event_matches(&changed, &expected));
    }

    #[test]
    fn native_editor_fr_matcher_uses_recorder_timestamp_precision_without_weakening_payload() {
        let event = native_editor_envelope(&Uuid::now_v7().to_string());
        let expected = native_editor_fr_event_from_envelope(&event)
            .unwrap_or_else(|_| panic!("expected FR event"));

        let mut stored_readback = expected.clone();
        stored_readback.timestamp += chrono::Duration::nanoseconds(200);
        assert_eq!(
            stored_readback.timestamp.timestamp_micros(),
            expected.timestamp.timestamp_micros(),
            "fixture must stay inside one stored microsecond"
        );
        assert!(native_editor_fr_event_matches(&stored_readback, &expected));

        let mut next_microsecond = expected.clone();
        next_microsecond.timestamp += chrono::Duration::microseconds(1);
        assert!(!native_editor_fr_event_matches(
            &next_microsecond,
            &expected
        ));

        let mut changed_envelope_timestamp = stored_readback;
        changed_envelope_timestamp.payload["ts_utc"] = json!("2026-07-16T00:00:00Z");
        assert!(
            !native_editor_fr_event_matches(&changed_envelope_timestamp, &expected),
            "the immutable envelope timestamp remains exact even when the typed column is compared at storage precision"
        );
    }

    #[test]
    fn native_editor_system_events_filter_by_surface_without_matching_unrelated_system_rows() {
        let mut envelope = native_editor_envelope(&Uuid::now_v7().to_string());
        envelope.surface = Some("pane-rich".to_owned());
        let native = native_editor_fr_event_from_envelope(&envelope)
            .unwrap_or_else(|_| panic!("native system event"));
        assert!(system_event_matches_surface(&native, "pane-rich"));
        assert!(!system_event_matches_surface(&native, "pane-code"));
        assert!(system_event_matches_surface(&native, "system"));

        let unrelated = FlightRecorderEvent::new(
            FlightRecorderEventType::System,
            FlightRecorderActor::System,
            Uuid::now_v7(),
            json!({"editor_surface": "pane-rich", "event_family": "runtime"}),
        )
        .with_actor_id("runtime-system");
        assert!(
            !system_event_matches_surface(&unrelated, "pane-rich"),
            "a non-native System row must not enter an editor-surface projection merely because it carries a similarly named field"
        );
        assert!(system_event_matches_surface(&unrelated, "system"));
    }

    #[tokio::test]
    async fn list_events_surface_filter_returns_only_native_system_events_for_that_surface(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let native_id = Uuid::now_v7();
            let mut envelope = native_editor_envelope(&native_id.to_string());
            envelope.surface = Some("pane-rich".to_owned());
            state
                .flight_recorder
                .record_event(attributed_native_editor_fr_event(&envelope))
                .await?;

            // Same scope as the native row, so only the surface filter can exclude it.
            let unrelated = FlightRecorderEvent::new(
                FlightRecorderEventType::System,
                FlightRecorderActor::System,
                Uuid::now_v7(),
                attributed_fixture_payload(
                    json!({"editor_surface": "pane-rich", "event_family": "runtime"}),
                    TEST_WORKSPACE_ID,
                ),
            )
            .with_actor_id("runtime-system");
            state.flight_recorder.record_event(unrelated).await?;

            let Json(rows) = list_events_scoped(
                State(state),
                Query(EventFilter {
                    surface: Some("pane-rich".to_owned()),
                    event_type: Some("system".to_owned()),
                    wsid: Some(TEST_WORKSPACE_ID.to_owned()),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|(status, _)| format!("surface-filter list failed: {status}"))?;
            assert_eq!(rows.len(), 1);
            assert_eq!(
                rows[0].event_id,
                workspace_scoped_fr_event_id(TEST_WORKSPACE_ID, native_id).to_string()
            );
            assert_eq!(rows[0].payload["event_family"], "native_editor");
            Ok(())
        })
        .await
    }

    #[test]
    fn native_editor_receipt_matchers_reject_minimal_corruption() {
        let event = native_editor_envelope(&Uuid::now_v7().to_string());
        let mut expected_fr = native_editor_fr_event_from_envelope(&event)
            .unwrap_or_else(|_| panic!("expected FR event"));
        test_recorder_authority(TEST_WORKSPACE_ID)
            .attribution
            .stamp_json_object(&mut expected_fr.payload)
            .expect("fixture attribution");
        let pending = crate::kernel::KernelEvent::from_new(
            build_native_editor_pending(&event, &expected_fr).expect("stamped pending"),
        );
        assert!(native_editor_pending_receipt_matches(
            &pending,
            &event,
            &expected_fr
        ));

        for mutation in [
            "event_version",
            "task",
            "session",
            "aggregate_type",
            "aggregate_id",
            "key",
            "event_type",
            "actor",
            "causation",
            "correlation",
            "payload_hash",
            "source",
            "receipt_kind",
            "extra_payload",
        ] {
            let mut changed = pending.clone();
            match mutation {
                "event_version" => changed.event_version = "kernel_event_v2".to_owned(),
                "task" => changed.kernel_task_run_id = "other-task".to_owned(),
                "session" => changed.session_run_id = "other-session".to_owned(),
                "aggregate_type" => changed.aggregate_type = "other-aggregate".to_owned(),
                "aggregate_id" => changed.aggregate_id = "other-event".to_owned(),
                "key" => changed.idempotency_key = "other-key".to_owned(),
                "event_type" => changed.event_type = KernelEventType::FlightRecorderMirrorRecorded,
                "actor" => changed.actor = KernelActor::System("other".to_owned()),
                "causation" => changed.causation_id = Some(Uuid::now_v7().to_string()),
                "correlation" => changed.correlation_id = Some("other-correlation".to_owned()),
                "payload_hash" => changed.payload_hash = "0".repeat(64),
                "source" => changed.source_component = "other-source".to_owned(),
                "receipt_kind" => {
                    changed.payload["receipt_kind"] = json!("wrong");
                }
                "extra_payload" => {
                    changed.payload["extra"] = json!(true);
                }
                _ => unreachable!(),
            }
            assert!(
                !native_editor_pending_receipt_matches(&changed, &event, &expected_fr),
                "pending receipt accepted minimal {mutation} corruption"
            );
        }

        let completion = crate::kernel::KernelEvent::from_new(
            build_native_editor_completion(&pending, &event).expect("completion fixture"),
        );
        assert!(native_editor_completion_matches(&pending, &completion));
        assert_eq!(
            pending.payload["expected_completion_payload_hash"],
            completion.payload_hash
        );
        assert_eq!(
            completion.payload["authenticated_session_id"],
            pending.payload["authenticated_session_id"]
        );
        let mut conflicting_origin = completion.clone();
        conflicting_origin.payload["authenticated_session_id"] = json!(Uuid::now_v7());
        assert!(!native_editor_completion_matches(
            &pending,
            &conflicting_origin
        ));
        for mutation in [
            "event_version",
            "receipt_kind",
            "fr_event_type",
            "extra_payload",
            "actor",
            "task",
            "session",
            "aggregate_type",
            "aggregate_id",
            "key",
            "event_type",
            "causation",
            "correlation",
            "payload_hash",
            "source",
        ] {
            let mut changed = completion.clone();
            match mutation {
                "event_version" => changed.event_version = "kernel_event_v2".to_owned(),
                "receipt_kind" => changed.payload["receipt_kind"] = json!("wrong"),
                "fr_event_type" => changed.payload["fr_event_type"] = json!("wrong"),
                "extra_payload" => changed.payload["extra"] = json!(true),
                "actor" => changed.actor = KernelActor::System("other".to_owned()),
                "task" => changed.kernel_task_run_id = "other-task".to_owned(),
                "session" => changed.session_run_id = "other-session".to_owned(),
                "aggregate_type" => changed.aggregate_type = "other-aggregate".to_owned(),
                "aggregate_id" => changed.aggregate_id = "other-event".to_owned(),
                "key" => changed.idempotency_key = "other-key".to_owned(),
                "event_type" => changed.event_type = KernelEventType::FlightRecorderMirrorPending,
                "causation" => changed.causation_id = Some(Uuid::now_v7().to_string()),
                "correlation" => changed.correlation_id = Some("other-correlation".to_owned()),
                "payload_hash" => changed.payload_hash = "0".repeat(64),
                "source" => changed.source_component = "other-source".to_owned(),
                _ => unreachable!(),
            }
            assert!(
                !native_editor_completion_matches(&pending, &changed),
                "completion accepted minimal {mutation} corruption"
            );
        }
    }

    #[tokio::test]
    async fn native_editor_reconciler_repairs_durable_pending_after_restart_window(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let event_id = Uuid::now_v7().to_string();
            let event = native_editor_envelope(&event_id);
            let mut expected_fr = native_editor_fr_event_from_envelope(&event)
                .map_err(|_| "invalid recovery fixture")?;
            test_recorder_authority(TEST_WORKSPACE_ID)
                .attribution
                .stamp_json_object(&mut expected_fr.payload)?;
            let pending = append_authorized_native_editor_event(
                &state,
                build_native_editor_pending(&event, &expected_fr)?,
            )
            .await?;

            let before = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter {
                    event_id: Some(durable_id_for(&event_id)),
                    ..Default::default()
                })
                .await?;
            assert!(
                before.is_empty(),
                "fixture represents the post-ledger/pre-FR crash window"
            );

            // This is the same startup pass installed by `routes`: it discovers work from durable
            // embedded EventLedger state rather than relying on an in-memory queue from the failed process.
            reconcile_native_editor_pending(&state)
                .await
                .map_err(std::io::Error::other)?;

            let after = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter {
                    event_id: Some(durable_id_for(&event_id)),
                    ..Default::default()
                })
                .await?;
            assert_eq!(after.len(), 1, "startup reconciliation restored the FR row");
            let completion_count =
                native_editor_ledger_events(&state, durable_id_for(&event_id).to_string())
                    .await?
                    .into_iter()
                    .filter(|row| row.event_type == KernelEventType::FlightRecorderMirrorRecorded)
                    .count();
            assert_eq!(
                completion_count, 1,
                "completion exists only after FR recovery"
            );
            assert!(
                !state
                    .storage
                    .list_pending_native_editor_mirrors(0, 100)
                    .await?
                    .iter()
                    .any(|candidate| candidate.event_id == pending.event_id),
                "exact stamped completion must remove the forward pending candidate"
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_routes_autonomously_starts_reconciliation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let event_id = Uuid::now_v7().to_string();
            let event = native_editor_envelope(&event_id);
            append_authorized_native_editor_event(&state, native_editor_pending_event(&event))
                .await?;

            let _mounted_routes = routes(state.clone());
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let rows = state
                    .flight_recorder
                    .list_events(crate::flight_recorder::EventFilter {
                        event_id: Some(durable_id_for(&event_id)),
                        ..Default::default()
                    })
                    .await?;
                if rows.len() == 1 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "routes() did not autonomously start native-editor reconciliation"
                );
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_spurious_completion_does_not_suppress_recovery(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let event_id = Uuid::now_v7().to_string();
            let event = native_editor_envelope(&event_id);
            let pending =
                append_authorized_native_editor_event(&state, native_editor_pending_event(&event))
                    .await?;
            let spurious = NewKernelEvent::builder(
                event.canonical_workspace_id().to_owned(),
                event.event_id.clone(),
                KernelEventType::FlightRecorderMirrorRecorded,
                KernelActor::Operator(event.canonical_actor_id().to_owned()),
            )
            .aggregate("native_editor_event", event.event_id.clone())
            .idempotency_key(format!(
                "spurious-native-editor-completion:{}",
                event.event_id
            ))
            .source_component("unrelated_component")
            .causation_id("unrelated-cause")
            .payload(json!({"fr_event_id": event.event_id, "envelope": {"wrong": true}}))
            .build()?;
            let spurious = state.storage.append_kernel_event(spurious).await?;
            assert!(!native_editor_completion_matches(&pending, &spurious));

            reconcile_native_editor_pending(&state)
                .await
                .map_err(std::io::Error::other)?;
            assert_eq!(
                state
                    .flight_recorder
                    .list_events(crate::flight_recorder::EventFilter {
                        event_id: Some(durable_id_for(&event_id)),
                        ..Default::default()
                    })
                    .await?
                    .len(),
                1,
                "spurious completion must not suppress the pending mirror"
            );
            let completion_count =
                native_editor_ledger_events(&state, durable_id_for(&event_id).to_string())
                    .await?
                    .into_iter()
                    .filter(|row| row.event_type == KernelEventType::FlightRecorderMirrorRecorded)
                    .count();
            assert_eq!(completion_count, 1);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_completion_with_corrupt_hash_cannot_suppress_recovery(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let event = native_editor_envelope(&Uuid::now_v7().to_string());
            let mut expected_fr = native_editor_fr_event_from_envelope(&event)
                .map_err(|_| "failed to build corrupt-hash FR fixture")?;
            test_recorder_authority(TEST_WORKSPACE_ID)
                .attribution
                .stamp_json_object(&mut expected_fr.payload)?;
            let pending = append_authorized_native_editor_event(
                &state,
                build_native_editor_pending(&event, &expected_fr)?,
            )
            .await?;
            state.flight_recorder.record_event(expected_fr).await?;
            let completion = build_native_editor_completion(&pending, &event)?;
            let canonical_completion_hash = completion.payload_hash.clone();
            let completion = state.storage.append_kernel_event(completion).await?;
            let completion_event_id = completion.event_id;

            set_event_payload_hash(&state, completion_event_id.clone(), "0".repeat(64)).await?;

            let candidates = state
                .storage
                .list_pending_native_editor_mirrors(0, 100)
                .await?;
            let candidate_found = candidates
                .iter()
                .any(|candidate| candidate.event_id == pending.event_id);
            let corrupt_completion_rejected =
                reconcile_native_editor_pending_receipt(&state, pending)
                    .await
                    .is_err();
            // Restore the test-injected fault so the embedded fixture remains internally consistent.
            set_event_payload_hash(&state, completion_event_id, canonical_completion_hash).await?;
            assert!(
                candidate_found,
                "completion with a non-canonical payload_hash suppressed recovery"
            );
            assert!(
                corrupt_completion_rejected,
                "corrupt completion was accepted as authentic"
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_legacy_pending_without_expected_hash_remains_recoverable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let event = native_editor_envelope(&Uuid::now_v7().to_string());
            let mut legacy_pending = native_editor_pending_event(&event);
            legacy_pending
                .payload
                .as_object_mut()
                .expect("pending payload object")
                .remove("expected_completion_payload_hash");
            legacy_pending.payload_hash = crate::kernel::context_bundle::sha256_hex(
                &crate::kernel::context_bundle::canonical_json_bytes(&legacy_pending.payload),
            );
            let pending = append_authorized_native_editor_event(&state, legacy_pending).await?;

            reconcile_native_editor_pending_receipt(&state, pending.clone())
                .await
                .map_err(std::io::Error::other)?;
            let recovered = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter {
                    event_id: Some(durable_id(&event)),
                    ..Default::default()
                })
                .await?;
            assert_eq!(
                recovered.len(),
                1,
                "legacy pending row recovered its FR row"
            );

            // Legacy rows remain candidates because their immutable payload cannot be
            // backfilled. The exact Rust completion matcher makes reprocessing idempotent.
            let candidates = state
                .storage
                .list_pending_native_editor_mirrors(0, 100)
                .await?;
            assert!(candidates
                .iter()
                .any(|candidate| candidate.event_id == pending.event_id));
            reconcile_native_editor_pending_receipt(&state, pending)
                .await
                .map_err(std::io::Error::other)?;
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_persistent_restart_repairs_both_partial_write_windows(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|base_state| async move {
            let recorder_before = Arc::new(SurrealFlightRecorder::new(base_state.surreal.clone(), 32)?);
            let state_before = state_with_recorder(&base_state, recorder_before.clone());

            let before_fr = native_editor_envelope(&Uuid::now_v7().to_string());
            let after_fr = native_editor_envelope(&Uuid::now_v7().to_string());
            append_authorized_native_editor_events(
                &state_before,
                TEST_WORKSPACE_ID,
                vec![
                    native_editor_pending_event(&before_fr),
                    native_editor_pending_event(&after_fr),
                ],
            )
            .await?;
            state_before
                .flight_recorder
                .record_event(attributed_native_editor_fr_event(&after_fr))
                .await?;
            drop(state_before);
            recorder_before.flush().await?;
            drop(recorder_before);

            let recorder_after = Arc::new(SurrealFlightRecorder::new(base_state.surreal.clone(), 32)?);
            let state_after = state_with_recorder(&base_state, recorder_after);
            reconcile_native_editor_pending(&state_after)
                .await
                .map_err(std::io::Error::other)?;

            for event in [&before_fr, &after_fr] {
                let uuid = durable_id(event);
                assert_eq!(
                    state_after
                        .flight_recorder
                        .list_events(crate::flight_recorder::EventFilter {
                            event_id: Some(uuid),
                            ..Default::default()
                        })
                        .await?
                        .len(),
                    1,
                    "restart must converge each partial-write window to one FR row"
                );
                let completion_count =
                    native_editor_ledger_events(&state_after, durable_id(&event).to_string())
                        .await?
                        .into_iter()
                        .filter(|row| {
                            row.event_type == KernelEventType::FlightRecorderMirrorRecorded
                        })
                        .count();
                assert_eq!(completion_count, 1);
            }
            drop(state_after);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_reconciler_traverses_more_than_one_poison_batch(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
        let prefix = format!("poison-{}", Uuid::now_v7());
        let valid = native_editor_envelope(&Uuid::now_v7().to_string());
        let mut events = Vec::with_capacity(102);
        for index in 0..101 {
            let aggregate_id = format!("{prefix}-{index:03}");
            events.push(
                NewKernelEvent::builder(
                    "WS-NE-POISON",
                    aggregate_id.clone(),
                    KernelEventType::FlightRecorderMirrorPending,
                    KernelActor::System("poison-probe".to_owned()),
                )
                .aggregate("native_editor_event", aggregate_id.clone())
                .idempotency_key(format!("native-editor-fr-pending:{aggregate_id}"))
                .source_component("native_editor_fr_ingestion")
                .payload(json!({"receipt_kind":"native_editor_flight_recorder_pending","envelope":{"invalid":true,"workspace_id":TEST_WORKSPACE_ID}}))
                .build()?,
            );
        }
        events.push(native_editor_pending_event(&valid));
        append_authorized_native_editor_events(&state, TEST_WORKSPACE_ID, events).await?;

        reconcile_native_editor_pending(&state)
            .await
            .map_err(std::io::Error::other)?;
        let valid_rows = state
            .flight_recorder
            .list_events(crate::flight_recorder::EventFilter {
                event_id: Some(durable_id(&valid)),
                ..Default::default()
            })
            .await?
            .len();

        assert_eq!(
            valid_rows, 1,
            "101 poison rows must not starve the newer valid mirror"
        );
        Ok(())
        })
        .await
    }

    /// One pass of a reconciler that has just started, as `routes` starts it.
    async fn reconcile_native_editor_pending(state: &AppState) -> Result<(), String> {
        NativeEditorReconciler::default()
            .pass(state, Instant::now())
            .await
    }

    /// Stored login sessions and stored authorization audit rows.
    async fn login_and_audit_counts(
        state: &AppState,
    ) -> Result<(i64, i64), Box<dyn std::error::Error>> {
        let mut counts = Vec::new();
        for query in [
            "SELECT count() AS count FROM authenticated_sessions GROUP ALL;",
            "SELECT count() AS count FROM authorization_audit_events GROUP ALL;",
        ] {
            let rows = state
                .surreal
                .with_data_operation(move |database| {
                    Box::pin(async move {
                        database
                            .query_values::<CountRow, _>(query, NoBindings {})
                            .await
                    })
                })
                .await?;
            counts.push(rows.first().map_or(0, |row| row.count));
        }
        Ok((counts[0], counts[1]))
    }

    async fn reconciler_pass(
        reconciler: &mut NativeEditorReconciler,
        state: &AppState,
        now: Instant,
    ) -> Result<(), Box<dyn std::error::Error>> {
        Ok(reconciler
            .pass(state, now)
            .await
            .map_err(std::io::Error::other)?)
    }

    /// Every call registers the workspace for a new account, so each workspace serves one call.
    async fn append_valid_pending(
        state: &AppState,
        workspace_id: &str,
    ) -> Result<NativeEditorFrEventV0_1, Box<dyn std::error::Error>> {
        let event = native_editor_envelope_in(workspace_id, &Uuid::now_v7().to_string());
        append_authorized_native_editor_event(state, native_editor_pending_event(&event)).await?;
        Ok(event)
    }

    /// A pending receipt that can never be repaired: its envelope is none.
    async fn append_unrepairable_pending(
        state: &AppState,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let aggregate_id = format!("unrepairable-{}", Uuid::now_v7());
        let event = NewKernelEvent::builder(
            "WS-NE-POISON",
            aggregate_id.clone(),
            KernelEventType::FlightRecorderMirrorPending,
            KernelActor::System("poison-probe".to_owned()),
        )
        .aggregate("native_editor_event", aggregate_id.clone())
        .idempotency_key(format!("native-editor-fr-pending:{aggregate_id}"))
        .source_component("native_editor_fr_ingestion")
        .payload(json!({
            "receipt_kind": "native_editor_flight_recorder_pending",
            "envelope": {"invalid": true, "workspace_id": TEST_WORKSPACE_ID},
        }))
        .build()?;
        append_authorized_native_editor_events(state, TEST_WORKSPACE_ID, vec![event])
            .await?
            .into_iter()
            .next()
            .map(|row| row.event_id)
            .ok_or_else(|| "pending fixture was not persisted".into())
    }

    async fn pending_receipt_ids(
        state: &AppState,
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        Ok(state
            .storage
            .list_pending_native_editor_mirrors(0, 100)
            .await?
            .into_iter()
            .map(|row| row.event_id)
            .collect())
    }

    async fn recorder_row_count(
        state: &AppState,
        event: &NativeEditorFrEventV0_1,
    ) -> Result<usize, Box<dyn std::error::Error>> {
        Ok(state
            .flight_recorder
            .list_events(crate::flight_recorder::EventFilter {
                event_id: Some(durable_id(event)),
                ..Default::default()
            })
            .await?
            .len())
    }

    #[test]
    fn native_editor_reconciler_pauses_grow_to_ten_minutes_and_log_a_reason_once() {
        assert_eq!(
            [0, 1, 2, 3].map(native_editor_reconcile_pause),
            [2, 4, 8, 16].map(Duration::from_secs)
        );
        assert_eq!(native_editor_reconcile_pause(9), Duration::from_secs(600));
        assert_eq!(
            [0, 1, 2, 3, 4, u32::MAX].map(native_editor_reconcile_fault_pause),
            [2, 4, 8, 16, 30, 30].map(Duration::from_secs)
        );
        assert_eq!(
            native_editor_reconcile_pause(u32::MAX),
            Duration::from_secs(600)
        );

        let start = Instant::now();
        let mut row = ReconcileRetry::first(start);
        assert!(row.refuse(start, "first reason"));
        assert_eq!(row.next, start + Duration::from_secs(4));
        assert!(!row.refuse(row.next, "first reason"));
        assert_eq!(row.next, start + Duration::from_secs(12));
        assert!(row.refuse(row.next, "second reason"));

        // A fault never waits longer than 30 seconds and leaves no long pause to a refusal.
        for _ in 0..12 {
            row.fault(start, "storage fault");
            assert!(row.next <= start + Duration::from_secs(30));
        }
        assert!(!row.fault(start, "storage fault"));
        assert_eq!(row.next, start + Duration::from_secs(30));
        assert!(row.refuse(start, "second reason"));
        assert_eq!(row.next, start + Duration::from_secs(64));
    }

    #[tokio::test]
    async fn native_editor_reconciler_writes_nothing_while_idle(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let start = Instant::now();
            let mut reconciler = NativeEditorReconciler::default();
            let before = login_and_audit_counts(&state).await?;
            for pass in 0..5_u64 {
                let now = start + Duration::from_secs(pass * 3_600);
                reconciler_pass(&mut reconciler, &state, now).await?;
            }
            assert_eq!(login_and_audit_counts(&state).await?, before);

            // Also after it has worked, with a login that has run out since.
            let event = append_valid_pending(&state, TEST_WORKSPACE_ID).await?;
            reconciler_pass(&mut reconciler, &state, start).await?;
            assert_eq!(recorder_row_count(&state, &event).await?, 1);
            let worked = login_and_audit_counts(&state).await?;
            for pass in 1..6_u64 {
                let now = start + Duration::from_secs(pass * 1_800);
                reconciler_pass(&mut reconciler, &state, now).await?;
            }
            assert_eq!(login_and_audit_counts(&state).await?, worked);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_reconciler_keeps_its_login_and_lets_refused_rows_wait(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let start = Instant::now();
            let at = |seconds: u64| start + Duration::from_secs(seconds);
            let mut reconciler = NativeEditorReconciler::default();
            let poison = append_unrepairable_pending(&state).await?;
            let (sessions, audits) = login_and_audit_counts(&state).await?;

            reconciler_pass(&mut reconciler, &state, start).await?;
            // One login; the queue and the workspace are authorized once each.
            assert_eq!(
                login_and_audit_counts(&state).await?,
                (sessions + 1, audits + 2)
            );
            for seconds in 1..4 {
                reconciler_pass(&mut reconciler, &state, at(seconds)).await?;
            }
            assert_eq!(
                login_and_audit_counts(&state).await?,
                (sessions + 1, audits + 2),
                "a waiting row costs no authorization"
            );

            reconciler_pass(&mut reconciler, &state, at(4)).await?;
            assert_eq!(
                login_and_audit_counts(&state).await?,
                (sessions + 1, audits + 4),
                "the next try uses the same login"
            );
            assert_eq!(reconciler.rows[&poison].next, at(12));

            reconciler_pass(&mut reconciler, &state, at(3_000)).await?;
            assert_eq!(
                login_and_audit_counts(&state).await?,
                (sessions + 2, audits + 6),
                "the login is replaced before its hour ends"
            );
            assert_eq!(pending_receipt_ids(&state).await?, vec![poison]);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_reconciler_does_not_authorize_a_complete_legacy_row_every_pass(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let start = Instant::now();
            let event = native_editor_envelope(&Uuid::now_v7().to_string());
            let mut legacy = native_editor_pending_event(&event);
            legacy
                .payload
                .as_object_mut()
                .expect("pending payload object")
                .remove("expected_completion_payload_hash");
            legacy.payload_hash = crate::kernel::context_bundle::sha256_hex(
                &crate::kernel::context_bundle::canonical_json_bytes(&legacy.payload),
            );
            append_authorized_native_editor_event(&state, legacy).await?;
            let mut reconciler = NativeEditorReconciler::default();
            reconciler_pass(&mut reconciler, &state, start).await?;
            assert_eq!(recorder_row_count(&state, &event).await?, 1);
            assert_eq!(pending_receipt_ids(&state).await?.len(), 1);

            let worked = login_and_audit_counts(&state).await?;
            for seconds in 1..4_u64 {
                let now = start + Duration::from_secs(seconds);
                reconciler_pass(&mut reconciler, &state, now).await?;
            }
            assert_eq!(login_and_audit_counts(&state).await?, worked);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_reconciler_skips_a_row_without_workspace_and_reaches_the_next(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let nameless = append_unrepairable_pending(&state).await?;
            // The present schema refuses to store such a receipt; the backend writes an old one.
            set_event_payload(
                &state,
                nameless.clone(),
                json!({
                    "receipt_kind": "native_editor_flight_recorder_pending",
                    "envelope": {"invalid": true},
                }),
            )
            .await?;
            let valid = append_valid_pending(&state, OTHER_TEST_WORKSPACE_ID).await?;
            let mut reconciler = NativeEditorReconciler::default();
            reconciler_pass(&mut reconciler, &state, Instant::now()).await?;

            assert_eq!(recorder_row_count(&state, &valid).await?, 1);
            assert_eq!(
                reconciler.rows[&nameless].logged.as_deref(),
                Some(NATIVE_EDITOR_RECONCILE_NO_WORKSPACE)
            );
            assert_eq!(
                pending_receipt_ids(&state).await?,
                vec![nameless],
                "a refused row is neither deleted nor completed"
            );
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_reconciler_waits_quietly_for_the_first_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test_provisioned(false, |state| async move {
            let start = Instant::now();
            let event = append_valid_pending(&state, TEST_WORKSPACE_ID).await?;
            let mut reconciler = NativeEditorReconciler::default();
            let before = login_and_audit_counts(&state).await?;
            for seconds in [0_u64, 2, 4, 6] {
                let now = start + Duration::from_secs(seconds);
                reconciler_pass(&mut reconciler, &state, now).await?;
            }
            assert!(reconciler.not_provisioned);
            assert!(reconciler.login_retry.is_none(), "no login was tried");
            assert_eq!(login_and_audit_counts(&state).await?, before);
            assert_eq!(recorder_row_count(&state, &event).await?, 0);

            state
                .surreal
                .provision_reconciliation_principal(&[TEST_WORKSPACE_ID.to_owned()], None)
                .await?;
            reconciler_pass(&mut reconciler, &state, start + Duration::from_secs(8)).await?;
            assert_eq!(recorder_row_count(&state, &event).await?, 1);
            Ok(())
        })
        .await
    }

    async fn set_reconciler_capabilities(
        state: &AppState,
        capabilities: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        state
            .surreal
            .test_admin_query(format!(
                "UPDATE principals SET delegated_capabilities = {capabilities} \
                 WHERE principal_key = 'mt109-reconciliation-service-principal';"
            ))
            .await?
            .check()?;
        Ok(())
    }

    async fn set_audit_fault(
        state: &AppState,
        condition: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        state
            .surreal
            .test_admin_query(format!(
                "DEFINE EVENT OVERWRITE reconciler_storage_fault ON TABLE authorization_audit_events \
                 WHEN $event = 'CREATE' AND {condition} THEN {{ THROW 'INJECTED_STORAGE_FAULT'; }};"
            ))
            .await?
            .check()?;
        Ok(())
    }

    /// The service identity and its queue grant exist, but its login has no capability.
    #[tokio::test]
    async fn native_editor_reconciler_tries_a_refused_login_with_growing_pauses(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let start = Instant::now();
            let at = |seconds: u64| start + Duration::from_secs(seconds);
            let event = append_valid_pending(&state, TEST_WORKSPACE_ID).await?;
            set_reconciler_capabilities(&state, "[]").await?;
            assert!(
                state
                    .surreal
                    .reconciliation_principal_is_provisioned()
                    .await?
            );
            let mut reconciler = NativeEditorReconciler::default();
            let (sessions, audits) = login_and_audit_counts(&state).await?;
            let mut attempts = 0;
            for (seconds, tried, next) in [
                (0, true, 4),
                (2, false, 4),
                (4, true, 12),
                (6, false, 12),
                (8, false, 12),
                (12, true, 28),
            ] {
                reconciler_pass(&mut reconciler, &state, at(seconds)).await?;
                attempts += i64::from(tried);
                assert_eq!(
                    login_and_audit_counts(&state).await?,
                    (sessions + attempts, audits + attempts),
                    "after {seconds} s"
                );
                let retry = reconciler.login_retry.as_ref().expect("refused login");
                assert_eq!(retry.next, at(next));
                // The reason that was logged at the first refusal; an equal one is not logged.
                assert_eq!(retry.logged.as_deref(), Some("refused"));
            }
            assert!(reconciler.rows.is_empty(), "the row itself was not refused");
            assert_eq!(recorder_row_count(&state, &event).await?, 0);

            set_reconciler_capabilities(&state, "['fr.ingest.native_editor', 'memory.commit']")
                .await?;
            reconciler_pass(&mut reconciler, &state, at(28)).await?;
            assert_eq!(recorder_row_count(&state, &event).await?, 1);
            assert!(reconciler.login_retry.is_none());
            Ok(())
        })
        .await
    }

    /// While the store cannot write its audit rows no authorization works. This is a fault and no
    /// refusal, so neither the login nor a row may be left with a long pause.
    #[tokio::test]
    async fn native_editor_reconciler_repairs_new_rows_soon_after_a_storage_fault(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let mut now = Instant::now();
            let mut reconciler = NativeEditorReconciler::default();
            let first = append_valid_pending(&state, TEST_WORKSPACE_ID).await?;
            let second = append_valid_pending(&state, OTHER_TEST_WORKSPACE_ID).await?;
            set_audit_fault(&state, "true").await?;
            for failures in 1..=12 {
                let error = reconciler
                    .pass(&state, now)
                    .await
                    .expect_err("a storage fault fails the pass");
                assert!(error.contains("INJECTED_STORAGE_FAULT"), "{error}");
                now += native_editor_reconcile_fault_pause(failures);
            }
            assert!(reconciler.login_retry.is_none());
            assert!(reconciler.rows.is_empty());

            // A fault that meets only one row does not stop the others.
            let first_queue = crate::kernel::context_bundle::sha256_hex(
                format!(
                    "reconciliation_queue:{}:{TEST_WORKSPACE_ID}",
                    crate::storage::surreal::resource_authority::RECONCILIATION_QUEUE_ID
                )
                .as_bytes(),
            );
            set_audit_fault(
                &state,
                &format!("$after.requested_resource_hash = '{first_queue}'"),
            )
            .await?;
            reconciler_pass(&mut reconciler, &state, now).await?;
            assert_eq!(recorder_row_count(&state, &first).await?, 0);
            assert_eq!(recorder_row_count(&state, &second).await?, 1);

            set_audit_fault(&state, "false").await?;
            now += native_editor_reconcile_fault_pause(1);
            reconciler_pass(&mut reconciler, &state, now).await?;
            assert_eq!(recorder_row_count(&state, &first).await?, 1);
            Ok(())
        })
        .await
    }

    /// A recorder that cannot write while `fault` is set.
    struct RecorderWithFault {
        inner: Arc<dyn FlightRecorder>,
        fault: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl FlightRecorder for RecorderWithFault {
        async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
            if self.fault.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(RecorderError::SinkError("INJECTED_RECORDER_FAULT".into()));
            }
            self.inner.record_event(event).await
        }

        async fn enforce_retention(&self) -> Result<u64, RecorderError> {
            self.inner.enforce_retention().await
        }

        async fn list_events(
            &self,
            filter: crate::flight_recorder::EventFilter,
        ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
            self.inner.list_events(filter).await
        }
    }

    #[tokio::test]
    async fn native_editor_reconciler_repairs_a_row_soon_after_a_recorder_fault(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|mut state| async move {
            let recorder = Arc::new(RecorderWithFault {
                inner: state.flight_recorder.clone(),
                fault: std::sync::atomic::AtomicBool::new(true),
            });
            state.flight_recorder = recorder.clone();
            let mut now = Instant::now();
            let mut reconciler = NativeEditorReconciler::default();
            let event = append_valid_pending(&state, TEST_WORKSPACE_ID).await?;
            let pending = pending_receipt_ids(&state).await?;
            for faults in 1..=12 {
                reconciler_pass(&mut reconciler, &state, now).await?;
                let row = &reconciler.rows[&pending[0]];
                let reason = row.logged.as_deref().expect("logged fault");
                assert!(reason.contains("INJECTED_RECORDER_FAULT"), "{reason}");
                assert_eq!(row.next, now + native_editor_reconcile_fault_pause(faults));
                now = row.next;
            }
            recorder
                .fault
                .store(false, std::sync::atomic::Ordering::SeqCst);
            reconciler_pass(&mut reconciler, &state, now).await?;
            assert_eq!(recorder_row_count(&state, &event).await?, 1);
            assert!(pending_receipt_ids(&state).await?.is_empty());
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_reconciler_drops_a_login_whose_scope_cannot_read(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let start = Instant::now();
            let mut reconciler = NativeEditorReconciler::default();
            append_valid_pending(&state, TEST_WORKSPACE_ID).await?;
            reconciler_pass(&mut reconciler, &state, start).await?;
            let event = append_valid_pending(&state, OTHER_TEST_WORKSPACE_ID).await?;
            // The check of the kept login still passes; only its storage scope is broken.
            let (authority, _) = reconciler.login.as_mut().expect("kept login");
            authority.record_user_scope.session_token = "0".repeat(64);

            let broken = reconciler
                .pass(&state, start + Duration::from_secs(2))
                .await;
            assert!(broken.is_err());
            assert!(reconciler.login.is_none());
            assert_eq!(recorder_row_count(&state, &event).await?, 0);

            reconciler_pass(&mut reconciler, &state, start + Duration::from_secs(6)).await?;
            assert_eq!(recorder_row_count(&state, &event).await?, 1);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_reconciler_obeys_a_withdrawn_queue_grant_at_once(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let start = Instant::now();
            let mut reconciler = NativeEditorReconciler::default();
            append_valid_pending(&state, TEST_WORKSPACE_ID).await?;
            reconciler_pass(&mut reconciler, &state, start).await?;
            let (authority, _) = reconciler.login.clone().expect("kept login");
            let queue_grant = authority.record_user_scope.grant_id.expect("queue grant");

            let event = append_valid_pending(&state, OTHER_TEST_WORKSPACE_ID).await?;
            state.surreal.revoke_grant(&queue_grant).await?;
            let (sessions, _) = login_and_audit_counts(&state).await?;
            for seconds in [2_u64, 4, 6, 8] {
                let now = start + Duration::from_secs(seconds);
                reconciler_pass(&mut reconciler, &state, now).await?;
            }
            assert_eq!(recorder_row_count(&state, &event).await?, 0);
            assert!(reconciler.login.is_none());
            assert_eq!(login_and_audit_counts(&state).await?.0, sessions);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_reconciler_obeys_a_withdrawn_workspace_grant_at_once(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let start = Instant::now();
            let mut reconciler = NativeEditorReconciler::default();
            append_valid_pending(&state, TEST_WORKSPACE_ID).await?;
            reconciler_pass(&mut reconciler, &state, start).await?;
            let (authority, _) = reconciler.login.clone().expect("kept login");
            let workspace_grant = crate::api::authority::authorize_reconciliation_workspace(
                &state,
                &authority,
                OTHER_TEST_WORKSPACE_ID,
                FR_INGEST_NATIVE_EDITOR_CAPABILITY,
            )
            .await
            .map_err(std::io::Error::other)?
            .grant_id
            .expect("workspace grant");

            let event = append_valid_pending(&state, OTHER_TEST_WORKSPACE_ID).await?;
            state.surreal.revoke_grant(&workspace_grant).await?;
            let (sessions, _) = login_and_audit_counts(&state).await?;
            // The kept login is replaced once; then the row waits with growing pauses.
            for seconds in [2_u64, 4, 5, 6, 7] {
                let now = start + Duration::from_secs(seconds);
                reconciler_pass(&mut reconciler, &state, now).await?;
            }
            assert_eq!(recorder_row_count(&state, &event).await?, 0);
            assert_eq!(login_and_audit_counts(&state).await?.0, sessions + 1);
            assert_eq!(pending_receipt_ids(&state).await?.len(), 1);
            assert_eq!(reconciler.rows.len(), 1);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_reconciler_replaces_a_withdrawn_login(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let start = Instant::now();
            let mut reconciler = NativeEditorReconciler::default();
            append_valid_pending(&state, TEST_WORKSPACE_ID).await?;
            reconciler_pass(&mut reconciler, &state, start).await?;
            let (authority, _) = reconciler.login.clone().expect("kept login");

            let event = append_valid_pending(&state, OTHER_TEST_WORKSPACE_ID).await?;
            state
                .surreal
                .revoke_session(&authority.record_user_scope.session_id)
                .await?;
            let (sessions, _) = login_and_audit_counts(&state).await?;
            reconciler_pass(&mut reconciler, &state, start + Duration::from_secs(2)).await?;
            assert_eq!(recorder_row_count(&state, &event).await?, 1);
            assert_eq!(login_and_audit_counts(&state).await?.0, sessions + 1);
            Ok(())
        })
        .await
    }

    /// AC-109-1: unknown kinds and unknown fields are rejected at decode (typed rejection,
    /// closed vocabulary — no free-text smuggling).
    #[test]
    fn native_editor_envelope_rejects_unknown_kind_and_field() {
        let bad_kind = json!({
            "schema_version": NATIVE_EDITOR_SCHEMA_VERSION,
            "event_id": Uuid::now_v7().to_string(),
            "ts_utc": "2026-07-02T04:08:05Z",
            "kind": "bogus_kind",
            "actor_id": "a",
            "pane_id": "pane-rich",
            "workspace_id": "WS-NE-1"
        });
        assert!(serde_json::from_value::<NativeEditorFrEventV0_1>(bad_kind).is_err());

        let legacy_memory_proposed = json!({
            "schema_version": NATIVE_EDITOR_SCHEMA_VERSION,
            "event_id": Uuid::now_v7().to_string(),
            "ts_utc": "2026-07-02T04:08:05Z",
            "kind": "memory_write_proposed",
            "actor_id": "a",
            "pane_id": "pane-rich",
            "workspace_id": "WS-NE-1"
        });
        assert!(
            serde_json::from_value::<NativeEditorFrEventV0_1>(legacy_memory_proposed).is_err(),
            "FR-EVT-MEM-001 is backend-owned and must not re-enter through the native-editor envelope"
        );

        let bad_field = json!({
            "schema_version": NATIVE_EDITOR_SCHEMA_VERSION,
            "event_id": Uuid::now_v7().to_string(),
            "ts_utc": "2026-07-02T04:08:05Z",
            "kind": "document_saved",
            "actor_id": "a",
            "pane_id": "pane-rich",
            "workspace_id": "WS-NE-1",
            "smuggled_free_text": "arbitrary"
        });
        assert!(serde_json::from_value::<NativeEditorFrEventV0_1>(bad_field).is_err());
    }

    #[tokio::test]
    async fn native_editor_route_rejects_unknown_kind_and_field_without_durable_residue(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (token, _binding) = install_native_binding()?;
            let session_token =
                crate::api::authority::test_session_for_binding(&state, &token).await?;
            let before_fr = native_editor_fr_row_count(&state).await?;
            let before_ledger = native_editor_ledger_row_count(&state).await?;
            let (base, http, server) = serve_test_router(routes(state.clone())).await;
            let endpoint = format!(
                "{base}/workspaces/{TEST_WORKSPACE_ID}/flight_recorder/native_editor_event"
            );

            let mut unknown_kind =
                serde_json::to_value(native_editor_envelope(&Uuid::now_v7().to_string()))?;
            unknown_kind["kind"] = json!("smuggled_editor_kind");
            let response = http
                .post(&endpoint)
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&unknown_kind)
                .send()
                .await?;
            assert!(
                response.status().is_client_error(),
                "unknown kind must be rejected by the mounted route, got {}",
                response.status()
            );

            let mut unknown_field =
                serde_json::to_value(native_editor_envelope(&Uuid::now_v7().to_string()))?;
            unknown_field["smuggled"] = json!("free text");
            let response = http
                .post(&endpoint)
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&unknown_field)
                .send()
                .await?;
            assert!(
                response.status().is_client_error(),
                "unknown envelope field must be rejected by the mounted route, got {}",
                response.status()
            );

            let after_fr = native_editor_fr_row_count(&state).await?;
            let after_ledger = native_editor_ledger_row_count(&state).await?;
            assert_eq!(
                after_fr, before_fr,
                "rejected bodies must emit no native-editor FR row"
            );
            assert_eq!(
                after_ledger, before_ledger,
                "rejected bodies must emit no EventLedger receipt"
            );
            server.abort();
            Ok(())
        })
        .await
    }

    fn documented_payloads() -> Vec<(NativeEditorFrEventKind, Value)> {
        vec![
            (
                NativeEditorFrEventKind::DocumentSaved,
                json!({"document_id":"doc-1","content_hash":"a".repeat(64),"save_receipt_event_id":"KE-receipt","actor_kind":"operator","kernel_task_run_id":"task-1","session_run_id":"session-1","correlation_id":"correlation-1"}),
            ),
            (
                NativeEditorFrEventKind::CodeEdit,
                json!({"file_path":"src/main.rs","line_delta":1}),
            ),
            (
                NativeEditorFrEventKind::EmbedCreated,
                json!({"embed_kind":"stage_capture","item_id":"artifact-1","target_document_id":"doc-1"}),
            ),
            (
                NativeEditorFrEventKind::CanvasNodePlaced,
                json!({"canvas_id":"canvas-1","node_id":"node-1","node_kind":"note"}),
            ),
            (
                NativeEditorFrEventKind::CrossRefInserted,
                json!({"ref_kind":"symbol","symbol_entity_id":"symbol-1","target_document_id":"doc-1"}),
            ),
            (NativeEditorFrEventKind::UndoFired, json!({"scope":"local"})),
            (
                NativeEditorFrEventKind::RouteToStage,
                json!({"content_kind":"selection"}),
            ),
            (
                NativeEditorFrEventKind::StageEmbedBack,
                json!({"artifact_id":"artifact-1","target_pane_id":"pane-rich","sha256":"c".repeat(64),"manifest_ref":"manifest-1"}),
            ),
            (
                NativeEditorFrEventKind::CalendarEventBound,
                json!({"date":"2026-07-02","document_id":"doc-1","calendar_event_id":"calendar-1"}),
            ),
            (
                NativeEditorFrEventKind::ActivitySpanCorrelated,
                json!({"calendar_event_id":"calendar-1","activity_span_id":"span-1","edited_document_ids":["doc-1"]}),
            ),
            (
                NativeEditorFrEventKind::LocusRefResolved,
                json!({"locus_uri":"locus://wp/WP-KERNEL-012","target_kind":"work_packet","target_id":"WP-KERNEL-012"}),
            ),
            (
                NativeEditorFrEventKind::LocusReverseLookup,
                json!({"locus_uri":"locus://wp/WP-KERNEL-012","document_ids":["doc-1"]}),
            ),
        ]
    }

    /// AC-109-1: every documented kind decodes and satisfies its closed payload contract.
    #[test]
    fn native_editor_envelope_accepts_all_documented_kinds() {
        for (kind, payload) in documented_payloads() {
            let body = json!({
                "schema_version": NATIVE_EDITOR_SCHEMA_VERSION,
                "event_id": Uuid::now_v7().to_string(),
                "ts_utc": "2026-07-02T04:08:05Z",
                "kind": kind.as_str(),
                "actor_id": "a",
                "pane_id": "pane-rich",
                "workspace_id": "WS-NE-1",
                "payload": payload,
            });
            let parsed: NativeEditorFrEventV0_1 = serde_json::from_value(body)
                .unwrap_or_else(|e| panic!("kind {} should parse: {e}", kind.as_str()));
            assert!(
                valid_native_editor_payload(parsed.kind, &parsed.payload),
                "kind {} should satisfy its exact payload contract",
                kind.as_str()
            );
        }
    }

    #[tokio::test]
    async fn native_editor_handler_accepts_all_documented_kinds_and_persists_each(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            for (kind, payload) in documented_payloads() {
                let event = if kind == NativeEditorFrEventKind::DocumentSaved {
                    authentic_document_saved_envelope(&state).await?
                } else {
                    let mut event = native_editor_envelope(&Uuid::now_v7().to_string());
                    event.kind = kind;
                    event.payload = payload;
                    event
                };
                let workspace_id = event.canonical_workspace_id().to_owned();
                let event_id = durable_id(&event);
                let aggregate_id = event_id.to_string();

                let Json(ack) = ingest_native_editor(State(state.clone()), Json(event))
                    .await
                    .map_err(|(status, _)| {
                        format!(
                            "handler rejected documented kind {}: {status}",
                            kind.as_str()
                        )
                    })?;
                assert_eq!(ack["ok"], true, "{} acknowledgement", kind.as_str());
                assert_eq!(ack["kind"], kind.as_str());

                let Json(events) = list_events_scoped(
                    State(state.clone()),
                    Query(EventFilter {
                        event_id: Some(event_id),
                        wsid: Some(workspace_id.clone()),
                        ..Default::default()
                    }),
                )
                .await
                .map_err(|_| format!("GET failed for documented kind {}", kind.as_str()))?;
                assert_eq!(events.len(), 1, "{} must persist one FR row", kind.as_str());
                assert_eq!(events[0].payload["kind"], kind.as_str());
                assert_eq!(events[0].payload["workspace_id"], workspace_id);

                let completion_count = native_editor_ledger_events(&state, &aggregate_id)
                    .await?
                    .into_iter()
                    .filter(|row| row.event_type == KernelEventType::FlightRecorderMirrorRecorded)
                    .count();
                assert_eq!(
                    completion_count,
                    1,
                    "{} must persist one completion receipt",
                    kind.as_str()
                );
            }
            Ok(())
        })
        .await
    }

    #[test]
    fn native_editor_stage_correlation_extension_is_closed_and_non_empty() {
        let correlated = [
            (
                NativeEditorFrEventKind::RouteToStage,
                json!({
                    "content_kind": "selection",
                    "causal_action_id": "stage-action-1",
                }),
            ),
            (
                NativeEditorFrEventKind::StageEmbedBack,
                json!({
                    "artifact_id": "artifact-1",
                    "target_pane_id": "pane-rich",
                    "sha256": "c".repeat(64),
                    "manifest_ref": "manifest-1",
                    "causal_action_id": "stage-action-1",
                }),
            ),
        ];

        for (kind, payload) in correlated {
            assert!(
                valid_native_editor_payload(kind, &payload),
                "{} rejects its correlated hsk.native_editor@0.1 payload",
                kind.as_str()
            );

            for invalid in [json!(""), json!("   "), Value::Null] {
                let mut malformed = payload.clone();
                malformed
                    .as_object_mut()
                    .expect("correlated fixture is an object")
                    .insert("causal_action_id".to_owned(), invalid);
                assert!(
                    !valid_native_editor_payload(kind, &malformed),
                    "{} accepts an empty or non-string causal_action_id",
                    kind.as_str()
                );
            }

            let mut unknown = payload;
            unknown
                .as_object_mut()
                .expect("correlated fixture is an object")
                .insert("unknown_correlation".to_owned(), json!("smuggled"));
            assert!(
                !valid_native_editor_payload(kind, &unknown),
                "{} accepts an unknown correlated payload field",
                kind.as_str()
            );
        }
    }

    #[test]
    fn native_editor_documented_payloads_reject_unknown_missing_and_wrong_typed_fields() {
        for (kind, payload) in documented_payloads() {
            let mut unknown = payload.clone();
            unknown
                .as_object_mut()
                .expect("documented fixture is an object")
                .insert("unknown".to_owned(), json!("smuggled"));
            assert!(
                !valid_native_editor_payload(kind, &unknown),
                "{} accepts an unknown field",
                kind.as_str()
            );

            let keys = payload
                .as_object()
                .expect("documented fixture is an object")
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            for key in keys {
                let mut missing = payload.clone();
                missing
                    .as_object_mut()
                    .expect("documented fixture is an object")
                    .remove(&key);
                assert!(
                    !valid_native_editor_payload(kind, &missing),
                    "{} accepts missing documented field {key}",
                    kind.as_str()
                );

                let mut wrong_type = payload.clone();
                wrong_type
                    .as_object_mut()
                    .expect("documented fixture is an object")
                    .insert(key.clone(), Value::Null);
                assert!(
                    !valid_native_editor_payload(kind, &wrong_type),
                    "{} accepts null for documented field {key}",
                    kind.as_str()
                );
            }
        }
    }

    #[tokio::test]
    async fn native_editor_handler_rejects_every_documented_payload_boundary_corruption(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            for (kind, payload) in documented_payloads() {
                let keys = payload
                    .as_object()
                    .expect("documented fixture is an object")
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                for key in keys {
                    for corruption in ["missing", "null"] {
                        let mut event = native_editor_envelope(&Uuid::now_v7().to_string());
                        event.kind = kind;
                        event.payload = payload.clone();
                        let map = event
                            .payload
                            .as_object_mut()
                            .expect("documented fixture is an object");
                        match corruption {
                            "missing" => {
                                map.remove(&key);
                            }
                            "null" => {
                                map.insert(key.clone(), Value::Null);
                            }
                            _ => unreachable!(),
                        }
                        assert!(
                            matches!(
                                ingest_native_editor(State(state.clone()), Json(event)).await,
                                Err((StatusCode::BAD_REQUEST, _))
                            ),
                            "handler accepted {corruption} {}.{key}",
                            kind.as_str()
                        );
                    }
                }

                let mut unknown = native_editor_envelope(&Uuid::now_v7().to_string());
                unknown.kind = kind;
                unknown.payload = payload;
                unknown
                    .payload
                    .as_object_mut()
                    .expect("documented fixture is an object")
                    .insert("unknown".to_owned(), json!("smuggled"));
                assert!(
                    matches!(
                        ingest_native_editor(State(state.clone()), Json(unknown)).await,
                        Err((StatusCode::BAD_REQUEST, _))
                    ),
                    "handler accepted an unknown field for {}",
                    kind.as_str()
                );
            }
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn native_editor_handler_accepts_correlated_stage_payloads_and_rejects_bad_correlation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let correlated = [
                (
                    NativeEditorFrEventKind::RouteToStage,
                    json!({
                        "content_kind": "selection",
                        "causal_action_id": "stage-action-handler-1",
                    }),
                ),
                (
                    NativeEditorFrEventKind::StageEmbedBack,
                    json!({
                        "artifact_id": "artifact-handler-1",
                        "target_pane_id": "pane-rich",
                        "sha256": "d".repeat(64),
                        "manifest_ref": "manifest-handler-1",
                        "causal_action_id": "stage-action-handler-1",
                    }),
                ),
            ];

            for (kind, payload) in correlated {
                let mut accepted = native_editor_envelope(&Uuid::now_v7().to_string());
                accepted.kind = kind;
                accepted.payload = payload.clone();
                let Json(ack) = ingest_native_editor(State(state.clone()), Json(accepted))
                    .await
                    .map_err(|(status, _)| {
                        format!("handler rejected correlated {}: {status}", kind.as_str())
                    })?;
                assert_eq!(ack["ok"], true);
                assert_eq!(ack["kind"], kind.as_str());

                for invalid in [json!(""), json!("   "), Value::Null] {
                    let mut rejected = native_editor_envelope(&Uuid::now_v7().to_string());
                    rejected.kind = kind;
                    rejected.payload = payload.clone();
                    rejected
                        .payload
                        .as_object_mut()
                        .expect("correlated fixture is an object")
                        .insert("causal_action_id".to_owned(), invalid);
                    assert!(matches!(
                        ingest_native_editor(State(state.clone()), Json(rejected)).await,
                        Err((StatusCode::BAD_REQUEST, _))
                    ));
                }

                let mut unknown = native_editor_envelope(&Uuid::now_v7().to_string());
                unknown.kind = kind;
                unknown.payload = payload;
                unknown
                    .payload
                    .as_object_mut()
                    .expect("correlated fixture is an object")
                    .insert("unknown_correlation".to_owned(), json!("smuggled"));
                assert!(matches!(
                    ingest_native_editor(State(state.clone()), Json(unknown)).await,
                    Err((StatusCode::BAD_REQUEST, _))
                ));
            }
            Ok(())
        })
        .await
    }

    /// AC-109-1: the handler fails closed on a wrong schema version, a non-UUID event_id,
    /// or a non-object payload (no top-level free-text smuggling).
    #[tokio::test]
    async fn native_editor_event_handler_fails_closed() -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let mut wrong_schema = native_editor_envelope(&Uuid::now_v7().to_string());
            wrong_schema.schema_version = "wrong@0.0".to_string();
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(wrong_schema)).await,
                Err((StatusCode::BAD_REQUEST, _))
            ));

            let mut bad_id = native_editor_envelope("not-a-uuid");
            bad_id.payload = Value::Null;
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(bad_id)).await,
                Err((StatusCode::BAD_REQUEST, _))
            ));

            let mut free_text_payload = native_editor_envelope(&Uuid::now_v7().to_string());
            free_text_payload.payload = json!("free text string");
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(free_text_payload)).await,
                Err((StatusCode::BAD_REQUEST, _))
            ));

            let mut invalid_timestamp = native_editor_envelope(&Uuid::now_v7().to_string());
            invalid_timestamp.ts_utc = "not-rfc3339".to_owned();
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(invalid_timestamp)).await,
                Err((StatusCode::BAD_REQUEST, _))
            ));

            let mut incomplete_document = native_editor_envelope(&Uuid::now_v7().to_string());
            incomplete_document.kind = NativeEditorFrEventKind::DocumentSaved;
            incomplete_document.payload = json!({"document_id": "DOC-MISSING-HASH"});
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(incomplete_document)).await,
                Err((StatusCode::BAD_REQUEST, _))
            ));

            let mut missing_pane = native_editor_envelope(&Uuid::now_v7().to_string());
            missing_pane.pane_id.clear();
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(missing_pane)).await,
                Err((StatusCode::BAD_REQUEST, _))
            ));

            // A blank body workspace no longer "falls back" to anything: it disagrees with the
            // authenticated path workspace, so it is a workspace rejection, not a shape error.
            let mut blank_workspace = native_editor_envelope(&Uuid::now_v7().to_string());
            blank_workspace.workspace_id = Some(String::new());
            assert!(matches!(
                record_native_editor_event(
                    State(state.clone()),
                    Path(TEST_WORKSPACE_ID.to_owned()),
                    Extension(test_recorder_authority(TEST_WORKSPACE_ID)),
                    Json(blank_workspace),
                )
                .await,
                Err((StatusCode::FORBIDDEN, _))
            ));

            // An unknown path workspace is denied (never implicitly created) and is indistinguishable
            // from an unauthorized one, so the route discloses nothing about workspace existence.
            let unknown_workspace_event =
                native_editor_envelope_in("WS-DOES-NOT-EXIST", &Uuid::now_v7().to_string());
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(unknown_workspace_event)).await,
                Err((StatusCode::FORBIDDEN, _))
            ));
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn document_saved_requires_exact_canonical_save_receipt(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let authentic = authentic_document_saved_envelope(&state).await?;

            let mut missing = authentic.clone();
            missing
                .payload
                .as_object_mut()
                .expect("document payload")
                .remove("save_receipt_event_id");
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(missing)).await,
                Err((StatusCode::BAD_REQUEST, _))
            ));

            let mut fabricated = authentic.clone();
            fabricated.payload["save_receipt_event_id"] = json!(format!("KE-{}", Uuid::now_v7()));
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(fabricated)).await,
                Err((StatusCode::BAD_REQUEST, _))
            ));

            let mut corrupt = authentic.clone();
            corrupt.payload["content_hash"] = json!("b".repeat(64));
            assert!(matches!(
                ingest_native_editor(State(state.clone()), Json(corrupt)).await,
                Err((StatusCode::BAD_REQUEST, _))
            ));

            let Json(ack) = ingest_native_editor(State(state), Json(authentic))
                .await
                .map_err(|(status, _)| format!("authentic receipt rejected: {status}"))?;
            assert_eq!(ack["ok"], true);
            Ok(())
        })
        .await
    }

    /// WP-KERNEL-012 MT-120 / AC-120-2 — THE BINDING IS NOT WEAKENED.
    ///
    /// A save receipt minted by principal A is NOT claimable by principal B, and the rejection leaves
    /// ZERO residue (validation runs before the pending EventLedger write and before any FR write).
    /// The SAME envelope is then re-pointed at a receipt minted by the claiming principal and
    /// succeeds — proving the rejection was the PRINCIPAL and not some unrelated conjunct.
    #[tokio::test]
    async fn document_saved_receipt_minted_by_another_principal_is_unclaimable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            // Principal A is some OTHER live native process; the ingesting principal is TEST_ACTOR_ID.
            let other_principal = "handshake-native:999999:0f0f0f0f";
            assert_ne!(other_principal, TEST_ACTOR_ID);
            let foreign =
                authentic_document_saved_envelope_minted_by(&state, other_principal).await?;

            let fr_before = native_editor_fr_row_count(&state).await?;
            let ledger_before = native_editor_ledger_row_count(&state).await?;
            let (status, _) = ingest_native_editor(State(state.clone()), Json(foreign.clone()))
                .await
                .expect_err("a receipt minted by another principal must not be claimable");
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                native_editor_fr_row_count(&state).await?,
                fr_before,
                "cross-principal rejection wrote a Flight Recorder row"
            );
            assert_eq!(
                native_editor_ledger_row_count(&state).await?,
                ledger_before,
                "cross-principal rejection wrote an EventLedger pending row"
            );

            // Flip ONLY the receipt to one minted by the claiming principal: the same envelope shape now
            // ingests, so nothing but the principal was ever in question.
            let owned = authentic_document_saved_envelope_minted_by(&state, TEST_ACTOR_ID).await?;
            let mut same_shape = foreign;
            same_shape.workspace_id = owned.workspace_id.clone();
            same_shape.payload = owned.payload.clone();
            let Json(ack) = ingest_native_editor(State(state.clone()), Json(same_shape))
                .await
                .map_err(|(status, _)| format!("own-principal receipt rejected: {status}"))?;
            assert_eq!(ack["ok"], true);
            Ok(())
        })
        .await
    }

    /// WP-KERNEL-012 MT-120 — FAIL CLOSED on an absent ownership anchor. A legacy or unauthenticated
    /// save leaves a receipt with no `minted_by_principal`; that receipt is UNCLAIMABLE, and so is a
    /// blank one. The clause is unconditional: absence is never "assume it matches".
    #[tokio::test]
    async fn document_saved_receipt_without_minted_by_principal_is_unclaimable(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            for mutate in [None, Some(""), Some("   ")] {
                let envelope = authentic_document_saved_envelope(&state).await?;
                let receipt_id = envelope.payload["save_receipt_event_id"]
                    .as_str()
                    .expect("fixture receipt id")
                    .to_owned();
                let document_id = envelope.payload["document_id"]
                    .as_str()
                    .expect("fixture document id");
                let receipt = state
                    .storage
                    .list_kernel_events_for_aggregate("knowledge_rich_document", document_id)
                    .await?
                    .into_iter()
                    .find(|event| event.event_id == receipt_id)
                    .expect("fixture receipt row");
                let mut receipt_payload = receipt.payload;
                let receipt_object = receipt_payload
                    .as_object_mut()
                    .expect("receipt payload object");
                let field = crate::api::knowledge_documents::SAVE_RECEIPT_MINTED_BY_PRINCIPAL_FIELD;
                match mutate {
                    None => {
                        receipt_object.remove(field);
                    }
                    Some(value) => {
                        receipt_object.insert(field.to_owned(), Value::String(value.to_owned()));
                    }
                }
                set_event_payload(&state, receipt_id, receipt_payload).await?;

                let fr_before = native_editor_fr_row_count(&state).await?;
                let ledger_before = native_editor_ledger_row_count(&state).await?;
                let (status, _) = ingest_native_editor(State(state.clone()), Json(envelope))
                    .await
                    .expect_err(
                        "a receipt without a server-written ownership anchor is unclaimable",
                    );
                assert_eq!(
                    status,
                    StatusCode::BAD_REQUEST,
                    "minted_by_principal={mutate:?} must reject"
                );
                assert_eq!(
                    native_editor_fr_row_count(&state).await?,
                    fr_before,
                    "absent-anchor rejection wrote a Flight Recorder row"
                );
                assert_eq!(
                    native_editor_ledger_row_count(&state).await?,
                    ledger_before,
                    "absent-anchor rejection wrote an EventLedger pending row"
                );
            }
            Ok(())
        })
        .await
    }

    /// A legacy FR-only partial write is repaired on replay: the handler appends the missing durable
    /// EventLedger receipt before recognizing the existing Flight Recorder row as idempotent.
    #[tokio::test]
    async fn native_editor_replay_repairs_fr_only_partial_write(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let event_id = Uuid::now_v7();
            let event = native_editor_envelope(&event_id.to_string());
            let aggregate_id = durable_id(&event).to_string();
            // The FR row exactly as ingestion writes it (attribution stamped before the write).
            let fr_only = attributed_native_editor_fr_event(&event);
            state.flight_recorder.record_event(fr_only).await?;

            let Json(ack) = ingest_native_editor(State(state.clone()), Json(event))
                .await
                .map_err(|(code, _)| format!("repair replay failed: {code}"))?;
            assert_eq!(ack["idempotent"], true);
            let ledger_count = native_editor_ledger_events(&state, aggregate_id)
                .await?
                .into_iter()
                .filter(|row| row.event_type == KernelEventType::FlightRecorderMirrorRecorded)
                .count();
            assert_eq!(
                ledger_count, 1,
                "replay repaired the missing embedded EventLedger mirror"
            );
            Ok(())
        })
        .await
    }

    // =====================================================================================
    // MT-109 FAIL_V4 remediation: HTTP-level authorization proofs against the REAL router.
    // =====================================================================================

    /// The persisted local principal identity resolved by the shared ResourceBroker.
    fn authenticated_actor_id(_token: &str) -> String {
        "local_operator".to_owned()
    }

    fn native_editor_endpoint(base: &str, workspace_id: &str) -> String {
        format!("{base}/workspaces/{workspace_id}/flight_recorder/native_editor_event")
    }

    fn runtime_chat_endpoint(base: &str, workspace_id: &str) -> String {
        format!("{base}/workspaces/{workspace_id}/flight_recorder/runtime_chat_event")
    }

    fn runtime_chat_body(session_id: Uuid, message_id: Uuid, wsid: Option<&str>) -> Value {
        let mut body = json!({
            "schema_version": "hsk.fr.runtime_chat@0.1",
            "event_id": "FR-EVT-RUNTIME-CHAT-101",
            "ts_utc": "2026-07-02T04:08:05Z",
            "session_id": session_id.to_string(),
            "type": "runtime_chat_message_appended",
            "message_id": message_id.to_string(),
            "role": "user",
            "body_sha256": "e".repeat(64),
        });
        if let Some(wsid) = wsid {
            body["wsid"] = json!(wsid);
        }
        body
    }

    /// MT-225 AC225-6: every reader without a live `fr.read` grant gets one denial shape and no row.
    /// The sessions come from the store itself, so no credential is exchanged.
    #[tokio::test]
    async fn recorder_routes_give_readers_without_a_live_fr_read_grant_one_denial_shape(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (binding, _binding_guard) = install_native_binding()?;
            let capabilities = mt109_recorder_capabilities();
            let owner = mt109_recorder_principal(
                &state,
                "fr-deny-account",
                "fr-deny-owner",
                "fr-deny-space",
                &capabilities,
            )
            .await?;
            let resource =
                mt109_register_recorder_resource(&state, &owner, TEST_WORKSPACE_ID).await?;
            mt109_grant_recorder_resource(&state, &owner, &resource, Mt109RecorderGrantMode::Full)
                .await?;
            let workspace_resource = state
                .surreal
                .register_workspace_resource(&owner.identity, TEST_WORKSPACE_ID)
                .await?;
            state
                .surreal
                .grant_resource(
                    &owner.identity.account_id,
                    &owner.identity.access_space_id,
                    crate::storage::surreal::resource_authority::ResourceGrantSpec {
                        principal_id: owner.identity.principal_id.clone(),
                        resource_id: workspace_resource.resource_id,
                        actions: vec![
                            crate::storage::surreal::resource_authority::ResourceAction::Read,
                        ],
                        capability_ids: vec![FR_READ_CAPABILITY.to_owned()],
                        expires_at: None,
                        delegation_chain: Vec::new(),
                    },
                )
                .await?;

            let second_account = mt109_recorder_principal(
                &state,
                "fr-deny-second-account",
                "fr-deny-second",
                "fr-deny-second-space",
                &capabilities,
            )
            .await?;
            let viewer_capabilities = vec!["memory.read".to_owned()];
            let viewer = mt109_recorder_principal(
                &state,
                "fr-deny-account",
                "fr-deny-viewer",
                "fr-deny-space",
                &viewer_capabilities,
            )
            .await?;
            mt109_grant_recorder_resource(
                &state,
                &viewer,
                &resource,
                Mt109RecorderGrantMode::WrongCapability,
            )
            .await?;
            let revoked = mt109_recorder_principal(
                &state,
                "fr-deny-account",
                "fr-deny-revoked",
                "fr-deny-space",
                &capabilities,
            )
            .await?;
            mt109_grant_recorder_resource(&state, &revoked, &resource, Mt109RecorderGrantMode::Full)
                .await?;
            state
                .surreal
                .revoke_session(&revoked.session.session_id)
                .await?;
            let binding_hash = hex::encode(Sha256::digest(binding.as_bytes()));
            let expired = state
                .surreal
                .provision_principal(
                    "fr-deny-account",
                    "fr-deny-expired",
                    "human_account",
                    TEST_ACTOR_ID,
                    "Operator",
                    &capabilities,
                    "fr-deny-space",
                    Some(&binding_hash),
                    std::time::Duration::from_millis(1),
                )
                .await?;
            mt109_grant_recorder_resource(&state, &expired, &resource, Mt109RecorderGrantMode::Full)
                .await?;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;

            let (base, http, server) = serve_test_router(routes(state.clone())).await;
            let owner_session = Uuid::now_v7();
            let response = http
                .post(runtime_chat_endpoint(&base, TEST_WORKSPACE_ID))
                .header("x-hsk-session-token", &owner.session.token)
                .header("x-hsk-channel-binding-token", &binding)
                .json(&runtime_chat_body(owner_session, Uuid::now_v7(), None))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::OK, "owner ingest");
            let receipt: Value = response.json().await?;
            let response = http
                .get(format!("{base}/flight_recorder?wsid={TEST_WORKSPACE_ID}"))
                .header("x-hsk-session-token", &owner.session.token)
                .header("x-hsk-channel-binding-token", &binding)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::OK, "owner read");
            let events: Vec<Value> = response.json().await?;
            assert!(
                events
                    .iter()
                    .any(|event| event["trace_id"] == owner_session.to_string()),
                "the denials below must have a row to withhold: {receipt}"
            );

            let forbidden = (
                StatusCode::FORBIDDEN,
                json!({"error": "HSK-403-PROTECTED-RESOURCE"}),
            );
            let unauthenticated = (
                StatusCode::UNAUTHORIZED,
                json!({"error": "HSK-401-FR-SESSION"}),
            );
            let denied_session = Uuid::now_v7();
            for (label, token, workspace, expected) in [
                (
                    "second account on the workspace",
                    &second_account.session.token,
                    TEST_WORKSPACE_ID,
                    &forbidden,
                ),
                (
                    "second account, no such workspace",
                    &second_account.session.token,
                    "WS-NOT-THERE",
                    &forbidden,
                ),
                (
                    "viewer without fr.read",
                    &viewer.session.token,
                    TEST_WORKSPACE_ID,
                    &forbidden,
                ),
                (
                    "revoked session",
                    &revoked.session.token,
                    TEST_WORKSPACE_ID,
                    &unauthenticated,
                ),
                (
                    "expired session",
                    &expired.session.token,
                    TEST_WORKSPACE_ID,
                    &unauthenticated,
                ),
            ] {
                let requests = [
                    http.get(format!("{base}/flight_recorder?wsid={workspace}")),
                    http.get(format!(
                        "{base}/events?wsid={workspace}&trace_id={owner_session}"
                    )),
                    http.post(runtime_chat_endpoint(&base, workspace))
                        .json(&runtime_chat_body(denied_session, Uuid::now_v7(), None)),
                ];
                for request in requests {
                    let response = request
                        .header("x-hsk-session-token", token)
                        .header("x-hsk-channel-binding-token", &binding)
                        .send()
                        .await?;
                    assert_eq!(response.status(), expected.0, "{label}");
                    assert_eq!(response.json::<Value>().await?, expected.1, "{label}");
                }
            }
            assert_eq!(runtime_chat_counts(&state, denied_session).await?, (0, 0));
            server.abort();
            Ok(())
        })
        .await
    }

    /// Missing or forged session binding => 401 on EVERY route in the group, with zero durable
    /// residue and one exact redacted deny audit per attempt.
    #[tokio::test]
    async fn flight_recorder_routes_reject_unauthenticated_callers_with_zero_residue(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (token, _binding) = install_native_binding()?;
            let session_token =
                crate::api::authority::test_session_for_binding(&state, &token).await?;
            let before_fr = native_editor_fr_row_count(&state).await?;
            let before_ledger = native_editor_ledger_row_count(&state).await?;
            let (base, http, server) = serve_test_router(routes(state.clone())).await;

            let envelope =
                serde_json::to_value(native_editor_envelope(&Uuid::now_v7().to_string()))?;
            let chat = runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None);

            for (label, response) in [
                (
                    "GET /flight_recorder without binding",
                    http.get(format!("{base}/flight_recorder?wsid={TEST_WORKSPACE_ID}"))
                        .send()
                        .await?,
                ),
                (
                    "GET /events without binding",
                    http.get(format!("{base}/events?wsid={TEST_WORKSPACE_ID}"))
                        .send()
                        .await?,
                ),
                (
                    "GET /flight_recorder with a forged token",
                    http.get(format!("{base}/flight_recorder?wsid={TEST_WORKSPACE_ID}"))
                        .header("x-hsk-session-token", "b".repeat(64))
                        .send()
                        .await?,
                ),
                (
                    "POST native_editor_event without binding",
                    http.post(native_editor_endpoint(&base, TEST_WORKSPACE_ID))
                        .json(&envelope)
                        .send()
                        .await?,
                ),
                (
                    "POST native_editor_event with a forged token",
                    http.post(native_editor_endpoint(&base, TEST_WORKSPACE_ID))
                        .header("x-hsk-session-token", "c".repeat(64))
                        .json(&envelope)
                        .send()
                        .await?,
                ),
                (
                    "POST runtime_chat_event without binding",
                    http.post(runtime_chat_endpoint(&base, TEST_WORKSPACE_ID))
                        .json(&chat)
                        .send()
                        .await?,
                ),
            ] {
                assert_eq!(
                    response.status(),
                    StatusCode::UNAUTHORIZED,
                    "{label} has no valid authentication and must use the uniform 401 denial"
                );
                let body: Value = response.json().await?;
                assert_eq!(body["error"], "HSK-401-FR-SESSION", "{label} error code");
            }

            assert_eq!(
                native_editor_fr_row_count(&state).await?,
                before_fr,
                "unauthenticated calls must leave no native-editor FR row"
            );
            assert_eq!(
                native_editor_ledger_row_count(&state).await?,
                before_ledger,
                "unauthenticated calls must leave no EventLedger receipt"
            );

            // Every denial is attributable and redacted.
            for capability_id in [
                FR_READ_CAPABILITY,
                FR_INGEST_NATIVE_EDITOR_CAPABILITY,
                FR_INGEST_RUNTIME_CHAT_CAPABILITY,
            ] {
                let denies = capability_decisions(&state, capability_id, "deny").await?;
                assert!(!denies.is_empty(), "{capability_id} denial must be audited");
                for deny in &denies {
                    let payload = deny.payload.as_object().expect("audit payload object");
                    assert_eq!(
                        payload.len(),
                        4,
                        "the capability audit must carry exactly the redacted contract keys"
                    );
                    assert_eq!(payload["capability_id"], capability_id);
                    assert_eq!(payload["decision_outcome"], "deny");
                    assert_eq!(payload["actor_id"], "unauthenticated-native-client");
                    let rendered = serde_json::to_string(&deny.payload)?;
                    assert!(
                        !rendered.contains(&token) && !rendered.contains("body_sha256"),
                        "the audit must never carry the session token or request body"
                    );
                }
            }
            server.abort();
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn mt109_every_flight_recorder_route_uses_persisted_credentials_and_full_denial_matrix(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (state, store) = setup_state()
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
        let data_dir = store.data_dir.clone();
        let mut server_task = None;
        let body = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (binding_token, _binding) = install_native_binding()?;
            let capabilities = mt109_recorder_capabilities();
            let owner = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-owner",
                "recorder-matrix-space-a",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let resource = mt109_register_recorder_resource(&state, &owner, TEST_WORKSPACE_ID)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            mt109_grant_recorder_resource(&state, &owner, &resource, Mt109RecorderGrantMode::Full)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            // A real existing selector with no grant is used for path/query-forgery checks.
            mt109_register_recorder_resource(&state, &owner, OTHER_TEST_WORKSPACE_ID)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let app = crate::api::authority::routes(state.clone()).merge(routes(state.clone()));
            let (base, http, server) = serve_test_router(app).await;
            server_task = Some(server);
            let (session_token, session_id) =
                mt109_exchange_recorder_session(&state, &base, &http, &owner, &binding_token)
                    .await
                    .map_err(|error| {
                        format!("MT109 mounted FR {}:{}: {error}", file!(), line!())
                    })?;

            for alias in ["flight_recorder", "events"] {
                let response = http
                    .get(format!("{base}/{alias}?wsid={TEST_WORKSPACE_ID}"))
                    .header("x-hsk-session-token", &session_token)
                    .header("x-hsk-channel-binding-token", &binding_token)
                    .send()
                    .await
                    .map_err(|error| {
                        format!("MT109 mounted FR {}:{}: {error}", file!(), line!())
                    })?;
                assert_eq!(response.status(), StatusCode::OK, "authorized {alias}");
            }
            let mut native_body =
                serde_json::to_value(native_editor_envelope(&Uuid::now_v7().to_string()))?;
            native_body["actor_id"] = Value::Null;
            native_body["actor_kind"] = Value::Null;
            native_body["workspace_id"] = Value::Null;
            let native_rows_before_workspace_denial = native_editor_fr_row_count(&state).await?;
            let ledger_rows_before_workspace_denial =
                native_editor_ledger_row_count(&state).await?;
            let response = http
                .post(native_editor_endpoint(&base, TEST_WORKSPACE_ID))
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &binding_token)
                .json(&native_body)
                .send()
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "recorder grant alone cannot read the workspace"
            );
            assert_eq!(
                response.json::<Value>().await?,
                json!({"error": "HSK-403-FR-WORKSPACE"})
            );
            assert_eq!(
                native_editor_fr_row_count(&state).await?,
                native_rows_before_workspace_denial,
                "workspace-denied ingestion wrote a native FR row"
            );
            assert_eq!(
                native_editor_ledger_row_count(&state).await?,
                ledger_rows_before_workspace_denial,
                "workspace-denied ingestion wrote a ledger receipt"
            );
            let workspace_resource = state
                .surreal
                .register_workspace_resource(&owner.identity, TEST_WORKSPACE_ID)
                .await?;
            state
                .surreal
                .grant_resource(
                    &owner.identity.account_id,
                    &owner.identity.access_space_id,
                    crate::storage::surreal::resource_authority::ResourceGrantSpec {
                        principal_id: owner.identity.principal_id.clone(),
                        resource_id: workspace_resource.resource_id,
                        actions: vec![
                            crate::storage::surreal::resource_authority::ResourceAction::Read,
                        ],
                        capability_ids: vec![FR_READ_CAPABILITY.to_owned()],
                        expires_at: None,
                        delegation_chain: Vec::new(),
                    },
                )
                .await?;
            let response = http
                .post(native_editor_endpoint(&base, TEST_WORKSPACE_ID))
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &binding_token)
                .json(&native_body)
                .send()
                .await?;
            let status = response.status();
            let response_body = response.json::<Value>().await?;
            assert_eq!(
                status,
                StatusCode::OK,
                "authorized native ingest: {response_body}"
            );
            let response = http
                .post(runtime_chat_endpoint(&base, TEST_WORKSPACE_ID))
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &binding_token)
                .json(&runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None))
                .send()
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "authorized runtime ingest"
            );

            let revocation_decision = state
            .surreal
            .authorize_protected_resource(
                crate::storage::surreal::resource_authority::AuthorizationRequest {
                    session_token: session_token.clone(),
                    channel_binding_hash: Some(hex::encode(Sha256::digest(
                        binding_token.as_bytes(),
                    ))),
                    capability_id: FR_READ_CAPABILITY.to_owned(),
                    resource_kind:
                        crate::storage::surreal::resource_authority::ResourceKind::FlightRecorder,
                    external_resource_id: TEST_WORKSPACE_ID.to_owned(),
                    action: crate::storage::surreal::resource_authority::ResourceAction::Read,
                },
            )
            .await.map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            assert_eq!(revocation_decision.session_id, session_id);
            state
                .surreal
                .revoke_session(&revocation_decision.session_id)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let native_rows_before_denials = native_editor_fr_row_count(&state)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let ledger_rows_before_denials = native_editor_ledger_row_count(&state)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let requests = vec![
                http.get(format!("{base}/flight_recorder?wsid={TEST_WORKSPACE_ID}")),
                http.get(format!("{base}/events?wsid={TEST_WORKSPACE_ID}")),
                http.post(runtime_chat_endpoint(&base, TEST_WORKSPACE_ID))
                    .json(&runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None)),
                http.post(native_editor_endpoint(&base, TEST_WORKSPACE_ID))
                    .json(&serde_json::to_value(native_editor_envelope(
                        &Uuid::now_v7().to_string(),
                    ))?),
            ];
            for request in requests {
                let response = request
                    .header("x-hsk-session-token", &session_token)
                    .header("x-hsk-channel-binding-token", &binding_token)
                    .send()
                    .await
                    .map_err(|error| {
                        format!("MT109 mounted FR {}:{}: {error}", file!(), line!())
                    })?;
                // A revoked session is no longer valid authentication: uniform 401 (MT-111 AC-111-2).
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
                assert_eq!(
                    response.json::<Value>().await.map_err(|error| format!(
                        "MT109 mounted FR {}:{}: {error}",
                        file!(),
                        line!()
                    ))?,
                    json!({"error": "HSK-401-FR-SESSION"})
                );
            }

            let member = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-member",
                "recorder-matrix-space-a",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            assert_eq!(member.identity.account_id, owner.identity.account_id);
            assert_eq!(
                member.identity.access_space_id,
                owner.identity.access_space_id
            );
            let wrong_space = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-space-member",
                "recorder-matrix-space-b",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            assert_eq!(wrong_space.identity.account_id, owner.identity.account_id);
            assert_ne!(
                wrong_space.identity.access_space_id,
                owner.identity.access_space_id
            );
            let foreign_account = mt109_recorder_principal(
                &state,
                "recorder-matrix-foreign-account",
                "recorder-matrix-foreign-principal",
                "recorder-matrix-foreign-space",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let no_capability = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-no-capability",
                "recorder-matrix-space-a",
                &[],
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            mt109_grant_recorder_resource(
                &state,
                &no_capability,
                &resource,
                Mt109RecorderGrantMode::Full,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let wrong_action = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-wrong-action",
                "recorder-matrix-space-a",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            mt109_grant_recorder_resource(
                &state,
                &wrong_action,
                &resource,
                Mt109RecorderGrantMode::WrongAction,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let wrong_capability = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-wrong-capability",
                "recorder-matrix-space-a",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            mt109_grant_recorder_resource(
                &state,
                &wrong_capability,
                &resource,
                Mt109RecorderGrantMode::WrongCapability,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let bad_delegation = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-bad-delegation",
                "recorder-matrix-space-a",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            mt109_grant_recorder_resource(
                &state,
                &bad_delegation,
                &resource,
                Mt109RecorderGrantMode::MismatchedDelegation,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let revoked_grant = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-revoked-grant",
                "recorder-matrix-space-a",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let revoked_grant_id = mt109_grant_recorder_resource(
                &state,
                &revoked_grant,
                &resource,
                Mt109RecorderGrantMode::Full,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let stale_space = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-stale-space",
                "recorder-matrix-space-a",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            mt109_grant_recorder_resource(
                &state,
                &stale_space,
                &resource,
                Mt109RecorderGrantMode::Full,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let selector_principal = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-selector",
                "recorder-matrix-space-a",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            mt109_grant_recorder_resource(
                &state,
                &selector_principal,
                &resource,
                Mt109RecorderGrantMode::Full,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;

            let mut denied_sessions = Vec::new();
            for (label, principal) in [
                ("capability-without-grant/same-account-member", &member),
                ("wrong-access-space", &wrong_space),
                ("cross-account", &foreign_account),
                ("grant-without-capability", &no_capability),
                ("wrong-action", &wrong_action),
                ("wrong-capability", &wrong_capability),
                ("mismatched-delegation", &bad_delegation),
            ] {
                let (token, _) = mt109_exchange_recorder_session(
                    &state,
                    &base,
                    &http,
                    principal,
                    &binding_token,
                )
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
                denied_sessions.push((label, token, TEST_WORKSPACE_ID.to_owned()));
            }
            let (revoked_grant_token, _) = mt109_exchange_recorder_session(
                &state,
                &base,
                &http,
                &revoked_grant,
                &binding_token,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            state
                .surreal
                .revoke_grant(&revoked_grant_id)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            denied_sessions.push((
                "revoked-grant",
                revoked_grant_token,
                TEST_WORKSPACE_ID.to_owned(),
            ));
            let (stale_token, stale_session_id) =
                mt109_exchange_recorder_session(&state, &base, &http, &stale_space, &binding_token)
                    .await
                    .map_err(|error| {
                        format!("MT109 mounted FR {}:{}: {error}", file!(), line!())
                    })?;
            let switched = mt109_recorder_principal(
                &state,
                "recorder-matrix-account",
                "recorder-matrix-stale-space",
                "recorder-matrix-space-b",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            state
                .surreal
                .switch_session_access_space(&stale_session_id, &switched.identity.access_space_id)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            denied_sessions.push((
                "stale-post-space-switch",
                stale_token,
                TEST_WORKSPACE_ID.to_owned(),
            ));
            let (selector_token, _) = mt109_exchange_recorder_session(
                &state,
                &base,
                &http,
                &selector_principal,
                &binding_token,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            denied_sessions.push((
                "forged-existing-selector",
                selector_token,
                OTHER_TEST_WORKSPACE_ID.to_owned(),
            ));

            const DISABLED_WORKSPACE: &str = "WS-MT109-DISABLED";
            ensure_test_workspace(&state, DISABLED_WORKSPACE)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let disabled = mt109_recorder_principal(
                &state,
                "recorder-matrix-disabled-account",
                "recorder-matrix-disabled-principal",
                "recorder-matrix-disabled-space",
                &capabilities,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let disabled_resource =
                mt109_register_recorder_resource(&state, &disabled, DISABLED_WORKSPACE)
                    .await
                    .map_err(|error| {
                        format!("MT109 mounted FR {}:{}: {error}", file!(), line!())
                    })?;
            mt109_grant_recorder_resource(
                &state,
                &disabled,
                &disabled_resource,
                Mt109RecorderGrantMode::Full,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            let (disabled_token, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &disabled, &binding_token)
                    .await
                    .map_err(|error| {
                        format!("MT109 mounted FR {}:{}: {error}", file!(), line!())
                    })?;
            state
                .surreal
                .disable_account(&disabled.identity.account_id)
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            denied_sessions.push((
                "disabled-account",
                disabled_token,
                DISABLED_WORKSPACE.to_owned(),
            ));

            let binding_hash = hex::encode(Sha256::digest(binding_token.as_bytes()));
            let expired = state
                .surreal
                .provision_principal(
                    "recorder-matrix-account",
                    "recorder-matrix-expired",
                    "human_account",
                    TEST_ACTOR_ID,
                    "Operator",
                    &capabilities,
                    "recorder-matrix-space-a",
                    Some(&binding_hash),
                    std::time::Duration::from_millis(1),
                )
                .await
                .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            mt109_grant_recorder_resource(
                &state,
                &expired,
                &resource,
                Mt109RecorderGrantMode::Full,
            )
            .await
            .map_err(|error| format!("MT109 mounted FR {}:{}: {error}", file!(), line!()))?;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            denied_sessions.push((
                "expired-session",
                expired.session.token,
                TEST_WORKSPACE_ID.to_owned(),
            ));
            denied_sessions.push((
                "forged-session",
                "f".repeat(64),
                TEST_WORKSPACE_ID.to_owned(),
            ));

            for (label, token, workspace) in denied_sessions {
                let requests = vec![
                    http.get(format!("{base}/flight_recorder?wsid={workspace}")),
                    http.get(format!(
                        "{base}/events?wsid={workspace}&event_id={}",
                        Uuid::now_v7()
                    )),
                    http.post(runtime_chat_endpoint(&base, &workspace))
                        .json(&runtime_chat_body(
                            Uuid::now_v7(),
                            Uuid::now_v7(),
                            Some(OTHER_TEST_WORKSPACE_ID),
                        )),
                    http.post(native_editor_endpoint(&base, &workspace)).json(
                        &serde_json::to_value(native_editor_envelope_in(
                            OTHER_TEST_WORKSPACE_ID,
                            &Uuid::now_v7().to_string(),
                        ))?,
                    ),
                ];
                for request in requests {
                    let response = request
                        .header("x-hsk-session-token", &token)
                        .header("x-hsk-channel-binding-token", &binding_token)
                        .send()
                        .await
                        .map_err(|error| {
                            format!("MT109 mounted FR {}:{}: {error}", file!(), line!())
                        })?;
                    // MT-111 AC-111-2: sessions that fail authentication (disabled account, expired,
                    // forged) are a uniform 401; authenticated-but-denied sessions stay the constant 403.
                    let (expected_status, expected_body) = if matches!(
                        label,
                        "disabled-account" | "expired-session" | "forged-session"
                    ) {
                        (
                            StatusCode::UNAUTHORIZED,
                            json!({"error": "HSK-401-FR-SESSION"}),
                        )
                    } else {
                        (
                            StatusCode::FORBIDDEN,
                            json!({"error": "HSK-403-PROTECTED-RESOURCE"}),
                        )
                    };
                    assert_eq!(response.status(), expected_status, "{label}");
                    assert_eq!(
                        response.json::<Value>().await.map_err(|error| format!(
                            "MT109 mounted FR {}:{}: {error}",
                            file!(),
                            line!()
                        ))?,
                        expected_body,
                        "{label} denial shape"
                    );
                }
            }
            assert_eq!(
                native_editor_fr_row_count(&state)
                    .await
                    .map_err(|error| format!(
                        "MT109 mounted FR {}:{}: {error}",
                        file!(),
                        line!()
                    ))?,
                native_rows_before_denials,
                "all denied route classes leave zero native-editor residue"
            );
            assert_eq!(
                native_editor_ledger_row_count(&state)
                    .await
                    .map_err(|error| format!(
                        "MT109 mounted FR {}:{}: {error}",
                        file!(),
                        line!()
                    ))?,
                ledger_rows_before_denials,
                "all denied route classes leave zero EventLedger residue"
            );
            Ok::<(), Box<dyn std::error::Error>>(())
        }))
        .await;
        if let Some(server) = server_task {
            server.abort();
            let _ = server.await;
        }
        drop(state);
        let body = match body {
            Ok(result) => result,
            Err(payload) => Err(std::io::Error::other(format!(
                "mounted FR body panicked: {}",
                payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("non-string panic")
            ))
            .into()),
        };
        let cleanup = store.close_and_remove().await;
        match (body, cleanup) {
            (Ok(()), Ok(())) => {
                assert!(
                    !data_dir.try_exists()?,
                    "mounted FR store survived cleanup: {}",
                    data_dir.display()
                );
                Ok(())
            }
            (Err(error), Ok(())) => Err(error),
            (Ok(()), Err(error)) => Err(error.into()),
            (Err(body), Err(cleanup)) => Err(std::io::Error::other(format!(
                "mounted FR body failed: {body}; cleanup also failed: {cleanup}"
            ))
            .into()),
        }
    }

    /// A VALID authenticated context that lacks the required capability => 403 with zero residue
    /// and an exact deny audit. `fr.read.global` is granted to no shipped profile, so an
    /// authenticated caller that omits `?wsid=` cannot enumerate across workspaces.
    #[tokio::test]
    async fn recorder_read_without_scope_is_denied_for_lack_of_global_capability(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (token, _binding) = install_native_binding()?;
            let session_token =
                crate::api::authority::test_session_for_binding(&state, &token).await?;
            let before_fr = native_editor_fr_row_count(&state).await?;
            let (base, http, server) = serve_test_router(routes(state.clone())).await;

            for url in [
                format!("{base}/flight_recorder"),
                format!("{base}/events"),
                // A blank scope must not read as "all workspaces".
                format!("{base}/flight_recorder?wsid="),
            ] {
                let response = http
                    .get(&url)
                    .header("x-hsk-session-token", &session_token)
                    .header("x-hsk-channel-binding-token", &token)
                    .send()
                    .await?;
                assert_eq!(
                    response.status(),
                    StatusCode::FORBIDDEN,
                    "unscoped recorder enumeration must be 403 at {url}"
                );
                let body: Value = response.json().await?;
                assert_eq!(body["error"], "HSK-403-PROTECTED-RESOURCE");
            }

            let denies = capability_decisions(&state, FR_READ_CAPABILITY, "deny").await?;
            assert_eq!(
                denies.len(),
                3,
                "one exact deny audit per unscoped read attempt"
            );
            for deny in &denies {
                assert_eq!(deny.payload["actor_id"], "unauthenticated-native-client");
                assert_eq!(deny.capability_id.as_deref(), Some(FR_READ_CAPABILITY));
            }
            assert_eq!(
                native_editor_fr_row_count(&state).await?,
                before_fr,
                "a denied read must not mutate recorder state"
            );
            server.abort();
            Ok(())
        })
        .await
    }

    /// A spoofed actor or a body workspace that disagrees with the authenticated path is rejected
    /// BEFORE any durable write; a clean envelope is accepted with server-derived attribution.
    #[tokio::test]
    async fn native_editor_ingest_rejects_spoofed_identity_and_derives_attribution(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (token, _binding) = install_native_binding()?;
            let session_token =
                crate::api::authority::test_session_for_binding(&state, &token).await?;
            let actor_id = authenticated_actor_id(&token);
            assert_eq!(actor_id, "local_operator");
            let before_fr = native_editor_fr_row_count(&state).await?;
            let before_ledger = native_editor_ledger_row_count(&state).await?;
            let (base, http, server) = serve_test_router(routes(state.clone())).await;
            let endpoint = native_editor_endpoint(&base, TEST_WORKSPACE_ID);

            let mut spoofed_actor =
                serde_json::to_value(native_editor_envelope(&Uuid::now_v7().to_string()))?;
            spoofed_actor["actor_id"] = json!("operator-i-am-not");
            let response = http
                .post(&endpoint)
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&spoofed_actor)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "spoofed actor_id");
            assert_eq!(
                response.json::<Value>().await?["error"],
                "HSK-403-FR-ACTOR-SPOOF"
            );

            let mut spoofed_kind =
                serde_json::to_value(native_editor_envelope(&Uuid::now_v7().to_string()))?;
            spoofed_kind["actor_id"] = json!(actor_id);
            spoofed_kind["actor_kind"] = json!("system");
            let response = http
                .post(&endpoint)
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&spoofed_kind)
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "spoofed actor_kind"
            );

            let mut spoofed_workspace =
                serde_json::to_value(native_editor_envelope(&Uuid::now_v7().to_string()))?;
            spoofed_workspace["actor_id"] = json!(actor_id);
            spoofed_workspace["workspace_id"] = json!(OTHER_TEST_WORKSPACE_ID);
            let response = http
                .post(&endpoint)
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&spoofed_workspace)
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "body workspace must not contradict the authenticated path"
            );
            assert_eq!(
                response.json::<Value>().await?["error"],
                "HSK-403-FR-WORKSPACE"
            );

            assert_eq!(
                native_editor_fr_row_count(&state).await?,
                before_fr,
                "spoof attempts must leave no native-editor FR row"
            );
            assert_eq!(
                native_editor_ledger_row_count(&state).await?,
                before_ledger,
                "spoof attempts must leave no EventLedger receipt"
            );

            // A clean envelope that names NO identity at all is accepted, and the server fills it.
            let client_event_id = Uuid::now_v7();
            let mut clean =
                serde_json::to_value(native_editor_envelope(&client_event_id.to_string()))?;
            clean["actor_id"] = Value::Null;
            clean["actor_kind"] = Value::Null;
            clean["workspace_id"] = Value::Null;
            let response = http
                .post(&endpoint)
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&clean)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let ack: Value = response.json().await?;
            let durable = workspace_scoped_fr_event_id(TEST_WORKSPACE_ID, client_event_id);
            assert_eq!(ack["fr_event_id"], durable.to_string());
            assert_eq!(ack["actor_id"], actor_id);
            assert_eq!(ack["workspace_id"], TEST_WORKSPACE_ID);

            let stored = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter {
                    event_id: Some(durable),
                    ..Default::default()
                })
                .await?;
            assert_eq!(stored.len(), 1);
            assert_eq!(
                stored[0].actor_id, actor_id,
                "server-derived FR attribution"
            );
            assert!(stored[0].wsids.contains(&TEST_WORKSPACE_ID.to_string()));

            let ledger_actor = native_editor_ledger_events(&state, durable.to_string())
                .await?
                .into_iter()
                .find(|row| row.event_type == KernelEventType::FlightRecorderMirrorRecorded)
                .expect("completion receipt")
                .actor
                .actor_id()
                .to_owned();
            assert_eq!(
                ledger_actor, actor_id,
                "the durable EventLedger attribution is server-derived"
            );

            let allows =
                capability_decisions(&state, FR_INGEST_NATIVE_EDITOR_CAPABILITY, "allow").await?;
            assert!(!allows.is_empty(), "accepted ingest must be audited");
            for allow in &allows {
                assert_eq!(allow.payload["actor_id"], actor_id);
                assert_eq!(
                    allow.payload.as_object().expect("audit object").len(),
                    4,
                    "redacted audit contract"
                );
            }
            server.abort();
            Ok(())
        })
        .await
    }

    /// Idempotency and conflict ownership are partitioned per authenticated workspace: one
    /// workspace cannot pre-seed another workspace's `event_id`, turn its retry into a conflict,
    /// read its row, or reconcile its receipt.
    #[tokio::test]
    async fn cross_workspace_event_id_preemption_cannot_conflict_or_leak(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (token, _binding) = install_native_binding()?;
            let session_token =
                crate::api::authority::test_session_for_binding(&state, &token).await?;
            let (base, http, server) = serve_test_router(routes(state.clone())).await;

            // The attacker pre-seeds a client event id inside the workspace it DOES hold.
            let contested = Uuid::now_v7();
            let mut attacker = serde_json::to_value(native_editor_envelope_in(
                OTHER_TEST_WORKSPACE_ID,
                &contested.to_string(),
            ))?;
            attacker["pane_id"] = json!("attacker-pane");
            attacker["actor_id"] = Value::Null;
            let response = http
                .post(native_editor_endpoint(&base, OTHER_TEST_WORKSPACE_ID))
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&attacker)
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "attacker's own workspace"
            );

            // The victim workspace submits the SAME client id with different content. Before the
            // partition this was a 409 that denied the victim its own event.
            let mut victim = serde_json::to_value(native_editor_envelope_in(
                TEST_WORKSPACE_ID,
                &contested.to_string(),
            ))?;
            victim["pane_id"] = json!("victim-pane");
            victim["actor_id"] = Value::Null;
            let response = http
                .post(native_editor_endpoint(&base, TEST_WORKSPACE_ID))
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&victim)
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "a foreign workspace must not be able to convert this into a conflict"
            );
            let victim_ack: Value = response.json().await?;
            assert_eq!(victim_ack["idempotent"], false);

            let attacker_durable = workspace_scoped_fr_event_id(OTHER_TEST_WORKSPACE_ID, contested);
            let victim_durable = workspace_scoped_fr_event_id(TEST_WORKSPACE_ID, contested);
            assert_ne!(attacker_durable, victim_durable);
            assert_eq!(victim_ack["fr_event_id"], victim_durable.to_string());

            // Two disjoint aggregates, two disjoint pending/completion state machines.
            for (workspace_id, durable) in [
                (OTHER_TEST_WORKSPACE_ID, attacker_durable),
                (TEST_WORKSPACE_ID, victim_durable),
            ] {
                let receipts = native_editor_ledger_events(&state, durable.to_string())
                    .await?
                    .len();
                assert_eq!(
                    receipts, 2,
                    "{workspace_id} owns its own pending+completion"
                );
            }

            // A scoped read cannot reach the other workspace's row, even by naming its exact id.
            let leaked = http
                .get(format!(
                    "{base}/flight_recorder?wsid={TEST_WORKSPACE_ID}&event_id={attacker_durable}"
                ))
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .send()
                .await?;
            assert_eq!(leaked.status(), StatusCode::OK);
            let rows: Vec<FlightEvent> = leaked.json().await?;
            assert!(
            rows.is_empty(),
            "a cross-workspace event id must return an empty list, not the row and not an error"
        );

            // The scoped read returns exactly the caller's own row.
            let own = http
                .get(format!(
                    "{base}/flight_recorder?wsid={TEST_WORKSPACE_ID}&event_id={victim_durable}"
                ))
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .send()
                .await?;
            let rows: Vec<FlightEvent> = own.json().await?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].payload["pane_id"], "victim-pane");
            server.abort();
            Ok(())
        })
        .await
    }

    /// Query filters cannot widen the authenticated workspace scope, and both GET aliases behave
    /// identically.
    #[tokio::test]
    async fn recorder_read_scope_cannot_be_widened_by_query_filters(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (token, _binding) = install_native_binding()?;
            let session_token =
                crate::api::authority::test_session_for_binding(&state, &token).await?;
            let actor_id = authenticated_actor_id(&token);
            let (base, http, server) = serve_test_router(routes(state.clone())).await;

            for workspace_id in [TEST_WORKSPACE_ID, OTHER_TEST_WORKSPACE_ID] {
                let mut body = serde_json::to_value(native_editor_envelope_in(
                    workspace_id,
                    &Uuid::now_v7().to_string(),
                ))?;
                body["actor_id"] = Value::Null;
                let response = http
                    .post(native_editor_endpoint(&base, workspace_id))
                    .header("x-hsk-session-token", &session_token)
                    .header("x-hsk-channel-binding-token", &token)
                    .json(&body)
                    .send()
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
            }

            for alias in ["flight_recorder", "events"] {
                // Both workspaces share one actor and one surface, so neither filter may widen scope.
                for query in [
                    format!("wsid={TEST_WORKSPACE_ID}"),
                    format!("wsid={TEST_WORKSPACE_ID}&actor_id={actor_id}"),
                    format!("wsid={TEST_WORKSPACE_ID}&surface=pane-rich&event_type=system"),
                    format!("wsid={TEST_WORKSPACE_ID}&actor=human"),
                ] {
                    let response = http
                        .get(format!("{base}/{alias}?{query}"))
                        .header("x-hsk-session-token", &session_token)
                        .header("x-hsk-channel-binding-token", &token)
                        .send()
                        .await?;
                    assert_eq!(response.status(), StatusCode::OK, "{alias}?{query}");
                    let rows: Vec<FlightEvent> = response.json().await?;
                    assert!(
                        rows.iter()
                            .all(|row| row.wsids.contains(&TEST_WORKSPACE_ID.to_string())),
                        "{alias}?{query} leaked a row outside the authenticated workspace"
                    );
                    assert!(
                        rows.iter()
                            .all(|row| !row.wsids.contains(&OTHER_TEST_WORKSPACE_ID.to_string())),
                        "{alias}?{query} leaked the other workspace"
                    );
                }
            }
            server.abort();
            Ok(())
        })
        .await
    }

    /// Runtime-chat ingestion shares the same boundary: capability, authenticated path workspace,
    /// and a body `wsid` that may only confirm it.
    #[tokio::test]
    async fn runtime_chat_ingest_is_capability_gated_and_workspace_bound(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (token, _binding) = install_native_binding()?;
            let session_token =
                crate::api::authority::test_session_for_binding(&state, &token).await?;
            let (base, http, server) = serve_test_router(routes(state.clone())).await;
            let endpoint = runtime_chat_endpoint(&base, TEST_WORKSPACE_ID);

            let mismatched = runtime_chat_body(
                Uuid::now_v7(),
                Uuid::now_v7(),
                Some(OTHER_TEST_WORKSPACE_ID),
            );
            let response = http
                .post(&endpoint)
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&mismatched)
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "a runtime-chat body wsid must not contradict the authenticated path"
            );

            let unknown_workspace = runtime_chat_endpoint(&base, "WS-DOES-NOT-EXIST");
            let response = http
                .post(&unknown_workspace)
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);

            let session_id = Uuid::now_v7();
            let response = http
                .post(&endpoint)
                .header("x-hsk-session-token", &session_token)
                .header("x-hsk-channel-binding-token", &token)
                .json(&runtime_chat_body(session_id, Uuid::now_v7(), None))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::OK);

            let rows = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter {
                    trace_id: Some(session_id),
                    ..Default::default()
                })
                .await?;
            assert_eq!(rows.len(), 1);
            assert!(
                rows[0].wsids.contains(&TEST_WORKSPACE_ID.to_string()),
                "runtime-chat workspace attribution is taken from the authenticated path"
            );
            assert_eq!(
                rows[0].payload["wsid"], TEST_WORKSPACE_ID,
                "the stored envelope carries the server-derived workspace"
            );
            server.abort();
            Ok(())
        })
        .await
    }

    /// The fixture authority of [`test_recorder_authority`] with another principal, session or
    /// access space. `2`, `3` and `4` are the values of the fixture itself.
    fn recorder_authority_as(principal: u128, session: u128, space: u128) -> RecorderAuthority {
        let mut attribution = fixture_attribution_json(TEST_WORKSPACE_ID);
        attribution["actor_principal_id"] = json!(Uuid::from_u128(principal));
        attribution["authenticated_session_id"] = json!(Uuid::from_u128(session));
        attribution["access_space_id"] = json!(Uuid::from_u128(space));
        RecorderAuthority {
            attribution: serde_json::from_value(attribution).expect("complete attribution"),
            ..test_recorder_authority(TEST_WORKSPACE_ID)
        }
    }

    async fn ingest_runtime_chat(state: &AppState, body: &Value) -> Result<Value, String> {
        let event = serde_json::from_value(body.clone()).map_err(|error| error.to_string())?;
        super::record_runtime_chat_event(
            State(state.clone()),
            Path(TEST_WORKSPACE_ID.to_owned()),
            Extension(test_recorder_authority(TEST_WORKSPACE_ID)),
            Json(event),
        )
        .await
        .map(|Json(answer)| answer)
        .map_err(|(status, body)| format!("runtime-chat ingest: {status} {}", body.0.error))
    }

    /// A runtime-chat row as ingestion by `authority` writes it.
    fn runtime_chat_row(authority: &RecorderAuthority, body: &Value) -> FlightRecorderEvent {
        let mut event: RuntimeChatEventV0_1 =
            serde_json::from_value(body.clone()).expect("runtime-chat body");
        event.wsid = Some(TEST_WORKSPACE_ID.to_owned());
        runtime_chat_fr_event(&event, TEST_WORKSPACE_ID, authority)
            .unwrap_or_else(|(status, _)| panic!("runtime-chat row: {status}"))
    }

    /// (recorder rows, durable receipts) of the runtime-chat session `session_id`.
    async fn runtime_chat_counts(
        state: &AppState,
        session_id: Uuid,
    ) -> Result<(usize, usize), Box<dyn std::error::Error>> {
        let rows = state
            .flight_recorder
            .list_events(crate::flight_recorder::EventFilter {
                trace_id: Some(session_id),
                ..Default::default()
            })
            .await?;
        let mut receipts = 0;
        for row in &rows {
            receipts += state
                .storage
                .list_kernel_events_for_aggregate("runtime_chat_event", &row.event_id.to_string())
                .await?
                .len();
        }
        Ok((rows.len(), receipts))
    }

    async fn recorder_ids_read_by(
        state: &AppState,
        authority: RecorderAuthority,
    ) -> Result<Vec<String>, String> {
        super::list_events(
            State(state.clone()),
            Extension(authority),
            Query(EventFilter {
                wsid: Some(TEST_WORKSPACE_ID.to_owned()),
                ..Default::default()
            }),
        )
        .await
        .map(|Json(events)| events.into_iter().map(|event| event.event_id).collect())
        .map_err(|(status, body)| format!("recorder read: {status} {}", body.0.error))
    }

    /// The `event_id` of a chat event is the code of its kind. Every message must be recorded with
    /// its own receipt, and a repeat must be answered like the first request.
    #[tokio::test]
    async fn runtime_chat_records_every_message_and_answers_a_repeat_like_the_first(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let session_id = Uuid::now_v7();
            let first = runtime_chat_body(session_id, Uuid::now_v7(), None);
            let second = runtime_chat_body(session_id, Uuid::now_v7(), None);
            let mut later = first.clone();
            later["ts_utc"] = json!("2026-07-02T04:08:06Z");

            let first_answer = ingest_runtime_chat(&state, &first).await?;
            let second_answer = ingest_runtime_chat(&state, &second).await?;
            let later_answer = ingest_runtime_chat(&state, &later).await?;
            for key in ["fr_event_id", "receipt_event_id"] {
                assert_ne!(
                    first_answer[key], second_answer[key],
                    "{key} of two messages"
                );
                assert_ne!(
                    first_answer[key], later_answer[key],
                    "{key} at another time"
                );
            }
            assert_eq!(runtime_chat_counts(&state, session_id).await?, (3, 3));

            assert_eq!(ingest_runtime_chat(&state, &first).await?, first_answer);
            assert_eq!(ingest_runtime_chat(&state, &second).await?, second_answer);
            assert_eq!(runtime_chat_counts(&state, session_id).await?, (3, 3));
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn two_identical_runtime_chat_requests_at_once_leave_one_row_and_one_receipt(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let session_id = Uuid::now_v7();
            let body = runtime_chat_body(session_id, Uuid::now_v7(), None);
            let (left, right) = tokio::join!(
                ingest_runtime_chat(&state, &body),
                ingest_runtime_chat(&state, &body)
            );
            assert_eq!(left?, right?);
            assert_eq!(runtime_chat_counts(&state, session_id).await?, (1, 1));
            Ok(())
        })
        .await
    }

    /// A crash between the recorder row and the receipt leaves the row alone; the repeat adds the
    /// receipt that is missing.
    #[tokio::test]
    async fn repeated_runtime_chat_request_adds_a_missing_receipt(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let session_id = Uuid::now_v7();
            let body = runtime_chat_body(session_id, Uuid::now_v7(), None);
            let row = runtime_chat_row(&test_recorder_authority(TEST_WORKSPACE_ID), &body);
            let row_id = row.event_id.to_string();
            state.flight_recorder.record_event(row).await?;
            assert_eq!(runtime_chat_counts(&state, session_id).await?, (1, 0));

            let answer = ingest_runtime_chat(&state, &body).await?;
            assert_eq!(answer["fr_event_id"], row_id);
            assert_eq!(runtime_chat_counts(&state, session_id).await?, (1, 1));
            Ok(())
        })
        .await
    }

    /// The identity depends on who sent the event and on its content, and on nothing else.
    #[test]
    fn runtime_chat_event_ids_are_stable_and_bound_to_the_sender() {
        let body = runtime_chat_body(Uuid::from_u128(7), Uuid::from_u128(8), None);
        let id = |authority: RecorderAuthority| runtime_chat_row(&authority, &body).event_id;
        let own = id(recorder_authority_as(2, 3, 4));
        assert_eq!(own, id(recorder_authority_as(2, 3, 4)));
        assert_ne!(own, id(recorder_authority_as(9, 3, 4)), "principal");
        assert_ne!(own, id(recorder_authority_as(2, 9, 4)), "session");
        assert_ne!(own, id(recorder_authority_as(2, 3, 9)), "access space");
        assert_eq!(own.get_version_num(), 8);
        assert_eq!(own.get_variant(), uuid::Variant::RFC4122);
    }

    /// A recorder that offers only the trait's general read, without its connection.
    struct RecorderWithoutConnection(Arc<SurrealFlightRecorder>);

    #[async_trait::async_trait]
    impl FlightRecorder for RecorderWithoutConnection {
        async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
            self.0.record_event(event).await
        }

        async fn enforce_retention(&self) -> Result<u64, RecorderError> {
            self.0.enforce_retention().await
        }

        async fn list_events(
            &self,
            filter: crate::flight_recorder::EventFilter,
        ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
            self.0.list_events(filter).await
        }
    }

    #[tokio::test]
    async fn recorder_read_is_limited_to_the_callers_principal_and_access_space(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let body = runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None);
            let recorder = Arc::new(SurrealFlightRecorder::new(state.surreal.clone(), 32)?);
            let mut ids = Vec::new();
            for authority in [
                recorder_authority_as(2, 3, 4),
                recorder_authority_as(9, 3, 4),
                recorder_authority_as(2, 3, 9),
            ] {
                let row = runtime_chat_row(&authority, &body);
                ids.push(row.event_id.to_string());
                recorder.record_event(row).await?;
            }
            // The caller's own row, but with one attribution field missing.
            let mut incomplete = runtime_chat_row(&recorder_authority_as(2, 3, 4), &body);
            incomplete.event_id = Uuid::now_v7();
            incomplete
                .payload
                .as_object_mut()
                .expect("payload object")
                .remove("authenticated_session_id");
            recorder.record_event(incomplete).await?;

            let with_connection = state_with_recorder(&state, recorder.clone());
            let without_connection = AppState {
                flight_recorder: Arc::new(RecorderWithoutConnection(recorder)),
                ..with_connection.clone()
            };
            for (label, state) in [
                ("with connection", with_connection),
                ("without connection", without_connection),
            ] {
                // Session 5 is a later login of the person who recorded in session 3.
                for (reader, expected) in [
                    (recorder_authority_as(2, 3, 4), &ids[0]),
                    (recorder_authority_as(2, 5, 4), &ids[0]),
                    (recorder_authority_as(9, 5, 4), &ids[1]),
                    (recorder_authority_as(2, 5, 9), &ids[2]),
                ] {
                    assert_eq!(
                        recorder_ids_read_by(&state, reader).await?,
                        std::slice::from_ref(expected),
                        "{label}"
                    );
                }
                assert!(recorder_ids_read_by(&state, recorder_authority_as(9, 5, 9))
                    .await?
                    .is_empty());
            }
            Ok(())
        })
        .await
    }

    /// The recorder returns 200 rows at most. Newer events of others must not take their places.
    #[tokio::test]
    async fn newer_events_of_others_do_not_hide_the_callers_own_event(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let body = runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None);
            let mut own = runtime_chat_row(&recorder_authority_as(2, 3, 4), &body);
            own.timestamp = Utc::now() - chrono::Duration::hours(1);
            let own_id = own.event_id.to_string();
            state.flight_recorder.record_event(own).await?;
            for other in [
                recorder_authority_as(9, 3, 4),
                recorder_authority_as(2, 3, 9),
            ] {
                for _ in 0..201 {
                    let body = runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None);
                    state
                        .flight_recorder
                        .record_event(runtime_chat_row(&other, &body))
                        .await?;
                }
            }
            assert_eq!(
                recorder_ids_read_by(&state, recorder_authority_as(2, 5, 4)).await?,
                [own_id]
            );
            Ok(())
        })
        .await
    }

    /// The same rules through the mounted routes, with real logins: two of one person, and one of
    /// another person of the same account and access space who holds the same recorder grant.
    #[tokio::test]
    async fn mounted_recorder_keeps_own_history_over_logins_and_hides_it_from_another_person(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (binding, _binding) = install_native_binding()?;
            let owner = crate::api::authority::test_principal_for_binding(&state, &binding).await?;
            let member = mt109_recorder_principal(
                &state,
                "installation-owner",
                "recorder-other-person",
                "installation-owner-default-space",
                &mt109_recorder_capabilities(),
            )
            .await?;
            assert_eq!(member.identity.account_id, owner.identity.account_id);
            assert_eq!(
                member.identity.access_space_id,
                owner.identity.access_space_id
            );
            let resource =
                mt109_register_recorder_resource(&state, &owner, TEST_WORKSPACE_ID).await?;
            mt109_grant_recorder_resource(&state, &member, &resource, Mt109RecorderGrantMode::Full)
                .await?;
            let app = crate::api::authority::routes(state.clone()).merge(routes(state.clone()));
            let (base, http, server) = serve_test_router(app).await;
            let (second_login, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &owner, &binding).await?;
            let (other_person, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &member, &binding).await?;

            let session_id = Uuid::now_v7();
            let first = runtime_chat_body(session_id, Uuid::now_v7(), None);
            let second = runtime_chat_body(session_id, Uuid::now_v7(), None);
            let mut answers = Vec::new();
            for body in [&first, &second, &first] {
                let response = http
                    .post(runtime_chat_endpoint(&base, TEST_WORKSPACE_ID))
                    .header("x-hsk-session-token", &owner.session.token)
                    .header("x-hsk-channel-binding-token", &binding)
                    .json(body)
                    .send()
                    .await?;
                let status = response.status();
                let answer: Value = response.json().await?;
                assert_eq!(status, StatusCode::OK, "{answer}");
                answers.push(answer);
            }
            assert_eq!(
                answers[0], answers[2],
                "an identical repeat gets the first answer"
            );
            assert_ne!(answers[0]["fr_event_id"], answers[1]["fr_event_id"]);
            assert_eq!(runtime_chat_counts(&state, session_id).await?, (2, 2));

            for (label, token, expected) in [
                ("first login", &owner.session.token, 2),
                ("second login", &second_login, 2),
                ("other person", &other_person, 0),
            ] {
                let response = http
                    .get(format!("{base}/flight_recorder?wsid={TEST_WORKSPACE_ID}"))
                    .header("x-hsk-session-token", token)
                    .header("x-hsk-channel-binding-token", &binding)
                    .send()
                    .await?;
                assert_eq!(response.status(), StatusCode::OK, "{label}");
                let events: Vec<Value> = response.json().await?;
                let read = events
                    .iter()
                    .filter(|event| event["trace_id"] == session_id.to_string())
                    .count();
                assert_eq!(read, expected, "{label}");
            }
            server.abort();
            Ok(())
        })
        .await
    }

    /// The recorder stores text in composed form. A repeat with decomposed characters must still be
    /// recognized as the stored event.
    #[tokio::test]
    async fn repeated_runtime_chat_request_with_decomposed_text_gets_the_first_answer(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            for field in ["job_id", "spec_id", "work_packet_id", "violation_clauses"] {
                let mut body = runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None);
                if field == "violation_clauses" {
                    body["event_id"] = json!("FR-EVT-RUNTIME-CHAT-102");
                    body["type"] = json!("runtime_chat_ans001_validation");
                    body["role"] = json!("assistant");
                    body["model_role"] = json!("frontend");
                    body["ans001_compliant"] = json!(false);
                    body["ans001_sha256"] = json!("a".repeat(64));
                }
                let mut answers = Vec::new();
                for text in ["cle\u{301}", "cle\u{301}", "cl\u{e9}"] {
                    body[field] = if field == "violation_clauses" {
                        json!([text])
                    } else {
                        json!(text)
                    };
                    answers.push(ingest_runtime_chat(&state, &body).await?);
                }
                assert_eq!(answers[1], answers[0], "{field}: an identical repeat");
                assert_eq!(answers[2], answers[0], "{field}: the same text, composed");
            }
            Ok(())
        })
        .await
    }

    fn memory_event(
        event_type: FlightRecorderEventType,
        workspace_id: &str,
        payload: Value,
    ) -> FlightRecorderEvent {
        FlightRecorderEvent::new(
            event_type,
            FlightRecorderActor::Human,
            Uuid::now_v7(),
            payload,
        )
        .with_actor_id(TEST_ACTOR_ID)
        .with_wsids(vec![workspace_id.to_owned()])
    }

    fn memory_proposed_event(workspace_id: &str, proposal_id: &str) -> FlightRecorderEvent {
        memory_event(
            FlightRecorderEventType::MemoryWriteProposed,
            workspace_id,
            json!({
                "type": "memory_write_proposed",
                "event_code": "FR-EVT-MEM-001",
                "proposal_id": proposal_id,
                "proposal_hash": "a".repeat(64),
                "artifact_ref": format!("artifact://sha256/{}", "a".repeat(64)),
                "scope_refs": [],
                "op_count": 1,
                "requires_review_count": 1,
            }),
        )
    }

    /// Stores the receipt of a memory proposal as the proposal route does: written by the login of
    /// `principal`, under its own authorization.
    async fn append_memory_proposal_receipt(
        state: &AppState,
        principal: &crate::storage::surreal::resource_authority::ProvisionedPrincipal,
        binding: &str,
        proposal_id: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-hsk-session-token",
            HeaderValue::from_str(&principal.session.token)?,
        );
        headers.insert(
            "x-hsk-channel-binding-token",
            HeaderValue::from_str(binding)?,
        );
        let authority = crate::api::authority::authorize_request(
            state,
            &headers,
            "memory.propose",
            ResourceKind::MemoryProposal,
            TEST_WORKSPACE_ID,
            ResourceAction::Create,
        )
        .await
        .map_err(|(status, _)| format!("authorize memory proposal: {status}"))?;
        let receipt = NewKernelEvent::builder(
            TEST_WORKSPACE_ID,
            proposal_id.to_owned(),
            KernelEventType::ArtifactProposed,
            KernelActor::Operator(authority.actor_id.clone()),
        )
        .aggregate("fems_memory_proposal", proposal_id.to_owned())
        .idempotency_key(format!("fems-memory-proposal:{proposal_id}"))
        .source_component("fems_memory_proposal_intake")
        .payload(json!({
            "receipt_kind": "fems_memory_write_proposal",
            "proposal_id": proposal_id,
            "workspace_id": TEST_WORKSPACE_ID,
        }))
        .build()?;
        state
            .surreal
            .with_record_user_scope(
                authority.record_user_scope,
                state.storage.append_kernel_event(receipt),
            )
            .await?;
        Ok(())
    }

    /// Memory events carry no scope. They are shown to the person whose login stored the receipt,
    /// also after a new login, and to nobody else. A person without any right on memory gets a list
    /// without them and no error.
    #[tokio::test]
    async fn mounted_recorder_shows_memory_events_only_to_the_person_who_caused_them(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            use crate::storage::surreal::resource_authority::{
                ResourceAction, ResourceGrantSpec, ResourceKind,
            };
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (binding, _binding) = install_native_binding()?;
            let owner = crate::api::authority::test_principal_for_binding(&state, &binding).await?;
            let mut capabilities = mt109_recorder_capabilities();
            capabilities.push("memory.read".to_owned());
            let member = mt109_recorder_principal(
                &state,
                "installation-owner",
                "memory-event-other-person",
                "installation-owner-default-space",
                &capabilities,
            )
            .await?;
            let recorder =
                mt109_register_recorder_resource(&state, &owner, TEST_WORKSPACE_ID).await?;
            mt109_grant_recorder_resource(&state, &member, &recorder, Mt109RecorderGrantMode::Full)
                .await?;
            let without_memory = mt109_recorder_principal(
                &state,
                "installation-owner",
                "memory-event-no-memory-right",
                "installation-owner-default-space",
                &mt109_recorder_capabilities(),
            )
            .await?;
            mt109_grant_recorder_resource(
                &state,
                &without_memory,
                &recorder,
                Mt109RecorderGrantMode::Full,
            )
            .await?;
            // The other person may read the receipts too, so only the author decides here.
            let proposals = state
                .surreal
                .register_protected_resource(
                    &owner.identity,
                    ResourceKind::MemoryProposal,
                    TEST_WORKSPACE_ID,
                    None,
                    "account_private",
                )
                .await?;
            state
                .surreal
                .grant_resource(
                    &member.identity.account_id,
                    &member.identity.access_space_id,
                    ResourceGrantSpec {
                        principal_id: member.identity.principal_id.clone(),
                        resource_id: proposals.resource_id,
                        actions: vec![ResourceAction::Read],
                        capability_ids: vec!["memory.read".to_owned()],
                        expires_at: None,
                        delegation_chain: Vec::new(),
                    },
                )
                .await?;

            let proposal_id = Uuid::now_v7().to_string();
            append_memory_proposal_receipt(&state, &owner, &binding, &proposal_id).await?;
            let own = memory_proposed_event(TEST_WORKSPACE_ID, &proposal_id);
            let own_id = own.event_id.to_string();
            let own_payload = own.payload.clone();
            state.flight_recorder.record_event(own).await?;
            // Without a receipt nobody is proven to be the author.
            let ownerless = memory_proposed_event(TEST_WORKSPACE_ID, &Uuid::now_v7().to_string());
            state.flight_recorder.record_event(ownerless).await?;
            // The receipt of one workspace proves nothing about an event of another.
            let elsewhere = memory_proposed_event(OTHER_TEST_WORKSPACE_ID, &proposal_id);
            state.flight_recorder.record_event(elsewhere).await?;

            let app = crate::api::authority::routes(state.clone()).merge(routes(state.clone()));
            let (base, http, server) = serve_test_router(app).await;
            let (second_login, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &owner, &binding).await?;
            let (other_person, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &member, &binding).await?;
            let (no_memory_right, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &without_memory, &binding)
                    .await?;
            for (label, token, workspace_id, expected) in [
                ("first login", &owner.session.token, TEST_WORKSPACE_ID, true),
                ("second login", &second_login, TEST_WORKSPACE_ID, true),
                (
                    "other workspace",
                    &second_login,
                    OTHER_TEST_WORKSPACE_ID,
                    false,
                ),
                ("other person", &other_person, TEST_WORKSPACE_ID, false),
                (
                    "no right on memory",
                    &no_memory_right,
                    TEST_WORKSPACE_ID,
                    false,
                ),
            ] {
                let response = http
                    .get(format!(
                        "{base}/flight_recorder?wsid={workspace_id}&event_type=memory_write_proposed"
                    ))
                    .header("x-hsk-session-token", token)
                    .header("x-hsk-channel-binding-token", &binding)
                    .send()
                    .await?;
                assert_eq!(response.status(), StatusCode::OK, "{label}");
                let events: Vec<Value> = response.json().await?;
                if expected {
                    assert_eq!(events.len(), 1, "{label}");
                    assert_eq!(events[0]["event_id"], own_id, "{label}");
                    assert_eq!(events[0]["payload"], own_payload, "{label}");
                } else {
                    assert_eq!(events, Vec::<Value>::new(), "{label}");
                }
            }
            server.abort();
            Ok(())
        })
        .await
    }

    /// More than two whole result windows of newer memory events of others must not hide the own one.
    #[tokio::test]
    async fn newer_memory_events_of_others_do_not_hide_the_callers_own(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (binding, _binding) = install_native_binding()?;
            let owner = crate::api::authority::test_principal_for_binding(&state, &binding).await?;
            let proposal_id = Uuid::now_v7().to_string();
            append_memory_proposal_receipt(&state, &owner, &binding, &proposal_id).await?;
            let mut own = memory_proposed_event(TEST_WORKSPACE_ID, &proposal_id);
            own.timestamp = Utc::now() - chrono::Duration::hours(1);
            let own_id = own.event_id.to_string();
            state.flight_recorder.record_event(own).await?;
            for _ in 0..=2 * RECORDER_READ_LIMIT {
                state
                    .flight_recorder
                    .record_event(memory_proposed_event(
                        TEST_WORKSPACE_ID,
                        &Uuid::now_v7().to_string(),
                    ))
                    .await?;
            }
            let (base, http, server) = serve_test_router(routes(state.clone())).await;
            let response = http
                .get(format!("{base}/flight_recorder?wsid={TEST_WORKSPACE_ID}"))
                .header("x-hsk-session-token", &owner.session.token)
                .header("x-hsk-channel-binding-token", &binding)
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let events: Vec<Value> = response.json().await?;
            let memory: Vec<_> = events
                .iter()
                .filter(|event| event["event_type"] == "memory_write_proposed")
                .map(|event| event["event_id"].as_str().expect("event id"))
                .collect();
            assert_eq!(memory, [own_id.as_str()]);
            server.abort();
            Ok(())
        })
        .await
    }

    /// The answer of [`recorder_ids_read_by`] for a failed read of the recorder: the fixed code and
    /// nothing of the cause.
    const RECORDER_READ_FAILED: &str = "recorder read: 500 Internal Server Error HSK-500-DB";

    /// When the login sessions of the reader cannot be read, the list fails.
    #[tokio::test]
    async fn unreadable_login_sessions_fail_the_recorder_list(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let mut authority = test_recorder_authority(TEST_WORKSPACE_ID);
            let row = runtime_chat_row(
                &authority,
                &runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None),
            );
            let own_id = row.event_id.to_string();
            state.flight_recorder.record_event(row).await?;
            // A login whose requests recorded nothing without an author is not refused.
            authority.own_sessions = Ok(vec![RecordId::new(
                "authenticated_sessions",
                Uuid::now_v7().to_string(),
            )]);
            assert_eq!(
                recorder_ids_read_by(&state, authority.clone()).await?,
                [own_id]
            );

            // The time for the read is over before it starts.
            let id = Uuid::now_v7().to_string();
            let read = own_login_sessions(&state, &id, &id, &id);
            authority.own_sessions =
                crate::storage::surreal::SurrealStorage::with_operation_deadline(
                    Instant::now(),
                    read,
                )
                .await
                .map_err(|error| error.to_string());
            assert!(authority.own_sessions.is_err());
            assert_eq!(
                recorder_ids_read_by(&state, authority).await,
                Err(RECORDER_READ_FAILED.to_owned())
            );
            Ok(())
        })
        .await
    }

    /// When the events of the own requests cannot be read, the list fails.
    #[tokio::test]
    async fn unreadable_events_of_own_requests_fail_the_recorder_list(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let mut authority = test_recorder_authority(TEST_WORKSPACE_ID);
            let row = runtime_chat_row(
                &authority,
                &runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None),
            );
            let own_id = row.event_id.to_string();
            state.flight_recorder.record_event(row).await?;
            state
                .flight_recorder
                .recorder_store()
                .ok_or("the recorder of the store")?
                .fail_owner_reads();

            // The rest of the recorder stays readable, so only the read of the owners fails.
            assert_eq!(
                recorder_ids_read_by(&state, authority.clone()).await?,
                [own_id]
            );
            authority.own_sessions = Ok(vec![RecordId::new(
                "authenticated_sessions",
                Uuid::now_v7().to_string(),
            )]);
            assert_eq!(
                recorder_ids_read_by(&state, authority).await,
                Err(RECORDER_READ_FAILED.to_owned())
            );
            Ok(())
        })
        .await
    }

    /// When the receipts of memory events cannot be read, the list fails. Without a memory event
    /// nothing asks for a receipt, and the list is answered.
    #[tokio::test]
    async fn unreadable_memory_receipts_fail_the_recorder_list(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            use crate::storage::surreal::resource_authority::{RecordUserScope, ResourceAction};
            let mut authority = test_recorder_authority(TEST_WORKSPACE_ID);
            authority.own_sessions = Ok(vec![RecordId::new(
                "authenticated_sessions",
                Uuid::now_v7().to_string(),
            )]);
            let body = runtime_chat_body(Uuid::now_v7(), Uuid::now_v7(), None);
            let row = runtime_chat_row(&authority, &body);
            let own_id = row.event_id.to_string();
            state.flight_recorder.record_event(row).await?;

            // No session has this token, so every read of the store fails.
            let scope = RecordUserScope {
                grant_id: None,
                workspace_id: Some(TEST_WORKSPACE_ID.to_owned()),
                session_token: "0".repeat(64),
                channel_binding_hash: None,
                resource_id: Uuid::now_v7().to_string(),
                session_id: Uuid::now_v7().to_string(),
                capability_id: FR_READ_CAPABILITY.to_owned(),
                action: ResourceAction::Read,
            };
            let without_memory = state
                .surreal
                .with_record_user_scope(
                    scope.clone(),
                    recorder_ids_read_by(&state, authority.clone()),
                )
                .await;
            assert_eq!(without_memory?, [own_id]);

            let memory = memory_proposed_event(TEST_WORKSPACE_ID, &Uuid::now_v7().to_string());
            state.flight_recorder.record_event(memory).await?;
            let with_memory = state
                .surreal
                .with_record_user_scope(scope, recorder_ids_read_by(&state, authority))
                .await;
            assert_eq!(with_memory, Err(RECORDER_READ_FAILED.to_owned()));
            Ok(())
        })
        .await
    }

    /// The sessions that prove an author belong to one person in one access space.
    #[tokio::test]
    async fn own_login_sessions_are_those_of_one_person_in_one_access_space(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let capabilities = mt109_recorder_capabilities();
            let mut provisioned = Vec::new();
            for (principal, space) in [
                ("own-sessions-person", "own-sessions-space"),
                ("own-sessions-other", "own-sessions-space"),
                ("own-sessions-third", "own-sessions-second-space"),
            ] {
                provisioned.push(
                    mt109_recorder_principal(
                        &state,
                        "own-sessions",
                        principal,
                        space,
                        &capabilities,
                    )
                    .await?,
                );
            }
            let person = &provisioned[0].identity;
            let second_space = &provisioned[2].identity.access_space_id;
            let mut issued = Vec::new();
            for space in [&person.access_space_id, second_space] {
                issued.push(
                    state
                        .surreal
                        .issue_authenticated_session(
                            &person.account_id,
                            &person.principal_id,
                            space,
                            None,
                            Duration::from_secs(300),
                        )
                        .await?
                        .session_id,
                );
            }
            state.surreal.revoke_session(&issued[0]).await?;

            let mut read = Vec::new();
            for space in [&person.access_space_id, second_space] {
                let mut sessions =
                    own_login_sessions(&state, &person.account_id, &person.principal_id, space)
                        .await?;
                sessions.sort_by_key(|session| format!("{session:?}"));
                read.push(sessions);
            }
            let session = |id: &String| RecordId::new("authenticated_sessions", id.clone());
            let mut first_space = vec![
                session(&provisioned[0].session.session_id),
                // An ended login still proves the author.
                session(&issued[0]),
            ];
            first_space.sort_by_key(|session| format!("{session:?}"));
            assert_eq!(read, [first_space, vec![session(&issued[1])]]);
            Ok(())
        })
        .await
    }

    /// Each of the four kinds names the receipt that the login of its author stored.
    #[tokio::test]
    async fn memory_events_name_the_receipt_of_their_author(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let recorder = SurrealFlightRecorder::new_for_test(32).await?;
        let hash = "a".repeat(64);
        let artifact = format!("artifact://sha256/{hash}");
        let proposal_id = Uuid::now_v7().to_string();
        let proposed = memory_proposed_event(TEST_WORKSPACE_ID, &proposal_id);
        let reviewed = memory_event(
            FlightRecorderEventType::MemoryWriteReviewed,
            TEST_WORKSPACE_ID,
            json!({
                "type": "memory_write_reviewed",
                "event_code": "FR-EVT-MEM-002",
                "proposal_id": proposal_id,
                "decision": "approved",
                "reviewer_kind": "user",
            }),
        );
        let committed = memory_event(
            FlightRecorderEventType::MemoryWriteCommitted,
            TEST_WORKSPACE_ID,
            json!({
                "type": "memory_write_committed",
                "event_code": "FR-EVT-MEM-003",
                "commit_id": Uuid::now_v7().to_string(),
                "proposal_id": proposal_id,
                "commit_report_hash": hash,
                "artifact_ref": artifact,
                "changed_memory_ids_hash": hash,
            }),
        );
        let pack = |span: Option<String>| {
            let mut event = memory_event(
                FlightRecorderEventType::MemoryPackBuilt,
                TEST_WORKSPACE_ID,
                json!({
                    "type": "memory_pack_built",
                    "event_code": "FR-EVT-MEM-004",
                    "pack_id": Uuid::now_v7().to_string(),
                    "memory_pack_hash": hash,
                    "artifact_ref": artifact,
                    "memory_policy": "WORKSPACE_SCOPED",
                    "scope_refs": [],
                    "item_count": 1,
                    "token_estimate": 1,
                    "truncation_occurred": false,
                }),
            );
            event.activity_span_id = span;
            event
        };
        let packed = pack(Some(format!("fems-memory-proposal:{proposal_id}")));
        let commit_key = format!("fems-memory-commit:{proposal_id}");
        let mut expected = vec![
            (
                proposed.event_id,
                format!("fems-memory-proposal:{proposal_id}"),
            ),
            (
                reviewed.event_id,
                format!("fems-memory-proposal-review:{proposal_id}"),
            ),
            (committed.event_id, commit_key.clone()),
            (packed.event_id, commit_key),
        ];
        // A pack event that names no proposal has no provable author.
        for event in [proposed, reviewed, committed, packed, pack(None)] {
            recorder.record_event(event).await?;
        }
        let mut receipts = recorder
            .memory_event_receipts(crate::flight_recorder::EventFilter {
                wsid: Some(TEST_WORKSPACE_ID.to_owned()),
                ..Default::default()
            })
            .await?;
        receipts.sort();
        expected.sort();
        assert_eq!(receipts, expected);
        Ok(())
    }

    /// The scope of a signed-in request. Recording an event reads nothing with its token.
    fn request_scope(
        session_id: &str,
        authorized_for: &str,
    ) -> crate::storage::surreal::resource_authority::RecordUserScope {
        crate::storage::surreal::resource_authority::RecordUserScope {
            grant_id: None,
            workspace_id: Some(authorized_for.to_owned()),
            session_token: "0".repeat(64),
            channel_binding_hash: None,
            resource_id: Uuid::now_v7().to_string(),
            session_id: session_id.to_owned(),
            capability_id: "fs.write".to_owned(),
            action: crate::storage::surreal::resource_authority::ResourceAction::Update,
        }
    }

    fn event_without_author(workspace_id: &str) -> FlightRecorderEvent {
        memory_event(
            FlightRecorderEventType::System,
            workspace_id,
            json!({ "type": "event_without_author" }),
        )
    }

    fn block_updated_event(block_id: &str) -> FlightRecorderEvent {
        memory_event(
            FlightRecorderEventType::LoomBlockUpdated,
            TEST_WORKSPACE_ID,
            json!({
                "type": "loom_block_updated",
                "block_id": block_id,
                "fields_changed": ["title"],
                "updated_by": "user",
            }),
        )
    }

    async fn event_owner_rows(state: &AppState) -> Result<usize, Box<dyn std::error::Error>> {
        let recorder = state
            .flight_recorder
            .recorder_store()
            .ok_or("the recorder of the store")?;
        Ok(recorder.owned_event_ids(None).await?.len())
    }

    /// Loom and Stage events and granted decisions name no author. The person whose request recorded
    /// them reads them, also after a new login; nobody else does. The block changes are authorized
    /// for the block, the rest for the workspace.
    #[tokio::test]
    async fn mounted_recorder_shows_loom_events_only_to_the_person_who_caused_them(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (binding, _binding) = install_native_binding()?;
            let owner = crate::api::authority::test_principal_for_binding(&state, &binding).await?;
            let member = mt109_recorder_principal(
                &state,
                "installation-owner",
                "loom-event-other-person",
                "installation-owner-default-space",
                &mt109_recorder_capabilities(),
            )
            .await?;
            let app = crate::api::authority::routes(state.clone())
                .merge(crate::api::workspaces::routes(state.clone()))
                .merge(crate::api::loom::routes(state.clone()))
                .merge(crate::api::stage::routes(state.clone()))
                .merge(routes(state.clone()));
            let (base, http, server) = serve_test_router(app).await;

            // A workspace of the owner's own: the fixture workspaces grant no Loom write.
            let response = http
                .post(format!("{base}/workspaces"))
                .header("x-hsk-session-token", &owner.session.token)
                .header("x-hsk-channel-binding-token", &binding)
                .json(&json!({ "name": "own Loom workspace" }))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::CREATED, "own workspace");
            let workspace: Value = response.json().await?;
            let workspace = workspace["id"].as_str().ok_or("workspace id")?.to_owned();
            let recorder = mt109_register_recorder_resource(&state, &owner, &workspace).await?;
            mt109_grant_recorder_resource(&state, &member, &recorder, Mt109RecorderGrantMode::Full)
                .await?;

            let blocks = format!("{base}/workspaces/{workspace}/loom/blocks");
            let folders = format!("{base}/workspaces/{workspace}/loom/folders");
            let captures = format!("{base}/workspaces/{workspace}/stage/artifacts");
            let capture = json!({
                "schema_version": crate::api::stage::STAGE_CAPTURE_SCHEMA,
                "idempotency_key": "own-capture",
                "correlation_id": "own-capture-correlation",
                "content_kind": "selection",
                "content_type": "text/plain",
                "content_base64": "b3du",
            });
            let mut block = String::new();
            for step in [
                "folder",
                "create",
                "update",
                "remove pin",
                "capture",
                "refused capture",
            ] {
                let request = match step {
                    "folder" => http.post(&folders).json(&json!({ "name": "own folder" })),
                    "create" => http
                        .post(&blocks)
                        .json(&json!({ "content_type": "note", "title": "own block" })),
                    "update" => http
                        .patch(format!("{blocks}/{block}"))
                        .json(&json!({ "title": "renamed" })),
                    "remove pin" => http.post(format!("{blocks}/{block}/remove-pin")),
                    "capture" => http.post(&captures).json(&capture),
                    _ => http.post(&captures).json(&json!({})),
                };
                let response = request
                    .header("x-hsk-session-token", &owner.session.token)
                    .header("x-hsk-channel-binding-token", &binding)
                    .send()
                    .await?;
                let status = response.status();
                if step == "refused capture" {
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{step}");
                } else {
                    assert!(status.is_success(), "{step}: {status}");
                }
                if step == "create" {
                    let created: Value = response.json().await?;
                    block = created["block_id"].as_str().ok_or("block id")?.to_owned();
                }
            }

            let (second_login, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &owner, &binding).await?;
            let (other_person, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &member, &binding).await?;
            // Every read of the recorder records one granted decision of its own before it lists.
            for (label, token, workspace_id, expected, own_reads) in [
                (
                    "first login",
                    &owner.session.token,
                    workspace.as_str(),
                    true,
                    1,
                ),
                ("second login", &second_login, workspace.as_str(), true, 2),
                (
                    "other workspace",
                    &second_login,
                    OTHER_TEST_WORKSPACE_ID,
                    false,
                    1,
                ),
                ("other person", &other_person, workspace.as_str(), false, 1),
            ] {
                let response = http
                    .get(format!("{base}/flight_recorder?wsid={workspace_id}"))
                    .header("x-hsk-session-token", token)
                    .header("x-hsk-channel-binding-token", &binding)
                    .send()
                    .await?;
                assert_eq!(response.status(), StatusCode::OK, "{label}");
                let events: Vec<Value> = response.json().await?;
                for (kind, recorded) in [
                    ("loom_folder_mutated", 1),
                    ("loom_block_created", 1),
                    ("loom_block_updated", 2),
                    ("stage.capture", 1),
                ] {
                    let found = events
                        .iter()
                        .filter(|event| event["payload"]["type"] == kind)
                        .count();
                    let expected = if expected { recorded } else { 0 };
                    assert_eq!(found, expected, "{label}: {kind}");
                }
                let decisions = |capability: &str, outcome: &str| {
                    events
                        .iter()
                        .filter(|event| {
                            event["payload"]["capability_id"] == capability
                                && event["payload"]["decision_outcome"] == outcome
                        })
                        .count()
                };
                for outcome in ["allow", "deny"] {
                    let found = decisions("stage.jobs.enqueue", outcome);
                    assert_eq!(found, usize::from(expected), "{label}: capture {outcome}");
                }
                let found = decisions(FR_READ_CAPABILITY, "allow");
                assert_eq!(found, own_reads, "{label}: own reads");
            }

            // A replay writes a lost event again. It may come from another person than the capture,
            // so the event then belongs to nobody.
            state
                .flight_recorder
                .recorder_store()
                .ok_or("the recorder of the store")?
                .lose_all_events()
                .await?;
            let replay = http
                .post(&captures)
                .header("x-hsk-session-token", &owner.session.token)
                .header("x-hsk-channel-binding-token", &binding)
                .json(&capture)
                .send()
                .await?;
            assert_eq!(replay.status(), StatusCode::OK, "replayed capture");
            let healed = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter {
                    wsid: Some(workspace.clone()),
                    ..Default::default()
                })
                .await?;
            assert_eq!(healed.len(), 2, "decision and capture");
            assert_eq!(event_owner_rows(&state).await?, 0);
            server.abort();
            Ok(())
        })
        .await
    }

    /// Only the running request decides who caused an event, never the event itself.
    #[tokio::test]
    async fn event_without_author_belongs_to_the_request_that_recorded_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let own = Uuid::now_v7().to_string();
            let foreign = Uuid::now_v7().to_string();
            let mut authority = test_recorder_authority(TEST_WORKSPACE_ID);
            authority.own_sessions =
                Ok(vec![RecordId::new("authenticated_sessions", own.clone())]);
            let with_payload = |payload: Value| {
                let mut event = event_without_author(TEST_WORKSPACE_ID);
                event.payload = payload;
                event
            };
            let mut two_workspaces = event_without_author(TEST_WORKSPACE_ID);
            two_workspaces
                .wsids
                .push(OTHER_TEST_WORKSPACE_ID.to_owned());
            let block = Uuid::now_v7().to_string();
            let plain = || event_without_author(TEST_WORKSPACE_ID);
            let mut expected = Vec::new();
            for (label, event, session, authorized_for, visible) in [
                ("own request", plain(), Some(&own), TEST_WORKSPACE_ID, true),
                (
                    "payload names the workspace",
                    with_payload(json!({ "workspace_id": TEST_WORKSPACE_ID })),
                    Some(&own),
                    TEST_WORKSPACE_ID,
                    true,
                ),
                (
                    "change of the authorized block",
                    block_updated_event(&block),
                    Some(&own),
                    block.as_str(),
                    true,
                ),
                (
                    "change of another block",
                    block_updated_event(&Uuid::now_v7().to_string()),
                    Some(&own),
                    block.as_str(),
                    false,
                ),
                (
                    "foreign request",
                    plain(),
                    Some(&foreign),
                    TEST_WORKSPACE_ID,
                    false,
                ),
                ("no request", plain(), None, TEST_WORKSPACE_ID, false),
                (
                    "request for another workspace",
                    plain(),
                    Some(&own),
                    OTHER_TEST_WORKSPACE_ID,
                    false,
                ),
                (
                    "payload names another workspace",
                    with_payload(json!({ "workspace_id": OTHER_TEST_WORKSPACE_ID })),
                    Some(&own),
                    TEST_WORKSPACE_ID,
                    false,
                ),
                (
                    "payload claims a session",
                    with_payload(json!({ "authenticated_session_id": own })),
                    Some(&own),
                    TEST_WORKSPACE_ID,
                    false,
                ),
                (
                    "payload claims a session in a foreign request",
                    with_payload(json!({ "authenticated_session_id": own })),
                    Some(&foreign),
                    TEST_WORKSPACE_ID,
                    false,
                ),
                (
                    "two workspaces",
                    two_workspaces,
                    Some(&own),
                    TEST_WORKSPACE_ID,
                    false,
                ),
                (
                    "memory event",
                    memory_proposed_event(TEST_WORKSPACE_ID, &Uuid::now_v7().to_string()),
                    Some(&own),
                    TEST_WORKSPACE_ID,
                    false,
                ),
            ] {
                let event_id = event.event_id.to_string();
                let record = state.flight_recorder.record_event(event);
                match session {
                    Some(session) => {
                        state
                            .surreal
                            .with_record_user_scope(request_scope(session, authorized_for), record)
                            .await
                    }
                    None => record.await,
                }
                .map_err(|error| format!("{label}: {error}"))?;
                let read = recorder_ids_read_by(&state, authority.clone()).await?;
                assert_eq!(read.contains(&event_id), visible, "{label}");
                if visible {
                    expected.push(event_id);
                }
            }

            // Recording a stored event again does not give it another owner.
            let event = event_without_author(TEST_WORKSPACE_ID);
            expected.push(event.event_id.to_string());
            for session in [&own, &foreign] {
                state
                    .surreal
                    .with_record_user_scope(
                        request_scope(session, TEST_WORKSPACE_ID),
                        state.flight_recorder.record_event(event.clone()),
                    )
                    .await?;
            }
            let mut read = recorder_ids_read_by(&state, authority).await?;
            read.sort();
            expected.sort();
            assert_eq!(read, expected);
            Ok(())
        })
        .await
    }

    /// More than two whole result windows of newer events of others must not hide the own one.
    #[tokio::test]
    async fn newer_events_of_other_requests_do_not_hide_the_callers_own(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let own = Uuid::now_v7().to_string();
            let foreign = Uuid::now_v7().to_string();
            let mut authority = test_recorder_authority(TEST_WORKSPACE_ID);
            authority.own_sessions =
                Ok(vec![RecordId::new("authenticated_sessions", own.clone())]);
            let mut event = event_without_author(TEST_WORKSPACE_ID);
            event.timestamp = Utc::now() - chrono::Duration::hours(1);
            let own_id = event.event_id.to_string();
            state
                .surreal
                .with_record_user_scope(
                    request_scope(&own, TEST_WORKSPACE_ID),
                    state.flight_recorder.record_event(event),
                )
                .await?;
            for index in 0..=2 * RECORDER_READ_LIMIT {
                let record = state
                    .flight_recorder
                    .record_event(event_without_author(TEST_WORKSPACE_ID));
                if index % 2 == 0 {
                    record.await?;
                } else {
                    state
                        .surreal
                        .with_record_user_scope(request_scope(&foreign, TEST_WORKSPACE_ID), record)
                        .await?;
                }
            }
            assert_eq!(recorder_ids_read_by(&state, authority).await?, [own_id]);
            Ok(())
        })
        .await
    }

    /// An event is never stored without the owner it should have, and an owner never outlives its
    /// event.
    #[tokio::test]
    async fn event_and_owner_are_stored_and_deleted_together(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let session = Uuid::now_v7().to_string();
            for workspace_id in [TEST_WORKSPACE_ID, OTHER_TEST_WORKSPACE_ID] {
                state
                    .surreal
                    .with_record_user_scope(
                        request_scope(&session, workspace_id),
                        state
                            .flight_recorder
                            .record_event(event_without_author(workspace_id)),
                    )
                    .await?;
            }
            assert_eq!(event_owner_rows(&state).await?, 2);
            state
                .flight_recorder
                .delete_workspace_events(TEST_WORKSPACE_ID)
                .await?;
            assert_eq!(event_owner_rows(&state).await?, 1);

            Ok(())
        })
        .await
    }

    fn diagnostic(title: &str, workspace_id: Option<&str>) -> crate::diagnostics::Diagnostic {
        serde_json::from_value::<crate::diagnostics::DiagnosticInput>(diagnostic_body(
            title,
            workspace_id,
        ))
        .expect("diagnostic input")
        .into_diagnostic()
        .expect("diagnostic")
    }

    fn diagnostic_body(title: &str, workspace_id: Option<&str>) -> Value {
        json!({
            "title": title,
            "message": "diagnostic of a person",
            "severity": "error",
            "source": "system",
            "surface": "system",
            "link_confidence": "unlinked",
            "wsid": workspace_id,
        })
    }

    /// The mounted diagnostics routes with real logins: two of one person, one of another person with
    /// the same recorder grant, and one of a person who may only read.
    #[tokio::test]
    async fn mounted_diagnostics_belong_to_the_person_who_recorded_them(
    ) -> Result<(), Box<dyn std::error::Error>> {
        run_flight_recorder_test(|state| async move {
            let _env_lock = FR_AUTH_ENV_LOCK.lock().expect("fr auth env lock");
            let (binding, _binding) = install_native_binding()?;
            let owner = crate::api::authority::test_principal_for_binding(&state, &binding).await?;
            let member = mt109_recorder_principal(
                &state,
                "installation-owner",
                "diagnostics-other-person",
                "installation-owner-default-space",
                &mt109_recorder_capabilities(),
            )
            .await?;
            let reader = mt109_recorder_principal(
                &state,
                "installation-owner",
                "diagnostics-reader",
                "installation-owner-default-space",
                &[FR_READ_CAPABILITY.to_owned()],
            )
            .await?;
            let resource =
                mt109_register_recorder_resource(&state, &owner, TEST_WORKSPACE_ID).await?;
            for principal in [&member, &reader] {
                mt109_grant_recorder_resource(
                    &state,
                    principal,
                    &resource,
                    Mt109RecorderGrantMode::Full,
                )
                .await?;
            }
            // The host selects a workspace; its login fields are not those of any caller.
            let host = crate::api::account_scope::ProductLocalResourceScope::from_exact(
                serde_json::from_value(json!({
                    "owner_account_id": Uuid::now_v7(),
                    "actor_principal_id": Uuid::now_v7(),
                    "authenticated_session_id": Uuid::now_v7(),
                    "access_space_id": Uuid::now_v7(),
                    "workspace_id": TEST_WORKSPACE_ID,
                }))?,
            )?;
            let diagnostics = crate::api::diagnostics::routes(state.clone());
            let app = crate::api::authority::routes(state.clone())
                .merge(diagnostics.clone().layer(Extension(host)))
                .nest("/without-host", diagnostics);
            let (base, http, server) = serve_test_router(app).await;
            let first_login = owner.session.token.clone();
            let (second_login, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &owner, &binding).await?;
            let (other_person, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &member, &binding).await?;
            let (only_reader, _) =
                mt109_exchange_recorder_session(&state, &base, &http, &reader, &binding).await?;
            let call = |token: &str, path: &str, body: Option<Value>| {
                let url = format!("{base}{path}");
                let request = match body {
                    Some(body) => http.post(url).json(&body),
                    None => http.get(url),
                }
                .header("x-hsk-session-token", token)
                .header("x-hsk-channel-binding-token", &binding);
                async move {
                    let response = request.send().await?;
                    let status = response.status();
                    let text = response.text().await?;
                    let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
                    Ok::<(StatusCode, Value), reqwest::Error>((status, body))
                }
            };

            // An old row, recorded outside of any request.
            let old = diagnostic("same problem", Some(TEST_WORKSPACE_ID));
            let old_id = old.id.to_string();
            state.diagnostics.record_diagnostic(old).await?;

            let mut stored = Vec::new();
            for (label, token, wsid) in [
                ("first login", &first_login, Some(TEST_WORKSPACE_ID)),
                ("second login, workspace of the host", &second_login, None),
                ("other person", &other_person, Some(TEST_WORKSPACE_ID)),
            ] {
                let body = diagnostic_body("same problem", wsid);
                let (status, answer) = call(token, "/diagnostics", Some(body)).await?;
                assert_eq!(status, StatusCode::OK, "{label}: {answer}");
                assert_eq!(answer["wsid"], TEST_WORKSPACE_ID, "{label}");
                assert_eq!(answer["actor"], "human", "{label}: the actor of the login");
                stored.push(answer["id"].as_str().ok_or("diagnostic id")?.to_owned());
            }
            let [first, second, foreign] = stored.as_slice() else {
                return Err("three diagnostics".into());
            };

            let ids = |answer: &Value| {
                let mut ids: Vec<String> = answer
                    .as_array()
                    .expect("list")
                    .iter()
                    .map(|row| row["id"].as_str().expect("id").to_owned())
                    .collect();
                ids.sort();
                ids
            };
            let mut own = vec![first.clone(), second.clone()];
            own.sort();
            for (label, token, expected) in [
                ("first login", &first_login, own.clone()),
                ("second login", &second_login, own.clone()),
                ("other person", &other_person, vec![foreign.clone()]),
                ("only reader", &only_reader, Vec::new()),
            ] {
                let named = format!("/diagnostics?wsid={TEST_WORKSPACE_ID}");
                for path in ["/diagnostics", named.as_str()] {
                    let (status, list) = call(token, path, None).await?;
                    assert_eq!(status, StatusCode::OK, "{label} {path}: {list}");
                    assert_eq!(ids(&list), expected, "{label} {path}");
                }
                let (status, problems) = call(token, "/diagnostics/problems", None).await?;
                assert_eq!(status, StatusCode::OK, "{label}: {problems}");
                let counts: Vec<_> = problems
                    .as_array()
                    .ok_or("problems")?
                    .iter()
                    .map(|group| group["count"].as_u64())
                    .collect();
                let expected_counts = if expected.is_empty() {
                    Vec::new()
                } else {
                    vec![Some(expected.len() as u64)]
                };
                assert_eq!(
                    counts, expected_counts,
                    "{label}: only own rows are counted"
                );
            }
            // The newer row of the other person does not take the only place.
            let (_, newest) = call(&first_login, "/diagnostics?limit=1", None).await?;
            assert_eq!(ids(&newest), [second.clone()]);

            for token in [&first_login, &second_login] {
                let (status, found) = call(token, &format!("/diagnostics/{first}"), None).await?;
                assert_eq!(status, StatusCode::OK, "{found}");
                assert_eq!(found["id"], first.as_str());
            }
            let missing = Uuid::now_v7().to_string();
            let mut answers = Vec::new();
            for id in [foreign, &old_id, &missing] {
                answers.push(call(&first_login, &format!("/diagnostics/{id}"), None).await?);
            }
            assert_eq!(answers[0].0, StatusCode::NOT_FOUND);
            assert_eq!(answers[0], answers[1], "a row without owner looks missing");
            assert_eq!(answers[0], answers[2], "a foreign row looks missing");

            // The recorder of the second workspace is granted, but holds nothing.
            let other_workspace = format!("/diagnostics?wsid={OTHER_TEST_WORKSPACE_ID}");
            let (status, list) = call(&first_login, &other_workspace, None).await?;
            assert_eq!((status, ids(&list)), (StatusCode::OK, Vec::new()));

            let ungranted = diagnostic_body("ungranted", Some(OTHER_TEST_WORKSPACE_ID));
            let valid = diagnostic_body("ungranted", Some(TEST_WORKSPACE_ID));
            let mut bad_job = diagnostic_body("bad job", Some(TEST_WORKSPACE_ID));
            bad_job["job_id"] = json!("not-a-uuid");
            let forbidden = StatusCode::FORBIDDEN;
            let invalid = StatusCode::BAD_REQUEST;
            for (label, token, path, body, expected) in [
                (
                    "foreign workspace, read",
                    &other_person,
                    other_workspace.as_str(),
                    None,
                    forbidden,
                ),
                (
                    "foreign workspace, write",
                    &other_person,
                    "/diagnostics",
                    Some(ungranted),
                    forbidden,
                ),
                (
                    "read right does not write",
                    &only_reader,
                    "/diagnostics",
                    Some(valid.clone()),
                    forbidden,
                ),
                (
                    "no workspace, read",
                    &first_login,
                    "/without-host/diagnostics",
                    None,
                    forbidden,
                ),
                (
                    "no workspace, write",
                    &first_login,
                    "/without-host/diagnostics",
                    Some(diagnostic_body("nowhere", None)),
                    forbidden,
                ),
                (
                    "no login",
                    &"0".repeat(64),
                    "/diagnostics",
                    Some(valid),
                    forbidden,
                ),
                (
                    "bad filter",
                    &first_login,
                    "/diagnostics?severity=none",
                    None,
                    invalid,
                ),
                (
                    "bad job id",
                    &first_login,
                    "/diagnostics",
                    Some(bad_job),
                    invalid,
                ),
            ] {
                let (status, answer) = call(token, path, body).await?;
                assert_eq!(status, expected, "{label}: {answer}");
            }
            // The debug bundle of a job takes every diagnostic that names the job.
            let mut jobs = Vec::new();
            for workspace_id in [TEST_WORKSPACE_ID, OTHER_TEST_WORKSPACE_ID] {
                let job = state
                    .storage
                    .create_ai_job(crate::storage::NewAiJob {
                        trace_id: Uuid::now_v7(),
                        job_kind: crate::storage::JobKind::ModelRun,
                        protocol_id: "p1".to_owned(),
                        profile_id: "profile1".to_owned(),
                        capability_profile_id: "cap1".to_owned(),
                        access_mode: crate::storage::AccessMode::AnalysisOnly,
                        safety_mode: crate::storage::SafetyMode::Normal,
                        entity_refs: vec![crate::storage::EntityRef {
                            entity_id: workspace_id.to_owned(),
                            entity_kind: "workspace".to_owned(),
                        }],
                        planned_operations: Vec::new(),
                        status_reason: "queued".to_owned(),
                        metrics: crate::storage::JobMetrics::zero(),
                        job_inputs: None,
                    })
                    .await?;
                jobs.push(job.job_id.to_string());
            }
            let unknown = Uuid::now_v7().to_string();
            let with_job = |job_id: &str| {
                let mut body = diagnostic_body("about a job", Some(TEST_WORKSPACE_ID));
                body["job_id"] = json!(job_id);
                body
            };
            // A report about a job that it may not name is stored without the link.
            let mut unlinked = Vec::new();
            for (token, job_id) in [
                (&first_login, &unknown),
                (&first_login, &jobs[1]),
                (&other_person, &jobs[0]),
            ] {
                let mut body = with_job(job_id);
                body["evidence_refs"] = json!({ "related_job_ids": [job_id] });
                let (status, mut answer) = call(token, "/diagnostics", Some(body)).await?;
                assert_eq!(status, StatusCode::OK, "{answer}");
                assert!(answer["job_id"].is_null(), "{answer}");
                let id = answer["id"].as_str().ok_or("unlinked id")?.to_owned();
                let (_, found) = call(token, &format!("/diagnostics/{id}"), None).await?;
                assert_eq!(found["id"], id.as_str(), "{found}");
                for row in [&answer, &found] {
                    assert!(!row.to_string().contains(job_id.as_str()), "{row}");
                }
                let fields = answer.as_object_mut().ok_or("diagnostic")?;
                for own in ["id", "timestamp", "first_seen", "last_seen"] {
                    fields.remove(own);
                }
                unlinked.push(answer);
            }
            assert_eq!(
                unlinked[0], unlinked[1],
                "a job of another workspace looks unknown"
            );
            assert_eq!(unlinked[0], unlinked[2], "an unreadable job looks unknown");

            let mut spoofed = with_job(&jobs[0]);
            spoofed["actor"] = json!("agent");
            assert_eq!(
                call(&first_login, "/diagnostics", Some(spoofed)).await?,
                (forbidden, json!({ "error": "HSK-403-FR-ACTOR-SPOOF" }))
            );
            // The first one named neither a workspace nor an actor. `system` names no actor either.
            let mut recorded = vec![second.to_string()];
            let mut related: Vec<String> = (0..150).map(|_| Uuid::now_v7().to_string()).collect();
            related.extend([unknown.clone(), jobs[0].clone(), jobs[1].clone()]);
            for actor in ["human", "system"] {
                let mut own_job = with_job(&jobs[0]);
                own_job["actor"] = json!(actor);
                own_job["evidence_refs"] = json!({ "related_job_ids": related });
                let (status, answer) = call(&first_login, "/diagnostics", Some(own_job)).await?;
                assert_eq!(status, StatusCode::OK, "{actor}: {answer}");
                assert_eq!(answer["job_id"], jobs[0].as_str(), "{actor}");
                assert_eq!(
                    answer["evidence_refs"]["related_job_ids"],
                    json!([jobs[0]]),
                    "{actor}: only the job that the report may name"
                );
                assert_eq!(answer["actor"], "human", "{actor}: the actor of the login");
                recorded.push(answer["id"].as_str().ok_or("id of a diagnostic")?.to_owned());
            }

            let all = state
                .diagnostics
                .list_diagnostics(crate::diagnostics::DiagFilter::default())
                .await?;
            assert_eq!(all.len(), 9, "a refused request stores nothing");
            let events = state
                .flight_recorder
                .list_events(crate::flight_recorder::EventFilter::default())
                .await?;
            for id in &recorded {
                let stored = all
                    .iter()
                    .find(|row| row.id.to_string() == *id)
                    .ok_or("stored diagnostic")?;
                assert_eq!(
                    stored.actor,
                    Some(crate::diagnostics::DiagnosticActor::Human)
                );
                let event = events
                    .iter()
                    .find(|event| event.payload["diagnostic_id"] == id.as_str())
                    .ok_or("event of a diagnostic")?;
                assert_eq!(event.actor.to_string(), "human");
                assert_eq!(event.wsids, [TEST_WORKSPACE_ID]);
            }

            server.abort();
            Ok(())
        })
        .await
    }

    /// A diagnostic of the backend belongs to the request that caused it, and only in the workspace
    /// of that request. One of a request without a workspace belongs to its person in every
    /// workspace. One that no request caused has no owner and is read by nobody.
    #[tokio::test]
    async fn diagnostic_belongs_to_the_request_that_recorded_it(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::diagnostics::{DiagFilter, DiagnosticsStore};
        run_flight_recorder_test(|state| async move {
            let recorder = SurrealFlightRecorder::new(state.surreal.clone(), 32)?;
            recorder
                .record_diagnostic(diagnostic("old", Some(TEST_WORKSPACE_ID)))
                .await?;
            let own = Uuid::now_v7().to_string();
            let foreign = Uuid::now_v7().to_string();
            let here = Some(TEST_WORKSPACE_ID);
            for (title, session, authorized_for, workspace_id) in [
                ("own", &own, here, here),
                ("own without workspace", &own, here, None),
                ("other workspace", &own, here, Some(OTHER_TEST_WORKSPACE_ID)),
                ("own creation", &own, None, None),
                ("unproven workspace", &own, None, here),
                ("foreign", &foreign, here, here),
                ("foreign creation", &foreign, None, None),
            ] {
                let mut scope = request_scope(session, TEST_WORKSPACE_ID);
                scope.workspace_id = authorized_for.map(str::to_owned);
                state
                    .surreal
                    .with_record_user_scope(
                        scope,
                        recorder.record_diagnostic(diagnostic(title, workspace_id)),
                    )
                    .await?;
            }
            let all = recorder.list_diagnostics(DiagFilter::default()).await?;
            assert_eq!(all.len(), 8);
            for (workspace_id, named, expected) in [
                (
                    TEST_WORKSPACE_ID,
                    None,
                    vec!["own", "own creation", "own without workspace"],
                ),
                (
                    TEST_WORKSPACE_ID,
                    here,
                    vec!["own", "own creation", "own without workspace"],
                ),
                (OTHER_TEST_WORKSPACE_ID, None, vec!["own creation"]),
                (OTHER_TEST_WORKSPACE_ID, here, Vec::new()),
            ] {
                let owner = crate::flight_recorder::surreal::DiagnosticOwner {
                    sessions: vec![own.clone()],
                    workspace_id: workspace_id.to_owned(),
                };
                let mut read: Vec<_> = recorder
                    .own_diagnostics(
                        DiagFilter {
                            wsid: named.map(str::to_owned),
                            ..DiagFilter::default()
                        },
                        &owner,
                    )
                    .await?
                    .into_iter()
                .map(|diagnostic| diagnostic.title)
                .collect();
                read.sort();
                assert_eq!(read, expected, "{workspace_id} {named:?}");
            }
            Ok(())
        })
        .await
    }

    /// The capability registry must actually carry the MT-109 recorder capabilities, and the
    /// unscoped-read escalation must stay ungranted.
    #[test]
    fn recorder_capabilities_are_registered_and_global_read_stays_ungranted() {
        let registry = CapabilityRegistry::new();
        for capability_id in [
            FR_READ_CAPABILITY,
            FR_READ_GLOBAL_CAPABILITY,
            FR_INGEST_RUNTIME_CHAT_CAPABILITY,
            FR_INGEST_NATIVE_EDITOR_CAPABILITY,
        ] {
            assert!(
                registry.is_valid(capability_id),
                "{capability_id} must be a canonical capability"
            );
        }
        for capability_id in [
            FR_READ_CAPABILITY,
            FR_INGEST_RUNTIME_CHAT_CAPABILITY,
            FR_INGEST_NATIVE_EDITOR_CAPABILITY,
        ] {
            assert!(
                matches!(
                    registry.profile_can(FR_CAPABILITY_PROFILE, capability_id),
                    Ok(true)
                ),
                "{capability_id} must be granted to the authenticated native profile"
            );
        }
        assert!(
            matches!(
                registry.profile_can(FR_CAPABILITY_PROFILE, FR_READ_GLOBAL_CAPABILITY),
                Ok(false)
            ),
            "unscoped cross-workspace recorder enumeration must stay fail-closed"
        );
    }

    /// The workspace partition is a real partition: same client id, different workspace, different
    /// durable identity — and it is stable across restarts (deterministic, not random).
    #[test]
    fn workspace_scoped_event_ids_are_disjoint_and_deterministic() {
        let client_event_id = Uuid::now_v7();
        let a = workspace_scoped_fr_event_id(TEST_WORKSPACE_ID, client_event_id);
        let b = workspace_scoped_fr_event_id(OTHER_TEST_WORKSPACE_ID, client_event_id);
        assert_ne!(a, b);
        assert_ne!(a, client_event_id);
        assert_eq!(
            a,
            workspace_scoped_fr_event_id(TEST_WORKSPACE_ID, client_event_id),
            "reconciliation and retries depend on determinism"
        );
        assert_eq!(a.get_version_num(), 8);
        assert_eq!(
            a.get_variant(),
            uuid::Variant::RFC4122,
            "the derived id must still be a well-formed UUID"
        );
    }
}
