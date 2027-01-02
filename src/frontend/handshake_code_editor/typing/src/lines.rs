//! Commands on whole lines: move, copy, delete, join, sort, indent and trim.

use handshake_code_editor_selection::lines::{
    indent_of, line_and_break, line_break, line_end, line_of, line_start, line_text, seen_column,
};
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::Cursor;

use crate::apply::{Change, Replace};
use crate::code::{column_below, shifted, Code};
use crate::{AutoIndent, Place, Typing};

/// Lines that belong together because a cursor covers them, first and last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Block {
    pub first: usize,
    pub last: usize,
}

/// The lines that one cursor covers. A selection that ends before the first character of a line leaves that line
/// out.
fn lines_of(cursor: &Cursor, buffer: &TextBuffer) -> Block {
    let first = line_of(cursor.min(), buffer);
    let last = line_of(cursor.max(), buffer);
    let leaves_last = last > first && cursor.max() == line_start(last, buffer);
    Block {
        first,
        last: if leaves_last { last - 1 } else { last },
    }
}

/// The covered lines in order. Blocks that touch are one.
pub(crate) fn blocks(place: &Place) -> Vec<Block> {
    let mut all: Vec<Block> = place
        .selections
        .cursors
        .cursors()
        .iter()
        .map(|cursor| lines_of(cursor, place.buffer))
        .collect();
    all.sort_by_key(|block| (block.first, block.last));
    let mut blocks: Vec<Block> = Vec::with_capacity(all.len());
    for block in all {
        match blocks.last_mut() {
            Some(held) if block.first <= held.last + 1 => held.last = held.last.max(block.last),
            _ => blocks.push(block),
        }
    }
    blocks
}

/// `texts` in place of the lines of `block`. Each line break stays where it is, so the last line of a text
/// without a break at its end gets none.
fn with_lines(block: Block, texts: &[String], buffer: &TextBuffer) -> Replace {
    let mut text = String::new();
    for (line, new) in (block.first..=block.last).zip(texts) {
        text.push_str(new);
        text.push_str(&line_and_break(line, buffer).1);
    }
    Replace::new(
        line_start(block.first, buffer)..line_start(block.last + 1, buffer),
        text,
    )
}

fn texts(block: Block, buffer: &TextBuffer) -> Vec<String> {
    (block.first..=block.last)
        .map(|line| line_text(line, buffer))
        .collect()
}

/// A place as a line and the bytes before it on that line, which stays the same when whole lines move.
fn in_line(at: usize, buffer: &TextBuffer) -> (usize, usize) {
    let line = line_of(at, buffer);
    (line, at - line_start(line, buffer))
}

fn from_line((line, inside): (usize, usize), buffer: &TextBuffer) -> usize {
    (line_start(line, buffer) + inside).min(line_end(line, buffer))
}

/// Gives the lines of `block`, whose texts are `moving`, the indent of their new place below `above`.
fn fit_indent(
    block: Block,
    moving: &mut [String],
    above: impl Iterator<Item = usize>,
    code: &Code,
    place: &Place,
) {
    let goes_on = |line: usize| code.goes_on(line_start(line, place.buffer));
    let first = (block.first..=block.last)
        .zip(moving.iter())
        .find(|(_, text)| !text.trim().is_empty());
    let Some((line, text)) = first.filter(|(line, _)| !goes_on(*line)) else {
        return;
    };
    let indent = indent_of(text);
    let held = seen_column(indent, indent.len(), place.indent.width.max(1));
    let Some(column) = column_below(above, text.trim_start(), code, place) else {
        return;
    };
    let by = column as isize - held as isize;
    for (line, text) in (line..=block.last).zip(&mut moving[line - block.first..]) {
        // What a string goes on with is its text.
        if !goes_on(line) {
            *text = shifted(text, by, place);
        }
    }
}

impl Typing {
    /// Makes `edits` and puts every cursor on the line that `to_line` names for the old one and its block.
    ///
    /// On a line of a block a cursor keeps its distance to the end, because the indent can change; elsewhere the one
    /// to the start.
    fn replace_lines(
        &mut self,
        edits: &[Replace],
        blocks: &[Block],
        place: &mut Place,
        to_line: impl Fn(usize, usize) -> usize,
    ) -> usize {
        let held = |at| {
            let (line, inside) = in_line(at, place.buffer);
            (line, inside, line_text(line, place.buffer).len() - inside)
        };
        let held: Vec<_> = place
            .selections
            .cursors
            .cursors()
            .iter()
            .map(|cursor| {
                let first = lines_of(cursor, place.buffer).first;
                let block = blocks
                    .iter()
                    .position(|block| block.first <= first && first <= block.last);
                (block, held(cursor.anchor), held(cursor.head))
            })
            .collect();
        let Some(places) = self.replace(edits, place.buffer) else {
            return 0;
        };
        let moved = |block: Option<usize>, (line, inside, to_end): (usize, usize, usize)| {
            let Some(block) = block.filter(|_| inside > 0) else {
                let line = block.map_or(line, |block| to_line(block, line));
                return from_line((line, inside), place.buffer);
            };
            let line = to_line(block, line);
            let inside = line_text(line, place.buffer).len().saturating_sub(to_end);
            from_line((line, inside), place.buffer)
        };
        let cursors = held
            .into_iter()
            .map(|(block, anchor, head)| {
                Cursor::selection(moved(block, anchor), moved(block, head))
            })
            .collect();
        place.selections.cursors.set_cursors(cursors, place.buffer);
        places
    }

