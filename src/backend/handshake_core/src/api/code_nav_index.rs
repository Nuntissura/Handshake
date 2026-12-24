//! WP-KERNEL-012 MT-045 (LC-06) CodeNavIndexApi: the workspace code-nav INDEX
//! pipeline. The native code editor's large-codebase proof (LC-06) POSTs a
//! machine-local `root_path` and reads back the total number of symbols the
//! index produced (`symbol_count`).
//!
//! This surface uses Handshake's shared embedded SurrealDB store; no
//! relational database or compatibility fallback participates in indexing.
//!
//! This is NOT a thin adapter. It genuinely, over single-store/EventLedger
//! authority (no SQLite):
//!   1. registers `root_path` as a knowledge source root — the MT-081 root
//!      allowlist is enforced FAIL-CLOSED (a denied path is a typed 403, never a
//!      silent skip), then
//!   2. runs the REAL ingestion pass (`IngestionEngine::run_ingestion_pass`) —
//!      the SAME directory walker + per-root file allowlist the ingestion API
//!      uses — to ingest every eligible file as a `KnowledgeSource`, then
//!   3. runs the REAL code indexer (`knowledge_code_index::read_and_index` over
//!      `CodeIndexEngine::index_code_source`) on each ingested CODE/CONFIG
//!      source and sums `symbols_indexed`.
//!
//! Route (workspace-scoped, P2 identity):
//!   * `POST /workspaces/:workspace_id/code-nav/index {root_path, full?}`
//!       -> `{symbol_count, files_indexed, files_unchanged, files_failed, files_skipped,
//!            root_id, index_run_id}`
//!     A file whose content is indexed already is not written again and counts as indexed;
//!     `full: true` indexes every file again. `paths: [..]` indexes only those files of the folder,
//!     after a save for example; a path where no file is any more is marked stale.
//!   * the same with `background: true` -> 202 `{run_id, state}`; 409 `index_running` while one runs
//!   * `GET /workspaces/:workspace_id/code-nav/index/status` -> how far the latest background run is
//!   * `POST /workspaces/:workspace_id/code-nav/index/stop {run_id}` -> 202; 409 `not_running`
//!
//! Backend-navigation law (spec 2.3.13.11): indexing is a MUTATION, so the
//! identity headers are REQUIRED (400 otherwise) and thread into every ingestion
//! + code-index EventLedger receipt:
//!   * `x-hsk-actor-id`, `x-hsk-kernel-task-run-id`, `x-hsk-session-run-id`
//!   * (optional) `x-hsk-actor-kind` (default `system`), `x-hsk-correlation-id`

mod runs;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::kernel::KernelActor;
use crate::knowledge_code_index::engine::{read_and_index, CodeIndexContext, CodeIndexEngine};
use crate::knowledge_code_index::CodeIndexError;
use crate::knowledge_ingestion::backpressure::IngestionLimits;
use crate::knowledge_ingestion::engine::{
    find_code_nav_files, CodeNavPaths, IngestionContext, IngestionEngine, RootRegistrationRequest,
    StoredCodeNavFile,
};
use crate::knowledge_ingestion::IngestionError;
use crate::storage::configured_surreal_operation_concurrency;
use crate::storage::knowledge::KnowledgeRootKind;
use crate::storage::knowledge::{
    KnowledgeIndexRunCounts, KnowledgeIndexRunOutcome, KnowledgeSourceRoot,
};
use crate::storage::surreal::retry::is_unique_index_violation;
use crate::storage::surreal::SurrealDatabase;
use crate::storage::StorageError;
use crate::AppState;

use runs::Run;

/// How many files of a background run are written before it looks whether it must stop.
const BACKGROUND_PORTION_FILES: usize = 60;

const HSK_HEADER_ACTOR_KIND: &str = "x-hsk-actor-kind";
const HSK_HEADER_ACTOR_ID: &str = "x-hsk-actor-id";
const HSK_HEADER_KERNEL_TASK_RUN_ID: &str = "x-hsk-kernel-task-run-id";
const HSK_HEADER_SESSION_RUN_ID: &str = "x-hsk-session-run-id";
const HSK_HEADER_CORRELATION_ID: &str = "x-hsk-correlation-id";

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route(
            "/workspaces/:workspace_id/code-nav/index",
            post(index_workspace_code),
        )
        .route(
            "/workspaces/:workspace_id/code-nav/index/status",
            get(index_status),
        )
        .route(
            "/workspaces/:workspace_id/code-nav/index/stop",
            post(stop_index),
        )
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Shared plumbing.
// ---------------------------------------------------------------------------

