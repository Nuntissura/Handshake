//! WP-KERNEL-012 MT-109 FEMS memory routes: the backend surfaces the native editors
//! read (relevant-memory pack) and write (review-gated proposal) against.
//!
//! * `GET  /workspaces/{workspace_id}/memory/pack` (AC-109-2) — returns the REAL
//!   [`crate::ace::MemoryPack`] shape (`items[].memory_id` / `memory_class` /
//!   `source_refs`). The native `MemoryClient` (frontend MT-063) reads this; the
//!   response is a pinned contract so the client model can be aligned.
//! * `POST /workspaces/{workspace_id}/memory/proposals` (AC-109-3) — stores a
//!   review-gated memory-write PROPOSAL (`document_id` + selection-range + content-hash
//!   provenance REQUIRED, fail-closed on missing provenance). The proposal lands as
//!   `status='pending_review'`; there is NO path from this route to a committed memory
//!   item — a proposal can NEVER mutate memory directly.
//! * `GET /workspaces/{workspace_id}/memory/proposals` lists an explicitly bounded,
//!   deterministic workspace projection of pending-review proposals.
//! * `GET /workspaces/{workspace_id}/memory/proposals/{proposal_id}` reads the exact
//!   pending-review row back for operator/model diagnostics and correlation proof.
//! * `POST /workspaces/{workspace_id}/memory/proposals/{proposal_id}/review` performs the
//!   auditable pending-review -> approved/rejected transition.
//! * `POST /workspaces/{workspace_id}/memory/proposals/{proposal_id}/commit` accepts only an
//!   approved proposal and atomically writes the canonical `MemoryItem`, `MemoryCommitReport`,
//!   strict `MemoryPack`, and EventLedger commit receipt; FR-EVT-MEM-003 is projected from it.
//!
//! All durable writes use the embedded SurrealDB FEMS store plus durable kernel EventLedger
//! receipts; review decisions are mirrored to Flight Recorder.

use axum::{
    extract::Request,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ace::{
    FemsEntityRef, FemsSourceRef, FemsSourceRefKind, MemoryCommitReport, MemoryMutationOp,
    MemoryPack, MemoryPackBudgets, MemoryPackDeterminismMode, MemoryPolicy, MemoryWriteOp,
    MemoryWritePolicy, MemoryWriteProposal, PartialMemoryItem,
};
use crate::flight_recorder::{
    EventFilter, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType, RecorderError,
};
use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::storage::knowledge::{KnowledgeSourceKind, KnowledgeStore};
use crate::storage::surreal::SurrealDatabase;
use crate::storage::{fems_memory, StorageError};
use crate::AppState;

const HSK_HEADER_ACTOR_KIND: &str = "x-hsk-actor-kind";
const HSK_HEADER_ACTOR_ID: &str = "x-hsk-actor-id";
const HSK_HEADER_KERNEL_TASK_RUN_ID: &str = "x-hsk-kernel-task-run-id";
const HSK_HEADER_SESSION_RUN_ID: &str = "x-hsk-session-run-id";

const MEMORY_READ_CAPABILITY: &str = "memory.read";
const MEMORY_PROPOSE_CAPABILITY: &str = "memory.propose";
const MEMORY_REVIEW_CAPABILITY: &str = "memory.review";
const MEMORY_COMMIT_CAPABILITY: &str = "memory.commit";

const PROPOSAL_STATUS_PENDING_REVIEW: &str = "pending_review";
const PACK_SCHEMA_VERSION: &str = "hsk.memory_pack@0.1";

type ApiError = (StatusCode, Json<Value>);

pub fn routes(state: AppState) -> Router {
    routes_with_reconciler(state).0
}

fn routes_with_reconciler(state: AppState) -> (Router, Option<tokio::task::JoinHandle<()>>) {
    let reconciler = spawn_memory_commit_reconciler(state.clone());
    let middleware_state = state.clone();
    let router = Router::new()
        .route(
            "/workspaces/:workspace_id/memory/pack",
            get(get_memory_pack),
        )
        .route(
            "/workspaces/:workspace_id/memory/proposals",
            get(list_memory_proposals).post(create_memory_proposal),
        )
        .route(
            "/workspaces/:workspace_id/memory/proposals/:proposal_id",
            get(get_memory_proposal),
        )
        .route(
            "/workspaces/:workspace_id/memory/proposals/:proposal_id/artifact",
            get(get_memory_proposal_artifact),
        )
        .route(
            "/workspaces/:workspace_id/memory/proposals/:proposal_id/review",
            axum::routing::post(review_memory_proposal),
        )
        .route(
            "/workspaces/:workspace_id/memory/proposals/:proposal_id/commit",
            axum::routing::post(commit_memory_proposal),
        )
        .route(
            "/workspaces/:workspace_id/memory/commits/:commit_id/report",
            get(get_memory_commit_report),
        )
        .route(
            "/workspaces/:workspace_id/memory/items/count",
            get(get_committed_memory_count),
        )
        .layer(middleware::from_fn_with_state(
            middleware_state,
            authorize_memory_request,
        ))
        .with_state(state);
    (router, reconciler)
}

fn capability_for_request(method: &Method, path: &str) -> &'static str {
    if method == Method::POST && path.ends_with("/review") {
        MEMORY_REVIEW_CAPABILITY
    } else if method == Method::POST && path.ends_with("/commit") {
        MEMORY_COMMIT_CAPABILITY
    } else if method == Method::POST && path.ends_with("/memory/proposals") {
        MEMORY_PROPOSE_CAPABILITY
    } else {
        MEMORY_READ_CAPABILITY
    }
}

fn protected_resource_for_request(
    method: &Method,
    path: &str,
) -> (
    crate::storage::surreal::resource_authority::ResourceKind,
    crate::storage::surreal::resource_authority::ResourceAction,
) {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    if path.ends_with("/memory/pack") {
        (ResourceKind::MemoryPack, ResourceAction::Read)
    } else if path.ends_with("/report") {
        (ResourceKind::MemoryCommitReport, ResourceAction::Read)
    } else if path.ends_with("/items/count") {
        (ResourceKind::MemoryItemCount, ResourceAction::Read)
    } else if method == Method::POST && path.ends_with("/memory/proposals") {
        (ResourceKind::MemoryProposal, ResourceAction::Create)
    } else if method == Method::POST {
        (ResourceKind::MemoryProposal, ResourceAction::Update)
    } else {
        (ResourceKind::MemoryProposal, ResourceAction::Read)
    }
}

