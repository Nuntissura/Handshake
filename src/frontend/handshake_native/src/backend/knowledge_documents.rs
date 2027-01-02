//! The client for the routes `/knowledge/documents`.
//!
//! The actor, kernel task run and session run headers are required: without one the backend answers 400.
//! Without an actor kind the backend takes a reader, so a write without one answers 403.
//! In a move, a field that is absent leaves that place as it is, `null` clears it.

use handshake_backend_connection::Authorize as _;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backend_client::{
    BACKEND_BASE_URL, DOC_ACTOR_ID, DOC_ACTOR_KIND, HSK_HEADER_ACTOR_ID,
    HSK_HEADER_ACTOR_KIND, HSK_HEADER_KERNEL_TASK_RUN_ID, HSK_HEADER_SESSION_RUN_ID,
};

/// The optional `x-hsk-correlation-id` header constant. The other four document identity headers
/// (`x-hsk-actor-id` / `x-hsk-kernel-task-run-id` / `x-hsk-session-run-id` / `x-hsk-actor-kind`) are
/// reused from [`crate::backend_client`] so the required names live in ONE place (the MT-020
/// missing-headers fix). The correlation-id constant is NOT yet declared in `backend_client.rs` (no
/// prior MT sent it), so it is defined here, matching the backend's `HSK_HEADER_CORRELATION_ID`
/// (verified against `api/knowledge_documents.rs`). Defining it locally avoids editing the large
/// shared `backend_client.rs` for one optional constant.
pub const HSK_HEADER_CORRELATION_ID: &str = "x-hsk-correlation-id";

/// Per-request timeout. A document call must not hang the caller's worker; on timeout the client
/// returns a [`KnowledgeDocumentsError::Transport`] the editor layer surfaces as a transient error.
// Document writes cross SurrealDB persistence, versioning, search-index, and ledger boundaries.
// The real managed-backend proof has observed a healthy version insert exceed ten seconds under
// bounded local build/validation load, so keep the request fail-closed but leave enough headroom for
// that legitimate path instead of surfacing a false transport failure to the mounted editor.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Identity headers.
// ════════════════════════════════════════════════════════════════════════════════════════════════

/// The backend-navigation identity the editor presents on EVERY `/knowledge/documents/*` request. The
/// three `*_run_id` / `actor_id` fields are REQUIRED (a missing one is a hard backend 400); `actor_kind`
/// is optional on the wire but MUST be asserted for a WRITE (a missing kind defaults to least-privileged
/// read-only server-side and a write then 403s); `correlation_id` is optional.
///
/// Field names map 1:1 to the backend header constants:
///   * `actor_id`        -> `x-hsk-actor-id`            (required)
///   * `kernel_task_run_id` -> `x-hsk-kernel-task-run-id` (required)
///   * `session_run_id`  -> `x-hsk-session-run-id`      (required)
///   * `actor_kind`      -> `x-hsk-actor-kind`          (optional; omit for least-privileged read-only)
///   * `correlation_id`  -> `x-hsk-correlation-id`      (optional)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HskDocumentHeaders {
    /// `x-hsk-actor-id` (required).
    pub actor_id: String,
    /// `x-hsk-kernel-task-run-id` (required).
    pub kernel_task_run_id: String,
    /// `x-hsk-session-run-id` (required).
    pub session_run_id: String,
    /// `x-hsk-actor-kind` (optional; `None` = least-privileged read-only server-side).
    pub actor_kind: Option<String>,
    /// `x-hsk-correlation-id` (optional).
    pub correlation_id: Option<String>,
}

impl HskDocumentHeaders {
    /// Build the identity for an OPERATOR document edit (the `operator` kind the MT-158 permission
    /// matrix grants `Write`), reusing the canonical [`crate::backend_client::DOC_ACTOR_ID`] /
    /// [`crate::backend_client::DOC_ACTOR_KIND`] so the wire identity matches every other document
    /// transport in the app. The `document_id` is folded into the task run id so each document action
    /// is individually attributable (HBR-SWARM). This is the helper the editor session context uses to
    /// populate the headers (the contract's `build_headers(ctx)` role).
    pub fn for_operator(session_run_id: impl Into<String>, document_id: &str) -> Self {
        Self {
            actor_id: DOC_ACTOR_ID.to_string(),
            kernel_task_run_id: format!("native-editor-doc-{document_id}"),
            session_run_id: session_run_id.into(),
            actor_kind: Some(DOC_ACTOR_KIND.to_string()),
            correlation_id: Some(format!(
                "native-editor-save-{document_id}-{}",
                uuid::Uuid::new_v4()
            )),
        }
    }

