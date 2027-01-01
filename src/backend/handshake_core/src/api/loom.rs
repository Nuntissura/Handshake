use crate::flight_recorder::{
    EventFilter, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
};
use crate::loom_fs::{
    materialize_loom_asset, read_loom_asset_bytes, resolve_handshake_root,
};
use crate::knowledge_document::backlink::{content_tags, normalize_tag_name, ContentTag};
use crate::models::ErrorResponse;
use crate::storage::block_view_outbox;
use crate::storage::{
    Asset, BlockViewDefinition, BlockViewRecord, BlockViewResults,
    CompensateLoomCanvasStageCard, LoomBlock, LoomBlockContentType, LoomBlockDerived,
    LoomBlockMutationReceipt, LoomBlockUpdate, LoomCanvasBoard, LoomCanvasBoardView,
    LoomCanvasPlacement, LoomCanvasPlacementRemovalReceipt, LoomCanvasPlacementUpdate,
    LoomCanvasStageProvenance, LoomCanvasVisualEdge, LoomEdge, LoomEdgeCreatedBy, LoomEdgeType,
    LoomGraphSearchResult, LoomSearchFilters, LoomSearchSourceKind, LoomViewFilters,
    LoomViewResponse, LoomViewType, LoomVisualDebugSnapshot, NewAsset, NewLoomBlock,
    NewLoomCanvasPlacement, NewLoomCanvasStageCard, NewLoomEdge, PreviewStatus,
    QuickSwitcherRecent, QuickSwitcherRecentInput, StorageCapabilityStore, StorageError,
    WriteActorKind, WriteContext, LOOM_CANVAS_STAGE_PROVENANCE_SCHEMA,
};
use crate::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, WorkspaceScopeRef,
};
use crate::AppState;
use axum::{
    extract::{
        rejection::JsonRejection, DefaultBodyLimit, Extension, FromRequestParts, Path, Query,
        Request, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post, put},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::str::FromStr;
use std::time::{Duration, Instant};
use tracing::Instrument;
use uuid::Uuid;

type ApiError = (StatusCode, Json<ErrorResponse>);
type ApiResult<T> = Result<T, ApiError>;

/// The largest file `POST /workspaces/:workspace_id/loom/import` takes.
pub const LOOM_IMPORT_MAX_BYTES: usize = 64 * 1024 * 1024;
/// The base64 of the largest file plus the JSON around it.
const LOOM_IMPORT_MAX_JSON_BYTES: usize = LOOM_IMPORT_MAX_BYTES.div_ceil(3) * 4 + 64 * 1024;
pub(crate) const LOOM_IMPORT_TOO_LARGE: &str = "HSK-413-LOOM-IMPORT: a file can be at most 64 MiB";
/// Large imports hold the whole file in memory more than once, so only this many run at a time.
static LARGE_IMPORTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
/// A posted body longer than this is a large import. The size of an intake item's file is not known
/// before it is looked up, so each of those counts as one.
const LARGE_IMPORT_B64_BYTES: usize = 8 * 1024 * 1024;

fn import_too_large() -> ApiError {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(ErrorResponse {
            error: LOOM_IMPORT_TOO_LARGE,
        }),
    )
}

const DEFAULT_LOOM_GRAPH_DEPTH: u32 = 3;
const MAX_LOOM_GRAPH_DEPTH: u32 = 8;

fn bad_request(code: &'static str) -> ApiError {
    (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: code }))
}

fn not_found(code: &'static str) -> ApiError {
    (StatusCode::NOT_FOUND, Json(ErrorResponse { error: code }))
}

fn internal_error(err: impl std::fmt::Display) -> ApiError {
    tracing::error!(target: "handshake_core", error = %err, "loom_api_error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: "HSK-500-LOOM",
        }),
    )
}

fn map_storage_error(err: StorageError) -> ApiError {
    match err {
        StorageError::NotFound(code) => not_found(code),
        StorageError::Conflict(code) | StorageError::ConflictDetails { code, .. } => {
            (StatusCode::CONFLICT, Json(ErrorResponse { error: code }))
        }
        StorageError::Guard("HSK-403-PROTECTED-RESOURCE") => (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        ),
        StorageError::Guard(_) | StorageError::Validation("HSK-403-SILENT-EDIT") => (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-SILENT-EDIT",
            }),
        ),
        StorageError::Validation(_) => bad_request("HSK-400-LOOM-VALIDATION"),
        other => internal_error(other),
    }
}

async fn ensure_workspace_exists(state: &AppState, workspace_id: &str) -> ApiResult<()> {
    match state.storage.get_workspace(workspace_id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(not_found("workspace_not_found")),
        Err(err) => Err(map_storage_error(err)),
    }
}

async fn loom_create_authority(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};

    let (mut parts, body) = request.into_parts();
    let workspace_id = match Path::<std::collections::HashMap<String, String>>::from_request_parts(
        &mut parts, &state,
    )
    .await
    {
        Ok(Path(params)) => match params.get("workspace_id") {
            Some(workspace_id) if !workspace_id.is_empty() => workspace_id.clone(),
            _ => return crate::api::authority::constant_denial().into_response(),
        },
        Err(_) => return crate::api::authority::constant_denial().into_response(),
    };
    let authority = match crate::api::authority::authorize_request(
        &state,
        &parts.headers,
        "fs.write",
        ResourceKind::Workspace,
        &workspace_id,
        ResourceAction::Create,
    )
    .await
    {
        Ok(authority) => authority,
        Err(error) => return error.into_response(),
    };
    let scope = authority.record_user_scope.clone();
    // Loom scoped publications require the session receipt principal
    // (prepare_scoped_loom_event, event_ledger.rs); bind the same principal
    // LoomAccount::session_actor / open_daily_journal bind for this authority.
    let receipt_actor = match authority.actor_kind.as_str() {
        "system" => crate::kernel::KernelActor::System(authority.actor_id.clone()),
        _ => crate::kernel::KernelActor::Operator(authority.actor_id.clone()),
    };
    let mut request = Request::from_parts(parts, body);
    request.extensions_mut().insert(authority);
    state
        .surreal
        .with_record_user_scope(
            scope,
            crate::storage::surreal::event_ledger::with_loom_session_receipt(
                receipt_actor,
                workspace_id,
                next.run(request),
            ),
        )
        .await
}

pub fn routes(state: AppState) -> Router {
    spawn_block_view_reconciler(state.clone());
    Router::new()
        // Loom blocks
        .route(
            "/workspaces/:workspace_id/loom/blocks",
            post(create_loom_block_authenticated).route_layer(middleware::from_fn_with_state(
                state.clone(),
                loom_create_authority,
            )),
        )
        .route(
            "/workspaces/:workspace_id/loom/journals/:journal_date",
            put(open_daily_journal),
        )
        .route(
            "/workspaces/:workspace_id/loom/blocks/:block_id",
            get(get_loom_block)
                .patch(patch_loom_block_authenticated)
                .delete(delete_loom_block_authenticated),
        )
        .route(
            "/workspaces/:workspace_id/loom/blocks/:block_id/metrics/recompute",
            post(recompute_loom_block_metrics_authenticated),
        )
        // MT-177: ProjectKnowledgeIndex/EventLedger authority bridge
        .route(
            "/workspaces/:workspace_id/loom/blocks/:block_id/knowledge",
            get(get_loom_block_knowledge_bridge_authenticated),
        )
        // MT-258: note transclusion read-through. Resolves a block to its SOURCE
        // rich document (loom_blocks.document_id -> knowledge_rich_documents) so
        // an embedding host doc renders the source content WITHOUT copying it.
        .route(
            "/workspaces/:workspace_id/loom/blocks/:block_id/transclusion",
            get(get_loom_block_transclusion_authenticated),
        )
        // MT-183: reorderable Pins grid ordinal
        .route(
            "/workspaces/:workspace_id/loom/blocks/:block_id/pin-order",
            axum::routing::put(set_loom_block_pin_order_authenticated),
        )
        // WP-KERNEL-012 MT-024 FAIL_V2: single atomic pin removal (clear pin_order
        // + unpin + durable receipt in one transaction). Collapses the old
        // two-call remove flow so no partial persisted state is possible.
        .route(
            "/workspaces/:workspace_id/loom/blocks/:block_id/remove-pin",
            axum::routing::post(remove_loom_block_pin),
        )
        // MT-188: navigation breadcrumbs across the entity spine
        .route(
            "/workspaces/:workspace_id/loom/blocks/:block_id/breadcrumbs",
            get(get_loom_block_breadcrumbs),
        )
        // MT-178: backlinks (linked, with context) + unlinked mentions
        .route(
            "/workspaces/:workspace_id/loom/blocks/:block_id/backlinks",
            get(get_loom_block_backlinks),
        )
        .route(
            "/workspaces/:workspace_id/loom/blocks/:block_id/unlinked-mentions",
            get(scan_loom_block_unlinked_mentions),
        )
        // MT-181: folder tree + color labels + sort modes
        .route(
            "/workspaces/:workspace_id/loom/folders",
            get(list_loom_folders).post(create_loom_folder),
        )
        .route(
            "/workspaces/:workspace_id/loom/folders/:folder_id",
            get(get_loom_folder)
                .patch(update_loom_folder)
                .delete(delete_loom_folder),
        )
        .route(
            "/workspaces/:workspace_id/loom/folders/:folder_id/blocks",
            get(list_loom_folder_blocks),
        )
        .route(
            "/workspaces/:workspace_id/loom/folders/:folder_id/blocks/:block_id",
            axum::routing::put(add_block_to_loom_folder).delete(remove_block_from_loom_folder),
        )
        // MT-184/185: wiki projection compiler + editable overlay.
        // MT-241/242/243 (project wiki compile layer): GET list serves every
        // page WITH its staleness verdict; bootstrap/drift-check/fanout are
        // the compile, drift, and incremental-regeneration surfaces.
        .route(
            "/workspaces/:workspace_id/loom/wiki",
            get(list_loom_wiki_pages).post(compile_loom_wiki_projection),
        )
        .route(
            "/workspaces/:workspace_id/loom/wiki/bootstrap",
            post(bootstrap_project_wiki),
        )
        .route(
            "/workspaces/:workspace_id/loom/wiki/drift-check",
            post(project_wiki_drift_check),
        )
        .route(
            "/workspaces/:workspace_id/loom/wiki/fanout",
            post(project_wiki_fanout),
        )
        .route(
            "/workspaces/:workspace_id/loom/wiki/:projection_id",
            get(get_loom_wiki_projection).delete(delete_loom_wiki_projection),
        )
        .route(
            "/workspaces/:workspace_id/loom/wiki/:projection_id/regenerate",
            post(regenerate_loom_wiki_projection),
        )
        .route(
            "/workspaces/:workspace_id/loom/wiki/:projection_id/stale",
            get(loom_wiki_projection_stale),
        )
        .route(
            "/workspaces/:workspace_id/loom/wiki/:projection_id/overlays",
            get(list_loom_wiki_overlays).post(add_loom_wiki_overlay),
        )
        .route(
            "/workspaces/:workspace_id/loom/wiki-overlays/:overlay_id",
            delete(delete_loom_wiki_overlay),
        )
        // MT-187: markdown import boundary (vault never authority)
        .route(
            "/workspaces/:workspace_id/loom/import/markdown",
            post(import_markdown_to_loom),
        )
        // MT-182: tag hubs (tags as first-class blocks) + nested tags
        .route(
            "/workspaces/:workspace_id/loom/tags",
            get(list_loom_tag_hubs),
        )
        .route(
            "/workspaces/:workspace_id/loom/tags/resolve-name",
            get(resolve_loom_tag_name),
        )
        .route(
            "/workspaces/:workspace_id/loom/tags/:tag_block_id",
            get(get_loom_tag_hub),
        )
        .route(
            "/workspaces/:workspace_id/loom/tags/:tag_block_id/blocks",
            get(list_loom_blocks_for_tag),
        )
        // Loom edges
        .route(
            "/workspaces/:workspace_id/loom/edges",
            post(create_loom_edge_authenticated),
        )
        .route(
            "/workspaces/:workspace_id/loom/edges/:edge_id",
            delete(delete_loom_edge),
        )
        // Import + assets
        .route(
            "/workspaces/:workspace_id/loom/import",
            post(import_loom_asset_authenticated)
                .layer(DefaultBodyLimit::max(LOOM_IMPORT_MAX_JSON_BYTES)),
        )
        .route(
            "/workspaces/:workspace_id/assets/:asset_id",
            get(get_asset_metadata),
        )
        .route(
            "/workspaces/:workspace_id/assets/:asset_id/content",
            get(get_asset_content),
        )
        .route(
            "/workspaces/:workspace_id/assets/:asset_id/thumbnail",
            get(get_asset_thumbnail),
        )
        // MT-259 MediaCacheTiers: tier state + visible retry queue
        .route(
            "/workspaces/:workspace_id/assets/:asset_id/tiers",
            get(list_asset_tiers),
        )
        .route(
            "/workspaces/:workspace_id/assets/:asset_id/tiers/:tier/retry",
            post(retry_asset_tier),
        )
        // MT-259 GAP-LM-244a: backend album/slideshow list-source
        .route(
            "/workspaces/:workspace_id/loom/collections",
            post(create_loom_collection),
        )
        .route(
            "/workspaces/:workspace_id/loom/collections/:collection_id",
            get(get_loom_collection),
        )
        .route(
            "/workspaces/:workspace_id/loom/collections/:collection_id/order",
            put(set_loom_collection_order),
        )
        // Views + search
        .route(
            "/workspaces/:workspace_id/loom/views/:view_type",
            get(query_loom_view_authenticated),
        )
        .route(
            "/workspaces/:workspace_id/loom/graph/traverse",
            get(traverse_loom_graph_authenticated),
        )
        // MT-179 local graph neighborhood (undirected, filters/depth/stale/citations)
        .route(
            "/workspaces/:workspace_id/loom/graph/local",
            get(local_loom_graph),
        )
        // MT-180 global project graph (performance limits + hub suppression)
        .route(
            "/workspaces/:workspace_id/loom/graph/global",
            get(global_loom_graph),
        )
        .route(
            "/workspaces/:workspace_id/loom/metrics/recompute",
            post(recompute_all_loom_metrics_authenticated),
        )
        .route(
            "/workspaces/:workspace_id/loom/search",
            get(search_loom_blocks_authenticated),
        )
        // MT-191: bounded backend visual-debug snapshot for Loom navigation state.
        .route(
            "/workspaces/:workspace_id/loom/visual-debug",
            get(loom_visual_debug_snapshot),
        )
        .route(
            "/workspaces/:workspace_id/loom/graph-search",
            get(search_loom_graph_authenticated),
        )
        // MT-264: LoomSearchV2 -- store-native, graph-blended hybrid search
        // (full-text + trigram similarity + vector kNN). Supersedes/extends the MT-258/250
        // workspace search entrypoint.
        .route(
            "/workspaces/:workspace_id/loom/search-v2",
            post(loom_search_v2_authenticated),
        )
        .route(
            "/workspaces/:workspace_id/loom/quick-switcher/recents",
            get(list_quick_switcher_recents).post(record_quick_switcher_recent),
        )
        // MT-260: AI Loom jobs (auto-tag / auto-caption / link-suggest). Every
        // suggestion is a PENDING proposal requiring confirm-to-promote.
        .route(
            "/workspaces/:workspace_id/loom/ai-jobs",
            post(run_loom_ai_job),
        )
        .route(
            "/workspaces/:workspace_id/loom/ai-jobs/:job_id/accept-all",
            post(accept_all_loom_ai_suggestions),
        )
        .route(
            "/workspaces/:workspace_id/loom/ai-suggestions",
            get(list_loom_ai_suggestions),
        )
        .route(
            "/workspaces/:workspace_id/loom/ai-suggestions/:suggestion_id/accept",
            post(accept_loom_ai_suggestion),
        )
        .route(
            "/workspaces/:workspace_id/loom/ai-suggestions/:suggestion_id/reject",
            post(reject_loom_ai_suggestion),
        )
        // -- MT-261 CanvasBoard --------------------------------------------
        .route(
            "/workspaces/:workspace_id/loom/canvas-boards",
            post(create_canvas_board_authenticated).route_layer(middleware::from_fn_with_state(
                state.clone(),
                loom_create_authority,
            )),
        )
        .route(
            "/workspaces/:workspace_id/loom/canvas-boards/:block_id",
            get(get_canvas_board),
        )
        .route(
            "/workspaces/:workspace_id/loom/canvas-boards/:block_id/viewport",
            put(update_canvas_board_state),
        )
        .route(
            "/workspaces/:workspace_id/loom/canvas-boards/:block_id/placements",
            post(place_block_on_canvas),
        )
        .route(
            "/workspaces/:workspace_id/loom/canvas-boards/:block_id/cards",
            post(create_canvas_card),
        )
        .route(
            "/workspaces/:workspace_id/loom/canvas-boards/:block_id/stage-cards/:placement_id/compensate",
            post(compensate_stage_canvas_card),
        )
        .route(
            "/workspaces/:workspace_id/loom/canvas-placements/:placement_id",
            patch(update_canvas_placement).delete(remove_canvas_placement),
        )
        .route(
            "/workspaces/:workspace_id/loom/canvas-boards/:block_id/visual-edges",
            post(add_canvas_visual_edge),
        )
        .route(
            "/workspaces/:workspace_id/loom/canvas-visual-edges/:visual_edge_id",
            delete(remove_canvas_visual_edge),
        )
        // MT-262 BlockCollectionViews: saved table/Kanban/calendar view defs.
        .route(
            "/workspaces/:workspace_id/loom/views/definitions",
            post(create_block_view_authenticated),
        )
        .route(
            "/workspaces/:workspace_id/loom/views/definitions/:block_id",
            get(get_block_view).patch(update_block_view),
        )
        .route(
            "/workspaces/:workspace_id/loom/views/definitions/:block_id/results",
            post(query_block_view_results),
        )
        .with_state(state)
}

#[derive(Debug, Deserialize)]
struct CreateLoomBlockRequest {
    #[serde(default)]
    block_id: Option<String>,
    content_type: LoomBlockContentType,
    #[serde(default)]
    document_id: Option<String>,
    #[serde(default)]
    asset_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    pinned: Option<bool>,
    #[serde(default)]
    journal_date: Option<String>,
}

async fn create_loom_block_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Extension(authority): Extension<crate::api::authority::AuthorizedResourceContext>,
    Json(payload): Json<CreateLoomBlockRequest>,
) -> ApiResult<Json<LoomBlock>> {
    create_record_user_loom_block(state, workspace_id, payload, authority).await
}

async fn create_record_user_loom_block(
    state: AppState,
    workspace_id: String,
    payload: CreateLoomBlockRequest,
    authority: crate::api::authority::AuthorizedResourceContext,
) -> ApiResult<Json<LoomBlock>> {
    ensure_workspace_exists(&state, &workspace_id).await?;

    let scope = loom_search_scope(&authority, &workspace_id)?;
    let ctx = loom_create_write_context(&authority)?;
    let new_block = NewLoomBlock {
        block_id: payload.block_id,
        workspace_id: workspace_id.clone(),
        content_type: payload.content_type.clone(),
        document_id: payload.document_id,
        asset_id: payload.asset_id.clone(),
        title: payload.title.clone(),
        original_filename: None,
        content_hash: None,
        pinned: payload.pinned.unwrap_or(false),
        journal_date: payload.journal_date,
        imported_at: None,
        derived: LoomBlockDerived::default(),
    };
    let block = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
        .create_record_user_loom_bundle(&ctx, new_block, None)
        .await
        .map_err(map_storage_error)?;

    finalize_loom_block_create(&state, &ctx, &workspace_id, block, Some(&scope)).await
}

fn loom_search_scope(
    authority: &crate::api::authority::AuthorizedResourceContext,
    workspace_id: &str,
) -> ApiResult<ExactResourceScopeAttribution> {
    let identifier = |value: &str| -> ApiResult<Uuid> {
        let value = Uuid::parse_str(value).map_err(|_| loom_denied())?;
        if value.is_nil() { return Err(loom_denied()); }
        Ok(value)
    };
    Ok(ExactResourceScopeAttribution {
        owner_account_id: OwnerAccountId::from_uuid(identifier(&authority.account_id)?),
        actor_principal_id: ActorPrincipalId::from_uuid(identifier(&authority.principal_id)?),
        authenticated_session_id: AuthenticatedSessionRef::from_uuid(identifier(&authority.session_id)?),
        access_space_id: AccessSpaceRef::from_uuid(identifier(&authority.access_space_id)?),
        workspace_id: WorkspaceScopeRef::new(workspace_id).map_err(|_| loom_denied())?,
    })
}

fn loom_create_write_context(
    authority: &crate::api::authority::AuthorizedResourceContext,
) -> ApiResult<WriteContext> {
    let actor_id = Some(authority.actor_id.clone());
    match authority.actor_kind.as_str() {
        "operator" => Ok(WriteContext::human(actor_id)),
        "system" => Ok(WriteContext::system(actor_id)),
        _ => Err((
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )),
    }
}

/// MT-109 C3 (Master Spec 02-system-architecture.md:2758/2773/2776, LM-RLS-001/002): the
/// authenticated account authority of one Loom request. Every protected Loom read or write runs
/// inside [`LoomAccount::run`] as the account's record user, never as root.
struct LoomAccount {
    authority: crate::api::authority::AuthorizedResourceContext,
    ctx: WriteContext,
}

fn loom_denied() -> ApiError {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: "HSK-403-PROTECTED-RESOURCE",
        }),
    )
}

/// Authorizes `action` on the exact protected resource through the ResourceBroker. Reads use
/// `fs.read`; create/update/delete use `fs.write` (LM-RLS-001: viewer reads, member creates and
/// edits, admin deletes). Every failure is the constant denial.
async fn loom_account(
    state: &AppState,
    headers: &HeaderMap,
    kind: crate::storage::surreal::resource_authority::ResourceKind,
    external_id: &str,
    action: crate::storage::surreal::resource_authority::ResourceAction,
) -> ApiResult<LoomAccount> {
    use crate::storage::surreal::resource_authority::ResourceAction;
    let capability = if matches!(action, ResourceAction::Read) {
        "fs.read"
    } else {
        "fs.write"
    };
    let authority = crate::api::authority::authorize_request(
        state,
        headers,
        capability,
        kind,
        external_id,
        action,
    )
    .await
    .map_err(|_| loom_denied())?;
    let ctx = loom_create_write_context(&authority)?;
    Ok(LoomAccount { authority, ctx })
}

/// The workspace grant of the account session (folders, wiki, tags, graph, search, assets,
/// collections, AI suggestions and saved views are workspace-scoped Loom surfaces).
async fn loom_workspace_account(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: &str,
    action: crate::storage::surreal::resource_authority::ResourceAction,
) -> ApiResult<LoomAccount> {
    loom_account(
        state,
        headers,
        crate::storage::surreal::resource_authority::ResourceKind::Workspace,
        workspace_id,
        action,
    )
    .await
}

/// The exact block grant: a standalone block has its own `loom_block` resource; a RichDocument's
/// same-id Loom projection is protected by its `rich_document` resource.
async fn loom_block_account(
    state: &AppState,
    headers: &HeaderMap,
    block_id: &str,
    action: crate::storage::surreal::resource_authority::ResourceAction,
) -> ApiResult<LoomAccount> {
    use crate::storage::surreal::resource_authority::ResourceKind;
    match loom_account(state, headers, ResourceKind::LoomBlock, block_id, action).await {
        Ok(account) => Ok(account),
        Err(_) => loom_account(state, headers, ResourceKind::RichDocument, block_id, action).await,
    }
}

