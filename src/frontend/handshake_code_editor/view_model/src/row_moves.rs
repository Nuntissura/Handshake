//! Moving the cursors by the rows on the screen: up, down, by page, and to the edges of a row.

use handshake_code_editor_selection::lines::{
    byte_at_column, home_of, line_end, line_of, seen_column,
};
use handshake_code_editor_selection::{ColumnStep, Selections};
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::{Cursor, CursorSet};
use handshake_text_mechanics::word_wrap::VisualRow;

use crate::visual_rows::VisualRowIndex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowMove {
    /// By this many rows. A page is [`page`] rows.
    Up(usize),
    Down(usize),
    /// To the start of the row, and from there as Home does on the whole line.
    Home,
    /// To the end of the row, and from there to the end of the line.
    End,
}

/// The rows that Page Up and Page Down move by when `shown` rows fit on the screen.
pub fn page(shown: usize) -> usize {
    shown.saturating_sub(2).max(1)
}

/// What the text alone does not tell about a cursor.
#[derive(Clone, Copy, Debug)]
struct Place {
    head: usize,
    /// The column that moving up and down keeps, also over shorter rows.
    wished: Option<usize>,
    /// The cursor stands at the end of its row, and not at the start of the next row, which is the same place in the
    /// text.
    ends_row: bool,
}

/// Remembers the places for as long as neither the cursors nor the text change in another way.
#[derive(Debug, Default)]
pub struct RowMoves {
    cursors: CursorSet,
    revision: u64,
    places: Vec<Place>,
}

impl RowMoves {
    /// Whether the cursor at `head` is shown at the end of a row that goes on in the next one.
    pub fn ends_row(&self, head: usize, cursors: &CursorSet, revision: u64) -> bool {
        self.place(head, cursors, revision).is_some_and(|place| place.ends_row)
    }

    /// The pointer put the primary cursor behind the last character of a row that goes on in the next one.
    pub fn stay_at_row_end(&mut self, cursors: &CursorSet, revision: u64) {
        let head = cursors.primary().head;
        self.keep(cursors, revision, vec![Place { head, wished: None, ends_row: true }]);
    }

    /// Moves every cursor. `extend` keeps the anchors. `rows` must be up to date with `buffer`; `tab` is the width of
    /// a tab.
    pub fn apply(
        &mut self,
        step: RowMove,
        extend: bool,
        tab: usize,
        selections: &mut Selections,
        rows: &VisualRowIndex,
        buffer: &TextBuffer,
    ) {
        if let (true, Some(tab)) = (extend, selections.column_mode) {
            let block = match step {
                RowMove::Up(count) => Some(ColumnStep::Up(count)),
                RowMove::Down(count) => Some(ColumnStep::Down(count)),
                RowMove::Home | RowMove::End => None,
            };
            if let Some(block) = block {
                selections.grow_block(block, tab, buffer);
                return;
            }
        }
        let revision = rows.revision();
        let mut places = Vec::new();
        let mut moved = Vec::new();
        for cursor in selections.cursors.cursors() {
            // Without Shift a selection is left at the side that the cursors move to.
            let from = match step {
                RowMove::Up(_) if !extend => cursor.min(),
                RowMove::Down(_) if !extend => cursor.max(),
                _ => cursor.head,
            };
            let known = self.place(from, &selections.cursors, revision).unwrap_or(Place {
                head: from,
                wished: None,
                ends_row: false,
            });
            let place = target(step, known, tab, rows, buffer);
            let anchor = if extend { cursor.anchor } else { place.head };
            moved.push(Cursor::selection(anchor, place.head));
            places.push(place);
        }
        selections.cursors.set_cursors(moved, buffer);
        self.keep(&selections.cursors, revision, places);
    }

    fn place(&self, head: usize, cursors: &CursorSet, revision: u64) -> Option<Place> {
        if self.revision != revision || self.cursors != *cursors {
            return None;
        }
        self.places.iter().find(|place| place.head == head).copied()
    }

    fn keep(&mut self, cursors: &CursorSet, revision: u64, places: Vec<Place>) {
        self.cursors = cursors.clone();
        self.revision = revision;
        self.places = places;
    }
}

fn target(step: RowMove, from: Place, tab: usize, rows: &VisualRowIndex, buffer: &TextBuffer) -> Place {
    let at = |head| Place { head, wished: None, ends_row: false };
    let number = rows.row_of(from.head, buffer).saturating_sub(usize::from(from.ends_row));
    let Some(row) = rows.row(number, buffer) else {
        return from;
    };
    let end = text_end(&row, buffer);
    let (count, up) = match step {
        RowMove::Up(count) => (count, true),
        RowMove::Down(count) => (count, false),
        RowMove::Home if row.is_first_fragment() || from.head == row.byte_start => {
            return at(home_of(from.head, buffer));
        }
        RowMove::Home => return at(row.byte_start),
        RowMove::End if from.head >= end => {
            return at(line_end(line_of(from.head, buffer), buffer));
        }
        RowMove::End => return Place { ends_row: goes_on(&row, buffer), ..at(end) },
    };
    let text = |row: &VisualRow| buffer.byte_slice_to_string(row.byte_start..text_end(row, buffer));
    let wished = from
        .wished
        .unwrap_or_else(|| seen_column(&text(&row), from.head - row.byte_start, tab));
    let last = rows.total_rows().saturating_sub(1);
    let (number, beyond) = if up {
        (number.saturating_sub(count), count > number)
    } else {
        ((number + count).min(last), number + count > last)
    };
    let Some(row) = rows.row(number, buffer) else {
        return from;
    };
    // Above the first row is the start of the text, and below the last row is its end.
    if beyond {
        let head = if up { row.byte_start } else { text_end(&row, buffer) };
        return Place { wished: Some(wished), ..at(head) };
    }
    let head = row.byte_start + byte_at_column(&text(&row), wished, tab);
    Place {
        head,
        wished: Some(wished),
        ends_row: head == row.byte_end && goes_on(&row, buffer),
    }
}

/// The end of the row's text, before a line break.
fn text_end(row: &VisualRow, buffer: &TextBuffer) -> usize {
    line_end(row.logical_line, buffer).clamp(row.byte_start, row.byte_end)
}

/// Whether the line goes on in the next row.
fn goes_on(row: &VisualRow, buffer: &TextBuffer) -> bool {
    row.byte_end < line_end(row.logical_line, buffer)
}
