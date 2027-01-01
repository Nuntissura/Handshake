//! Slash-command executor: dispatch a selected command to the right MT handler
//! (WP-KERNEL-012 MT-016).
//!
//! [`execute_slash_command`] is the single entry the menu calls when the operator selects a
//! command (Enter or click). It:
//!   1. REMOVES the `/`+filter trigger text from the doc, computing the delete range from the
//!      SNAPSHOTTED trigger position + filter length in [`super::SlashMenuState`] — NOT a
//!      live (possibly stale) selection (red-team RISK-3 / MC-003);
//!   2. dispatches the command's [`super::registry::SlashAction`] to the correct existing
//!      handler:
//!      - `SetBlock`  -> MT-013 `formatting::commands::set_block_kind` (via `dispatch`),
//!      - `InsertNode(block)` -> a transactional MT-011 `Step::InsertNode` (undoable),
//!      - `OpenEmbedPrompt` / `OpenTransclusionPrompt` / `OpenManualInsertPrompt` -> open a
//!        modal prompt (the deferred-confirm path returns [`SlashExecOutcome::OpenPrompt`]),
//!      - `OpenWikilinkAutocomplete` -> return [`SlashExecOutcome::OpenWikilinkAutocomplete`]
//!        so the widget activates the MT-015 autocomplete state at the caret,
//!      - `InsertTemplate` -> parse the const DocJson snippet and insert its blocks.
//!
//! ## Transactionality (MT-020 inline-atom undo rewire)
//!
//! EVERY insert path here goes through the MT-011 transaction system (atomic + undoable):
//! `SetBlock` and `InsertNode(block)` via `Step::InsertNode`, and the embed/transclusion/
//! code-ref inline-atom inserts via the MT-020 `Step::InsertInlineChild` (the transform-
//! completeness fix the KERNEL_BUILDER gate carried from MT-015/MT-016 to MT-020). An atom
//! insert pushes ONE receipt onto the caller's `UndoManager`, so Ctrl+Z removes the atom (and
//! its trailing caret-host leaf) exactly — no direct children mutation bypasses the undo system.
//!
//! The trigger-text removal is ALWAYS a transactional `DeleteText` (it edits a text leaf, a
//! shape MT-011 fully supports), so the `/`+filter removal is undoable for every path.

use crate::rich_editor::document_model::history::UndoManager;
use crate::rich_editor::document_model::node::{
    BlockNode, Child, HsLinkNode, NodeKind, TextLeaf, TransclusionNode,
};
use crate::rich_editor::document_model::position::DocPosition;
use crate::rich_editor::document_model::selection::Selection;
use crate::rich_editor::document_model::transform::{
    apply_transaction, ActorKind, Step, Transaction,
};
use crate::rich_editor::formatting::commands::{self, CommandContext};

use super::registry::{EmbedKind, SlashAction, SlashCommand, TemplateId};
use super::{SlashMenuState, SlashPrompt, SlashPromptKind};

/// What the widget must do after [`execute_slash_command`] runs. Most commands complete the
/// edit immediately (`Done`); the prompt commands need a follow-up modal (`OpenPrompt`); the
/// wikilink command activates the MT-015 autocomplete (`OpenWikilinkAutocomplete`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashExecOutcome {
    /// The command ran and the menu should close. Carries `true` when the doc actually
    /// changed (so a no-op guard-rejected command is reported honestly).
    Done { changed: bool },
    /// A prompt modal must open with this state (embed/transclusion/manual insert). The
    /// `/`+filter trigger text has ALREADY been removed; the menu's list is hidden while the
    /// prompt is active (the menu stays `Some` carrying the prompt).
    OpenPrompt(SlashPrompt),
    /// Activate the MT-015 wikilink autocomplete at the caret. The `/`+filter trigger text
    /// has already been removed and a `[[` has been inserted so the autocomplete opens. The
    /// widget closes the slash menu and lets the existing autocomplete refresh take over.
    OpenWikilinkAutocomplete,
    /// WP-KERNEL-012 MT-034: open the code-symbol search dialog (`/code-ref`). The `/`+filter
    /// trigger text has already been removed; the widget opens the `code-symbol-search` dialog,
    /// fuzzy-searches code symbols, and on select calls [`insert_code_ref_atom`] to insert a
    /// `code`-kind `hsLink` atom at the caret.
    OpenCodeSymbolSearch,
}

