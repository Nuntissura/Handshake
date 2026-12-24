//! WP-KERNEL-009 RichDocumentCore (MT-145..MT-160): the backend HTTP surface
//! for the RichDocument authority model, wiring the editor to single-store +
//! EventLedger authority (NO mocks, no SQLite).
//!
//! WP-KERNEL-012 MT-136: the HTTP surface is backed by `SurrealDatabase` over
//! Handshake's embedded SurrealDB store. There is no relational fallback.
//!
//! This is the keystone API for the group:
//!   * MT-145 identity + MT-149 save/load: create / load / save a RichDocument
//!     against `knowledge_rich_documents` (build on MT-059 optimistic-concurrency
//!     save), each save leaving a `KNOWLEDGE_RICH_DOCUMENT_SAVED` EventLedger
//!     receipt.
//!   * MT-146/147/148 block tree: load returns the typed block tree (block ids,
//!     Raw/Derived/Display) so the frontend renders stable blocks.
//!   * MT-150 projection export + MT-151 import: render a document to a chosen
//!     projection format, or import a snippet into a new document.
//!   * MT-152/153 embeds: list/repair the typed embed references and the
//!     broken-embed repair queue.
//!   * MT-154/155 search-index + backlinks: extract + persist the document's
//!     backlinks (stable relationship ids) and expose forward/reverse lookups.
//!   * MT-156 history: the append-only revision history + receipts.
//!   * MT-157 batch ops: safe batch rename / move (project/folder) / set owner.
//!   * MT-158 permission boundary: every write/index is gated server-side.
//!
//! Backend-navigation receipt law (spec 2.3.13.11): a read is attributable; a
//! write/promotion leaves a receipt. Every endpoint REQUIRES the identity
//! headers (400 otherwise) — `x-hsk-actor-id`, `x-hsk-kernel-task-run-id`,
//! `x-hsk-session-run-id`, plus optional `x-hsk-actor-kind`,
//! `x-hsk-correlation-id`. The actor-kind drives the MT-158 permission
//! boundary and FAILS CLOSED (adversarial-v2 hardening): a missing
//! `x-hsk-actor-kind` is the least-privileged read-only actor, an unknown
//! token is a 400 — privilege must be explicitly asserted and is validated
//! server-side, never inferred.
//!
//! Conventions mirror `api/knowledge_memory.rs`.

use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use chrono::{DateTime, Utc};
use handshake_storage_support::diagnostics::observe_result;
use serde::Deserialize;
use serde_json::{json, Value};

#[cfg(any(test, feature = "surreal-test-support"))]
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex as StdMutex,
    },
};
#[cfg(any(test, feature = "surreal-test-support"))]
use tokio::sync::Notify;

use crate::kernel::{KernelActor, KernelEventType, NewKernelEvent};
use crate::knowledge_document::backlink::DocumentLinkReferences;
use crate::knowledge_document::block_tree::BlockTree;
use crate::knowledge_document::embed::validate_block_embeds;
use crate::knowledge_document::import::{import_snippet, ImportFormat};
use crate::knowledge_document::permission::{
    DocumentAction, DocumentActorKind, DocumentPermission,
};
use crate::knowledge_document::projection::{render_projection, ProjectionFormat};
use crate::storage::knowledge::*;
use crate::storage::surreal::SurrealDatabase;
use crate::storage::{Database, StorageError};
use crate::AppState;
use handshake_document::diagnostics::{observe_document_phase, DOCUMENT_PHASE_REQUEST_ID};
use handshake_document::operations::{index_document_non_fatal, SaveDocumentBody};

const HSK_HEADER_ACTOR_KIND: &str = "x-hsk-actor-kind";
const HSK_HEADER_ACTOR_ID: &str = "x-hsk-actor-id";
const HSK_HEADER_KERNEL_TASK_RUN_ID: &str = "x-hsk-kernel-task-run-id";
const HSK_HEADER_SESSION_RUN_ID: &str = "x-hsk-session-run-id";
const HSK_HEADER_CORRELATION_ID: &str = "x-hsk-correlation-id";
/// The native-MCP session credential. Same spelling as `api::stage`'s private constant — that module
/// owns the validation, this module only decides whether to present the headers to it.

/// WP-KERNEL-012 MT-120: the SERVER-WRITTEN field in a `KNOWLEDGE_RICH_DOCUMENT_SAVED` receipt payload
/// naming the authenticated native principal that minted the receipt.
///
/// It exists because the ledger `actor_id` column is the CLIENT-declared per-agent attribution (two
/// swarm agents saving the same document must remain individually attributable), while the Flight
/// Recorder derives its own process principal from `stage::capture_context`. Those are deliberately
/// different values, so receipt ownership needs its own server-written anchor: this field. It is
/// written ONLY from an authenticated session and is never accepted from the request body.
pub use handshake_document::operations::SAVE_RECEIPT_MINTED_BY_PRINCIPAL_FIELD;

/// The actor-id namespace `stage::capture_context` mints (`handshake-native:{pid}:{fingerprint}`).
/// A client may not declare an id in this namespace unless it authenticated AS that exact principal.
const RESERVED_NATIVE_PRINCIPAL_PREFIX: &str = "handshake-native:";

#[cfg(any(test, feature = "surreal-test-support"))]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum KnowledgeDocumentTestPausePoint {
    SaveBeforeMutation,
    DeleteBeforeMutation,
    BacklinkRebuildBeforeMutation,
}

#[cfg(any(test, feature = "surreal-test-support"))]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum KnowledgeDocumentPostCommitFailpoint {
    Receipt,
    Backlinks,
    Embeds,
}

#[cfg(any(test, feature = "surreal-test-support"))]
struct KnowledgeDocumentPauseState {
    entered: AtomicBool,
    released: AtomicBool,
    changed: Notify,
}

#[cfg(any(test, feature = "surreal-test-support"))]
type KnowledgeDocumentPauseKey = (String, KnowledgeDocumentTestPausePoint);

#[cfg(any(test, feature = "surreal-test-support"))]
static KNOWLEDGE_DOCUMENT_TEST_PAUSES: LazyLock<
    StdMutex<HashMap<KnowledgeDocumentPauseKey, Arc<KnowledgeDocumentPauseState>>>,
> = LazyLock::new(|| StdMutex::new(HashMap::new()));

#[cfg(any(test, feature = "surreal-test-support"))]
static KNOWLEDGE_DOCUMENT_POST_COMMIT_FAILPOINTS: LazyLock<
    StdMutex<HashSet<(String, KnowledgeDocumentPostCommitFailpoint)>>,
> = LazyLock::new(|| StdMutex::new(HashSet::new()));

#[cfg(any(test, feature = "surreal-test-support"))]
pub fn test_arm_document_pause(rich_document_id: &str, point: KnowledgeDocumentTestPausePoint) {
    KNOWLEDGE_DOCUMENT_TEST_PAUSES
        .lock()
        .expect("knowledge document pause registry poisoned")
        .insert(
            (rich_document_id.to_owned(), point),
            Arc::new(KnowledgeDocumentPauseState {
                entered: AtomicBool::new(false),
                released: AtomicBool::new(false),
                changed: Notify::new(),
            }),
        );
}

#[cfg(any(test, feature = "surreal-test-support"))]
pub async fn test_wait_for_document_pause(
    rich_document_id: &str,
    point: KnowledgeDocumentTestPausePoint,
) {
    let state = KNOWLEDGE_DOCUMENT_TEST_PAUSES
        .lock()
        .expect("knowledge document pause registry poisoned")
        .get(&(rich_document_id.to_owned(), point))
        .cloned()
        .expect("knowledge document pause was not armed");
    loop {
        let changed = state.changed.notified();
        if state.entered.load(Ordering::Acquire) {
            return;
        }
        changed.await;
    }
}

#[cfg(any(test, feature = "surreal-test-support"))]
pub fn test_release_document_pause(rich_document_id: &str, point: KnowledgeDocumentTestPausePoint) {
    if let Some(state) = KNOWLEDGE_DOCUMENT_TEST_PAUSES
        .lock()
        .expect("knowledge document pause registry poisoned")
        .get(&(rich_document_id.to_owned(), point))
        .cloned()
    {
        state.released.store(true, Ordering::Release);
        state.changed.notify_waiters();
    }
}

#[cfg(any(test, feature = "surreal-test-support"))]
pub fn test_arm_document_post_commit_failpoint(
    rich_document_id: &str,
    point: KnowledgeDocumentPostCommitFailpoint,
) {
    KNOWLEDGE_DOCUMENT_POST_COMMIT_FAILPOINTS
        .lock()
        .expect("knowledge document failpoint registry poisoned")
        .insert((rich_document_id.to_owned(), point));
}

#[cfg(any(test, feature = "surreal-test-support"))]
async fn pause_document_test_point(rich_document_id: &str, point: KnowledgeDocumentTestPausePoint) {
    let key = (rich_document_id.to_owned(), point);
    let state = KNOWLEDGE_DOCUMENT_TEST_PAUSES
        .lock()
        .expect("knowledge document pause registry poisoned")
        .get(&key)
        .cloned();
    let Some(state) = state else {
        return;
    };
    state.entered.store(true, Ordering::Release);
    state.changed.notify_waiters();
    loop {
        let changed = state.changed.notified();
        if state.released.load(Ordering::Acquire) {
            break;
        }
        changed.await;
    }
    KNOWLEDGE_DOCUMENT_TEST_PAUSES
        .lock()
        .expect("knowledge document pause registry poisoned")
        .remove(&key);
}

#[cfg(any(test, feature = "surreal-test-support"))]
fn take_document_post_commit_failpoint(
    rich_document_id: &str,
    point: KnowledgeDocumentPostCommitFailpoint,
) -> bool {
    KNOWLEDGE_DOCUMENT_POST_COMMIT_FAILPOINTS
        .lock()
        .expect("knowledge document failpoint registry poisoned")
        .remove(&(rich_document_id.to_owned(), point))
}

