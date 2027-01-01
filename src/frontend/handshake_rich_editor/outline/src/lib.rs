//! The heading outline of a document and the reading mode of each document.

mod reading_mode;

pub use reading_mode::{ReadingModeStore, ViewMode};

use handshake_rich_editor_selection::block_author_id;
use handshake_rich_document_model::node::{BlockNode, Child};
use handshake_rich_document_model::position::{absolute_offset, DocPosition};

/// One node in the heading outline tree.
///
/// `block_id` is the heading's stable editor block address (`re-block-{hash}` — see module docs);
/// `char_offset` is the flat absolute CHAR offset of the heading's first text position (MT-012's
/// coordinate space — see module docs). `children` are deeper-level headings nested under this one by
/// the heading-stack fold. `collapsed` is the user's expand/collapse choice, carried forward by
/// `block_id` across revision-gated rebuilds (RISK-004 / MC-004 / AC-006).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineNode {
    /// The heading's stable editor block address (`re-block-{hash}`), reconciling the contract's
    /// `block_id` to the editor's real path-based addressing.
    pub block_id: String,
    /// The heading level (1..=3).
    pub level: u8,
    /// The heading's plain text (the entry label).
    pub text: String,
    /// The flat absolute CHAR offset of the heading's first text position (the contract's `byte_offset`,
    /// reconciled to the real char-indexed MT-012 coordinate space).
    pub char_offset: usize,
    /// Headings nested under this one (deeper levels).
    pub children: Vec<OutlineNode>,
    /// Whether this node is collapsed in the panel (user choice, carried forward across rebuilds).
    pub collapsed: bool,
}

impl OutlineNode {
    /// True when this node has child headings (so it renders a collapse caret).
    pub fn has_children(&self) -> bool {
        !self.children.is_empty()
    }
}

/// A flat heading record collected from the DocModel before the stack-fold builds the tree.
struct FlatHeading {
    block_id: String,
    level: u8,
    text: String,
    char_offset: usize,
}

/// Build the heading outline tree from the document (`doc` root). PURE — no egui, no IO — so it is
/// directly unit-testable (AC-001 / AC-002).
///
/// Walks the top-level blocks in document order; for each `Heading` at level 1..=3 it records the
/// heading's `block_id` (the `re-block-{hash}` of its top-level path), level, plain text, and first-text
/// absolute char offset. Headings deeper than level 3 and every non-heading block are excluded (AC-002).
/// The flat ordered list is then folded into a nested tree by a heading-stack algorithm (MT impl note):
/// a heading of level N becomes a child of the most recent heading of level < N still on the stack;
/// headings that appear before any shallower heading attach at the root.
///
/// The MT scope walks "the DocModel block list" — the editor's blocks are the top-level children of the
/// `doc` root (the same units the editor renders + addresses as `re-block-{hash}`), so the walk is over
/// `doc.children` at the top level, matching the editor's block-addressing exactly. Headings nested
/// inside list items / blockquotes are not top-level editor blocks and are out of this MT's scope (the
/// React `RichDocumentView` TOC likewise lists top-level headings).
pub fn build_outline(doc: &BlockNode) -> Vec<OutlineNode> {
    // 1) Collect the flat ordered list of in-scope headings.
    let mut flat: Vec<FlatHeading> = Vec::new();
    for (idx, child) in doc.children.iter().enumerate() {
        let Some(block) = child.as_block() else {
            continue;
        };
        let Some(level) = block.heading_level() else {
            continue;
        };
        // heading_level() is always 1..=3 (HeadingLevel clamps), but guard explicitly so the 1..=3
        // contract is enforced HERE rather than relied upon (AC-002 belt-and-braces).
        if !(1..=3).contains(&level) {
            continue;
        }
        let path = [idx];
        let block_id = block_author_id(&path);
        let text = block_plain_text(block);
        // The heading's first text position is `[idx, 0]` offset 0 (the start of its first child). Its
        // flat absolute CHAR offset in the document is `absolute_offset(doc, that_pos)` — MT-012's
        // coordinate space (RISK-002 / MC-002: ONE coordinate space shared with the caret model).
        let first_pos = DocPosition::new(vec![idx, 0], 0);
        let char_offset = absolute_offset(doc, &first_pos);
        flat.push(FlatHeading {
            block_id,
            level,
            text,
            char_offset,
        });
    }

    // 2) Fold the flat list into a nested tree by the heading-stack algorithm. The stack holds the PATH
    //    (sequence of child indices) into `roots` of each currently-open ancestor heading, newest last.
    let mut roots: Vec<OutlineNode> = Vec::new();
    // Each stack entry is (level, path-into-the-tree-of-the-open-node).
    let mut stack: Vec<(u8, Vec<usize>)> = Vec::new();
    for h in flat {
        let node = OutlineNode {
            block_id: h.block_id,
            level: h.level,
            text: h.text,
            char_offset: h.char_offset,
            children: Vec::new(),
            collapsed: false,
        };
        // Pop every open ancestor whose level is >= this heading's level (a same-or-shallower heading
        // closes them), so the new top is a STRICTLY shallower heading (level < N) or empty (root).
        while stack.last().is_some_and(|(lvl, _)| *lvl >= h.level) {
            stack.pop();
        }
        let new_path = match stack.last() {
            // Attach under the most recent strictly-shallower open heading.
            Some((_, parent_path)) => {
                let parent = node_at_path_mut(&mut roots, parent_path)
                    .expect("stack path must address a live node");
                parent.children.push(node);
                let mut p = parent_path.clone();
                p.push(parent.children.len() - 1);
                p
            }
            // No shallower heading open — attach at the root.
            None => {
                roots.push(node);
                vec![roots.len() - 1]
            }
        };
        stack.push((h.level, new_path));
    }
    roots
}