impl LoomAccount {
    /// The session principal every receipt written by this request carries.
    fn session_actor(&self) -> crate::kernel::KernelActor {
        match self.authority.actor_kind.as_str() {
            "system" => crate::kernel::KernelActor::System(self.authority.actor_id.clone()),
            _ => crate::kernel::KernelActor::Operator(self.authority.actor_id.clone()),
        }
    }

    /// Runs `operation` as the account's record user (table permissions apply), with receipts
    /// stamped with the session principal and bound to `workspace_id`.
    async fn run<T>(
        &self,
        state: &AppState,
        workspace_id: &str,
        operation: impl std::future::Future<Output = ApiResult<T>>,
    ) -> ApiResult<T> {
        state
            .surreal
            .with_record_user_scope(
                self.authority.record_user_scope.clone(),
                crate::storage::surreal::event_ledger::with_loom_session_receipt(
                    self.session_actor(),
                    workspace_id.to_owned(),
                    operation,
                ),
            )
            .await
    }
}

async fn finalize_loom_block_create(
    state: &AppState,
    ctx: &WriteContext,
    workspace_id: &str,
    block: LoomBlock,
    scope: Option<&ExactResourceScopeAttribution>,
) -> ApiResult<Json<LoomBlock>> {
    if block.workspace_id != workspace_id { return Err(loom_denied()); }
    let block_id = block.block_id.clone();
    let block_workspace_id = block.workspace_id.clone();
    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomBlockCreated,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_block_created",
            "block_id": block_id,
            "workspace_id": block_workspace_id,
            "content_type": block.content_type.as_str(),
            "asset_id": block.asset_id.clone(),
            "content_hash": block.content_hash.clone()
        }),
    )
    .with_wsids(vec![workspace_id.to_owned()]);
    let _ = state.flight_recorder.record_event(event).await;

    // WP-KERNEL-009 MT-264: refresh the semantic embedding projection so a
    // normally-created block is searchable by the semantic modality (not only
    // by tests that manually reindex). No-op decline when no model configured.
    refresh_loom_block_embedding(&state, &block, scope).await;

    Ok(Json(block))
}

/// WP-KERNEL-009 MT-264: refresh the LoomSearchV2 semantic (embedding)
/// projection for a block on the authority write path. The keyword/trigram
/// (`search_text`) projection is refreshed synchronously inside the storage
/// `create_loom_block` / `update_loom_block` / `get_or_create_daily_journal_block`
/// paths; the embedding modality additionally requires the model runtime, which
/// only the API layer holds (`state.llm_client`). This calls the same
/// `loom_search::reindex_block` the semantic tests use, so a created/edited
/// block's embedding is produced through the operator's configured model — and
/// is OMITTED (typed decline, no fabrication) when no embedding model is
/// configured. A reindex failure is non-fatal to the write that already
/// committed: it is recorded to the Flight Recorder so the block stays usable
/// while the embedding can be backfilled, rather than failing an otherwise
/// successful authority write.
async fn refresh_loom_block_embedding(
    state: &AppState,
    block: &LoomBlock,
    scope: Option<&ExactResourceScopeAttribution>,
) {
    let result = match scope {
        Some(scope) if scope.workspace_id.as_str() == block.workspace_id => {
            let store = crate::storage::surreal::SurrealLoomSearchStore::new(state.surreal.clone());
            crate::loom_search::reindex_block(&store, state.llm_client.as_ref(), state.flight_recorder.as_ref(), scope, block).await
        }
        _ => Err(StorageError::Guard("HSK-403-PROTECTED-RESOURCE")),
    };
    match result {
        Ok(_wrote_embedding) => {}
        Err(err) => {
            let event = FlightRecorderEvent::new(
                FlightRecorderEventType::LoomBlockCreated,
                FlightRecorderActor::Human,
                Uuid::now_v7(),
                json!({
                    "type": "loom_search_v2_reindex_failed",
                    "block_id": block.block_id,
                    "workspace_id": block.workspace_id,
                    "error": err.to_string(),
                }),
            )
            .with_wsids(vec![block.workspace_id.clone()]);
            let _ = state.flight_recorder.record_event(event).await;
        }
    }
}

fn parse_journal_date(raw: &str) -> ApiResult<String> {
    let parsed = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|_| bad_request("HSK-400-LOOM-JOURNAL-DATE"))?;
    let canonical = parsed.format("%Y-%m-%d").to_string();
    if canonical != raw {
        return Err(bad_request("HSK-400-LOOM-JOURNAL-DATE"));
    }
    Ok(canonical)
}

async fn open_daily_journal(
    State(state): State<AppState>,
    Path((workspace_id, journal_date)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomBlock>> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    let journal_date = parse_journal_date(&journal_date)?;
    let denied = || {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )
    };
    // Master Spec §2.3.13.12.4: the daily note is created and read under the authenticated
    // account session (LM-RLS-001: members create; viewers only read an existing note). A caller
    // without a session gets the constant denial (MT-153 AC-153-5(b)).
    if crate::api::authority::authenticated_session_credentials(&state, &headers)
        .await
        .is_err()
    {
        return Err(denied());
    }
    // MT-109 C3: the workspace read grant is checked before any lookup, and the natural-key lookup
    // itself runs as the record user, so an unauthorized caller learns nothing about the workspace
    // or its journal dates (constant 403).
    let reader = loom_workspace_account(&state, &headers, &workspace_id, ResourceAction::Read)
        .await
        .map_err(|_| denied())?;
    let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let journal_lookup = |state: AppState, workspace_id: String, journal_date: String| {
        let reader = &reader;
        async move {
            reader
                .run(&state, &workspace_id, async {
                    ensure_workspace_exists(&state, &workspace_id).await?;
                    crate::storage::surreal::loom_canvas_store::journal_block_id(
                        &state.surreal,
                        &workspace_id,
                        &journal_date,
                    )
                    .await
                    .map_err(map_storage_error)
                })
                .await
        }
    };
    let read_existing = |block_id: String| {
        let state = state.clone();
        let headers = headers.clone();
        let workspace_id = workspace_id.clone();
        let database = database.clone();
        async move {
            let authority = crate::api::authority::authorize_request(
                &state,
                &headers,
                "fs.read",
                ResourceKind::LoomBlock,
                &block_id,
                ResourceAction::Read,
            )
            .await
            .map_err(|_| denied())?;
            state
                .surreal
                .with_record_user_scope(
                    authority.record_user_scope,
                    database.get_record_user_loom_block(&workspace_id, &block_id),
                )
                .await
                .map_err(map_storage_error)
        }
    };
    // The natural-key lookup only locates the id; the read itself is re-authorized above.
    if let Some(existing) =
        journal_lookup(state.clone(), workspace_id.clone(), journal_date.clone()).await?
    {
        return read_existing(existing).await.map(Json);
    }
    let authority = crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.write",
        ResourceKind::Workspace,
        &workspace_id,
        ResourceAction::Create,
    )
    .await
    .map_err(|_| denied())?;
    let ctx = loom_create_write_context(&authority)?;
    let title = format!("Daily Note {journal_date}");
    let mut derived = LoomBlockDerived::default();
    derived.full_text_index = Some(format!("# {title}\n\n"));
    // MT-153: finalize (Flight Recorder + LoomSearchV2 reindex receipt) must run under the same
    // record-user scope as the create, like the POST /loom/blocks path (loom_create_authority);
    // outside it the KNOWLEDGE_LOOM_BLOCK_INDEXED receipt carries no authority_* identity and
    // fn::mt120_loom_receipt hides it from the owner's aggregate read.
    let search_scope = loom_search_scope(&authority, &workspace_id)?;
    let finalize_scope = authority.record_user_scope.clone();
    let receipt_actor = LoomAccount { authority: authority.clone(), ctx: ctx.clone() }.session_actor();
    let created = state
        .surreal
        .with_record_user_scope(
            authority.record_user_scope,
            crate::storage::surreal::event_ledger::with_loom_session_receipt(
                receipt_actor.clone(), workspace_id.clone(),
                database.create_record_user_loom_bundle(
                &ctx,
                NewLoomBlock {
                    block_id: None,
                    workspace_id: workspace_id.clone(),
                    content_type: LoomBlockContentType::Journal,
                    document_id: None,
                    asset_id: None,
                    title: Some(title),
                    original_filename: None,
                    content_hash: None,
                    pinned: false,
                    journal_date: Some(journal_date.clone()),
                    imported_at: None,
                    derived,
                },
                None,
            )),
        )
        .await;
    match created {
        Ok(block) => {
            state
                .surreal
                .with_record_user_scope(
                    finalize_scope,
                    crate::storage::surreal::event_ledger::with_loom_session_receipt(
                        receipt_actor.clone(), workspace_id.clone(),
                        finalize_loom_block_create(&state, &ctx, &workspace_id, block, Some(&search_scope)),
                    ),
                )
                .await
        }
        // A concurrent open won the uq_loom_blocks_journal_key race: return that same note.
        Err(StorageError::Conflict(_)) | Err(StorageError::ConflictDetails { .. }) => {
            let existing =
                journal_lookup(state.clone(), workspace_id.clone(), journal_date.clone())
                    .await?
                    .ok_or_else(denied)?;
            read_existing(existing).await.map(Json)
        }
        Err(error) => Err(map_storage_error(error)),
    }
}

async fn get_loom_block(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomBlock>> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};

    // A rich document's Loom projection shares the document id and is protected by the account's
    // `rich_document` resource (MT-109 C1V-LOOM-READ-403); a standalone block has its own
    // `loom_block` resource. Either exact grant authorizes the read; the denial stays constant.
    let authority = match crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.read",
        ResourceKind::LoomBlock,
        &block_id,
        ResourceAction::Read,
    )
    .await
    {
        Ok(authority) => authority,
        Err(_) => crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.read",
            ResourceKind::RichDocument,
            &block_id,
            ResourceAction::Read,
        )
        .await
        .map_err(|_| {
            (
                StatusCode::FORBIDDEN,
                Json(ErrorResponse {
                    error: "HSK-403-PROTECTED-RESOURCE",
                }),
            )
        })?,
    };
    let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let block = state
        .surreal
        .with_record_user_scope(
            authority.record_user_scope,
            database.get_record_user_loom_block(&workspace_id, &block_id),
        )
        .await
        .map_err(map_storage_error)?;
    Ok(Json(block))
}

/// MT-177: read the LoomBlock <-> ProjectKnowledgeIndex/EventLedger authority
/// bridge. Returns the knowledge entity id + EventLedger receipt id that prove
/// the block resolves to store/EventLedger authority. 404 if the block does
/// not exist; a 200 with a bridge body proves the authority binding.
async fn get_loom_block_knowledge_bridge_authenticated(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<crate::storage::LoomKnowledgeBridge>> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};

    let authority = crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.read",
        ResourceKind::LoomBlock,
        &block_id,
        ResourceAction::Read,
    )
    .await
    .map_err(|_| {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )
    })?;
    let scoped_state = state.clone();
    state
        .surreal
        .with_record_user_scope(
            authority.record_user_scope,
            get_loom_block_knowledge_bridge_inner(scoped_state, workspace_id, block_id),
        )
        .await
}

async fn get_loom_block_knowledge_bridge_inner(
    state: AppState,
    workspace_id: String,
    block_id: String,
) -> ApiResult<Json<crate::storage::LoomKnowledgeBridge>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    // Confirm the block exists first so a missing block is a clean 404 rather
    // than an empty-bridge 404.
    state
        .storage
        .get_loom_block(&workspace_id, &block_id)
        .await
        .map_err(map_storage_error)?;

    let bridge = state
        .storage
        .get_loom_block_knowledge_bridge(&workspace_id, &block_id)
        .await
        .map_err(map_storage_error)?
        .ok_or_else(|| not_found("loom_block_not_bridged"))?;
    Ok(Json(bridge))
}

/// MT-258: a note-transclusion read-through. Given a host doc that embeds a
/// LoomBlock as an atom node, the host editor needs the SOURCE document's live
/// content to render the embed. This resolves the block's source rich document
/// (`loom_blocks.document_id` -> `knowledge_rich_documents`) and returns its
/// current content JSON + version. The host doc NEVER persists this body; it
/// keeps only the atom node carrying `block_id`, so editing the source through
/// `save_knowledge_rich_document_version` flows to ONE authority document.
#[derive(Debug, Serialize)]
struct LoomTransclusionResponse {
    block_id: String,
    workspace_id: String,
    /// The source rich document id the block resolves to (the edit target).
    source_document_id: Option<String>,
    /// The current version of the source document (for optimistic save).
    source_doc_version: Option<i64>,
    /// The live source document JSON (ProseMirror doc node), or null when the
    /// block resolves to no rich document.
    content_json: Option<serde_json::Value>,
    /// `true` only when the block resolves to a real source rich document whose
    /// content was read through; `false` is a typed, visible unresolved state
    /// (never a silent blank).
    resolved: bool,
    /// A typed reason when `resolved` is false (no document_id, or the
    /// referenced rich document row is missing).
    #[serde(skip_serializing_if = "Option::is_none")]
    unresolved_reason: Option<&'static str>,
}

async fn get_loom_block_transclusion_authenticated(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomTransclusionResponse>> {
    use crate::storage::surreal::resource_authority::ResourceAction;

    // MT-109 C3 (C2 follow-up c): a RichDocument's same-id Loom projection is protected by its
    // `rich_document` resource, so the transclusion read accepts either exact read grant.
    let account = loom_block_account(&state, &headers, &block_id, ResourceAction::Read).await?;
    let scoped_state = state.clone();
    let scoped_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &scoped_workspace,
            get_loom_block_transclusion_inner(scoped_state, workspace_id, block_id),
        )
        .await
}

async fn get_loom_block_transclusion_inner(
    state: AppState,
    workspace_id: String,
    block_id: String,
) -> ApiResult<Json<LoomTransclusionResponse>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    // A missing block is a clean 404 (not an empty/unresolved 200).
    let block = state
        .storage
        .get_loom_block(&workspace_id, &block_id)
        .await
        .map_err(map_storage_error)?;

    // The rich-document authority lives on the KnowledgeStore implemented by
    // the embedded SurrealDB database, mirroring the
    // knowledge_documents API's `db_for`. Native RichDocuments have a same-ID
    // LoomBlock projection (`block_id == rich_document_id`) and no legacy
    // `document_id`; imported legacy blocks continue to resolve through their
    // `documents` anchor. Both are real embedded-store authority paths.
    let knowledge_db = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let document = if let Some(document_id) = block.document_id.as_deref() {
        crate::storage::knowledge::KnowledgeStore::get_knowledge_rich_document_by_document_id(
            &knowledge_db,
            &workspace_id,
            document_id,
        )
        .await
        .map_err(map_storage_error)?
    } else {
        crate::storage::knowledge::KnowledgeStore::get_knowledge_rich_document(
            &knowledge_db,
            &block.block_id,
        )
        .await
        .map_err(map_storage_error)?
        .filter(|document| document.workspace_id == workspace_id)
    };

    let Some(document) = document else {
        return Ok(Json(LoomTransclusionResponse {
            block_id,
            workspace_id,
            source_document_id: block.document_id,
            source_doc_version: None,
            content_json: None,
            resolved: false,
            unresolved_reason: Some("source_rich_document_missing"),
        }));
    };

    Ok(Json(LoomTransclusionResponse {
        block_id,
        workspace_id,
        source_document_id: Some(document.rich_document_id),
        source_doc_version: Some(document.doc_version),
        content_json: Some(document.content_json),
        resolved: true,
        unresolved_reason: None,
    }))
}

/// MT-188: the navigation breadcrumb trail for a block (workspace -> project ->
/// folder ancestry -> block -> ProjectKnowledgeIndex entity).
async fn get_loom_block_breadcrumbs(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<crate::storage::LoomBreadcrumbTrail>> {
    let account = loom_block_account(
        &state,
        &headers,
        &block_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    account
        .run(&state, &workspace_id, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let trail = state
                .storage
                .loom_block_breadcrumbs(&workspace_id, &block_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(trail))
        })
        .await
}

/// MT-178: linked backlinks for a block (incoming MENTION/TAG/... edges) each
/// with the referencing source block and a surrounding-text context snippet.
async fn get_loom_block_backlinks(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<crate::storage::LoomBacklink>>> {
    let account = loom_block_account(
        &state,
        &headers,
        &block_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    account
        .run(&state, &workspace_id, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let backlinks = state
                .storage
                .get_backlinks_with_context(&workspace_id, &block_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(backlinks))
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct UnlinkedMentionQuery {
    /// Comma-separated extra alias terms to scan for beyond the block title.
    #[serde(default)]
    aliases: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
}

/// MT-178: unlinked mentions for a block — blocks whose text contains the
/// block's title/aliases on a word boundary but have no formal edge to it.
async fn scan_loom_block_unlinked_mentions(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<UnlinkedMentionQuery>,
) -> ApiResult<Json<Vec<crate::storage::LoomUnlinkedMention>>> {
    let account = loom_block_account(
        &state,
        &headers,
        &block_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    account
        .run(&state, &workspace_id, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let aliases = split_ids(query.aliases);
            let limit = query.limit.unwrap_or(100).min(500);
            let mentions = state
                .storage
                .scan_unlinked_mentions(&workspace_id, &block_id, &aliases, limit)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(mentions))
        })
        .await
}

#[derive(Debug, Deserialize)]
struct SetPinOrderRequest {
    /// The new ordinal, or `null` to clear it (un-order the pin).
    #[serde(default)]
    pin_order: Option<i32>,
}

/// MT-183: set or clear a block's Pins-grid ordinal (reorderable grid).
async fn set_loom_block_pin_order_authenticated(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(payload): Json<SetPinOrderRequest>,
) -> ApiResult<Json<LoomBlock>> {
    let account = loom_block_account(
        &state,
        &headers,
        &block_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let ctx = account.ctx.clone();
    account
        .run(
            &state,
            &workspace_id,
            set_loom_block_pin_order_inner(
                state.clone(),
                workspace_id.clone(),
                block_id,
                payload,
                ctx,
            ),
        )
        .await
}

async fn set_loom_block_pin_order_inner(
    state: AppState,
    workspace_id: String,
    block_id: String,
    payload: SetPinOrderRequest,
    ctx: WriteContext,
) -> ApiResult<Json<LoomBlock>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    let block = state
        .storage
        .set_loom_block_pin_order(&ctx, &workspace_id, &block_id, payload.pin_order)
        .await
        .map_err(map_storage_error)?;

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomBlockUpdated,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_block_updated",
            "block_id": block.block_id,
            "fields_changed": ["pin_order"],
            "updated_by": "user",
        }),
    )
    .with_wsids(vec![workspace_id]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok(Json(block))
}

/// WP-KERNEL-012 MT-024 FAIL_V2: atomically remove a pin in ONE backend call.
/// Storage clears pin_order AND unpins the block alongside the durable
/// EventLedger receipt in a single transaction, so the running app can never
/// leave the partial `pin_order cleared but still pinned` state the old two-call
/// remove flow risked. The Flight Recorder mirror stays a best-effort Tier-1
/// mirror; the durable authority receipt is now atomic in storage.
async fn remove_loom_block_pin(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomBlockMutationReceipt>> {
    let account = loom_block_account(
        &state,
        &headers,
        &block_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    account
        .run(&state, &workspace_id, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let receipt = state
                .storage
                .remove_loom_block_pin(&account.ctx, &workspace_id, &block_id)
                .await
                .map_err(map_storage_error)?;

            // Recorded inside the run, so that the event belongs to the login of this request.
            let event = FlightRecorderEvent::new(
                FlightRecorderEventType::LoomBlockUpdated,
                FlightRecorderActor::Human,
                Uuid::now_v7(),
                json!({
                    "type": "loom_block_updated",
                    "block_id": receipt.block.block_id,
                    "fields_changed": ["pin_order", "pinned"],
                    "updated_by": "user",
                }),
            )
            .with_wsids(vec![workspace_id.clone()]);
            let _ = state.flight_recorder.record_event(event).await;
            Ok(Json(receipt))
        })
        .await
}

// -- MT-184/185 wiki projection + overlay handlers -------------------------
// -- MT-241/242/243 project wiki compile layer (LM-PWIKI-001..013) ----------

/// THE STALE-BADGE CONTRACT (MT-242, LM-PWIKI-008): every served wiki page
/// carries `staleness_verdict` — `{"state": "fresh", "stamp_ledger_version",
/// "current_ledger_version"}` | `{"state": "stale", …, "reasons": [{"kind",
/// "id", "stamped_content_hash", "current_content_hash", "change"}]}` |
/// `{"state": "unstamped"}`. `unstamped` must NEVER render as fresh. The
/// wrapper type makes serving without a verdict unrepresentable (fail-closed).
#[derive(Debug, Serialize)]
struct ServedWikiPage {
    #[serde(flatten)]
    page: crate::storage::LoomWikiProjection,
    staleness_verdict: crate::knowledge_wiki::WikiStalenessVerdict,
}

fn wiki_db(state: &AppState) -> std::sync::Arc<crate::storage::surreal::SurrealDatabase> {
    std::sync::Arc::new(crate::storage::surreal::SurrealDatabase::new(
        state.surreal.clone(),
    ))
}

fn map_wiki_error(err: crate::knowledge_wiki::WikiCompileError) -> ApiError {
    use crate::knowledge_wiki::WikiCompileError;
    match err {
        WikiCompileError::Validation(_) => bad_request("HSK-400-LOOM-VALIDATION"),
        WikiCompileError::PageCapExceeded(_) => bad_request("HSK-400-WIKI-PAGE-CAP"),
        WikiCompileError::Storage(inner) => map_storage_error(inner),
        WikiCompileError::Kernel(inner) => internal_error(inner),
    }
}

/// Optional caller identity for wiki compile receipts (same `x-hsk-*` headers
/// as the code-nav API; absent headers fall back to an attributable system
/// identity so EventLedger receipts are ALWAYS written).
fn wiki_compile_context(
    headers: &axum::http::HeaderMap,
) -> crate::knowledge_wiki::compiler::WikiCompileContext {
    fn hdr<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }
    let actor_id = hdr(headers, "x-hsk-actor-id")
        .unwrap_or("notes-wiki")
        .to_string();
    let actor = match hdr(headers, "x-hsk-actor-kind") {
        Some("operator") => crate::kernel::KernelActor::Operator(actor_id),
        Some("model_adapter") => crate::kernel::KernelActor::ModelAdapter(actor_id),
        Some("session_broker") => crate::kernel::KernelActor::SessionBroker(actor_id),
        Some("toolgate") => crate::kernel::KernelActor::ToolGate(actor_id),
        Some("validation_runner") => crate::kernel::KernelActor::ValidationRunner(actor_id),
        Some("promotion_gate") => crate::kernel::KernelActor::PromotionGate(actor_id),
        _ => crate::kernel::KernelActor::System(actor_id),
    };
    crate::knowledge_wiki::compiler::WikiCompileContext {
        actor,
        kernel_task_run_id: hdr(headers, "x-hsk-kernel-task-run-id")
            .map(|v| v.to_string())
            .unwrap_or_else(|| format!("KTR-wiki-{}", Uuid::now_v7().simple())),
        session_run_id: hdr(headers, "x-hsk-session-run-id")
            .map(|v| v.to_string())
            .unwrap_or_else(|| format!("SR-wiki-{}", Uuid::now_v7().simple())),
        correlation_id: hdr(headers, "x-hsk-correlation-id").map(|v| v.to_string()),
    }
}

/// Attach the MT-242 verdict to a page about to be served. Fail-closed: a
/// verdict-evaluation failure fails the serve (LM-PWIKI-008) — there is no
/// "serve without verdict" path.
async fn attach_wiki_verdict(
    state: &AppState,
    page: crate::storage::LoomWikiProjection,
) -> ApiResult<ServedWikiPage> {
    let checker = crate::knowledge_wiki::drift::WikiDriftChecker::new(wiki_db(state));
    let staleness_verdict = checker
        .evaluate_stamp_value(&page.workspace_id, page.compile_stamp.as_ref())
        .await
        .map_err(map_wiki_error)?;
    Ok(ServedWikiPage {
        page,
        staleness_verdict,
    })
}

#[derive(Debug, Deserialize)]
struct CompileWikiRequest {
    title: String,
    #[serde(default)]
    block_ids: Vec<String>,
}

async fn compile_loom_wiki_projection(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<CompileWikiRequest>,
) -> ApiResult<Json<ServedWikiPage>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    account
        .run(
            &state,
            &workspace_id,
            compile_loom_wiki_projection_inner(&state, &workspace_id, payload),
        )
        .await
}

async fn compile_loom_wiki_projection_inner(
    state: &AppState,
    workspace_id: &str,
    payload: CompileWikiRequest,
) -> ApiResult<Json<ServedWikiPage>> {
    let workspace_id = workspace_id.to_owned();
    ensure_workspace_exists(state, &workspace_id).await?;
    let projection = state
        .storage
        .compile_loom_wiki_projection(&workspace_id, &payload.title, &payload.block_ids)
        .await
        .map_err(map_storage_error)?;

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomProjectionRebuilt,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_projection_rebuilt",
            "workspace_id": workspace_id,
            "projection_id": projection.projection_id,
            "operation": "compile",
            "source_block_count": projection.source_block_ids.len(),
        }),
    )
    .with_wsids(vec![workspace_id]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok(Json(attach_wiki_verdict(&state, projection).await?))
}