/// Whether the next receipt of the document must fail. The receipt step itself takes the failpoint.
fn document_receipt_failure_armed(rich_document_id: &str) -> bool {
    #[cfg(any(test, feature = "surreal-test-support"))]
    {
        KNOWLEDGE_DOCUMENT_POST_COMMIT_FAILPOINTS
            .lock()
            .expect("knowledge document failpoint registry poisoned")
            .contains(&(
                rich_document_id.to_owned(),
                KnowledgeDocumentPostCommitFailpoint::Receipt,
            ))
    }
    #[cfg(not(any(test, feature = "surreal-test-support")))]
    {
        let _ = rich_document_id;
        false
    }
}

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route(
            "/knowledge/documents",
            get(list_documents).post(create_document),
        )
        .route("/knowledge/documents/import", post(import_document))
        .route(
            "/knowledge/documents/:document_id",
            get(load_document).delete(delete_document),
        )
        .route(
            "/knowledge/documents/:document_id/draft",
            get(load_document_draft)
                .put(upsert_document_draft)
                .delete(clear_document_draft),
        )
        .route("/knowledge/documents/:document_id/save", put(save_document))
        .route("/knowledge/documents/:document_id/blocks", get(load_blocks))
        .route(
            "/knowledge/documents/:document_id/history",
            get(load_history),
        )
        .route(
            "/knowledge/documents/:document_id/history/:doc_version",
            get(load_history_version),
        )
        .route(
            "/knowledge/documents/:document_id/projection",
            get(export_projection),
        )
        .route("/knowledge/documents/:document_id/embeds", get(list_embeds))
        .route(
            "/knowledge/documents/:document_id/embeds/broken",
            get(list_broken_embeds),
        )
        .route(
            "/knowledge/documents/embeds/:embed_id/repair",
            post(repair_embed),
        )
        .route(
            "/knowledge/documents/:document_id/backlinks",
            get(list_backlinks).post(rebuild_backlinks),
        )
        .route(
            "/knowledge/documents/:document_id/rename",
            post(rename_document),
        )
        .route(
            "/knowledge/documents/:document_id/move",
            post(move_document),
        )
        .route("/knowledge/documents/batch", post(batch_documents))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            document_authority,
        ))
        .with_state(state)
}

tokio::task_local! {
    static DOCUMENT_AUTHORITY: crate::api::authority::AuthorizedResourceContext;
    static DOCUMENT_STATE: AppState;
    /// The rights of each document of a batch. A refused document is absent; `None` says that the
    /// store failed while its rights were checked.
    static DOCUMENT_BATCH_AUTHORITIES: std::collections::BTreeMap<String, Option<crate::api::authority::AuthorizedResourceContext>>;
}

async fn document_authority(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let phase =
        if request.method() == Method::POST && request.uri().path() == "/knowledge/documents" {
            "create_request"
        } else if request.method() == Method::PUT
            && request.uri().path().starts_with("/knowledge/documents/")
            && request.uri().path().ends_with("/save")
        {
            "save_request"
        } else {
            return document_authority_inner(State(state), request, next).await;
        };
    DOCUMENT_PHASE_REQUEST_ID
        .scope(
            uuid::Uuid::now_v7(),
            observe_document_phase(
                phase,
                document_authority_inner(State(state), request, next),
                |response| !response.status().is_success(),
            ),
        )
        .await
}

/// The workspace of an authorized document.
async fn document_workspace(
    state: &AppState,
    authority: &crate::api::authority::AuthorizedResourceContext,
) -> Result<String, ApiError> {
    match state
        .surreal
        .authorized_document_workspace(
            &authority.resource_id,
            &authority.account_id,
            &authority.access_space_id,
        )
        .await
    {
        Ok(Some(workspace)) => Ok(workspace),
        Ok(None) => Err(crate::api::authority::constant_denial()),
        Err(error) => Err(crate::api::authority::store_refusal_or_fault(
            "documents.workspace",
            &error,
        )),
    }
}

/// The rights of one batch item, bound to the workspace of its document.
async fn batch_item_authority(
    state: &AppState,
    headers: &HeaderMap,
    document: &str,
) -> Result<crate::api::authority::AuthorizedResourceContext, ApiError> {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    let mut item = crate::api::authority::authorize_request_or_fault(
        "documents.batch_rights",
        state,
        headers,
        "fs.write",
        ResourceKind::RichDocument,
        document,
        ResourceAction::Update,
    )
    .await?;
    let workspace = document_workspace(state, &item).await?;
    item.record_user_scope.workspace_id = Some(workspace);
    Ok(item)
}

