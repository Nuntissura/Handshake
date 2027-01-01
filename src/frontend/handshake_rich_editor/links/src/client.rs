//! What the editor asks of the link backend.

use std::future::Future;
use std::pin::Pin;

use serde::Deserialize;
use thiserror::Error;

/// The typed reasons a wikilink backend interaction failed. Every variant renders as a VISIBLE chip
/// / empty-state (fail-closed, never blank, never a panic). `kind_str` is a stable kebab-case token
/// the error UI + AccessKit label carry, so an out-of-process agent reads a stable failure
/// vocabulary.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WikilinkError {
    /// No workspace bound — autocomplete/transclusion/backlinks resolve workspace state and need a
    /// workspace id.
    #[error("no workspace context: wikilink resolution needs a workspace id")]
    NoWorkspace,
    /// The target document/block was not found (HTTP 404). Drives the transclusion "Remove embed"
    /// affordance (MC-003).
    #[error("not found: {0}")]
    NotFound(String),
    /// The target is not accessible (HTTP 401/403).
    #[error("not accessible: {0}")]
    Forbidden(String),
    /// The backend returned 5xx or a malformed body.
    #[error("server error: {0}")]
    ServerError(String),
    /// The fetch itself failed (backend unreachable / transport error).
    #[error("network error: {0}")]
    NetworkError(String),
}

impl WikilinkError {
    /// Stable kebab-case kind token (the chip text + AccessKit label vocabulary).
    pub fn kind_str(&self) -> &'static str {
        match self {
            WikilinkError::NoWorkspace => "no_workspace",
            WikilinkError::NotFound(_) => "not_found",
            WikilinkError::Forbidden(_) => "forbidden",
            WikilinkError::ServerError(_) => "server_error",
            WikilinkError::NetworkError(_) => "network_error",
        }
    }

    /// True for a 404 (NotFound). The transclusion view shows a "Remove embed" action only on a 404
    /// of a deleted block (MC-003), not on a transient network error (which should retry, not delete).
    pub fn is_not_found(&self) -> bool {
        matches!(self, WikilinkError::NotFound(_))
    }
}

/// One autocomplete result the popup lists (mirrors the fields the React autocomplete shows). Built
/// from a [`LoomSearchV2Hit`]'s block, so each result carries the block id (the `ref_value` an inserted
/// wikilink targets), a title, the content type, and a search highlight snippet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikilinkResult {
    /// The LoomBlock id — the `ref_value` an inserted wikilink/transclusion targets.
    pub block_id: String,
    /// Display title (or the block id when the block has no title).
    pub title: String,
    /// The backend content type (`note`, `document`, …) — drives the result's prefix hint.
    pub content_type: String,
    /// A search-highlight snippet (may be empty).
    pub highlight: String,
}

/// The transclusion resolution result (the native mirror of the backend `LoomBlockTransclusion`,
/// verified shape from `app/src/lib/api.ts`). The host stores only the reference; this carries the
/// resolved SOURCE document content the read-through preview renders.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LoomBlockTransclusion {
    /// The transcluded block id.
    pub block_id: String,
    /// The workspace the block lives in.
    pub workspace_id: String,
    /// The source rich-document id edits route to (`null` when unresolved).
    #[serde(default)]
    pub source_document_id: Option<String>,
    /// The source document version (`null` when unresolved).
    #[serde(default)]
    pub source_doc_version: Option<i64>,
    /// The resolved source `content_json` (the read-through body). Kept as an opaque JSON value
    /// (the preview renders a plain-text projection of it); `null` when unresolved.
    #[serde(default)]
    pub content_json: Option<serde_json::Value>,
    /// Whether the block resolved to a live source document.
    pub resolved: bool,
    /// A typed reason the block did not resolve (e.g. `"source_unresolved"`), when `resolved=false`.
    #[serde(default)]
    pub unresolved_reason: Option<String>,
}