async fn get_loom_wiki_projection(
    State(state): State<AppState>,
    Path((workspace_id, projection_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<ServedWikiPage>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let projection = state
                .storage
                .get_loom_wiki_projection(&workspace_id, &projection_id)
                .await
                .map_err(map_storage_error)?;
            // LM-PWIKI-008: the single-page serve path attaches the verdict
            // fail-closed.
            Ok(Json(attach_wiki_verdict(&state, projection).await?))
        })
        .await
}

async fn loom_wiki_projection_stale(
    State(state): State<AppState>,
    Path((workspace_id, projection_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let projection = state
                .storage
                .get_loom_wiki_projection(&workspace_id, &projection_id)
                .await
                .map_err(map_storage_error)?;
            let checker = crate::knowledge_wiki::drift::WikiDriftChecker::new(wiki_db(&state));
            let verdict = checker
                .evaluate_stamp_value(&workspace_id, projection.compile_stamp.as_ref())
                .await
                .map_err(map_wiki_error)?;
            // `stale` is derived from the verdict: anything not provably fresh is
            // stale (unstamped pages are forbidden to read as fresh, LM-PWIKI-008).
            Ok(Json(json!({
                "projection_id": projection_id,
                "stale": !verdict.is_fresh(),
                "verdict": verdict,
            })))
        })
        .await
}

async fn regenerate_loom_wiki_projection(
    State(state): State<AppState>,
    Path((workspace_id, projection_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<ServedWikiPage>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let projection = state
                .storage
                .regenerate_loom_wiki_projection(&workspace_id, &projection_id)
                .await
                .map_err(map_storage_error)?;

            let event = FlightRecorderEvent::new(
                FlightRecorderEventType::LoomProjectionRebuilt,
                FlightRecorderActor::Human,
                Uuid::now_v7(),
                json!({
                    "type": "loom_projection_rebuilt",
                    "workspace_id": workspace_id,
                    "projection_id": projection.projection_id,
                    "operation": "regenerate",
                    "source_block_count": projection.source_block_ids.len(),
                }),
            )
            .with_wsids(vec![workspace_id]);
            let _ = state.flight_recorder.record_event(event).await;

            Ok(Json(attach_wiki_verdict(&state, projection).await?))
        })
        .await
}

// -- MT-241 bootstrap / MT-242 drift / MT-243 fan-out handlers ---------------

#[derive(Debug, Default, Deserialize)]
struct ListWikiPagesQuery {
    #[serde(default)]
    page_type: Option<String>,
    #[serde(default)]
    typed_only: Option<bool>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

/// GET /workspaces/:ws/loom/wiki — the list serve path consumed by the Notes
/// UI and by retrieval (LM-PWIKI-013): every page is returned in its FULL
/// knowledge shape (citations in `source_records`, `compile_stamp`,
/// `page_links`) with its `staleness_verdict` attached (LM-PWIKI-008).
async fn list_loom_wiki_pages(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Query(params): Query<ListWikiPagesQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let db = wiki_db(&state);
            let pages = db
                .list_knowledge_wiki_pages(
                    &workspace_id,
                    params.page_type.as_deref(),
                    params.typed_only.unwrap_or(false),
                    params.limit.unwrap_or(500),
                    params.offset.unwrap_or(0),
                )
                .await
                .map_err(map_storage_error)?;
            let checker = crate::knowledge_wiki::drift::WikiDriftChecker::new(db);
            let verdicts = checker
                .evaluate_pages(&workspace_id, &pages)
                .await
                .map_err(map_wiki_error)?;
            let served: Vec<serde_json::Value> = pages
                .into_iter()
                .zip(verdicts)
                .map(|(page, verdict)| {
                    let mut value = serde_json::to_value(&page).unwrap_or_else(|_| json!({}));
                    value["staleness_verdict"] = serde_json::to_value(&verdict).unwrap_or_default();
                    value
                })
                .collect();
            Ok(Json(json!({ "pages": served })))
        })
        .await
}

#[derive(Debug, Default, Deserialize)]
struct BootstrapWikiRequest {
    #[serde(default)]
    page_token_budget: Option<usize>,
}

/// POST /workspaces/:ws/loom/wiki/bootstrap — MT-241: compile the project
/// wiki from existing authority (code index + knowledge entities/edges + rich
/// documents). EventLedger receives the compile receipts (LM-PWIKI-012).
async fn bootstrap_project_wiki(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: axum::http::HeaderMap,
    payload: Option<Json<BootstrapWikiRequest>>,
) -> ApiResult<Json<serde_json::Value>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let request = payload.map(|Json(p)| p).unwrap_or_default();
            // MT-109 C3: wiki receipts carry the authenticated session principal, never a header actor.
            let ctx = crate::knowledge_wiki::compiler::WikiCompileContext {
                actor: account.session_actor(),
                ..wiki_compile_context(&headers)
            };
            let db = wiki_db(&state);
            let compiler = crate::knowledge_wiki::compiler::ProjectWikiCompiler::new(db.clone());
            let mut options = crate::knowledge_wiki::compiler::WikiBootstrapOptions::default();
            if let Some(budget) = request.page_token_budget {
                options.page_token_budget = budget;
            }
            let outcome = compiler
                .bootstrap(&ctx, &workspace_id, &options)
                .await
                .map_err(map_wiki_error)?;

            let checker = crate::knowledge_wiki::drift::WikiDriftChecker::new(db);
            let verdicts = checker
                .evaluate_pages(&workspace_id, &outcome.pages)
                .await
                .map_err(map_wiki_error)?;
            let pages: Vec<serde_json::Value> = outcome
                .pages
                .iter()
                .zip(verdicts)
                .map(|(page, verdict)| {
                    let mut value = serde_json::to_value(page).unwrap_or_else(|_| json!({}));
                    value["staleness_verdict"] = serde_json::to_value(&verdict).unwrap_or_default();
                    value
                })
                .collect();

            let event = FlightRecorderEvent::new(
                FlightRecorderEventType::LoomProjectionRebuilt,
                FlightRecorderActor::Human,
                Uuid::now_v7(),
                json!({
                    "type": "loom_projection_rebuilt",
                    "workspace_id": workspace_id,
                    "operation": "wiki_bootstrap",
                    "pages": pages.len(),
                }),
            )
            .with_wsids(vec![workspace_id.clone()]);
            let _ = state.flight_recorder.record_event(event).await;

            Ok(Json(json!({
                "workspace_id": workspace_id,
                "pages": pages,
                "started_receipt_event_id": outcome.started_receipt_event_id,
                "completed_receipt_event_id": outcome.completed_receipt_event_id,
                "ledger_version": outcome.ledger_version,
                "module_pages": outcome.module_pages,
                "concept_pages": outcome.concept_pages,
                "entity_pages": outcome.entity_pages,
                "decision_pages": outcome.decision_pages,
                "split_clusters": outcome.split_clusters,
                "oversize_files": outcome.oversize_files,
            })))
        })
        .await
}

#[derive(Debug, Default, Deserialize)]
struct WikiDriftCheckRequest {
    /// Persist `rebuild_status = 'stale'` marks for drifted pages
    /// (default true; the drift run is the canonical mark-stale surface).
    #[serde(default)]
    persist: Option<bool>,
}

/// POST /workspaces/:ws/loom/wiki/drift-check — MT-242: diff current
/// authority against every page stamp; returns exactly which pages are stale
/// and why, persists stale marks, appends the staleness-verdict receipt.
async fn project_wiki_drift_check(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: axum::http::HeaderMap,
    payload: Option<Json<WikiDriftCheckRequest>>,
) -> ApiResult<Json<crate::knowledge_wiki::drift::WikiDriftReport>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let request = payload.map(|Json(p)| p).unwrap_or_default();
            // MT-109 C3: wiki receipts carry the authenticated session principal, never a header actor.
            let ctx = crate::knowledge_wiki::compiler::WikiCompileContext {
                actor: account.session_actor(),
                ..wiki_compile_context(&headers)
            };
            let checker = crate::knowledge_wiki::drift::WikiDriftChecker::new(wiki_db(&state));
            let report = checker
                .check_workspace(&ctx, &workspace_id, request.persist.unwrap_or(true))
                .await
                .map_err(map_wiki_error)?;
            Ok(Json(report))
        })
        .await
}

#[derive(Debug, Deserialize)]
struct WikiFanOutHttpRequest {
    /// `source` | `entity` | `loom_block` | `rich_document`.
    source_kind: crate::knowledge_wiki::CitedSourceKind,
    source_id: String,
    #[serde(default)]
    budget: Option<usize>,
}

/// POST /workspaces/:ws/loom/wiki/fanout — MT-243: one changed source
/// regenerates exactly the pages whose stamps cite it (set equality with the
/// drift result), bounded by the budget, with LOUD truncation receipts.
async fn project_wiki_fanout(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<WikiFanOutHttpRequest>,
) -> ApiResult<Json<crate::knowledge_wiki::fanout::WikiFanOutOutcome>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            // MT-109 C3: wiki receipts carry the authenticated session principal, never a header actor.
            let ctx = crate::knowledge_wiki::compiler::WikiCompileContext {
                actor: account.session_actor(),
                ..wiki_compile_context(&headers)
            };
            let engine = crate::knowledge_wiki::fanout::WikiFanOutEngine::new(wiki_db(&state));
            let mut request = crate::knowledge_wiki::fanout::WikiFanOutRequest::new(
                payload.source_kind,
                payload.source_id,
            );
            if let Some(budget) = payload.budget {
                request.budget = budget;
            }
            let outcome = engine
                .run(&ctx, &workspace_id, &request)
                .await
                .map_err(map_wiki_error)?;

            let event = FlightRecorderEvent::new(
                FlightRecorderEventType::LoomProjectionRebuilt,
                FlightRecorderActor::Human,
                Uuid::now_v7(),
                json!({
                    "type": "loom_projection_rebuilt",
                    "workspace_id": workspace_id,
                    "operation": "wiki_fanout",
                    "trigger_kind": outcome.trigger_kind.as_str(),
                    "trigger_id": outcome.trigger_id,
                    "regenerated": outcome.regenerated.len(),
                    "truncated": outcome.truncated.len(),
                }),
            )
            .with_wsids(vec![workspace_id]);
            let _ = state.flight_recorder.record_event(event).await;

            Ok(Json(outcome))
        })
        .await
}

async fn delete_loom_wiki_projection(
    State(state): State<AppState>,
    Path((workspace_id, projection_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Delete,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            state
                .storage
                .delete_loom_wiki_projection(&workspace_id, &projection_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(json!({ "status": "deleted" })))
        })
        .await
}

#[derive(Debug, Deserialize)]
struct AddWikiOverlayRequest {
    annotation: String,
    #[serde(default)]
    anchor: Option<String>,
}

async fn add_loom_wiki_overlay(
    State(state): State<AppState>,
    Path((workspace_id, projection_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(payload): Json<AddWikiOverlayRequest>,
) -> ApiResult<Json<crate::storage::LoomWikiOverlay>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let overlay = state
                .storage
                .add_loom_wiki_overlay(
                    &workspace_id,
                    &projection_id,
                    &payload.annotation,
                    payload.anchor.as_deref(),
                )
                .await
                .map_err(map_storage_error)?;
            Ok(Json(overlay))
        })
        .await
}

async fn list_loom_wiki_overlays(
    State(state): State<AppState>,
    Path((workspace_id, projection_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<crate::storage::LoomWikiOverlay>>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let overlays = state
                .storage
                .list_loom_wiki_overlays(&workspace_id, &projection_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(overlays))
        })
        .await
}

async fn delete_loom_wiki_overlay(
    State(state): State<AppState>,
    Path((workspace_id, overlay_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Delete,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            state
                .storage
                .delete_loom_wiki_overlay(&workspace_id, &overlay_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(json!({ "status": "deleted" })))
        })
        .await
}

// -- MT-187 markdown import boundary handler -------------------------------

#[derive(Debug, Deserialize)]
struct ImportMarkdownRequest {
    title: String,
    markdown: String,
}

/// MT-187 + MT-109 C3: the imported markdown becomes an account-owned RichDocument (its protected
/// resource, creator grant, same-id Loom projection and backlinks) created as the record user
/// under the workspace create grant, through the same store path as the documents API import.
async fn import_markdown_to_loom(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<ImportMarkdownRequest>,
) -> ApiResult<Json<crate::storage::LoomMarkdownImport>> {
    use crate::knowledge_document::import::{import_snippet, ImportFormat};
    use crate::storage::knowledge::KnowledgeStore;

    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let title = payload.title.trim().to_owned();
    if title.is_empty() {
        return Err(bad_request("HSK-400-LOOM-VALIDATION"));
    }
    let loom_workspace = workspace_id.clone();
    let imported = account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let outcome = import_snippet(&payload.markdown, ImportFormat::Markdown);
            let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
            let document = database
                .create_knowledge_rich_document(
                    crate::storage::knowledge::NewKnowledgeRichDocument {
                        workspace_id: workspace_id.clone(),
                        document_id: None,
                        title,
                        schema_version:
                            crate::knowledge_document::block_tree::DOCUMENT_SCHEMA_VERSION
                                .to_owned(),
                        content_json: outcome.document_json.clone(),
                        crdt_document_id: None,
                        crdt_snapshot_id: None,
                        promotion_receipt_event_id: None,
                        project_ref: None,
                        folder_ref: None,
                        authority_label: Some("promoted".to_owned()),
                        owner_actor_kind: Some(account.authority.actor_kind.clone()),
                        owner_actor_id: Some(account.authority.actor_id.clone()),
                    },
                )
                .await
                .map_err(map_storage_error)?;
            let block = state
                .storage
                .get_loom_block(&workspace_id, &document.rich_document_id)
                .await
                .map_err(map_storage_error)?;
            Ok(crate::storage::LoomMarkdownImport {
                block,
                rich_document_id: document.rich_document_id,
                warnings: outcome
                    .warnings
                    .iter()
                    .map(|warning| format!("{}: {}", warning.code, warning.detail))
                    .collect(),
            })
        })
        .await?;

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomBlockCreated,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_markdown_imported",
            "workspace_id": workspace_id,
            "block_id": imported.block.block_id,
            "rich_document_id": imported.rich_document_id,
            "warning_count": imported.warnings.len(),
        }),
    )
    .with_wsids(vec![workspace_id]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok(Json(imported))
}

// -- MT-181 FolderTreeAndColorLabels handlers ------------------------------

#[derive(Debug, Deserialize)]
struct CreateLoomFolderRequest {
    name: String,
    #[serde(default)]
    parent_folder_id: Option<String>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    sort_mode: Option<crate::storage::LoomFolderSortMode>,
    #[serde(default)]
    sort_order: Option<i32>,
    #[serde(default)]
    project_ref: Option<String>,
}

/// WP-KERNEL-012 E3 MT-022: best-effort Tier-1 Flight Recorder mirror of a Loom
/// folder mutation. The DURABLE receipt is the atomic KNOWLEDGE_LOOM_FOLDER_MUTATED
/// EventLedger row appended inside the storage transaction; this recorder mirror is
/// observability only and its failure never affects the committed mutation.
async fn record_loom_folder_flight_event(
    state: &AppState,
    workspace_id: &str,
    folder_id: &str,
    operation: &str,
) {
    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomFolderMutated,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_folder_mutated",
            "workspace_id": workspace_id,
            "folder_id": folder_id,
            "operation": operation,
        }),
    )
    .with_wsids(vec![workspace_id.to_string()]);
    let _ = state.flight_recorder.record_event(event).await;
}

async fn create_loom_folder(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<CreateLoomFolderRequest>,
) -> ApiResult<Json<crate::storage::LoomFolder>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let folder = state
                .storage
                .create_loom_folder(
                    &workspace_id,
                    crate::storage::NewLoomFolder {
                        folder_id: None,
                        workspace_id: workspace_id.clone(),
                        parent_folder_id: payload.parent_folder_id,
                        name: payload.name,
                        color: payload.color,
                        sort_mode: payload
                            .sort_mode
                            .unwrap_or(crate::storage::LoomFolderSortMode::UpdatedDesc),
                        sort_order: payload.sort_order,
                        project_ref: payload.project_ref,
                    },
                )
                .await
                .map_err(map_storage_error)?;
            record_loom_folder_flight_event(&state, &workspace_id, &folder.folder_id, "create")
                .await;
            Ok(Json(folder))
        })
        .await
}

async fn list_loom_folders(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<crate::storage::LoomFolder>>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let folders = state
                .storage
                .list_loom_folders(&workspace_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(folders))
        })
        .await
}

async fn get_loom_folder(
    State(state): State<AppState>,
    Path((workspace_id, folder_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<crate::storage::LoomFolder>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let folder = state
                .storage
                .get_loom_folder(&workspace_id, &folder_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(folder))
        })
        .await
}

async fn update_loom_folder(
    State(state): State<AppState>,
    Path((workspace_id, folder_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(update): Json<crate::storage::LoomFolderUpdate>,
) -> ApiResult<Json<crate::storage::LoomFolder>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let folder = state
                .storage
                .update_loom_folder(&workspace_id, &folder_id, update)
                .await
                .map_err(map_storage_error)?;
            record_loom_folder_flight_event(&state, &workspace_id, &folder_id, "update").await;
            Ok(Json(folder))
        })
        .await
}