async fn document_authority_inner(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    let denial = || crate::api::authority::constant_denial().into_response();
    let path = request
        .uri()
        .path()
        .trim_start_matches("/knowledge/documents")
        .to_owned();
    let read = request.method() == Method::GET;
    let (kind, external, action) = if path == "/batch" {
        let (parts, body) = request.into_parts();
        let batch = match axum::body::to_bytes(body, 8 * 1024 * 1024).await {
            Ok(bytes) => match serde_json::from_slice::<BatchBody>(&bytes) {
                Ok(batch) => batch_size_problem(&batch).map_or(Ok((bytes, batch)), Err),
                Err(error) => Err(format!("batch body is not valid: {error}")),
            },
            Err(_) => Err(BODY_NOT_READ.to_owned()),
        };
        let (bytes, batch) = match batch {
            Ok(batch) => batch,
            Err(detail) => {
                return crate::api::authority::bad_input_after_login(&state, &parts.headers, detail)
                    .await
                    .into_response()
            }
        };
        request = Request::from_parts(parts, axum::body::Body::from(bytes));
        let mut authorities = std::collections::BTreeMap::new();
        for operation in &batch.operations {
            let document = operation.document_id();
            if authorities.contains_key(document) {
                continue;
            }
            match batch_item_authority(&state, request.headers(), document).await {
                Ok(item) => {
                    authorities.insert(document.to_owned(), Some(item));
                }
                Err((status, _)) if status.is_server_error() => {
                    authorities.insert(document.to_owned(), None);
                }
                Err(_) => {}
            }
        }
        // Do not distinguish missing resources from inaccessible ones. A wholly
        // unauthorized request retains the constant denial; mixed batches report
        // unavailable items without ever executing them under another item's scope.
        let Some(authority) = authorities.values().flatten().next().cloned() else {
            if authorities.is_empty() {
                return denial();
            }
            // Nothing can be done and the store failed for at least one document.
            return crate::api::authority::internal_error().into_response();
        };
        let scope = authority.record_user_scope.clone();
        return DOCUMENT_BATCH_AUTHORITIES
            .scope(
                authorities,
                DOCUMENT_STATE.scope(
                    state.clone(),
                    DOCUMENT_AUTHORITY.scope(
                        authority,
                        state
                            .surreal
                            .with_record_user_scope(scope, next.run(request)),
                    ),
                ),
            )
            .await;
    } else if path.starts_with("/embeds/") {
        if crate::api::authority::authenticated_session(&state, request.headers())
            .await
            .is_err()
        {
            return denial();
        }
        let embed = path
            .trim_start_matches("/embeds/")
            .split('/')
            .next()
            .unwrap_or("");
        let document = match state.surreal.document_for_embed(embed).await {
            Ok(Some(document)) => document,
            Ok(None) => return denial(),
            Err(error) => {
                return crate::api::authority::store_refusal_or_fault("documents.embed", &error)
                    .into_response()
            }
        };
        (ResourceKind::RichDocument, document, ResourceAction::Update)
    } else if path.is_empty() || path == "/import" {
        let workspace = if read {
            match Query::<ListDocumentsParams>::try_from_uri(request.uri()) {
                Ok(Query(params)) => Ok(params.workspace_id),
                Err(error) => Err(error.body_text()),
            }
        } else {
            let (parts, body) = request.into_parts();
            let bytes = match observe_document_phase(
                "create_body",
                axum::body::to_bytes(body, 8 * 1024 * 1024),
                Result::is_err,
            )
            .await
            {
                Ok(bytes) => bytes,
                Err(_) => {
                    return crate::api::authority::bad_input_after_login(
                        &state,
                        &parts.headers,
                        BODY_NOT_READ.to_owned(),
                    )
                    .await
                    .into_response()
                }
            };
            let workspace = match serde_json::from_slice::<Value>(&bytes) {
                Ok(body) => Ok(body
                    .get("workspace_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()),
                Err(error) => Err(format!("request body is not valid JSON: {error}")),
            };
            request = Request::from_parts(parts, axum::body::Body::from(bytes));
            workspace
        };
        let workspace = match workspace {
            Ok(workspace) if !workspace.trim().is_empty() => workspace,
            wrong => {
                let detail = wrong
                    .err()
                    .unwrap_or_else(|| "workspace_id is required".to_owned());
                return crate::api::authority::bad_input_after_login(
                    &state,
                    request.headers(),
                    detail,
                )
                .await
                .into_response();
            }
        };
        (
            ResourceKind::Workspace,
            workspace,
            if read {
                ResourceAction::Read
            } else {
                ResourceAction::Create
            },
        )
    } else {
        let document = path.trim_start_matches('/').split('/').next().unwrap_or("");
        if matches!(document, "batch" | "embeds" | "") {
            return denial();
        }
        (
            ResourceKind::RichDocument,
            document.to_owned(),
            if read {
                ResourceAction::Read
            } else if request.method() == Method::DELETE
                && !path.trim_start_matches('/').contains('/')
            {
                ResourceAction::Delete
            } else {
                ResourceAction::Update
            },
        )
    };
    let is_document = kind == ResourceKind::RichDocument;
    let mut authority = match observe_document_phase(
        "middleware_authorize",
        crate::api::authority::authorize_request_or_fault(
            "documents.rights",
            &state,
            request.headers(),
            if read { "fs.read" } else { "fs.write" },
            kind,
            &external,
            action,
        ),
        Result::is_err,
    )
    .await
    {
        Ok(authority) => authority,
        Err(error) => return error.into_response(),
    };
    if is_document {
        authority.record_user_scope.workspace_id = match observe_document_phase(
            "middleware_workspace_lookup",
            document_workspace(&state, &authority),
            Result::is_err,
        )
        .await
        {
            Ok(workspace) => Some(workspace),
            Err(error) => return error.into_response(),
        };
    }
    let scope = authority.record_user_scope.clone();
    DOCUMENT_STATE
        .scope(
            state.clone(),
            DOCUMENT_AUTHORITY.scope(
                authority,
                state
                    .surreal
                    .with_record_user_scope(scope, next.run(request)),
            ),
        )
        .await
}

type ApiError = (StatusCode, Json<Value>);

fn db_for(state: &AppState) -> SurrealDatabase {
    SurrealDatabase::new(state.surreal.clone())
}

fn scoped_profile_can_read_fs() -> bool {
    DOCUMENT_AUTHORITY
        .try_with(|authority| {
            DOCUMENT_STATE
                .try_with(|state| {
                    state
                        .capability_registry
                        .profile_can(&authority.capability_profile_id, "fs.read")
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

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

fn canonical_rich_document_crdt_document_id(rich_document_id: &str) -> String {
    rich_document_id
        .strip_prefix("KRD-")
        .map(|suffix| format!("KCRDT-{suffix}"))
        .unwrap_or_else(|| format!("KCRDT-{rich_document_id}"))
}

async fn validated_save_crdt_document_id(
    db: &dyn KnowledgeStore,
    rich_document_id: &str,
    requested_crdt_document_id: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let Some(requested) = requested_crdt_document_id.map(str::trim) else {
        return Ok(None);
    };
    if requested.is_empty() {
        return Err(bad_request(
            "crdt_document_id must be non-empty when supplied",
        ));
    }

    let document = db
        .get_knowledge_rich_document(rich_document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let allowed = document
        .crdt_document_id
        .unwrap_or_else(|| canonical_rich_document_crdt_document_id(rich_document_id));
    if requested != allowed {
        return Err(bad_request(format!(
            "crdt_document_id '{requested}' does not belong to rich document '{rich_document_id}'"
        )));
    }

    Ok(Some(requested.to_string()))
}

fn not_found(detail: impl Into<String>) -> ApiError {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": "not_found", "detail": detail.into()})),
    )
}

fn forbidden(reason: impl Into<String>) -> ApiError {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": "forbidden", "reason": reason.into()})),
    )
}

fn conflict(detail: impl Into<String>) -> ApiError {
    (
        StatusCode::CONFLICT,
        Json(json!({"error": "conflict", "detail": detail.into()})),
    )
}

fn storage_error(err: StorageError) -> ApiError {
    match err {
        StorageError::Guard("HSK-403-PROTECTED-RESOURCE") => {
            crate::api::authority::constant_denial()
        }
        StorageError::NotFound(what) => not_found(what),
        StorageError::Validation(detail) => bad_request(detail),
        StorageError::Conflict(detail) | StorageError::ConflictDetails { code: detail, .. } => {
            conflict(detail)
        }
        other => {
            tracing::error!(
                target: "handshake_core::knowledge_documents_api",
                error = %other,
                "rich_document_api_internal_error"
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "internal_error"})),
            )
        }
    }
}

/// The backend-navigation identity required on every document request.
struct DocContext {
    actor: KernelActor,
    actor_kind: DocumentActorKind,
    kernel_task_run_id: String,
    session_run_id: String,
    correlation_id: Option<String>,
    /// WP-KERNEL-012 MT-120: the SERVER-DERIVED native principal when the caller presented a valid
    /// `x-hsk-session-token`, otherwise `None`. It never replaces `actor` (per-agent attribution),
    /// it is an ADDITIONAL server-written anchor consumed only by the save receipt.
    minted_by_principal: Option<String>,
}

/// Identity comes from the authenticated ResourceBroker scope, never the channel or attribution headers.
fn authenticated_native_principal(_headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    DOCUMENT_AUTHORITY
        .try_with(|authority| Some(authority.principal_id.clone()))
        .map_err(|_| crate::api::authority::constant_denial())
}

fn doc_context(headers: &HeaderMap) -> Result<DocContext, ApiError> {
    // Resolve the credential FIRST: a presented-but-invalid token must fail closed regardless of
    // which other headers are missing, so a broken credential can never be laundered into a 400.
    let minted_by_principal = authenticated_native_principal(headers)?;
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
    // WP-KERNEL-012 MT-120 RESERVED-NAMESPACE GUARD (every document route, not just save): the
    // `handshake-native:` namespace belongs to `stage::capture_context`. A caller may only declare an
    // id inside it when it authenticated as EXACTLY that principal. Without this an unauthenticated
    // request forges the derived principal with a single header.
    if actor_id.starts_with(RESERVED_NATIVE_PRINCIPAL_PREFIX)
        && minted_by_principal.as_deref() != Some(actor_id.as_str())
    {
        return Err(crate::api::authority::constant_denial());
    }
    // MT-158 hardening (adversarial-v2): the actor kind is a free client
    // string, so it is validated STRICTLY server-side and privilege is never
    // inferred. A missing header is the LEAST-privileged kind (read-only),
    // never `system`; an unknown token is a 400, never a coercion.
    let actor_kind = match header_str(headers, HSK_HEADER_ACTOR_KIND) {
        None => DocumentActorKind::least_privileged(),
        Some(value) => DocumentActorKind::from_wire(value)
            .ok_or_else(|| bad_request(format!("unknown {HSK_HEADER_ACTOR_KIND} '{value}'")))?,
    };
    // Map the document actor-kind to the KernelActor used for receipts. The
    // binding is SERVER-derived from the validated kind — a caller can never
    // pick an arbitrary KernelActor.
    let actor = match actor_kind {
        DocumentActorKind::Operator => KernelActor::Operator(actor_id),
        DocumentActorKind::System => KernelActor::System(actor_id),
        DocumentActorKind::Validator => KernelActor::ValidationRunner(actor_id),
        // Unauthenticated callers attribute as the least-trusted adapter
        // bucket; they can never reach a receipt-recording path because every
        // write/index action is denied for them (permission.rs MT-158 matrix).
        DocumentActorKind::LocalModel
        | DocumentActorKind::CloudModel
        | DocumentActorKind::Unauthenticated => KernelActor::ModelAdapter(actor_id),
    };
    Ok(DocContext {
        actor,
        actor_kind,
        kernel_task_run_id,
        session_run_id,
        correlation_id: header_str(headers, HSK_HEADER_CORRELATION_ID).map(ToOwned::to_owned),
        minted_by_principal,
    })
}

impl DocContext {
    /// Enforce the MT-158 permission boundary; returns a 403 on denial.
    fn require(&self, action: DocumentAction) -> Result<(), ApiError> {
        let decision = DocumentPermission::decide(self.actor_kind, action);
        if decision.allowed {
            Ok(())
        } else {
            Err(forbidden(decision.reason))
        }
    }
}

/// Render an ApiError into a short diagnostic string for the non-fatal
/// post-commit recording path (MT-149).
fn api_error_detail(err: &ApiError) -> String {
    format!("{} {}", err.0.as_u16(), err.1 .0)
}

/// Append a receipt for a write that has ALREADY committed (adversarial-v2
/// MT-149): a receipt failure must never turn a committed write into an error
/// response — it is recorded in the response (and the log) instead.
async fn record_receipt_non_fatal(
    db: &dyn Database,
    ctx: &DocContext,
    event_type: KernelEventType,
    rich_document_id: &str,
    payload: Value,
) -> (Option<String>, Option<String>) {
    #[cfg(any(test, feature = "surreal-test-support"))]
    if take_document_post_commit_failpoint(
        rich_document_id,
        KnowledgeDocumentPostCommitFailpoint::Receipt,
    ) {
        return (
            None,
            Some("MT-141 injected post-commit receipt failure".to_owned()),
        );
    }
    match record_receipt(db, ctx, event_type, rich_document_id, payload).await {
        Ok(event_id) => (Some(event_id), None),
        Err(err) => {
            let detail = api_error_detail(&err);
            tracing::error!(
                target: "handshake_core::knowledge_documents_api",
                rich_document_id,
                error = %detail,
                "rich_document_receipt_failed_post_commit"
            );
            (None, Some(detail))
        }
    }
}

/// Index a RichDocument into the Project Knowledge Index (adversarial-v2
/// MT-154): the document becomes a first-class knowledge SOURCE (kind
/// `rich_document`, content-hash tracked — a changed document marks its
/// source STALE for the indexing pipeline, exactly like file sources) and a
/// first-class ENTITY (kind `rich_document`, key = the document id, display
/// name = the title) anchored on that source. Links + tags are already
/// indexed as backlink edges (MT-155) and embeds in the typed side table
/// (MT-152); this closes the title/blocks half: the title is queryable
/// through the entity surface and the blocks' bytes are the source's
/// content-hash-tracked indexing unit.
/// Map validated content embeds (MT-152) to side-table upserts.
async fn record_receipt(
    db: &dyn Database,
    ctx: &DocContext,
    event_type: KernelEventType,
    rich_document_id: &str,
    payload: Value,
) -> Result<String, ApiError> {
    let event = build_receipt_event(ctx, event_type, rich_document_id, payload)?;
    let state = DOCUMENT_STATE
        .try_with(Clone::clone)
        .map_err(|_| crate::api::authority::constant_denial())?;
    let mut scope = DOCUMENT_AUTHORITY
        .try_with(|authority| authority.record_user_scope.clone())
        .map_err(|_| crate::api::authority::constant_denial())?;
    use crate::storage::surreal::resource_authority::{
        AuthorizationRequest, ResourceAction, ResourceKind,
    };
    let decision = observe_result(
        "receipt_authorize",
        state
            .surreal
            .authorize_protected_resource(AuthorizationRequest {
                session_token: scope.session_token.clone(),
                channel_binding_hash: scope.channel_binding_hash.clone(),
                capability_id: "fs.write".into(),
                resource_kind: ResourceKind::RichDocument,
                external_resource_id: rich_document_id.to_owned(),
                action: ResourceAction::Update,
            }),
    )
    .await
    .map_err(|_| crate::api::authority::constant_denial())?;
    scope.resource_id = decision.resource_id;
    scope.action = ResourceAction::Update;
    scope.capability_id = "fs.write".into();
    let stored = observe_result(
        "receipt_append",
        state
            .surreal
            .with_record_user_scope(scope, db.append_kernel_event(event)),
    )
    .await
    .map_err(storage_error)?;
    Ok(stored.event_id)
}

fn build_receipt_event(
    ctx: &DocContext,
    event_type: KernelEventType,
    rich_document_id: &str,
    mut payload: Value,
) -> Result<NewKernelEvent, ApiError> {
    let authority = DOCUMENT_AUTHORITY
        .try_with(Clone::clone)
        .map_err(|_| crate::api::authority::constant_denial())?;
    let fields = payload
        .as_object_mut()
        .ok_or_else(crate::api::authority::constant_denial)?;
    fields.insert(
        "workspace_id".into(),
        json!(authority.record_user_scope.workspace_id),
    );
    fields.insert("minted_by_principal".into(), json!(authority.principal_id));
    fields.insert("declared_actor_id".into(), json!(actor_id_of(&ctx.actor)));
    let mut builder = NewKernelEvent::builder(
        ctx.kernel_task_run_id.clone(),
        authority.session_id,
        event_type,
        KernelActor::Operator(authority.actor_id),
    )
    .aggregate("knowledge_rich_document", rich_document_id.to_string())
    .source_component("knowledge_documents_api")
    .payload(payload);
    if let Some(correlation_id) = &ctx.correlation_id {
        builder = builder.correlation_id(correlation_id.clone());
    }
    builder.build().map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "receipt_build_failed", "detail": err.to_string()})),
        )
    })
}