    /// Build a READ-ONLY identity (no `x-hsk-actor-kind`; the backend defaults a missing kind to the
    /// least-privileged read-only actor, which is exactly what a GET needs — least privilege by
    /// default). Used for the pure-read routes (load / draft GET / blocks / history / projection /
    /// embeds / backlinks list).
    pub fn for_read(session_run_id: impl Into<String>, document_id: &str) -> Self {
        Self {
            actor_id: DOC_ACTOR_ID.to_string(),
            kernel_task_run_id: format!("native-editor-doc-{document_id}"),
            session_run_id: session_run_id.into(),
            actor_kind: None,
            correlation_id: None,
        }
    }

    /// Attach all present identity headers to a request builder. The three required headers are always
    /// attached; `actor_kind` / `correlation_id` are attached only when present (an absent kind is the
    /// least-privileged read-only actor server-side — exactly the least-privilege default a read wants).
    fn apply(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut builder = builder
            .header(HSK_HEADER_ACTOR_ID, &self.actor_id)
            .header(HSK_HEADER_KERNEL_TASK_RUN_ID, &self.kernel_task_run_id)
            .header(HSK_HEADER_SESSION_RUN_ID, &self.session_run_id);
        if let Some(kind) = &self.actor_kind {
            builder = builder.header(HSK_HEADER_ACTOR_KIND, kind);
        }
        if let Some(correlation) = &self.correlation_id {
            builder = builder.header(HSK_HEADER_CORRELATION_ID, correlation);
        }
        builder
    }
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Typed error.
// ════════════════════════════════════════════════════════════════════════════════════════════════

/// The typed result of one `/knowledge/documents/*` call. HTTP status codes are mapped to DISTINCT
/// variants so the editor layer can react correctly — in particular [`Self::SaveConflict`] is its own
/// variant (NEVER folded into a generic error) so a 409 optimistic-concurrency conflict can drive a
/// conflict UI instead of a silent data loss, and [`Self::BadRequest`] / [`Self::Forbidden`] /
/// [`Self::NotFound`] are distinct so a missing-header 400 or a permission 403 is not mistaken for a
/// transport failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeDocumentsError {
    /// HTTP 400 — a malformed request (e.g. a missing required identity header, an unknown actor-kind,
    /// a malformed block tree, or an out-of-range batch the SERVER rejected). Carries the backend
    /// `detail` when present.
    BadRequest(String),
    /// HTTP 403 — the actor-kind is not permitted the requested action (a missing `x-hsk-actor-kind`
    /// on a write defaults to the least-privileged read-only actor and 403s). Carries the `reason`.
    Forbidden(String),
    /// HTTP 404 — the document (or version / embed) does not exist.
    NotFound(String),
    /// HTTP 409 on `PUT /save` — the document changed since `expected_version` was read (optimistic-
    /// concurrency conflict). The DISTINCT variant the editor uses to show a conflict UI. `server_version`
    /// is the current server version when the backend supplies one in the 409 body; the current backend
    /// 409 body is `{"error":"conflict","detail":...}` (no version), so this is `None` today — kept so a
    /// future backend can populate it without an API break.
    SaveConflict { server_version: Option<i64> },
    /// HTTP 409 from create-if-title-absent when more than one existing document shares the
    /// normalized title. This is not an optimistic-save conflict and must not enter save recovery UI.
    TitleAmbiguous { detail: String },
    /// HTTP 5xx — the backend failed internally. Carries the status + any body detail.
    Server(String),
    /// A non-success status that is none of the above mapped codes. Carries the status + body.
    UnexpectedStatus { status: u16, body: String },
    /// A transport failure (connect / timeout / TLS) — the request never reached a status.
    Transport(String),
    /// The response body could not be parsed into the expected typed shape.
    Parse(String),
}