async fn record_memory_capability_decision(
    state: &AppState,
    ctx: Option<&crate::api::stage::CaptureContext>,
    capability_id: &'static str,
    decision_outcome: &'static str,
    workspace_id: Option<String>,
) -> Result<(), RecorderError> {
    let trace_id = Uuid::now_v7();
    let policy_decision_id = format!("native-fems-capability:{trace_id}");
    let actor_id = ctx
        .map(|ctx| ctx.actor_id.as_str())
        .unwrap_or("unauthenticated-native-client");
    let actor = if ctx.is_some() {
        FlightRecorderActor::Human
    } else {
        FlightRecorderActor::System
    };
    let mut event = FlightRecorderEvent::new(
        FlightRecorderEventType::CapabilityAction,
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

fn workspace_id_from_memory_path(path: &str) -> Option<String> {
    let mut segments = path.trim_start_matches('/').split('/');
    match (segments.next(), segments.next(), segments.next()) {
        (Some("workspaces"), Some(workspace_id), Some("memory")) if !workspace_id.is_empty() => {
            Some(workspace_id.to_owned())
        }
        _ => None,
    }
}

async fn authorize_memory_request(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let capability_id = capability_for_request(request.method(), request.uri().path());
    let workspace_id = workspace_id_from_memory_path(request.uri().path());
    let Some(workspace_id) = workspace_id else {
        return crate::api::authority::constant_denial().into_response();
    };
    let (resource_kind, action) =
        protected_resource_for_request(request.method(), request.uri().path());
    let authority = match crate::api::authority::authorize_request(
        &state,
        request.headers(),
        capability_id,
        resource_kind,
        &workspace_id,
        action,
    )
    .await
    {
        Ok(authority) => authority,
        Err(error) => {
            if record_memory_capability_decision(
                &state,
                None,
                capability_id,
                "deny",
                Some(workspace_id.clone()),
            )
            .await
            .is_err()
            {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "memory capability audit failed closed"})),
                )
                    .into_response();
            }
            return error.into_response();
        }
    };
    if request.method() == Method::POST && request.uri().path().ends_with("/commit") {
        use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
        for resource_kind in [
            ResourceKind::MemoryPack,
            ResourceKind::MemoryItem,
            ResourceKind::MemoryCommitReport,
        ] {
            if crate::api::authority::authorize_request(
                &state,
                request.headers(),
                capability_id,
                resource_kind,
                &workspace_id,
                ResourceAction::Create,
            )
            .await
            .is_err()
            {
                let _ = record_memory_capability_decision(
                    &state,
                    None,
                    capability_id,
                    "deny",
                    Some(workspace_id.clone()),
                )
                .await;
                return crate::api::authority::constant_denial().into_response();
            }
        }
    }
    let ctx = authority.capture_context();
    // Recorded under the granted login, so that this person can read the own decision.
    if state
        .surreal
        .with_record_user_scope(
            authority.record_user_scope.clone(),
            record_memory_capability_decision(
                &state,
                Some(&ctx),
                capability_id,
                "allow",
                Some(workspace_id),
            ),
        )
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "memory capability audit failed closed"})),
        )
            .into_response();
    }

    let canonical_headers = [
        (HSK_HEADER_ACTOR_KIND, ctx.actor_kind.as_str()),
        (HSK_HEADER_ACTOR_ID, ctx.actor_id.as_str()),
        (
            HSK_HEADER_KERNEL_TASK_RUN_ID,
            ctx.kernel_task_run_id.as_str(),
        ),
        (HSK_HEADER_SESSION_RUN_ID, ctx.session_run_id.as_str()),
    ];
    for (name, value) in canonical_headers {
        let Ok(value) = HeaderValue::from_str(value) else {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "native session identity could not be encoded"})),
            )
                .into_response();
        };
        request.headers_mut().insert(name, value);
    }
    state
        .surreal
        .with_record_user_scope(authority.record_user_scope, next.run(request))
        .await
}

fn spawn_memory_commit_reconciler(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    Some(runtime.spawn(async move {
        if let Err(error) = reconcile_all_memory_commit_events(&state).await {
            tracing::error!(
                target: "handshake_core::memory_api",
                error = ?error,
                "fems_memory_commit_startup_reconciliation_failed"
            );
        }
    }))
}

const MAX_MEMORY_OUTBOX_RECONCILIATION_PASSES: usize = 4;

async fn project_lifecycle_event(
    state: &AppState,
    workspace_id: &str,
    event: FlightRecorderEvent,
) -> Result<(), ApiError> {
    if let Err(error) = record_review_event_idempotent(state, event.clone()).await {
        fems_memory::record_memory_lifecycle_event_failure(
            &state.surreal,
            workspace_id,
            event.event_id,
            &format!("{error:?}"),
            false,
        )
        .await
        .map_err(storage_error)?;
        return Err(error);
    }
    fems_memory::mark_memory_lifecycle_event_published(&state.surreal, workspace_id, event.event_id)
        .await
        .map_err(storage_error)
}

async fn project_commit_event(
    state: &AppState,
    workspace_id: &str,
    event: FlightRecorderEvent,
) -> Result<(), ApiError> {
    // WP-KERNEL-012 MT-146 D-146-3. The pending listing now reports every durable un-published
    // commit-outbox row, so the causal rule that a pack-built event never precedes its commit
    // event is enforced here. Skipping is not a delivery failure: the row keeps its attempt
    // count and stays visible as pending rather than being driven toward quarantine.
    if !fems_memory::commit_event_dispatch_ready(&state.surreal, workspace_id, event.event_id)
        .await
        .map_err(storage_error)?
    {
        return Ok(());
    }
    if let Err(error) = record_review_event_idempotent(state, event.clone()).await {
        fems_memory::record_memory_commit_event_failure(
            &state.surreal,
            workspace_id,
            event.event_id,
            &format!("{error:?}"),
            false,
        )
        .await
        .map_err(storage_error)?;
        return Err(error);
    }
    fems_memory::mark_memory_commit_event_published(&state.surreal, workspace_id, event.event_id)
        .await
        .map_err(storage_error)
}

async fn reconcile_all_memory_commit_events(state: &AppState) -> Result<(), ApiError> {
    let authority = crate::api::authority::reconciliation_authority(
        state,
        MEMORY_COMMIT_CAPABILITY,
    )
    .await
    .map_err(|error| {
        tracing::error!(target: "handshake_core::memory_api", error = %error, "memory reconciliation authority denied");
        crate::api::authority::constant_denial()
    })?;
    state
        .surreal
        .with_record_user_scope(
            authority.record_user_scope.clone(),
            reconcile_all_memory_commit_events_authorized(state, &authority),
        )
        .await
}

async fn reconcile_all_memory_commit_events_authorized(
    state: &AppState,
    authority: &crate::api::authority::ReconciliationAuthority,
) -> Result<(), ApiError> {
    fems_memory::recover_missing_memory_lifecycle_outbox_events(&state.surreal)
        .await
        .map_err(storage_error)?;
    fems_memory::recover_missing_memory_commit_outbox_events(&state.surreal)
        .await
        .map_err(storage_error)?;
    let mut first_error = None;
    for _ in 0..MAX_MEMORY_OUTBOX_RECONCILIATION_PASSES {
        let lifecycle = fems_memory::list_all_pending_memory_lifecycle_events(&state.surreal, 200)
            .await
            .map_err(storage_error)?;
        let lifecycle_len = lifecycle.len();
        for (workspace_id, event) in lifecycle {
            if crate::api::authority::authorize_reconciliation_workspace(
                state,
                authority,
                &workspace_id,
                MEMORY_COMMIT_CAPABILITY,
            )
            .await
            .is_err()
            {
                continue;
            }
            if let Err(error) = project_lifecycle_event(state, &workspace_id, event).await {
                tracing::error!(
                    target: "handshake_core::memory_api",
                    workspace_id,
                    error = ?error,
                    "fems_memory_lifecycle_outbox_projection_failed"
                );
                first_error.get_or_insert(error);
            }
        }
        let pending = fems_memory::list_all_pending_memory_commit_events(&state.surreal, 200)
            .await
            .map_err(storage_error)?;
        if pending.is_empty() && lifecycle_len == 0 {
            return first_error.map_or(Ok(()), Err);
        }
        let batch_len = pending.len();
        for (workspace_id, event) in pending {
            if crate::api::authority::authorize_reconciliation_workspace(
                state,
                authority,
                &workspace_id,
                MEMORY_COMMIT_CAPABILITY,
            )
            .await
            .is_err()
            {
                continue;
            }
            if let Err(error) = project_commit_event(state, &workspace_id, event).await {
                tracing::error!(
                    target: "handshake_core::memory_api",
                    workspace_id,
                    error = ?error,
                    "fems_memory_commit_outbox_projection_failed"
                );
                first_error.get_or_insert(error);
            }
        }
        if batch_len == 0 && lifecycle_len == 0 {
            break;
        }
    }
    first_error.map_or(Ok(()), Err)
}

async fn reconcile_workspace_memory_commit_events(
    state: &AppState,
    workspace_id: &str,
) -> Result<(), ApiError> {
    let mut first_error = None;
    for _ in 0..MAX_MEMORY_OUTBOX_RECONCILIATION_PASSES {
        let lifecycle =
            fems_memory::list_pending_memory_lifecycle_events(&state.surreal, workspace_id, 200)
                .await
                .map_err(storage_error)?;
        let lifecycle_len = lifecycle.len();
        for event in lifecycle {
            if let Err(error) = project_lifecycle_event(state, workspace_id, event).await {
                first_error.get_or_insert(error);
            }
        }
        let pending =
            fems_memory::list_pending_memory_commit_events(&state.surreal, workspace_id, 200)
                .await
                .map_err(storage_error)?;
        let pending_len = pending.len();
        for event in pending {
            if let Err(error) = project_commit_event(state, workspace_id, event).await {
                first_error.get_or_insert(error);
            }
        }
        if lifecycle_len == 0 && pending_len == 0 {
            break;
        }
    }
    first_error.map_or(Ok(()), Err)
}

