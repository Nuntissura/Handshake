//! The "everything is a Loom block" addressing layer (WP-KERNEL-012 MT-032, cluster E5).
//!
//! ## What this is (the UNIQUE MT-032 deliverable)
//!
//! Every document, rich-text block, canvas node, and graph node in the native surface is addressable as
//! a Loom block by a stable [`LoomBlockAddr`] (`workspace_id` + `block_id`), rendered as a `loom://`
//! URI ([`loom_uri`] / [`parse_loom_uri`]). [`LoomBlockRecord`] pairs that address with the block's
//! type, title, and content hash so a single typed value flows across the four editor surfaces (the
//! interconnection-contract "everything is a Loom block" invariant). [`LoomBlockResolver`] reads a
//! block's record from the EXISTING backend Loom surface (`GET /workspaces/{ws}/loom/blocks/{id}` —
//! `getLoomBlock`) off the UI thread.
//!
//! ## CONTENT HASH IS BACKEND-COMPUTED — this layer READS it, it never client-PATCHes a hash
//!
//! The MT-032 contract body proposed `PATCH /loom/blocks/{id} { content_hash }`. The KERNEL_BUILDER
//! gate (and MT-022's verified `LoomBlockUpdate` shape) established that the backend `LoomBlockUpdate`
//! exposes ONLY `pinned` / `favorite` / `title` (see [`crate::backend_client::LoomBlockClient`]);
//! there is NO writable `content_hash` field. The backend computes the document hash server-side
//! (`knowledge_canonical_json_sha256`, ported byte-for-byte in
//! [`crate::rich_editor::save::canonical_hash`]). So this layer:
//!   - READS the authoritative `content_hash` from the loaded `LoomBlock` (getLoomBlock), and
//!   - can RECOMPUTE the same canonical-JSON SHA-256 LOCALLY ([`ContentHash::of_content_json`], reusing
//!     `canonical_hash`) for display + a client-side integrity check that the local edit buffer matches
//!     the persisted block — NEVER as a fake write.
//!
//! There is therefore NO unsupported PATCH here. A real content-hash write route does not exist; if one
//! is added later, bind it then. This is the "verify the real backend, never trust the contract wording"
//! rule the whole crate already follows (the MT-011 hsLink / MT-020 canonical-hash lessons).
//!
//! ## Reuse, not reinvent
//!
//! - The canonical-JSON SHA-256 reuses [`crate::rich_editor::save::canonical_hash`] (MT-020) — NO new
//!   `indexmap`, NO duplicate `sha2`, NO second canonical serializer.
//! - The resolver reuses the existing `reqwest` + tokio off-thread + delivery-cell pattern
//!   (`backend_client`), speaking `serde_json::Value` so it never depends on the `handshake_core` crate.

use std::sync::{Arc, Mutex};

use serde_json::Value as JsonValue;

use crate::rich_editor::save::canonical_hash::canonical_content_sha256;

/// The URI scheme every Loom block is addressable under (`loom://{workspace_id}/{block_id}`).
pub const LOOM_URI_SCHEME: &str = "loom://";

/// A stable address for any Loom block: the workspace it lives in + the block's id. Stable across
/// renames (the `block_id` is the backend's UUID; the `workspace_id` is the app-level workspace UUID),
/// so a `loom://` reference never breaks when a block's title changes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LoomBlockAddr {
    /// The workspace UUID the block lives in.
    pub workspace_id: String,
    /// The backend block UUID (stable across renames).
    pub block_id: String,
}

impl LoomBlockAddr {
    /// Construct an address from a workspace id + block id.
    pub fn new(workspace_id: impl Into<String>, block_id: impl Into<String>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            block_id: block_id.into(),
        }
    }

    /// This address as its `loom://{workspace_id}/{block_id}` URI (convenience for [`loom_uri`]).
    pub fn to_uri(&self) -> String {
        loom_uri(self)
    }

    /// True when neither id is empty — a usable, addressable block (a placement with an empty
    /// `placed_block_id`, or a pane with no workspace yet, is NOT addressable; the chip/tooltip is
    /// skipped, never faked — red-team RISK-3).
    pub fn is_addressable(&self) -> bool {
        !self.workspace_id.trim().is_empty() && !self.block_id.trim().is_empty()
    }
}