impl std::fmt::Display for KnowledgeDocumentsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(d) => write!(f, "bad request (400): {d}"),
            Self::Forbidden(r) => write!(f, "forbidden (403): {r}"),
            Self::NotFound(d) => write!(f, "not found (404): {d}"),
            Self::SaveConflict { server_version } => write!(
                f,
                "save conflict (409): document changed since the expected version (server_version={server_version:?})"
            ),
            Self::TitleAmbiguous { detail } => {
                write!(f, "ambiguous document title (409): {detail}")
            }
            Self::Server(d) => write!(f, "server error (5xx): {d}"),
            Self::UnexpectedStatus { status, body } => {
                write!(f, "unexpected status {status}: {body}")
            }
            Self::Transport(e) => write!(f, "transport error: {e}"),
            Self::Parse(e) => write!(f, "parse error: {e}"),
        }
    }
}

impl std::error::Error for KnowledgeDocumentsError {}

/// A typed result alias for this client.
pub type DocResult<T> = Result<T, KnowledgeDocumentsError>;

fn is_false(value: &bool) -> bool {
    !*value
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Request bodies (mirror the backend `*Body` structs — VERIFIED against api/knowledge_documents.rs).
// ════════════════════════════════════════════════════════════════════════════════════════════════

/// `POST /knowledge/documents` body. `content_json` is a `serde_json::Value` (the ProseMirror doc node)
/// to avoid schema coupling; the optional fields are omitted from the wire when `None`.
#[derive(Debug, Clone, Serialize)]
pub struct CreateDocumentRequest {
    pub workspace_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub create_if_title_absent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_json: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_ref: Option<String>,
}

/// `PUT /knowledge/documents/:id/save` body. `expected_version` is the optimistic-concurrency token
/// (a stale value -> 409 -> [`KnowledgeDocumentsError::SaveConflict`]). The optional CRDT/promotion
/// fields are omitted when `None`.
#[derive(Debug, Clone, Serialize)]
pub struct SaveDocumentRequest {
    pub expected_version: i64,
    pub content_json: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crdt_document_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crdt_snapshot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promotion_receipt_event_id: Option<String>,
}

/// `PUT /knowledge/documents/:id/draft` body. The base version + content hash gate the draft against
/// the current document server-side (a newer base or a hash mismatch -> 409).
#[derive(Debug, Clone, Serialize)]
pub struct UpsertDraftRequest {
    pub base_doc_version: i64,
    pub base_content_sha256: String,
    pub content_json: Value,
}

/// `POST /knowledge/documents/:id/move` body with the VERIFIED double-Option (absent != null) semantics
/// (adversarial-v2 MT-157): an ABSENT field leaves that membership unchanged, an explicit `null` clears
/// it, a string sets it. Serialized via [`serialize_double_option`]: outer-`None` omits the key,
/// inner-`None` emits `null`, inner-`Some(s)` emits the string.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MoveDocumentRequest {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_double_option"
    )]
    pub project_ref: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_double_option"
    )]
    pub folder_ref: Option<Option<String>>,
}

/// `POST /knowledge/documents/:id/rename` body.
#[derive(Debug, Clone, Serialize)]
pub struct RenameDocumentRequest {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_updated_at: Option<String>,
}