async fn require_published_proposal_event(
    state: &AppState,
    workspace_id: &str,
    proposal_id: &str,
) -> Result<(), ApiError> {
    let proposal = fems_memory::get_memory_proposal(&state.surreal, proposal_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| storage_error(StorageError::NotFound("memory proposal")))?;
    if proposal.workspace_id != workspace_id {
        return Err(storage_error(StorageError::NotFound("memory proposal")));
    }
    reconcile_workspace_memory_commit_events(state, workspace_id).await?;
    match fems_memory::memory_lifecycle_publication_state(
        &state.surreal,
        proposal_id,
        "FR-EVT-MEM-001",
    )
    .await
    .map_err(storage_error)?
    {
        fems_memory::MemoryLifecyclePublicationState::Published => Ok(()),
        publication_state => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "proposal_event_not_published",
                "detail": format!(
                    "review and commit are blocked until FR-EVT-MEM-001 is durably published ({publication_state:?})"
                ),
                "proposal_id": proposal_id,
            })),
        )),
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct CommittedMemoryCount {
    workspace_id: String,
    count: i64,
}

#[derive(Debug, Default, Deserialize)]
struct ProposalListQuery {
    limit: Option<u32>,
}

async fn list_memory_proposals(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<ProposalListQuery>,
) -> Result<Json<Vec<fems_memory::StoredMemoryProposal>>, ApiError> {
    if state
        .storage
        .get_workspace(&workspace_id)
        .await
        .map_err(storage_error)?
        .is_none()
    {
        return Err(storage_error(StorageError::NotFound("workspace")));
    }
    reconcile_workspace_memory_commit_events(&state, &workspace_id).await?;
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let proposals = fems_memory::list_memory_proposals(&state.surreal, &workspace_id, limit as i64)
        .await
        .map_err(storage_error)?;
    let mut visible = Vec::with_capacity(proposals.len());
    for proposal in proposals {
        if memory_proposal_sources_visible(&state, &proposal).await? {
            visible.push(proposal);
        }
    }
    Ok(Json(visible))
}

async fn get_memory_commit_report(
    State(state): State<AppState>,
    Path((workspace_id, commit_id)): Path<(String, String)>,
) -> Result<Json<MemoryCommitReport>, ApiError> {
    let report = fems_memory::get_memory_commit_report(&state.surreal, &workspace_id, &commit_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| storage_error(StorageError::NotFound("memory commit report artifact")))?;
    let proposal = fems_memory::get_memory_proposal(&state.surreal, &report.source_proposal_id)
        .await
        .map_err(storage_error)?
        .filter(|proposal| proposal.workspace_id == workspace_id)
        .ok_or_else(|| storage_error(StorageError::NotFound("memory commit report artifact")))?;
    if !memory_proposal_sources_visible(&state, &proposal).await? {
        return Err(storage_error(StorageError::NotFound(
            "memory commit report artifact",
        )));
    }
    Ok(Json(report))
}

async fn get_committed_memory_count(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
) -> Result<Json<CommittedMemoryCount>, ApiError> {
    if state
        .storage
        .get_workspace(&workspace_id)
        .await
        .map_err(storage_error)?
        .is_none()
    {
        return Err(storage_error(StorageError::NotFound("workspace")));
    }
    let items = fems_memory::list_memory_items(&state.surreal, &workspace_id)
        .await
        .map_err(storage_error)?;
    let mut count = 0i64;
    for item in items {
        let item = serde_json::from_value::<crate::ace::MemoryPackItem>(item)
            .map_err(|error| storage_error(StorageError::Serialization(error.to_string())))?;
        if memory_source_refs_visible(&state, &workspace_id, &item.source_refs).await? {
            count += 1;
        }
    }
    Ok(Json(CommittedMemoryCount {
        workspace_id,
        count,
    }))
}

async fn get_memory_proposal(
    State(state): State<AppState>,
    Path((workspace_id, proposal_id)): Path<(String, String)>,
) -> Result<Json<fems_memory::StoredMemoryProposal>, ApiError> {
    let proposal = fems_memory::get_memory_proposal(&state.surreal, &proposal_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| storage_error(StorageError::NotFound("memory proposal")))?;
    if proposal.workspace_id != workspace_id {
        return Err(storage_error(StorageError::NotFound(
            "memory proposal in workspace",
        )));
    }
    if !memory_proposal_sources_visible(&state, &proposal).await? {
        return Err(storage_error(StorageError::NotFound(
            "memory proposal in workspace",
        )));
    }
    Ok(Json(proposal))
}

async fn get_memory_proposal_artifact(
    State(state): State<AppState>,
    Path((workspace_id, proposal_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let proposal = fems_memory::get_memory_proposal(&state.surreal, &proposal_id)
        .await
        .map_err(storage_error)?
        .filter(|proposal| proposal.workspace_id == workspace_id)
        .ok_or_else(|| storage_error(StorageError::NotFound("memory proposal in workspace")))?;
    if !memory_proposal_sources_visible(&state, &proposal).await? {
        return Err(storage_error(StorageError::NotFound(
            "memory proposal in workspace",
        )));
    }
    // MT-118: a row read back from storage is by definition pre-existing, so this is the
    // read side of the same recovery the retry path performs. Resolving the artifact through
    // ONE definition keeps the existing invariant true for pre-hardening rows as well: the
    // `artifact://sha256/<hash>` that FR-EVT-MEM-001 publishes is the hash of exactly the
    // artifact this endpoint returns. Nothing is written back; the heal stays in memory.
    Ok(Json(
        fems_memory::proposal_canonical_artifact(&proposal, fems_memory::LegacyArtifactHeal::Allow)
            .value,
    ))
}

fn bad_request(detail: impl Into<String>) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "bad_request", "detail": detail.into()})),
    )
}

fn storage_error(err: StorageError) -> ApiError {
    match err {
        StorageError::Guard("HSK-MEM-SOURCE-AUTHORITY") => crate::api::authority::constant_denial(),
        StorageError::NotFound(what) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "not_found", "detail": what})),
        ),
        StorageError::Validation(detail) => bad_request(detail),
        StorageError::Conflict(detail) | StorageError::ConflictDetails { code: detail, .. } => (
            StatusCode::CONFLICT,
            Json(json!({"error": "conflict", "detail": detail})),
        ),
        other => {
            tracing::error!(
                target: "handshake_core::memory_api",
                error = %other,
                "fems_memory_api_internal_error"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "internal_error"})),
            )
        }
    }
}

fn memory_proposal_source_refs(
    proposal: &fems_memory::StoredMemoryProposal,
) -> Result<Vec<FemsSourceRef>, ApiError> {
    let artifact =
        fems_memory::proposal_canonical_artifact(proposal, fems_memory::LegacyArtifactHeal::Allow)
            .value;
    let proposal = serde_json::from_value::<MemoryWriteProposal>(artifact)
        .map_err(|error| storage_error(StorageError::Serialization(error.to_string())))?;
    if proposal.source_refs.is_empty() {
        return Err(storage_error(StorageError::Conflict(
            "memory proposal has no source references",
        )));
    }
    Ok(proposal.source_refs)
}

async fn memory_proposal_sources_visible(
    state: &AppState,
    proposal: &fems_memory::StoredMemoryProposal,
) -> Result<bool, ApiError> {
    let source_refs = memory_proposal_source_refs(proposal)?;
    memory_source_refs_visible(state, &proposal.workspace_id, &source_refs).await
}