type ApiError = (StatusCode, Json<Value>);

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn bad_request(detail: impl Into<String>) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "bad_request", "detail": detail.into()})),
    )
}

/// The backend-navigation identity carried by the index mutation. Both the
/// ingestion pass and the code-index run receive it so their EventLedger
/// receipts are attributable to the same actor/session.
struct IndexIdentity {
    actor: KernelActor,
    kernel_task_run_id: String,
    session_run_id: String,
    correlation_id: Option<String>,
}

impl IndexIdentity {
    fn ingestion_context(&self) -> IngestionContext {
        IngestionContext {
            actor: self.actor.clone(),
            kernel_task_run_id: self.kernel_task_run_id.clone(),
            session_run_id: self.session_run_id.clone(),
            correlation_id: self.correlation_id.clone(),
        }
    }

    fn code_index_context(&self) -> CodeIndexContext {
        CodeIndexContext {
            actor: self.actor.clone(),
            kernel_task_run_id: self.kernel_task_run_id.clone(),
            session_run_id: self.session_run_id.clone(),
            correlation_id: self.correlation_id.clone(),
        }
    }
}

/// Build the index identity from the required mutation headers (400 if any is
/// missing) — mirrors `knowledge_ingestion::mutation_context`.
fn index_identity(headers: &HeaderMap) -> Result<IndexIdentity, ApiError> {
    let actor_id = header_str(headers, HSK_HEADER_ACTOR_ID)
        .ok_or_else(|| bad_request(format!("{HSK_HEADER_ACTOR_ID} header is required")))?
        .to_string();
    let kernel_task_run_id = header_str(headers, HSK_HEADER_KERNEL_TASK_RUN_ID)
        .ok_or_else(|| {
            bad_request(format!(
                "{HSK_HEADER_KERNEL_TASK_RUN_ID} header is required"
            ))
        })?
        .to_string();
    let session_run_id = header_str(headers, HSK_HEADER_SESSION_RUN_ID)
        .ok_or_else(|| bad_request(format!("{HSK_HEADER_SESSION_RUN_ID} header is required")))?
        .to_string();
    let actor = match header_str(headers, HSK_HEADER_ACTOR_KIND).unwrap_or("system") {
        "operator" => KernelActor::Operator(actor_id),
        "system" => KernelActor::System(actor_id),
        "session_broker" => KernelActor::SessionBroker(actor_id),
        "model_adapter" => KernelActor::ModelAdapter(actor_id),
        "toolgate" => KernelActor::ToolGate(actor_id),
        "validation_runner" => KernelActor::ValidationRunner(actor_id),
        "promotion_gate" => KernelActor::PromotionGate(actor_id),
        other => {
            return Err(bad_request(format!(
                "unknown {HSK_HEADER_ACTOR_KIND} '{other}'"
            )))
        }
    };
    Ok(IndexIdentity {
        actor,
        kernel_task_run_id,
        session_run_id,
        correlation_id: header_str(headers, HSK_HEADER_CORRELATION_ID).map(ToOwned::to_owned),
    })
}

