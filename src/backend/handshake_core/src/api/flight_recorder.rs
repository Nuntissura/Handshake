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
//!   - `GET /flight_recorder` / `GET /events` require `fr.read` on the workspace `?wsid=`. Without
//!     it only `?without_workspace=true` is answered: the own events that belong to no workspace,
//!     or all of those with `fr.read.global`.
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
use crate::storage::surreal::event_ledger::{events_by_id, open_native_editor_mirrors};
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
use std::sync::Arc;
use std::time::{Duration, Instant};
use surrealdb::types::{RecordId, RecordIdKey, SurrealValue};
use tokio::sync::Notify;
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
    /// For the next page: `?before=` with the position of the last event of this one.
    #[serde(default)]
    pub position: Option<String>,
}

/// `<timestamp in microseconds>-<order of admission>`.
fn position_of(event: &crate::flight_recorder::FlightRecorderEvent) -> Option<String> {
    let sequence = event.ingest_sequence?;
    Some(format!("{}-{sequence}", event.timestamp.timestamp_micros()))
}

fn position_from(text: Option<&str>) -> ApiResult<Option<(DateTime<Utc>, i64)>> {
    let Some(text) = text else {
        return Ok(None);
    };
    text.split_once('-')
        .and_then(|(time, sequence)| {
            let time = DateTime::from_timestamp_micros(time.parse().ok()?)?;
            Some(Some((time, sequence.parse().ok()?)))
        })
        .ok_or((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "HSK-400-INVALID-POSITION",
            }),
        ))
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
    /// The `position` of the last event that the caller has: the list goes on after it.
    pub before: Option<String>,
    /// Asks for the events that belong to no workspace, see [`list_events_without_workspace`].
    #[serde(default)]
    pub without_workspace: bool,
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
        .layer(middleware::from_fn(log_refused_event))
        .with_state(state)
}

/// Names each refused event in the log by status and code, without anything from its content.
async fn log_refused_event(request: Request, next: Next) -> Response {
    let is_event = request.method() == Method::POST;
    let native_editor = request.uri().path().ends_with("/native_editor_event");
    let response = next.run(request).await;
    if !is_event || !(response.status().is_client_error() || response.status().is_server_error()) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024).await.unwrap_or_default();
    let answer = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
    let code = answer
        .get("error")
        .and_then(Value::as_str)
        .filter(|code| code.starts_with("HSK-"))
        .unwrap_or("unreadable request");
    tracing::warn!(
        target: "handshake_core",
        native_editor,
        status = parts.status.as_u16(),
        code,
        "flight recorder event refused"
    );
    Response::from_parts(parts, axum::body::Body::from(bytes))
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
    let Ok(session) =
        crate::api::authority::authenticated_session_credentials(&state, request.headers()).await
    else {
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
    };
    if request.method() == Method::GET {
        if let Ok(Query(filter)) = Query::<EventFilter>::try_from_uri(request.uri()) {
            if filter.without_workspace && filter.wsid.is_none() {
                return list_events_without_workspace(&state, &session.context, filter).await;
            }
        }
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

    // WP-KERNEL-012 MT-120: a save receipt can be claimed only by the principal that minted it.
    // `minted_by_principal` is the principal id that the document route takes from the authorized
    // account session of the save; the ledger refuses a receipt in which it is not the principal of
    // the writing session (`fn::mt120_document_receipt`). The claiming actor is the actor id of the
    // authorized account session of this request, which for a person's login is the same principal
    // id. Neither comes from a client header: `x-hsk-actor-id` is kept only as `declared_actor_id`.
    //
    // Fail-closed: an absent, non-string or blank value on either side never matches.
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
        // Keep the payload spelling identical to the typed timestamp. A partial FR write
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
const NATIVE_EDITOR_RECONCILE_BATCH: i64 = 200;
/// A younger receipt still belongs to the request that wrote it.
const NATIVE_EDITOR_RECONCILE_MIN_AGE: Duration = Duration::from_secs(5);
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

/// Starts the one reconciler of this backend. Every workspace activation builds these routes again;
/// the recorder, which there is once, then replaces the loop, so that the newest state is used. The
/// loop ends with the store.
fn spawn_native_editor_reconciler(state: AppState) {
    if let Some(recorder) = state.flight_recorder.recorder_store() {
        recorder.run_beside(move |wake| run_native_editor_reconciler(state, wake));
    }
}

/// Repairs what an earlier run left, then sleeps until a request ends without its completion
/// receipt or until a receipt may be tried again.
async fn run_native_editor_reconciler(state: AppState, wake: Arc<Notify>) {
    let mut reconciler = NativeEditorReconciler::default();
    let mut failures = 0_u32;
    let mut logged: Option<String> = None;
    loop {
        let next = match reconciler.pass(&state).await {
            Ok(next) => {
                failures = 0;
                logged = None;
                next
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                if logged.as_ref() != Some(&error) {
                    tracing::warn!(error = %error, "native-editor Flight Recorder reconciliation pass failed");
                    logged = Some(error);
                }
                Some(Instant::now() + native_editor_reconcile_fault_pause(failures))
            }
        };
        // Also the pause between two passes when many requests end early.
        tokio::time::sleep(NATIVE_EDITOR_RECONCILE_INTERVAL).await;
        match next {
            Some(next) => {
                let _ = tokio::time::timeout_at(next.into(), wake.notified()).await;
            }
            None => wake.notified().await,
        }
    }
}

/// Wakes the reconciler when a request ends, also by being cut off, before its completion receipt.
struct NativeEditorCompletionWatch<'a> {
    state: &'a AppState,
    completed: bool,
}

