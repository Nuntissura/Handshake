//! Copy, cut, paste and dragging text. Without a selection, copy and cut take the whole line, and such a line is
//! pasted above the current one. Several cursors share out as many pasted lines.

use std::ops::Range;
use std::sync::Mutex;

use handshake_code_editor_selection::lines::{
    indent_of, line_break, line_end, line_of, line_start, line_text, seen_column,
};
use handshake_code_editor_selection::Selections;
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::Cursor;

use crate::apply::{Change, Replace};
use crate::code::{column_below, shifted, Code};
use crate::pairs::around;
use crate::{AutoIndent, Place, Typing};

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

/// The lines of `text` with the indent of the place `at`, and from where they are put in: the indent before them
/// goes. `None` when the text is best pasted as it is. `bare` says that the lines stand on their own.
fn fitted_lines(
    text: &str,
    at: usize,
    bare: bool,
    code: &Code,
    place: &Place,
) -> Option<(usize, String)> {
    if !text.trim_end_matches('\n').contains('\n') || code.quiet_at(at).is_some() {
        return None;
    }
    let width = place.indent.width.max(1);
    let column = |line: &str| {
        let indent = indent_of(line);
        seen_column(indent, indent.len(), width)
    };
    let (start, before, _) = around(at, place);
    let blank = bare || before.trim().is_empty();

    let pasted = Code::of_text(text.to_owned(), place.language);
    let mut lines = Vec::new();
    let mut from = 0;
    for line in text.split('\n') {
        // What a string goes on with is its text, and an empty line has no indent.
        let fixed = line.trim().is_empty() || pasted.goes_on(from);
        lines.push((line, fixed));
        from += line.len() + 1;
    }
    let first = lines[0].0;
    // Text that was copied from the middle of its first line lost the indent of that line. The other lines tell it.
    let held = if !indent_of(first).is_empty() {
        column(first)
    } else {
        let others = lines[1..].iter().filter(|(_, fixed)| !fixed);
        let (least, line) = others
            .map(|(line, _)| (column(line), line.trim_start()))
            .min_by_key(|(column, _)| *column)?;
        let opens = !pasted.read(0..first.len()).open.is_empty();
        let closes = line.starts_with([')', ']', '}']) || line.starts_with("</");
        if opens && !closes {
            least.saturating_sub(width)
        } else {
            least
        }
    };
    let wanted = if blank {
        let above = (0..line_of(at, place.buffer)).rev();
        let wanted = column_below(above, first.trim_start(), code, place);
        match wanted {
            Some(column) => column,
            // Only the caret says how deep it is meant.
            None if before.is_empty() => return None,
            None => column(&before),
        }
    } else {
        column(&before)
    };
    let by = wanted as isize - held as isize;
    let mut result = String::new();
    for (index, (line, fixed)) in lines.into_iter().enumerate() {
        if index > 0 {
            result.push_str(line_break(place.buffer));
        }
        match index {
            0 if blank => result.push_str(&(place.indent.to_column(wanted) + line.trim_start())),
            0 => result.push_str(line),
            _ if fixed => result.push_str(line),
            _ => result.push_str(&shifted(line, by, place)),
        }
    }
    Some((if blank { start } else { at }, result))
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
        let fits =
            self.rules.indent == AutoIndent::Full && place.language.reindent && unix.contains('\n');
        let code = fits.then(|| {
            let starts = cursors.iter().map(Cursor::min);
            let first = starts.min().unwrap_or(0);
            let last = cursors.iter().map(Cursor::max).max().unwrap_or(0);
            let last = line_end(line_of(last, place.buffer), place.buffer);
            Code::of(first..last, place)
        });
        let fitted_at = |at: usize, bare: bool| {
            let code = code.as_ref()?;
            fitted_lines(&unix, at, bare, code, place)
        };
        if whole_lines && !cursors.iter().any(Cursor::is_selection) {
            let edits: Vec<Replace> = self
                .head_lines(place)
                .into_iter()
                .map(|line| {
                    let start = line_start(line, place.buffer);
                    let lines = fitted_at(start, true).map_or(fitted.clone(), |(_, lines)| lines);
                    Replace::new(start..start, lines)
                })
                .collect();
            return self.replace_and_follow(&edits, place);
        }
        let changes = cursors
            .iter()
            .map(|cursor| match fitted_at(cursor.min(), false) {
                Some((start, lines)) => Change::typed(start..cursor.max(), lines),
                None => Change::typed(cursor.range(), fitted.as_str()),
            })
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
