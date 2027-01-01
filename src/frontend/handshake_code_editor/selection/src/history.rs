//! Going back to where the cursors were, without changing the text.

use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::CursorSet;

use crate::Selections;

const KEPT: usize = 200;

#[derive(Debug, Default)]
pub(crate) struct History {
    revision: u64,
    /// The cursors of the last call, `None` before the first.
    seen: Option<CursorSet>,
    past: Vec<CursorSet>,
    future: Vec<CursorSet>,
}

impl Selections {
    /// Call this after every handled input. Notices by itself whether the cursors moved; a new text revision
    /// starts the history again, because the old places belong to another text.
    pub fn note_cursors(&mut self, revision: u64) {
        if self.is_dragging() {
            return;
        }
        let history = &mut self.history;
        if history.revision != revision {
            history.past.clear();
            history.future.clear();
        } else if let Some(seen) = history.seen.take().filter(|seen| *seen != self.cursors) {
            history.past.push(seen);
            history.future.clear();
            let spare = history.past.len().saturating_sub(KEPT);
            history.past.drain(..spare);
        }
        history.revision = revision;
        history.seen = Some(self.cursors.clone());
    }

    /// Ctrl+U. Returns whether the cursors moved.
    pub fn undo_cursors(&mut self, buffer: &TextBuffer) -> bool {
        let Some(before) = self.history.past.pop() else {
            return false;
        };
        self.history.future.push(self.cursors.clone());
        self.put_back(before, buffer);
        true
    }

    pub fn redo_cursors(&mut self, buffer: &TextBuffer) -> bool {
        let Some(after) = self.history.future.pop() else {
            return false;
        };
        self.history.past.push(self.cursors.clone());
        self.put_back(after, buffer);
        true
    }

    fn put_back(&mut self, mut cursors: CursorSet, buffer: &TextBuffer) {
        cursors.normalize(buffer);
        self.history.seen = Some(cursors.clone());
        self.cursors = cursors;
    }
}