/// Parse + serialize a document into the typed block-tree view used by load and
/// blocks endpoints (MT-146/147/148). A schema mismatch is surfaced, not
/// silently coerced (spec 7.1.1.8).
fn block_tree_view(
    rich_document_id: &str,
    schema_version: &str,
    content_json: &Value,
) -> Result<Value, ApiError> {
    let tree = BlockTree::from_document_json(rich_document_id, schema_version, content_json)
        .map_err(|err| bad_request(format!("document block tree is malformed: {err}")))?;
    Ok(json!({
        "schema_version": schema_version,
        "schema_matches": tree.schema_matches(),
        "block_ids": tree.block_ids(),
        "blocks": tree.blocks,
    }))
}

// ---------------------------------------------------------------------------
// Request bodies.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct CreateDocumentBody {
    workspace_id: String,
    title: String,
    /// Wikilink create-note semantic: serialize concurrent callers at store authority and return
    /// the single existing title match instead of creating another document.
    #[serde(default)]
    create_if_title_absent: bool,
    /// ProseMirror doc node JSON. Defaults to an empty doc.
    #[serde(default)]
    content_json: Option<Value>,
    #[serde(default)]
    schema_version: Option<String>,
    #[serde(default)]
    project_ref: Option<String>,
    #[serde(default)]
    folder_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UpsertDocumentDraftBody {
    base_doc_version: i64,
    base_content_sha256: String,
    content_json: Value,
}

#[derive(Debug, Deserialize)]
struct ImportDocumentBody {
    workspace_id: String,
    title: String,
    format: String,
    snippet: String,
}

#[derive(Debug, Deserialize)]
struct ProjectionParams {
    format: String,
}

/// Pagination for the history list (adversarial-v2 MT-156). Defaults bound the
/// response even when the caller passes nothing.
#[derive(Debug, Deserialize)]
struct HistoryParams {
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ListDocumentsParams {
    workspace_id: String,
    #[serde(default)]
    project_ref: Option<String>,
    #[serde(default)]
    folder_ref: Option<String>,
}

/// History pagination bounds (MT-156): a caller can never request an
/// unbounded page.
const HISTORY_DEFAULT_LIMIT: i64 = 50;
const HISTORY_MAX_LIMIT: i64 = 200;

#[derive(Debug, Deserialize)]
struct RepairEmbedBody {
    /// `relink` | `reresolve` | `remove` (intent), recorded in the receipt; the
    /// repair-state transition itself is broken<->ok.
    #[serde(default)]
    action: Option<String>,
    /// When provided, marks the embed broken with this reason; when absent,
    /// repairs it back to ok.
    #[serde(default)]
    broken_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RenameBody {
    title: String,
    /// Optimistic-concurrency token captured when the title was presented to the operator.
    /// Omitting it preserves the batch/API compatibility path; interactive explorer rename always sends it.
    #[serde(default)]
    expected_updated_at: Option<DateTime<Utc>>,
}

/// Move body with absent-vs-null semantics (adversarial-v2 MT-157): an ABSENT
/// field leaves that membership unchanged; an explicit `null` clears it; a
/// string sets it. Before this hardening an empty body silently cleared BOTH
/// memberships.
#[derive(Debug, Deserialize)]
struct MoveBody {
    #[serde(default, deserialize_with = "double_option")]
    project_ref: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    folder_ref: Option<Option<String>>,
}

/// Deserialize a present-but-possibly-null field into `Some(Option<T>)`,
/// leaving an absent field as `None` (the serde double-Option idiom).
fn double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

/// One operation in a batch request (MT-157): rename / move /
/// set_authority_label, applied per-document with per-item receipts and
/// partial-failure reporting.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum BatchOperation {
    Rename {
        document_id: String,
        title: String,
    },
    Move {
        document_id: String,
        #[serde(default, deserialize_with = "double_option")]
        project_ref: Option<Option<String>>,
        #[serde(default, deserialize_with = "double_option")]
        folder_ref: Option<Option<String>>,
    },
    SetAuthorityLabel {
        document_id: String,
        authority_label: String,
    },
}

impl BatchOperation {
    fn document_id(&self) -> &str {
        match self {
            Self::Rename { document_id, .. }
            | Self::Move { document_id, .. }
            | Self::SetAuthorityLabel { document_id, .. } => document_id,
        }
    }

    fn op_name(&self) -> &'static str {
        match self {
            Self::Rename { .. } => "rename",
            Self::Move { .. } => "move",
            Self::SetAuthorityLabel { .. } => "set_authority_label",
        }
    }
}

#[derive(Debug, Deserialize)]
struct BatchBody {
    operations: Vec<BatchOperation>,
}

/// Bound on one batch request (MT-157): keeps a batch a bounded, reviewable
/// unit instead of an unbounded sweep.
const BATCH_MAX_OPERATIONS: usize = 100;

const BODY_NOT_READ: &str = "request body could not be read or is larger than 8 MiB";

fn batch_size_problem(batch: &BatchBody) -> Option<String> {
    if batch.operations.is_empty() {
        Some("batch requires at least one operation".to_owned())
    } else if batch.operations.len() > BATCH_MAX_OPERATIONS {
        Some(format!(
            "batch is limited to {BATCH_MAX_OPERATIONS} operations per request"
        ))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Handlers.
// ---------------------------------------------------------------------------

/// GET /knowledge/documents — enumerate the live RichDocument authority rows for one workspace.
/// This is the explorer's identity source: ids and optimistic tokens come from the same rows the
/// rename endpoint mutates, never from the legacy `documents` table.
async fn list_documents(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ListDocumentsParams>,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    if params.workspace_id.trim().is_empty() {
        return Err(bad_request("workspace_id query parameter is required"));
    }
    let db = db_for(&state);
    let documents = db
        .list_knowledge_rich_documents(
            &params.workspace_id,
            params.project_ref.as_deref(),
            params.folder_ref.as_deref(),
        )
        .await
        .map_err(storage_error)?;
    let summaries: Vec<Value> = documents
        .into_iter()
        .map(|document| {
            json!({
                "rich_document_id": document.rich_document_id,
                "title": document.title,
                "updated_at": document.updated_at,
            })
        })
        .collect();
    Ok(Json(json!(summaries)))
}

/// POST /knowledge/documents — create a RichDocument (MT-145/149).
async fn create_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateDocumentBody>,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);

    let schema_version = body.schema_version.unwrap_or_else(|| {
        crate::knowledge_document::block_tree::DOCUMENT_SCHEMA_VERSION.to_string()
    });
    let content_json = body
        .content_json
        .unwrap_or_else(|| json!({"type": "doc", "content": []}));

    // MT-146/152 (adversarial-v2): the created content must be a valid block
    // tree AND every embed block must satisfy the typed EmbedTarget law BEFORE
    // anything commits — the same law that guards the side table governs the
    // authority content itself (no javascript:/data:/absolute-path targets).
    let tree = BlockTree::from_document_json("KRD-pending", &schema_version, &content_json)
        .map_err(|err| bad_request(format!("document block tree is malformed: {err}")))?;
    validate_block_embeds(&tree).map_err(|(block_id, err)| {
        bad_request(format!("embed block `{block_id}` target rejected: {err}"))
    })?;

    let new_document = NewKnowledgeRichDocument {
        workspace_id: body.workspace_id,
        document_id: None,
        title: body.title,
        schema_version,
        content_json,
        crdt_document_id: None,
        crdt_snapshot_id: None,
        promotion_receipt_event_id: None,
        project_ref: body.project_ref,
        folder_ref: body.folder_ref,
        authority_label: Some("promoted".to_string()),
        owner_actor_kind: Some(ctx.actor_kind.as_str().to_string()),
        owner_actor_id: Some(actor_id_of(&ctx.actor)),
    };
    let created = handshake_document::operations::create_document(
        &db,
        &OperationHost {
            state: &state,
            ctx: &ctx,
        },
        new_document,
        body.create_if_title_absent,
    )
    .await
    .map_err(storage_error)?;
    connect_document_tags(&state, &headers, &created["document"]).await;
    Ok(Json(created))
}

/// Connects a stored document with the tag hubs of its tags. This never fails the write that is already committed.
async fn connect_document_tags(state: &AppState, headers: &HeaderMap, document: &Value) {
    if let (Some(workspace_id), Some(block_id)) = (
        document["workspace_id"].as_str(),
        document["block_id"].as_str(),
    ) {
        Box::pin(crate::api::loom::connect_content_tags(
            state,
            headers,
            workspace_id,
            block_id,
            &document["content_json"],
        ))
        .await;
    }
}

/// GET /knowledge/documents/:document_id — load a RichDocument + block tree
/// (MT-149 load, MT-146/147/148 tree).
async fn load_document(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    let db = db_for(&state);

    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let code_nodes = db
        .list_knowledge_editor_code_nodes(&document_id)
        .await
        .map_err(storage_error)?;
    let tree = block_tree_view(
        &document.rich_document_id,
        &document.schema_version,
        &document.content_json,
    )?;

    Ok(Json(json!({
        "document": document,
        "tree": tree,
        "code_nodes": code_nodes,
    })))
}