/// The mutable editor state the executor drives (the same borrow shape the formatting command
/// layer + input handler use). `actor_id` threads transaction provenance.
pub struct SlashExecContext<'a> {
    /// The document being edited (the `doc` root).
    pub doc: &'a mut BlockNode,
    /// The undo/redo history (receipts pushed on each transactional step).
    pub history: &'a mut UndoManager,
    /// The current selection; the executor moves the caret after inserting.
    pub selection: &'a mut Selection,
    /// Actor id for transaction provenance.
    pub actor_id: &'a str,
}

/// Execute the selected `command` against the editor state, having first removed the
/// `/`+filter trigger text using the snapshot in `menu`. Returns the [`SlashExecOutcome`] the
/// widget acts on.
pub fn execute_slash_command(
    ctx: &mut SlashExecContext<'_>,
    menu: &SlashMenuState,
    command: &SlashCommand,
) -> SlashExecOutcome {
    execute_slash_command_inner(ctx, menu, command, true)
}

/// Execute a command selected from the explicit toolbar/AccessKit picker. Unlike a typed `/` trigger,
/// this path has no trigger text to remove; the current caret remains the insertion anchor.
pub fn execute_slash_command_without_trigger(
    ctx: &mut SlashExecContext<'_>,
    menu: &SlashMenuState,
    command: &SlashCommand,
) -> SlashExecOutcome {
    execute_slash_command_inner(ctx, menu, command, false)
}

fn execute_slash_command_inner(
    ctx: &mut SlashExecContext<'_>,
    menu: &SlashMenuState,
    command: &SlashCommand,
    remove_trigger: bool,
) -> SlashExecOutcome {
    // 1) Remove the `/`+filter trigger text (RISK-3 snapshot): delete
    //    [trigger_char, trigger_char + trigger_delete_len) from the trigger leaf. This is a
    //    transactional DeleteText so it is undoable. After removal the caret sits at
    //    trigger_char (where the `/` was), which is where new content lands.
    let removed = remove_trigger && remove_trigger_text_tx(ctx, menu);

    // 2) Dispatch the action.
    match command.action {
        SlashAction::SetParagraph => {
            let changed = set_block_command(ctx, commands::FormattingCommand::SetParagraph);
            SlashExecOutcome::Done {
                changed: changed || removed,
            }
        }
        SlashAction::SetHeading(level) => {
            let changed = set_block_command(ctx, commands::FormattingCommand::SetHeading(level));
            SlashExecOutcome::Done {
                changed: changed || removed,
            }
        }
        SlashAction::InsertNode(builder) => {
            let node = builder();
            let changed = insert_block_after_caret(ctx, node);
            SlashExecOutcome::Done {
                changed: changed || removed,
            }
        }
        SlashAction::OpenEmbedPrompt(kind) => {
            SlashExecOutcome::OpenPrompt(SlashPrompt::new(SlashPromptKind::Embed(kind)))
        }
        SlashAction::OpenTransclusionPrompt => {
            SlashExecOutcome::OpenPrompt(SlashPrompt::new(SlashPromptKind::Transclusion))
        }
        SlashAction::OpenManualInsertPrompt => {
            SlashExecOutcome::OpenPrompt(SlashPrompt::new(SlashPromptKind::ManualInsert))
        }
        SlashAction::OpenWikilinkAutocomplete => {
            // Insert a `[[` at the caret so the MT-015 autocomplete trigger fires; the widget
            // then opens the autocomplete popup (reusing MT-015's refresh path). This is a
            // transactional InsertText (a text-leaf edit MT-011 supports).
            insert_text_at_caret(ctx, "[[");
            SlashExecOutcome::OpenWikilinkAutocomplete
        }
        SlashAction::OpenCodeSymbolSearch => {
            // MT-034: the `/`+filter trigger text is already removed (the caret sits where the `/`
            // was, ready for the inserted code-ref atom). Signal the widget to open the code-symbol
            // search dialog; the actual atom insert happens on select via `insert_code_ref_atom`.
            SlashExecOutcome::OpenCodeSymbolSearch
        }
        SlashAction::InsertTemplate(tid) => {
            let changed = insert_template(ctx, tid);
            SlashExecOutcome::Done {
                changed: changed || removed,
            }
        }
    }
}

