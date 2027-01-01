//! Copy, cut, paste and dragging text. Without a selection, copy and cut take the whole line, and such a line is
//! pasted above the current one. Several cursors share out as many pasted lines.

use std::ops::Range;
use std::sync::Mutex;

use handshake_code_editor_selection::lines::{line_break, line_of, line_start, line_text};
use handshake_code_editor_selection::Selections;
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::Cursor;

use crate::apply::{Change, Replace};
use crate::{Place, Typing};

/// The text last copied as whole lines, in any editor of this process. Pasting exactly that text puts lines in.
static COPIED_LINES: Mutex<String> = Mutex::new(String::new());

fn selected(selections: &Selections) -> Vec<Range<usize>> {
    let held = selections
        .cursors
        .cursors()
        .iter()
        .filter(|cursor| cursor.is_selection());
    let mut ranges: Vec<Range<usize>> = held.map(Cursor::range).collect();
    ranges.sort_by_key(|range| range.start);
    ranges
}

/// What Copy and Cut put on the clipboard: the selected texts, or the lines of the carets when nothing is
/// selected.
pub fn copy_text(selections: &Selections, buffer: &TextBuffer) -> Option<String> {
    let mut copied_lines = COPIED_LINES
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let ranges = selected(selections);
    if !ranges.is_empty() {
        copied_lines.clear();
        let parts: Vec<String> = ranges
            .into_iter()
            .map(|range| buffer.byte_slice_to_string(range))
            .collect();
        return Some(parts.join(line_break(buffer)));
    }
    let mut lines: Vec<usize> = selections
        .cursors
        .cursors()
        .iter()
        .map(|cursor| line_of(cursor.head, buffer))
        .collect();
    lines.dedup();
    let text: String = lines
        .into_iter()
        .map(|line| line_text(line, buffer) + "\n")
        .collect();
    copied_lines.clone_from(&text);
    Some(text)
}

impl Typing {
    /// What Cut takes away after [`copy_text`] was put on the clipboard: the selections, or the lines.
    pub(crate) fn cut(&mut self, place: &mut Place) -> usize {
        if !place
            .selections
            .cursors
            .cursors()
            .iter()
            .any(Cursor::is_selection)
        {
            return self.delete_lines(place);
        }
        // Bare carets beside selections copied nothing, so they take nothing away.
        let changes = place
            .selections
            .cursors
            .cursors()
            .iter()
            .map(|cursor| Change::typed(cursor.range(), ""))
            .collect();
        self.change_all(changes, place)
    }

    pub(crate) fn paste_text(&mut self, text: &str, place: &mut Place) -> usize {
        let unix = text.replace("\r\n", "\n");
        let fitted = unix.replace('\n', line_break(place.buffer));
        let cursors = place.selections.cursors.cursors();
        if cursors.len() > 1 {
            let lines: Vec<&str> = unix
                .strip_suffix('\n')
                .unwrap_or(&unix)
                .split('\n')
                .collect();
            if lines.len() == cursors.len() {
                let mut ranges: Vec<Range<usize>> = cursors.iter().map(Cursor::range).collect();
                ranges.sort_by_key(|range| range.start);
                let changes = ranges
                    .into_iter()
                    .zip(lines)
                    .map(|(range, line)| Change::typed(range, line))
                    .collect();
                return self.change_all(changes, place);
            }
        }
        let whole_lines = *COPIED_LINES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            == unix;
        if whole_lines && !cursors.iter().any(Cursor::is_selection) {
            let edits: Vec<Replace> = self
                .head_lines(place)
                .into_iter()
                .map(|line| {
                    let start = line_start(line, place.buffer);
                    Replace::new(start..start, fitted.as_str())
                })
                .collect();
            return self.replace_and_follow(&edits, place);
        }
        let changes = cursors
            .iter()
            .map(|cursor| Change::typed(cursor.range(), fitted.as_str()))
            .collect();
        self.change_all(changes, place)
    }

    /// Moves or copies the primary selection to byte `to` and selects it there. Inside the selection nothing
    /// happens.
    pub(crate) fn move_selection(&mut self, to: usize, copy: bool, place: &mut Place) -> usize {
        let range = place.selections.cursors.primary().range();
        let outside = if copy {
            to <= range.start || to >= range.end
        } else {
            to < range.start || to > range.end
        };
        if range.is_empty() || !outside {
            return 0;
        }
        let text = place.buffer.byte_slice_to_string(range.clone());
        let length = text.len();
        let mut edits = vec![Replace::new(to..to, text)];
        if !copy {
            edits.push(Replace::new(range.clone(), ""));
        }
        edits.sort_by_key(|edit| edit.range.start);
        let Some(places) = self.replace(&edits, place.buffer) else {
            return 0;
        };
        let start = if !copy && range.end <= to {
            to - range.len()
        } else {
            to
        };
        let moved = Cursor::selection(start, start + length);
        place
            .selections
            .cursors
            .set_cursors(vec![moved], place.buffer);
        places
    }
}
