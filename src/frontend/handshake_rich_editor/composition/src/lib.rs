//! Input-method text of the note editor: shown at the caret while composed, inserted once on commit.

use handshake_rich_document_model::history::UndoManager;
use handshake_rich_document_model::node::BlockNode;
use handshake_rich_document_model::position::DocPosition;
use handshake_rich_document_model::selection::Selection;
use handshake_rich_document_model::transform::{
    apply_transaction, ActorKind, Step, Transaction,
};

/// The input-method event both editors take.
pub use handshake_code_editor_text_input::Composition;

/// The in-progress IME composition region. `anchor` is the caret position where the
/// composition began; `text` is the current preedit string shown (underlined) inline.
/// While composing, the preedit text is NOT part of the committed document model — it is
/// an overlay the renderer draws underlined and the model rope does not yet contain it.
/// This is the key to the double-insert guard: because preedit is overlay-only, a commit
/// simply inserts the committed text at the anchor; there is no preedit text in the rope
/// to remove. If a future pass writes preedit into the rope, [`clear_preedit_region`]
/// removes it before commit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreeditState {
    /// Where the composition started (the commit insert point). `Some` exactly while one is in progress.
    pub anchor: Option<DocPosition>,
    /// The current preedit (composition) text, shown underlined inline. Also empty during a composition,
    /// before its first text and after the operator deleted that text.
    pub text: String,
}

impl PreeditState {
    /// True while a composition is in progress, with or without text.
    pub fn is_active(&self) -> bool {
        self.anchor.is_some()
    }

    /// Reset to no active composition.
    pub fn clear(&mut self) {
        self.anchor = None;
        self.text.clear();
    }
}

/// The result of feeding one IME event, so the widget can request a repaint / update its
/// caret without re-reading the doc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImeOutcome {
    /// Composition started or the preedit text changed (redraw the underlined overlay).
    PreeditChanged,
    /// Text was committed into the document (the rope changed; push undo done).
    Committed,
    /// Composition ended with no commit (preedit cleared).
    Cleared,
    /// The event was not an IME event we handle (no-op).
    Ignored,
}

/// The mutable state an IME pass drives.
pub struct ImeContext<'a> {
    pub doc: &'a mut BlockNode,
    pub selection: &'a mut Selection,
    pub undo: &'a mut UndoManager,
    pub preedit: &'a mut PreeditState,
    pub actor_id: &'a str,
}

/// The caret head position used as the composition anchor / commit insert point.
fn head(sel: &Selection) -> DocPosition {
    match sel {
        Selection::Text { head, .. } => head.clone(),
        Selection::Node { .. } => DocPosition::new(vec![0, 0], 0),
    }
}

/// Handle one [`Composition`].
///
/// - `Enabled`  -> begin a composition anchored at the caret (no rope change). On macOS it only says that an
///   input method is on, so there the first `Preedit` begins the composition.
/// - `Preedit(s)` -> update the overlay preedit text (no rope change; double-insert safe).
/// - `Commit(s)`  -> CLEAR the preedit region, then insert `s` at the anchor, push undo,
///   and advance the caret past it.
/// - `Disabled` -> clear the composition (no rope change).
pub fn handle_ime_event(ctx: &mut ImeContext<'_>, event: &Composition) -> ImeOutcome {
    handle_platform_ime_event(ctx, event, !cfg!(target_os = "macos"))
}

fn handle_platform_ime_event(
    ctx: &mut ImeContext<'_>,
    event: &Composition,
    enabled_begins_composition: bool,
) -> ImeOutcome {
    match event {
        Composition::Enabled if !enabled_begins_composition => ImeOutcome::Ignored,
        Composition::Enabled => {
            ctx.preedit.anchor = Some(head(ctx.selection));
            ctx.preedit.text.clear();
            ImeOutcome::PreeditChanged
        }
        Composition::Preedit { text: s, .. } => {
            if ctx.preedit.anchor.is_none() {
                // A Preedit without a preceding Enabled (some platforms): anchor now.
                ctx.preedit.anchor = Some(head(ctx.selection));
            }
            ctx.preedit.text = s.clone();
            ImeOutcome::PreeditChanged
        }
        Composition::Commit(s) => {
            // RISK-2 / MC-002: clear the preedit region BEFORE applying the commit so the
            // preedit characters and the commit can never both land. Preedit is
            // overlay-only here, so clearing is just dropping the overlay; the helper is
            // defensive for a future in-rope preedit.
            let anchor = clear_preedit_region(ctx);
            commit_text(ctx, &anchor, s)
        }
        Composition::Cancel | Composition::Disabled => {
            ctx.preedit.clear();
            ImeOutcome::Cleared
        }
    }
}

/// Clear the current preedit overlay and return the composition anchor (the commit insert
/// point). If preedit text had been written into the rope (it is not in this MT), this is
/// where it would be removed first. Returns the caret head when no anchor was recorded.
fn clear_preedit_region(ctx: &mut ImeContext<'_>) -> DocPosition {
    let anchor = ctx
        .preedit
        .anchor
        .clone()
        .unwrap_or_else(|| head(ctx.selection));
    ctx.preedit.clear();
    anchor
}

/// Insert the committed `text` at `anchor`, push the undo receipt, and collapse the caret
/// just after it. The offset is clamped to the leaf length (caret-bound discipline).
fn commit_text(ctx: &mut ImeContext<'_>, anchor: &DocPosition, text: &str) -> ImeOutcome {
    if text.is_empty() {
        return ImeOutcome::Cleared;
    }
    let len = leaf_len(ctx.doc, anchor);
    let offset = anchor.char_offset.min(len);
    let tx = Transaction::new(
        vec![Step::InsertText {
            path: anchor.path.clone(),
            char_offset: offset,
            text: text.to_string(),
        }],
        ActorKind::Operator,
        ctx.actor_id,
    );
    match apply_transaction(ctx.doc, tx) {
        Ok(receipt) => {
            ctx.undo.push(receipt);
            let new_off = offset + text.chars().count();
            *ctx.selection = Selection::caret(DocPosition::new(anchor.path.clone(), new_off));
            ImeOutcome::Committed
        }
        Err(_) => ImeOutcome::Cleared,
    }
}

/// The char length of the text leaf addressed by `pos.path`.
fn leaf_len(doc: &BlockNode, pos: &DocPosition) -> usize {
    let Some((leaf_idx, block_path)) = pos.path.split_last() else {
        return 0;
    };
    let mut node = doc;
    for &idx in block_path {
        match node.children.get(idx).and_then(|c| c.as_block()) {
            Some(b) => node = b,
            None => return 0,
        }
    }
    node.children
        .get(*leaf_idx)
        .and_then(|c| c.as_text())
        .map(|l| l.text.len_chars())
        .unwrap_or(0)
}