    /// Alt+Up and Alt+Down.
    pub(crate) fn move_lines(&mut self, up: bool, place: &mut Place) -> usize {
        let count = place.buffer.len_lines();
        let mut blocks = blocks(place);
        blocks.retain(|block| {
            if up {
                block.first > 0
            } else {
                block.last + 1 < count
            }
        });
        let fits = self.rules.indent == AutoIndent::Full && place.language.reindent;
        let code = fits.then(|| {
            let first = blocks.iter().map(|block| block.first).min().unwrap_or(0);
            let last = blocks.iter().map(|block| block.last).max().unwrap_or(0);
            let end = line_end(last + 1, place.buffer);
            Code::of(line_start(first, place.buffer)..end, place)
        });
        let edits: Vec<Replace> = blocks
            .iter()
            .map(|&block| {
                let Block { first, last } = block;
                let whole = if up {
                    Block {
                        first: first - 1,
                        last,
                    }
                } else {
                    Block {
                        first,
                        last: last + 1,
                    }
                };
                let mut texts = texts(whole, place.buffer);
                if let Some(code) = &code {
                    let passed = (!up).then_some(last + 1);
                    let above = if up { first - 1 } else { first };
                    let above = passed.into_iter().chain((0..above).rev());
                    let moving = usize::from(up);
                    let moving = &mut texts[moving..moving + last - first + 1];
                    fit_indent(block, moving, above, code, place);
                }
                if up {
                    texts.rotate_left(1);
                } else {
                    texts.rotate_right(1);
                }
                with_lines(whole, &texts, place.buffer)
            })
            .collect();
        self.replace_lines(
            &edits,
            &blocks,
            place,
            |_, line| if up { line - 1 } else { line + 1 },
        )
    }

    /// Shift+Alt+Up and Shift+Alt+Down: the cursors stay on the copy above or below.
    pub(crate) fn copy_lines(&mut self, up: bool, place: &mut Place) -> usize {
        let blocks = blocks(place);
        let new_line = line_break(place.buffer);
        let edits: Vec<Replace> = blocks
            .iter()
            .map(|&Block { first, last }| {
                let start = line_start(first, place.buffer);
                let mut text = place
                    .buffer
                    .byte_slice_to_string(start..line_start(last + 1, place.buffer));
                if line_and_break(last, place.buffer).1.is_empty() {
                    text.push_str(new_line);
                }
                Replace::new(start..start, text)
            })
            .collect();
        let size = |block: &Block| block.last - block.first + 1;
        self.replace_lines(&edits, &blocks, place, |block, line| {
            let above: usize = blocks[..block].iter().map(size).sum();
            line + above + if up { 0 } else { size(&blocks[block]) }
        })
    }

    /// A selection is repeated behind itself; a bare caret repeats its line below.
    pub(crate) fn duplicate(&mut self, place: &mut Place) -> usize {
        let cursors = place.selections.cursors.cursors();
        if !cursors.iter().any(Cursor::is_selection) {
            return self.copy_lines(false, place);
        }
        let changes = cursors
            .iter()
            .map(|cursor| {
                let text = place.buffer.byte_slice_to_string(cursor.range());
                let forwards = cursor.head >= cursor.anchor;
                let (anchor, head) = if forwards {
                    (0, text.len())
                } else {
                    (text.len(), 0)
                };
                Change {
                    range: cursor.max()..cursor.max(),
                    text,
                    anchor,
                    head,
                }
            })
            .collect();
        self.change_all(changes, place)
    }

    /// Takes the covered lines away. The last line takes the break before it along.
    pub(crate) fn delete_lines(&mut self, place: &mut Place) -> usize {
        let blocks = blocks(place);
        let edits: Vec<Replace> = blocks
            .iter()
            .map(|&Block { first, last }| {
                let end = line_start(last + 1, place.buffer);
                let ends_text = line_and_break(last, place.buffer).1.is_empty();
                let start = match first {
                    0 => 0,
                    _ if ends_text => line_end(first - 1, place.buffer),
                    _ => line_start(first, place.buffer),
                };
                Replace::new(start..end, "")
            })
            .collect();
        let cursors = place.selections.cursors.cursors();
        let carets: Vec<(usize, usize)> = cursors
            .iter()
            .map(|cursor| {
                let (_, inside) = in_line(cursor.head, place.buffer);
                let first = lines_of(cursor, place.buffer).first;
                let gone = |block: &&Block| block.last < first;
                let above: usize = blocks
                    .iter()
                    .filter(gone)
                    .map(|block| block.last - block.first + 1)
                    .sum();
                let block = blocks
                    .iter()
                    .find(|block| block.first <= first && first <= block.last);
                (block.map_or(first, |block| block.first) - above, inside)
            })
            .collect();
        let Some(places) = self.replace(&edits, place.buffer) else {
            return 0;
        };
        let last = place.buffer.len_lines().saturating_sub(1);
        let carets = carets
            .into_iter()
            .map(|(line, inside)| Cursor::caret(from_line((line.min(last), inside), place.buffer)))
            .collect();
        place.selections.cursors.set_cursors(carets, place.buffer);
        places
    }

