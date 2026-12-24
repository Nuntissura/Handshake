//! WP-KERNEL-009 MT-201 UserManualBackendApi (+ MT-199 quickstart bundles,
//! MT-200 access points, MT-203 legacy bridge, MT-204 freshness, MT-205
//! projections): the canonical `/usermanual/*` HTTP surface.
//!
//! Identity stance (differs from the knowledge surfaces ON PURPOSE): the
//! UserManual is the no-context BOOTSTRAP surface — it must be readable
//! before a caller knows the identity-header contract, because the manual is
//! where that contract is documented. Reads therefore accept anonymous
//! callers. A receipt names an identity, and only a live account session gives
//! one: for a signed-in caller, page and quickstart opens, the legacy bridge and
//! freshness checks append `KNOWLEDGE_USER_MANUAL_ENTRY_RECORDED` receipts under
//! the session's actor and RETURN the receipt id (spec 2.3.13.11 receipt law;
//! spec 10.15.8 compatibility receipts). Without a session nothing is written and
//! an identity header is not believed.
//!
//! Before a workspace is mounted no store is served, and a receipt would belong to no session.
//! [`routes_without_workspace`] then answers the reads from the compiled-in corpus through the same
//! handlers, names that source, and says that no receipt was written. What needs the store or a
//! receipt (freshness, resync, the legacy bridge) stays refused, like every other route.
//!
//! Write stance: the ONLY write route is `POST /usermanual/resync`. It needs a live account session
//! with fs.write (otherwise: the constant denial) and, after that, is gated on
//! an explicitly asserted actor kind (`operator` | `system` | `local_model`).
//! `cloud_model`, `validator`, and unauthenticated callers are DENIED (403,
//! stable reason codes); unknown tokens are 400 (privilege is asserted and
//! validated, never inferred — same fail-closed law as the documents API).
//! Manual content itself comes only from the compiled-in seed corpus, so
//! manual text cannot be injected at runtime through this surface.

use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::knowledge_document::permission::DocumentActorKind;
use crate::storage::surreal::resource_authority::ResourceAction;
use crate::storage::surreal::SurrealDatabase;
use crate::storage::StorageError;
use crate::user_manual::freshness::check_freshness;
use crate::user_manual::migration_plan::naming_migration_plan;
use crate::user_manual::projection::{
    render_builtin_page_markdown, render_page_html, render_page_markdown,
};
use crate::user_manual::registry::{user_manual_access_points, wp009_surface_registry};
use crate::user_manual::seed::{ensure_seeded, QUICKSTART_AREAS};
use crate::user_manual::spec_seed::spec_enrichment_seed;
use crate::user_manual::store::{ManualSource, UserManualStore, LIST_CAP};
use crate::user_manual::{ROUTE_NAMESPACE, USER_MANUAL_VERSION};
use crate::AppState;

const HSK_HEADER_ACTOR_KIND: &str = "x-hsk-actor-kind";
const HSK_HEADER_KERNEL_TASK_RUN_ID: &str = "x-hsk-kernel-task-run-id";
const HSK_HEADER_SESSION_RUN_ID: &str = "x-hsk-session-run-id";

pub fn routes(state: AppState) -> Router {
    let reads = read_routes(ManualReads(Some(db_for(&state)), Some(state.clone())));
    Router::new()
        .route("/usermanual/freshness", get(freshness))
        .route("/usermanual/legacy/model-manual", get(legacy_model_manual))
        .route("/usermanual/resync", post(resync))
        .with_state(state)
        .merge(reads)
}

/// What the backend serves beside its bootstrap routes while no workspace is mounted, at `/` and
/// under `/api`: the manual reads from the compiled-in corpus. Everything else, and every method
/// other than a read, keeps the answer that a workspace must be activated first.
pub fn routes_without_workspace() -> Router {
    let manual = read_routes(ManualReads(None, None)).route(
        "/usermanual/legacy/model-manual",
        get(legacy_model_manual_without_workspace),
    );
    manual
        .clone()
        .nest("/api", manual)
        .fallback(|| async { workspace_activation_required() })
        .layer(axum::middleware::from_fn(
            |request: Request, next: Next| async move {
                if matches!(*request.method(), Method::GET | Method::HEAD) {
                    next.run(request).await
                } else {
                    workspace_activation_required().into_response()
                }
            },
        ))
}