/// Resolve a path (sequence of child indices) into a mutable node within the `roots` forest. The first
/// index selects a root; each subsequent index descends into `children`. Returns `None` for an
/// out-of-range path (never panics).
fn node_at_path_mut<'a>(
    roots: &'a mut [OutlineNode],
    path: &[usize],
) -> Option<&'a mut OutlineNode> {
    let (first, rest) = path.split_first()?;
    let mut node = roots.get_mut(*first)?;
    for &i in rest {
        node = node.children.get_mut(i)?;
    }
    Some(node)
}

/// The plain text of a block (concatenated text leaves). Headings hold a single text leaf, but this
/// concatenates all leaves so a marked-run-split heading ("**bold** title") reads correctly. Pure.
fn block_plain_text(block: &BlockNode) -> String {
    let mut s = String::new();
    for c in &block.children {
        if let Child::Text(t) = c {
            s.push_str(&t.text.to_string());
        }
    }
    s
}

/// Carry forward user collapse state across a rebuild (RISK-004 / MC-004 / AC-006). For every node in
/// `new_roots` whose `block_id` was collapsed in `old_roots`, set its `collapsed` flag. Recurses into
/// children. A heading that no longer exists simply drops out (its collapse state is forgotten); a new
/// heading defaults to expanded.
pub fn carry_forward_collapse(
    new_roots: &mut [OutlineNode],
    collapsed_ids: &std::collections::HashSet<String>,
) {
    for node in new_roots.iter_mut() {
        if collapsed_ids.contains(&node.block_id) {
            node.collapsed = true;
        }
        carry_forward_collapse(&mut node.children, collapsed_ids);
    }
}

/// Collect the set of `block_id`s that are currently collapsed in a forest (recursively). Used to seed
/// the carry-forward set before a rebuild.
pub fn collect_collapsed_ids(roots: &[OutlineNode], out: &mut std::collections::HashSet<String>) {
    for node in roots {
        if node.collapsed {
            out.insert(node.block_id.clone());
        }
        collect_collapsed_ids(&node.children, out);
    }
}

/// Toggle the `collapsed` flag of the node with `block_id` anywhere in the forest (recursive). No-op if
/// not found.
pub fn toggle_collapsed(roots: &mut [OutlineNode], block_id: &str) {
    for node in roots.iter_mut() {
        if node.block_id == block_id {
            node.collapsed = !node.collapsed;
            return;
        }
        toggle_collapsed(&mut node.children, block_id);
    }
}