/// Confirm a prompt modal's input into the document (the deferred path for
/// embed/transclusion/manual insert). Returns `true` when the insert happened (a blank /
/// invalid input is a no-op that the caller surfaces as a still-open prompt or a close).
pub fn confirm_prompt(ctx: &mut SlashExecContext<'_>, prompt: &SlashPrompt) -> bool {
    let trimmed = prompt.input.trim();
    if trimmed.is_empty() {
        return false; // blank input -> nothing inserted (caller keeps/abandons the modal).
    }
    match prompt.kind {
        SlashPromptKind::Embed(kind) => insert_embed_atom(ctx, kind, trimmed),
        SlashPromptKind::Transclusion => insert_transclusion_atom(ctx, trimmed),
        SlashPromptKind::ManualInsert => insert_manual_node(ctx, trimmed),
    }
}

// ── trigger-text removal (RISK-3 / MC-003) ───────────────────────────────────────────────

/// Remove the `/`+filter trigger text from the trigger leaf, transactionally. Computes the
/// delete range from the SNAPSHOTTED `menu.trigger_char` + `menu.trigger_delete_len()`, NOT
/// from the live selection (so it never deletes more than the operator typed). Places the
/// caret at `trigger_char` (where the `/` was). Returns `true` when a delete was applied.
fn remove_trigger_text_tx(ctx: &mut SlashExecContext<'_>, menu: &SlashMenuState) -> bool {
    let start = menu.trigger_char;
    let end = start + menu.trigger_delete_len();
    // Clamp to the leaf length defensively so a stale snapshot cannot over-delete.
    let leaf_len = leaf_len_at(ctx.doc, &menu.trigger_leaf_path);
    let start = start.min(leaf_len);
    let end = end.min(leaf_len).max(start);
    if end == start {
        // Nothing to remove (e.g. the `/` was already gone); still park the caret at start.
        *ctx.selection = Selection::caret(DocPosition::new(menu.trigger_leaf_path.clone(), start));
        return false;
    }
    let tx = Transaction::new(
        vec![Step::DeleteText {
            path: menu.trigger_leaf_path.clone(),
            start,
            end,
        }],
        ActorKind::Operator,
        ctx.actor_id,
    );
    match apply_transaction(ctx.doc, tx) {
        Ok(receipt) => {
            ctx.history.push(receipt);
            *ctx.selection =
                Selection::caret(DocPosition::new(menu.trigger_leaf_path.clone(), start));
            true
        }
        Err(_) => false,
    }
}

// ── block dispatch (MT-013 reuse) ────────────────────────────────────────────────────────

/// Run a block-conversion MT-013 command (`SetParagraph` / `SetHeading`) against the caret's
/// block (idempotent SET). Returns `true` when the block changed. A guard rejection (e.g. the
/// caret is in a list/table cell where conversion is illegal) is reported as `false`, not a
/// panic. The MT-013 `SetHeading` clamps the level into 1..=3 itself.
fn set_block_command(ctx: &mut SlashExecContext<'_>, cmd: commands::FormattingCommand) -> bool {
    let before = ctx.doc.clone();
    let mut cctx = CommandContext::new(ctx.doc, ctx.history, ctx.selection, ctx.actor_id);
    let ran = commands::dispatch(&mut cctx, &cmd).is_ok();
    ran && before != *ctx.doc
}