/// Serialize an `Option<Option<String>>` with the double-Option (absent != null) semantics: the OUTER
/// option is handled by `skip_serializing_if = "Option::is_none"` on the field (an absent field is
/// omitted entirely), so this serializer is only reached for `Some(inner)` and emits `null` for
/// `Some(None)` or the string for `Some(Some(s))`. This is the client mirror of the backend's
/// `double_option` deserializer (adversarial-v2 MT-157) — it guarantees an "absent" move never
/// silently clears a membership the caller meant to leave unchanged.
fn serialize_double_option<S>(
    value: &Option<Option<String>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        // The outer-None arm is UNREACHABLE through the struct path: every field that uses this
        // serializer carries `skip_serializing_if = "Option::is_none"`, so serde never calls this fn
        // for an absent (outer-None) field — absence is realized by SKIPPING the key entirely, which
        // is the correct "leave unchanged" wire shape (absent != null). The arm exists only so the fn
        // is total; if it were ever reached it would emit `null` (serialize_none), matching the
        // explicit-clear shape rather than panicking.
        None => serializer.serialize_none(),
        Some(None) => serializer.serialize_none(),
        Some(Some(s)) => serializer.serialize_some(s),
    }
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Response projections (use serde_json::Value for nested document/embed/version bodies to avoid
// coupling the native crate to the handshake_core schema; the externally-meaningful top-level fields
// the editor consumes are typed).
// ════════════════════════════════════════════════════════════════════════════════════════════════

/// The typed block-tree view the backend returns under `tree` on load/blocks (the MT-146/147/148
/// shape). `blocks` is a `Value` to avoid coupling to the block schema.
#[derive(Debug, Clone, Deserialize)]
pub struct BlockTreeResponse {
    pub schema_version: String,
    pub schema_matches: bool,
    pub block_ids: Vec<String>,
    pub blocks: Value,
}

/// `GET /knowledge/documents/:id` response (`{document, tree, code_nodes}`). `document` is the full
/// `KnowledgeRichDocument` as a `Value` (avoids schema coupling); `tree` is the typed block tree;
/// `code_nodes` is the editor code-node list.
#[derive(Debug, Clone, Deserialize)]
pub struct DocumentLoadResponse {
    pub document: Value,
    pub tree: BlockTreeResponse,
    #[serde(default)]
    pub code_nodes: Value,
}

/// Explorer projection of one live RichDocument authority row. The id and `updated_at` token are
/// deliberately returned together so interactive rename targets the exact row/version displayed.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RichDocumentSummary {
    pub rich_document_id: String,
    pub title: String,
    pub updated_at: String,
}

/// `GET /knowledge/documents/:id/draft` response. `draft` is the persisted recovery draft (a `Value`,
/// or `null` when there is no draft distinct from the current document).
#[derive(Debug, Clone, Deserialize)]
pub struct DocumentDraftResponse {
    pub rich_document_id: String,
    pub current_doc_version: i64,
    pub current_content_sha256: String,
    #[serde(default)]
    pub draft: Option<Value>,
}

/// `PUT /knowledge/documents/:id/save` 200 response. The post-commit index/embed/backlink counts are
/// best-effort server-side (a failure is RECORDED, never an error for a committed save — MT-149), so
/// the `*_error` fields surface a recorded post-commit failure without failing the save.
#[derive(Debug, Clone, Deserialize)]
pub struct SaveDocumentResponse {
    pub document: Value,
    #[serde(default)]
    pub save_receipt_event_id: Option<String>,
    #[serde(default)]
    pub receipt_error: Option<String>,
    #[serde(default)]
    pub backlinks_persisted: usize,
    #[serde(default)]
    pub backlinks_error: Option<String>,
    #[serde(default)]
    pub backlinks_skipped_reason: Option<String>,
    #[serde(default)]
    pub embeds_persisted: usize,
    #[serde(default)]
    pub embeds_error: Option<String>,
    #[serde(default)]
    pub knowledge_indexed: bool,
    #[serde(default)]
    pub knowledge_index_error: Option<String>,
}

/// `POST /knowledge/documents` create / `POST /knowledge/documents/import` / `POST .../rename`
/// response — a committed document write with its post-commit best-effort outcome.
#[derive(Debug, Clone, Deserialize)]
pub struct DocumentWriteResponse {
    pub document: Value,
    /// `POST /knowledge/documents` idempotency outcome: true only when this request inserted the row;
    /// false when `create_if_title_absent` reused the existing authoritative document. Other write
    /// routes omit the field and deserialize to false.
    #[serde(default)]
    pub created: bool,
    #[serde(default)]
    pub save_receipt_event_id: Option<String>,
    #[serde(default)]
    pub receipt_error: Option<String>,
    #[serde(default)]
    pub warnings: Value,
    #[serde(default)]
    pub embeds_persisted: usize,
    #[serde(default)]
    pub knowledge_indexed: bool,
}

