//! The selection state of the Handshake code editor: its cursors and a pending box-selection drag.
//!
//! Cursor arithmetic, Unicode handling and overlap rules belong to `handshake_text_mechanics`. This crate owns
//! the state and the editor commands that combine them. The host keeps pointer routing, hit testing, its locks,
//! and what follows a change (highlighting, undo, popups).

mod box_drag;

pub use box_drag::{BoxBounds, BoxSelectionDrag, DragModifiers, LineColumn};

use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::{
    find_next_occurrence, line_col_to_byte, word_at, Cursor, CursorSet, MoveDir,
};

#[derive(Debug)]
pub struct Selections {
    pub cursors: CursorSet,
    pub box_drag: BoxSelectionDrag,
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

    /// One selection per line of `bounds`. A line shorter than the first column gets an empty one at its end.
    pub fn select_box(&mut self, bounds: BoxBounds, buffer: &TextBuffer) {
        let cursors = bounds
            .lines()
            .map(|line| {
                Cursor::selection(
                    line_col_to_byte(line, bounds.start_column, buffer),
                    line_col_to_byte(line, bounds.end_column, buffer),
                )
            })
            .collect();
        self.cursors.set_cursors(cursors, buffer);
    }

    /// Selects the word under a bare primary caret. With a selection, adds the next occurrence of its text
    /// that no cursor covers yet, wrapping once at the end of the document. Returns whether anything changed.
    pub fn select_next_occurrence(&mut self, buffer: &TextBuffer) -> bool {
        let primary = self.cursors.primary();
        if !primary.is_selection() {
            let word = word_at(primary.head, buffer);
            if word.is_empty() {
                return false;
            }
            self.cursors
                .set_cursors(vec![Cursor::selection(word.start, word.end)], buffer);
            return true;
        }

        let range = primary.range();
        let text = buffer.to_string();
        let needle = text.get(range.clone()).unwrap_or("");
        if needle.is_empty() {
            return false;
        }
        let covered: Vec<_> = self.cursors.cursors().iter().map(Cursor::range).collect();
        let mut from = range.end;
        // Every step moves past one occurrence, so the length bounds the walk even for degenerate input.
        for _ in 0..text.len() + 2 {
            let Some(found) = find_next_occurrence(needle, from, buffer) else {
                return false;
            };
            if !covered.contains(&found) {
                self.cursors.add_selection(found.start, found.end, buffer);
                return true;
            }
            if found == range {
                return false;
            }
            from = found.end.max(found.start + 1);
        }
        false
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(selections: &Selections) -> Vec<(usize, usize)> {
        selections
            .cursors
            .cursors()
            .iter()
            .map(|cursor| (cursor.min(), cursor.max()))
            .collect()
    }

    fn at(selections: &mut Selections, offset: usize, buffer: &TextBuffer) {
        selections.cursors.set_primary(offset, buffer);
    }

    #[test]
    fn next_occurrence_takes_the_word_then_each_match_once() {
        let buffer = TextBuffer::new("foo bar foo baz foo");
        let mut selections = Selections::new();
        at(&mut selections, 9, &buffer);
        assert!(selections.select_next_occurrence(&buffer));
        assert_eq!(ranges(&selections), [(8, 11)]);
        assert!(selections.select_next_occurrence(&buffer));
        assert!(
            selections.select_next_occurrence(&buffer),
            "wraps to the start"
        );
        assert_eq!(ranges(&selections), [(0, 3), (8, 11), (16, 19)]);
        assert!(!selections.select_next_occurrence(&buffer), "all are taken");
        assert_eq!(selections.cursors.len(), 3);
    }

    #[test]
    fn next_occurrence_without_a_word_changes_nothing() {
        let buffer = TextBuffer::new("a  b");
        let mut selections = Selections::new();
        at(&mut selections, 2, &buffer);
        assert!(!selections.select_next_occurrence(&buffer));
        assert_eq!(ranges(&selections), [(2, 2)]);
    }

    #[test]
    fn box_gives_a_short_line_an_empty_selection_at_its_end() {
        let buffer = TextBuffer::new("abcdef\nab\nabcdef");
        let mut selections = Selections::new();
        let corner = |line, column| LineColumn { line, column };
        selections.select_box(BoxBounds::between(corner(2, 5), corner(0, 3)), &buffer);
        assert_eq!(ranges(&selections), [(3, 5), (9, 9), (13, 15)]);
    }

    #[test]
    fn primary_text_is_the_selected_slice_only() {
        let buffer = TextBuffer::new("één twee");
        let mut selections = Selections::new();
        assert_eq!(selections.primary_text(&buffer), None);
        selections.select_all(&buffer);
        assert_eq!(
            selections.primary_text(&buffer),
            Some((0, 10, "één twee".into()))
        );
    }

    #[test]
    fn replaced_shorter_buffer_keeps_one_caret_inside() {
        let long = TextBuffer::new("a long first text");
        let mut selections = Selections::new();
        selections.select_all(&long);
        selections.cursors.add_cursor(12, &long);
        at(&mut selections, 15, &long);
        let short = TextBuffer::new("short");
        selections.collapse_into(&short);
        assert_eq!(ranges(&selections), [(5, 5)]);
    }

    #[test]
    fn word_delete_and_extended_moves_act_on_every_cursor() {
        let mut buffer = TextBuffer::new("one two\none two");
        let mut selections = Selections::new();
        at(&mut selections, 7, &buffer);
        selections.cursors.add_cursor(15, &buffer);
        assert_eq!(selections.delete_word(true, &mut buffer), 2);
        assert_eq!(buffer.to_string(), "one \none ");

        selections.move_all(MoveDir::Left, true, &buffer);
        assert!(selections
            .cursors
            .cursors()
            .iter()
            .all(Cursor::is_selection));
        selections.move_all(MoveDir::Left, false, &buffer);
        assert!(!selections
            .cursors
            .cursors()
            .iter()
            .any(Cursor::is_selection));
    }
}