/// A content-addressing hash of a Loom block's `content_json`: the canonical-JSON SHA-256 (lowercase
/// hex, 64 chars), byte-identical to the backend's `knowledge_canonical_json_sha256`. The value either
/// comes FROM the backend (read off a loaded `LoomBlock.content_hash`) or is RECOMPUTED locally from a
/// `content_json` value via [`ContentHash::of_content_json`] (reusing the MT-020 canonical writer) for
/// display + a client-side match check. It is never written back to the backend (the backend computes
/// it server-side; there is no writable field — see the module docs).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContentHash(pub String);

impl ContentHash {
    /// Compute the canonical-JSON SHA-256 of a `content_json` value, byte-identical to the backend's
    /// server-side hash (reuses [`canonical_content_sha256`] — the MT-020 canonical writer; NO new
    /// serializer, NO duplicate sha2). Deterministic: the same value hashes identically across calls
    /// and platforms (red-team RISK-1 / MC-1 — the canonical writer sorts keys + emits no whitespace).
    pub fn of_content_json(content_json: &JsonValue) -> Self {
        ContentHash(canonical_content_sha256(content_json))
    }

    /// Build a [`ContentHash`] from a hash string already produced by the backend (a `LoomBlock`'s
    /// `content_hash` field). Empty/whitespace -> `None` (an absent backend hash is honestly absent,
    /// never a fabricated zero).
    pub fn from_backend(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(ContentHash(trimmed.to_owned()))
        }
    }

    /// The hash as a `&str`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A short prefix (first 8 hex chars) for compact display in a chip/tooltip; the full hash stays in
    /// [`ContentHash::as_str`]. CHAR-BOUNDARY SAFE: a real hash is ASCII hex, but [`ContentHash::from_backend`]
    /// accepts ANY non-empty backend string (it does not validate hex), so a raw byte slice `&self.0[..8]`
    /// could panic the egui render thread if the first 8 bytes landed inside a multi-byte UTF-8 char. We
    /// take the first 8 CHARS instead (never splitting a code point) so an untrusted backend value can
    /// never panic the UI.
    pub fn short(&self) -> &str {
        match self.0.char_indices().nth(8) {
            Some((byte_idx, _)) => &self.0[..byte_idx],
            None => &self.0,
        }
    }
}

/// The kind of Loom block an address points at. Mirrors the four native surfaces that are each
/// addressable as a block (the interconnection contract's "everything is a Loom block").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoomBlockType {
    /// A rich-text document (the Obsidian/Notion-class editor).
    RichDocument,
    /// A node placed on the canvas board (a placement REFERENCE to a block).
    CanvasNode,
    /// A code-file node addressable from the code editor.
    CodeFileNode,
    /// A node in the Loom knowledge graph.
    GraphNode,
}

impl LoomBlockType {
    /// Map the backend `content_type` string (`note`/`document`/`canvas`/`file`/...) to a block type.
    /// An unknown/absent type degrades to [`LoomBlockType::GraphNode`] (a generic addressable block) —
    /// never a panic, never a fabricated specific type.
    pub fn from_content_type(content_type: &str) -> Self {
        match content_type {
            "canvas" => LoomBlockType::CanvasNode,
            "file" | "annotated_file" => LoomBlockType::CodeFileNode,
            "note" | "document" | "journal" => LoomBlockType::RichDocument,
            _ => LoomBlockType::GraphNode,
        }
    }