async fn memory_source_refs_visible(
    state: &AppState,
    workspace_id: &str,
    source_refs: &[FemsSourceRef],
) -> Result<bool, ApiError> {
    if source_refs.is_empty() {
        return Ok(false);
    }
    for source_ref in source_refs {
        if source_ref.kind != FemsSourceRefKind::DocBlock
            || !memory_document_source_visible(state, workspace_id, &source_ref.id).await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn memory_document_source_visible(
    state: &AppState,
    workspace_id: &str,
    document_id: &str,
) -> Result<bool, ApiError> {
    let database = SurrealDatabase::new(state.surreal.clone());
    if let Some(document) = database
        .get_knowledge_rich_document(document_id)
        .await
        .map_err(storage_error)?
    {
        return Ok(document.workspace_id == workspace_id);
    }
    if let Some(source) = database
        .get_knowledge_source(document_id)
        .await
        .map_err(storage_error)?
    {
        if source.workspace_id != workspace_id || source.source_kind != KnowledgeSourceKind::File {
            return Ok(false);
        }
        return Ok(database
            .get_knowledge_code_file_by_source(document_id)
            .await
            .map_err(storage_error)?
            .is_some_and(|file| file.workspace_id == workspace_id));
    }
    match state
        .storage
        .get_loom_block(workspace_id, document_id)
        .await
    {
        Ok(block) => Ok(block.workspace_id == workspace_id),
        Err(StorageError::NotFound(_)) => Ok(false),
        Err(error) => Err(storage_error(error)),
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

#[derive(Debug, Clone)]
struct CanonicalActorIdentity {
    actor_id: String,
    actor_kind: &'static str,
    kernel_actor: KernelActor,
}

fn canonical_actor_identity(
    headers: &HeaderMap,
    body_actor_id: Option<&str>,
    fallback_actor_id: Option<&str>,
) -> Result<CanonicalActorIdentity, ApiError> {
    let actor_id = body_actor_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| header_str(headers, HSK_HEADER_ACTOR_ID))
        .or(fallback_actor_id)
        .ok_or_else(|| bad_request("x-hsk-actor-id is required"))?;
    if actor_id.len() > 200
        || !actor_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
    {
        return Err(bad_request(
            "actor_id must be 1..=200 safe identifier characters",
        ));
    }
    let actor_id = actor_id.to_owned();
    match header_str(headers, HSK_HEADER_ACTOR_KIND).unwrap_or("human") {
        "operator" | "human" => Ok(CanonicalActorIdentity {
            actor_id: actor_id.clone(),
            actor_kind: "operator",
            kernel_actor: KernelActor::Operator(actor_id),
        }),
        "system" | "policy" => Ok(CanonicalActorIdentity {
            actor_id: actor_id.clone(),
            actor_kind: "system",
            kernel_actor: KernelActor::System(actor_id),
        }),
        _ => Err(bad_request(
            "x-hsk-actor-kind must be human, operator, system, or policy",
        )),
    }
}

// ---------------------------------------------------------------------------
// GET /workspaces/{workspace_id}/memory/pack  (AC-109-2)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
struct PackQuery {
    /// The retrieval context key the native client keys the capsule on (echoed by the
    /// frontend `MemoryClient`). Used as the scope key when present.
    #[serde(default)]
    context: Option<String>,
    /// Explicit scope key override (takes precedence over `context`).
    #[serde(default)]
    scope_key: Option<String>,
    /// Context detail supplied by the native editor. These fields shape future retrieval but never
    /// become persistence keys and never cause a write on this GET route.
    #[serde(default)]
    document_id: Option<String>,
    #[serde(default)]
    selection_text: Option<String>,
    #[serde(default)]
    cursor_byte: Option<u64>,
}

fn validated_pack_scope(query: &PackQuery) -> Result<Option<&str>, ApiError> {
    const MAX_CONTEXT_BYTES: usize = 1_024;
    const MAX_SCOPE_KEY_BYTES: usize = 256;
    const MAX_DOCUMENT_ID_BYTES: usize = 256;
    const MAX_SELECTION_TEXT_BYTES: usize = 2_048;

    let context = query.context.as_deref().map(str::trim);
    if context.is_some_and(|value| value.len() > MAX_CONTEXT_BYTES || value.contains('\0')) {
        return Err(bad_request(
            "memory pack context must be at most 1024 bytes and contain no NUL",
        ));
    }
    let scope_key = query.scope_key.as_deref().map(str::trim);
    if scope_key.is_some_and(|value| value.len() > MAX_SCOPE_KEY_BYTES || value.contains('\0')) {
        return Err(bad_request(
            "memory pack scope_key must be at most 256 bytes and contain no NUL",
        ));
    }
    let document_id = query.document_id.as_deref().map(str::trim);
    if document_id.is_some_and(|value| value.len() > MAX_DOCUMENT_ID_BYTES || value.contains('\0'))
    {
        return Err(bad_request(
            "memory pack document_id must be at most 256 bytes and contain no NUL",
        ));
    }
    if query
        .selection_text
        .as_deref()
        .is_some_and(|value| value.len() > MAX_SELECTION_TEXT_BYTES || value.contains('\0'))
    {
        return Err(bad_request(
            "memory pack selection_text must be at most 2048 bytes and contain no NUL",
        ));
    }
    let _ = query.cursor_byte;
    Ok(scope_key
        .filter(|value| !value.is_empty())
        .or_else(|| context.filter(|value| !value.is_empty())))
}

/// Return the REAL `ace::MemoryPack` for a workspace. When no pack has been stored yet,
/// return a well-formed EMPTY pack (200) rather than a 404 so the native client never
/// mistakes an empty capsule for a missing route.
async fn get_memory_pack(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<PackQuery>,
) -> Result<Json<MemoryPack>, ApiError> {
    let scope = validated_pack_scope(&query)?;

    let workspace = state
        .storage
        .get_workspace(&workspace_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| storage_error(StorageError::NotFound("workspace")))?;

    let pack = fems_memory::get_latest_memory_pack(&state.surreal, &workspace_id, scope)
        .await
        .map_err(storage_error)?;
    if let Some(mut pack) = pack {
        let stored_hash = pack
            .compute_hash()
            .map_err(|error| storage_error(StorageError::Serialization(error.to_string())))?;
        if stored_hash != pack.memory_pack_hash {
            return Err(storage_error(StorageError::Conflict(
                "stored memory pack failed canonical hash validation",
            )));
        }
        if pack.schema_version == "fems.memory_pack@0.1" {
            // Compatibility is a response-only projection. GET is side-effect-free: migrations own
            // stored-envelope repair, so a caller cannot turn reads into UPDATE amplification.
            pack.schema_version = PACK_SCHEMA_VERSION.to_owned();
            pack.memory_pack_hash = pack
                .compute_hash()
                .map_err(|error| storage_error(StorageError::Serialization(error.to_string())))?;
        } else if pack.schema_version != PACK_SCHEMA_VERSION {
            return Err(storage_error(StorageError::Conflict(
                "stored memory pack uses an unsupported schema version",
            )));
        }
        let original_item_count = pack.items.len();
        let mut visible_items = Vec::with_capacity(original_item_count);
        for item in pack.items {
            if memory_source_refs_visible(&state, &workspace_id, &item.source_refs).await? {
                visible_items.push(item);
            }
        }
        if visible_items.len() != original_item_count {
            if visible_items.is_empty() {
                let scope_key = scope
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("");
                return Ok(Json(empty_memory_pack(&workspace, scope_key)?));
            }
            pack.items = visible_items;
            pack.token_estimate = pack
                .items
                .iter()
                .map(|item| {
                    ((item.summary.chars().count() + item.content.chars().count() + 3) / 4) as u32
                })
                .sum::<u32>()
                .min(pack.budgets.max_tokens);
            pack.warnings.clear();
            let visible_ids = pack
                .items
                .iter()
                .map(|item| item.memory_id.as_str())
                .collect::<Vec<_>>()
                .join("\0");
            pack.pack_id = deterministic_uuid_from_seed(&format!(
                "fems-visible-memory-pack:{workspace_id}:{}:{visible_ids}",
                pack.pack_id
            ))
            .to_string();
            pack.memory_pack_hash.clear();
            pack.memory_pack_hash = pack
                .compute_hash()
                .map_err(|error| storage_error(StorageError::Serialization(error.to_string())))?;
        } else {
            pack.items = visible_items;
        }
        return Ok(Json(pack));
    }

    // Return one deterministic empty projection without persisting it. Repeated reads and restarts
    // derive the same value from the canonical workspace identity, while attacker-chosen contexts
    // cannot amplify embedded-store rows through a GET.
    let scope_key = scope
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("");
    let pack = empty_memory_pack(&workspace, scope_key)?;
    Ok(Json(pack))
}

/// A well-formed empty `ace::MemoryPack` (no items) for the neutral "no relevant memory"
/// state. Carries the real shape so the client decode path is identical to a full pack.
fn empty_memory_pack(
    workspace: &crate::storage::Workspace,
    scope_key: &str,
) -> Result<MemoryPack, ApiError> {
    let workspace_uuid = Uuid::parse_str(&workspace.id)
        .map_err(|_| bad_request("workspace id is not a canonical UUID"))?;
    let scope_ref = FemsEntityRef {
        artefact_type: "workspace".to_owned(),
        artefact_id: workspace_uuid,
        selector: if scope_key.is_empty() {
            "workspace".to_owned()
        } else {
            format!("scope_key:{scope_key}")
        },
    };
    let mut pack = MemoryPack {
        schema_version: PACK_SCHEMA_VERSION.to_string(),
        pack_id: deterministic_uuid_from_seed(&format!(
            "fems-empty-pack:{}:{scope_key}",
            workspace.id
        ))
        .to_string(),
        generated_at: workspace.created_at.to_rfc3339(),
        determinism_mode: MemoryPackDeterminismMode::Strict,
        memory_policy: MemoryPolicy::WorkspaceScoped,
        scope_refs: vec![scope_ref],
        budgets: MemoryPackBudgets {
            max_tokens: 500,
            max_items: 24,
            max_items_per_type: std::collections::BTreeMap::new(),
        },
        items: Vec::new(),
        token_estimate: 0,
        memory_pack_hash: String::new(),
        warnings: Vec::new(),
    };
    pack.memory_pack_hash = pack.compute_hash().map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "memory_pack_hash_failed", "detail": error.to_string()})),
        )
    })?;
    Ok(pack)
}