/// Insert `node` as a new sibling block immediately AFTER the caret's block, via a
/// transactional MT-011 `Step::InsertNode` (atomic + undoable). Moves the caret to the start
/// of the inserted block's first inline-content leaf when it has one (else leaves it at the
/// trigger position). Returns `true` when the insert applied.
fn insert_block_after_caret(ctx: &mut SlashExecContext<'_>, node: BlockNode) -> bool {
    let Some((parent_path, index)) = caret_block_parent_and_index(ctx.selection) else {
        return false;
    };
    let insert_at = index + 1;
    let inserted_kind = node.kind;
    let tx = Transaction::new(
        vec![Step::InsertNode {
            parent_path: parent_path.clone(),
            index: insert_at,
            node,
        }],
        ActorKind::Operator,
        ctx.actor_id,
    );
    match apply_transaction(ctx.doc, tx) {
        Ok(receipt) => {
            ctx.history.push(receipt);
            move_caret_into_inserted(ctx, &parent_path, insert_at, inserted_kind);
            true
        }
        Err(_) => false,
    }
}

/// Parse a template's const DocJson snippet and insert ALL its top-level blocks after the
/// caret's block, in order, via one transaction (atomic: either all blocks insert or none).
/// Returns `true` when at least one block was inserted.
fn insert_template(ctx: &mut SlashExecContext<'_>, tid: TemplateId) -> bool {
    let doc = match crate::rich_editor::document_model::doc_json::from_json_string(tid.doc_json()) {
        Ok(d) => d,
        Err(_) => return false, // a malformed const template would be a build-time bug.
    };
    let blocks = super::doc_block_children(&doc);
    if blocks.is_empty() {
        return false;
    }
    insert_blocks_after_caret(ctx, blocks)
}

/// Insert a manual raw node JSON: parse it as either a bare `{type:"doc",content:[…]}` (then
/// insert its block children) or a single bare block node (then insert that one block). The
/// advanced swarm-agent surface. Returns `true` when at least one block was inserted; a
/// non-block / unparseable input is a no-op (false).
fn insert_manual_node(ctx: &mut SlashExecContext<'_>, json: &str) -> bool {
    use crate::rich_editor::document_model::doc_json::{from_json_string, from_json_value};
    // Try a full doc first (the model only exposes a doc-rooted parser publicly).
    if let Ok(doc) = from_json_string(json) {
        let blocks = super::doc_block_children(&doc);
        if !blocks.is_empty() {
            return insert_blocks_after_caret(ctx, blocks);
        }
    }
    // Else try wrapping a single bare block node in a doc and parsing that, so an agent can
    // paste a `{type:"paragraph",…}` directly.
    let wrapped = format!(r#"{{"type":"doc","content":[{json}]}}"#);
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&wrapped) {
        if let Ok(doc) = from_json_value(&value) {
            let blocks = super::doc_block_children(&doc);
            if !blocks.is_empty() {
                return insert_blocks_after_caret(ctx, blocks);
            }
        }
    }
    false
}

/// Insert a sequence of blocks after the caret's block in ONE transaction (each at a
/// successive index after the caret), so a multi-block template is atomic + a single undo.
/// Moves the caret into the FIRST inserted block.
fn insert_blocks_after_caret(ctx: &mut SlashExecContext<'_>, blocks: Vec<BlockNode>) -> bool {
    let Some((parent_path, index)) = caret_block_parent_and_index(ctx.selection) else {
        return false;
    };
    let first_kind = blocks.first().map(|b| b.kind);
    let mut steps = Vec::with_capacity(blocks.len());
    for (i, node) in blocks.into_iter().enumerate() {
        steps.push(Step::InsertNode {
            parent_path: parent_path.clone(),
            index: index + 1 + i,
            node,
        });
    }
    if steps.is_empty() {
        return false;
    }
    let tx = Transaction::new(steps, ActorKind::Operator, ctx.actor_id);
    match apply_transaction(ctx.doc, tx) {
        Ok(receipt) => {
            ctx.history.push(receipt);
            if let Some(kind) = first_kind {
                move_caret_into_inserted(ctx, &parent_path, index + 1, kind);
            }
            true
        }
        Err(_) => false,
    }
}