/// One backlink entry (the native mirror of the backend `RichDocBacklink`, verified shape from
/// `app/src/lib/api.ts`), with the title of the linking note.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RichDocBacklink {
    /// Stable backlink id.
    pub backlink_id: String,
    /// The workspace the backlink lives in.
    pub workspace_id: String,
    /// The relationship id.
    pub relationship_id: String,
    /// The document that LINKS TO the current document (the navigation target on click).
    pub source_document_id: String,
    /// The title of that document, `None` when the backend does not know it.
    #[serde(default)]
    pub source_title: Option<String>,
    /// The link kind (`note`, `wp`, …) — the backend ref kind that created the backlink.
    pub link_kind: String,
    /// The link target value.
    pub target: String,
    /// The source block id within the source document.
    pub block_id: String,
}

/// The backlinks list response (`{ source_document_id, backlinks: [...] }` — verified backend shape).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BacklinksResponse {
    /// The document the backlinks point AT (the queried document).
    pub source_document_id: String,
    /// Every document that links to it.
    pub backlinks: Vec<RichDocBacklink>,
}

/// One loom search-v2 hit (the subset of the backend `LoomSearchV2Hit` the autocomplete needs). The
/// block is the searched LoomBlock; `highlight` is the FTS snippet.
#[derive(Debug, Clone, Deserialize)]
pub struct LoomSearchV2Hit {
    /// The matched block.
    pub block: SearchLoomBlock,
    /// The FTS highlight snippet (may be empty).
    #[serde(default)]
    pub highlight: String,
}

/// The subset of the backend `LoomBlock` the autocomplete result needs (block id, title, type).
/// `#[serde(default)]` on the optionals so a forward-compatible backend body still deserializes.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchLoomBlock {
    /// The block id (the `ref_value` an inserted wikilink targets).
    pub block_id: String,
    /// The backend content type (`note`, `document`, …).
    pub content_type: String,
    /// The block title (absent for untitled blocks).
    #[serde(default)]
    pub title: Option<String>,
}

/// The loom search-v2 response (`{ hits, ... }` — the autocomplete only needs the hits).
#[derive(Debug, Clone, Deserialize)]
pub struct LoomSearchV2Response {
    /// The ranked hits.
    pub hits: Vec<LoomSearchV2Hit>,
}

impl WikilinkResult {
    /// Build a result row from a search hit (block id + title fallback + type + highlight).
    pub fn from_hit(hit: LoomSearchV2Hit) -> Self {
        let title = hit
            .block
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| hit.block.block_id.clone());
        Self {
            block_id: hit.block.block_id,
            title,
            content_type: hit.block.content_type,
            highlight: hit.highlight,
        }
    }
}

/// A boxed `Send` future yielding a Result, returned by the [`WikilinkBackend`] methods. Spelled out
/// (not `async-trait`) so this module adds ZERO new dependency families — the same boxed-future
/// pattern MT-014's `AssetMetadataFetcher` uses.
pub type WikilinkFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, WikilinkError>> + Send + 'a>>;

/// The backend transport for the three MT-015 bindings. A trait (not hard reqwest calls) so the
/// debounce / cancellation / error-mapping / 404-remove logic is unit-testable with a counted mock
/// and NO backend. The production impl ([`ReqwestWikilinkBackend`]) wraps the existing reqwest stack.
pub trait WikilinkBackend: Send + Sync {
    /// Autocomplete search: `POST /workspaces/{ws}/loom/search-v2` with `{query, limit}`. Returns the
    /// ranked block hits the popup lists (mapped to [`WikilinkResult`] by the caller).
    fn search<'a>(
        &'a self,
        workspace_id: &'a str,
        query: &'a str,
        limit: usize,
    ) -> WikilinkFuture<'a, Vec<WikilinkResult>>;

    /// Resolve a transclusion: `GET /workspaces/{ws}/loom/blocks/{ref_value}/transclusion`. Returns
    /// the resolved source content + metadata. A 404 maps to [`WikilinkError::NotFound`] (drives the
    /// "Remove embed" affordance, MC-003).
    fn resolve_transclusion<'a>(
        &'a self,
        workspace_id: &'a str,
        ref_value: &'a str,
    ) -> WikilinkFuture<'a, LoomBlockTransclusion>;

    /// List backlinks: `GET /knowledge/documents/{doc_id}/backlinks`. Returns every document linking
    /// to `document_id`.
    fn list_backlinks<'a>(&'a self, document_id: &'a str) -> WikilinkFuture<'a, BacklinksResponse>;
}