/// `PUT /knowledge/documents/:id/draft` / `DELETE .../draft` response.
#[derive(Debug, Clone, Deserialize)]
pub struct DraftWriteResponse {
    pub rich_document_id: String,
    #[serde(default)]
    pub draft: Option<Value>,
    #[serde(default)]
    pub cleared: bool,
    #[serde(default)]
    pub draft_receipt_event_id: Option<String>,
    #[serde(default)]
    pub clear_receipt_event_id: Option<String>,
    #[serde(default)]
    pub receipt_error: Option<String>,
}

/// `GET /knowledge/documents/:id/backlinks` / `POST .../backlinks` (rebuild) response.
#[derive(Debug, Clone, Deserialize)]
pub struct BacklinksResponse {
    pub source_document_id: String,
    pub backlinks: Value,
    #[serde(default)]
    pub tags: Value,
}

/// `POST /knowledge/documents/:document_id/move` response.
#[derive(Debug, Clone, Deserialize)]
pub struct MoveDocumentResponse {
    pub document: Value,
    #[serde(default)]
    pub save_receipt_event_id: Option<String>,
    #[serde(default)]
    pub receipt_error: Option<String>,
}

// ════════════════════════════════════════════════════════════════════════════════════════════════
// Client.
// ════════════════════════════════════════════════════════════════════════════════════════════════

/// The stateless typed client for the `/knowledge/documents/*` surface. Holds ONLY a shared
/// [`reqwest::Client`] (cheaply cloneable; an `Arc` internally) and the base URL — NO document state.
/// The base URL is resolved from [`crate::backend_client::BACKEND_BASE_URL`] (config/environment via
/// the WP-011 backend client), NEVER hardcoded at a call site (GLOBAL-PORTABILITY-004).
#[derive(Clone)]
pub struct KnowledgeDocumentsClient {
    client: reqwest::Client,
    base_url: String,
    /// Immutable account session and independent channel binding; absent context fails closed.
    authenticated_context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
}

impl Default for KnowledgeDocumentsClient {
    fn default() -> Self {
        Self::production()
    }
}

impl KnowledgeDocumentsClient {
    /// Construct against the production backend base URL (the same `BACKEND_BASE_URL` every other
    /// native client uses — config-resolved, not hardcoded here), sharing the ONE process-wide
    /// [`handshake_backend_connection::shared_client`] connection pool rather than minting a second
    /// reqwest stack (the REUSE-NOT-DUPLICATE pool concern). The find/replace `RichDocClient` delegates
    /// to this same client + pool, so the whole `/knowledge/documents/*` surface shares one transport.
    pub fn production() -> Self {
        Self::with_client(handshake_backend_connection::shared_client(), BACKEND_BASE_URL)
    }