async fn delete_loom_folder(
    State(state): State<AppState>,
    Path((workspace_id, folder_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Delete,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            state
                .storage
                .delete_loom_folder(&workspace_id, &folder_id)
                .await
                .map_err(map_storage_error)?;
            record_loom_folder_flight_event(&state, &workspace_id, &folder_id, "delete").await;
            Ok(Json(json!({ "status": "deleted" })))
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct AddFolderMemberRequest {
    #[serde(default)]
    sort_order: Option<i32>,
}

async fn add_block_to_loom_folder(
    State(state): State<AppState>,
    Path((workspace_id, folder_id, block_id)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(payload): Json<AddFolderMemberRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            state
                .storage
                .add_block_to_loom_folder(&workspace_id, &folder_id, &block_id, payload.sort_order)
                .await
                .map_err(map_storage_error)?;
            record_loom_folder_flight_event(&state, &workspace_id, &folder_id, "add_member").await;
            Ok(Json(json!({ "status": "added" })))
        })
        .await
}

async fn remove_block_from_loom_folder(
    State(state): State<AppState>,
    Path((workspace_id, folder_id, block_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Delete,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            state
                .storage
                .remove_block_from_loom_folder(&workspace_id, &folder_id, &block_id)
                .await
                .map_err(map_storage_error)?;
            record_loom_folder_flight_event(&state, &workspace_id, &folder_id, "remove_member")
                .await;
            Ok(Json(json!({ "status": "removed" })))
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct LoomFolderBlocksQuery {
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
}

async fn list_loom_folder_blocks(
    State(state): State<AppState>,
    Path((workspace_id, folder_id)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<LoomFolderBlocksQuery>,
) -> ApiResult<Json<Vec<LoomBlock>>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let limit = query.limit.unwrap_or(100).min(500);
            let offset = query.offset.unwrap_or(0);
            let blocks = state
                .storage
                .list_loom_folder_blocks(&workspace_id, &folder_id, limit, offset)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(blocks))
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct LoomTagListQuery {
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct LoomTagNameQuery {
    canonical_name: String,
}

/// The tag hub that a tag name leads to. A click on a tag chip in a note asks this.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum LoomTagNameResolution {
    Missing,
    Resolved { block_id: String },
    Ambiguous { block_ids: Vec<String> },
}

async fn resolve_loom_tag_name(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<LoomTagNameQuery>,
) -> ApiResult<Json<LoomTagNameResolution>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    account
        .run(&state, &workspace_id, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let name = normalize_tag_name(&query.canonical_name);
            if name.is_empty() {
                return Ok(Json(LoomTagNameResolution::Missing));
            }
            let mut hubs = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                .loom_tag_hubs_named(&workspace_id, &name)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(match hubs.len() {
                0 => LoomTagNameResolution::Missing,
                1 => LoomTagNameResolution::Resolved {
                    block_id: hubs.remove(0),
                },
                _ => LoomTagNameResolution::Ambiguous { block_ids: hubs },
            }))
        })
        .await
}

/// Edges with this prefix are made and removed by [`connect_content_tags`] alone. An edge set by hand never has it.
const CONTENT_TAG_EDGE_PREFIX: &str = "KTAG-";

/// How many ids a new tag hub may try. The id of a deleted hub, or of one that got another name, is not free.
const CONTENT_TAG_HUB_IDS: u32 = 4;

fn content_tag_id(prefix: &str, parts: &[&str]) -> String {
    let mut key = String::new();
    for part in parts {
        key.push_str(&format!("|{}:{part}", part.len()));
    }
    format!("{prefix}{}", sha256_hex(key.as_bytes()))
}

/// Connects a Loom block of any kind with the tag hubs of the tags in its content, and makes a hub that is missing.
/// Call it after the content is stored, inside the login of the request.
///
/// It never fails the caller: a problem is logged, and since every id follows from the workspace, the block and the
/// tag, the next call completes what is missing. For the same reason the same tag from two sides at once gives one
/// hub. Only its own edges are removed; hubs and edges set by hand stay. Without a change it is one indexed read.
pub(crate) async fn connect_content_tags(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: &str,
    block_id: &str,
    content_json: &serde_json::Value,
) {
    let tags = content_tags(content_json);
    if let Err((status, Json(body))) =
        connect_block_tags(state, headers, workspace_id, block_id, tags).await
    {
        tracing::warn!(
            target: "handshake_core::loom_tags",
            workspace_id,
            block_id,
            status = status.as_u16(),
            error = body.error,
            "loom_content_tags_not_connected"
        );
    }
}

async fn connect_block_tags(
    state: &AppState,
    headers: &HeaderMap,
    workspace_id: &str,
    block_id: &str,
    tags: std::collections::BTreeSet<ContentTag>,
) -> ApiResult<()> {
    use crate::storage::surreal::resource_authority::ResourceAction;

    let mut obsolete: std::collections::HashSet<String> = state
        .storage
        .get_outgoing_edges(workspace_id, block_id)
        .await
        .map_err(map_storage_error)?
        .into_iter()
        .filter(|edge| {
            matches!(edge.edge_type, LoomEdgeType::Tag)
                && edge.edge_id.starts_with(CONTENT_TAG_EDGE_PREFIX)
        })
        .map(|edge| edge.edge_id)
        .collect();
    let mut missing = Vec::new();
    for tag in tags {
        let (kind, value) = match &tag {
            ContentTag::Name(name) => ("name", name),
            ContentTag::Hub(hub) => ("hub", hub),
        };
        let edge_id = content_tag_id(CONTENT_TAG_EDGE_PREFIX, &[block_id, kind, value]);
        if !obsolete.remove(&edge_id) {
            missing.push((tag, edge_id));
        }
    }

    let mut outcome = Ok(());
    if !missing.is_empty() {
        let account =
            loom_workspace_account(state, headers, workspace_id, ResourceAction::Create).await?;
        outcome = account
            .run(state, workspace_id, async {
                let mut outcome = Ok(());
                for (tag, edge_id) in missing {
                    let made = connect_block_tag(
                        state,
                        &account.ctx,
                        workspace_id,
                        block_id,
                        &tag,
                        &edge_id,
                    )
                    .await;
                    outcome = outcome.and(made);
                }
                outcome
            })
            .await;
    }
    if !obsolete.is_empty() {
        let account =
            loom_workspace_account(state, headers, workspace_id, ResourceAction::Update).await?;
        let removed = account
            .run(state, workspace_id, async {
                let mut outcome = Ok(());
                for edge_id in obsolete {
                    match delete_loom_edge_inner(state, &account.ctx, workspace_id, &edge_id).await
                    {
                        Err(error) if error.0 != StatusCode::NOT_FOUND => {
                            outcome = outcome.and(Err(error));
                        }
                        _ => {}
                    }
                }
                outcome
            })
            .await;
        outcome = outcome.and(removed);
    }
    outcome
}

async fn connect_block_tag(
    state: &AppState,
    ctx: &WriteContext,
    workspace_id: &str,
    block_id: &str,
    tag: &ContentTag,
    edge_id: &str,
) -> ApiResult<()> {
    let edge_to = |hub: String, title: Option<String>| {
        create_loom_edge_inner(
            state.clone(),
            workspace_id.to_owned(),
            CreateLoomEdgeRequest {
                edge_id: Some(edge_id.to_owned()),
                source_block_id: block_id.to_owned(),
                target_block_id: hub,
                edge_type: LoomEdgeType::Tag,
                created_by: LoomEdgeCreatedBy::User,
                crdt_site_id: None,
                source_anchor: None,
                target_title: title,
            },
            ctx.clone(),
        )
    };
    let settled = |made: ApiResult<Json<LoomEdge>>| match made {
        Err((_, Json(body))) if body.error == "loom_edge_exists" => Ok(()),
        made => made.map(|_| ()),
    };
    let name = match tag {
        ContentTag::Hub(hub) => return settled(edge_to(hub.clone(), None).await),
        ContentTag::Name(name) => name,
    };
    let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let mut outcome = Err(not_found("loom_tag_hub"));
    for turn in 0..CONTENT_TAG_HUB_IDS {
        // Asked before every new id, so that a hub made meanwhile is used and not doubled.
        let named = database
            .loom_tag_hubs_named(workspace_id, name)
            .await
            .map_err(map_storage_error)?;
        if let Some(hub) = named.into_iter().next() {
            return settled(edge_to(hub, None).await);
        }
        let hub = content_tag_id(
            crate::storage::surreal::loom_store::CONTENT_TAG_HUB_PREFIX,
            &[workspace_id, name, &turn.to_string()],
        );
        // The second try finds the hub that another save made in the meantime.
        for _ in 0..2 {
            match state.storage.get_loom_block(workspace_id, &hub).await {
                Ok(block) if normalize_tag_name(block.title.as_deref().unwrap_or("")) != *name => {
                    break;
                }
                Ok(_) | Err(StorageError::NotFound(_)) => {}
                Err(error) => return Err(map_storage_error(error)),
            }
            outcome = settled(edge_to(hub.clone(), Some(name.clone())).await);
            if outcome.is_ok() {
                return outcome;
            }
        }
    }
    outcome
}

/// MT-182: list all tag-hub blocks (tags as first-class blocks).
async fn list_loom_tag_hubs(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<LoomTagListQuery>,
) -> ApiResult<LoomListResponse<LoomBlock>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let limit = query.limit.unwrap_or(100).min(500);
            let offset = query.offset.unwrap_or(0);
            let answer = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                .list_tag_hubs_answer(&workspace_id, limit, offset)
                .await
                .map_err(map_storage_error)?;
            Ok((
                [(UNREADABLE_ENTRIES_HEADER, answer.unreadable.to_string())],
                Json(answer.results),
            ))
        })
        .await
}

/// MT-182: the tag-hub surface (block + sub-tags + tagged blocks + backlinks).
async fn get_loom_tag_hub(
    State(state): State<AppState>,
    Path((workspace_id, tag_block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            let request_id = Uuid::now_v7().to_string();
            let run_id =
                std::env::var("HSK_MT045_RUN_ID").unwrap_or_else(|_| "product-runtime".to_owned());
            get_loom_tag_hub_instrumented(state.clone(), workspace_id, tag_block_id)
                .instrument(tracing::info_span!(
                    "loom_tag_hub_request",
                    run_id,
                    request_id
                ))
                .await
        })
        .await
}

async fn get_loom_tag_hub_instrumented(
    state: AppState,
    workspace_id: String,
    tag_block_id: String,
) -> ApiResult<Response> {
    let workspace_lookup_started = Instant::now();
    ensure_workspace_exists(&state, &workspace_id).await?;
    tracing::info!(
        target: "handshake_core",
        event = "loom_tag_hub_stage_timing",
        stage = "workspace_lookup",
        elapsed_us = workspace_lookup_started.elapsed().as_micros(),
        "loom_tag_hub_stage_timing"
    );
    let storage_started = Instant::now();
    let hub = state
        .storage
        .get_tag_hub(&workspace_id, &tag_block_id)
        .await
        .map_err(map_storage_error)?;
    let storage_elapsed_us = storage_started.elapsed().as_micros();
    let serialize_started = Instant::now();
    let bytes = serde_json::to_vec(&hub).map_err(internal_error)?;
    let serialize_elapsed_us = serialize_started.elapsed().as_micros();
    let response_bytes = bytes.len();
    let handoff_started = Instant::now();
    let mut response = Response::new(axum::body::Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let handoff_elapsed_us = handoff_started.elapsed().as_micros();
    tracing::info!(
        target: "handshake_core",
        event = "loom_tag_hub_stage_timing",
        stage = "tag_hub_storage_total_after_workspace_lookup",
        elapsed_us = storage_elapsed_us,
        "loom_tag_hub_stage_timing"
    );
    tracing::info!(
        target: "handshake_core",
        event = "loom_tag_hub_stage_timing",
        stage = "json_serialization",
        response_bytes,
        elapsed_us = serialize_elapsed_us,
        "loom_tag_hub_stage_timing"
    );
    tracing::info!(
        target: "handshake_core",
        event = "loom_tag_hub_stage_timing",
        stage = "response_construction",
        response_bytes,
        elapsed_us = handoff_elapsed_us,
        "loom_tag_hub_stage_timing"
    );
    Ok(response)
}

#[derive(Debug, Deserialize, Default)]
struct LoomTagBlocksQuery {
    /// Include blocks tagged with descendant sub-tags (nested-tag membership).
    #[serde(default)]
    include_subtags: Option<bool>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
}

/// MT-182: blocks tagged with a tag (search filter by tag; optional nested).
async fn list_loom_blocks_for_tag(
    State(state): State<AppState>,
    Path((workspace_id, tag_block_id)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<LoomTagBlocksQuery>,
) -> ApiResult<Json<Vec<LoomBlock>>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let include_subtags = query.include_subtags.unwrap_or(false);
            let limit = query.limit.unwrap_or(100).min(500);
            let offset = query.offset.unwrap_or(0);
            let blocks = state
                .storage
                .list_blocks_for_tag(&workspace_id, &tag_block_id, include_subtags, limit, offset)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(blocks))
        })
        .await
}

/// MT-258 properties-panel patch: the typed LoomBlock fields PLUS tag editing.
/// Tags are NOT a column — they are `tag` loom_edges from this block to a
/// TagHub block. `add_tags`/`remove_tags` carry TagHub block ids; adding
/// creates a tag edge (reusing the create-edge path), removing deletes the
/// matching tag edge. After tag mutations the block metrics are recomputed so
/// the returned `derived.tag_count` reflects the real edge set.
#[derive(Debug, Deserialize, Default)]
struct LoomBlockPatchRequest {
    #[serde(flatten)]
    update: LoomBlockUpdate,
    /// TagHub block ids to attach as `tag` edges (reuses create_loom_edge).
    #[serde(default)]
    add_tags: Vec<String>,
    /// TagHub block ids whose `tag` edge from this block should be removed.
    #[serde(default)]
    remove_tags: Vec<String>,
}

/// Mirror the persisted write actor into the canonical Flight Recorder envelope. Actor identity is an
/// envelope field; Loom event payload schemas are deliberately closed and reject ad-hoc identity keys.
fn block_view_flight_actor(ctx: &WriteContext) -> (FlightRecorderActor, String) {
    let actor = match ctx.actor_kind {
        WriteActorKind::Human => FlightRecorderActor::Human,
        WriteActorKind::Ai => FlightRecorderActor::Agent,
        WriteActorKind::System => FlightRecorderActor::System,
    };
    let actor_id = ctx.actor_id.clone().unwrap_or_else(|| actor.to_string());
    (actor, actor_id)
}

/// MT-153: the background reconciler leaves pending rows younger than this to the request path
/// that committed them, so the two publishers never publish the same fresh event at once. Rows
/// whose request-path publication failed are still covered once they are older than this.
const BLOCK_VIEW_RECONCILER_SETTLE_SECS: i64 = 30;

fn spawn_block_view_reconciler(state: AppState) {
    tokio::spawn(async move {
        loop {
            if let Err(error) = reconcile_pending_block_view_events(
                &state,
                None,
                Some(chrono::Duration::seconds(BLOCK_VIEW_RECONCILER_SETTLE_SECS)),
            )
            .await
            {
                let (status, body) = error;
                tracing::error!(
                    target: "handshake_core::loom_api",
                    status = %status,
                    error = body.0.error,
                    "block_view_outbox_reconciliation_failed"
                );
            }
            // A bounded, quiet service-lifetime retry closes transient recorder
            // outages without quarantining or busy-looping durable intent.
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    });
}

async fn record_block_view_event_idempotent(
    state: &AppState,
    event: FlightRecorderEvent,
) -> ApiResult<()> {
    let existing = state
        .flight_recorder
        .list_events(EventFilter {
            event_id: Some(event.event_id),
            ..EventFilter::default()
        })
        .await
        .map_err(internal_error)?;
    if let Some(existing) = existing.first() {
        return if block_view_outbox::events_equal(existing, &event) {
            Ok(())
        } else {
            Err(map_storage_error(StorageError::Conflict(
                "block_view_flight_event_identity",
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
            .map_err(internal_error)?;
        if existing
            .first()
            .is_some_and(|existing| block_view_outbox::events_equal(existing, &event))
        {
            return Ok(());
        }
        return Err(internal_error(write_error));
    }
    // The caller marks the publication as done, so the row has to be in the store first.
    state
        .flight_recorder
        .confirm_recorded(event.event_id)
        .await
        .map_err(internal_error)
}

async fn reconcile_block_view_events(
    state: &AppState,
    workspace_id: Option<&str>,
    event_id: Option<Uuid>,
) -> ApiResult<()> {
    if let Some(event_id) = event_id {
        let workspace_id = workspace_id.ok_or_else(|| {
            map_storage_error(StorageError::Validation(
                "scoped block-view publication requires workspace_id",
            ))
        })?;
        let event = match block_view_outbox::load_scoped_publication(
            &state.surreal,
            workspace_id,
            event_id,
        )
        .await
        .map_err(map_storage_error)?
        {
            block_view_outbox::ScopedPublicationEvent::Published => return Ok(()),
            block_view_outbox::ScopedPublicationEvent::Pending(event) => event,
        };
        if let Err(error) = record_block_view_event_idempotent(state, event.clone()).await {
            let error_summary = format!("{}:{}", error.0, error.1 .0.error);
            block_view_outbox::record_failure(
                &state.surreal,
                workspace_id,
                event.event_id,
                &error_summary,
            )
            .await
            .map_err(map_storage_error)?;
            return Err(error);
        }
        block_view_outbox::mark_published(&state.surreal, workspace_id, event.event_id)
            .await
            .map_err(map_storage_error)?;
        return Ok(());
    }

    reconcile_pending_block_view_events(state, workspace_id, None).await
}

/// Drain pending block-view publications oldest first. With `min_age`, rows younger than it are
/// left to their request path; because a page is ordered by `created_at` (== event timestamp),
/// the first too-young row ends the pass.
async fn reconcile_pending_block_view_events(
    state: &AppState,
    workspace_id: Option<&str>,
    min_age: Option<chrono::Duration>,
) -> ApiResult<()> {
    loop {
        let pending = block_view_outbox::list_pending(&state.surreal, workspace_id, None, 200)
            .await
            .map_err(map_storage_error)?;
        let pending_count = pending.len();
        let mut first_error = None;
        let mut reached_unsettled = false;
        for (event_workspace_id, event) in pending {
            if min_age.is_some_and(|min_age| Utc::now() - event.timestamp < min_age) {
                reached_unsettled = true;
                break;
            }
            if let Err(error) = record_block_view_event_idempotent(state, event.clone()).await {
                let error_summary = format!("{}:{}", error.0, error.1 .0.error);
                block_view_outbox::record_failure(
                    &state.surreal,
                    &event_workspace_id,
                    event.event_id,
                    &error_summary,
                )
                .await
                .map_err(map_storage_error)?;
                first_error.get_or_insert(error);
                continue;
            }
            block_view_outbox::mark_published(&state.surreal, &event_workspace_id, event.event_id)
                .await
                .map_err(map_storage_error)?;
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        if reached_unsettled || pending_count < 200 {
            return Ok(());
        }
    }
}

async fn patch_loom_block_authenticated(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<LoomBlockPatchRequest>,
) -> ApiResult<Json<LoomBlock>> {
    use crate::storage::surreal::resource_authority::ResourceAction;

    // MT-109 C3: the tag-edge writes of this PATCH (Kanban card move) run in the same account
    // scope, with receipts bound to the block workspace and stamped with the session principal.
    let account = loom_block_account(&state, &headers, &block_id, ResourceAction::Update).await?;
    let scope = loom_search_scope(&account.authority, &workspace_id)?;
    let ctx = account.ctx.clone();
    let scoped_state = state.clone();
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            patch_loom_block_inner(scoped_state, workspace_id, block_id, payload, ctx, Some(scope)),
        )
        .await
}

async fn patch_loom_block_inner(
    state: AppState,
    workspace_id: String,
    block_id: String,
    payload: LoomBlockPatchRequest,
    ctx: WriteContext,
    scope: Option<ExactResourceScopeAttribution>,
) -> ApiResult<Json<LoomBlock>> {
    ensure_workspace_exists(&state, &workspace_id).await?;

    let LoomBlockPatchRequest {
        update,
        add_tags,
        remove_tags,
    } = payload;

    let mut fields_changed: Vec<&'static str> = Vec::new();
    if update.title.is_some() {
        fields_changed.push("title");
    }
    if update.pinned.is_some() {
        fields_changed.push("pinned");
    }
    if update.favorite.is_some() {
        fields_changed.push("favorite");
    }
    if update.journal_date.is_some() {
        fields_changed.push("journal_date");
    }
    if update.pin_order.is_some() {
        fields_changed.push("pin_order");
    }

    let tags_mutated = !add_tags.is_empty() || !remove_tags.is_empty();
    // MT-153: with no block field set, update_loom_block only reads the unchanged row (and
    // checks expected_updated_at); a tag-only PATCH re-reads the block after its edge writes,
    // so that record-user read is skipped there. A stale-check-only PATCH keeps it.
    let block_update_skipped =
        tags_mutated && fields_changed.is_empty() && update.expected_updated_at.is_none();
    let mut block = if block_update_skipped {
        None
    } else {
        Some(
            state
                .storage
                .update_loom_block(&ctx, &workspace_id, &block_id, update)
                .await
                .map_err(map_storage_error)?,
        )
    };

    if tags_mutated {
        // The current tag edges from this block (so add is idempotent and remove
        // can locate the precise edge id to delete).
        let edges = state
            .storage
            .list_loom_edges_for_block(&workspace_id, &block_id)
            .await
            .map_err(map_storage_error)?;
        // True once a tag edge was created or deleted. Each create_loom_edge/delete_loom_edge
        // transaction recomputes mention/tag/backlink counts for both endpoints, the card being
        // the source (storage/surreal/loom_store.rs create and delete transactions).
        let mut edges_changed = false;

        // MT-153 F2: a Kanban card move -- exactly one new tag and exactly one existing tag
        // edge of this card removed, on different hubs -- runs as ONE transaction (both
        // receipts, both edge writes, one recount per affected block). Every other shape keeps
        // the per-edge path below.
        let removable: Vec<_> = remove_tags
            .iter()
            .flat_map(|tag_block_id| {
                edges.iter().filter(|edge| {
                    edge.edge_type == LoomEdgeType::Tag
                        && edge.source_block_id == block_id
                        && edge.target_block_id == *tag_block_id
                })
            })
            .collect();
        let mut moved = false;
        if let ([add_tag], [removed]) = (add_tags.as_slice(), removable.as_slice()) {
            let already_tagged = edges.iter().any(|edge| {
                edge.edge_type == LoomEdgeType::Tag
                    && edge.source_block_id == block_id
                    && edge.target_block_id == *add_tag
            });
            if remove_tags.len() == 1 && removed.target_block_id != *add_tag && !already_tagged {
                // The target must be a real TagHub block (parity with create_loom_edge).
                let target = state
                    .storage
                    .get_loom_block(&workspace_id, add_tag)
                    .await
                    .map_err(map_storage_error)?;
                if !matches!(target.content_type, LoomBlockContentType::TagHub) {
                    return Err(bad_request("HSK-400-LOOM-TAG-TARGET-MUST-BE-TAG_HUB"));
                }
                crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
                    .move_loom_tag_edge(
                        &ctx,
                        NewLoomEdge {
                            edge_id: None,
                            workspace_id: workspace_id.clone(),
                            source_block_id: block_id.clone(),
                            target_block_id: add_tag.clone(),
                            edge_type: LoomEdgeType::Tag,
                            created_by: LoomEdgeCreatedBy::User,
                            crdt_site_id: None,
                            source_anchor: None,
                        },
                        removed,
                    )
                    .await
                    .map_err(map_storage_error)?;
                edges_changed = true;
                moved = true;
            }
        }
        let moved = moved;

        for tag_block_id in add_tags.iter().filter(|_| !moved) {
            // The target must be a real TagHub block (parity with create_loom_edge).
            let target = state
                .storage
                .get_loom_block(&workspace_id, tag_block_id)
                .await
                .map_err(map_storage_error)?;
            if !matches!(target.content_type, LoomBlockContentType::TagHub) {
                return Err(bad_request("HSK-400-LOOM-TAG-TARGET-MUST-BE-TAG_HUB"));
            }
            let already_tagged = edges.iter().any(|edge| {
                edge.edge_type == LoomEdgeType::Tag
                    && edge.source_block_id == block_id
                    && edge.target_block_id == *tag_block_id
            });
            if already_tagged {
                continue;
            }
            state
                .storage
                .create_loom_edge(
                    &ctx,
                    NewLoomEdge {
                        edge_id: None,
                        workspace_id: workspace_id.clone(),
                        source_block_id: block_id.clone(),
                        target_block_id: tag_block_id.clone(),
                        edge_type: LoomEdgeType::Tag,
                        created_by: LoomEdgeCreatedBy::User,
                        crdt_site_id: None,
                        source_anchor: None,
                    },
                )
                .await
                .map_err(map_storage_error)?;
            edges_changed = true;
        }

        for tag_block_id in remove_tags.iter().filter(|_| !moved) {
            for edge in edges.iter().filter(|edge| {
                edge.edge_type == LoomEdgeType::Tag
                    && edge.source_block_id == block_id
                    && edge.target_block_id == *tag_block_id
            }) {
                state
                    .storage
                    .delete_loom_edge(&ctx, &workspace_id, &edge.edge_id)
                    .await
                    .map_err(map_storage_error)?;
                edges_changed = true;
            }
        }

        fields_changed.push("tags");
        // Recompute derived metrics so the returned tag_count is authoritative. MT-153: when an
        // edge was created or deleted, its own transaction already recomputed this card's
        // mention/tag/backlink counts with the same formulas after the last change, so the extra
        // recompute is skipped; with no edge change this call remains the only recompute.
        if !edges_changed {
            state
                .storage
                .recompute_block_metrics(&workspace_id, &block_id)
                .await
                .map_err(map_storage_error)?;
        }
        block = Some(
            state
                .storage
                .get_loom_block(&workspace_id, &block_id)
                .await
                .map_err(map_storage_error)?,
        );
    }
    let block = block.ok_or_else(|| map_storage_error(StorageError::NotFound("loom_block")))?;

    let (flight_actor, flight_actor_id) = block_view_flight_actor(&ctx);
    let mut event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomBlockUpdated,
        flight_actor,
        Uuid::now_v7(),
        json!({
            "type": "loom_block_updated",
            "block_id": block_id,
            "fields_changed": fields_changed,
            "tags_added": add_tags,
            "tags_removed": remove_tags,
            "updated_by": "user",
        }),
    )
    .with_actor_id(flight_actor_id)
    .with_wsids(vec![workspace_id]);
    if let Some(scope) = scope.as_ref().filter(|_| tags_mutated) {
        scope
            .stamp_json_object(&mut event.payload)
            .map_err(internal_error)?;
    }
    let _ = state.flight_recorder.record_event(event).await;

    // WP-KERNEL-009 MT-264: an edited title/text changes the block's flattened
    // search text, so refresh the semantic embedding projection too (the
    // keyword/trigram row is refreshed in storage update_loom_block). No-op
    // decline when no embedding model is configured. MT-153: a tag-only PATCH (no block field,
    // update_loom_block not run) leaves title, filename and full text -- the only inputs of the
    // search text and embedding -- unchanged, and tag search reads loom_edges live
    // (search_store.rs loom_search_v2), so the projection rewrite and its receipt are skipped.
    if !block_update_skipped {
        refresh_loom_block_embedding(&state, &block, scope.as_ref()).await;
    }

    Ok(Json(block))
}

async fn delete_loom_block_authenticated(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};

    let account = loom_account(
        &state,
        &headers,
        ResourceKind::LoomBlock,
        &block_id,
        ResourceAction::Delete,
    )
    .await?;
    let ctx = account.ctx.clone();
    let scoped_state = state.clone();
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            delete_loom_block_inner(scoped_state, workspace_id, block_id, ctx),
        )
        .await
}

async fn delete_loom_block_inner(
    state: AppState,
    workspace_id: String,
    block_id: String,
    ctx: WriteContext,
) -> ApiResult<Json<serde_json::Value>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    let existing = state
        .storage
        .get_loom_block(&workspace_id, &block_id)
        .await
        .map_err(map_storage_error)?;

    state
        .storage
        .delete_loom_block(&ctx, &workspace_id, &block_id)
        .await
        .map_err(map_storage_error)?;

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomBlockDeleted,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_block_deleted",
            "block_id": block_id,
            "workspace_id": workspace_id,
            "content_type": existing.content_type.as_str(),
            "had_asset": existing.asset_id.is_some(),
        }),
    )
    .with_wsids(vec![existing.workspace_id]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok(Json(json!({ "status": "deleted" })))
}