/// DELETE /knowledge/documents/:document_id — SOFT delete (tombstone).
///
/// Preserves EventLedger lineage: the authority row is marked deleted (never
/// dropped), the delete is recorded as a `KNOWLEDGE_RICH_DOCUMENT_DELETED`
/// EventLedger receipt (who/when/why is auditable), and the document's knowledge
/// SOURCE is marked stale so retrieval stops treating the deleted document's
/// blocks as fresh authority. The document's knowledge ENTITY has no stale/
/// lifecycle flag in the current schema, so the stale SOURCE (the index unit the
/// pipeline re-reads) is the marking surface. Requires `DocumentAction::Write`.
/// Additive: no frontend caller exists yet.
async fn delete_document(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);
    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let event = build_receipt_event(
        &ctx,
        KernelEventType::KnowledgeRichDocumentDeleted,
        &document.rich_document_id,
        json!({
            "event": "deleted",
            "workspace_id": document.workspace_id.clone(),
            "doc_version": document.doc_version,
            "title": document.title.clone(),
        }),
    )?;
    #[cfg(any(test, feature = "surreal-test-support"))]
    pause_document_test_point(
        &document.rich_document_id,
        KnowledgeDocumentTestPausePoint::DeleteBeforeMutation,
    )
    .await;
    let outcome = db
        .delete_knowledge_rich_document_atomic(&document, event)
        .await
        .map_err(storage_error)?;

    Ok(Json(json!({
        "deleted": true,
        "rich_document_id": document.rich_document_id,
        "deleted_receipt_event_id": outcome.receipt_event_id,
        "source_marked_stale": outcome.source_marked_stale,
        "backlinks_deleted": outcome.backlinks_deleted,
        "loom_block_deleted": outcome.loom_block_deleted,
    })))
}

/// GET /knowledge/documents/:document_id/draft — load backend-persisted
/// unsaved editor content for crash recovery (MT-255).
async fn load_document_draft(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    let db = db_for(&state);

    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let draft = db
        .get_knowledge_rich_document_draft(&document_id)
        .await
        .map_err(storage_error)?;

    let visible_draft = draft.filter(|draft| {
        draft.draft_content_sha256 != document.content_sha256
            && draft.draft_content_json != document.content_json
    });

    Ok(Json(json!({
        "rich_document_id": document.rich_document_id,
        "current_doc_version": document.doc_version,
        "current_content_sha256": document.content_sha256,
        "draft": visible_draft,
    })))
}

/// PUT /knowledge/documents/:document_id/draft — persist unsaved editor
/// content to the durable store so a crash/reopen can offer restore/discard (MT-255).
async fn upsert_document_draft(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<UpsertDocumentDraftBody>,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);

    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    if body.base_doc_version > document.doc_version {
        return Err(conflict(
            "draft base version is newer than the current document",
        ));
    }
    if body.base_doc_version == document.doc_version
        && body.base_content_sha256 != document.content_sha256
    {
        return Err(conflict(
            "draft base content hash does not match the current document",
        ));
    }

    let tree = BlockTree::from_document_json(
        &document.rich_document_id,
        &document.schema_version,
        &body.content_json,
    )
    .map_err(|err| bad_request(format!("draft block tree is malformed: {err}")))?;
    validate_block_embeds(&tree).map_err(|(block_id, err)| {
        bad_request(format!(
            "draft embed block `{block_id}` target rejected: {err}"
        ))
    })?;

    if body.content_json == document.content_json {
        let cleared = db
            .clear_knowledge_rich_document_draft(&document.rich_document_id)
            .await
            .map_err(storage_error)?;
        let (receipt, receipt_error) = record_receipt_non_fatal(
            state.storage.as_ref(),
            &ctx,
            KernelEventType::KnowledgeCrdtRecoveryReceiptRecorded,
            &document.rich_document_id,
            json!({"event": "draft_noop_cleared", "cleared": cleared}),
        )
        .await;
        return Ok(Json(json!({
            "rich_document_id": document.rich_document_id,
            "draft": null,
            "cleared": cleared,
            "draft_receipt_event_id": receipt,
            "receipt_error": receipt_error,
        })));
    }

    let draft = db
        .upsert_knowledge_rich_document_draft(UpsertKnowledgeRichDocumentDraft {
            rich_document_id: document.rich_document_id.clone(),
            base_doc_version: body.base_doc_version,
            base_content_sha256: body.base_content_sha256,
            content_json: body.content_json,
            actor_kind: ctx.actor_kind.as_str().to_string(),
            actor_id: actor_id_of(&ctx.actor),
            kernel_task_run_id: ctx.kernel_task_run_id.clone(),
            session_run_id: ctx.session_run_id.clone(),
        })
        .await
        .map_err(storage_error)?;

    let (receipt, receipt_error) = record_receipt_non_fatal(
        state.storage.as_ref(),
        &ctx,
        KernelEventType::KnowledgeCrdtRecoveryReceiptRecorded,
        &document.rich_document_id,
        json!({
            "event": "draft_saved",
            "base_doc_version": draft.base_doc_version,
            "draft_content_sha256": draft.draft_content_sha256,
        }),
    )
    .await;

    Ok(Json(json!({
        "rich_document_id": document.rich_document_id,
        "draft": draft,
        "cleared": false,
        "draft_receipt_event_id": receipt,
        "receipt_error": receipt_error,
    })))
}

/// DELETE /knowledge/documents/:document_id/draft — explicit operator discard
/// for a persisted recovery draft (MT-255).
async fn clear_document_draft(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);

    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let cleared = db
        .clear_knowledge_rich_document_draft(&document.rich_document_id)
        .await
        .map_err(storage_error)?;
    let (receipt, receipt_error) = record_receipt_non_fatal(
        state.storage.as_ref(),
        &ctx,
        KernelEventType::KnowledgeCrdtRecoveryReceiptRecorded,
        &document.rich_document_id,
        json!({"event": "draft_cleared", "cleared": cleared}),
    )
    .await;

    Ok(Json(json!({
        "rich_document_id": document.rich_document_id,
        "cleared": cleared,
        "clear_receipt_event_id": receipt,
        "receipt_error": receipt_error,
    })))
}

/// PUT /knowledge/documents/:document_id/save — optimistic-concurrency save
/// (MT-149). Builds on MT-059 `save_knowledge_rich_document_version`; a stale
/// `expected_version` returns 409. Leaves a save receipt, re-extracts the
/// document's backlinks (MT-155), and syncs the typed embed side table from
/// the content (MT-152).
///
/// Atomicity law (adversarial-v2 MT-149): everything that can REJECT the save
/// (tree validation, embed-target validation, version conflict) runs BEFORE
/// the save commits; everything after the commit (receipt, backlink index,
/// embed sync) is best-effort and RECORDED in the response — a committed save
/// never returns an error.
async fn save_document(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SaveDocumentBody>,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);

    // Validate the block tree before promoting (MT-146): a malformed doc is a
    // 400, never a silent bad save. The SAME parsed tree drives the post-save
    // index steps (no second parse with a different schema-version input).
    let tree = BlockTree::from_document_json(
        &document_id,
        crate::knowledge_document::block_tree::DOCUMENT_SCHEMA_VERSION,
        &body.content_json,
    )
    .map_err(|err| bad_request(format!("document block tree is malformed: {err}")))?;
    // MT-152 (adversarial-v2): every embed block in the content must satisfy
    // the typed EmbedTarget law BEFORE the save commits. A javascript:/data:/
    // absolute-path target rejects the whole save fail-closed.
    let validated_embeds = validate_block_embeds(&tree).map_err(|(block_id, err)| {
        bad_request(format!("embed block `{block_id}` target rejected: {err}"))
    })?;
    let document_link_references = DocumentLinkReferences::extract(&tree);
    let receipt_reference_targets: Vec<String> = document_link_references
        .references
        .iter()
        .map(|reference| reference.target.clone())
        .collect();
    let crdt_document_id = observe_document_phase(
        "save_crdt_lookup",
        validated_save_crdt_document_id(&db, &document_id, body.crdt_document_id.as_deref()),
        Result::is_err,
    )
    .await?;

    #[cfg(any(test, feature = "surreal-test-support"))]
    observe_document_phase(
        "save_test_pause",
        pause_document_test_point(
            &document_id,
            KnowledgeDocumentTestPausePoint::SaveBeforeMutation,
        ),
        |_| false,
    )
    .await;
    let saved = handshake_document::operations::save_document(
        &db,
        &OperationHost {
            state: &state,
            ctx: &ctx,
        },
        &document_id,
        body,
        crdt_document_id,
        validated_embeds,
        document_link_references,
        receipt_reference_targets,
    )
    .await
    .map_err(storage_error)?;
    connect_document_tags(&state, &headers, &saved["document"]).await;
    Ok(Json(saved))
}

/// GET /knowledge/documents/:document_id/blocks — the typed block tree only
/// (MT-146/147/148).
async fn load_blocks(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    let db = db_for(&state);

    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let tree = block_tree_view(
        &document.rich_document_id,
        &document.schema_version,
        &document.content_json,
    )?;
    Ok(Json(tree))
}

/// GET /knowledge/documents/:document_id/history — revision history +
/// receipts (MT-156). Automatic saves of one login within five minutes are one
/// revision, so numbers can be missing in the list.
///
/// Adversarial-v2 hardening: the list is PAGINATED (`?limit=&offset=`, default
/// 50, cap 200) and returns version METADATA only — no `content_json` bodies
/// (a long history could otherwise balloon the response into a DoS). A single
/// version body is lazily loaded via
/// `GET /knowledge/documents/:document_id/history/:doc_version`.
async fn load_history(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    Query(params): Query<HistoryParams>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    let db = db_for(&state);

    let limit = params
        .limit
        .unwrap_or(HISTORY_DEFAULT_LIMIT)
        .clamp(1, HISTORY_MAX_LIMIT);
    let offset = params.offset.unwrap_or(0).max(0);

    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let versions = db
        .list_knowledge_rich_document_version_metas(&document_id, limit, offset)
        .await
        .map_err(storage_error)?;
    let total_versions = db
        .count_knowledge_rich_document_versions(&document_id)
        .await
        .map_err(storage_error)?;

    // Who saved each version, from its receipt. The history is still listed when the receipts cannot be read.
    let receipts = db
        .list_kernel_events_for_aggregate("knowledge_rich_document", &document_id)
        .await
        .unwrap_or_default();
    let mut saved_by = std::collections::HashMap::new();
    for receipt in &receipts {
        if !matches!(receipt.payload["event"].as_str(), Some("saved" | "created")) {
            continue;
        }
        if let Some(version) = receipt.payload["doc_version"].as_i64() {
            saved_by.insert(
                version,
                json!({
                    "actor_id": receipt.actor.actor_id(),
                    "declared_actor_id": receipt.payload["declared_actor_id"],
                }),
            );
        }
    }
    let versions: Vec<Value> = versions
        .into_iter()
        .map(|version| {
            let by = saved_by.remove(&version.doc_version);
            let mut row = json!(version);
            row["saved_by"] = json!(by);
            row
        })
        .collect();

    Ok(Json(json!({
        "rich_document_id": document.rich_document_id,
        "current_version": document.doc_version,
        "authority_label": document.authority_label,
        "owner_actor_kind": document.owner_actor_kind,
        "owner_actor_id": document.owner_actor_id,
        "versions": versions,
        "total_versions": total_versions,
        "limit": limit,
        "offset": offset,
    })))
}