// ── inline-atom inserts (MT-020 rewire: transactional Step::InsertInlineChild) ───────────

/// Insert a CKC media-embed `hsLink` atom (the MT-014 node shape: `ref_kind` ∈
/// {images,slideshow,album,video}, `ref_value` = the asset id(s)) as an inline atom after the
/// caret's text leaf, via the transactional [`insert_inline_atom`] (MT-020: atomic + undoable,
/// like the trigger-text removal before it). Returns `true` when inserted.
fn insert_embed_atom(ctx: &mut SlashExecContext<'_>, kind: EmbedKind, ref_value: &str) -> bool {
    let link = HsLinkNode::new(kind.ref_kind(), ref_value.to_string(), String::new());
    insert_inline_atom(ctx, Child::HsLink(link))
}

/// Insert a `loomTransclusion` atom (MT-015) referencing `ref_value` as an inline atom after
/// the caret's text leaf. Returns `true` when inserted.
fn insert_transclusion_atom(ctx: &mut SlashExecContext<'_>, ref_value: &str) -> bool {
    insert_inline_atom(
        ctx,
        Child::Transclusion(TransclusionNode::new(ref_value.to_string())),
    )
}

/// WP-KERNEL-012 MT-034: insert a CODE cross-reference `hsLink` atom at the caret (the `/code-ref`
/// select path). The atom is `ref_kind="code"` (the discriminator the note->code `open-code-symbol`
/// dispatch keys on), `ref_value=symbol_entity_id` (the backend resolution key `resolve_code_ref`
/// uses), `label=display_name` (the human chip text). It is the SAME `hsLink` node MT-014/MT-015
/// render — NOT an invented `code_ref` node — so it ROUND-TRIPS the backend `content_json` (AC-1) and
/// the backend backlink indexer picks up `ref_value`. Returns `true` when inserted.
pub fn insert_code_ref_atom(
    ctx: &mut SlashExecContext<'_>,
    symbol_entity_id: &str,
    display_name: &str,
) -> bool {
    let link = HsLinkNode::new(
        crate::interop::cross_ref::CODE_REF_KIND,
        symbol_entity_id.to_string(),
        display_name.to_string(),
    );
    insert_inline_atom(ctx, Child::HsLink(link))
}

/// Insert one exact wikilink supplied by the canonical rich-editor action payload. This is the
/// non-transient counterpart to autocomplete confirmation: it builds the same persisted `hsLink`
/// model node and reuses the same transactional inline-atom insertion path.
pub fn insert_exact_wikilink(
    ctx: &mut SlashExecContext<'_>,
    ref_kind: &str,
    ref_value: &str,
    label: &str,
) -> bool {
    if ref_kind.trim().is_empty() || ref_value.trim().is_empty() {
        return false;
    }
    let normalized_kind = ref_kind.trim().to_lowercase();
    let kinds = crate::rich_editor::wikilinks::parser::wikilink_kind_by_prefix();
    let canonical_prefix = if kinds.contains_key(normalized_kind.as_str()) {
        normalized_kind.as_str()
    } else {
        let Some(prefix) = kinds.iter().find_map(|(&prefix, &backend_kind)| {
            (backend_kind == normalized_kind.as_str()).then_some(prefix)
        }) else {
            return false;
        };
        prefix
    };
    let parsed = crate::rich_editor::wikilinks::parser::classify_wikilink(
        canonical_prefix,
        ref_value,
        (!label.trim().is_empty()).then_some(label),
    );
    if !parsed.resolved {
        return false;
    }
    insert_inline_atom(ctx, Child::HsLink(parsed.to_hs_link()))
}

