//! Turning lines and selections into comments and back, with the marks of the language.

use handshake_code_editor_selection::lines::{indent_of, line_end, line_of, line_start, line_text};
use handshake_text_mechanics::cursor::Cursor;

use crate::apply::Replace;
use crate::lines::blocks;
use crate::{Place, Typing};

/// Without a space at its end: a mark such as `REM ` has one in the table.
fn starts_with_mark(text: &str, mark: &str) -> bool {
    let mark = mark.trim_end();
    text.get(..mark.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(mark))
}

impl Typing {
    /// Ctrl+/: the covered lines become comments, or code again when all of them are comments. A language that
    /// has only comments with two ends gets those around each line.
    pub(crate) fn toggle_line_comment(&mut self, place: &mut Place) -> usize {
        let comments = place.language.comments;
        let Some(mark) = comments.line.first().map(|mark| mark.trim_end()) else {
            return self.toggle_lines_in_block_marks(place);
        };
        let mut edits = Vec::new();
        for block in blocks(place) {
            let texts: Vec<(usize, String)> = (block.first..=block.last)
                .map(|line| {
                    (
                        line_start(line, place.buffer),
                        line_text(line, place.buffer),
                    )
                })
                .collect();
            let all_blank = texts.iter().all(|(_, text)| text.trim().is_empty());
            let lines = || {
                texts
                    .iter()
                    .filter(|(_, text)| all_blank || !text.trim().is_empty())
            };
            let used = |text: &str| {
                let code = text.trim_start();
                comments
                    .line
                    .iter()
                    .map(|mark| mark.trim_end())
                    .find(|mark| starts_with_mark(code, mark))
            };
            if lines().all(|(_, text)| used(text).is_some()) {
                for (start, text) in lines() {
                    let at = text.len() - text.trim_start().len();
                    let marked = at + used(text).map_or(0, str::len);
                    let space = usize::from(text[marked..].starts_with(' '));
                    edits.push(Replace::new(start + at..start + marked + space, ""));
                }
                continue;
            }
            // All marks stand under each other, at the indent that the lines share.
            let mut shared: Option<&str> = None;
            for (_, text) in lines() {
                let indent = indent_of(text);
                shared = Some(shared.map_or(indent, |shared| {
                    let same = shared
                        .bytes()
                        .zip(indent.bytes())
                        .take_while(|(a, b)| a == b)
                        .count();
                    &shared[..same]
                }));
            }
            let column = shared.map_or(0, str::len);
            for (start, _) in lines() {
                edits.push(Replace::new(
                    start + column..start + column,
                    format!("{mark} "),
                ));
            }
        }
        self.replace_and_follow(&edits, place)
    }

    fn toggle_lines_in_block_marks(&mut self, place: &mut Place) -> usize {
        let whole_lines: Vec<(usize, usize)> = blocks(place)
            .into_iter()
            .map(|block| {
                let first = line_start(block.first, place.buffer);
                let indent = indent_of(&line_text(block.first, place.buffer)).len();
                (
                    first + indent,
                    line_end(block.last, place.buffer).max(first + indent),
                )
            })
            .collect();
        self.toggle_block_marks(whole_lines, place)
    }

    /// Shift+Alt+A: marks around each selection, or away when it is in a comment.
    pub(crate) fn toggle_block_comment(&mut self, place: &mut Place) -> usize {
        let selected = |cursor: &Cursor| (cursor.min(), cursor.max());
        let ranges = place
            .selections
            .cursors
            .cursors()
            .iter()
            .map(selected)
            .collect();
        self.toggle_block_marks(ranges, place)
    }

    fn toggle_block_marks(&mut self, mut ranges: Vec<(usize, usize)>, place: &mut Place) -> usize {
        let Some((open, close)) = place.language.comments.block else {
            return 0;
        };
        ranges.sort_unstable();
        ranges.dedup();
        let mut edits: Vec<Replace> = Vec::new();
        for (start, end) in ranges {
            let Some((from, to)) = comment_around(start, end, (open, close), place) else {
                edits.push(Replace::opening(start, format!("{open} ")));
                edits.push(Replace::closing(end, format!(" {close}")));
                continue;
            };
            // Two cursors in one comment take its marks away once.
            if edits.last().is_some_and(|edit| edit.range.end > from) {
                continue;
            }
            let inside = place
                .buffer
                .byte_slice_to_string(from + open.len()..to - close.len());
            let lead = usize::from(inside.starts_with(' '));
            let trail = usize::from(inside.len() > lead && inside.ends_with(' '));
            edits.push(Replace::new(from..from + open.len() + lead, ""));
            edits.push(Replace::new(to - close.len() - trail..to, ""));
        }
        self.replace_and_follow(&edits, place)
    }
}

/// The comment that `start..end` is in, with its marks. They have to be on the first and the last line of that
/// text: further away the same signs can mean something else.
fn comment_around(
    start: usize,
    end: usize,
    (open, close): (&str, &str),
    place: &Place,
) -> Option<(usize, usize)> {
    let base = line_start(line_of(start, place.buffer), place.buffer);
    let text = place
        .buffer
        .byte_slice_to_string(base..line_end(line_of(end, place.buffer), place.buffer));
    let (start, end) = (start - base, end - base);
    // The opening mark may begin right at the start of the selection.
    let begins_here = text[start..].starts_with(open);
    let from = if begins_here {
        start
    } else {
        text[..start].rfind(open)?
    };
    let inner = from + open.len();
    let inside = text[inner..].find(close)?;
    let to = inner + inside + close.len();
    let only_comment = !text[inner..inner + inside].contains(open);
    (only_comment && end <= to).then_some((base + from, base + to))
}