    /// A stable kebab-case token for the type (display + test vocabulary).
    pub fn kind_str(&self) -> &'static str {
        match self {
            LoomBlockType::RichDocument => "rich-document",
            LoomBlockType::CanvasNode => "canvas-node",
            LoomBlockType::CodeFileNode => "code-file-node",
            LoomBlockType::GraphNode => "graph-node",
        }
    }
}

/// A resolved Loom block: its stable address, its type, its display title, and its backend-computed
/// content hash (when the backend carries one). This is the one typed value that flows across the four
/// editor surfaces — a graph node, a canvas placement, a rich document, and a code-file node are all
/// `LoomBlockRecord`s, so the surfaces "melt together" around one address scheme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoomBlockRecord {
    /// The stable address (`loom://{workspace_id}/{block_id}`).
    pub addr: LoomBlockAddr,
    /// The block's display title (may be empty for an untitled block).
    pub title: String,
    /// The backend-computed content hash, when the loaded block carried one. `None` when the backend
    /// did not include a `content_hash` (honestly absent — not a fabricated value).
    pub content_hash: Option<ContentHash>,
    /// The block type (which surface it primarily belongs to).
    pub block_type: LoomBlockType,
}

impl LoomBlockRecord {
    /// This record's `loom://` URI.
    pub fn uri(&self) -> String {
        self.addr.to_uri()
    }

    /// Parse a verified `LoomBlock` JSON value (the `getLoomBlock` response) into a record for
    /// `workspace_id`. Returns `None` when the body has no `block_id` (a malformed row is skipped, not
    /// faked). Reads the backend `content_hash` if present; an absent hash stays `None`.
    pub fn from_loom_block_json(workspace_id: &str, v: &JsonValue) -> Option<Self> {
        let block_id = v.get("block_id").and_then(|x| x.as_str())?.to_owned();
        let title = v
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_owned();
        let content_type = v.get("content_type").and_then(|x| x.as_str()).unwrap_or("");
        let content_hash = v
            .get("content_hash")
            .and_then(|x| x.as_str())
            .and_then(ContentHash::from_backend);
        Some(LoomBlockRecord {
            addr: LoomBlockAddr::new(workspace_id, block_id),
            title,
            content_hash,
            block_type: LoomBlockType::from_content_type(content_type),
        })
    }
}

/// Format a [`LoomBlockAddr`] as a `loom://{workspace_id}/{block_id}` URI.
pub fn loom_uri(addr: &LoomBlockAddr) -> String {
    format!("{LOOM_URI_SCHEME}{}/{}", addr.workspace_id, addr.block_id)
}

/// Parse a `loom://{workspace_id}/{block_id}` URI back into a [`LoomBlockAddr`]. Returns `None` for any
/// string that is not a well-formed loom URI (wrong scheme, missing the `/` separator, or an empty
/// workspace/block segment). The round-trip `parse_loom_uri(loom_uri(&a)) == Some(a)` holds for every
/// addressable `a` (AC-1). The `block_id` segment keeps everything after the FIRST `/` so a backend id
/// that itself contains a `/` survives (the workspace id never does).
pub fn parse_loom_uri(s: &str) -> Option<LoomBlockAddr> {
    let rest = s.strip_prefix(LOOM_URI_SCHEME)?;
    let (workspace_id, block_id) = rest.split_once('/')?;
    if workspace_id.is_empty() || block_id.is_empty() {
        return None;
    }
    Some(LoomBlockAddr::new(workspace_id, block_id))
}

/// One-slot delivery cell for an off-thread [`LoomBlockResolver::resolve`]: `(block_id, result)`. The
/// spawned task writes the resolved [`LoomBlockRecord`] (or an error string) here; the egui UI thread
/// drains it next frame (the crate's standard `Arc<Mutex<Option<..>>>` off-thread pattern, HBR-QUIET —
/// the resolve HTTP call is NEVER on the UI thread).
pub type LoomBlockRecordCell = Arc<Mutex<Option<(String, Result<LoomBlockRecord, String>)>>>;