    /// Construct against an explicit base URL on a FRESH client (used by tests to point at a mock
    /// server with an isolated pool; the production path uses [`Self::production`], which shares the
    /// process-wide pool via [`Self::with_client`]). The base URL is the authority for the host — a
    /// function never hardcodes one.
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            client: handshake_backend_connection::shared_client(),
            base_url: base_url.into(),
            authenticated_context: None,
        }
    }

    /// Reuse an already-constructed [`reqwest::Client`] (e.g. the one the WP-011 [`crate::backend_client`]
    /// owns) so the app shares ONE connection pool rather than minting a second HTTP stack.
    pub fn with_client(client: reqwest::Client, base_url: impl Into<String>) -> Self {
        Self {
            client,
            base_url: base_url.into(),
            authenticated_context: None,
        }
    }

    /// Legacy channel-only compatibility setter. It grants no account authority; bind an authenticated context.
    #[must_use]
    pub fn with_session_token(self, _token: impl Into<String>) -> Self {
        self
    }

    #[must_use]
    pub fn with_authenticated_context(
        mut self,
        context: std::sync::Arc<crate::local_account::AuthenticatedContext>,
    ) -> Self {
        self.client = handshake_backend_connection::shared_client();
        self.authenticated_context = Some(context);
        self
    }

    pub fn with_optional_authenticated_context(
        mut self,
        context: Option<std::sync::Arc<crate::local_account::AuthenticatedContext>>,
    ) -> Self {
        self.client = handshake_backend_connection::shared_client();
        self.authenticated_context = context;
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn document_load_url(&self, document_id: &str) -> DocResult<reqwest::Url> {
        if document_id.trim().is_empty() || matches!(document_id, "." | "..") {
            return Err(KnowledgeDocumentsError::Parse("Invalid document identity".into()));
        }
        let mut url = reqwest::Url::parse(&self.base_url)
            .map_err(|error| KnowledgeDocumentsError::Parse(error.to_string()))?;
        url.path_segments_mut()
            .map_err(|_| KnowledgeDocumentsError::Parse("Backend URL cannot contain path segments".into()))?
            .pop_if_empty().extend(["knowledge", "documents", document_id]);
        Ok(url)
    }

    /// Calls `GET /knowledge/documents?workspace_id=...` and returns the live RichDocument rows used
    /// by explorer navigation/rename. This must not fall back to legacy workspace documents.
    pub async fn list_documents(
        &self,
        headers: &HskDocumentHeaders,
        workspace_id: &str,
    ) -> DocResult<Vec<RichDocumentSummary>> {
        let builder = self
            .client
            .get(self.url("/knowledge/documents"))
            .query(&[("workspace_id", workspace_id)]);
        self.send_json(headers.apply(builder)).await
    }

    // ── Route 1: POST /knowledge/documents — create a RichDocument. ─────────────────────────────
    /// Calls `POST /knowledge/documents` (create_document).
    pub async fn create_document(
        &self,
        headers: &HskDocumentHeaders,
        body: &CreateDocumentRequest,
    ) -> DocResult<DocumentWriteResponse> {
        let builder = self
            .client
            .post(self.url("/knowledge/documents"))
            .json(body);
        self.send_json_with_conflict_mapping(headers.apply(builder), ConflictMapping::CreateTitle)
            .await
    }

    // ── Route 3: GET /knowledge/documents/:id — load document + block tree + code nodes. ────────
    /// Calls `GET /knowledge/documents/:document_id` (load_document).
    pub async fn load_document(
        &self,
        headers: &HskDocumentHeaders,
        document_id: &str,
    ) -> DocResult<DocumentLoadResponse> {
        let builder = self.client.get(self.document_load_url(document_id)?);
        self.send_json(headers.apply(builder)).await
    }

    // ── Route 4: GET /knowledge/documents/:id/draft — load persisted recovery draft. ────────────
    /// Calls `GET /knowledge/documents/:document_id/draft` (load_document_draft).
    pub async fn load_document_draft(
        &self,
        headers: &HskDocumentHeaders,
        document_id: &str,
    ) -> DocResult<DocumentDraftResponse> {
        let builder = self
            .client
            .get(self.url(&format!("/knowledge/documents/{document_id}/draft")));
        self.send_json(headers.apply(builder)).await
    }

    // ── Route 5: PUT /knowledge/documents/:id/draft — persist unsaved editor content. ───────────
    /// Calls `PUT /knowledge/documents/:document_id/draft` (upsert_document_draft).
    pub async fn upsert_document_draft(
        &self,
        headers: &HskDocumentHeaders,
        document_id: &str,
        body: &UpsertDraftRequest,
    ) -> DocResult<DraftWriteResponse> {
        let builder = self
            .client
            .put(self.url(&format!("/knowledge/documents/{document_id}/draft")))
            .json(body);
        let response: Value = self.send_json(headers.apply(builder)).await?;
        checked_draft_upsert_response(response, document_id, body)
    }

    // ── Route 6: DELETE /knowledge/documents/:id/draft — discard a persisted draft. ─────────────
    /// Calls `DELETE /knowledge/documents/:document_id/draft` (clear_document_draft).
    pub async fn clear_document_draft(
        &self,
        headers: &HskDocumentHeaders,
        document_id: &str,
    ) -> DocResult<DraftWriteResponse> {
        let builder = self
            .client
            .delete(self.url(&format!("/knowledge/documents/{document_id}/draft")));
        self.send_json(headers.apply(builder)).await
    }

    // ── Route 7: PUT /knowledge/documents/:id/save — optimistic-concurrency save. ───────────────
    /// Calls `PUT /knowledge/documents/:document_id/save` (save_document). A stale `expected_version`
    /// returns 409, surfaced as the DISTINCT [`KnowledgeDocumentsError::SaveConflict`] (never a generic
    /// error) so the editor can show a conflict UI (RISK: 409-as-generic-error data loss). This reuses
    /// the MT-020 conflict pattern; it does NOT fork a second divergent save.
    pub async fn save_document(
        &self,
        headers: &HskDocumentHeaders,
        document_id: &str,
        body: &SaveDocumentRequest,
    ) -> DocResult<SaveDocumentResponse> {
        let builder = self
            .client
            .put(self.url(&format!("/knowledge/documents/{document_id}/save")))
            .json(body);
        self.send_json(headers.apply(builder)).await
    }

    // ── Route 15: GET /knowledge/documents/:id/backlinks — forward backlinks. ───────────────────
    /// Calls `GET /knowledge/documents/:document_id/backlinks` (list_backlinks).
    pub async fn list_backlinks(
        &self,
        headers: &HskDocumentHeaders,
        document_id: &str,
    ) -> DocResult<BacklinksResponse> {
        let builder = self
            .client
            .get(self.url(&format!("/knowledge/documents/{document_id}/backlinks")));
        self.send_json(headers.apply(builder)).await
    }

    // ── Route 17: POST /knowledge/documents/:id/rename — batch-safe rename. ─────────────────────
    /// Calls `POST /knowledge/documents/:document_id/rename` (rename_document).
    pub async fn rename_document(
        &self,
        headers: &HskDocumentHeaders,
        document_id: &str,
        body: &RenameDocumentRequest,
    ) -> DocResult<DocumentWriteResponse> {
        let builder = self
            .client
            .post(self.url(&format!("/knowledge/documents/{document_id}/rename")))
            .json(body);
        self.send_json(headers.apply(builder)).await
    }

    // ── Route 18: POST /knowledge/documents/:id/move — batch-safe move (double-option). ─────────
    /// Calls `POST /knowledge/documents/:document_id/move` (move_document). The double-Option body
    /// preserves absent != null: an absent ref leaves the membership unchanged, an explicit `null`
    /// clears it, a string sets it (RISK: a wrong serialization silently clears a membership).
    pub async fn move_document(
        &self,
        headers: &HskDocumentHeaders,
        document_id: &str,
        body: &MoveDocumentRequest,
    ) -> DocResult<MoveDocumentResponse> {
        let builder = self
            .client
            .post(self.url(&format!("/knowledge/documents/{document_id}/move")))
            .json(body);
        self.send_json(headers.apply(builder)).await
    }

    // ── Shared send + status-mapping + parse path. ──────────────────────────────────────────────
    /// Send a built request (timeout attached), map the HTTP status to a typed
    /// [`KnowledgeDocumentsError`], and deserialize a success body into `T`. A 409 maps to
    /// [`KnowledgeDocumentsError::SaveConflict`] (parsing `server_version` from the body best-effort);
    /// 400/403/404 map to their distinct variants carrying the backend `detail`/`reason`; 5xx maps to
    /// [`KnowledgeDocumentsError::Server`]; any other non-success status to
    /// [`KnowledgeDocumentsError::UnexpectedStatus`]. The body is parsed exactly once.
    async fn send_json<T: serde::de::DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> DocResult<T> {
        self.send_json_with_conflict_mapping(builder, ConflictMapping::Save)
            .await
    }

    async fn send_json_with_conflict_mapping<T: serde::de::DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
        conflict_mapping: ConflictMapping,
    ) -> DocResult<T> {
        // MT-120: the single choke point every one of the twenty `/knowledge/documents/*` calls
        // funnels through, so the credential cannot be forgotten on a route added later.
        let context = self.authenticated_context.as_ref().ok_or_else(|| {
            KnowledgeDocumentsError::Transport("Account login required".to_owned())
        })?;
        let request = context
            .authorize(builder.timeout(REQUEST_TIMEOUT))
            .map_err(KnowledgeDocumentsError::Transport)?;
        let resp = self
            .client
            .execute(request)
            .await
            .map_err(|e| KnowledgeDocumentsError::Transport(e.to_string()))?;
        let status = resp.status();
        context.observe_status(status);
        if status.is_success() {
            let value = resp
                .json::<T>()
                .await
                .map_err(|e| KnowledgeDocumentsError::Parse(e.to_string()))?;
            if !context.is_active() {
                return Err(KnowledgeDocumentsError::Transport(
                    "Account session is no longer active".into(),
                ));
            }
            return Ok(value);
        }
        // Non-success: read the body text once for the typed error detail.
        let code = status.as_u16();
        let body = resp.text().await.unwrap_or_default();
        Err(map_error_status_for_operation(
            code,
            &body,
            conflict_mapping,
        ))
    }
}