/// Insert one code block supplied by the canonical rich-editor action payload. The block is built in
/// the same model shape as the `/code-block` registry command and inserted through the executor's
/// existing transactional block path; payload `code` and optional `language` are preserved exactly.
pub fn insert_exact_code_block(ctx: &mut SlashExecContext<'_>, language: &str, code: &str) -> bool {
    let mut block =
        BlockNode::with_children(NodeKind::CodeBlock, vec![Child::Text(TextLeaf::new(code))]);
    if !language.is_empty() {
        block.attrs.insert(
            "language".to_owned(),
            serde_json::Value::String(language.to_owned()),
        );
    }
    insert_block_after_caret(ctx, block)
}

/// Insert `atom` (an `hsLink` or `loomTransclusion` inline atom) immediately AFTER the caret's
/// text leaf, mirroring `wikilinks::confirm::confirm_wikilink`'s insert mechanics (a paragraph
/// holds a flat list of text runs + inline atoms; insert as a sibling, then ensure a trailing
/// text leaf hosts the caret). MT-020 rewire: the insert (plus the optional trailing caret-host
/// leaf) is ONE transactional [`Step::InsertInlineChild`] batch applied via [`apply_transaction`]
/// and pushed onto `ctx.history`, so Ctrl+Z removes the atom exactly — the direct children
/// mutation that bypassed the undo manager is gone. Returns `true` when inserted (on any
/// transform/schema failure the doc is rolled back untouched and nothing is pushed).
fn insert_inline_atom(ctx: &mut SlashExecContext<'_>, atom: Child) -> bool {
    let Selection::Text { head, .. } = ctx.selection.clone() else {
        return false;
    };
    let Some((leaf_idx, parent_path)) = head.path.split_last() else {
        return false;
    };
    // Pre-state facts: the caret leaf must exist; the child CURRENTLY following it decides whether
    // a trailing caret-host text leaf is needed (the same rule confirm_wikilink uses).
    let needs_trailing = {
        let Some(parent) = block_at(ctx.doc, parent_path) else {
            return false;
        };
        if *leaf_idx >= parent.children.len() {
            return false;
        }
        parent
            .children
            .get(*leaf_idx + 1)
            .map(|c| c.as_text().is_none())
            .unwrap_or(true)
    };
    let insert_at = *leaf_idx + 1;
    let trailing_idx = insert_at + 1;
    let mut steps = vec![Step::InsertInlineChild {
        parent_path: parent_path.to_vec(),
        index: insert_at,
        child: atom,
    }];
    if needs_trailing {
        steps.push(Step::InsertInlineChild {
            parent_path: parent_path.to_vec(),
            index: trailing_idx,
            child: Child::Text(TextLeaf::new("")),
        });
    }
    let tx = Transaction::new(steps, ActorKind::Operator, ctx.actor_id);
    match apply_transaction(ctx.doc, tx) {
        Ok(receipt) => {
            ctx.history.push(receipt);
            let mut caret_path = parent_path.to_vec();
            caret_path.push(trailing_idx);
            *ctx.selection = Selection::caret(DocPosition::new(caret_path, 0));
            true
        }
        Err(_) => false,
    }
}

/// Insert `text` at the caret transactionally (used by `OpenWikilinkAutocomplete` to type the
/// `[[` that opens the MT-015 autocomplete). Moves the caret past the inserted text.
fn insert_text_at_caret(ctx: &mut SlashExecContext<'_>, text: &str) -> bool {
    let Selection::Text { head, .. } = ctx.selection.clone() else {
        return false;
    };
    let len = leaf_len_at(ctx.doc, &head.path);
    let offset = head.char_offset.min(len);
    let tx = Transaction::new(
        vec![Step::InsertText {
            path: head.path.clone(),
            char_offset: offset,
            text: text.to_string(),
        }],
        ActorKind::Operator,
        ctx.actor_id,
    );
    match apply_transaction(ctx.doc, tx) {
        Ok(receipt) => {
            ctx.history.push(receipt);
            let new_off = offset + text.chars().count();
            *ctx.selection = Selection::caret(DocPosition::new(head.path, new_off));
            true
        }
        Err(_) => false,
    }
}

