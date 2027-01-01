//! Commands that move every caret or grow every selection by whole lines or brackets.

use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::Cursor;
use handshake_text_mechanics::render_decorations::find_matching_bracket;

use crate::lines::{indent_of, line_of, line_start, line_text};
use crate::Selections;

impl Selections {
    /// Home: to the first character behind the indent, and from there to the start of the line.
    pub fn move_home(&mut self, extend: bool, buffer: &TextBuffer) {
        self.move_heads(extend, buffer, |cursor| {
            let line = line_of(cursor.head, buffer);
            let start = line_start(line, buffer);
            let first = start + indent_of(&line_text(line, buffer)).len();
            if cursor.head == first {
                start
            } else {
                first
            }
        });
    }

    /// Ctrl+L: every selection grows to whole lines, and once more by the next line.
    pub fn select_lines(&mut self, buffer: &TextBuffer) {
        let whole = |cursor: &Cursor| {
            let start = line_start(line_of(cursor.min(), buffer), buffer);
            let end = line_start(line_of(cursor.max(), buffer) + 1, buffer);
            Cursor::selection(start, end)
        };
        let cursors = self.cursors.cursors().iter().map(whole).collect();
        self.cursors.set_cursors(cursors, buffer);
    }

    /// One caret at the end of every selected line.
    pub fn carets_at_line_ends(&mut self, buffer: &TextBuffer) {
        let mut ends = Vec::new();
        for cursor in self.cursors.cursors() {
            let last = line_of(cursor.max(), buffer);
            for line in line_of(cursor.min(), buffer)..last {
                ends.push(Cursor::caret(crate::lines::line_end(line, buffer)));
            }
            ends.push(Cursor::caret(cursor.max()));
        }
        self.cursors.set_cursors(ends, buffer);
    }

    /// Shift+click: one selection from where the primary one began to `at`.
    pub fn extend_to(&mut self, at: usize, buffer: &TextBuffer) {
        let anchor = self.cursors.primary().anchor;
        self.cursors
            .set_cursors(vec![Cursor::selection(anchor, at)], buffer);
    }

    /// Every caret before an opening bracket goes behind the closing one, and the other way round.
    pub fn jump_to_bracket(&mut self, extend: bool, buffer: &TextBuffer) {
        self.move_heads(extend, buffer, |cursor| {
            match find_matching_bracket(buffer, cursor.head) {
                Some(pair) if pair.open_byte == cursor.head => pair.close_byte + 1,
                Some(pair) => pair.open_byte,
                None => cursor.head,
            }
        });
    }

    fn move_heads(&mut self, extend: bool, buffer: &TextBuffer, target: impl Fn(&Cursor) -> usize) {
        let moved = |cursor: &Cursor| {
            let head = target(cursor);
            Cursor::selection(if extend { cursor.anchor } else { head }, head)
        };
        let cursors = self.cursors.cursors().iter().map(moved).collect();
        self.cursors.set_cursors(cursors, buffer);
    }
}