/// GET /knowledge/documents/:document_id/history/:doc_version — ONE revision
/// including its full content body (MT-156 lazy body load).
async fn load_history_version(
    State(state): State<AppState>,
    Path((document_id, doc_version)): Path<(String, i64)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    let db = db_for(&state);

    let version = db
        .get_knowledge_rich_document_version(&document_id, doc_version)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document version"))?;
    Ok(Json(json!({
        "rich_document_id": document_id,
        "version": version,
    })))
}

/// GET /knowledge/documents/:document_id/projection?format= — render a
/// regenerable projection (MT-150). Rendering NEVER mutates authority.
async fn export_projection(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    Query(params): Query<ProjectionParams>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    let db = db_for(&state);

    let format = parse_projection_format(&params.format)?;
    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let tree = BlockTree::from_document_json(
        &document.rich_document_id,
        &document.schema_version,
        &document.content_json,
    )
    .map_err(|err| bad_request(format!("block tree: {err}")))?;
    let rendered = render_projection(&document.title, &tree, format);

    Ok(Json(json!({
        "rich_document_id": document.rich_document_id,
        "projection": rendered,
    })))
}

/// POST /knowledge/documents/import — import a snippet into a new document
/// (MT-151).
async fn import_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ImportDocumentBody>,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);

    let format = parse_import_format(&body.format)?;
    let outcome = import_snippet(&body.snippet, format);

    let created = KnowledgeStore::create_knowledge_rich_document_with_profile_read(
        &db,
        NewKnowledgeRichDocument {
            workspace_id: body.workspace_id,
            document_id: None,
            title: body.title,
            schema_version: crate::knowledge_document::block_tree::DOCUMENT_SCHEMA_VERSION
                .to_string(),
            content_json: outcome.document_json.clone(),
            crdt_document_id: None,
            crdt_snapshot_id: None,
            promotion_receipt_event_id: None,
            project_ref: None,
            folder_ref: None,
            authority_label: Some("promoted".to_string()),
            owner_actor_kind: Some(ctx.actor_kind.as_str().to_string()),
            owner_actor_id: Some(actor_id_of(&ctx.actor)),
        },
        Some(scoped_profile_can_read_fs()),
    )
    .await
    .map_err(storage_error)?;

    // Post-commit receipt (MT-149): never an error for a committed import.
    let (receipt, receipt_error) = record_receipt_non_fatal(
        state.storage.as_ref(),
        &ctx,
        KernelEventType::KnowledgeRichDocumentSaved,
        &created.rich_document_id,
        json!({"event": "imported", "format": format.as_str(), "warnings": outcome.warnings.len()}),
    )
    .await;

    let imported = json!({
        "document": created,
        "warnings": outcome.warnings,
        "save_receipt_event_id": receipt,
        "receipt_error": receipt_error,
    });
    connect_document_tags(&state, &headers, &imported["document"]).await;
    Ok(Json(imported))
}

/// GET /knowledge/documents/:document_id/embeds — typed embed refs (MT-152).
async fn list_embeds(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    let db = db_for(&state);
    let embeds = db
        .list_knowledge_document_embeds(&document_id)
        .await
        .map_err(storage_error)?;
    Ok(Json(
        json!({"rich_document_id": document_id, "embeds": embeds}),
    ))
}

/// GET /knowledge/documents/:document_id/embeds/broken — broken-embed repair
/// queue (MT-153).
async fn list_broken_embeds(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    let db = db_for(&state);
    let embeds = db
        .list_knowledge_document_broken_embeds(&document_id)
        .await
        .map_err(storage_error)?;
    let available_actions: Vec<&str> = crate::knowledge_document::embed::EmbedRepairAction::all()
        .iter()
        .map(|a| a.as_str())
        .collect();
    Ok(Json(json!({
        "rich_document_id": document_id,
        "broken_embeds": embeds,
        "available_actions": available_actions,
    })))
}

/// POST /knowledge/documents/embeds/:embed_id/repair — mark broken / repair an
/// embed (MT-153).
async fn repair_embed(
    State(state): State<AppState>,
    Path(embed_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<RepairEmbedBody>,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);

    let updated = db
        .set_knowledge_document_embed_repair_state(&embed_id, body.broken_reason.as_deref())
        .await
        .map_err(storage_error)?;
    let (receipt, receipt_error) = record_receipt_non_fatal(
        state.storage.as_ref(),
        &ctx,
        KernelEventType::KnowledgeRichDocumentSaved,
        &updated.rich_document_id,
        json!({
            "event": "embed_repair",
            "embed_id": embed_id,
            "action": body.action,
            "repair_state": updated.repair_state,
        }),
    )
    .await;
    Ok(Json(json!({
        "embed": updated,
        "save_receipt_event_id": receipt,
        "receipt_error": receipt_error,
    })))
}

/// GET /knowledge/documents/:document_id/backlinks — inbound backlinks (MT-155).
async fn list_backlinks(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Read)?;
    let db = db_for(&state);
    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let mut backlinks = db
        .list_knowledge_document_backlinks_to(
            &document.workspace_id,
            "wikilink",
            &document.rich_document_id,
        )
        .await
        .map_err(storage_error)?;
    // Wikilinks authored as `[[Title]]` store their human title as the
    // target, while structured hsLink nodes store the stable document id.
    // Both forms are inbound references to this document.
    let titles: std::collections::HashMap<String, String> = db
        .list_knowledge_rich_documents(&document.workspace_id, None, None)
        .await
        .map_err(storage_error)?
        .into_iter()
        .map(|candidate| (candidate.rich_document_id, candidate.title))
        .collect();
    let same_title_count = titles.values().filter(|title| **title == document.title).count();
    if same_title_count == 1 && document.title != document.rich_document_id {
        let title_backlinks = db
            .list_knowledge_document_backlinks_to(
                &document.workspace_id,
                "wikilink",
                &document.title,
            )
            .await
            .map_err(storage_error)?;
        for backlink in title_backlinks {
            if !backlinks
                .iter()
                .any(|existing| existing.relationship_id == backlink.relationship_id)
            {
                backlinks.push(backlink);
            }
        }
    }
    // Each row names the linking note by its title, so that nobody has to read an id.
    let backlinks: Vec<Value> = backlinks
        .into_iter()
        .map(|backlink| {
            let mut row = json!(backlink);
            row["source_title"] = json!(titles.get(&backlink.source_document_id));
            row
        })
        .collect();
    Ok(Json(json!({
        "source_document_id": document_id,
        "backlinks": backlinks,
    })))
}

/// POST /knowledge/documents/:document_id/backlinks — re-extract + persist the
/// document's backlinks (MT-154/155 rebuild).
async fn rebuild_backlinks(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Index)?;
    let db = db_for(&state);

    let document = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let tree = BlockTree::from_document_json(
        &document.rich_document_id,
        &document.schema_version,
        &document.content_json,
    )
    .map_err(|err| bad_request(format!("block tree: {err}")))?;
    let refs = DocumentLinkReferences::extract(&tree);
    let upserts: Vec<UpsertKnowledgeDocumentBacklink> = refs
        .references
        .iter()
        .map(|r| UpsertKnowledgeDocumentBacklink {
            workspace_id: document.workspace_id.clone(),
            relationship_id: r.relationship_id.clone(),
            source_document_id: document.rich_document_id.clone(),
            link_kind: r.kind.as_str().to_string(),
            target: r.target.clone(),
            block_id: r.block_id.clone(),
        })
        .collect();
    #[cfg(any(test, feature = "surreal-test-support"))]
    pause_document_test_point(
        &document.rich_document_id,
        KnowledgeDocumentTestPausePoint::BacklinkRebuildBeforeMutation,
    )
    .await;
    let persisted = KnowledgeStore::replace_knowledge_document_backlinks_with_profile_read(
        &db,
        &document.rich_document_id,
        upserts,
        Some(scoped_profile_can_read_fs()),
    )
    .await
    .map_err(storage_error)?;
    connect_document_tags(&state, &headers, &json!(document)).await;

    Ok(Json(json!({
        "source_document_id": document.rich_document_id,
        "backlinks": persisted,
        "tags": refs.tags(),
    })))
}

/// POST /knowledge/documents/:document_id/rename — batch-safe rename (MT-157).
async fn rename_document(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<RenameBody>,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);

    let title = body.title.trim().to_string();
    if title.is_empty() {
        return Err(bad_request("title must be non-empty"));
    }
    let updated = db
        .rename_knowledge_rich_document(&document_id, &title, body.expected_updated_at)
        .await
        .map_err(storage_error)?;
    let (receipt, receipt_error) = record_receipt_non_fatal(
        state.storage.as_ref(),
        &ctx,
        KernelEventType::KnowledgeRichDocumentSaved,
        &updated.rich_document_id,
        json!({"event": "renamed", "title": updated.title}),
    )
    .await;
    // MT-154: a rename refreshes the indexed title entity (non-fatal).
    let mut knowledge_indexed = false;
    let mut knowledge_index_error: Option<String> = None;
    if ctx.require(DocumentAction::Index).is_ok() {
        (knowledge_indexed, knowledge_index_error) = index_document_non_fatal(&db, &updated, false).await;
    }
    Ok(Json(json!({
        "document": updated,
        "save_receipt_event_id": receipt,
        "receipt_error": receipt_error,
        "knowledge_indexed": knowledge_indexed,
        "knowledge_index_error": knowledge_index_error,
    })))
}