// ── caret / path helpers ─────────────────────────────────────────────────────────────────

/// The caret block's (parent_path, index) — the parent block path and the caret block's index
/// within it — so an InsertNode can target the position right after the caret block. `None`
/// for a node selection or a too-short path.
fn caret_block_parent_and_index(selection: &Selection) -> Option<(Vec<usize>, usize)> {
    let Selection::Text { head, .. } = selection else {
        return None;
    };
    // The block path is the head path with the final text-leaf index dropped.
    if head.path.len() < 2 {
        // A top-level block leaf path is [block_idx, leaf_idx]; its block path is [block_idx],
        // whose parent is the doc root [] at index block_idx. A shorter path has no caret block.
        if head.path.len() == 1 {
            return Some((Vec::new(), head.path[0]));
        }
        return None;
    }
    let block_path = &head.path[..head.path.len() - 1];
    let (index, parent) = block_path.split_last()?;
    Some((parent.to_vec(), *index))
}

/// After inserting a block at `parent_path[insert_at]`, move the caret to the start of its
/// first inline-content (paragraph/heading) leaf so the operator can immediately type into the
/// new block. For a structural insert (list/table/quote/code) the caret descends into the first
/// editable leaf; for an atom block (horizontal rule) it stays put (no inline content).
fn move_caret_into_inserted(
    ctx: &mut SlashExecContext<'_>,
    parent_path: &[usize],
    insert_at: usize,
    kind: NodeKind,
) {
    // A horizontal rule (atom) has no caret interior — leave the caret where the trigger was.
    if kind.is_atom() {
        return;
    }
    let mut block_path = parent_path.to_vec();
    block_path.push(insert_at);
    if let Some(caret_path) = first_inline_leaf_path(ctx.doc, &block_path) {
        *ctx.selection = Selection::caret(DocPosition::new(caret_path, 0));
    }
}

/// Walk into the block at `block_path` to find the path of its FIRST inline-content text leaf
/// (descending through list/table/quote containers to the first paragraph/heading's text leaf).
/// Returns the full leaf path, or `None` when the block has no inline-content descendant.
fn first_inline_leaf_path(doc: &BlockNode, block_path: &[usize]) -> Option<Vec<usize>> {
    let block = block_at(doc, block_path)?;
    descend_to_inline_leaf(block, block_path.to_vec())
}

/// Recursive helper for [`first_inline_leaf_path`].
fn descend_to_inline_leaf(block: &BlockNode, mut path: Vec<usize>) -> Option<Vec<usize>> {
    if block.kind.holds_inline_content() {
        // Find the first text-leaf child.
        for (i, child) in block.children.iter().enumerate() {
            if child.as_text().is_some() {
                path.push(i);
                return Some(path);
            }
        }
        return None;
    }
    // A container: descend into the first block child.
    for (i, child) in block.children.iter().enumerate() {
        if let Some(b) = child.as_block() {
            let mut child_path = path.clone();
            child_path.push(i);
            if let Some(found) = descend_to_inline_leaf(b, child_path) {
                return Some(found);
            }
        }
    }
    None
}

/// The char length of the text leaf addressed by `path` (its last element is the leaf index).
fn leaf_len_at(doc: &BlockNode, path: &[usize]) -> usize {
    let Some((leaf_idx, block_path)) = path.split_last() else {
        return 0;
    };
    let Some(block) = block_at(doc, block_path) else {
        return 0;
    };
    block
        .children
        .get(*leaf_idx)
        .and_then(Child::as_text)
        .map(|t| t.text.len_chars())
        .unwrap_or(0)
}

/// Resolve a block `path` to a shared block reference (empty path = the doc root).
fn block_at<'a>(doc: &'a BlockNode, path: &[usize]) -> Option<&'a BlockNode> {
    let mut node = doc;
    for &idx in path {
        node = node.children.get(idx)?.as_block()?;
    }
    Some(node)
}
