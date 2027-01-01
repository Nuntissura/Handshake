//! Typed characters and deleting: brackets and quotes come in pairs, a typed closing mark steps over the one that
//! was added, and Backspace takes an empty pair whole.

use handshake_code_editor_highlight::Language;
use handshake_code_editor_selection::lines::{
    indent_of, line_of, line_start, line_text, seen_column,
};
use handshake_text_mechanics::text_intl::grapheme::{
    next_grapheme_boundary, prev_grapheme_boundary,
};

use crate::apply::Change;
use crate::code::{closing, read, Inside};
use crate::{Place, Typing};

/// An opening mark closes itself in front of these, of white space and of the end of the line.
const ROOM: &str = ")]}>,;:.=`";
const KEPT_CLOSERS: usize = 64;

/// The mark that closes `typed` while typing.
fn closer(typed: char, language: &Language) -> Option<char> {
    closing(typed).or_else(|| language.quotes.contains(typed).then_some(typed))
}

/// The mark behind a selection that `typed` is put around.
fn surrounding(typed: char, language: &Language) -> Option<char> {
    match typed {
        '<' if language.surround.contains('<') => Some('>'),
        _ if language.surround.contains(typed) => Some(typed),
        _ => closer(typed, language),
    }
}

/// The text of the line before and behind `at`, and where the line starts.
pub(crate) fn around(at: usize, place: &Place) -> (usize, String, String) {
    let line = line_of(at, place.buffer);
    let start = line_start(line, place.buffer);
    let mut before = line_text(line, place.buffer);
    let after = before.split_off((at - start).min(before.len()));
    (start, before, after)
}

/// The indent of the line that opened the bracket which `closer` at `at` closes.
fn opener_indent(at: usize, closer: char, place: &Place) -> Option<String> {
    let opens = |bracket: &&char| closing(**bracket) == Some(closer);
    let mut closed = 0;
    for line in (0..line_of(at, place.buffer)).rev() {
        let text = line_text(line, place.buffer);
        let state = read(&text, place.language);
        let opened = state.open.iter().filter(opens).count();
        if opened > closed {
            return Some(indent_of(&text).to_owned());
        }
        closed -= opened;
        closed += state
            .closed
            .iter()
            .filter(|bracket| **bracket == closer)
            .count();
    }
    None
}

impl Typing {
    /// Puts `text` in at every cursor as it is.
    pub(crate) fn insert(&mut self, text: &str, place: &mut Place) -> usize {
        let count = text.chars().count();
        let cursors = place.selections.cursors.cursors();
        let changes = cursors
            .iter()
            .map(|cursor| {
                let mut range = cursor.range();
                if self.overtype && !cursor.is_selection() {
                    let (_, _, after) = around(cursor.head, place);
                    let covered = (0..count).fold(0, |at, _| next_grapheme_boundary(&after, at));
                    range.end += covered;
                }
                Change::typed(range, text)
            })
            .collect();
        self.change_all(changes, place)
    }

    pub(crate) fn type_character(&mut self, typed: char, place: &mut Place) -> usize {
        if self.overtype {
            return self.insert(typed.encode_utf8(&mut [0; 4]), place);
        }
        let mut closed = Vec::new();
        let mut changes = Vec::new();
        for (index, cursor) in place.selections.cursors.cursors().iter().enumerate() {
            let (change, closes) = if cursor.is_selection() {
                let range = cursor.range();
                match surrounding(typed, place.language) {
                    Some(closer) => {
                        let inside = place.buffer.byte_slice_to_string(range.clone());
                        let (start, end) = (typed.len_utf8(), typed.len_utf8() + inside.len());
                        let forwards = cursor.head >= cursor.anchor;
                        let (anchor, head) = if forwards { (start, end) } else { (end, start) };
                        let text = format!("{typed}{inside}{closer}");
                        (
                            Change {
                                range,
                                text,
                                anchor,
                                head,
                            },
                            false,
                        )
                    }
                    None => (Change::typed(range, typed), false),
                }
            } else {
                self.at_caret(cursor.head, typed, place)
            };
            if closes {
                closed.push(index);
            }
            changes.push(change);
        }
        let Some((places, heads)) = self.change(changes, place) else {
            return 0;
        };
        self.closers
            .extend(closed.into_iter().map(|index| heads[index]));
        let spare = self.closers.len().saturating_sub(KEPT_CLOSERS);
        self.closers.drain(..spare);
        places
    }