#[derive(Debug, Deserialize)]
struct CreateLoomEdgeRequest {
    #[serde(default)]
    edge_id: Option<String>,
    source_block_id: String,
    target_block_id: String,
    edge_type: LoomEdgeType,
    created_by: LoomEdgeCreatedBy,
    #[serde(default)]
    crdt_site_id: Option<String>,
    #[serde(default)]
    source_anchor: Option<crate::storage::LoomSourceAnchor>,
    #[serde(default)]
    target_title: Option<String>,
}

async fn ensure_edge_target_exists(
    state: &AppState,
    ctx: &WriteContext,
    workspace_id: &str,
    edge_type: &LoomEdgeType,
    target_block_id: &str,
    target_title: Option<String>,
) -> ApiResult<()> {
    match state
        .storage
        .get_loom_block(workspace_id, target_block_id)
        .await
    {
        Ok(_) => Ok(()),
        Err(StorageError::NotFound(_)) => {
            let (content_type, title) = match edge_type {
                LoomEdgeType::Mention => (LoomBlockContentType::Note, target_title),
                LoomEdgeType::Tag | LoomEdgeType::SubTag => {
                    (LoomBlockContentType::TagHub, target_title)
                }
                LoomEdgeType::Parent | LoomEdgeType::AiSuggested => {
                    (LoomBlockContentType::Note, target_title)
                }
            };

            let title = title.ok_or_else(|| bad_request("HSK-400-LOOM-TARGET-TITLE-REQUIRED"))?;
            let created = state
                .storage
                .create_loom_block(
                    ctx,
                    NewLoomBlock {
                        block_id: Some(target_block_id.to_string()),
                        workspace_id: workspace_id.to_string(),
                        content_type,
                        document_id: None,
                        asset_id: None,
                        title: Some(title),
                        original_filename: None,
                        content_hash: None,
                        pinned: false,
                        journal_date: None,
                        imported_at: None,
                        derived: LoomBlockDerived::default(),
                    },
                )
                .await
                .map_err(map_storage_error)?;
            // MT-177: an auto-created link/tag target is also a LoomBlock and
            // must resolve to ProjectKnowledgeIndex + EventLedger authority. Under an account
            // scope the create is the owned bundle, which already wrote that bridge (MT-109 C3).
            if crate::storage::surreal::current_record_user_scope().is_none() {
                state
                    .storage
                    .bridge_loom_block_to_knowledge(ctx, workspace_id, &created.block_id)
                    .await
                    .map_err(map_storage_error)?;
            }
            Ok(())
        }
        Err(err) => Err(map_storage_error(err)),
    }
}

/// MT-109 C3: edges are created as the account's record user under the workspace create grant
/// (an auto-created link/tag target is an owned block); the edge row permission re-checks the
/// source block edit grant and the target block read grant.
async fn create_loom_edge_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<CreateLoomEdgeRequest>,
) -> ApiResult<Json<LoomEdge>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let ctx = account.ctx.clone();
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            create_loom_edge_inner(state.clone(), workspace_id, payload, ctx),
        )
        .await
}

async fn create_loom_edge_inner(
    state: AppState,
    workspace_id: String,
    payload: CreateLoomEdgeRequest,
    ctx: WriteContext,
) -> ApiResult<Json<LoomEdge>> {
    ensure_workspace_exists(&state, &workspace_id).await?;

    state
        .storage
        .get_loom_block(&workspace_id, &payload.source_block_id)
        .await
        .map_err(map_storage_error)?;

    ensure_edge_target_exists(
        &state,
        &ctx,
        &workspace_id,
        &payload.edge_type,
        &payload.target_block_id,
        payload.target_title.clone(),
    )
    .await?;

    if matches!(payload.edge_type, LoomEdgeType::Tag | LoomEdgeType::SubTag) {
        let target = state
            .storage
            .get_loom_block(&workspace_id, &payload.target_block_id)
            .await
            .map_err(map_storage_error)?;
        if !matches!(target.content_type, LoomBlockContentType::TagHub) {
            return Err(bad_request("HSK-400-LOOM-TAG-TARGET-MUST-BE-TAG_HUB"));
        }
    }

    if let Some(anchor) = &payload.source_anchor {
        if anchor.offset_start < 0
            || anchor.offset_end < 0
            || anchor.offset_end < anchor.offset_start
        {
            return Err(bad_request("HSK-400-LOOM-INVALID-SOURCE-ANCHOR"));
        }
    }

    let edge = state
        .storage
        .create_loom_edge(
            &ctx,
            NewLoomEdge {
                edge_id: payload.edge_id,
                workspace_id: workspace_id.clone(),
                source_block_id: payload.source_block_id.clone(),
                target_block_id: payload.target_block_id.clone(),
                edge_type: payload.edge_type.clone(),
                created_by: payload.created_by.clone(),
                crdt_site_id: payload.crdt_site_id,
                source_anchor: payload.source_anchor,
            },
        )
        .await
        .map_err(map_storage_error)?;

    let edge_event = json!({
        "type": "loom_edge_created",
        "edge_id": edge.edge_id.clone(),
        "source_block_id": edge.source_block_id.clone(),
        "target_block_id": edge.target_block_id.clone(),
        "edge_type": edge.edge_type.as_str(),
        "created_by": edge.created_by.as_str(),
    });
    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomEdgeCreated,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        edge_event,
    )
    .with_wsids(vec![workspace_id]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok(Json(edge))
}

async fn delete_loom_edge(
    State(state): State<AppState>,
    Path((workspace_id, edge_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomEdge>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Delete,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            delete_loom_edge_inner(&state, &account.ctx, &workspace_id, &edge_id)
                .await
                .map(Json)
        })
        .await
}

async fn delete_loom_edge_inner(
    state: &AppState,
    ctx: &WriteContext,
    workspace_id: &str,
    edge_id: &str,
) -> ApiResult<LoomEdge> {
    let edge = state
        .storage
        .delete_loom_edge(ctx, workspace_id, edge_id)
        .await
        .map_err(map_storage_error)?;

    let edge_event = json!({
        "type": "loom_edge_deleted",
        "edge_id": edge.edge_id.clone(),
        "edge_type": edge.edge_type.as_str(),
        "deleted_by": "user",
    });
    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomEdgeDeleted,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        edge_event,
    )
    .with_wsids(vec![workspace_id.to_owned()]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok(edge)
}

#[derive(Debug, Deserialize, Clone)]
struct LoomImportRequest {
    bytes_b64: String,
    #[serde(default)]
    original_filename: Option<String>,
    #[serde(default)]
    mime: Option<String>,
}

/// The route takes the file itself, or names an Atelier intake item whose file Atelier holds.
#[derive(Debug, Deserialize)]
struct LoomImportBody {
    #[serde(default)]
    intake_item_id: Option<Uuid>,
    #[serde(default)]
    bytes_b64: Option<String>,
    #[serde(default)]
    original_filename: Option<String>,
    #[serde(default)]
    mime: Option<String>,
}

#[derive(Debug, Serialize)]
struct LoomImportResult {
    dedup_hit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    existing_block_id: Option<String>,
    block_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    asset_id: Option<String>,
    content_hash: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

/// MT-109 C3 + MT-153 C4: the asset, blob and owned file block are written as the account's record
/// user under the workspace create grant, and the preview job is enqueued and run under the same
/// account authority (Master Spec 02-system-architecture.md:2773: no root job start for a user).
async fn import_loom_asset_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<LoomImportBody>, JsonRejection>,
) -> ApiResult<Json<LoomImportResult>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let Json(body) = payload.map_err(|rejection| match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => import_too_large(),
        status => (
            status,
            Json(ErrorResponse {
                error: "HSK-400-LOOM-IMPORT-BODY",
            }),
        ),
    })?;
    let large = body
        .bytes_b64
        .as_ref()
        .map_or(true, |bytes| bytes.len() > LARGE_IMPORT_B64_BYTES);
    let _permit = if large {
        Some(LARGE_IMPORTS.acquire().await.map_err(internal_error)?)
    } else {
        None
    };
    let payload = match (body.intake_item_id, body.bytes_b64) {
        (None, Some(bytes_b64)) => LoomImportRequest {
            bytes_b64,
            original_filename: body.original_filename,
            mime: body.mime,
        },
        (Some(item_id), None) => {
            let (file_name, original) =
                crate::api::atelier::intake_item_original(&state, &headers, item_id)
                    .await
                    .map_err(|(status, Json(denied))| {
                        (
                            status,
                            Json(ErrorResponse {
                                error: denied.error,
                            }),
                        )
                    })?
                    .ok_or_else(|| {
                        not_found(
                            "HSK-404-LOOM-IMPORT: Atelier holds no copy of this file, only its checksum",
                        )
                    })?;
            LoomImportRequest {
                bytes_b64: STANDARD.encode(&original.bytes),
                original_filename: Some(file_name),
                mime: Some(original.asset.mime),
            }
        }
        _ => return Err(bad_request("HSK-400-LOOM-IMPORT-BODY")),
    };
    let ctx = account.ctx.clone();
    let loom_workspace = workspace_id.clone();
    let (result, preview_job) = account
        .run(
            &state,
            &loom_workspace,
            import_loom_asset_inner(state.clone(), workspace_id, payload, ctx),
        )
        .await?;
    if let Some(job_inputs) = preview_job {
        account
            .run(
                &state,
                &loom_workspace,
                enqueue_loom_preview_job(&state, job_inputs),
            )
            .await?;
    }
    Ok(Json(result))
}

/// Enqueues the real background preview generation job (same protocol for import and retry).
async fn enqueue_loom_preview_job(
    state: &AppState,
    job_inputs: serde_json::Value,
) -> ApiResult<()> {
    let capability_profile_id = state
        .capability_registry
        .profile_for_job_request(
            crate::storage::JobKind::LoomPreviewGenerate.as_str(),
            "hsk.loom.preview_generate@v1",
        )
        .map_err(internal_error)?;
    let job = crate::jobs::create_job(
        state,
        crate::storage::JobKind::LoomPreviewGenerate,
        "hsk.loom.preview_generate@v1",
        capability_profile_id.id.as_str(),
        Some(job_inputs),
        Vec::new(),
    )
    .await
    .map_err(|error| match error {
        crate::jobs::JobError::Storage(StorageError::Guard("HSK-403-PROTECTED-RESOURCE")) => {
            loom_denied()
        }
        other => internal_error(other),
    })?;
    let _ = crate::workflows::start_workflow_for_job(state, job, None).await;
    Ok(())
}

async fn import_loom_asset_inner(
    state: AppState,
    workspace_id: String,
    payload: LoomImportRequest,
    ctx: WriteContext,
) -> ApiResult<(LoomImportResult, Option<serde_json::Value>)> {
    ensure_workspace_exists(&state, &workspace_id).await?;

    let bytes = STANDARD
        .decode(payload.bytes_b64.as_bytes())
        .map_err(|_| bad_request("HSK-400-LOOM-INVALID-BASE64"))?;
    if bytes.len() > LOOM_IMPORT_MAX_BYTES {
        return Err(import_too_large());
    }
    if bytes.is_empty() {
        return Err(bad_request("HSK-400-LOOM-EMPTY-PAYLOAD"));
    }
    let content_hash = sha256_hex(&bytes);
    let handshake_root = resolve_handshake_root().map_err(internal_error)?;

    if let Some(existing) = state
        .storage
        .find_loom_block_by_content_hash(&workspace_id, &content_hash)
        .await
        .map_err(map_storage_error)?
    {
        if let Some(asset_id) = &existing.asset_id {
            let asset = state
                .storage
                .get_asset(&workspace_id, asset_id)
                .await
                .map_err(map_storage_error)?;
            read_loom_asset_bytes(state.storage.as_ref(), &ctx, &handshake_root, &asset)
                .await
                .map_err(map_storage_error)?;
        }
        let attempted_filename = payload
            .original_filename
            .clone()
            .unwrap_or_else(|| "unknown".to_string());

        let existing_block_id = existing.block_id.clone();
        let existing_workspace_id = existing.workspace_id.clone();
        let event = FlightRecorderEvent::new(
            FlightRecorderEventType::LoomDedupHit,
            FlightRecorderActor::Human,
            Uuid::now_v7(),
            json!({
                "type": "loom_dedup_hit",
                "workspace_id": workspace_id,
                "content_hash": content_hash,
                "existing_block_id": existing_block_id,
                "attempted_filename": attempted_filename,
            }),
        )
        .with_wsids(vec![existing_workspace_id]);
        let _ = state.flight_recorder.record_event(event).await;

        return Ok((
            LoomImportResult {
                dedup_hit: true,
                existing_block_id: Some(existing.block_id.clone()),
                block_id: existing.block_id,
                asset_id: existing.asset_id,
                content_hash,
            },
            None,
        ));
    }

    let mime = payload
        .mime
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let kind = "original".to_string();

    let asset = match state
        .storage
        .find_asset_by_content_hash(&workspace_id, &content_hash)
        .await
        .map_err(map_storage_error)?
    {
        Some(existing) => existing,
        None => state
            .storage
            .create_asset(
                &ctx,
                NewAsset {
                    workspace_id: workspace_id.clone(),
                    kind: kind.clone(),
                    mime: mime.clone(),
                    original_filename: payload.original_filename.clone(),
                    content_hash: content_hash.clone(),
                    size_bytes: bytes.len() as i64,
                    width: None,
                    height: None,
                    classification: "low".to_string(),
                    exportable: true,
                    is_proxy_of: None,
                    proxy_asset_id: None,
                },
            )
            .await
            .map_err(map_storage_error)?,
    };

    let retention_ttl_days = state
        .storage
        .get_loom_artifact_binding(&workspace_id, &asset.asset_id)
        .await
        .map_err(map_storage_error)?
        .and_then(|binding| binding.retention_ttl_days);
    let asset = materialize_loom_asset(
        state.storage.as_ref(),
        &ctx,
        &handshake_root,
        NewAsset {
            workspace_id: asset.workspace_id.clone(),
            kind: asset.kind.clone(),
            mime: asset.mime.clone(),
            original_filename: asset.original_filename.clone(),
            content_hash: asset.content_hash.clone(),
            size_bytes: asset.size_bytes,
            width: asset.width,
            height: asset.height,
            classification: asset.classification.clone(),
            exportable: asset.exportable,
            is_proxy_of: asset.is_proxy_of.clone(),
            proxy_asset_id: asset.proxy_asset_id.clone(),
        },
        &bytes,
        retention_ttl_days,
    )
    .await
    .map_err(map_storage_error)?;

    let derived = LoomBlockDerived {
        preview_status: PreviewStatus::Pending,
        ..LoomBlockDerived::default()
    };

    let block = state
        .storage
        .create_loom_block(
            &ctx,
            NewLoomBlock {
                block_id: None,
                workspace_id: workspace_id.clone(),
                content_type: LoomBlockContentType::File,
                document_id: None,
                asset_id: Some(asset.asset_id.clone()),
                title: None,
                original_filename: payload.original_filename.clone(),
                content_hash: Some(content_hash.clone()),
                pinned: false,
                journal_date: None,
                imported_at: Some(Utc::now()),
                derived,
            },
        )
        .await
        .map_err(map_storage_error)?;

    // MT-177: the imported file block resolves to ProjectKnowledgeIndex +
    // EventLedger authority before we report success. Under an account scope the create is the
    // owned bundle, which already wrote that bridge (MT-109 C3).
    if crate::storage::surreal::current_record_user_scope().is_none() {
        state
            .storage
            .bridge_loom_block_to_knowledge(&ctx, &workspace_id, &block.block_id)
            .await
            .map_err(map_storage_error)?;
    }

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomBlockCreated,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_block_created",
            "block_id": block.block_id.clone(),
            "workspace_id": block.workspace_id.clone(),
            "content_type": block.content_type.as_str(),
            "asset_id": asset.asset_id.clone(),
            "content_hash": content_hash.clone(),
        }),
    )
    .with_wsids(vec![workspace_id.clone()]);
    let _ = state.flight_recorder.record_event(event).await;

    let preview_job = json!({
        "workspace_id": workspace_id.clone(),
        "block_id": block.block_id.clone(),
        "asset_id": block.asset_id.clone(),
        "content_hash": content_hash.clone(),
        "requested_tier": 1,
    });

    Ok((
        LoomImportResult {
            dedup_hit: false,
            existing_block_id: None,
            block_id: block.block_id,
            asset_id: block.asset_id,
            content_hash,
        },
        Some(preview_job),
    ))
}

async fn get_asset_metadata(
    State(state): State<AppState>,
    Path((workspace_id, asset_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<Asset>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let asset = state
                .storage
                .get_asset(&workspace_id, &asset_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(asset))
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct AssetContentQuery {
    /// MT-259: serve a derived cache tier (thumb|preview|poster|full) instead of
    /// the original. Absent / `full` -> original blob.
    #[serde(default)]
    tier: Option<String>,
}

/// MT-259 GAP-LM-009b: parse a single-range `bytes=START-END` header against a
/// known total length. Returns `Ok(Some((start, end_inclusive)))` for a valid
/// satisfiable range, `Ok(None)` when there is no Range header, and
/// `Err(())` when the range is syntactically present but unsatisfiable (416).
fn parse_byte_range(headers: &axum::http::HeaderMap, total: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(value) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return Ok(None);
    };
    let spec = match value.strip_prefix("bytes=") {
        Some(s) => s.trim(),
        None => return Err(()),
    };
    // Only the first range of a (possibly multi) spec is honored.
    let first = spec.split(',').next().unwrap_or("").trim();
    let (start_s, end_s) = match first.split_once('-') {
        Some(parts) => parts,
        None => return Err(()),
    };
    if total == 0 {
        return Err(());
    }
    let last = total - 1;
    let (start, end) = if start_s.is_empty() {
        // suffix range: bytes=-N  -> last N bytes
        let n: u64 = end_s.parse().map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        let n = n.min(total);
        (total - n, last)
    } else {
        let start: u64 = start_s.parse().map_err(|_| ())?;
        let end = if end_s.is_empty() {
            last
        } else {
            end_s.parse::<u64>().map_err(|_| ())?.min(last)
        };
        (start, end)
    };
    if start > last || start > end {
        return Err(());
    }
    Ok(Some((start, end)))
}

async fn get_asset_content(
    State(state): State<AppState>,
    Path((workspace_id, asset_id)): Path<(String, String)>,
    Query(query): Query<AssetContentQuery>,
    headers: axum::http::HeaderMap,
) -> ApiResult<Response> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;

            let original = state
                .storage
                .get_asset(&workspace_id, &asset_id)
                .await
                .map_err(map_storage_error)?;

            // MT-259: tier selection. `full`/absent serves the original; a derived tier
            // serves the tier's blob (only when that tier row is `ready`).
            let serve_asset = match query
                .tier
                .as_deref()
                .filter(|t| !t.is_empty() && *t != "full")
            {
                None => original.clone(),
                Some(tier_str) => {
                    let tier = crate::storage::MediaTier::from_str(tier_str)
                        .map_err(|_| bad_request("invalid_tier"))?;
                    let row = state
                        .storage
                        .get_media_tier(&workspace_id, &asset_id, tier)
                        .await
                        .map_err(map_storage_error)?
                        .ok_or_else(|| not_found("tier_not_available"))?;
                    if row.status != crate::storage::MediaTierStatus::Ready {
                        return Err(not_found("tier_not_ready"));
                    }
                    let tier_asset_id = row
                        .tier_asset_id
                        .ok_or_else(|| not_found("tier_not_available"))?;
                    state
                        .storage
                        .get_asset(&workspace_id, &tier_asset_id)
                        .await
                        .map_err(map_storage_error)?
                }
            };

            let handshake_root = resolve_handshake_root().map_err(internal_error)?;
            let bytes = read_loom_asset_bytes(
                state.storage.as_ref(),
                &account.ctx,
                &handshake_root,
                &serve_asset,
            )
            .await
            .map_err(map_storage_error)?;
            let total = bytes.len() as u64;

            let content_type = HeaderValue::from_str(serve_asset.mime.as_str())
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));

            // GAP-LM-009b: honor HTTP Range so long-video seeking streams a slice.
            match parse_byte_range(&headers, total) {
                Err(()) => {
                    // Syntactically present but unsatisfiable -> 416 + Content-Range *.
                    let mut response = Response::new(axum::body::Body::empty());
                    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                    response.headers_mut().insert(
                        header::CONTENT_RANGE,
                        HeaderValue::from_str(&format!("bytes */{total}"))
                            .unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
                    );
                    response
                        .headers_mut()
                        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                    Ok(response)
                }
                Ok(Some((start, end))) => {
                    let len = end - start + 1;
                    let buf = bytes[start as usize..=end as usize].to_vec();

                    let mut response = Response::new(axum::body::Body::from(buf));
                    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
                    let h = response.headers_mut();
                    h.insert(header::CONTENT_TYPE, content_type);
                    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                    h.insert(
                        header::CONTENT_RANGE,
                        HeaderValue::from_str(&format!("bytes {start}-{end}/{total}"))
                            .unwrap_or_else(|_| HeaderValue::from_static("bytes 0-0/0")),
                    );
                    h.insert(
                        header::CONTENT_LENGTH,
                        HeaderValue::from_str(&len.to_string())
                            .unwrap_or_else(|_| HeaderValue::from_static("0")),
                    );
                    Ok(response)
                }
                Ok(None) => {
                    let mut response = Response::new(axum::body::Body::from(bytes));
                    *response.status_mut() = StatusCode::OK;
                    let h = response.headers_mut();
                    h.insert(header::CONTENT_TYPE, content_type);
                    // Advertise range support so clients (video) can seek.
                    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                    h.insert(
                        header::CONTENT_LENGTH,
                        HeaderValue::from_str(&total.to_string())
                            .unwrap_or_else(|_| HeaderValue::from_static("0")),
                    );
                    Ok(response)
                }
            }
        })
        .await
}