// ---------------------------------------------------------------------------
// POST /workspaces/{workspace_id}/memory/proposals  (AC-109-3)
// ---------------------------------------------------------------------------

/// The Pillar 12 memory class a proposal targets (bounded vocabulary — unknown classes
/// are rejected at decode time). Mirrors the native `MemoryClass` wire strings.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ProposalClass {
    Episodic,
    Semantic,
    Procedural,
}

impl ProposalClass {
    fn wire(self) -> &'static str {
        match self {
            ProposalClass::Episodic => "episodic",
            ProposalClass::Semantic => "semantic",
            ProposalClass::Procedural => "procedural",
        }
    }
}

/// The source provenance a proposal MUST carry. Mirrors the native
/// `MemorySourceProvenance` exactly (closed field set — `deny_unknown_fields`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposalSource {
    document_id: String,
    selection_start: u64,
    selection_end: u64,
    content_hash: String,
    #[serde(default)]
    document_content_hash: Option<String>,
    #[serde(default)]
    pane_id: Option<String>,
    #[serde(default)]
    workspace_id: Option<String>,
}

/// The review-gated proposal write body. Closed field set (`deny_unknown_fields`) matching
/// the native `submit_proposal` body so unknown/free-text smuggling is rejected.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposalRequest {
    /// Stable client request identity. Current native clients that predate this field get a deterministic
    /// identity derived from the closed request body; explicit identities allow retries across processes.
    #[serde(default)]
    request_id: Option<String>,
    class: ProposalClass,
    content: String,
    source: ProposalSource,
    /// Transient full code buffer used only to authenticate a `KSRC-*` source and selected slice.
    /// This field is deliberately omitted from the stored proposal payload below.
    #[serde(default)]
    source_document_content: Option<String>,
    #[serde(default)]
    review_gated: Option<bool>,
    #[serde(default)]
    actor_id: Option<String>,
}