impl Drop for NativeEditorCompletionWatch<'_> {
    fn drop(&mut self) {
        if !self.completed {
            if let Some(recorder) = self.state.flight_recorder.recorder_store() {
                recorder.wake_beside();
            }
        }
    }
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
    /// One pass over the unfinished receipts, in batches, and when the next one is due; `None`
    /// waits for new work. An error is a fault of the store that stopped the whole pass, never a
    /// refusal.
    async fn pass(&mut self, state: &AppState) -> Result<Option<Instant>, String> {
        let mut open = HashSet::new();
        let mut next: Option<Instant> = None;
        let mut sooner = |at: Instant| next = Some(next.map_or(at, |known| known.min(at)));
        let mut after_event_sequence = 0_i64;
        loop {
            // The backend itself reads which rows are pending. This only decides whether there is
            // work: no login and no audit row without it. Every row that is repaired is read again
            // by the login of the reconciler, with its permissions.
            let batch = open_native_editor_mirrors(
                &state.surreal,
                after_event_sequence,
                NATIVE_EDITOR_RECONCILE_BATCH,
            )
            .await
            .map_err(|error| error.to_string())?;
            let last_batch = (batch.len() as i64) < NATIVE_EDITOR_RECONCILE_BATCH;
            let now = Instant::now();
            let mut due = HashSet::new();
            for row in batch {
                after_event_sequence = after_event_sequence.max(row.event_sequence);
                open.insert(row.event_id.clone());
                let age = (Utc::now() - DateTime::<Utc>::from(row.created_at))
                    .to_std()
                    .unwrap_or_default();
                if age < NATIVE_EDITOR_RECONCILE_MIN_AGE {
                    sooner(now + (NATIVE_EDITOR_RECONCILE_MIN_AGE - age));
                } else if self.rows.get(&row.event_id).is_some_and(|known| known.next > now) {
                    continue;
                } else if row.workspace_id.is_some_and(|id| !id.trim().is_empty()) {
                    due.insert(row.event_id);
                } else {
                    // No login may read such a receipt, and there is no workspace to authorize.
                    self.refuse(&row.event_id, now, NATIVE_EDITOR_RECONCILE_NO_WORKSPACE);
                }
            }
            if !due.is_empty() && !self.repair(state, now, due).await? {
                return Ok(Some(now + NATIVE_EDITOR_RECONCILE_MAX_FAULT_PAUSE));
            }
            if last_batch {
                self.rows.retain(|event_id, _| open.contains(event_id));
                break;
            }
        }
        for row in self.rows.values() {
            sooner(row.next);
        }
        Ok(next)
    }

    /// Repairs the receipts `due`. `false` when there is no login for it now.
    async fn repair(
        &mut self,
        state: &AppState,
        now: Instant,
        mut due: HashSet<String>,
    ) -> Result<bool, String> {
        let Some((authority, since)) = self.current_login(state, now).await? else {
            return Ok(false);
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
                events_by_id(&state.surreal, &due.iter().cloned().collect::<Vec<_>>()),
            )
            .await
        {
            Ok(readable) => readable,
            Err(error) => {
                // The check of the login does not cover everything its scope needs, so a login that
                // cannot read is not kept.
                self.login = None;
                return Err(error.to_string());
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
                    self.retry_soon(&event_id, now);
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
                // It has left the backlog; if it has not, it waits like every other row.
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

        // What is left was not visible to the login.
        for event_id in due {
            if may_replace {
                replace = true;
                self.retry_soon(&event_id, now);
            } else {
                refused = true;
                self.refuse(
                    &event_id,
                    now,
                    "the reconciliation login may not read the receipt",
                );
            }
        }
        if replace {
            self.replaced = self.replaced.saturating_add(1);
            self.login = None;
        } else if !refused {
            self.replaced = 0;
        }
        Ok(true)
    }

    /// The row is tried again in the next pass, with a new login.
    fn retry_soon(&mut self, event_id: &str, now: Instant) {
        self.rows
            .entry(event_id.to_owned())
            .or_insert_with(|| ReconcileRetry::first(now));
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

    let mut watch = NativeEditorCompletionWatch {
        state: &state,
        completed: false,
    };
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
    watch.completed = true;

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
        before: position_from(filter.before.as_deref())?,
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
                let (own_requests, candidates) = tokio::join!(
                    store.events_of_sessions(internal_filter.clone(), &sessions),
                    store.memory_event_receipts(internal_filter.clone()),
                );
                own_events.extend(
                    own_requests
                        .map_err(|error| db_error(format!("events of own requests: {error}")))?,
                );
                let candidates = candidates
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

    Ok(Json(events.into_iter().map(flight_event).collect()))
}

fn flight_event(e: crate::flight_recorder::FlightRecorderEvent) -> FlightEvent {
    FlightEvent {
        position: position_of(&e),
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
    }
}

/// `GET /flight_recorder?without_workspace=true`: the events that belong to no workspace. A person
/// with `fr.read` gets those that the own logins in this access space recorded; `fr.read.global`,
/// which no shipped profile holds, gets all. Leaving `wsid` out without asking for this stays denied.
async fn list_events_without_workspace(
    state: &AppState,
    session: &crate::storage::surreal::local_accounts::LocalSessionContext,
    filter: EventFilter,
) -> Response {
    let holds =
        |capability| crate::api::authority::session_holds_capability(session, capability);
    let all = holds(FR_READ_GLOBAL_CAPABILITY);
    let allowed = all || holds(FR_READ_CAPABILITY);
    let ctx = crate::api::stage::CaptureContext {
        actor_kind: session.actor_kind.clone(),
        actor_id: session.actor_id.clone(),
        limiter_principal: session.identity.principal_id.clone(),
        actor: KernelActor::Operator(session.actor_id.clone()),
        kernel_task_run_id: format!("authority-task:{}", Uuid::now_v7()),
        session_run_id: session.session_id.clone(),
        binding_token: String::new(),
    };
    if let Err(error) = audit_recorder_decision(
        state,
        Some(&ctx),
        if all { FR_READ_GLOBAL_CAPABILITY } else { FR_READ_CAPABILITY },
        if allowed { "allow" } else { "deny" },
        None,
    )
    .await
    {
        return error.into_response();
    }
    if !allowed {
        return capability_denied().into_response();
    }
    let read = async {
        let store = state
            .flight_recorder
            .recorder_store()
            .ok_or_else(|| db_error("the recorder has no store"))?;
        let sessions = own_login_sessions(
            state,
            &session.identity.account_id,
            &session.identity.principal_id,
            &session.identity.access_space_id,
        )
        .await
        .map_err(|error| db_error(format!("login sessions of the reader: {error}")))?;
        let sessions = session_keys(&sessions);
        let lane = |actor: &String| matches!(actor.as_str(), "human" | "agent" | "system");
        let filter = crate::flight_recorder::EventFilter {
            before: position_from(filter.before.as_deref())?,
            event_id: filter.event_id,
            job_id: filter.job_id,
            trace_id: filter.trace_id,
            model_session_id: filter.model_session_id,
            from: filter.from,
            to: filter.to,
            actor: filter.actor.clone().filter(lane),
            actor_id: filter.actor_id.or(filter.actor.filter(|actor| !lane(actor))),
            surface: filter.surface,
            event_type: filter.event_type,
            wsid: None,
            resource_scope: None,
        };
        store
            .events_without_workspace(filter, (!all).then_some(sessions.as_slice()))
            .await
            .map_err(|error| db_error(format!("events without workspace: {error}")))
    };
    match read.await {
        Ok(events) => Json(events.into_iter().map(flight_event).collect::<Vec<_>>()).into_response(),
        Err(error) => error.into_response(),
    }
}