async fn get_asset_thumbnail(
    State(state): State<AppState>,
    Path((workspace_id, asset_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;

            let Some(block) = state
                .storage
                .find_loom_block_by_asset_id(&workspace_id, &asset_id)
                .await
                .map_err(map_storage_error)?
            else {
                return Err(not_found("loom_block_not_found"));
            };

            let Some(thumbnail_asset_id) = block.derived.thumbnail_asset_id else {
                return Err(not_found("thumbnail_not_available"));
            };

            let thumb = state
                .storage
                .get_asset(&workspace_id, &thumbnail_asset_id)
                .await
                .map_err(map_storage_error)?;

            let handshake_root = resolve_handshake_root().map_err(internal_error)?;
            let bytes = read_loom_asset_bytes(
                state.storage.as_ref(),
                &account.ctx,
                &handshake_root,
                &thumb,
            )
            .await
            .map_err(map_storage_error)?;

            let mut response = Response::new(axum::body::Body::from(bytes));
            *response.status_mut() = StatusCode::OK;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_str(thumb.mime.as_str())
                    .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
            );
            Ok(response)
        })
        .await
}

// ===== MT-259 MediaCacheTiers API ====================================

#[derive(Debug, Serialize)]
struct MediaTierView {
    tier: String,
    status: String,
    tier_asset_id: Option<String>,
    content_hash: Option<String>,
    failure_reason: Option<String>,
    attempt_count: i32,
}

impl From<crate::storage::MediaAssetTier> for MediaTierView {
    fn from(t: crate::storage::MediaAssetTier) -> Self {
        MediaTierView {
            tier: t.tier.as_str().to_string(),
            status: t.status.as_str().to_string(),
            tier_asset_id: t.tier_asset_id,
            content_hash: t.content_hash,
            failure_reason: t.failure_reason,
            attempt_count: t.attempt_count,
        }
    }
}

#[derive(Debug, Serialize)]
struct ListTiersResponse {
    tiers: Vec<MediaTierView>,
}

async fn list_asset_tiers(
    State(state): State<AppState>,
    Path((workspace_id, asset_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<ListTiersResponse>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            // Confirm the asset exists (404 otherwise).
            state
                .storage
                .get_asset(&workspace_id, &asset_id)
                .await
                .map_err(map_storage_error)?;
            let tiers = state
                .storage
                .list_media_tiers(&workspace_id, &asset_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(ListTiersResponse {
                tiers: tiers.into_iter().map(MediaTierView::from).collect(),
            }))
        })
        .await
}

#[derive(Debug, Serialize)]
struct RetryTierResponse {
    tier: String,
    status: String,
    attempt_count: i32,
    requeued: bool,
}

/// MT-259 + MT-109 C3: the tier flip runs as the account's record user under the workspace update
/// grant (the deny-by-default gate for a job start); the regeneration job is then enqueued on the
/// kernel job queue.
async fn retry_asset_tier(
    State(state): State<AppState>,
    Path((workspace_id, asset_id, tier_str)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<RetryTierResponse>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let tier =
        crate::storage::MediaTier::from_str(&tier_str).map_err(|_| bad_request("invalid_tier"))?;
    let loom_workspace = workspace_id.clone();
    let (updated, block_id) = account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let block = state
                .storage
                .find_loom_block_by_asset_id(&workspace_id, &asset_id)
                .await
                .map_err(map_storage_error)?
                .ok_or_else(|| not_found("loom_block_not_found"))?;
            // Flip status -> pending; storage bumps attempt_count on the failed->pending
            // transition so the retry is recorded and never silent.
            let updated = state
                .storage
                .set_media_tier_status(
                    &account.ctx,
                    &workspace_id,
                    &asset_id,
                    tier,
                    crate::storage::MediaTierStatus::Pending,
                    None,
                )
                .await
                .map_err(map_storage_error)?;
            Ok((updated, block.block_id))
        })
        .await?;

    // Requeue the real background generation job (same protocol as import) under the same account
    // authority (MT-153 C4: never a root job start on behalf of a user).
    account
        .run(
            &state,
            &loom_workspace,
            enqueue_loom_preview_job(
                &state,
                json!({
                    "workspace_id": workspace_id.clone(),
                    "block_id": block_id,
                    "asset_id": asset_id.clone(),
                    "requested_tier": 1,
                    "retry": true,
                }),
            ),
        )
        .await?;

    Ok(Json(RetryTierResponse {
        tier: updated.tier.as_str().to_string(),
        status: updated.status.as_str().to_string(),
        attempt_count: updated.attempt_count,
        requeued: true,
    }))
}

// ===== MT-259 LoomCollections API (GAP-LM-244a) ======================

#[derive(Debug, Deserialize)]
struct CreateCollectionRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    asset_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CollectionView {
    collection_id: String,
    title: Option<String>,
    members: Vec<String>,
}

impl From<crate::storage::LoomCollectionWithMembers> for CollectionView {
    fn from(c: crate::storage::LoomCollectionWithMembers) -> Self {
        CollectionView {
            collection_id: c.collection.collection_id,
            title: c.collection.title,
            members: c.members.into_iter().map(|m| m.asset_id).collect(),
        }
    }
}

async fn create_loom_collection(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<CreateCollectionRequest>,
) -> ApiResult<Json<CollectionView>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let ctx = account.ctx.clone();
            let collection = state
                .storage
                .create_loom_collection(&ctx, &workspace_id, req.title)
                .await
                .map_err(map_storage_error)?;
            let result = if req.asset_ids.is_empty() {
                crate::storage::LoomCollectionWithMembers {
                    collection,
                    members: Vec::new(),
                }
            } else {
                state
                    .storage
                    .set_loom_collection_order(
                        &ctx,
                        &workspace_id,
                        &collection.collection_id,
                        &req.asset_ids,
                    )
                    .await
                    .map_err(map_storage_error)?
            };
            Ok(Json(result.into()))
        })
        .await
}

async fn get_loom_collection(
    State(state): State<AppState>,
    Path((workspace_id, collection_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<CollectionView>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let result = state
                .storage
                .get_loom_collection(&workspace_id, &collection_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(result.into()))
        })
        .await
}

#[derive(Debug, Deserialize)]
struct SetCollectionOrderRequest {
    asset_ids: Vec<String>,
}

async fn set_loom_collection_order(
    State(state): State<AppState>,
    Path((workspace_id, collection_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(req): Json<SetCollectionOrderRequest>,
) -> ApiResult<Json<CollectionView>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let ctx = account.ctx.clone();
            let result = state
                .storage
                .set_loom_collection_order(&ctx, &workspace_id, &collection_id, &req.asset_ids)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(result.into()))
        })
        .await
}

// =============================================================================
// MT-260: AI Loom jobs (GAP-LM-011)
// =============================================================================

use crate::kernel::crdt::actor_site::{KnowledgeActorIdV1, KnowledgeActorKind};
use crate::loom_ai::promotion::{
    accept_all_loom_ai_suggestions as accept_all_suggestions_flow,
    accept_loom_ai_suggestion as accept_suggestion_flow,
    reject_loom_ai_suggestion as reject_suggestion_flow, LoomAiAcceptOutcome, LoomAiRejectOutcome,
    LoomAiReviewError,
};
use crate::loom_ai::{run_loom_ai_job as run_loom_ai_job_flow, LoomAiJobError, LoomAiJobRequest};
use crate::storage::loom_ai::{
    list_loom_ai_suggestions as list_suggestion_rows, LoomAiJobKind, LoomAiSuggestionRow,
};

fn hdr_value<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The MODEL actor that runs a job (`x-hsk-actor-*`). AI Loom jobs are proposed
/// by a model actor; absent headers fall back to an attributable local-model
/// identity so receipts are always written. Validation-failed headers => 400.
fn job_model_actor(headers: &axum::http::HeaderMap) -> ApiResult<KnowledgeActorIdV1> {
    let kind = match hdr_value(headers, "x-hsk-actor-kind") {
        Some("cloud_model") => KnowledgeActorKind::CloudModel,
        // Default to local model (the no-Docker, self-hosted lane).
        _ => KnowledgeActorKind::LocalModel,
    };
    let ident = hdr_value(headers, "x-hsk-actor-id").unwrap_or("loom-ai-job");
    KnowledgeActorIdV1::new(kind, ident).map_err(|_| bad_request("HSK-400-LOOM-AI-ACTOR"))
}

/// MT-109 C3: the confirming reviewer of an account-scoped accept/reject is the session principal.
fn loom_account_reviewer(account: &LoomAccount) -> ApiResult<KnowledgeActorIdV1> {
    let kind = match account.authority.actor_kind.as_str() {
        "operator" => KnowledgeActorKind::Operator,
        _ => KnowledgeActorKind::System,
    };
    KnowledgeActorIdV1::new(kind, &account.authority.actor_id)
        .map_err(|_| bad_request("HSK-400-LOOM-AI-ACTOR"))
}

fn loom_ai_session(headers: &axum::http::HeaderMap) -> String {
    hdr_value(headers, "x-hsk-session-run-id")
        .map(|v| v.to_string())
        .unwrap_or_else(|| format!("SR-loom-ai-{}", Uuid::now_v7().simple()))
}

fn loom_ai_correlation(headers: &axum::http::HeaderMap) -> String {
    hdr_value(headers, "x-hsk-correlation-id")
        .map(|v| v.to_string())
        .unwrap_or_else(|| format!("corr-loom-ai-{}", Uuid::now_v7().simple()))
}

#[derive(Debug, Deserialize)]
struct RunLoomAiJobRequest {
    kind: LoomAiJobKind,
    /// The blocks to run the job over.
    block_ids: Vec<String>,
    /// Optional candidate tags for auto_tag.
    #[serde(default)]
    tag_candidates: Vec<String>,
}

#[derive(Debug, Serialize)]
struct LoomAiJobResponse {
    job_id: String,
    kind: String,
    suggestions: Vec<LoomAiSuggestionRow>,
}

fn map_review_error(err: LoomAiReviewError) -> ApiError {
    match err {
        LoomAiReviewError::Storage(inner) => map_storage_error(inner),
        LoomAiReviewError::Internal(_) => internal_error(err),
    }
}

async fn run_loom_ai_job(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<RunLoomAiJobRequest>,
) -> ApiResult<Json<LoomAiJobResponse>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            if payload.block_ids.is_empty() {
                return Err(bad_request("HSK-400-LOOM-AI-NO-BLOCKS"));
            }
            let actor = job_model_actor(&headers)?;

            // Resolve every block (a missing block fails the whole job — no silent skip).
            let mut blocks = Vec::with_capacity(payload.block_ids.len());
            for block_id in &payload.block_ids {
                let block = state
                    .storage
                    .get_loom_block(&workspace_id, block_id)
                    .await
                    .map_err(map_storage_error)?;
                blocks.push(block);
            }

            let req = LoomAiJobRequest {
                workspace_id: workspace_id.clone(),
                kind: payload.kind,
                blocks,
                tag_candidates: payload.tag_candidates,
                session_id: loom_ai_session(&headers),
                correlation_id: loom_ai_correlation(&headers),
                actor,
            };
            let result = run_loom_ai_job_flow(
                state.storage.as_ref(),
                &state.surreal,
                state.llm_client.as_ref(),
                req,
            )
            .await
            .map_err(|err| match err {
                // No model configured / provider declined -> typed 409, zero rows.
                LoomAiJobError::NoModel { .. } => (
                    StatusCode::CONFLICT,
                    Json(ErrorResponse {
                        error: "HSK-409-LOOM-AI-NO-MODEL",
                    }),
                ),
                LoomAiJobError::Storage(inner) => map_storage_error(inner),
                LoomAiJobError::Internal(_) => internal_error(err),
            })?;

            Ok(Json(LoomAiJobResponse {
                job_id: result.job_id,
                kind: result.kind,
                suggestions: result.suggestions,
            }))
        })
        .await
}

/// MT-264 LoomSearchV2 request body.
#[derive(Debug, Deserialize, Default)]
struct LoomSearchV2Body {
    query: String,
    #[serde(default)]
    content_type: Option<crate::storage::LoomBlockContentType>,
    #[serde(default)]
    tag_ids: Vec<String>,
    #[serde(default)]
    graph_boost: f64,
    #[serde(default)]
    limit: u32,
    #[serde(default)]
    offset: u32,
}

/// MT-264 LoomSearchV2 handler: embeds the query through the configured model
/// runtime (typed decline -> keyword/trigram fallback) and runs the hybrid
/// store-native search. The response carries per-modality scores, content
/// facets, snippet highlights, and a `semantic_available` flag.
/// MT-109 C3: the account-scoped LoomSearchV2 route (a read: workspace fs.read grant).
async fn loom_search_v2_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<LoomSearchV2Body>,
) -> ApiResult<Json<crate::storage::LoomSearchV2Response>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            loom_search_v2(State(state.clone()), Path(workspace_id.clone()), Json(payload), loom_search_scope(&account.authority, &workspace_id)?),
        )
        .await
}

async fn loom_search_v2(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Json(payload): Json<LoomSearchV2Body>,
    scope: ExactResourceScopeAttribution,
) -> ApiResult<Json<crate::storage::LoomSearchV2Response>> {
    if scope.workspace_id.as_str() != workspace_id { return Err(loom_denied()); }
    ensure_workspace_exists(&state, &workspace_id).await?;
    let request = crate::storage::LoomSearchV2Request {
        query: payload.query,
        content_type: payload.content_type,
        tag_ids: payload.tag_ids,
        query_embedding: None,
        query_embedding_model: None,
        graph_boost: payload.graph_boost,
        limit: payload.limit,
        offset: payload.offset,
    };
    let store = crate::storage::surreal::SurrealLoomSearchStore::new(state.surreal.clone());
    let resp = crate::loom_search::search(
        &store,
        state.llm_client.as_ref(),
        state.flight_recorder.as_ref(),
        &scope,
        request,
    )
    .await
    .map_err(map_storage_error)?;
    Ok(Json(resp))
}

#[derive(Debug, Deserialize, Default)]
struct ListLoomAiSuggestionsQuery {
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

async fn list_loom_ai_suggestions(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ListLoomAiSuggestionsQuery>,
) -> ApiResult<Json<Vec<LoomAiSuggestionRow>>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let rows = list_suggestion_rows(
                &state.surreal,
                &workspace_id,
                query.job_id.as_deref(),
                query.state.as_deref(),
            )
            .await
            .map_err(map_storage_error)?;
            Ok(Json(rows))
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct ReviewLoomAiSuggestionRequest {
    #[serde(default)]
    reason: Option<String>,
}

async fn accept_loom_ai_suggestion(
    State(state): State<AppState>,
    Path((workspace_id, suggestion_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    body: Option<Json<ReviewLoomAiSuggestionRequest>>,
) -> ApiResult<Json<LoomAiSuggestionRow>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            // MT-109 C3: the reviewer is the authenticated session principal, never a header actor.
            let reviewer = loom_account_reviewer(&account)?;
            let reason = body
                .and_then(|b| b.0.reason)
                .unwrap_or_else(|| "operator confirmed AI Loom suggestion".to_string());

            let outcome = accept_suggestion_flow(
                state.storage.as_ref(),
                &state.surreal,
                &suggestion_id,
                &reviewer,
                &loom_ai_session(&headers),
                &loom_ai_correlation(&headers),
                &reason,
            )
            .await
            .map_err(map_review_error)?;

            match outcome {
                LoomAiAcceptOutcome::Promoted { suggestion, .. } => Ok(Json(*suggestion)),
                LoomAiAcceptOutcome::AlreadyPromoted(suggestion) => Ok(Json(*suggestion)),
                LoomAiAcceptOutcome::UnknownSuggestion { .. } => {
                    Err(not_found("loom_ai_suggestion_not_found"))
                }
                LoomAiAcceptOutcome::Denied(_) => Err((
                    StatusCode::FORBIDDEN,
                    Json(ErrorResponse {
                        error: "HSK-403-LOOM-AI-PROMOTION-DENIED",
                    }),
                )),
                LoomAiAcceptOutcome::NotPending { .. } => Err((
                    StatusCode::CONFLICT,
                    Json(ErrorResponse {
                        error: "HSK-409-LOOM-AI-NOT-PENDING",
                    }),
                )),
            }
        })
        .await
}

async fn reject_loom_ai_suggestion(
    State(state): State<AppState>,
    Path((workspace_id, suggestion_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    body: Option<Json<ReviewLoomAiSuggestionRequest>>,
) -> ApiResult<Json<LoomAiSuggestionRow>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            // MT-109 C3: the reviewer is the authenticated session principal, never a header actor.
            let reviewer = loom_account_reviewer(&account)?;
            let reason = body
                .and_then(|b| b.0.reason)
                .unwrap_or_else(|| "operator rejected AI Loom suggestion".to_string());

            let outcome = reject_suggestion_flow(
                state.storage.as_ref(),
                &state.surreal,
                &suggestion_id,
                &reviewer,
                &loom_ai_session(&headers),
                &loom_ai_correlation(&headers),
                &reason,
            )
            .await
            .map_err(map_review_error)?;

            match outcome {
                LoomAiRejectOutcome::Rejected(suggestion) => Ok(Json(*suggestion)),
                LoomAiRejectOutcome::UnknownSuggestion { .. } => {
                    Err(not_found("loom_ai_suggestion_not_found"))
                }
                LoomAiRejectOutcome::Denied(_) => Err((
                    StatusCode::FORBIDDEN,
                    Json(ErrorResponse {
                        error: "HSK-403-LOOM-AI-PROMOTION-DENIED",
                    }),
                )),
                LoomAiRejectOutcome::NotPending { .. } => Err((
                    StatusCode::CONFLICT,
                    Json(ErrorResponse {
                        error: "HSK-409-LOOM-AI-NOT-PENDING",
                    }),
                )),
            }
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct AcceptAllLoomAiRequest {
    /// Only accept suggestions of this kind (accept-all-of-kind).
    #[serde(default)]
    kind: Option<LoomAiJobKind>,
}

#[derive(Debug, Serialize)]
struct AcceptAllLoomAiResponse {
    promoted: Vec<String>,
    denied: Vec<String>,
    skipped: Vec<String>,
}

/// Accept-all-of-kind. Per-item authority: each suggestion goes through the
/// SAME accept flow (NOT a bulk SQL UPDATE), so a non-operator promotes NOTHING
/// (every item lands in `denied`), and each promotion is individually
/// kernel-event-backed.
async fn accept_all_loom_ai_suggestions(
    State(state): State<AppState>,
    Path((workspace_id, job_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    body: Option<Json<AcceptAllLoomAiRequest>>,
) -> ApiResult<Json<AcceptAllLoomAiResponse>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            // MT-109 C3: the reviewer is the authenticated session principal, never a header actor.
            let reviewer = loom_account_reviewer(&account)?;
            let kind_filter = body.and_then(|b| b.0.kind);

            let session = loom_ai_session(&headers);
            let correlation = loom_ai_correlation(&headers);

            // Delegate to the canonical accept-all sweep (lists the PENDING authority
            // set from SurrealDB and runs the SAME per-item flow on each), so per-item
            // authority is enforced identically for the HTTP and direct callers.
            let outcome = accept_all_suggestions_flow(
                state.storage.as_ref(),
                &state.surreal,
                &workspace_id,
                &job_id,
                kind_filter,
                &reviewer,
                &session,
                &correlation,
                "accept-all-of-kind",
            )
            .await
            .map_err(map_review_error)?;

            Ok(Json(AcceptAllLoomAiResponse {
                promoted: outcome.promoted,
                denied: outcome.denied,
                skipped: outcome.skipped,
            }))
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct LoomViewQuery {
    #[serde(default)]
    content_type: Option<LoomBlockContentType>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    date_from: Option<DateTime<Utc>>,
    #[serde(default)]
    date_to: Option<DateTime<Utc>>,
    #[serde(default)]
    tag_ids: Option<String>,
    #[serde(default)]
    mention_ids: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
}

fn split_ids(value: Option<String>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn split_source_kinds(value: Option<String>) -> ApiResult<Vec<LoomSearchSourceKind>> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|source_kind| !source_kind.is_empty())
        .map(|source_kind| {
            source_kind
                .parse::<LoomSearchSourceKind>()
                .map_err(|_| bad_request("HSK-400-LOOM-SOURCE-KIND"))
        })
        .collect()
}

#[derive(Debug, Default)]
struct LoomSearchOperatorQuery {
    q: String,
    tag_ids: Vec<String>,
    mention_ids: Vec<String>,
    source_kinds: Vec<LoomSearchSourceKind>,
    path: Option<String>,
}

fn unquote_loom_search_operand(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn split_loom_search_operator_values(value: &str) -> Vec<String> {
    unquote_loom_search_operand(value)
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn push_unique<T: PartialEq>(values: &mut Vec<T>, value: T) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn parse_loom_search_operator_query(raw: &str) -> ApiResult<LoomSearchOperatorQuery> {
    let mut parsed = LoomSearchOperatorQuery::default();
    let mut free_text = Vec::new();
    let mut current = String::new();
    let mut quoted = false;

    for ch in raw.chars() {
        if ch == '"' {
            quoted = !quoted;
            current.push(ch);
            continue;
        }
        if ch.is_whitespace() && !quoted {
            if !current.trim().is_empty() {
                parse_loom_search_operator_token(&current, &mut parsed, &mut free_text)?;
            }
            current.clear();
            continue;
        }
        current.push(ch);
    }

    if !current.trim().is_empty() {
        parse_loom_search_operator_token(&current, &mut parsed, &mut free_text)?;
    }
    parsed.q = free_text.join(" ").trim().to_string();
    Ok(parsed)
}

fn parse_loom_search_operator_token(
    token: &str,
    parsed: &mut LoomSearchOperatorQuery,
    free_text: &mut Vec<String>,
) -> ApiResult<()> {
    let Some((operator, operand)) = token.split_once(':') else {
        free_text.push(unquote_loom_search_operand(token));
        return Ok(());
    };
    if operator
        .chars()
        .any(|ch| !(ch.is_ascii_alphanumeric() || ch == '_'))
    {
        free_text.push(unquote_loom_search_operand(token));
        return Ok(());
    }

    match operator.to_ascii_lowercase().as_str() {
        "tag" => {
            for value in split_loom_search_operator_values(operand) {
                let value = value.trim_start_matches('#').to_string();
                if !value.is_empty() {
                    push_unique(&mut parsed.tag_ids, value);
                }
            }
        }
        "mention" => {
            for value in split_loom_search_operator_values(operand) {
                push_unique(&mut parsed.mention_ids, value);
            }
        }
        "path" | "folder" => {
            let path = unquote_loom_search_operand(operand);
            if !path.trim().is_empty() {
                parsed.path = Some(path.trim().to_string());
            }
        }
        "kind" => {
            for value in split_loom_search_operator_values(operand) {
                let source_kind = value
                    .parse::<LoomSearchSourceKind>()
                    .map_err(|_| bad_request("HSK-400-LOOM-SOURCE-KIND"))?;
                push_unique(&mut parsed.source_kinds, source_kind);
            }
        }
        _ => free_text.push(unquote_loom_search_operand(token)),
    }
    Ok(())
}

fn merge_unique_strings(left: Vec<String>, right: Vec<String>) -> Vec<String> {
    let mut merged = left;
    for value in right {
        push_unique(&mut merged, value);
    }
    merged
}

fn merge_unique_source_kinds(
    left: Vec<LoomSearchSourceKind>,
    right: Vec<LoomSearchSourceKind>,
) -> Vec<LoomSearchSourceKind> {
    let mut merged = left;
    for value in right {
        push_unique(&mut merged, value);
    }
    merged
}

fn clamp_loom_graph_depth(value: Option<u32>) -> u32 {
    value
        .unwrap_or(DEFAULT_LOOM_GRAPH_DEPTH)
        .clamp(1, MAX_LOOM_GRAPH_DEPTH)
}

fn parse_loom_edge_types(value: Option<String>) -> ApiResult<Vec<LoomEdgeType>> {
    let raw = value.unwrap_or_default();
    let mut edge_types = Vec::new();
    for token in raw
        .split(',')
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
    {
        let edge_type = token
            .parse::<LoomEdgeType>()
            .map_err(|_| bad_request("HSK-400-LOOM-EDGE-TYPE"))?;
        if !edge_types.contains(&edge_type) {
            edge_types.push(edge_type);
        }
    }
    Ok(edge_types)
}

fn count_view_filters(filters: &LoomViewFilters) -> u32 {
    let mut count = 0_u32;
    if filters.content_type.is_some() {
        count += 1;
    }
    if filters.mime.is_some() {
        count += 1;
    }
    if filters.date_from.is_some() {
        count += 1;
    }
    if filters.date_to.is_some() {
        count += 1;
    }
    if !filters.tag_ids.is_empty() {
        count += 1;
    }
    if !filters.mention_ids.is_empty() {
        count += 1;
    }
    count
}

fn view_result_count(resp: &LoomViewResponse) -> usize {
    match resp {
        LoomViewResponse::All { blocks }
        | LoomViewResponse::Unlinked { blocks }
        | LoomViewResponse::Pins { blocks }
        | LoomViewResponse::Favorites { blocks } => blocks.len(),
        LoomViewResponse::Sorted { groups } => groups.iter().map(|g| g.blocks.len()).sum(),
    }
}

fn parse_view_type(raw: &str) -> Option<LoomViewType> {
    match raw {
        "all" => Some(LoomViewType::All),
        "unlinked" => Some(LoomViewType::Unlinked),
        "sorted" => Some(LoomViewType::Sorted),
        "pins" => Some(LoomViewType::Pins),
        "favorites" => Some(LoomViewType::Favorites),
        _ => None,
    }
}

/// MT-109 C3: the account-scoped route for [`query_loom_view`] (ResourceBroker authorization, then the
/// unchanged handler body as the account's record user).
async fn query_loom_view_authenticated(
    State(state): State<AppState>,
    Path((workspace_id, view_type_raw)): Path<(String, String)>,
    Query(query): Query<LoomViewQuery>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomViewResponse>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            query_loom_view(
                State(state.clone()),
                Path((workspace_id, view_type_raw)),
                Query(query),
            ),
        )
        .await
}

async fn query_loom_view(
    State(state): State<AppState>,
    Path((workspace_id, view_type_raw)): Path<(String, String)>,
    Query(query): Query<LoomViewQuery>,
) -> ApiResult<Json<LoomViewResponse>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    let view_type = parse_view_type(view_type_raw.as_str())
        .ok_or_else(|| bad_request("HSK-400-LOOM-VIEW-TYPE"))?;

    let filters = LoomViewFilters {
        content_type: query.content_type,
        mime: query.mime,
        date_from: query.date_from,
        date_to: query.date_to,
        tag_ids: split_ids(query.tag_ids),
        mention_ids: split_ids(query.mention_ids),
    };

    let limit = query.limit.unwrap_or(100).min(500);
    let offset = query.offset.unwrap_or(0);

    // WAIVER [CX-573E]: timing-only instrumentation; no determinism impact
    let start = Instant::now();
    let resp = state
        .storage
        .query_loom_view(
            &workspace_id,
            view_type.clone(),
            filters.clone(),
            limit,
            offset,
        )
        .await
        .map_err(map_storage_error)?;
    let duration_ms = start.elapsed().as_millis() as u64;

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomViewQueried,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_view_queried",
            "workspace_id": workspace_id,
            "view_type": view_type_raw,
            "filter_count": count_view_filters(&filters),
            "result_count": view_result_count(&resp),
            "duration_ms": duration_ms,
        }),
    )
    .with_wsids(vec![workspace_id.clone()]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok(Json(resp))
}

#[derive(Debug, Deserialize, Default)]
struct LoomGraphTraverseQueryParams {
    start_block_id: Option<String>,
    #[serde(default)]
    max_depth: Option<u32>,
    #[serde(default)]
    edge_types: Option<String>,
}

#[derive(Debug, Serialize)]
struct LoomGraphTraversalNode {
    block: LoomBlock,
    depth: u32,
}

#[derive(Debug, Serialize)]
struct LoomMetricsRecomputeResponse {
    status: &'static str,
    scope: &'static str,
    workspace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    block_id: Option<String>,
}

/// MT-109 C3: the account-scoped route for [`traverse_loom_graph`] (ResourceBroker authorization, then the
/// unchanged handler body as the account's record user).
async fn traverse_loom_graph_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<LoomGraphTraverseQueryParams>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<LoomGraphTraversalNode>>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            traverse_loom_graph(State(state.clone()), Path(workspace_id), Query(query)),
        )
        .await
}

