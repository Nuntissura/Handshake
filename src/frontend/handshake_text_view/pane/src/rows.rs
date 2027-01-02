//! The rows of a view with their colours and marks, as they are drawn.

use std::ops::Range;

use handshake_text_drawing::{Instead, Mark, MarkLook, Row};
use handshake_text_view_session::{Row as Given, TextDocument};
use kumihimo_ui::design::Design;

use crate::colors;

/// Also says whether more colours come soon.
pub(crate) fn drawn(given: Vec<Given>, document: &TextDocument, tab: usize, design: &Design) -> (Vec<Row>, bool) {
    let length = document.text().0.len_bytes();
    let mut rows: Vec<Row> = given.into_iter().map(|row| plain(row, length)).collect();
    guides(&mut rows, tab.max(1));
    let mut more = false;
    let mut at = 0;
    while at < rows.len() {
        // Rows that follow each other are asked for at once; what is folded between others is not asked for.
        let mut last = at;
        while last + 1 < rows.len() && rows[last + 1].line <= rows[last].line + 1 {
            last += 1;
        }
        let range = rows[at].start..end(&rows[last]);
        let (spans, coming) = document.colours(range.clone());
        more |= coming;
        for span in spans {
            let color = colors::of_scope(design, span.scope);
            each(&mut rows[at..=last], &span.byte_range, |row, own| {
                if !own.is_empty() {
                    row.colors.push((own, color));
                }
            });
        }
        for mark in document.marks(range) {
            let look = MarkLook::Wave(colors::of_mark(design, mark.kind));
            each(&mut rows[at..=last], &mark.range, |row, own| row.marks.push(Mark { range: own, look }));
        }
        at = last + 1;
    }
    (rows, more)
}

fn end(row: &Row) -> usize {
    row.start + row.text.len()
}

fn plain(given: Given, length: usize) -> Row {
    let bytes = given.text.len();
    let folded = given.fold == Some(true);
    Row {
        number: given.number,
        line: given.line,
        first: given.is_first,
        start: given.range.start,
        breaks: !given.goes_on && given.range.end < length,
        instead: if folded { vec![Instead { range: bytes..bytes, shown: " \u{2026}".to_owned() }] } else { Vec::new() },
        fold: given.fold,
        text: given.text,
        ..Row::default()
    }
}

/// The part of `range` in each row that it touches.
fn each(rows: &mut [Row], range: &Range<usize>, mut with: impl FnMut(&mut Row, Range<usize>)) {
    let first = rows.partition_point(|row| end(row) <= range.start && end(row) < range.end);
    for row in rows[first..].iter_mut().take_while(|row| row.start < range.end) {
        let (from, to) = (range.start.max(row.start) - row.start, range.end.min(end(row)) - row.start);
        // A mark on a line break alone stands at the end of its line.
        with(row, from.min(to)..to);
    }
}

/// Lines at the indents. An empty line has those of the line under it.
fn guides(rows: &mut [Row], tab: usize) {
    let mut below = 0;
    for row in rows.iter_mut().rev() {
        if !row.first {
            continue;
        }
        let text = row.text.trim_start_matches([' ', '\t']);
        if !text.is_empty() {
            let blanks = &row.text[..row.text.len() - text.len()];
            let columns = blanks.chars().fold(0, |at, blank| if blank == '\t' { (at / tab + 1) * tab } else { at + 1 });
            below = columns.div_ceil(tab);
        }
        row.guides = below;
    }
}