/// Map an ingestion error to HTTP. A fail-closed allowlist denial is a 403 WITH
/// the durable decision id (never a silent skip).
fn ingestion_error(err: IngestionError) -> ApiError {
    if err.to_string().contains("HSK-403-PROTECTED-RESOURCE") { return super::authority::constant_denial(); }
    // A path names one file in the graph of a workspace: its node, symbols and citations are found by it.
    if is_unique_index_violation(&err.to_string()).as_deref() == Some("uq_knowledge_sources_root_path") {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "path_already_indexed",
                "detail": "A file with the same path is already indexed in this workspace. Put your \
                           folder in a folder with a name of its own that holds nothing else, and \
                           index that one.",
            })),
        );
    }
    match err {
        IngestionError::PolicyDenied {
            verdict,
            candidate_path,
            matched_pattern,
            decision_id,
        } => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "policy_denied",
                "verdict": verdict.as_str(),
                "candidate_path": candidate_path,
                "matched_pattern": matched_pattern,
                "decision_id": decision_id,
            })),
        ),
        IngestionError::Validation(detail) => bad_request(detail),
        IngestionError::Io { path, detail } => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "io_error", "path": path, "detail": detail})),
        ),
        IngestionError::Storage(StorageError::NotFound(what)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "not_found", "detail": what})),
        ),
        other => {
            #[cfg(test)]
            eprintln!("code-nav-index-ingestion-failure error={other}");
            tracing::error!(
                target: "handshake_core::code_nav_index",
                error = %other,
                "code_nav_index_ingestion_error"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "internal_error"})),
            )
        }
    }
}

/// Map a code-index error to HTTP.
fn code_index_error(err: CodeIndexError) -> ApiError {
    if err.to_string().contains("HSK-403-PROTECTED-RESOURCE") { return super::authority::constant_denial(); }
    match err {
        CodeIndexError::Validation(detail) => bad_request(detail),
        CodeIndexError::Storage(StorageError::NotFound(what)) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "not_found", "detail": what})),
        ),
        other => {
            #[cfg(test)]
            eprintln!("code-nav-index-code-index-failure error={other}");
            tracing::error!(
                target: "handshake_core::code_nav_index",
                error = %other,
                "code_nav_index_code_index_error"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "internal_error"})),
            )
        }
    }
}

fn code_index_stage_error(stage: &'static str, error: CodeIndexError) -> ApiError {
    #[cfg(test)]
    eprintln!("code-nav-index-stage-failure stage={stage} error={error}");
    #[cfg(not(test))]
    let _ = stage;
    code_index_error(error)
}

// ---------------------------------------------------------------------------
// Handler.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct IndexBody {
    /// The machine-local directory to index (runtime input for THIS run only —
    /// never stored authority; the registered root path is repo-relative empty
    /// so the anchor IS the root dir).
    root_path: String,
    /// Index the files again whose content is the same as when they were indexed.
    #[serde(default)]
    full: bool,
    /// Answer at once and index in portions; `/status` and `/stop` go with it.
    #[serde(default)]
    background: bool,
    /// Index only these files of the folder, after a save for example.
    #[serde(default)]
    paths: Option<Vec<String>>,
}

/// `POST .../code-nav/index`: index a folder, or only the given files of it.
async fn index_workspace_code(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<IndexBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    let authority = super::authority::authorize_request(
        &state, &headers, "memory.propose", ResourceKind::Workspace,
        &workspace_id, ResourceAction::Create,
    ).await?;
    let credentials = super::authority::authenticated_session_credentials(&state, &headers).await?;
    let mut identity = index_identity(&headers)?;
    identity.actor = KernelActor::Operator(credentials.context.actor_id);
    identity.session_run_id = credentials.context.session_id;
    let root_path = body.root_path.trim().to_owned();
    if root_path.is_empty() {
        return Err(bad_request("root_path is required"));
    }
    if body.background && body.paths.is_some() {
        return Err(bad_request("paths are indexed at once: leave background out"));
    }
    let scope = authority.record_user_scope;
    let storage = state.surreal.clone();
    if !body.background {
        let indexed = index_now(&state, workspace_id, &root_path, body, identity);
        return storage.with_record_user_scope(scope, indexed).await;
    }

    let run = Run::start(&workspace_id, &root_path).map_err(|running| {
        (
            StatusCode::CONFLICT,
            Json(json!({"error": "index_running", "run_id": running})),
        )
    })?;
    let opened = storage
        .with_record_user_scope(
            scope.clone(),
            FolderIndex::open(&state, workspace_id, &root_path, identity),
        )
        .await;
    let folder = match opened {
        Ok(folder) => folder,
        Err(error) => {
            run.end(Err(&error));
            return Err(error);
        }
    };
    let started = json!({"run_id": run.id(), "state": "running"});
    // A task of its own does not have the login of the request: it is given here.
    tokio::spawn(async move {
        let result = storage
            .with_record_user_scope(scope, index_in_portions(&folder, body.full, &run))
            .await;
        run.end(result.as_ref().map(|_| ()));
    });
    Ok((StatusCode::ACCEPTED, Json(started)))
}