/// The server acknowledgement of a stored proposal (matches the native `ProposalAck`).
///
/// `PartialEq` is derived so an idempotent retry can be compared field-for-field against the first
/// acknowledgement (WP-KERNEL-012 MT-144); comparing the serialized forms instead would let a field
/// reordering pass as convergence.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
struct ProposalAck {
    proposal_id: String,
    status: String,
    created_at: chrono::DateTime<chrono::Utc>,
    flight_recorder_event_id: Uuid,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProposalReviewDecision {
    Approved,
    Rejected,
}

impl ProposalReviewDecision {
    fn wire(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProposalReviewerKind {
    User,
    Policy,
}

impl ProposalReviewerKind {
    fn wire(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Policy => "policy",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposalReviewRequest {
    decision: ProposalReviewDecision,
    reviewer_kind: ProposalReviewerKind,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct ProposalReviewAck {
    proposal_id: String,
    status: String,
    decision: ProposalReviewDecision,
    reviewer_kind: ProposalReviewerKind,
    actor_id: String,
    correlation_id: String,
    event_ledger_event_id: String,
    flight_recorder_event_id: Uuid,
    reviewed_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize)]
struct ProposalCommitAck {
    proposal_id: String,
    status: String,
    commit_id: String,
    memory_id: String,
    memory_pack_id: String,
    memory_pack_hash: String,
    commit_report: MemoryCommitReport,
    commit_report_hash: String,
    event_ledger_event_id: String,
    flight_recorder_event_id: Uuid,
    committed_at: String,
}

/// THE canonical FEMS memory-proposal request identity (WP-KERNEL-012 MT-112, AC-112-1).
///
/// SHA-256 over the domain tag `fems-memory-proposal-request-v2` + NUL, followed by
/// ELEVEN length-prefixed components (big-endian u64 byte length, then UTF-8 bytes) in
/// exactly this order:
///
///  1. `workspace_id`                            (route workspace, not trimmed)
///  2. `class.wire()`                            (not trimmed)
///  3. `content`                                 (not trimmed)
///  4. `source.document_id`                      (`str::trim`)
///  5. `source.selection_start`                  (decimal text)
///  6. `source.selection_end`                    (decimal text)
///  7. `source.content_hash`                     (`str::trim`)
///  8. `source.document_content_hash`            (`normalized_optional`)
///  9. `source.pane_id`                          (`normalized_optional`)
/// 10. `source.workspace_id`                     (`normalized_optional`)
/// 11. `sha256_hex(source_document_content)`     (absent => "")
///
/// `actor_id` is DELIBERATELY EXCLUDED. `same_logical_proposal` in
/// `storage::fems_memory` strips `actor_id` from intake replay equality because the
/// router derives it from the live native binding, so an exact retry from a later
/// authenticated session must converge on the same row. Hashing `actor_id` into the
/// identity would fork that retry into a duplicate proposal and contradict the retry
/// contract this function exists to serve. Attribution is not weakened: `actor_id`
/// stays in the stored proposal payload and in the immutable `ARTIFACT_PROPOSED`
/// EventLedger receipt (`KernelActor`), which is where attribution is authoritative.
///
/// AC-112-3 - components 8 and 11 always carry the SAME value, and that is intentional,
/// not a duplicated component. The intake gate below makes it an invariant: the
/// canonical-code branch rejects any proposal where
/// `sha256_hex(source_document_content) != source.document_content_hash`, and the
/// rich-document and Loom-reference branches reject a proposal that carries either
/// field, leaving both components "". The declarative schema contract hashes
/// `document_content_hash`
/// twice for exactly this reason - a stored proposal row never persists
/// `source_document_content`, so `document_content_hash` is the only SQL-derivable
/// expression of component 11. That second occurrence is load-bearing and is retained;
/// only the extra `actor_id` component was dropped when 0365 superseded 0345.
///
/// The canonical identity contract lives with this Rust implementation and the
/// matching fields in `storage/surreal/schema.surql`. Do NOT hand-copy this expression
/// into a third site.
fn stable_proposal_request_id(
    workspace_id: &str,
    request: &ProposalRequest,
) -> Result<String, ApiError> {
    if let Some(explicit) = request.request_id.as_deref() {
        let explicit = explicit.trim();
        if explicit.is_empty()
            || explicit.len() > 200
            || !explicit
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
        {
            return Err(bad_request(
                "request_id must be 1..=200 safe identifier characters",
            ));
        }
        return Ok(explicit.to_owned());
    }
    let mut hasher = Sha256::new();
    hasher.update(b"fems-memory-proposal-request-v2\0");
    let selection_start = request.source.selection_start.to_string();
    let selection_end = request.source.selection_end.to_string();
    let source_document_hash = request
        .source_document_content
        .as_deref()
        .map(|content| hex::encode(Sha256::digest(content.as_bytes())))
        .unwrap_or_default();
    for component in [
        workspace_id,
        request.class.wire(),
        request.content.as_str(),
        request.source.document_id.trim(),
        selection_start.as_str(),
        selection_end.as_str(),
        request.source.content_hash.trim(),
        normalized_optional(request.source.document_content_hash.as_deref()),
        normalized_optional(request.source.pane_id.as_deref()),
        normalized_optional(request.source.workspace_id.as_deref()),
        source_document_hash.as_str(),
    ] {
        let bytes = component.as_bytes();
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    Ok(format!("derived-sha256:{}", hex::encode(hasher.finalize())))
}

fn normalized_optional(value: Option<&str>) -> &str {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("")
}

fn canonical_content_hash(content: &str) -> Result<String, ApiError> {
    let canonical =
        crate::kernel::context_bundle::canonical_json_bytes(&Value::String(content.to_owned()));
    Ok(hex::encode(Sha256::digest(canonical)))
}

fn stable_proposal_id(workspace_id: &str, request_id: &str) -> String {
    deterministic_uuid_from_seed(&format!(
        "fems-memory-proposal-v2:{workspace_id}:{request_id}"
    ))
    .to_string()
}

/// Store a review-gated proposal. Fail-closed on missing provenance (`document_id` +
/// selection range + 64-hex `content_hash`). The proposal is stored as `pending_review`
/// and a durable `ARTIFACT_PROPOSED` EventLedger receipt is appended. There is NO path
/// from here to a committed memory item.
async fn create_memory_proposal(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(mut request): Json<ProposalRequest>,
) -> Result<Json<ProposalAck>, ApiError> {
    if state
        .storage
        .get_workspace(&workspace_id)
        .await
        .map_err(storage_error)?
        .is_none()
    {
        return Err(storage_error(StorageError::NotFound("workspace")));
    }

    // The router middleware replaces all caller-authored identity headers with the identity derived
    // from the live native MCP binding. The body actor is display metadata only and must never
    // override that authenticated principal.
    let actor = canonical_actor_identity(&headers, None, Some("native_editor"))?;
    request.actor_id = Some(actor.actor_id.clone());

    // Fail-closed provenance gate (AC-109-3).
    let document_id = request.source.document_id.trim();
    if document_id.is_empty() {
        return Err(bad_request(
            "proposal provenance requires a non-empty document_id",
        ));
    }
    if request.review_gated != Some(true) {
        return Err(bad_request(
            "memory proposals require review_gated=true; false or omitted gating is rejected",
        ));
    }
    if request.content.is_empty() {
        return Err(bad_request("memory proposal content must not be empty"));
    }
    if request.source.selection_end <= request.source.selection_start {
        return Err(bad_request(
            "proposal provenance selection range is invalid (selection_end <= selection_start)",
        ));
    }
    let selected_byte_len = request.source.selection_end - request.source.selection_start;
    if selected_byte_len != request.content.len() as u64 {
        return Err(bad_request(
            "proposal selection byte range must exactly match the UTF-8 content byte length",
        ));
    }
    let selection_start = i64::try_from(request.source.selection_start)
        .map_err(|_| bad_request("proposal selection_start exceeds the supported range"))?;
    let selection_end = i64::try_from(request.source.selection_end)
        .map_err(|_| bad_request("proposal selection_end exceeds the supported range"))?;
    if request.source.workspace_id.as_deref() != Some(workspace_id.as_str()) {
        return Err(bad_request(
            "proposal source.workspace_id is required and must exactly match the route workspace_id",
        ));
    }
    let content_hash = request.source.content_hash.trim();
    if !is_content_hash(content_hash) {
        return Err(bad_request(
            "proposal provenance requires a 64-char lowercase hex content_hash",
        ));
    }
    if canonical_content_hash(&request.content)? != content_hash {
        return Err(bad_request(
            "proposal content_hash does not match the canonical JSON-string SHA-256 of content",
        ));
    }
    let db = SurrealDatabase::new(state.surreal.clone());
    let document = db
        .get_knowledge_rich_document(document_id)
        .await
        .map_err(storage_error)?;
    match document {
        Some(document) => {
            if request.source.document_content_hash.is_some()
                || request.source_document_content.is_some()
            {
                return Err(bad_request(
                    "rich-document proposals must not include code-only document snapshot fields",
                ));
            }
            if document.workspace_id != workspace_id {
                return Err(bad_request(
                    "proposal provenance document does not belong to the route workspace",
                ));
            }
            let document_text =
                crate::knowledge_document::block_tree::extract_plain_text(&document.content_json);
            let start = usize::try_from(request.source.selection_start).map_err(|_| {
                bad_request("proposal selection_start exceeds the document text range")
            })?;
            let end = usize::try_from(request.source.selection_end).map_err(|_| {
                bad_request("proposal selection_end exceeds the document text range")
            })?;
            let Some(selected) = document_text.get(start..end) else {
                return Err(bad_request(
                    "proposal selection range is not a valid UTF-8 range in the canonical document",
                ));
            };
            if selected != request.content {
                return Err(bad_request(
                    "proposal content does not match the canonical document selection",
                ));
            }
        }
        None => {
            let source = db
                .get_knowledge_source(document_id)
                .await
                .map_err(storage_error)?;
            match source {
                Some(source) => {
                    if source.workspace_id != workspace_id {
                        return Err(bad_request(
                            "proposal provenance code source does not belong to the route workspace",
                        ));
                    }
                    if source.source_kind != KnowledgeSourceKind::File {
                        return Err(bad_request(
                            "proposal provenance source is not a canonical code file",
                        ));
                    }
                    if source.stale {
                        return Err(bad_request(
                            "proposal provenance code source is stale and must be re-indexed",
                        ));
                    }
                    let code_file = db
                        .get_knowledge_code_file_by_source(document_id)
                        .await
                        .map_err(storage_error)?
                        .ok_or_else(|| {
                            bad_request(
                                "proposal provenance source has no canonical code-file index record",
                            )
                        })?;
                    if code_file.workspace_id != workspace_id
                        || code_file.stale
                        || code_file.parse_status.as_str() == "failed"
                    {
                        return Err(bad_request(
                            "proposal provenance code-file index is not current and usable",
                        ));
                    }
                    if code_file.indexed_content_hash != source.content_hash {
                        return Err(bad_request(
                            "proposal provenance code source and code-file index hashes disagree",
                        ));
                    }
                    let document_content_hash = request
                        .source
                        .document_content_hash
                        .as_deref()
                        .map(str::trim)
                        .filter(|hash| is_content_hash(hash))
                        .ok_or_else(|| {
                            bad_request(
                                "canonical code proposals require source.document_content_hash",
                            )
                        })?;
                    let document_content =
                        request.source_document_content.as_deref().ok_or_else(|| {
                            bad_request("canonical code proposals require source_document_content")
                        })?;
                    let submitted_document_hash =
                        hex::encode(Sha256::digest(document_content.as_bytes()));
                    if submitted_document_hash != document_content_hash
                        || submitted_document_hash != source.content_hash
                    {
                        return Err(bad_request(
                            "proposal code snapshot hash does not match canonical KnowledgeSource content",
                        ));
                    }
                    let start = usize::try_from(request.source.selection_start).map_err(|_| {
                        bad_request("proposal selection_start exceeds the code document range")
                    })?;
                    let end = usize::try_from(request.source.selection_end).map_err(|_| {
                        bad_request("proposal selection_end exceeds the code document range")
                    })?;
                    let Some(selected) = document_content.get(start..end) else {
                        return Err(bad_request(
                            "proposal selection range is not a valid UTF-8 range in the canonical code document",
                        ));
                    };
                    if selected != request.content {
                        return Err(bad_request(
                            "proposal content does not match the canonical code document selection",
                        ));
                    }
                }
                None => {
                    // BlockRef/NodeRef selections deliberately carry a canonical Loom address rather
                    // than materialized block text. Accept that address only when the referenced block
                    // exists in this exact workspace; arbitrary loom:// strings remain rejected.
                    // AC-112-5: `document_id` is CLIENT-SUPPLIED PROVENANCE being
                    // validated, not the route resource. The route resource is the
                    // workspace, and it is checked at the top of this handler where a
                    // missing workspace is (and stays) 404. Once we are here the
                    // document_id has resolved to no rich document, no canonical code
                    // source and no Loom block, which is the same fail-closed
                    // provenance rejection every other gate in this handler answers
                    // with 400. Letting `StorageError::NotFound` reach `storage_error`
                    // returned 404 and made "your provenance is bad" indistinguishable
                    // from "this workspace is gone", so the provenance rejection is
                    // normalized to 400 here. Fail-closed behavior is unchanged -
                    // nothing is stored either way; only the status contract is fixed.
                    let loom_block = match state
                        .storage
                        .get_loom_block(&workspace_id, document_id)
                        .await
                    {
                        Ok(block) => block,
                        Err(StorageError::NotFound(_)) => {
                            // WP-KERNEL-012 MT-146 D-146-1. Provenance can also fail to resolve
                            // because the route workspace was deleted while this request was in
                            // flight: the cascade takes the workspace's rich documents, code
                            // sources and Loom blocks with it, so every provenance lookup above
                            // misses. That is the route resource disappearing, not bad
                            // provenance, and this handler's contract answers a missing workspace
                            // with 404. Re-check before falling back to the 400.
                            if state
                                .storage
                                .get_workspace(&workspace_id)
                                .await
                                .map_err(storage_error)?
                                .is_none()
                            {
                                return Err(storage_error(StorageError::NotFound("workspace")));
                            }
                            return Err(bad_request(
                                "proposal provenance document_id does not resolve to a rich document, a canonical code source, or a Loom block in this workspace",
                            ));
                        }
                        Err(other) => return Err(storage_error(other)),
                    };
                    let canonical_ref = format!("loom://{document_id}");
                    if loom_block.workspace_id != workspace_id
                        || request.source_document_content.is_some()
                        || request.source.document_content_hash.is_some()
                        || request.source.selection_start != 0
                        || request.source.selection_end != canonical_ref.len() as u64
                        || request.content != canonical_ref
                    {
                        return Err(bad_request(
                            "Loom reference proposal must carry the exact canonical whole-block address",
                        ));
                    }
                }
            }
        }
    }

    let request_id = stable_proposal_request_id(&workspace_id, &request)?;
    let proposal_id = stable_proposal_id(&workspace_id, &request_id);
    // The commit is downstream + review-gated: the server ALWAYS records the proposal as
    // pending review and never trusts a client flag to bypass the gate.
    let review_gated = true;

    // The embedded store persists microseconds. Normalize before hashing/storing so the
    // content-addressed proposal artifact and durable proposal row retain one byte-identical instant.
    let created_at = chrono::DateTime::from_timestamp_micros(chrono::Utc::now().timestamp_micros())
        .ok_or_else(|| {
            storage_error(StorageError::Serialization("invalid proposal time".into()))
        })?;
    let kernel_task_run_id = header_str(&headers, HSK_HEADER_KERNEL_TASK_RUN_ID)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("native-editor-fems-propose-{workspace_id}"));
    let session_run_id = header_str(&headers, HSK_HEADER_SESSION_RUN_ID)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "native-editor-session".to_string());
    let workspace_uuid =
        Uuid::parse_str(&workspace_id).map_err(|_| bad_request("workspace id is not a UUID"))?;
    let scope_refs = vec![FemsEntityRef {
        artefact_type: "workspace".to_owned(),
        artefact_id: workspace_uuid,
        selector: "self".to_owned(),
    }];
    let source_refs = vec![FemsSourceRef {
        kind: FemsSourceRefKind::DocBlock,
        id: document_id.to_owned(),
        hash: Some(content_hash.to_owned()),
        selector: Some(format!("bytes:{selection_start}-{selection_end}")),
        created_at: Some(created_at.to_rfc3339()),
        classification: Some("low".to_owned()),
    }];
    let canonical_proposal = MemoryWriteProposal {
        schema_version: "hsk.memory_write_proposal@0.1".to_owned(),
        proposal_id: proposal_id.clone(),
        created_at: created_at.to_rfc3339(),
        created_by_job_id: kernel_task_run_id.clone(),
        scope_refs: scope_refs.clone(),
        source_refs: source_refs.clone(),
        policy: MemoryWritePolicy {
            allow_procedural: request.class == ProposalClass::Procedural,
            require_human_review: true,
            max_ops: 1,
        },
        ops: vec![MemoryWriteOp {
            op: MemoryMutationOp::Add,
            temp_id: Some("m1".to_owned()),
            memory_id: None,
            item: PartialMemoryItem {
                memory_class: Some(request.class.wire().to_owned()),
                item_type: Some(
                    match request.class {
                        ProposalClass::Procedural => "tool_protocol",
                        ProposalClass::Episodic => "intent",
                        ProposalClass::Semantic => "fact",
                    }
                    .to_owned(),
                ),
                scope_refs: Some(scope_refs),
                content: Some(request.content.clone()),
                confidence: Some(1.0),
                trust_level: Some("user_asserted".to_owned()),
                provenance: Some(crate::ace::MemoryItemProvenance {
                    source_refs,
                    created_by_job_id: kernel_task_run_id.clone(),
                }),
                classification: Some("low".to_owned()),
                ..PartialMemoryItem::default()
            },
            rationale: "Editor selection proposed from source_refs[0]".to_owned(),
            confidence: 1.0,
            requires_review: true,
        }],
    };
    let canonical_artifact = serde_json::to_value(&canonical_proposal)
        .map_err(|error| storage_error(StorageError::Serialization(error.to_string())))?;
    let proposal_payload = json!({
        "_canonical_artifact": canonical_artifact,
        "proposal_id": proposal_id,
        "request_id": request_id,
        "workspace_id": workspace_id,
        "class": request.class.wire(),
        "content": request.content,
        "source": request.source,
        "review_gated": review_gated,
        "status": PROPOSAL_STATUS_PENDING_REVIEW,
        "actor_id": actor.actor_id,
    });

    let stored = fems_memory::StoredMemoryProposal {
        proposal_id: proposal_id.clone(),
        request_id: request_id.clone(),
        workspace_id: workspace_id.clone(),
        document_id: document_id.to_string(),
        selection_start,
        selection_end,
        content_hash: content_hash.to_string(),
        memory_class: request.class.wire().to_string(),
        status: PROPOSAL_STATUS_PENDING_REVIEW.to_string(),
        review_gated,
        created_at,
        proposal: proposal_payload.clone(),
    };

    // Durable EventLedger receipt (embedded SurrealDB authority path). A review-gated
    // proposal is an ARTIFACT_PROPOSED event — it is explicitly NOT a commit.
    let correlation_id = format!("fems-memory-proposal:{proposal_id}");
    let receipt = NewKernelEvent::builder(
        kernel_task_run_id,
        session_run_id,
        KernelEventType::ArtifactProposed,
        actor.kernel_actor,
    )
    .aggregate("fems_memory_proposal", proposal_id.clone())
    .idempotency_key(format!("fems-memory-proposal:{proposal_id}"))
    .correlation_id(correlation_id)
    .source_component("fems_memory_proposal_intake")
    .payload(json!({
        "receipt_kind": "fems_memory_write_proposal",
        "proposal_id": proposal_id,
        "workspace_id": workspace_id,
        "document_id": document_id,
        "selection_start": selection_start,
        "selection_end": selection_end,
        "content_hash": content_hash,
        "memory_class": request.class.wire(),
        "review_gated": review_gated,
        "status": PROPOSAL_STATUS_PENDING_REVIEW,
        "never_editor_direct": true,
    }))
    .build()
    .map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "receipt_build_failed", "detail": err.to_string()})),
        )
    })?;

    let stored = fems_memory::insert_memory_proposal_with_receipt(&state.surreal, &stored, receipt)
        .await
        .map_err(storage_error)?;
    // An identical user retry is the explicit recovery signal for a quarantined projection. The
    // immutable proposal/outbox identity remains unchanged; only its bounded delivery attempts reset.
    fems_memory::requeue_quarantined_memory_lifecycle_event(
        &state.surreal,
        &stored.proposal_id,
        "FR-EVT-MEM-001",
    )
    .await
    .map_err(storage_error)?;
    reconcile_workspace_memory_commit_events(&state, &workspace_id).await?;
    match fems_memory::memory_lifecycle_publication_state(
        &state.surreal,
        &stored.proposal_id,
        "FR-EVT-MEM-001",
    )
    .await
    .map_err(storage_error)?
    {
        fems_memory::MemoryLifecyclePublicationState::Published => {}
        publication_state => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "error": "flight_recorder_event_not_published",
                    "detail": format!(
                        "FR-EVT-MEM-001 is not durably published ({publication_state:?})"
                    ),
                    "proposal_id": stored.proposal_id,
                })),
            ));
        }
    }

    Ok(Json(ProposalAck {
        proposal_id: stored.proposal_id.clone(),
        status: stored.status,
        created_at: stored.created_at,
        flight_recorder_event_id: deterministic_uuid_from_seed(&format!(
            "fems-memory-proposal-event:{}",
            stored.proposal_id
        )),
    }))
}

