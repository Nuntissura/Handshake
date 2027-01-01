//! The steps of a rename, and the identifiers it concerns, from the syntax tree of the document.

use std::ops::Range;

use handshake_rename::WorkspaceEditPreview;
use handshake_text_mechanics::buffer::TextBuffer;
use tree_sitter::Tree;

/// The rename state machine phase. Owned by the panel behind a `Mutex`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RenameState {
    /// No rename in progress.
    #[default]
    Idle,
    /// The inline rename input is open at the identifier (pre-filled + select-all on the first frame).
    Editing {
        /// The symbol entity id (resolved from the backend for the LSP request, or empty for the
        /// tree-sitter-only fallback). The contract names `entity_id`; empty when no backend symbol is
        /// bound (the local fallback still works off `original` + `ident_range`).
        entity_id: String,
        /// The identifier text under the cursor (the input is pre-filled with this).
        original: String,
        /// The live draft text in the input (starts equal to `original`).
        draft: String,
        /// The byte offset the input is anchored at (the identifier start) for screen positioning.
        anchor_byte: usize,
        /// The byte range of the identifier in the buffer (the occurrence the local fallback renames +
        /// the LSP position is derived from its start).
        ident_range: Range<usize>,
        /// One-shot flag: the input requests focus + select-all only on the FIRST frame it is shown
        /// (RISK-005 / MC-005 / HBR-QUIET — never steal focus every frame).
        focus_requested: bool,
    },
    /// The multi-file preview is shown (nothing mutated yet — AC-004). Apply/Cancel act on it.
    Previewing {
        workspace_edit: WorkspaceEditPreview,
    },
    /// An error occurred (e.g. the LSP server returned an error); the message is shown, no panic.
    Error { message: String },
}

/// Resolve the identifier under the cursor and begin a rename, or `None` when the cursor is not on an
/// identifier (RISK-006 / MC-006 — no word-scan; a keyword/string/whitespace under the cursor yields
/// `None` so no rename popup appears). `tree` is the MT-001 highlighter's parse tree; `cursor_byte` is
/// the primary caret byte offset; `entity_id` is the backend symbol id when known (empty otherwise).
///
/// The identifier is found by `Tree::root_node().named_descendant_for_byte_range(start, end)` then a walk
/// UP to the nearest identifier-kind named node ([`is_identifier_kind`]). The node's byte range is the
/// `ident_range`; the node's text (sliced from the buffer) is the `original` pre-filled into the input.
pub fn begin_rename(
    tree: &Tree,
    buffer: &TextBuffer,
    cursor_byte: usize,
    entity_id: impl Into<String>,
) -> Option<RenameState> {
    let ident_range = identifier_range_at(tree, cursor_byte)?;
    let original = buffer.byte_slice_to_string(ident_range.clone());
    if original.trim().is_empty() {
        return None;
    }
    Some(RenameState::Editing {
        entity_id: entity_id.into(),
        original: original.clone(),
        draft: original,
        anchor_byte: ident_range.start,
        ident_range,
        focus_requested: false,
    })
}

/// The byte range of the identifier-kind named node enclosing `cursor_byte`, or `None` when the cursor is
/// not inside an identifier-kind node (RISK-006 — no word-scan). Public so the panel can reuse it to
/// compute the single-file fallback occurrence ranges (every identifier node whose text matches).
pub fn identifier_range_at(tree: &Tree, cursor_byte: usize) -> Option<Range<usize>> {
    let root = tree.root_node();
    // A zero-width range AT the cursor; the cursor may sit just after the identifier (VS Code F2 works
    // with the caret at the end of the word too), so probe the byte BEFORE the cursor when the cursor is
    // at a node boundary and the descendant at [cursor, cursor) is not an identifier.
    let probe = |start: usize, end: usize| -> Option<Range<usize>> {
        let node = root.named_descendant_for_byte_range(start, end)?;
        let mut cur = Some(node);
        while let Some(n) = cur {
            if is_identifier_kind(n.kind()) {
                return Some(n.start_byte()..n.end_byte());
            }
            cur = n.parent();
        }
        None
    };
    if let Some(r) = probe(cursor_byte, cursor_byte) {
        return Some(r);
    }
    // Caret just after the word (e.g. `add|(`): probe the byte before the cursor.
    if cursor_byte > 0 {
        return probe(cursor_byte - 1, cursor_byte);
    }
    None
}

/// Whether a tree-sitter node kind is an identifier-kind we rename (RISK-006). Covers the common
/// identifier node kinds across the bundled grammars (rust + javascript) and their family: plain
/// `identifier`, `type_identifier`, `field_identifier`, `shorthand_property_identifier`, etc. A
/// keyword/operator/string node kind is NOT an identifier kind, so the cursor on those yields `None`.
pub fn is_identifier_kind(kind: &str) -> bool {
    matches!(
        kind,
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "statement_identifier"
            | "type_arguments"
            | "scoped_identifier"
    ) || kind.ends_with("_identifier")
}

/// Find every in-file occurrence of `name` as an identifier-kind node, in document order (the safe local
/// source for the no-LSP single-file fallback occurrence ranges — RISK-004/RISK-006: tree-sitter nodes,
/// never a word-scan, so `foo` inside `foobar` or inside a string is NOT matched). Walks the whole tree
/// with a `TreeCursor` pre-order traversal (the same walk-pattern MT-005 folding / MT-006 outline use).
pub fn identifier_occurrences(tree: &Tree, buffer: &TextBuffer, name: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    if name.is_empty() {
        return out;
    }
    let mut cursor = tree.walk();
    // Pre-order DFS over named nodes.
    loop {
        let node = cursor.node();
        if is_identifier_kind(node.kind()) {
            let range = node.start_byte()..node.end_byte();
            if buffer.byte_slice_to_string(range.clone()) == name {
                out.push(range);
            }
        }
        // Descend, else move to the next sibling, else climb until a sibling exists.
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                // Back at the root with no more siblings: done.
                out.sort_by_key(|r| r.start);
                out.dedup();
                return out;
            }
        }
    }
}