/// `GET .../code-nav/index/status`: the latest background run of the workspace.
async fn index_status(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<runs::Progress>, ApiError> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    super::authority::authorize_request(
        &state, &headers, "memory.read", ResourceKind::Workspace,
        &workspace_id, ResourceAction::Read,
    ).await?;
    Ok(Json(runs::progress(&workspace_id)))
}

#[derive(Debug, Deserialize)]
struct StopBody {
    run_id: String,
}

/// `POST .../code-nav/index/stop`: the run ends after the files it is writing. What it wrote stays. It takes the right
/// that starting a run takes.
async fn stop_index(
    State(state): State<AppState>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<StopBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    super::authority::authorize_request(
        &state, &headers, "memory.propose", ResourceKind::Workspace,
        &workspace_id, ResourceAction::Create,
    ).await?;
    if !runs::stop(&workspace_id, &body.run_id) {
        return Err((StatusCode::CONFLICT, Json(json!({"error": "not_running"}))));
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"run_id": body.run_id, "state": "stopping"})),
    ))
}

async fn index_now(
    state: &AppState, workspace_id: String, root_path: &str, body: IndexBody, identity: IndexIdentity,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let turn = runs::turn(&workspace_id);
    let folder = FolderIndex::open(state, workspace_id, root_path, identity).await?;
    let given = body.paths.is_some();
    // A saved file waits for the files that a background run is writing, so that the newest text is written last.
    let _turn = if given { Some(turn.lock().await) } else { None };
    let found = folder.find(body.paths).await?;
    let stored = folder.stored(body.full || given).await?;
    let indexed = if given {
        let is_gone = |path: &str| found.gone.contains(path);
        let is_gone: Option<&(dyn Fn(&str) -> bool + Send + Sync)> =
            if found.gone.is_empty() { None } else { Some(&is_gone) };
        folder.index(&found.files, &stored, is_gone).await?
    } else {
        let paths: HashSet<&str> = found.files.iter().map(|(path, _)| path.as_str()).collect();
        folder.index(&found.files, &stored, Some(&|path: &str| !paths.contains(path))).await?
    };
    Ok((StatusCode::OK, Json(json!({
        "symbol_count": indexed.symbol_count,
        "files_indexed": indexed.files_indexed,
        "files_unchanged": indexed.files_unchanged,
        "files_failed": indexed.files_failed,
        "files_skipped": found.skipped,
        "files_ingested": indexed.files_ingested,
        "skipped_by_allowlist": found.skipped,
        "root_id": folder.root.root_id,
        "index_run_id": indexed.index_run_id,
    }))))
}

/// The work of a background run. Every portion is complete when it ends, so a stop or an error leaves whole files.
async fn index_in_portions(folder: &FolderIndex, full: bool, run: &Run) -> Result<(), ApiError> {
    let found = folder.find(None).await?;
    run.change(|progress| progress.files_total = Some(found.files.len()));
    let stored = folder.stored(full).await?;
    let turn = runs::turn(&folder.workspace_id);
    for portion in found.files.chunks(BACKGROUND_PORTION_FILES) {
        if run.is_stopping() {
            return Ok(());
        }
        let indexed = {
            let _turn = turn.lock().await;
            folder.index(portion, &stored, None).await?
        };
        run.change(|progress| {
            progress.files_done += portion.len();
            progress.files_unchanged += indexed.files_unchanged;
            progress.files_failed += indexed.files_failed;
            progress.symbol_count += indexed.symbol_count;
        });
    }
    if run.is_stopping() {
        return Ok(());
    }
    // A file that was made and saved since the folder was read is not in the list, but it is there.
    let paths: HashSet<&str> = found.files.iter().map(|(path, _)| path.as_str()).collect();
    let is_gone = |path: &str| !paths.contains(path) && !folder.anchor.join(path).exists();
    let _turn = turn.lock().await;
    folder
        .ingestion
        .persist_code_nav_batch(&folder.ingest_ctx, &folder.root, &new_run_token(), &[], Some(&is_gone))
        .await
        .map_err(ingestion_error)?;
    Ok(())
}