async fn traverse_loom_graph(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<LoomGraphTraverseQueryParams>,
) -> ApiResult<Json<Vec<LoomGraphTraversalNode>>> {
    ensure_workspace_exists(&state, &workspace_id).await?;

    let start_block_id = query
        .start_block_id
        .clone()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| bad_request("HSK-400-LOOM-START-BLOCK-REQUIRED"))?;
    state
        .storage
        .get_loom_block(&workspace_id, &start_block_id)
        .await
        .map_err(map_storage_error)?;

    let max_depth = clamp_loom_graph_depth(query.max_depth);
    let edge_types = parse_loom_edge_types(query.edge_types)?;
    let traversed = state
        .storage
        .traverse_graph(&workspace_id, &start_block_id, max_depth, &edge_types)
        .await
        .map_err(map_storage_error)?;

    Ok(Json(
        traversed
            .into_iter()
            .map(|(block, depth)| LoomGraphTraversalNode { block, depth })
            .collect(),
    ))
}

#[derive(Debug, Deserialize, Default)]
struct LoomLocalGraphQuery {
    start_block_id: Option<String>,
    #[serde(default)]
    max_depth: Option<u32>,
    #[serde(default)]
    edge_types: Option<String>,
    #[serde(default)]
    node_limit: Option<u32>,
}

/// MT-179: local graph neighborhood (undirected BFS) with filters, depth,
/// stale markers, and ProjectKnowledgeIndex citations.
async fn local_loom_graph(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<LoomLocalGraphQuery>,
) -> ApiResult<Json<crate::storage::LoomGraph>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let start_block_id = query
                .start_block_id
                .clone()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| bad_request("HSK-400-LOOM-START-BLOCK-REQUIRED"))?;
            let max_depth = clamp_loom_graph_depth(query.max_depth);
            let edge_types = parse_loom_edge_types(query.edge_types)?;
            let node_limit = query.node_limit.unwrap_or(200).min(5000);

            let graph = state
                .storage
                .local_graph(
                    &workspace_id,
                    &start_block_id,
                    max_depth,
                    &edge_types,
                    node_limit,
                )
                .await
                .map_err(map_storage_error)?;
            Ok(Json(graph))
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct LoomGlobalGraphQuery {
    #[serde(default)]
    edge_types: Option<String>,
    #[serde(default)]
    node_limit: Option<u32>,
    #[serde(default)]
    hub_degree_threshold: Option<u32>,
}

/// MT-180: project-level global graph with performance limits + hub suppression.
async fn global_loom_graph(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<LoomGlobalGraphQuery>,
) -> ApiResult<Json<crate::storage::LoomGraph>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let edge_types = parse_loom_edge_types(query.edge_types)?;
            let node_limit = query
                .node_limit
                .unwrap_or(crate::storage::LOOM_GLOBAL_GRAPH_DEFAULT_NODE_LIMIT)
                .min(crate::storage::LOOM_GLOBAL_GRAPH_MAX_NODE_LIMIT);
            let hub_degree_threshold = query
                .hub_degree_threshold
                .unwrap_or(crate::storage::LOOM_GLOBAL_GRAPH_DEFAULT_HUB_DEGREE);

            let graph = state
                .storage
                .global_graph(&workspace_id, &edge_types, node_limit, hub_degree_threshold)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(graph))
        })
        .await
}

/// MT-109 C3: the account-scoped route for [`recompute_loom_block_metrics`] (ResourceBroker authorization, then the
/// unchanged handler body as the account's record user).
async fn recompute_loom_block_metrics_authenticated(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomMetricsRecomputeResponse>> {
    let account = loom_block_account(
        &state,
        &headers,
        &block_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            recompute_loom_block_metrics(State(state.clone()), Path((workspace_id, block_id))),
        )
        .await
}

async fn recompute_loom_block_metrics(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
) -> ApiResult<Json<LoomMetricsRecomputeResponse>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    state
        .storage
        .recompute_block_metrics(&workspace_id, &block_id)
        .await
        .map_err(map_storage_error)?;

    Ok(Json(LoomMetricsRecomputeResponse {
        status: "ok",
        scope: "block",
        workspace_id,
        block_id: Some(block_id),
    }))
}

/// MT-109 C3: the account-scoped route for [`recompute_all_loom_metrics`] (ResourceBroker authorization, then the
/// unchanged handler body as the account's record user).
async fn recompute_all_loom_metrics_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomMetricsRecomputeResponse>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            recompute_all_loom_metrics(State(state.clone()), Path(workspace_id)),
        )
        .await
}

async fn recompute_all_loom_metrics(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
) -> ApiResult<Json<LoomMetricsRecomputeResponse>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    state
        .storage
        .recompute_all_metrics(&workspace_id)
        .await
        .map_err(map_storage_error)?;

    Ok(Json(LoomMetricsRecomputeResponse {
        status: "ok",
        scope: "workspace",
        workspace_id,
        block_id: None,
    }))
}

#[derive(Debug, Deserialize, Default)]
struct LoomSearchQueryParams {
    q: Option<String>,
    #[serde(default)]
    content_type: Option<LoomBlockContentType>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    tag_ids: Option<String>,
    #[serde(default)]
    mention_ids: Option<String>,
    #[serde(default)]
    backlink_depth: Option<u32>,
    #[serde(default)]
    source_kinds: Option<String>,
    #[serde(default)]
    case_sensitive: Option<bool>,
    #[serde(default)]
    whole_word: Option<bool>,
    #[serde(default, rename = "regex")]
    is_regex: Option<bool>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
struct LoomVisualDebugQueryParams {
    start_block_id: Option<String>,
    q: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
struct QuickSwitcherRecentsQueryParams {
    #[serde(default)]
    limit: Option<u32>,
}

/// How many entries a search or a list left out because their stored form is damaged.
const UNREADABLE_ENTRIES_HEADER: &str = "x-hsk-unreadable-entries";

type LoomListResponse<T> = ([(&'static str, String); 1], Json<Vec<T>>);

/// MT-109 C3: the account-scoped route for [`search_loom_blocks`] (ResourceBroker authorization, then the
/// unchanged handler body as the account's record user).
async fn search_loom_blocks_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<LoomSearchQueryParams>,
    headers: HeaderMap,
) -> ApiResult<LoomListResponse<crate::storage::LoomBlockSearchResult>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            search_loom_blocks(State(state.clone()), Path(workspace_id), Query(query)),
        )
        .await
}

async fn search_loom_blocks(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<LoomSearchQueryParams>,
) -> ApiResult<LoomListResponse<crate::storage::LoomBlockSearchResult>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    let operators = parse_loom_search_operator_query(query.q.as_deref().unwrap_or_default())?;
    let q = operators.q;
    if q.trim().is_empty() {
        return Err(bad_request("HSK-400-LOOM-QUERY-REQUIRED"));
    }

    let filters = LoomSearchFilters {
        content_type: query.content_type,
        mime: query.mime,
        tag_ids: merge_unique_strings(split_ids(query.tag_ids), operators.tag_ids),
        mention_ids: merge_unique_strings(split_ids(query.mention_ids), operators.mention_ids),
        backlink_depth: query
            .backlink_depth
            .map(|depth| depth.min(MAX_LOOM_GRAPH_DEPTH)),
        source_kinds: operators.source_kinds,
        case_sensitive: query.case_sensitive.unwrap_or(false),
        whole_word: query.whole_word.unwrap_or(false),
        is_regex: query.is_regex.unwrap_or(false),
        path: operators.path.or(query.path),
    };

    let limit = query.limit.unwrap_or(50).min(500);
    let offset = query.offset.unwrap_or(0);

    // WAIVER [CX-573E]: timing-only instrumentation; no determinism impact
    let start = Instant::now();
    let answer = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
        .search_loom_blocks_answer(&workspace_id, &q, filters, limit, offset)
        .await
        .map_err(map_storage_error)?;
    let duration_ms = start.elapsed().as_millis() as u64;

    let tier_used = state
        .storage
        .storage_capabilities()
        .loom_search_observability_tier();

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomSearchExecuted,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_search_executed",
            "workspace_id": workspace_id,
            "query_length": q.trim().chars().count(),
            "tier_used": tier_used,
            "result_count": answer.results.len(),
            "duration_ms": duration_ms,
        }),
    )
    .with_wsids(vec![workspace_id.clone()]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok((
        [(UNREADABLE_ENTRIES_HEADER, answer.unreadable.to_string())],
        Json(answer.results),
    ))
}

async fn loom_visual_debug_snapshot(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<LoomVisualDebugQueryParams>,
) -> ApiResult<Json<LoomVisualDebugSnapshot>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let start_block_id = query
                .start_block_id
                .clone()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| bad_request("HSK-400-LOOM-START-BLOCK-REQUIRED"))?;
            let q = query
                .q
                .clone()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| bad_request("HSK-400-LOOM-QUERY-REQUIRED"))?;
            let limit = query.limit.unwrap_or(50).clamp(1, 100);

            // WAIVER [CX-573E]: timing-only instrumentation; no determinism impact
            let start = Instant::now();
            let snapshot = state
                .storage
                .loom_visual_debug_snapshot(&workspace_id, &start_block_id, &q, limit)
                .await
                .map_err(map_storage_error)?;
            let duration_ms = start.elapsed().as_millis() as u64;

            let event = FlightRecorderEvent::new(
                FlightRecorderEventType::LoomProjectionRebuilt,
                FlightRecorderActor::Human,
                Uuid::now_v7(),
                json!({
                    "type": "loom_visual_debug_snapshot",
                    "workspace_id": workspace_id,
                    "start_block_id": start_block_id,
                    "query_length": q.trim().chars().count(),
                    "schema_id": snapshot.schema_id,
                    "node_count": snapshot.graph.nodes.len(),
                    "edge_count": snapshot.graph.edges.len(),
                    "backlink_count": snapshot.backlinks.incoming.len(),
                    "folder_count": snapshot.folders.len(),
                    "search_result_count": snapshot.search.result_count,
                    "duration_ms": duration_ms,
                }),
            )
            .with_wsids(vec![workspace_id.clone()]);
            let _ = state.flight_recorder.record_event(event).await;

            Ok(Json(snapshot))
        })
        .await
}

/// MT-109 C3: the account-scoped route for [`search_loom_graph`] (ResourceBroker authorization, then the
/// unchanged handler body as the account's record user).
async fn search_loom_graph_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<LoomSearchQueryParams>,
    headers: HeaderMap,
) -> ApiResult<LoomListResponse<LoomGraphSearchResult>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            search_loom_graph(State(state.clone()), Path(workspace_id), Query(query)),
        )
        .await
}

async fn search_loom_graph(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Query(query): Query<LoomSearchQueryParams>,
) -> ApiResult<LoomListResponse<LoomGraphSearchResult>> {
    state
        .storage
        .get_workspace(&workspace_id)
        .await
        .map_err(map_storage_error)?
        .ok_or_else(loom_denied)?;
    let operators = parse_loom_search_operator_query(query.q.as_deref().unwrap_or_default())?;
    let q = operators.q;

    let filters = LoomSearchFilters {
        content_type: query.content_type,
        mime: query.mime,
        tag_ids: merge_unique_strings(split_ids(query.tag_ids), operators.tag_ids),
        mention_ids: merge_unique_strings(split_ids(query.mention_ids), operators.mention_ids),
        backlink_depth: query
            .backlink_depth
            .map(|depth| depth.min(MAX_LOOM_GRAPH_DEPTH)),
        source_kinds: merge_unique_source_kinds(
            split_source_kinds(query.source_kinds)?,
            operators.source_kinds,
        ),
        case_sensitive: query.case_sensitive.unwrap_or(false),
        whole_word: query.whole_word.unwrap_or(false),
        is_regex: query.is_regex.unwrap_or(false),
        path: operators.path.or(query.path),
    };

    // A tag alone is a search.
    if q.trim().is_empty() && filters.tag_ids.is_empty() {
        return Err(bad_request("HSK-400-LOOM-QUERY-REQUIRED"));
    }

    let limit = query.limit.unwrap_or(50).min(500);
    let offset = query.offset.unwrap_or(0);

    // WAIVER [CX-573E]: timing-only instrumentation; no determinism impact
    let start = Instant::now();
    let answer = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
        .search_loom_graph_answer(&workspace_id, &q, filters, limit, offset)
        .await
        .map_err(map_storage_error)?;
    let duration_ms = start.elapsed().as_millis() as u64;

    let tier_used = state
        .storage
        .storage_capabilities()
        .loom_search_observability_tier();

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomSearchExecuted,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_search_executed",
            "workspace_id": workspace_id,
            "query_length": q.trim().chars().count(),
            "tier_used": tier_used,
            "result_count": answer.results.len(),
            "duration_ms": duration_ms,
        }),
    )
    .with_wsids(vec![workspace_id.clone()]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok((
        [(UNREADABLE_ENTRIES_HEADER, answer.unreadable.to_string())],
        Json(answer.results),
    ))
}

async fn list_quick_switcher_recents(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<QuickSwitcherRecentsQueryParams>,
) -> ApiResult<Json<Vec<QuickSwitcherRecent>>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let limit = query.limit.unwrap_or(20).clamp(1, 100);
            let recents = state
                .storage
                .list_quick_switcher_recents(&workspace_id, limit)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(recents))
        })
        .await
}

async fn record_quick_switcher_recent(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<QuickSwitcherRecentInput>,
) -> ApiResult<Json<QuickSwitcherRecent>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let recent = state
                .storage
                .record_quick_switcher_recent(&workspace_id, payload)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(recent))
        })
        .await
}

// -- MT-261 CanvasBoard handlers ------------------------------------------

#[derive(Debug, Deserialize)]
struct CreateCanvasBoardRequest {
    #[serde(default)]
    title: Option<String>,
    /// Optional initial viewport. Defaults to centered, zoom 1.
    #[serde(default)]
    board_state: Option<serde_json::Value>,
}

fn default_board_state() -> serde_json::Value {
    json!({
        "schema_id": crate::storage::LOOM_CANVAS_BOARD_SCHEMA_ID,
        "pan_x": 0.0,
        "pan_y": 0.0,
        "zoom": 1.0,
    })
}

/// Create a canvas: a typed LoomBlock(content_type=canvas), bridged to the
/// ProjectKnowledgeIndex (so it is authority-resolved like any block), plus its
/// board-state row.
async fn create_canvas_board_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    Extension(authority): Extension<crate::api::authority::AuthorizedResourceContext>,
    Json(payload): Json<CreateCanvasBoardRequest>,
) -> ApiResult<Json<LoomCanvasBoard>> {
    create_canvas_board_inner(state, workspace_id, payload, authority).await
}

async fn create_canvas_board_inner(
    state: AppState,
    workspace_id: String,
    payload: CreateCanvasBoardRequest,
    authority: crate::api::authority::AuthorizedResourceContext,
) -> ApiResult<Json<LoomCanvasBoard>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    let board_state = payload.board_state.unwrap_or_else(default_board_state);
    let ctx = loom_create_write_context(&authority)?;
    let new_block = NewLoomBlock {
        block_id: None,
        workspace_id: workspace_id.clone(),
        content_type: LoomBlockContentType::Canvas,
        document_id: None,
        asset_id: None,
        title: payload.title.clone(),
        original_filename: None,
        content_hash: None,
        pinned: false,
        journal_date: None,
        imported_at: None,
        derived: LoomBlockDerived::default(),
    };
    let block = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone())
        .create_record_user_loom_bundle(&ctx, new_block, Some(board_state))
        .await
        .map_err(map_storage_error)?;
    let board = state
        .storage
        .get_canvas_board(&workspace_id, &block.block_id)
        .await
        .map_err(map_storage_error)?
        .board;

    let event = FlightRecorderEvent::new(
        FlightRecorderEventType::LoomBlockCreated,
        FlightRecorderActor::Human,
        Uuid::now_v7(),
        json!({
            "type": "loom_canvas_board_created",
            "workspace_id": workspace_id,
            "block_id": board.block_id,
        }),
    )
    .with_wsids(vec![workspace_id]);
    let _ = state.flight_recorder.record_event(event).await;

    Ok(Json(board))
}

async fn get_canvas_board(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomCanvasBoardView>> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};

    let authority = crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.read",
        ResourceKind::LoomBlock,
        &block_id,
        ResourceAction::Read,
    )
    .await
    .map_err(|_| {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )
    })?;
    let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let view = state
        .surreal
        .with_record_user_scope(
            authority.record_user_scope,
            database.get_record_user_canvas_board(&workspace_id, &block_id),
        )
        .await
        .map_err(map_storage_error)?;
    Ok(Json(view))
}

#[derive(Debug, Deserialize)]
struct UpdateBoardViewportRequest {
    board_state: serde_json::Value,
    expected_event_ledger_event_id: String,
}

/// MT-109 C3: the viewport write requires the canvas block edit grant and runs as the record user.
async fn update_canvas_board_state(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(payload): Json<UpdateBoardViewportRequest>,
) -> ApiResult<Json<LoomCanvasBoard>> {
    let account = loom_account(
        &state,
        &headers,
        crate::storage::surreal::resource_authority::ResourceKind::LoomBlock,
        &block_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    account
        .run(&state, &workspace_id, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let board = state
                .storage
                .update_canvas_board_state(
                    &account.ctx,
                    &workspace_id,
                    &block_id,
                    payload.board_state,
                    &payload.expected_event_ledger_event_id,
                )
                .await
                .map_err(map_storage_error)?;
            Ok(Json(board))
        })
        .await
}

#[derive(Debug, Deserialize)]
struct PlaceBlockRequest {
    placed_block_id: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(default)]
    z_index: Option<i32>,
    #[serde(default)]
    group_id: Option<String>,
    /// MT-033: the Atelier items the card stands for.
    #[serde(default)]
    atelier_refs: Vec<String>,
    /// Set when a text card is placed again (a deleted canvas that is brought back).
    #[serde(default)]
    is_text_card: bool,
}