    /// What a bare caret does with `typed`, and whether that adds a closing mark behind the caret.
    fn at_caret(&mut self, at: usize, typed: char, place: &Place) -> (Change, bool) {
        let width = typed.len_utf8();
        let (start, before, after) = around(at, place);
        let next = after.chars().next();
        if next == Some(typed) && self.closers.contains(&at) {
            self.closers.retain(|held| *held != at);
            return (Change::with_caret(at..at, String::new(), width), false);
        }
        let quote = closing(typed).is_none();
        let previous = before.chars().next_back();
        let fits = !quote
            || (!previous.is_some_and(|previous| {
                previous.is_alphanumeric() || "_\\".contains(previous) || previous == typed
            }) && read(&before, place.language).inside == Inside::Code);
        let room = next.is_none_or(|next| next.is_whitespace() || ROOM.contains(next));
        if let Some(closer) = closer(typed, place.language).filter(|_| room && fits) {
            return (
                Change::with_caret(at..at, format!("{typed}{closer}"), width),
                true,
            );
        }
        // A closing bracket typed first on its line goes to the indent of the line that opened it.
        if matches!(typed, ')' | ']' | '}') && before.trim().is_empty() {
            if let Some(indent) = opener_indent(at, typed, place) {
                return (Change::typed(start..at, format!("{indent}{typed}")), false);
            }
        }
        (Change::typed(at..at, typed), false)
    }

    /// Backspace: a selection, an empty pair, spaces back to the last tab stop, or one character.
    pub(crate) fn delete_left(&mut self, place: &mut Place) -> usize {
        let cursors = place.selections.cursors.cursors();
        let changes = cursors
            .iter()
            .map(|cursor| {
                if cursor.is_selection() {
                    return Change::typed(cursor.range(), "");
                }
                let at = cursor.head;
                let (start, before, after) = around(at, place);
                if before.is_empty() {
                    // The whole line break before this line.
                    let line = line_of(at, place.buffer);
                    let end = match line {
                        0 => 0,
                        _ => {
                            line_start(line - 1, place.buffer)
                                + line_text(line - 1, place.buffer).len()
                        }
                    };
                    return Change::typed(end..at, "");
                }
                let previous = before.chars().next_back();
                let pair = previous.and_then(|previous| closer(previous, place.language));
                if pair.is_some() && after.chars().next() == pair && self.closers.contains(&at) {
                    let width = previous.map_or(0, char::len_utf8);
                    return Change::typed(at - width..at + pair.map_or(0, char::len_utf8), "");
                }
                if place.indent.spaces && before.bytes().all(|byte| byte == b' ') {
                    let width = place.indent.width.max(1);
                    return Change::typed(start + (before.len() - 1) / width * width..at, "");
                }
                Change::typed(
                    start + prev_grapheme_boundary(&before, before.len())..at,
                    "",
                )
            })
            .collect();
        self.change_all(changes, place)
    }

    pub(crate) fn delete_right(&mut self, place: &mut Place) -> usize {
        let cursors = place.selections.cursors.cursors();
        let changes = cursors
            .iter()
            .map(|cursor| {
                if cursor.is_selection() {
                    return Change::typed(cursor.range(), "");
                }
                let at = cursor.head;
                let (_, _, after) = around(at, place);
                let end = if after.is_empty() {
                    line_start(line_of(at, place.buffer) + 1, place.buffer)
                } else {
                    at + next_grapheme_boundary(&after, 0)
                };
                Change::typed(at..end, "")
            })
            .collect();
        self.change_all(changes, place)
    }

    pub(crate) fn delete_word(&mut self, to_left: bool, place: &mut Place) -> usize {
        let mut words = place.selections.cursors.clone();
        words.select_word_for_bare_carets(to_left, place.buffer);
        let changes = words
            .cursors()
            .iter()
            .map(|cursor| Change::typed(cursor.range(), ""))
            .collect();
        self.change_all(changes, place)
    }

    /// Tab: to the next tab stop, or a step deeper for a selection of several lines.
    pub(crate) fn tab(&mut self, place: &mut Place) -> usize {
        let several = |cursor: &handshake_text_mechanics::cursor::Cursor| {
            line_of(cursor.min(), place.buffer) != line_of(cursor.max(), place.buffer)
        };
        let cursors = place.selections.cursors.cursors();
        if cursors.iter().any(several) {
            return self.indent_lines(place);
        }
        let changes = cursors
            .iter()
            .map(|cursor| {
                let text = if place.indent.spaces {
                    let width = place.indent.width.max(1);
                    let (_, before, _) = around(cursor.min(), place);
                    " ".repeat(width - seen_column(&before, before.len(), width) % width)
                } else {
                    "\t".to_owned()
                };
                Change::typed(cursor.range(), text)
            })
            .collect();
        self.change_all(changes, place)
    }
}