/// POST /knowledge/documents/:document_id/move — batch-safe move to a project /
/// folder (MT-157).
///
/// Adversarial-v2 hardening: absent != explicit null. An absent field leaves
/// that membership UNCHANGED (an empty body is a no-op move, never a silent
/// clear); an explicit `null` clears; a string sets.
async fn move_document(
    State(state): State<AppState>,
    Path(document_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<MoveBody>,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);

    // Merge absent fields from the CURRENT membership so they stay unchanged.
    let current = db
        .get_knowledge_rich_document(&document_id)
        .await
        .map_err(storage_error)?
        .ok_or_else(|| not_found("knowledge rich document"))?;
    let project_ref = match &body.project_ref {
        None => current.project_ref.clone(),
        Some(explicit) => explicit.clone(),
    };
    let folder_ref = match &body.folder_ref {
        None => current.folder_ref.clone(),
        Some(explicit) => explicit.clone(),
    };

    let updated = db
        .move_knowledge_rich_document(&document_id, project_ref.as_deref(), folder_ref.as_deref())
        .await
        .map_err(storage_error)?;
    let (receipt, receipt_error) = record_receipt_non_fatal(
        state.storage.as_ref(),
        &ctx,
        KernelEventType::KnowledgeRichDocumentSaved,
        &updated.rich_document_id,
        json!({
            "event": "moved",
            "project_ref": updated.project_ref,
            "folder_ref": updated.folder_ref,
        }),
    )
    .await;
    Ok(Json(json!({
        "document": updated,
        "save_receipt_event_id": receipt,
        "receipt_error": receipt_error,
    })))
}

/// POST /knowledge/documents/batch — batch rename / move / set-authority-label
/// (adversarial-v2 MT-157): a bounded operation list applied per-document with
/// PER-ITEM receipts and partial-failure reporting. One failing item never
/// aborts the batch (each op is an independent metadata write); the response
/// reports every item's outcome so the caller can retry exactly the failures.
async fn batch_documents(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<BatchBody>,
) -> Result<Json<Value>, ApiError> {
    let ctx = doc_context(&headers)?;
    ctx.require(DocumentAction::Write)?;
    let db = db_for(&state);

    if let Some(problem) = batch_size_problem(&body) {
        return Err(bad_request(problem));
    }

    let mut results: Vec<Value> = Vec::with_capacity(body.operations.len());
    let mut succeeded = 0usize;
    let mut failed = 0usize;
    for operation in &body.operations {
        let document_id = operation.document_id().to_string();
        let op_name = operation.op_name();
        let authority = DOCUMENT_BATCH_AUTHORITIES
            .try_with(|items| items.get(&document_id).cloned())
            .map_err(|_| crate::api::authority::constant_denial())?;
        let authority = match authority {
            Some(Some(authority)) => authority,
            unavailable => {
                failed += 1;
                let (error, detail) = match unavailable {
                    Some(_) => ("internal", "internal_error"),
                    None => ("not_found", "HSK-403-PROTECTED-RESOURCE"),
                };
                results.push(json!({
                    "document_id": document_id,
                    "op": op_name,
                    "ok": false,
                    "error": error,
                    "detail": detail,
                }));
                continue;
            }
        };
        let scope = authority.record_user_scope.clone();
        DOCUMENT_AUTHORITY
            .scope(
                authority,
                state.surreal.with_record_user_scope(scope, async {
                    let outcome: Result<
                        crate::storage::knowledge::KnowledgeRichDocument,
                        StorageError,
                    > = match operation {
                        BatchOperation::Rename { title, .. } => {
                            let title = title.trim().to_string();
                            if title.is_empty() {
                                Err(StorageError::Validation("title must be non-empty"))
                            } else {
                                db.rename_knowledge_rich_document(&document_id, &title, None)
                                    .await
                            }
                        }
                        BatchOperation::Move {
                            project_ref,
                            folder_ref,
                            ..
                        } => match db.get_knowledge_rich_document(&document_id).await {
                            Err(err) => Err(err),
                            Ok(None) => Err(StorageError::NotFound("knowledge rich document")),
                            Ok(Some(current)) => {
                                // Same absent != null law as the per-document move.
                                let project = match project_ref {
                                    None => current.project_ref.clone(),
                                    Some(explicit) => explicit.clone(),
                                };
                                let folder = match folder_ref {
                                    None => current.folder_ref.clone(),
                                    Some(explicit) => explicit.clone(),
                                };
                                db.move_knowledge_rich_document(
                                    &document_id,
                                    project.as_deref(),
                                    folder.as_deref(),
                                )
                                .await
                            }
                        },
                        BatchOperation::SetAuthorityLabel {
                            authority_label, ..
                        } => {
                            db.set_knowledge_rich_document_authority_label(
                                &document_id,
                                authority_label,
                            )
                            .await
                        }
                    };
                    match outcome {
                        Ok(updated) => {
                            succeeded += 1;
                            // Per-item receipt (post-commit, non-fatal per MT-149).
                            let (receipt, receipt_error) = record_receipt_non_fatal(
                                state.storage.as_ref(),
                                &ctx,
                                KernelEventType::KnowledgeRichDocumentSaved,
                                &updated.rich_document_id,
                                json!({"event": "batch", "op": op_name}),
                            )
                            .await;
                            results.push(json!({
                                "document_id": document_id,
                                "block_id": updated.block_id,
                                "op": op_name,
                                "ok": true,
                                "save_receipt_event_id": receipt,
                                "receipt_error": receipt_error,
                            }));
                        }
                        Err(err) => {
                            failed += 1;
                            let (error_kind, detail) = match &err {
                                StorageError::NotFound(what) => ("not_found", what.to_string()),
                                StorageError::Validation(detail) => {
                                    ("validation", detail.to_string())
                                }
                                StorageError::Conflict(detail)
                                | StorageError::ConflictDetails { code: detail, .. } => {
                                    ("conflict", detail.to_string())
                                }
                                other => {
                                    tracing::error!(
                                        target: "handshake_core",
                                        op = op_name,
                                        cause = crate::api::authority::storage_error_cause(other),
                                        "knowledge_document_batch_item_failed"
                                    );
                                    ("internal", other.to_string())
                                }
                            };
                            results.push(json!({
                                "document_id": document_id,
                                "op": op_name,
                                "ok": false,
                                "error": error_kind,
                                "detail": detail,
                            }));
                        }
                    }
                }),
            )
            .await;
    }

    Ok(Json(json!({
        "results": results,
        "succeeded": succeeded,
        "failed": failed,
    })))
}

// ---------------------------------------------------------------------------
// Helpers.
// ---------------------------------------------------------------------------

fn parse_projection_format(value: &str) -> Result<ProjectionFormat, ApiError> {
    Ok(match value {
        "markdown" => ProjectionFormat::Markdown,
        "html" => ProjectionFormat::Html,
        "plain_text" => ProjectionFormat::PlainText,
        "wiki_loom" => ProjectionFormat::WikiLoom,
        "context_bundle" => ProjectionFormat::ContextBundle,
        other => return Err(bad_request(format!("unknown projection format '{other}'"))),
    })
}

fn parse_import_format(value: &str) -> Result<ImportFormat, ApiError> {
    Ok(match value {
        "markdown" => ImportFormat::Markdown,
        "plain_text" => ImportFormat::PlainText,
        "html" => ImportFormat::Html,
        other => return Err(bad_request(format!("unknown import format '{other}'"))),
    })
}

/// Extract the actor id string out of a KernelActor for the document owner.
fn actor_id_of(actor: &KernelActor) -> String {
    match actor {
        KernelActor::Operator(id)
        | KernelActor::System(id)
        | KernelActor::SessionBroker(id)
        | KernelActor::ModelAdapter(id)
        | KernelActor::ToolGate(id)
        | KernelActor::ValidationRunner(id)
        | KernelActor::PromotionGate(id) => id.clone(),
    }
}

struct OperationHost<'a> {
    state: &'a AppState,
    ctx: &'a DocContext,
}
#[async_trait::async_trait]
impl handshake_document::operations::DocumentHost for OperationHost<'_> {
    fn require_index(&self) -> Result<(), ()> {
        self.ctx.require(DocumentAction::Index).map_err(|_| ())
    }
    fn profile_can_read_fs(&self) -> Option<bool> {
        Some(scoped_profile_can_read_fs())
    }
    fn actor_kind(&self) -> DocumentActorKind {
        self.ctx.actor_kind
    }
    fn minted_by_principal(&self) -> Option<&str> {
        self.ctx.minted_by_principal.as_deref()
    }
    fn take_backlink_failure(&self, id: &str) -> bool {
        #[cfg(any(test, feature = "surreal-test-support"))]
        {
            take_document_post_commit_failpoint(id, KnowledgeDocumentPostCommitFailpoint::Backlinks)
        }
        #[cfg(not(any(test, feature = "surreal-test-support")))]
        {
            let _ = id;
            false
        }
    }
    fn take_embed_failure(&self, id: &str) -> bool {
        #[cfg(any(test, feature = "surreal-test-support"))]
        {
            take_document_post_commit_failpoint(id, KnowledgeDocumentPostCommitFailpoint::Embeds)
        }
        #[cfg(not(any(test, feature = "surreal-test-support")))]
        {
            let _ = id;
            false
        }
    }
    async fn record_saved_receipt(
        &self,
        id: &str,
        payload: Value,
    ) -> (Option<String>, Option<String>) {
        record_receipt_non_fatal(
            self.state.storage.as_ref(),
            self.ctx,
            KernelEventType::KnowledgeRichDocumentSaved,
            id,
            payload,
        )
        .await
    }
    /// The request was authorized for this document as `fs.write` update, and the save and the
    /// receipt run under that same scope. The store checks session, grant, resource and action
    /// again for each row, so no second authorization is needed for the receipt.
    async fn save_version(
        &self,
        id: &str,
        body: &SaveDocumentBody,
        crdt_document_id: Option<&str>,
        mut receipt_payload: Value,
    ) -> Result<handshake_document::operations::SavedVersion, StorageError> {
        if let Some(fields) = receipt_payload.as_object_mut() {
            fields.insert(
                "doc_version".into(),
                json!(body.expected_version.saturating_add(1)),
            );
            fields.insert(
                "content_hash".into(),
                json!(knowledge_canonical_json_sha256(&body.content_json)),
            );
        }
        let receipt = if document_receipt_failure_armed(id) {
            None
        } else {
            build_receipt_event(
                self.ctx,
                KernelEventType::KnowledgeRichDocumentSaved,
                id,
                receipt_payload.clone(),
            )
            .ok()
        };
        let (document, stored) = db_for(self.state)
            .save_knowledge_rich_document_version_with_receipt(
                id,
                body.expected_version,
                &body.content_json,
                crdt_document_id,
                body.crdt_snapshot_id.as_deref(),
                body.promotion_receipt_event_id.as_deref(),
                body.automatic,
                receipt.as_ref(),
            )
            .await?;
        // Without a stored receipt the save still stands: the receipt step then authorizes on its
        // own and gives the reason.
        let (receipt_event_id, receipt_error) = match stored {
            Some(event_id) => (Some(event_id), None),
            None => self.record_saved_receipt(id, receipt_payload).await,
        };
        Ok(handshake_document::operations::SavedVersion {
            document,
            receipt_event_id,
            receipt_error,
        })
    }
}