fn new_run_token() -> String {
    format!("KIRUN-{}", uuid::Uuid::now_v7().simple())
}

/// What one pass over files did.
#[derive(Default)]
struct Indexed {
    files_ingested: usize,
    files_indexed: usize,
    files_unchanged: usize,
    files_failed: usize,
    symbol_count: usize,
    index_run_id: Option<String>,
}

/// A folder that is registered as the code root of a workspace.
struct FolderIndex {
    ingestion: IngestionEngine,
    code_index: Arc<CodeIndexEngine>,
    ingest_ctx: IngestionContext,
    code_ctx: CodeIndexContext,
    workspace_id: String,
    anchor: PathBuf,
    root: KnowledgeSourceRoot,
    route_started: Instant,
}

impl FolderIndex {
    async fn open(
        state: &AppState, workspace_id: String, root_path: &str, identity: IndexIdentity,
    ) -> Result<Self, ApiError> {
        let route_started = Instant::now();
        let anchor = PathBuf::from(root_path);

        // One shared pooled handle backs both engines (no reconnect).
        let db = Arc::new(SurrealDatabase::new(state.surreal.clone()));
        let ingestion = IngestionEngine::from_database(db.clone());
        let code_index = Arc::new(CodeIndexEngine::from_database(db));

        let ingest_ctx = identity.ingestion_context();
        let code_ctx = identity.code_index_context();

        // 1) Register the anchor as a project-repo root. `repo_relative_path = ""`
        //    means "the anchor itself is the root dir"; the MT-081 root allowlist is
        //    evaluated fail-closed here (a denied path returns the typed 403).
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "register_root",
            "code_nav_index_stage_started"
        );
        let stage_started = Instant::now();
        let (root, _decision) = ingestion
            .register_root(
                &ingest_ctx,
                RootRegistrationRequest {
                    workspace_id: workspace_id.clone(),
                    display_name: format!("code-nav-index {root_path}"),
                    root_kind: KnowledgeRootKind::ProjectRepo,
                    repo_relative_path: String::new(),
                    // Include-everything FILE allowlist; the walker still skips
                    // .git/node_modules/target and non-code kinds are ignored below.
                    file_allowlist_policy: json!({"include": ["**/*"], "exclude": []}),
                    operator_approved: true,
                },
            )
            .await
            .map_err(ingestion_error)?;
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "register_root",
            stage_elapsed_ms = stage_started.elapsed().as_millis() as u64,
            total_elapsed_ms = route_started.elapsed().as_millis() as u64,
            "code_nav_index_stage_completed"
        );
        Ok(Self {
            ingestion, code_index, ingest_ctx, code_ctx, workspace_id, anchor, root, route_started,
        })
    }

    /// The files of the folder, or those of the given paths. Reading a large folder takes seconds, so it has a thread
    /// of its own.
    async fn find(&self, given: Option<Vec<String>>) -> Result<CodeNavPaths, ApiError> {
        let (root, anchor) = (self.root.clone(), self.anchor.clone());
        tokio::task::spawn_blocking(move || find_code_nav_files(&root, &anchor, given.as_deref()))
            .await
            .map_err(|error| {
                tracing::error!(target: "handshake_core::code_nav_index", %error, "code_nav_index_find_files_ended");
                (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "internal_error"})))
            })?
            .map_err(ingestion_error)
    }

    /// What is stored of the folder. Nothing for a full index, which writes every file.
    async fn stored(&self, full: bool) -> Result<HashMap<String, StoredCodeNavFile>, ApiError> {
        if full {
            return Ok(HashMap::new());
        }
        self.ingestion
            .stored_code_nav_files(&self.root)
            .await
            .map_err(ingestion_error)
    }

    /// Stores and indexes the new and the changed ones of `paths`, in one index run.
    async fn index(
        &self,
        paths: &[(String, PathBuf)],
        stored: &HashMap<String, StoredCodeNavFile>,
        is_gone: Option<&(dyn Fn(&str) -> bool + Send + Sync)>,
    ) -> Result<Indexed, ApiError> {
        let Self {
            ingestion, code_index, ingest_ctx, code_ctx, workspace_id, anchor, root, route_started,
        } = self;
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "prepare_files",
            "code_nav_index_stage_started"
        );
        let stage_started = Instant::now();
        let files = ingestion
            .prepare_code_nav_files(root, paths, &IngestionLimits::default(), stored)
            .await
            .map_err(ingestion_error)?;
        let prepared = &files.prepared;
        let files_ingested = prepared.len();
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "prepare_files",
            files_ingested,
            files_unchanged = files.unchanged,
            stage_elapsed_ms = stage_started.elapsed().as_millis() as u64,
            total_elapsed_ms = route_started.elapsed().as_millis() as u64,
            "code_nav_index_stage_completed"
        );
        let mut indexed = Indexed {
            files_ingested: files_ingested + files.unchanged,
            files_indexed: files.unchanged_code_files,
            files_unchanged: files.unchanged,
            files_failed: files.unreadable,
            symbol_count: files.unchanged_symbols,
            index_run_id: None,
        };
        if prepared.is_empty() && is_gone.is_none() {
            return Ok(indexed);
        }
        let ingestion_run_token = new_run_token();
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "persist_ingestion_batch",
            files_ingested,
            "code_nav_index_stage_started"
        );
        let stage_started = Instant::now();
        let persisted_sources = ingestion
            .persist_code_nav_batch(ingest_ctx, root, &ingestion_run_token, prepared, is_gone)
            .await
            .map_err(ingestion_error)?;
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "persist_ingestion_batch",
            files_persisted = persisted_sources.len(),
            stage_elapsed_ms = stage_started.elapsed().as_millis() as u64,
            total_elapsed_ms = route_started.elapsed().as_millis() as u64,
            "code_nav_index_stage_completed"
        );

        // 3) Start a code-index run and index each ingested CODE/CONFIG source.
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "start_index_run",
            "code_nav_index_stage_started"
        );
        let stage_started = Instant::now();
        let index_run_id = code_index
            .start_run(code_ctx, workspace_id, Some(root.root_id.as_str()))
            .await
            .map_err(|error| code_index_stage_error("start_index_run", error))?;
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "start_index_run",
            index_run_id = %index_run_id,
            stage_elapsed_ms = stage_started.elapsed().as_millis() as u64,
            total_elapsed_ms = route_started.elapsed().as_millis() as u64,
            "code_nav_index_stage_completed"
        );

        code_index.bind_run_sources(&index_run_id, persisted_sources.iter().map(|(id, _)| id.clone()).collect())
            .await.map_err(|error| code_index_stage_error("bind_run_sources", error))?;

        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "persist_code_index_batch",
            index_run_id = %index_run_id,
            files = persisted_sources.len(),
            "code_nav_index_stage_started"
        );
        let stage_started = Instant::now();
        let batch_attempt = code_index
            .try_index_prepared_batch(
                code_ctx,
                workspace_id,
                prepared,
                &persisted_sources,
                &index_run_id,
            )
            .await;
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "persist_code_index_batch",
            index_run_id = %index_run_id,
            stage_elapsed_ms = stage_started.elapsed().as_millis() as u64,
            total_elapsed_ms = route_started.elapsed().as_millis() as u64,
            "code_nav_index_stage_completed"
        );
        let indexed_results = match batch_attempt {
            Err(error) => {
                let mapped = code_index_stage_error("persist_code_index_batch", error);
                if let Err(finish_error) = code_index
                    .finish_run_with_retry(
                        code_ctx,
                        &index_run_id,
                        KnowledgeIndexRunOutcome::Failed {
                            counts: KnowledgeIndexRunCounts::default(),
                            error_capture: json!({
                                "kind": "code_index_batch_failure",
                                "error": format!("{mapped:?}"),
                            }),
                        },
                    )
                    .await
                {
                    tracing::error!(
                        index_run_id = %index_run_id,
                        error = ?finish_error,
                        "code_nav_index_batch_failure_terminalization_failed"
                    );
                }
                return Err(mapped);
            }
            Ok(batch) => {
                // The files the batch leaves out are independent per source. Each
                // operation uses the shared embedded SurrealDB handle, so a small
                // bounded fan-out makes progress without an unbounded query storm.
                let index_engine = code_index.clone();
                let mut results = batch.written.into_iter().map(Ok).collect::<Vec<_>>();
                let per_file_results = stream::iter(batch.per_file)
                    .map(|(source_id, relative_path)| {
                        let index_engine = index_engine.clone();
                        let code_ctx = code_ctx.clone();
                        let workspace_id = workspace_id.clone();
                        let anchor = anchor.clone();
                        let index_run_id = index_run_id.clone();
                        async move {
                            // `read_and_index` re-reads the file under the anchor and runs the
                            // AST/config indexer. A per-file read/parse failure is captured as
                            // a typed failed outcome and does not abort sibling work.
                            read_and_index(
                                &index_engine,
                                &code_ctx,
                                &workspace_id,
                                &source_id,
                                &relative_path,
                                &anchor,
                                Some(index_run_id.as_str()),
                            )
                            .await
                            .map_err(|error| code_index_stage_error("index_code_source", error))
                        }
                    })
                    .buffer_unordered(configured_surreal_operation_concurrency())
                    .collect::<Vec<_>>()
                    .await;
                results.extend(per_file_results);
                results
            }
        };

        // Drain every in-flight file even if one operation failed. This avoids
        // fail-fast cancellation leaving sibling writes half-completed while the
        // index-run row is still `started`.
        let mut indexed_outcomes = Vec::with_capacity(indexed_results.len());
        let mut first_error = None;
        let mut indexing_error_count = 0usize;
        for result in indexed_results {
            match result {
                Ok(outcome) => indexed_outcomes.push(outcome),
                Err(error) => {
                    indexing_error_count += 1;
                    first_error.get_or_insert(error);
                }
            }
        }

        let files_indexed = indexed_outcomes
            .iter()
            .filter(|outcome| !outcome.failed)
            .count();
        let files_failed = indexed_outcomes
            .iter()
            .filter(|outcome| outcome.failed)
            .count();
        let symbol_count = indexed_outcomes
            .iter()
            .map(|outcome| outcome.symbols_indexed)
            .sum::<usize>();

        let counts = KnowledgeIndexRunCounts {
            sources_seen: files_ingested as i32,
            sources_indexed: files_indexed as i32,
            spans_extracted: indexed_outcomes
                .iter()
                .map(|outcome| outcome.symbols_indexed + outcome.doc_passages_indexed)
                .sum::<usize>() as i32,
            entities_detected: indexed_outcomes
                .iter()
                .map(|outcome| outcome.symbols_indexed + outcome.doc_passages_indexed)
                .sum::<usize>() as i32,
            edges_written: indexed_outcomes
                .iter()
                .map(|outcome| outcome.edges_indexed)
                .sum::<usize>() as i32,
            claims_written: 0,
        };
        if let Some(error) = first_error {
            if let Err(finish_error) = code_index
                .finish_run_with_retry(
                    code_ctx,
                    &index_run_id,
                    KnowledgeIndexRunOutcome::Failed {
                        counts,
                        error_capture: json!({
                            "kind": "code_index_file_failure",
                            "files_completed": files_indexed,
                            "files_failed": files_failed + indexing_error_count,
                        }),
                    },
                )
                .await
            {
                return Err(code_index_error(finish_error));
            }
            return Err(error);
        }
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "finish_index_run",
            index_run_id = %index_run_id,
            "code_nav_index_stage_started"
        );
        let stage_started = Instant::now();
        code_index
            .finish_run_with_retry(
                code_ctx,
                &index_run_id,
                KnowledgeIndexRunOutcome::Completed { counts },
            )
            .await
            .map_err(|error| code_index_stage_error("finish_index_run", error))?;
        tracing::info!(
            target: "handshake_core::code_nav_index",
            workspace_id = %workspace_id,
            stage = "finish_index_run",
            index_run_id = %index_run_id,
            stage_elapsed_ms = stage_started.elapsed().as_millis() as u64,
            total_elapsed_ms = route_started.elapsed().as_millis() as u64,
            "code_nav_index_stage_completed"
        );

        indexed.files_indexed += files_indexed;
        indexed.files_failed += files_failed;
        indexed.symbol_count += symbol_count;
        indexed.index_run_id = Some(index_run_id);
        Ok(indexed)
    }
}

#[cfg(test)]
#[path = "code_nav_index_account_tests.rs"]
mod account_tests;