async fn review_memory_proposal(
    State(state): State<AppState>,
    Path((workspace_id, proposal_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<ProposalReviewRequest>,
) -> Result<Json<ProposalReviewAck>, ApiError> {
    let actor = canonical_actor_identity(&headers, None, None)?;
    match (request.reviewer_kind, actor.actor_kind) {
        (ProposalReviewerKind::User, "operator") | (ProposalReviewerKind::Policy, "system") => {}
        (ProposalReviewerKind::User, _) => {
            return Err(bad_request(
                "reviewer_kind=user requires a human/operator actor",
            ))
        }
        (ProposalReviewerKind::Policy, _) => {
            return Err(bad_request(
                "reviewer_kind=policy requires a system/policy actor",
            ))
        }
    }
    let reason = match request.reason {
        Some(reason) => {
            let reason = reason.trim();
            if reason.is_empty() || reason.len() > 1000 {
                return Err(bad_request(
                    "review reason, when present, must be 1..=1000 bytes",
                ));
            }
            Some(reason.to_owned())
        }
        None => None,
    };
    require_published_proposal_event(&state, &workspace_id, &proposal_id).await?;
    let correlation_id = format!("fems-memory-proposal-review:{proposal_id}");
    let kernel_task_run_id = header_str(&headers, HSK_HEADER_KERNEL_TASK_RUN_ID)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("native-editor-fems-review-{workspace_id}"));
    let session_run_id = header_str(&headers, HSK_HEADER_SESSION_RUN_ID)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "native-editor-session".to_owned());
    let receipt = NewKernelEvent::builder(
        kernel_task_run_id,
        session_run_id,
        match request.decision {
            ProposalReviewDecision::Approved => KernelEventType::PromotionAccepted,
            ProposalReviewDecision::Rejected => KernelEventType::PromotionRejected,
        },
        actor.kernel_actor.clone(),
    )
    .aggregate("fems_memory_proposal", proposal_id.clone())
    .idempotency_key(format!("fems-memory-proposal-review:{proposal_id}"))
    .correlation_id(correlation_id.clone())
    .source_component("fems_memory_proposal_review")
    .payload(json!({"proposal_id": proposal_id, "decision": request.decision.wire()}))
    .build()
    .map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "receipt_build_failed", "detail": err.to_string()})),
        )
    })?;
    let review = fems_memory::MemoryProposalReview {
        decision: request.decision.wire().to_owned(),
        reviewer_kind: request.reviewer_kind.wire().to_owned(),
        actor_kind: actor.actor_kind.to_owned(),
        actor_id: actor.actor_id.clone(),
        reason,
        correlation_id: correlation_id.clone(),
    };
    let transition = fems_memory::review_memory_proposal_with_receipt(
        &state.surreal,
        &workspace_id,
        &proposal_id,
        &review,
        receipt,
    )
    .await
    .map_err(storage_error)?;

    let event_id =
        deterministic_uuid_from_seed(&format!("fems-memory-proposal-review-event:{proposal_id}"));
    reconcile_workspace_memory_commit_events(&state, &workspace_id).await?;

    Ok(Json(ProposalReviewAck {
        proposal_id,
        status: transition.proposal.status,
        decision: request.decision,
        reviewer_kind: request.reviewer_kind,
        actor_id: actor.actor_id,
        correlation_id,
        event_ledger_event_id: transition.receipt.event_id,
        flight_recorder_event_id: event_id,
        reviewed_at: transition.reviewed_at,
    }))
}