fn workspace_activation_required() -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"code": "workspace_activation_required"})),
    )
}

/// The database of the mounted workspace and the state that knows its sessions; neither while no
/// workspace is mounted.
#[derive(Clone)]
struct ManualReads(Option<SurrealDatabase>, Option<AppState>);

impl ManualReads {
    fn source(&self) -> ManualSource<'_> {
        ManualSource::of(self.0.as_ref())
    }

    /// An answer names its source only when that is not the store.
    fn answer(&self, mut body: Value) -> Json<Value> {
        if self.0.is_none() {
            body["source"] = json!("builtin_corpus");
            body["source_note"] = json!(
                "No workspace is mounted. This comes from the manual built into the program, \
                 not from stored rows."
            );
        }
        Json(body)
    }
}

fn read_routes(reads: ManualReads) -> Router {
    Router::new()
        .route("/usermanual/pages", get(list_pages))
        .route("/usermanual/pages/:slug", get(get_page))
        .route("/usermanual/pages/:slug/links", get(page_links))
        .route("/usermanual/pages/:slug/projection", get(page_projection))
        .route("/usermanual/search", get(search))
        .route("/usermanual/tools", get(list_tools))
        .route("/usermanual/tools/:tool_id", get(get_tool))
        .route("/usermanual/features", get(list_features))
        .route("/usermanual/quickstarts/:area", get(quickstart))
        .route("/usermanual/access-points", get(access_points))
        .route("/usermanual/legacy/aliases", get(legacy_aliases))
        .route("/usermanual/migration-plan", get(migration_plan))
        .route(
            "/usermanual/spec-enrichment-seed",
            get(spec_enrichment_seed_rows),
        )
        .with_state(reads)
}

type ApiError = (StatusCode, Json<Value>);

fn db_for(state: &AppState) -> SurrealDatabase {
    SurrealDatabase::new(state.surreal.clone())
}

fn bad_request(detail: impl Into<String>) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "bad_request", "detail": detail.into()})),
    )
}

fn not_found(detail: impl Into<String>) -> ApiError {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": "not_found", "detail": detail.into()})),
    )
}

fn forbidden(reason: &str) -> ApiError {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": "forbidden", "reason": reason})),
    )
}

fn storage_error(err: StorageError) -> ApiError {
    tracing::error!(target: "handshake_core::user_manual", error = %err, "user_manual_api_error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "internal_error"})),
    )
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Identity of a receipt: the actor of the caller's account session. The run ids in the headers
/// only correlate it, and are synthesized (bootstrap) when absent.
struct ManualIdentity {
    actor_id: String,
    kernel_task_run_id: String,
    session_run_id: String,
    bootstrap: bool,
}

/// None without a live account session: what a caller says about itself names nobody.
async fn session_identity(state: &AppState, headers: &HeaderMap) -> Option<ManualIdentity> {
    let actor_id = crate::api::authority::authenticated_session(state, headers)
        .await
        .ok()?
        .actor_id;
    let task = header_str(headers, HSK_HEADER_KERNEL_TASK_RUN_ID).map(str::to_string);
    let session = header_str(headers, HSK_HEADER_SESSION_RUN_ID).map(str::to_string);
    let bootstrap = task.is_none() || session.is_none();
    Some(ManualIdentity {
        actor_id,
        kernel_task_run_id: task.unwrap_or_else(|| "UM-BOOTSTRAP".to_string()),
        session_run_id: session.unwrap_or_else(|| format!("UMB-{}", Uuid::now_v7())),
        bootstrap,
    })
}

/// The receipt of one open page and whether its run ids were synthesized. None while no workspace
/// is mounted, and for a caller without an account session.
async fn append_read_receipt(
    reads: &ManualReads,
    headers: &HeaderMap,
    action: &str,
    subject: &str,
) -> Result<Option<(String, bool)>, ApiError> {
    let (ManualSource::Stored(store), Some(state)) = (reads.source(), &reads.1) else {
        return Ok(None);
    };
    let Some(identity) = session_identity(state, headers).await else {
        return Ok(None);
    };
    let receipt = store
        .append_manual_receipt(
            action,
            subject,
            json!({
                "actor_id": identity.actor_id,
                "kernel_task_run_id": identity.kernel_task_run_id,
                "session_run_id": identity.session_run_id,
                "bootstrap_identity": identity.bootstrap,
            }),
        )
        .await
        .map_err(storage_error)?;
    Ok(Some((receipt, identity.bootstrap)))
}

/// The native pane reads a missing `bootstrap_receipt_event_id` as "no receipt" but cannot read a
/// null there, so that field is left out.
fn without_receipt(reads: &ManualReads, body: &mut Value) {
    body["receipt"] = Value::Null;
    body["receipt_reason"] = json!(if reads.0.is_none() {
        "No workspace is mounted, so this read belongs to no session and no receipt was written."
    } else {
        "No account session is signed in, so no receipt was written."
    });
}

// ---------------------------------------------------------------------------
// Pages.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ListPagesQuery {
    kind: Option<String>,
    audience: Option<String>,
    limit: Option<i64>,
}