    /// Puts the covered lines on one line, or a single line together with the next one.
    pub(crate) fn join_lines(&mut self, place: &mut Place) -> usize {
        let last_line = place.buffer.len_lines().saturating_sub(1);
        let bare = place
            .selections
            .cursors
            .cursors()
            .iter()
            .all(|cursor| !cursor.is_selection());
        let changes = blocks(place)
            .into_iter()
            .filter_map(|Block { first, last }| {
                let last = if first == last { last + 1 } else { last };
                if last > last_line {
                    return None;
                }
                let mut joined = line_text(first, place.buffer);
                let mut caret = joined.len();
                for line in first + 1..=last {
                    let next = line_text(line, place.buffer);
                    let next = next.trim_start();
                    // A line of spaces only is its own indent, which stays.
                    if !joined.trim().is_empty() {
                        joined.truncate(joined.trim_end().len());
                        caret = joined.len();
                        if !next.is_empty() {
                            joined.push(' ');
                        }
                    }
                    joined.push_str(next);
                }
                let range = line_start(first, place.buffer)..line_end(last, place.buffer);
                let (anchor, head) = if bare {
                    (caret, caret)
                } else {
                    (0, joined.len())
                };
                Some(Change {
                    range,
                    text: joined,
                    anchor,
                    head,
                })
            })
            .collect::<Vec<_>>();
        if changes.is_empty() {
            return 0;
        }
        self.change_all(changes, place)
    }

    /// Sorts the lines of each selection, or all lines when nothing is selected.
    pub(crate) fn sort_lines(&mut self, descending: bool, place: &mut Place) -> usize {
        let selected = place
            .selections
            .cursors
            .cursors()
            .iter()
            .any(Cursor::is_selection);
        let blocks = if selected {
            blocks(place)
        } else {
            let last = place.buffer.len_lines().saturating_sub(1);
            // The empty line behind the last line break is no line to sort.
            let ends_empty = last > 0 && line_start(last, place.buffer) == place.buffer.len_bytes();
            vec![Block {
                first: 0,
                last: if ends_empty { last - 1 } else { last },
            }]
        };
        let edits: Vec<Replace> = blocks
            .into_iter()
            .map(|block| {
                let mut texts = texts(block, place.buffer);
                texts.sort_by_cached_key(|text| (text.to_lowercase(), text.clone()));
                if descending {
                    texts.reverse();
                }
                with_lines(block, &texts, place.buffer)
            })
            .collect();
        self.replace_lines(&edits, &[], place, |_, line| line)
    }

    /// Takes the spaces and tabs at the end of every line away.
    pub(crate) fn trim_line_ends(&mut self, place: &mut Place) -> usize {
        let edits: Vec<Replace> = (0..place.buffer.len_lines())
            .filter_map(|line| {
                let text = line_text(line, place.buffer);
                let kept = text.trim_end_matches([' ', '\t']).len();
                let start = line_start(line, place.buffer);
                (kept < text.len()).then(|| Replace::new(start + kept..start + text.len(), ""))
            })
            .collect();
        self.replace_and_follow(&edits, place)
    }

    /// One step deeper. Empty lines stay empty when there are others.
    pub(crate) fn indent_lines(&mut self, place: &mut Place) -> usize {
        let blocks = blocks(place);
        let unit = place.indent.unit();
        let single = blocks.iter().all(|block| block.first == block.last);
        let edits: Vec<Replace> = blocks
            .iter()
            .flat_map(|block| block.first..=block.last)
            .filter(|&line| single || !line_text(line, place.buffer).is_empty())
            .map(|line| {
                let start = line_start(line, place.buffer);
                Replace::new(start..start, unit.as_str())
            })
            .collect();
        self.replace_and_follow(&edits, place)
    }

    /// Back to the tab stop before.
    pub(crate) fn outdent_lines(&mut self, place: &mut Place) -> usize {
        let width = place.indent.width.max(1);
        let edits: Vec<Replace> = blocks(place)
            .iter()
            .flat_map(|block| block.first..=block.last)
            .filter_map(|line| {
                let text = line_text(line, place.buffer);
                let indent = indent_of(&text);
                let seen = seen_column(indent, indent.len(), width);
                let start = line_start(line, place.buffer);
                let wanted = seen.checked_sub(1)? / width * width;
                // Only the end of the indent goes, so tabs and spaces before it stay as they are.
                let mut kept = indent;
                while seen_column(kept, kept.len(), width) > wanted {
                    kept = &kept[..kept.len() - 1];
                }
                let fill = " ".repeat(wanted - seen_column(kept, kept.len(), width));
                Some(Replace::new(start + kept.len()..start + indent.len(), fill))
            })
            .collect();
        self.replace_and_follow(&edits, place)
    }
}