/// Resolves a [`LoomBlockAddr`] to its full [`LoomBlockRecord`] by reading the EXISTING backend Loom
/// surface (`GET /workspaces/{ws}/loom/blocks/{id}` — `getLoomBlock`). It READS the block's
/// backend-computed `content_hash`; it never client-PATCHes a hash (the backend has no writable
/// content-hash field — see the module docs). Off-thread + delivery-cell, mirroring the
/// `CanvasBoardClient::resolve_block` shape. Speaks `serde_json::Value` so it never depends on the
/// `handshake_core` crate.
#[derive(Clone)]
pub struct LoomBlockResolver {
    client: reqwest::Client,
    base_url: String,
    runtime: tokio::runtime::Handle,
}

impl LoomBlockResolver {
    /// Build a resolver against `base_url` (e.g. [`crate::backend_client::BACKEND_BASE_URL`]) bridging
    /// onto `runtime`.
    pub fn new(base_url: impl Into<String>, runtime: tokio::runtime::Handle) -> Self {
        Self::with_client(
            handshake_backend_connection::shared_client(),
            base_url,
            runtime,
        )
    }

    /// Explicit transport-injection seam. Production construction goes through [`Self::new`] so it
    /// always retains the process-wide bounded pool; unit tests inject an isolated client here.
    fn with_client(
        client: reqwest::Client,
        base_url: impl Into<String>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            client,
            base_url: base_url.into(),
            runtime,
        }
    }

    /// The production resolver: the hardcoded backend base URL, bridging onto the app's runtime handle.
    pub fn production(runtime: tokio::runtime::Handle) -> Self {
        Self::new(crate::backend_client::BACKEND_BASE_URL, runtime)
    }

    /// The verified `getLoomBlock` URL for `addr` (`GET /workspaces/{ws}/loom/blocks/{id}`). Split out so
    /// a unit test asserts the EXACT URL without a live backend (the spawn path routes through this same
    /// builder, so the test proves the production request construction).
    pub fn resolve_url(&self, addr: &LoomBlockAddr) -> String {
        format!(
            "{}/workspaces/{}/loom/blocks/{}",
            self.base_url,
            crate::interop::percent_encode_symbol(&addr.workspace_id),
            crate::interop::percent_encode_symbol(&addr.block_id)
        )
    }

    /// Resolve `addr` to its [`LoomBlockRecord`] off the UI thread, delivering
    /// `(block_id, Ok(record))` / `(block_id, Err(msg))` into `cell`. A 404 / non-success status is an
    /// `Err` (the caller shows "(unresolved)" — never a fabricated record).
    pub fn resolve(&self, addr: &LoomBlockAddr, cell: LoomBlockRecordCell) {
        let url = self.resolve_url(addr);
        let client = self.client.clone();
        let workspace_id = addr.workspace_id.clone();
        let block_id = addr.block_id.clone();
        self.runtime.spawn(async move {
            let result = fetch_loom_block_record(&client, &url, &workspace_id).await;
            if let Ok(mut slot) = cell.lock() {
                *slot = Some((block_id, result));
            }
        });
    }
}

/// `GET {url}` and parse the verified `LoomBlock` body into a [`LoomBlockRecord`] for `workspace_id`. A
/// non-success status or a body missing `block_id` is an error (never a fabricated record).
async fn fetch_loom_block_record(
    client: &reqwest::Client,
    url: &str,
    workspace_id: &str,
) -> Result<LoomBlockRecord, String> {
    let resp = client
        .get(url)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("getLoomBlock failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("getLoomBlock returned HTTP {status}"));
    }
    let v: JsonValue = resp
        .json()
        .await
        .map_err(|e| format!("getLoomBlock body invalid: {e}"))?;
    LoomBlockRecord::from_loom_block_json(workspace_id, &v)
        .ok_or_else(|| "getLoomBlock body had no block_id".to_owned())
}