#[derive(Clone, Copy)]
enum ConflictMapping {
    Save,
    CreateTitle,
}

fn map_error_status_for_operation(
    status: u16,
    body: &str,
    conflict_mapping: ConflictMapping,
) -> KnowledgeDocumentsError {
    if status == 409 && matches!(conflict_mapping, ConflictMapping::CreateTitle) {
        let detail = serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|value| {
                value
                    .get("detail")
                    .or_else(|| value.get("reason"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| body.to_owned());
        return KnowledgeDocumentsError::TitleAmbiguous { detail };
    }
    map_error_status(status, body)
}

/// Map a non-success status + body into the typed [`KnowledgeDocumentsError`]. Pure (no IO) so the
/// status-to-variant contract is unit-provable without a live socket. The 409 body is parsed for a
/// `server_version` field best-effort; the current backend 409 body has none, so `server_version` is
/// `None` — but the caller STILL gets a distinct [`KnowledgeDocumentsError::SaveConflict`] (the
/// load-bearing data-loss control), never a generic error.
fn map_error_status(status: u16, body: &str) -> KnowledgeDocumentsError {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let detail = parsed
        .as_ref()
        .and_then(|v| v.get("detail").or_else(|| v.get("reason")))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| body.to_string());
    match status {
        400 => KnowledgeDocumentsError::BadRequest(detail),
        403 => KnowledgeDocumentsError::Forbidden(detail),
        404 => KnowledgeDocumentsError::NotFound(detail),
        409 => {
            let server_version = parsed
                .as_ref()
                .and_then(|v| v.get("server_version").or_else(|| v.get("current_version")))
                .and_then(Value::as_i64);
            KnowledgeDocumentsError::SaveConflict { server_version }
        }
        500..=599 => KnowledgeDocumentsError::Server(detail),
        other => KnowledgeDocumentsError::UnexpectedStatus {
            status: other,
            body: body.to_string(),
        },
    }
}

fn checked_draft_upsert_response(
    response: Value,
    document_id: &str,
    request: &UpsertDraftRequest,
) -> DocResult<DraftWriteResponse> {
    let invalid = || KnowledgeDocumentsError::Parse("Draft acknowledgment does not match the submitted draft".into());
    let envelope = response.as_object().ok_or_else(invalid)?;
    if envelope.get("rich_document_id").and_then(Value::as_str) != Some(document_id) {
        return Err(invalid());
    }
    let cleared = envelope.get("cleared").and_then(Value::as_bool).ok_or_else(invalid)?;
    let draft = envelope.get("draft").ok_or_else(invalid)?;
    if !draft.is_null() {
        let row = draft.as_object().ok_or_else(invalid)?;
        let content_hash = crate::rich_editor::save::canonical_hash::canonical_content_sha256(&request.content_json);
        if cleared
            || row.get("rich_document_id").and_then(Value::as_str) != Some(document_id)
            || row.get("base_doc_version").and_then(Value::as_i64) != Some(request.base_doc_version)
            || row.get("base_content_sha256").and_then(Value::as_str) != Some(request.base_content_sha256.as_str())
            || row.get("draft_content_json") != Some(&request.content_json)
            || row.get("draft_content_sha256").and_then(Value::as_str) != Some(content_hash.as_str())
        {
            return Err(invalid());
        }
    }
    // Explicit null is Core's canonical-identical no-op, not persisted draft evidence.
    serde_json::from_value(response).map_err(|_| invalid())
}
