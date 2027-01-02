use std::borrow::Cow;

use document_state::{EditKind, UndoQueue};
use handshake_code_editor_highlight::Edit;
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::CursorSet;

/// The text at one moment. A copy shares its storage with the others.
#[derive(Clone)]
pub(crate) struct Snapshot {
    pub text: TextBuffer,
    /// The cursors of the view that made the change.
    pub cursors: Option<CursorSet>,
    /// The number of this text. Undo and redo bring it back.
    pub version: u64,
}

struct Step {
    before: Snapshot,
    after: Snapshot,
    edits: Vec<Edit>,
}

#[derive(Default)]
pub(crate) struct History {
    /// Decides which edits are one step.
    queue: UndoQueue<Snapshot>,
    done: Vec<Step>,
    undone: Vec<Step>,
}

impl History {
    /// Whether the edit joined the step before it.
    pub fn record(
        &mut self,
        before: Snapshot,
        after: Snapshot,
        what: impl Into<Cow<'static, str>>,
        kind: EditKind,
        edits: &[Edit],
    ) -> bool {
        let moved = self.done.last().is_some_and(|last| last.after.cursors != before.cursors);
        if moved || !self.undone.is_empty() {
            self.queue.break_batch();
        }
        self.undone.clear();
        self.queue.record_kind(before, after, what, kind);
        let mut joined = false;
        while let Some(step) = self.queue.take_next() {
            match self.done.last_mut().filter(|_| step.replace_tail) {
                Some(last) => {
                    joined = true;
                    last.after = step.after;
                    last.edits.extend_from_slice(edits);
                }
                None => self.done.push(Step { before: step.before, after: step.after, edits: edits.to_vec() }),
            }
        }
        joined
    }

    /// Only the last step is kept, to see what joins it: the history is somewhere else.
    pub fn keep_last(&mut self) {
        let older = self.done.len().saturating_sub(1);
        self.done.drain(..older);
    }

    /// The next typed text is a step of its own.
    pub fn pause(&mut self) {
        self.queue.break_batch();
    }

    /// One step back: the text to put back, and the edits that lead to it from the text of now.
    pub fn undo(&mut self) -> Option<(Snapshot, Vec<Edit>)> {
        let step = self.done.pop()?;
        self.queue.break_batch();
        let back = |edit: &Edit| Edit { start: edit.start, old_end: edit.new_end, new_end: edit.old_end };
        let answer = (step.before.clone(), step.edits.iter().rev().map(back).collect());
        self.undone.push(step);
        Some(answer)
    }

    pub fn redo(&mut self) -> Option<(Snapshot, Vec<Edit>)> {
        let step = self.undone.pop()?;
        self.queue.break_batch();
        let answer = (step.after.clone(), step.edits.clone());
        self.done.push(step);
        Some(answer)
    }
}
