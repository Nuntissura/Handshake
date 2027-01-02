//! The address of a Loom block (`loom://{workspace}/{block}`) and the hash of its content.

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

/// Format a [`LoomBlockAddr`] as a `loom://{workspace_id}/{block_id}` URI.
pub fn loom_uri(addr: &LoomBlockAddr) -> String {
    format!("{LOOM_URI_SCHEME}{}/{}", addr.workspace_id, addr.block_id)
}