async fn list_pages(
    State(reads): State<ManualReads>,
    Query(params): Query<ListPagesQuery>,
) -> Result<Json<Value>, ApiError> {
    let source = reads.source();
    let pages = source
        .list_pages(
            params.kind.as_deref(),
            params.audience.as_deref(),
            params.limit.unwrap_or(LIST_CAP),
        )
        .await
        .map_err(storage_error)?;
    Ok(reads.answer(json!({
        "manual_version": USER_MANUAL_VERSION,
        "route_namespace": ROUTE_NAMESPACE,
        "count": pages.len(),
        "pages": pages.iter().map(|p| json!({
            "slug": p.slug,
            "title": p.title,
            "page_kind": p.page_kind,
            "audience": p.audience,
            "manual_version": p.manual_version,
            "content_hash": p.content_hash,
            "status": p.status,
            "updated_at": reads.0.as_ref().map(|_| p.updated_at),
        })).collect::<Vec<_>>(),
    })))
}

async fn get_page(
    State(reads): State<ManualReads>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let source = reads.source();
    let Some((page, sections, anchors)) =
        source.get_page_by_slug(&slug).await.map_err(storage_error)?
    else {
        return Err(not_found(format!("no UserManual page with slug '{slug}'")));
    };
    let receipt = append_read_receipt(&reads, &headers, "page_opened", &slug).await?;
    let mut body = json!({
        "page": page,
        "sections": sections,
        "anchors": anchors,
    });
    match receipt {
        Some((receipt, bootstrap)) => {
            body["bootstrap_receipt_event_id"] = json!(receipt);
            body["bootstrap_identity_used"] = json!(bootstrap);
        }
        None => {
            // The built-in page was never written, so it has no times.
            if reads.0.is_none() {
                body["page"]["created_at"] = Value::Null;
                body["page"]["updated_at"] = Value::Null;
            }
            without_receipt(&reads, &mut body);
        }
    }
    Ok(reads.answer(body))
}

async fn page_links(
    State(reads): State<ManualReads>,
    Path(slug): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let source = reads.source();
    let Some((outbound, inbound)) = source.page_links(&slug).await.map_err(storage_error)? else {
        return Err(not_found(format!("no UserManual page with slug '{slug}'")));
    };
    Ok(reads.answer(json!({
        "slug": slug,
        "outbound": outbound,
        "inbound": inbound,
    })))
}

#[derive(Debug, Deserialize)]
struct ProjectionQuery {
    format: Option<String>,
}