async fn place_block_on_canvas(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(payload): Json<PlaceBlockRequest>,
) -> ApiResult<Json<LoomCanvasPlacement>> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};

    let board_authority = crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.write",
        ResourceKind::LoomBlock,
        &block_id,
        ResourceAction::Update,
    )
    .await
    .map_err(|_| {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )
    })?;
    let source_account = loom_block_account(
        &state,
        &headers,
        &payload.placed_block_id,
        ResourceAction::Read,
    )
    .await?;
    let ctx = loom_create_write_context(&board_authority)?;
    let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let receipt = state
        .surreal
        .with_record_user_scope(
            board_authority.record_user_scope,
            database.place_record_user_canvas_block(
                &ctx,
                NewLoomCanvasPlacement {
                    canvas_block_id: block_id,
                    workspace_id: workspace_id.clone(),
                    placed_block_id: payload.placed_block_id,
                    x: payload.x,
                    y: payload.y,
                    w: payload.w,
                    h: payload.h,
                    z_index: payload.z_index.unwrap_or(0),
                    group_id: payload.group_id,
                    // False for a generic block reference (existing block placed on the canvas).
                    is_text_card: payload.is_text_card,
                    stage_provenance_key: None,
                    atelier_refs: payload.atelier_refs,
                },
                source_account.authority.record_user_scope,
            ),
        )
        .await
        .map_err(|err| {
            map_storage_error(err)
        })?;
    // Preserve the established placement response while the scoped store
    // retains the canonical creation receipt for audit and test readback.
    Ok(Json(receipt.placement))
}

#[derive(Debug, Deserialize)]
struct CreateCanvasCardRequest {
    title: String,
    /// Free-text card body (markdown). Becomes a real note LoomBlock backed by a
    /// RichDocument — never a board-local content copy.
    #[serde(default)]
    body: Option<String>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(default)]
    z_index: Option<i32>,
    /// Present only for a Stage embed-back card. The backend validates this
    /// against the persisted body and serializes all independent clients on a
    /// transactional advisory lock before importing any content.
    #[serde(default)]
    stage_provenance: Option<LoomCanvasStageProvenance>,
}

fn validated_stage_provenance_key(payload: &CreateCanvasCardRequest) -> ApiResult<Option<String>> {
    let Some(provenance) = payload.stage_provenance.as_ref() else {
        return Ok(None);
    };
    if provenance.schema_id != LOOM_CANVAS_STAGE_PROVENANCE_SCHEMA
        || provenance.artifact_id.trim().is_empty()
        || provenance.manifest_ref.trim().is_empty()
        || provenance.causal_action_id.trim().is_empty()
        || provenance.sha256.len() != 64
        || !provenance
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(bad_request("invalid_canvas_stage_provenance"));
    }
    let expected_title = format!("Stage capture {}", provenance.artifact_id);
    let body = payload
        .body
        .as_deref()
        .ok_or_else(|| bad_request("invalid_canvas_stage_provenance"))?;
    let body_provenance = serde_json::from_str::<LoomCanvasStageProvenance>(body)
        .map_err(|_| bad_request("invalid_canvas_stage_provenance"))?;
    if payload.title != expected_title || body_provenance != *provenance {
        return Err(bad_request("invalid_canvas_stage_provenance"));
    }
    let canonical = serde_json::to_vec(provenance).map_err(internal_error)?;
    let mut hasher = Sha256::new();
    hasher.update(canonical);
    Ok(Some(format!("{:x}", hasher.finalize())))
}

#[derive(Debug, Serialize)]
struct CreateCanvasCardResponse {
    block: LoomBlock,
    rich_document_id: String,
    placement: LoomCanvasPlacement,
    created_by_request: bool,
}

/// Create a free-text card: a REAL note LoomBlock (content_type=note) backed by
/// a RichDocument and bridged to knowledge, then placed on the canvas as a
/// reference. The card is authority, never a board-only copy.
async fn create_canvas_card(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(payload): Json<CreateCanvasCardRequest>,
) -> ApiResult<Json<CreateCanvasCardResponse>> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    let stage_provenance_key = validated_stage_provenance_key(&payload)?;

    if let Some(stage_provenance_key) = stage_provenance_key {
        // MT-109 C3 (Master Spec 02-system-architecture.md:2758 deny by default): the Stage-card
        // branch requires the account session with the canvas edit grant and the workspace
        // create grant before anything is written.
        let board = authorize_canvas_visual_edge_write(&state, &headers, &block_id).await?;
        let workspace =
            loom_workspace_account(&state, &headers, &workspace_id, ResourceAction::Create).await?;
        let ctx = loom_create_write_context(&board)?;
        // MT-153 AC-153-7 (Master Spec 02-system-architecture.md:2773/2776): the Stage card's
        // authority read, replay lookup and create transaction run as the account's record user in
        // the workspace Create scope (receipts carry the session principal), through the shared
        // storage wrapper so the advisory lock domain and replay key are unchanged. The storage
        // layer mints the RichDocument's protected resource + creator grant in the same transaction.
        let new_card = NewLoomCanvasStageCard {
            canvas_block_id: block_id,
            workspace_id: workspace_id.clone(),
            title: payload.title,
            markdown: payload.body.unwrap_or_default(),
            stage_provenance_key,
            stage_provenance: payload
                .stage_provenance
                .expect("validated Stage provenance is present"),
            x: payload.x,
            y: payload.y,
            w: payload.w,
            h: payload.h,
            z_index: payload.z_index.unwrap_or(0),
        };
        let card = workspace
            .run(&state, &workspace_id, async {
                ensure_workspace_exists(&state, &workspace_id).await?;
                state
                    .storage
                    .create_stage_canvas_card(&ctx, new_card)
                    .await
                    .map_err(map_storage_error)
            })
            .await?;
        return Ok(Json(CreateCanvasCardResponse {
            block: card.block,
            rich_document_id: card.rich_document_id,
            placement: card.placement,
            created_by_request: card.created_by_request,
        }));
    }

    // Master Spec 02-system-architecture §2.3.13.12.4: privileged sessions MUST NOT execute ordinary
    // protected-resource flows. The text card's RichDocument, its Loom projection and the placement
    // are all written under the authenticated account session, each through its exact grant.
    let denied = || {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )
    };
    let title = payload.title.trim().to_owned();
    if title.is_empty() {
        return Err(bad_request("HSK-400-LOOM-VALIDATION"));
    }
    // MT-109 C2 (diagnosis d): per-step timing of the record-user text-card chain.
    let started = std::time::Instant::now();
    let step = |name: &str| {
        tracing::info!(
            target: "handshake_core",
            elapsed_ms = started.elapsed().as_millis(),
            step = name,
            "canvas text card"
        );
    };
    let board_authority = authorize_canvas_visual_edge_write(&state, &headers, &block_id).await?;
    step("board_authorized");
    let workspace_authority = crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.write",
        ResourceKind::Workspace,
        &workspace_id,
        ResourceAction::Create,
    )
    .await
    .map_err(|_| denied())?;
    step("workspace_authorized");
    let ctx = loom_create_write_context(&board_authority)?;
    let imported = crate::knowledge_document::import::import_snippet(
        payload.body.as_deref().unwrap_or(""),
        crate::knowledge_document::import::ImportFormat::Markdown,
    );
    let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let document = state
        .surreal
        .with_record_user_scope(
            workspace_authority.record_user_scope,
            crate::storage::knowledge::KnowledgeStore::create_knowledge_rich_document(
                &database,
                crate::storage::knowledge::NewKnowledgeRichDocument {
                    workspace_id: workspace_id.clone(),
                    document_id: None,
                    title,
                    schema_version: crate::knowledge_document::block_tree::DOCUMENT_SCHEMA_VERSION
                        .to_owned(),
                    content_json: imported.document_json,
                    crdt_document_id: None,
                    crdt_snapshot_id: None,
                    promotion_receipt_event_id: None,
                    project_ref: None,
                    folder_ref: None,
                    authority_label: Some("promoted".to_owned()),
                    owner_actor_kind: Some(board_authority.actor_kind.clone()),
                    owner_actor_id: Some(board_authority.actor_id.clone()),
                },
            ),
        )
        .await
        .map_err(map_storage_error)?;
    step("document_created");
    let rich_document_id = document.rich_document_id.clone();
    let source_authority = crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.read",
        ResourceKind::RichDocument,
        &rich_document_id,
        ResourceAction::Read,
    )
    .await
    .map_err(|_| denied())?;
    let receipt = state
        .surreal
        .with_record_user_scope(
            board_authority.record_user_scope,
            database.place_record_user_canvas_block(
                &ctx,
                NewLoomCanvasPlacement {
                    canvas_block_id: block_id,
                    workspace_id: workspace_id.clone(),
                    placed_block_id: rich_document_id.clone(),
                    x: payload.x,
                    y: payload.y,
                    w: payload.w,
                    h: payload.h,
                    z_index: payload.z_index.unwrap_or(0),
                    group_id: None,
                    // Inline text-card editor origin: mark so the frontend restores
                    // an inline-editable text card across sessions (MT-080 FIX A).
                    is_text_card: true,
                    stage_provenance_key: None,
                    atelier_refs: Vec::new(),
                },
                source_authority.record_user_scope.clone(),
            ),
        )
        .await
        .map_err(map_storage_error)?;
    step("placement_recorded");
    let block = state
        .surreal
        .with_record_user_scope(
            source_authority.record_user_scope,
            database.get_record_user_loom_block(&workspace_id, &rich_document_id),
        )
        .await
        .map_err(map_storage_error)?;
    step("block_read");

    Ok(Json(CreateCanvasCardResponse {
        block,
        rich_document_id,
        placement: receipt.placement,
        created_by_request: true,
    }))
}

#[derive(Debug, Deserialize)]
struct CompensateCanvasStageCardRequest {
    placed_block_id: String,
    stage_provenance: LoomCanvasStageProvenance,
}

#[derive(Debug, Serialize)]
struct CompensateCanvasStageCardResponse {
    removed_by_request: bool,
}

/// Compensate only a Stage-created card whose complete ownership receipt still
/// matches. The storage operation shares the create advisory-lock domain and
/// removes all owned authority/projection rows in one transaction.
async fn compensate_stage_canvas_card(
    State(state): State<AppState>,
    Path((workspace_id, block_id, placement_id)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(payload): Json<CompensateCanvasStageCardRequest>,
) -> ApiResult<Json<CompensateCanvasStageCardResponse>> {
    // MT-109 C3: compensation deletes rows, so it requires the account session with the canvas
    // edit grant (deny by default, Master Spec 02-system-architecture.md:2758).
    let board = authorize_canvas_visual_edge_write(&state, &headers, &block_id).await?;
    // MT-153 AC-153-7: compensation hard-deletes the card's RichDocument tuple, so it also requires
    // the workspace delete grant (LM-RLS-001 "admin deletes") and runs as the record user in that
    // scope; the RichDocument/bridge/entity deletes additionally require the RichDocument's own
    // delete grant (schema predicates) and the receipt carries the session principal.
    let workspace = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Delete,
    )
    .await?;
    let ctx = loom_create_write_context(&board)?;
    let stage_provenance_key = {
        if payload.stage_provenance.schema_id != LOOM_CANVAS_STAGE_PROVENANCE_SCHEMA {
            return Err(bad_request("invalid_canvas_stage_provenance"));
        }
        let canonical = serde_json::to_vec(&payload.stage_provenance).map_err(internal_error)?;
        let mut hasher = Sha256::new();
        hasher.update(canonical);
        format!("{:x}", hasher.finalize())
    };
    let receipt = CompensateLoomCanvasStageCard {
        canvas_block_id: block_id,
        workspace_id: workspace_id.clone(),
        placement_id,
        placed_block_id: payload.placed_block_id,
        stage_provenance_key,
        stage_provenance: payload.stage_provenance,
    };
    let compensated = workspace
        .run(&state, &workspace_id, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            state
                .storage
                .compensate_stage_canvas_card(&ctx, receipt)
                .await
                .map_err(map_storage_error)
        })
        .await?;
    Ok(Json(CompensateCanvasStageCardResponse {
        removed_by_request: compensated.removed_by_request,
    }))
}

#[derive(Debug, Deserialize)]
struct UpdatePlacementRequest {
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    #[serde(default)]
    w: Option<f64>,
    #[serde(default)]
    h: Option<f64>,
    #[serde(default)]
    z_index: Option<i32>,
    /// `Some("g1")` sets a group; `Some(null)` (deserialized as present-but-null
    /// via `group_id_set`) clears it. To keep the wire simple we treat any
    /// provided `group_id` as set, and `clear_group=true` as clear.
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    clear_group: bool,
    #[serde(default)]
    add_atelier_refs: Option<Vec<String>>,
}

/// MT-109 C3: the placement's canvas is resolved under the workspace read grant, then the move or
/// resize runs as the record user under that canvas block's edit grant.
async fn update_canvas_placement(
    State(state): State<AppState>,
    Path((workspace_id, placement_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(payload): Json<UpdatePlacementRequest>,
) -> ApiResult<Json<LoomCanvasPlacement>> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    let reader =
        loom_workspace_account(&state, &headers, &workspace_id, ResourceAction::Read).await?;
    let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let (canvas_block_id, _) = state
        .surreal
        .with_record_user_scope(
            reader.authority.record_user_scope.clone(),
            database.get_record_user_canvas_placement_identity(&workspace_id, &placement_id),
        )
        .await
        .map_err(|_| loom_denied())?;
    let account = loom_account(
        &state,
        &headers,
        ResourceKind::LoomBlock,
        &canvas_block_id,
        ResourceAction::Update,
    )
    .await?;
    let group_id = if payload.clear_group {
        Some(None)
    } else {
        payload.group_id.map(Some)
    };
    let update = LoomCanvasPlacementUpdate {
        x: payload.x,
        y: payload.y,
        w: payload.w,
        h: payload.h,
        z_index: payload.z_index,
        group_id,
        add_atelier_refs: payload.add_atelier_refs,
    };
    account
        .run(&state, &workspace_id, async {
            let placement = state
                .storage
                .update_canvas_placement(&account.ctx, &workspace_id, &placement_id, update)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(placement))
        })
        .await
}

async fn remove_canvas_placement(
    State(state): State<AppState>,
    Path((workspace_id, placement_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<LoomCanvasPlacementRemovalReceipt>> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};

    let workspace_authority = crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.read",
        ResourceKind::Workspace,
        &workspace_id,
        ResourceAction::Read,
    )
    .await
    .map_err(|_| {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )
    })?;
    let database = crate::storage::surreal::SurrealDatabase::new(state.surreal.clone());
    let (canvas_block_id, placed_block_id) = state
        .surreal
        .with_record_user_scope(
            workspace_authority.record_user_scope,
            database.get_record_user_canvas_placement_identity(&workspace_id, &placement_id),
        )
        .await
        .map_err(|_| {
            (
                StatusCode::FORBIDDEN,
                Json(ErrorResponse {
                    error: "HSK-403-PROTECTED-RESOURCE",
                }),
            )
        })?;
    let board_authority = crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.write",
        ResourceKind::LoomBlock,
        &canvas_block_id,
        ResourceAction::Update,
    )
    .await
    .map_err(|_| {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )
    })?;
    // MT-109 C2: a text card places its RichDocument's same-id projection, whose protected
    // resource is the rich_document (the create path authorizes it the same way).
    let source_authority = match crate::api::authority::authorize_request(
        &state,
        &headers,
        "fs.read",
        ResourceKind::LoomBlock,
        &placed_block_id,
        ResourceAction::Read,
    )
    .await
    {
        Ok(authority) => Ok(authority),
        Err(_) => {
            crate::api::authority::authorize_request(
                &state,
                &headers,
                "fs.read",
                ResourceKind::RichDocument,
                &placed_block_id,
                ResourceAction::Read,
            )
            .await
        }
    }
    .map_err(|_| {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )
    })?;
    let ctx = loom_create_write_context(&board_authority)?;
    let receipt = state
        .surreal
        .with_record_user_scope(
            board_authority.record_user_scope,
            database.remove_record_user_canvas_placement(
                &ctx,
                &workspace_id,
                &placement_id,
                source_authority.record_user_scope,
            ),
        )
        .await
        .map_err(map_storage_error)?;
    Ok(Json(receipt))
}

#[derive(Debug, Deserialize)]
struct AddVisualEdgeRequest {
    from_placement_id: String,
    to_placement_id: String,
    #[serde(default)]
    label: Option<String>,
}

/// Visual-edge routes use the account authorization of the other Canvas mutation routes: no valid
/// account session, or no edit grant on the owning canvas board, gets the constant 403 (MT-153
/// AC-153-5), so an anonymous caller, an unknown board and an unknown edge are indistinguishable.
async fn authorize_canvas_visual_edge_write(
    state: &AppState,
    headers: &HeaderMap,
    canvas_block_id: &str,
) -> ApiResult<crate::api::authority::AuthorizedResourceContext> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    if crate::api::authority::authenticated_session_credentials(state, headers)
        .await
        .is_err()
    {
        return Err(loom_denied());
    }
    crate::api::authority::authorize_request(
        state,
        headers,
        "fs.write",
        ResourceKind::LoomBlock,
        canvas_block_id,
        ResourceAction::Update,
    )
    .await
    .map_err(|_| loom_denied())
}

async fn add_canvas_visual_edge(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(payload): Json<AddVisualEdgeRequest>,
) -> ApiResult<Json<LoomCanvasVisualEdge>> {
    let board_authority = authorize_canvas_visual_edge_write(&state, &headers, &block_id).await?;
    let ctx = loom_create_write_context(&board_authority)?;
    // MT-109 C3: the edge row is written as the record user under the canvas edit grant.
    let account = LoomAccount {
        authority: board_authority,
        ctx,
    };
    account
        .run(&state, &workspace_id, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let edge = state
                .storage
                .add_canvas_visual_edge(
                    &account.ctx,
                    &workspace_id,
                    &block_id,
                    &payload.from_placement_id,
                    &payload.to_placement_id,
                    payload.label,
                )
                .await
                .map_err(map_storage_error)?;
            Ok(Json(edge))
        })
        .await
}

async fn remove_canvas_visual_edge(
    State(state): State<AppState>,
    Path((workspace_id, visual_edge_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    let denied = || {
        (
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                error: "HSK-403-PROTECTED-RESOURCE",
            }),
        )
    };
    if crate::api::authority::authenticated_session_credentials(&state, &headers)
        .await
        .is_err()
    {
        return Err(denied());
    }
    // MT-109 C3: the owning board is resolved as the record user under the workspace read grant,
    // then the delete runs as the record user under that board's delete grant.
    let reader = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await
    .map_err(|_| denied())?;
    let canvas_block_id = reader
        .run(&state, &workspace_id, async {
            crate::storage::surreal::loom_canvas_store::canvas_visual_edge_board_id(
                &state.surreal,
                &workspace_id,
                &visual_edge_id,
            )
            .await
            .map_err(|_| denied())?
            .ok_or_else(denied)
        })
        .await?;
    let account = loom_account(
        &state,
        &headers,
        crate::storage::surreal::resource_authority::ResourceKind::LoomBlock,
        &canvas_block_id,
        crate::storage::surreal::resource_authority::ResourceAction::Delete,
    )
    .await?;
    account
        .run(&state, &workspace_id, async {
            state
                .storage
                .remove_canvas_visual_edge(&account.ctx, &workspace_id, &visual_edge_id)
                .await
                .map_err(map_storage_error)
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// =============================================================================
// MT-262 BlockCollectionViews handlers
// =============================================================================

#[derive(Debug, Deserialize)]
struct CreateBlockViewRequest {
    block_id: String,
    #[serde(default)]
    title: Option<String>,
    definition: BlockViewDefinition,
}

/// Create a saved view in one transaction: final `view_def` block,
/// search projection, ProjectKnowledgeIndex/EventLedger bridge, mutation
/// receipt, and recoverable Flight Recorder outbox. NO parallel store.
/// MT-109 C3: a saved view is a workspace-scoped definition created as the account's record user
/// under the workspace create grant (its receipts carry the session principal).
async fn create_block_view_authenticated(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(payload): Json<CreateBlockViewRequest>,
) -> ApiResult<Json<BlockViewRecord>> {
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Create,
    )
    .await?;
    let ctx = account.ctx.clone();
    let loom_workspace = workspace_id.clone();
    account
        .run(
            &state,
            &loom_workspace,
            create_block_view_inner(state.clone(), workspace_id, payload, ctx),
        )
        .await
}

async fn create_block_view_inner(
    state: AppState,
    workspace_id: String,
    payload: CreateBlockViewRequest,
    ctx: WriteContext,
) -> ApiResult<Json<BlockViewRecord>> {
    ensure_workspace_exists(&state, &workspace_id).await?;
    let block_id = payload.block_id;

    let record = state
        .storage
        .create_block_view(
            &ctx,
            &workspace_id,
            &block_id,
            payload.title,
            payload.definition,
        )
        .await
        .map_err(map_storage_error)?;
    let publication_event_id = record.publication_event_id.ok_or_else(|| {
        internal_error("created block view omitted its publication event identity")
    })?;
    reconcile_block_view_events(&state, Some(&workspace_id), Some(publication_event_id)).await?;

    Ok(Json(record))
}

async fn get_block_view(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<BlockViewRecord>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let record = state
                .storage
                .get_block_view(&workspace_id, &block_id)
                .await
                .map_err(map_storage_error)?;
            Ok(Json(record))
        })
        .await
}

#[derive(Debug, Deserialize)]
struct UpdateBlockViewRequest {
    definition: BlockViewDefinition,
}

/// Persist a new definition for a saved view (e.g. a table header click that
/// re-sorts the view stores the new sort in the durable store, not localStorage).
async fn update_block_view(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<UpdateBlockViewRequest>,
) -> ApiResult<Json<BlockViewRecord>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Update,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let ctx = account.ctx.clone();
            let record = state
                .storage
                .update_block_view_definition(&ctx, &workspace_id, &block_id, payload.definition)
                .await
                .map_err(map_storage_error)?;
            let publication_event_id = record.publication_event_id.ok_or_else(|| {
                internal_error("updated block view omitted its publication event identity")
            })?;
            reconcile_block_view_events(&state, Some(&workspace_id), Some(publication_event_id))
                .await?;

            Ok(Json(record))
        })
        .await
}

#[derive(Debug, Deserialize, Default)]
struct BlockViewResultsRequest {
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
}

/// Execute a saved view's query against the REAL Loom query backend. Filtering,
/// the typed ORDER BY, and Kanban lane partitioning all run server-side.
async fn query_block_view_results(
    State(state): State<AppState>,
    Path((workspace_id, block_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(payload): Json<BlockViewResultsRequest>,
) -> ApiResult<Json<BlockViewResults>> {
    // MT-109 C3: authorized through the ResourceBroker and run as the account's record user.
    let account = loom_workspace_account(
        &state,
        &headers,
        &workspace_id,
        crate::storage::surreal::resource_authority::ResourceAction::Read,
    )
    .await?;
    let loom_workspace = workspace_id.clone();
    account
        .run(&state, &loom_workspace, async {
            ensure_workspace_exists(&state, &workspace_id).await?;
            let record = state
                .storage
                .get_block_view(&workspace_id, &block_id)
                .await
                .map_err(map_storage_error)?;

            let limit = payload.limit.unwrap_or(100).min(500);
            let offset = payload.offset.unwrap_or(0);

            let results = state
                .storage
                .query_block_view_results(&workspace_id, &record.definition, limit, offset)
                .await
                .map_err(map_storage_error)?;

            let event = FlightRecorderEvent::new(
                FlightRecorderEventType::LoomViewQueried,
                FlightRecorderActor::Human,
                Uuid::now_v7(),
                json!({
                    "type": "loom_block_view_queried",
                    "workspace_id": workspace_id,
                    "block_id": block_id,
                    "view_kind": results.kind.as_str(),
                    "result_count": results.total_returned,
                    "lane_count": results.groups.len(),
                }),
            )
            .with_wsids(vec![workspace_id.clone()]);
            let _ = state.flight_recorder.record_event(event).await;

            Ok(Json(results))
        })
        .await
}
