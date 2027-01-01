//! Which edits make one undo step, and how an undone text is put back.

use std::convert::Infallible;
use std::time::{Duration, Instant};

use handshake_rich_document_model::history::UndoManager;
use handshake_rich_document_model::node::BlockNode;
use handshake_rich_document_model::position::DocPosition;
use handshake_rich_document_model::selection::Selection;

use crate::EditorSession;

/// MT-035 (E5 unified undo): the rich-text 500ms batching window (RISK-1 / MC-1). A rich-text doc
/// snapshot is a `serde_json::Value` clone of the whole block tree — O(n), so a per-keystroke undo
/// push on a large document would lag. This batcher coalesces rapid edits within
/// [`RICH_UNDO_BATCH_MS`] (500ms) into a SINGLE undo entry: `should_push` returns `true` only when
/// the window since the last pushed edit has elapsed (or the edit is the first), so N keystrokes in
/// the same window produce ONE undo entry, not N. The pane calls `should_push` before
/// [`push_rich_edit_undo`]; within a window it keeps mutating the SAME tail entry's `after` snapshot
/// instead (the caller updates the redo target). This is the standard typing-coalescing model VS
/// Code / ProseMirror use.
#[derive(Debug, Clone)]
pub struct RichUndoBatcher {
    last_push: Option<Instant>,
    window: Duration,
}

/// The rich-text undo batching window in milliseconds (RISK-1 / MC-1 contract: 500ms).
pub const RICH_UNDO_BATCH_MS: u64 = 500;

impl Default for RichUndoBatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl RichUndoBatcher {
    /// A batcher with the default 500ms window.
    pub fn new() -> Self {
        Self {
            last_push: None,
            window: Duration::from_millis(RICH_UNDO_BATCH_MS),
        }
    }

    /// True when a NEW undo entry should be pushed for an edit happening `at`: the first edit always
    /// pushes; a later edit pushes only when the window has elapsed since the last push (so rapid
    /// keystrokes coalesce into one entry — RISK-1). On a `true` result the batcher records `at` as
    /// the new last-push time.
    pub fn should_push(&mut self, at: Instant) -> bool {
        let push = match self.last_push {
            None => true,
            Some(prev) => at.duration_since(prev) >= self.window,
        };
        if push {
            self.last_push = Some(at);
        }
        push
    }

    /// Reset the window (e.g. after an explicit save / undo) so the next edit starts a fresh entry.
    pub fn reset(&mut self) {
        self.last_push = None;
    }
}

impl<V> EditorSession<V> {
    /// Adds an edit to the undo step that is running, or begins one. Returns whether a step began and the
    /// document at its start.
    pub fn batch_undo(&mut self, before: &serde_json::Value, now: Instant) -> (bool, serde_json::Value) {
        let begins = self.undo_batcher.should_push(now);
        if begins {
            self.undo_batch_before = Some(before.clone());
        }
        (begins, self.undo_batch_before.clone().unwrap_or_else(|| before.clone()))
    }

    /// Puts an earlier or later text back, with the caret at what changed.
    pub fn restore_snapshot(&mut self, snapshot: &serde_json::Value) {
        let Ok(target) = handshake_rich_document_model::doc_json::from_json_value(snapshot) else { return };
        let target = handshake_rich_editor_document_state::editable_document(target);
        let mut selection = self.selection.clone();
        let actor_id = self.actor_id.clone();
        let restored = self.edit_document(|document, history| {
            restore_with_caret_at_change(document, target, &mut selection, &actor_id);
            *history = UndoManager::new();
            Ok::<_, Infallible>(())
        });
        if restored.is_err() {
            return;
        }
        self.selection = selection;
        self.reveal_caret = true;
        // The caret may now stand behind an old "[[", "#" or "/": that opens no menu.
        self.menus_seen_revision =
            self.document_owner.current_context().ok().map(|context| context.edit_revision);
    }

    /// The text was undone or redone: the next edit begins its own step.
    pub fn undo_finished(&mut self) {
        self.undo_batcher.reset();
        self.undo_batch_before = None;
        self.mark_document_dirty();
        if let (Ok(document), Some(panel)) = (self.document_snapshot(), self.find_replace.as_mut()) {
            panel.rescan(&document);
        }
    }
}

/// Make `doc` equal to `target` and put the caret at what differs. `handshake_rich_formatting` knows that
/// place for its own undo, so it gets the whole change as one step to undo.
fn restore_with_caret_at_change(
    doc: &mut BlockNode,
    target: BlockNode,
    selection: &mut Selection,
    actor_id: &str,
) {
    use handshake_rich_document_model::transform::{ActorKind, Step, TransactionReceipt};
    use handshake_rich_formatting::{self, CommandContext, FormattingCommand};

    let remove = (0..doc.children.len())
        .rev()
        .map(|index| Step::DeleteNode { parent_path: Vec::new(), index });
    let insert = target.children.iter().enumerate().filter_map(|(index, child)| {
        let node = child.as_block()?.clone();
        Some(Step::InsertNode { parent_path: Vec::new(), index, node })
    });
    let mut change = UndoManager::new();
    change.push(TransactionReceipt {
        forward: Vec::new(),
        inverse: remove.chain(insert).collect(),
        actor_kind: ActorKind::Operator,
        actor_id: actor_id.to_owned(),
    });
    let mut context = CommandContext::new(doc, &mut change, selection, actor_id);
    if handshake_rich_formatting::dispatch(&mut context, &FormattingCommand::Undo).is_err() {
        *selection = Selection::caret(DocPosition::new(vec![0, 0], 0));
    }
    *doc = target;
}