async fn page_projection(
    State(reads): State<ManualReads>,
    Path(slug): Path<String>,
    Query(params): Query<ProjectionQuery>,
) -> Result<Json<Value>, ApiError> {
    let format = params.format.unwrap_or_else(|| "html".to_string());
    if !matches!(format.as_str(), "html" | "markdown") {
        return Err(bad_request(format!(
            "unsupported projection format '{format}' (html | markdown)"
        )));
    }
    let source = reads.source();
    let Some((page, sections, anchors)) =
        source.get_page_by_slug(&slug).await.map_err(storage_error)?
    else {
        return Err(not_found(format!("no UserManual page with slug '{slug}'")));
    };
    let rendered = match (format.as_str(), &source) {
        ("html", _) => render_page_html(&page, &sections, &anchors),
        (_, ManualSource::Stored(_)) => render_page_markdown(&page, &sections, &anchors),
        (_, ManualSource::Builtin(_)) => render_builtin_page_markdown(&page, &sections, &anchors),
    };
    let note = match source {
        ManualSource::Stored(_) => {
            "projection only — the SurrealDB UserManual rows remain canonical"
        }
        ManualSource::Builtin(_) => "projection only — of the manual built into the program",
    };
    Ok(reads.answer(json!({
        "slug": slug,
        "format": format,
        "manual_version": page.manual_version,
        "content_hash": page.content_hash,
        "rendered": rendered,
        "note": note,
    })))
}

// ---------------------------------------------------------------------------
// Search / tools / features.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct SearchQuery {
    q: Option<String>,
    limit: Option<i64>,
}

async fn search(
    State(reads): State<ManualReads>,
    Query(params): Query<SearchQuery>,
) -> Result<Json<Value>, ApiError> {
    let query = params.q.unwrap_or_default();
    if query.trim().is_empty() {
        return Err(bad_request("query parameter 'q' is required and non-empty"));
    }
    let source = reads.source();
    let hits = source
        .search(&query, params.limit.unwrap_or(50))
        .await
        .map_err(storage_error)?;
    Ok(reads.answer(json!({
        "query": query.trim(),
        "count": hits.len(),
        "results": hits,
    })))
}

#[derive(Debug, Deserialize)]
struct ListToolsQuery {
    status: Option<String>,
    origin: Option<String>,
    limit: Option<i64>,
}

async fn list_tools(
    State(reads): State<ManualReads>,
    Query(params): Query<ListToolsQuery>,
) -> Result<Json<Value>, ApiError> {
    let source = reads.source();
    let tools = source
        .list_tool_entries(
            params.status.as_deref(),
            params.origin.as_deref(),
            params.limit.unwrap_or(LIST_CAP),
        )
        .await
        .map_err(storage_error)?;
    Ok(reads.answer(json!({"count": tools.len(), "tools": tools})))
}