async fn commit_memory_proposal(
    State(state): State<AppState>,
    Path((workspace_id, proposal_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<ProposalCommitAck>, ApiError> {
    let actor = canonical_actor_identity(&headers, None, None)?;
    require_published_proposal_event(&state, &workspace_id, &proposal_id).await?;
    let kernel_task_run_id = header_str(&headers, HSK_HEADER_KERNEL_TASK_RUN_ID)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("native-editor-fems-commit-{workspace_id}"));
    let session_run_id = header_str(&headers, HSK_HEADER_SESSION_RUN_ID)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| "native-editor-session".to_owned());
    let receipt = NewKernelEvent::builder(
        kernel_task_run_id,
        session_run_id,
        KernelEventType::ArtifactStored,
        actor.kernel_actor.clone(),
    )
    .aggregate("fems_memory_commit", proposal_id.clone())
    .idempotency_key(format!("fems-memory-commit:{proposal_id}"))
    .correlation_id(format!("fems-memory-proposal:{proposal_id}"))
    .source_component("fems_memory_proposal_commit")
    .payload(json!({"proposal_id": proposal_id}))
    .build()
    .map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "receipt_build_failed", "detail": error.to_string()})),
        )
    })?;
    let committed = fems_memory::commit_memory_proposal_with_receipt(
        &state.surreal,
        &workspace_id,
        &proposal_id,
        receipt,
    )
    .await
    .map_err(storage_error)?;
    let memory_id = committed
        .commit_report
        .applied_ops
        .first()
        .map(|operation| operation.memory_id.clone())
        .ok_or_else(|| {
            storage_error(StorageError::Conflict(
                "memory commit report has no applied operation",
            ))
        })?;
    let event_id = committed.flight_recorder_event.event_id;
    let committed_at = committed.flight_recorder_event.timestamp;
    // A successful response means the durable outbox has been projected. If Flight Recorder is
    // unavailable, the authoritative SurrealDB commit remains recoverable and this request fails
    // honestly; the startup projector retries it after process restart.
    reconcile_workspace_memory_commit_events(&state, &workspace_id).await?;

    Ok(Json(ProposalCommitAck {
        proposal_id,
        status: committed.proposal.status,
        commit_id: committed.commit_report.commit_id.clone(),
        memory_id,
        memory_pack_id: committed.memory_pack.pack_id.clone(),
        memory_pack_hash: committed.memory_pack.memory_pack_hash.clone(),
        commit_report: committed.commit_report,
        commit_report_hash: committed.commit_report_hash,
        event_ledger_event_id: committed.receipt.event_id,
        flight_recorder_event_id: event_id,
        committed_at: committed_at.to_rfc3339(),
    }))
}

fn deterministic_uuid_from_seed(seed: &str) -> Uuid {
    let digest = Sha256::digest(seed.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn same_review_event(left: &FlightRecorderEvent, right: &FlightRecorderEvent) -> bool {
    left.event_id == right.event_id
        && left.trace_id == right.trace_id
        // The store and the recorder persist timestamps at microsecond precision. Compare the exact persisted
        // instant rather than chrono's unused sub-microsecond component so a read-back retry is stable.
        && left.timestamp.timestamp_micros() == right.timestamp.timestamp_micros()
        && left.actor == right.actor
        && left.actor_id == right.actor_id
        && left.event_type == right.event_type
        && left.job_id == right.job_id
        && left.workflow_id == right.workflow_id
        && left.model_id == right.model_id
        && left.model_session_id == right.model_session_id
        && left.wsids == right.wsids
        && left.activity_span_id == right.activity_span_id
        && left.session_span_id == right.session_span_id
        && left.capability_id == right.capability_id
        && left.policy_decision_id == right.policy_decision_id
        && left.payload == right.payload
}

async fn record_review_event_idempotent(
    state: &AppState,
    event: FlightRecorderEvent,
) -> Result<(), ApiError> {
    let existing = state
        .flight_recorder
        .list_events(EventFilter {
            event_id: Some(event.event_id),
            ..EventFilter::default()
        })
        .await
        .map_err(flight_recorder_error)?;
    if let Some(existing) = existing.first() {
        return if same_review_event(existing, &event) {
            Ok(())
        } else {
            Err(storage_error(StorageError::Conflict(
                "flight recorder review event identity is bound to different evidence",
            )))
        };
    }
    if let Err(write_error) = state.flight_recorder.record_event(event.clone()).await {
        let existing = state
            .flight_recorder
            .list_events(EventFilter {
                event_id: Some(event.event_id),
                ..EventFilter::default()
            })
            .await
            .map_err(flight_recorder_error)?;
        if existing
            .first()
            .is_some_and(|existing| same_review_event(existing, &event))
        {
            return Ok(());
        }
        return Err(flight_recorder_error(write_error));
    }
    // The caller marks the publication as done, so the row has to be in the store first.
    state
        .flight_recorder
        .confirm_recorded(event.event_id)
        .await
        .map_err(flight_recorder_error)
}

fn flight_recorder_error(error: RecorderError) -> ApiError {
    tracing::error!(
        target: "handshake_core::memory_api",
        error = %error,
        "fems_memory_review_flight_recorder_error"
    );
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "flight_recorder_error"})),
    )
}

/// A content hash is provenance-valid iff it is exactly 64 lowercase hex chars (the loom
/// canonical SHA-256 primitive the native editor produces).
fn is_content_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}
