//! The selections of the Handshake code editor: its cursors, the mouse and the commands that change them.
//!
//! Cursor arithmetic, Unicode handling and overlap rules belong to `handshake_text_mechanics`. This crate owns
//! the state and the editor commands that combine them. The host keeps hit testing, its locks, and what follows
//! a change of the text.

mod box_drag;
mod carets;
mod columns;
mod expand;
mod history;
pub mod lines;
mod occurrences;
mod pointer;

pub use box_drag::{BoxBounds, BoxSelectionDrag, DragModifiers, LineColumn};
pub use columns::ColumnStep;
pub use pointer::ClickStreak;

use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::{Cursor, CursorSet, MoveDir};

#[derive(Debug)]
pub struct Selections {
    pub cursors: CursorSet,
    pub box_drag: BoxSelectionDrag,
    /// Presses in quick succession on one spot.
    pub clicks: ClickStreak,
    /// Column selection mode, with the width of a tab. The mouse and growing by arrow key then select columns.
    pub column_mode: Option<usize>,
    /// A selection the mouse is dragging.
    drag: Option<pointer::PointerDrag>,
    search: Option<occurrences::Search>,
    block: Option<columns::Block>,
    steps: expand::Steps,
    history: history::History,
}

impl Default for Selections {
    fn default() -> Self {
        Self::new()
    }
}

impl Selections {
    /// One caret at the start of the document. `CursorSet::default()` would hold no cursor at all.
    pub fn new() -> Self {
        Self {
            cursors: CursorSet::new(),
            box_drag: BoxSelectionDrag::new(),
            clicks: ClickStreak::default(),
            column_mode: None,
            drag: None,
            search: None,
            block: None,
            steps: Vec::new(),
            history: history::History::default(),
        }
    }

    /// The primary selection as `(start, end, text)` in bytes, or `None` without selected text. Reads only
    /// the selected range, so the cost does not grow with the document.
    pub fn primary_text(&self, buffer: &TextBuffer) -> Option<(usize, usize, String)> {
        let primary = self.cursors.primary();
        if !primary.is_selection() {
            return None;
        }
        let range = primary.range();
        let end = range.end.min(buffer.len_bytes());
        let start = range.start.min(end);
        let text = buffer.byte_slice_to_string(start..end);
        (!text.is_empty()).then_some((start, end, text))
    }

    /// Moves every cursor. `extend` keeps the anchors, so the move grows or shrinks the selections.
    pub fn move_all(&mut self, direction: MoveDir, extend: bool, buffer: &TextBuffer) {
        let step = match direction {
            MoveDir::Left => Some(ColumnStep::Left),
            MoveDir::Right => Some(ColumnStep::Right),
            MoveDir::Up => Some(ColumnStep::Up(1)),
            MoveDir::Down => Some(ColumnStep::Down(1)),
            _ => None,
        };
        if let (Some(tab), Some(step), true) = (self.column_mode, step, extend) {
            self.grow_block(step, tab, buffer);
            return;
        }
        if extend {
            self.cursors.extend_all(direction, buffer);
        } else {
            self.cursors.move_all(direction, buffer);
        }
    }

    /// One selection over the whole document.
    pub fn select_all(&mut self, buffer: &TextBuffer) {
        self.cursors
            .set_cursors(vec![Cursor::selection(0, buffer.len_bytes())], buffer);
    }

    /// One caret where the primary selection began, inside a buffer that was just replaced.
    pub fn collapse_into(&mut self, buffer: &TextBuffer) {
        let start = self.cursors.primary().min();
        self.cursors
            .set_primary(start.min(buffer.len_bytes()), buffer);
    }

    /// Deletes the word beside each bare caret, and each selection. Returns the number of deletions.
    pub fn delete_word(&mut self, to_left: bool, buffer: &mut TextBuffer) -> usize {
        self.cursors.select_word_for_bare_carets(to_left, buffer);
        self.cursors.delete_at_all(buffer)
    }
}