async fn get_tool(
    State(reads): State<ManualReads>,
    Path(tool_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let source = reads.source();
    let Some(tool) = source
        .get_tool_entry(&tool_id)
        .await
        .map_err(storage_error)?
    else {
        return Err(not_found(format!("no UserManual tool entry '{tool_id}'")));
    };
    Ok(reads.answer(json!({"tool": tool})))
}

async fn list_features(State(reads): State<ManualReads>) -> Result<Json<Value>, ApiError> {
    let source = reads.source();
    let features = source
        .list_feature_entries(LIST_CAP)
        .await
        .map_err(storage_error)?;
    Ok(reads.answer(json!({"count": features.len(), "features": features})))
}

// ---------------------------------------------------------------------------
// MT-199 quickstart bundles.
// ---------------------------------------------------------------------------

async fn quickstart(
    State(reads): State<ManualReads>,
    Path(area): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    if !QUICKSTART_AREAS.contains(&area.as_str()) {
        return Err(not_found(format!(
            "unknown quickstart area '{}' (known: {})",
            area,
            QUICKSTART_AREAS.join(", ")
        )));
    }
    let source = reads.source();
    let quickstart_slug = format!("quickstart-{area}");
    let Some((page, sections, anchors)) = source
        .get_page_by_slug(&quickstart_slug)
        .await
        .map_err(storage_error)?
    else {
        return Err(not_found(format!(
            "quickstart page '{quickstart_slug}' is not seeded — POST /usermanual/resync"
        )));
    };

    // Bundle the quickstart page PLUS every page it links to (one fetch for a
    // no-context model; bounded by the page's own link list).
    let mut bundled = Vec::new();
    for anchor in &anchors {
        if anchor.anchor_kind == "page_link" {
            let Some((linked_page, linked_sections, _)) = source
                .get_page_by_slug(&anchor.anchor_value)
                .await
                .map_err(storage_error)?
            else {
                return Err(not_found(format!(
                    "quickstart page '{quickstart_slug}' links to missing page '{}' — POST /usermanual/resync",
                    anchor.anchor_value
                )));
            };
            bundled.push(json!({
                "slug": linked_page.slug,
                "title": linked_page.title,
                "sections": linked_sections,
            }));
        }
    }
    let receipt =
        append_read_receipt(&reads, &headers, "quickstart_opened", &quickstart_slug).await?;
    let mut body = json!({
        "area": area,
        "manual_version": page.manual_version,
        "quickstart": {
            "slug": page.slug,
            "title": page.title,
            "sections": sections,
            "anchors": anchors,
        },
        "linked_pages": bundled,
    });
    match receipt {
        Some((receipt, _)) => body["bootstrap_receipt_event_id"] = json!(receipt),
        None => without_receipt(&reads, &mut body),
    }
    Ok(reads.answer(body))
}

// ---------------------------------------------------------------------------
// MT-204 freshness.
// ---------------------------------------------------------------------------

async fn freshness(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let db = db_for(&state);
    let report = check_freshness(&db).await.map_err(storage_error)?;
    let receipt = match session_identity(&state, &headers).await {
        Some(identity) => Some(
            UserManualStore::new(&db)
                .append_manual_receipt(
                    "freshness_checked",
                    USER_MANUAL_VERSION,
                    json!({
                        "fresh": report.fresh,
                        "current_count": report.current_count,
                        "problem_count": report.problem_count,
                        "actor_id": identity.actor_id,
                        "session_run_id": identity.session_run_id,
                    }),
                )
                .await
                .map_err(storage_error)?,
        ),
        None => None,
    };
    Ok(Json(json!({
        "report": report,
        "receipt_event_id": receipt,
    })))
}

// ---------------------------------------------------------------------------
// MT-200 access points + registry projections.
// ---------------------------------------------------------------------------

async fn access_points(State(reads): State<ManualReads>) -> Result<Json<Value>, ApiError> {
    // Verify targets resolve against the source that is served (an access point to a
    // missing page is a defect surfaced here, not in the UI).
    let source = reads.source();
    let mut rows = Vec::new();
    for ap in user_manual_access_points() {
        let resolves = source
            .get_page_by_slug(ap.target_page_slug)
            .await
            .map_err(storage_error)?
            .is_some();
        rows.push(json!({
            "access_point_id": ap.access_point_id,
            "host_surface": ap.host_surface,
            "entry_kind": ap.entry_kind,
            "target_page_slug": ap.target_page_slug,
            "ui_wiring_route": ap.ui_wiring_route,
            "stable_element_id": ap.stable_element_id,
            "note": ap.note,
            "target_resolves": resolves,
        }));
    }
    Ok(reads.answer(json!({"count": rows.len(), "access_points": rows})))
}

async fn migration_plan(State(reads): State<ManualReads>) -> Json<Value> {
    let plan = naming_migration_plan();
    reads.answer(json!({
        "plan_id": plan.plan_id,
        "spec_anchor": plan.spec_anchor,
        "canonical_term": plan.canonical_term,
        "rows": plan.rows,
        "aliases": plan.aliases,
    }))
}

async fn spec_enrichment_seed_rows(State(reads): State<ManualReads>) -> Json<Value> {
    reads.answer(json!({
        "manual_version": USER_MANUAL_VERSION,
        "rows": spec_enrichment_seed(),
    }))
}

// ---------------------------------------------------------------------------
// MT-203 legacy bridge.
// ---------------------------------------------------------------------------

async fn legacy_model_manual(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let db = db_for(&state);
    let store = UserManualStore::new(&db);
    // Spec 10.15.8: a legacy path "emits a compatibility receipt when used".
    let receipt = match session_identity(&state, &headers).await {
        Some(identity) => Some(
            store
                .append_manual_receipt(
                    "legacy_bridge_used",
                    "model_manual",
                    json!({
                        "legacy_surface": "model_manual",
                        "canonical_namespace": ROUTE_NAMESPACE,
                        "actor_id": identity.actor_id,
                        "session_run_id": identity.session_run_id,
                    }),
                )
                .await
                .map_err(storage_error)?,
        ),
        None => None,
    };
    let pages = store
        .list_pages(None, None, LIST_CAP)
        .await
        .map_err(storage_error)?;
    let aliases = store.list_legacy_aliases().await.map_err(storage_error)?;
    Ok(Json(json!({
        "deprecated": true,
        "deprecation_note": "ModelManual is a deprecated legacy name. The canonical surface is UserManual: GET /usermanual/pages, /usermanual/tools, /usermanual/search. Mapping: GET /usermanual/legacy/aliases.",
        "canonical": {
            "route_namespace": ROUTE_NAMESPACE,
            "manual_version": USER_MANUAL_VERSION,
            // Per-page version and hash come from the STORED page row, never from
            // the compiled constant above: a store still holding an older seed
            // must be reported as that older seed.
            "pages": pages
                .iter()
                .map(|p| json!({
                    "slug": p.slug,
                    "title": p.title,
                    "manual_version": p.manual_version,
                    "content_hash": p.content_hash,
                }))
                .collect::<Vec<_>>(),
        },
        "aliases": aliases,
        "compatibility_receipt_event_id": receipt,
    })))
}

/// Spec 10.15.8 demands a receipt for every use of the bridge. Without a workspace none can be
/// written, so the bridge is refused and names the page to start with.
async fn legacy_model_manual_without_workspace() -> Response {
    let (status, Json(mut body)) = workspace_activation_required();
    body["quickstart"] = json!("/usermanual/quickstarts/index");
    (status, Json(body)).into_response()
}

async fn legacy_aliases(State(reads): State<ManualReads>) -> Result<Json<Value>, ApiError> {
    let source = reads.source();
    let aliases = source.list_legacy_aliases().await.map_err(storage_error)?;
    Ok(reads.answer(json!({"count": aliases.len(), "aliases": aliases})))
}

// ---------------------------------------------------------------------------
// Gated resync.
// ---------------------------------------------------------------------------

async fn resync(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    // MT-154 (Master Spec v02.230 2.3.13.12.3 rule 6): this writes, and the actor kind below is only
    // what the caller says. Without a live account session the constant denial comes first.
    crate::api::authority::authorize_account_session(
        &state,
        &headers,
        "fs.write",
        ResourceAction::Update,
    )
    .await?;
    // Fail-closed actor gate (mirrors the documents permission law): absent
    // kind = unauthenticated (deny), unknown token = 400, cloud_model and
    // validator = deny.
    let actor_kind = match header_str(&headers, HSK_HEADER_ACTOR_KIND) {
        None => DocumentActorKind::least_privileged(),
        Some(value) => DocumentActorKind::from_wire(value)
            .ok_or_else(|| bad_request(format!("unknown x-hsk-actor-kind '{value}'")))?,
    };
    match actor_kind {
        DocumentActorKind::Operator | DocumentActorKind::System | DocumentActorKind::LocalModel => {
        }
        DocumentActorKind::CloudModel => return Err(forbidden("cloud_model_resync_denied")),
        DocumentActorKind::Validator => return Err(forbidden("validator_resync_denied")),
        DocumentActorKind::Unauthenticated => {
            return Err(forbidden("unauthenticated_resync_denied"));
        }
    }
    let db = db_for(&state);
    let report = ensure_seeded(&db).await.map_err(storage_error)?;
    Ok(Json(json!({"resync": report})))
}

// ---------------------------------------------------------------------------
// Registry self-check helper exposed for tests (not a route).
// ---------------------------------------------------------------------------

/// The registry rows for THIS module's own routes — used by the
/// doc-vs-runtime test to confirm the manual documents itself accurately.
pub fn own_registry_rows() -> Vec<&'static crate::user_manual::registry::SurfaceDescriptor> {
    wp009_surface_registry()
        .iter()
        .filter(|s| s.route.starts_with("/usermanual"))
        .collect()
}