#[async_trait::async_trait]
impl handshake_document::operations::DocumentStore for SurrealDatabase {
    async fn create_knowledge_rich_document(
        &self,
        value: NewKnowledgeRichDocument,
    ) -> Result<KnowledgeRichDocument, StorageError> {
        KnowledgeStore::create_knowledge_rich_document(self, value).await
    }
    async fn create_knowledge_rich_document_with_profile_read(
        &self,
        value: NewKnowledgeRichDocument,
        profile_can_read_fs: Option<bool>,
    ) -> Result<KnowledgeRichDocument, StorageError> {
        KnowledgeStore::create_knowledge_rich_document_with_profile_read(
            self,
            value,
            profile_can_read_fs,
        )
        .await
    }
    async fn create_knowledge_rich_document_if_title_absent(
        &self,
        value: NewKnowledgeRichDocument,
    ) -> Result<(KnowledgeRichDocument, bool), StorageError> {
        KnowledgeStore::create_knowledge_rich_document_if_title_absent(self, value).await
    }
    async fn create_knowledge_rich_document_if_title_absent_with_profile_read(
        &self,
        value: NewKnowledgeRichDocument,
        profile_can_read_fs: Option<bool>,
    ) -> Result<(KnowledgeRichDocument, bool), StorageError> {
        KnowledgeStore::create_knowledge_rich_document_if_title_absent_with_profile_read(
            self,
            value,
            profile_can_read_fs,
        )
        .await
    }
    async fn replace_knowledge_document_backlinks(
        &self,
        id: &str,
        values: Vec<UpsertKnowledgeDocumentBacklink>,
    ) -> Result<Vec<KnowledgeDocumentBacklink>, StorageError> {
        KnowledgeStore::replace_knowledge_document_backlinks(self, id, values).await
    }
    async fn replace_knowledge_document_backlinks_with_profile_read(
        &self,
        id: &str,
        values: Vec<UpsertKnowledgeDocumentBacklink>,
        profile_can_read_fs: Option<bool>,
    ) -> Result<Vec<KnowledgeDocumentBacklink>, StorageError> {
        KnowledgeStore::replace_knowledge_document_backlinks_with_profile_read(
            self,
            id,
            values,
            profile_can_read_fs,
        )
        .await
    }
    async fn replace_knowledge_document_embeds(
        &self,
        id: &str,
        values: Vec<UpsertKnowledgeDocumentEmbed>,
    ) -> Result<Vec<KnowledgeDocumentEmbed>, StorageError> {
        KnowledgeStore::replace_knowledge_document_embeds(self, id, values).await
    }
    async fn get_knowledge_source_by_document_id(
        &self,
        workspace: &str,
        document: &str,
    ) -> Result<Option<KnowledgeSource>, StorageError> {
        KnowledgeStore::get_knowledge_source_by_document_id(self, workspace, document).await
    }
    async fn mark_knowledge_source_stale(&self, id: &str) -> Result<KnowledgeSource, StorageError> {
        KnowledgeStore::mark_knowledge_source_stale(self, id).await
    }
    async fn upsert_knowledge_source(
        &self,
        value: NewKnowledgeSource,
    ) -> Result<KnowledgeSource, StorageError> {
        KnowledgeStore::upsert_knowledge_source(self, value).await
    }
    async fn upsert_knowledge_entity(
        &self,
        value: NewKnowledgeEntity,
    ) -> Result<KnowledgeEntity, StorageError> {
        KnowledgeStore::upsert_knowledge_entity(self, value).await
    }
}

#[cfg(all(test, feature = "duckdb-flight-recorder"))]
mod tests {
    use super::*;
    use crate::api::workspaces::tests::{
        break_rights_audit, break_stored_field, create_owned_test_workspace, forged_login,
        owned_route_json, post_owned_rich_document, setup_state, workspace_test_principal,
        WorkspaceBindingFixture,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn denial() -> (StatusCode, Value) {
        (
            StatusCode::FORBIDDEN,
            json!({"error": "HSK-403-PROTECTED-RESOURCE"}),
        )
    }

    fn fault() -> (StatusCode, Value) {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "internal_error"}),
        )
    }

    fn rename(document: &str) -> Value {
        json!({"op": "rename", "document_id": document, "title": "renamed"})
    }

    /// Wrong input is named to a caller with a login and to nobody else.
    #[tokio::test]
    async fn document_routes_name_wrong_input_only_after_the_login() -> TestResult {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "documents-wrong-input").await?;
        let documents = "/knowledge/documents";
        let batch = "/knowledge/documents/batch";
        let too_many = vec![rename("KRD-none"); BATCH_MAX_OPERATIONS + 1];
        for (method, uri, body, reason) in [
            ("POST", batch, json!({"operations": []}), "at least one operation"),
            ("POST", batch, json!({"operations": too_many}), "limited to 100 operations"),
            ("POST", batch, json!({"operations": [{"op": "unknown"}]}), "batch body is not valid"),
            ("POST", documents, json!({"title": "no workspace"}), "workspace_id is required"),
            ("POST", documents, json!({"workspace_id": " "}), "workspace_id is required"),
            ("POST", "/knowledge/documents/import", json!({}), "workspace_id is required"),
            ("GET", documents, Value::Null, "workspace_id"),
            ("GET", "/knowledge/documents?workspace_id=", Value::Null, "workspace_id is required"),
        ] {
            let router = || routes(state.clone());
            let (status, answer) =
                owned_route_json(router(), method, uri, &headers, Some(body.clone())).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {answer}");
            assert_eq!(answer["error"], "bad_request", "{method} {uri}");
            let detail = answer["detail"].as_str().unwrap_or_default();
            assert!(detail.contains(reason), "{method} {uri}: {detail}");
            let forged = forged_login(&headers);
            let answer = owned_route_json(router(), method, uri, &forged, Some(body)).await?;
            assert_eq!(answer, denial(), "without a login: {method} {uri}");
        }
        Ok(())
    }

    /// In a batch a document whose rights cannot be read is "internal", an unknown one "not_found".
    #[tokio::test]
    async fn document_batch_tells_a_store_fault_from_an_unknown_document() -> TestResult {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "documents-batch-fault").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        let mut documents = Vec::new();
        for title in ["healthy", "broken"] {
            let (status, created) =
                post_owned_rich_document(&state, &headers, &workspace.id, title).await?;
            assert!(status.is_success(), "{created}");
            let id = created["document"]["rich_document_id"].as_str();
            documents.push(id.ok_or("the created document has no id")?.to_owned());
        }
        let (healthy, broken) = (documents[0].as_str(), documents[1].as_str());
        break_stored_field(
            &state,
            "protected_resources",
            "parent_resource_id",
            "external_resource_id",
            broken,
        )
        .await?;
        let batch = |items: Vec<Value>| {
            let (router, headers) = (routes(state.clone()), headers.clone());
            async move {
                let body = json!({ "operations": items });
                let uri = "/knowledge/documents/batch";
                owned_route_json(router, "POST", uri, &headers, Some(body)).await
            }
        };
        let unknown = "KRD-00000000000000000000000000000000";
        let (status, answer) =
            batch(vec![rename(healthy), rename(broken), rename(unknown)]).await?;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let results = answer["results"].as_array().ok_or("no results")?;
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["ok"], true, "{answer}");
        for (result, error, detail) in [
            (&results[1], "internal", "internal_error"),
            (&results[2], "not_found", "HSK-403-PROTECTED-RESOURCE"),
        ] {
            assert_eq!(result["ok"], false, "{answer}");
            assert_eq!(result["error"], error, "{answer}");
            assert_eq!(result["detail"], detail, "{answer}");
        }
        assert_eq!(batch(vec![rename(broken), rename(unknown)]).await?, fault());
        assert_eq!(batch(vec![rename(unknown)]).await?, denial());

        // The routes of one document tell the same three cases apart.
        for (document, expected) in [(broken, fault()), (unknown, denial())] {
            let uri = format!("/knowledge/documents/{document}");
            let answer =
                owned_route_json(routes(state.clone()), "GET", &uri, &headers, None).await?;
            assert_eq!(answer, expected, "{document}");
        }
        Ok(())
    }

    /// The lookup of an embed's document and the rights check of a workspace.
    #[tokio::test]
    async fn document_routes_report_a_store_fault_in_front_of_the_handler_as_500() -> TestResult {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, _store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "documents-store-fault").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?;
        let embed = format!("KEMB-{}", "a".repeat(32));
        state
            .surreal
            .test_admin_query(format!(
                "DEFINE FIELD OVERWRITE rich_document_id ON TABLE knowledge_document_embeds TYPE any;
                 CREATE type::record('knowledge_document_embeds', '{embed}') SET embed_id = '{embed}',
                    rich_document_id = 7, block_id = 'block', ref_kind = 'artifact', ref_value = 'artifact';"
            ))
            .await?
            .check()?;
        let unknown = format!("KEMB-{}", "b".repeat(32));
        let forged = forged_login(&headers);
        let repair = json!({"action": "remove"});
        for (embed, headers, expected) in [
            (&embed, &headers, fault()),
            (&unknown, &headers, denial()),
            (&embed, &forged, denial()),
        ] {
            let uri = format!("/knowledge/documents/embeds/{embed}/repair");
            let router = routes(state.clone());
            let answer =
                owned_route_json(router, "POST", &uri, headers, Some(repair.clone())).await?;
            assert_eq!(answer, expected, "{uri}");
        }

        let uri = format!("/knowledge/documents?workspace_id={}", workspace.id);
        let (status, listed) =
            owned_route_json(routes(state.clone()), "GET", &uri, &headers, None).await?;
        assert_eq!(status, StatusCode::OK, "{listed}");
        break_rights_audit(&state).await?;
        for (headers, expected) in [(&headers, fault()), (&forged, denial())] {
            let answer =
                owned_route_json(routes(state.clone()), "GET", &uri, headers, None).await?;
            assert_eq!(answer, expected);
        }
        Ok(())
    }
}
