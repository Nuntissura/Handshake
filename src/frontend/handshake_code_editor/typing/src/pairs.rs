//! Typed characters and deleting: brackets and quotes come in pairs, a typed closing mark steps over the one that
//! was added, and Backspace takes an empty pair whole.

use std::cell::LazyCell;

use handshake_code_editor_highlight::Language;
use handshake_code_editor_selection::lines::{
    indent_of, is_word, line_of, line_start, line_text, seen_column,
};
use handshake_text_mechanics::cursor::Cursor;
use handshake_text_mechanics::text_intl::grapheme::{
    next_grapheme_boundary, prev_grapheme_boundary,
};

use crate::apply::Change;
use crate::code::{closing, Code, Inside};
use crate::{AutoClose, AutoIndent, AutoSurround, Place, Typing};

/// An opening mark closes itself in front of these, of white space and of the end of the line.
const ROOM: &str = ")]}>,;:.=`";
const KEPT_CLOSERS: usize = 64;

/// The mark that closes `typed` while typing.
fn closer(typed: char, language: &Language) -> Option<char> {
    closing(typed).or_else(|| language.quotes.contains(typed).then_some(typed))
}

/// The mark behind a selection that `typed` is put around.
fn surrounding(typed: char, rule: AutoSurround, language: &Language) -> Option<char> {
    let bracket = typed == '<' || closing(typed).is_some();
    match rule {
        AutoSurround::Never => return None,
        AutoSurround::Quotes if bracket => return None,
        AutoSurround::Brackets if !bracket => return None,
        _ => {}
    }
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
    let code = Code::of(at..at, place);
    if code.quiet_at(at).is_some() {
        return None;
    }
    let mut closed = 0;
    for line in (0..line_of(at, place.buffer)).rev() {
        let text = line_text(line, place.buffer);
        let start = line_start(line, place.buffer);
        if start < code.from {
            break;
        }
        let state = code.read(start..start + text.len());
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

    pub(crate) fn insert_for_word(&mut self, text: &str, place: &mut Place) -> usize {
        let before = |at: usize| line_text(line_of(at, place.buffer), place.buffer)
            .get(..at - line_start(line_of(at, place.buffer), place.buffer))
            .unwrap_or_default()
            .to_owned();
        let line = before(place.selections.cursors.primary().head);
        let word = &line[line.trim_end_matches(is_word).len()..];
        let change = |cursor: &Cursor| {
            let mut range = cursor.range();
            if !cursor.is_selection() && before(cursor.head).ends_with(word) {
                range.start -= word.len();
            }
            Change::typed(range, text)
        };
        let changes = place.selections.cursors.cursors().iter().map(change).collect();
        self.change_all(changes, place)
    }

    pub(crate) fn type_character(&mut self, typed: char, place: &mut Place) -> usize {
        if self.overtype {
            return self.insert(typed.encode_utf8(&mut [0; 4]), place);
        }
        let heads = place.selections.cursors.cursors().iter();
        let (first, last) = heads.fold((usize::MAX, 0), |(first, last), cursor| {
            (first.min(cursor.head), last.max(cursor.head))
        });
        let code = LazyCell::new(|| {
            let first = line_start(line_of(first, place.buffer), place.buffer);
            Code::of(first..last, place)
        });
        let mut closed = Vec::new();
        let mut changes = Vec::new();
        for (index, cursor) in place.selections.cursors.cursors().iter().enumerate() {
            let (change, closes) = if cursor.is_selection() {
                let range = cursor.range();
                match surrounding(typed, self.rules.surround, place.language) {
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
                self.at_caret(cursor.head, typed, &code, place)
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
    fn at_caret(
        &mut self,
        at: usize,
        typed: char,
        code: &LazyCell<Code, impl FnOnce() -> Code>,
        place: &Place,
    ) -> (Change, bool) {
        let width = typed.len_utf8();
        let (start, before, after) = around(at, place);
        let next = after.chars().next();
        if next == Some(typed) && self.closers.contains(&at) {
            self.closers.retain(|held| *held != at);
            return (Change::with_caret(at..at, String::new(), width), false);
        }
        if let Some(change) = self.close_tag(at, typed, place) {
            return (change, false);
        }
        if let Some(closer) = closer(typed, place.language) {
            let quote = closer == typed;
            let rule = if quote {
                self.rules.close_quotes
            } else {
                self.rules.close_brackets
            };
            let room = match rule {
                AutoClose::Always => true,
                AutoClose::Usual => {
                    next.is_none_or(|next| next.is_whitespace() || ROOM.contains(next))
                }
                AutoClose::BeforeSpace => next.is_none_or(char::is_whitespace),
                AutoClose::Never => false,
            };
            let previous = before.chars().next_back();
            let ends_word = previous.is_some_and(|previous| {
                previous.is_alphanumeric() || "_\\".contains(previous) || previous == typed
            });
            // Inside a string or a comment a quote is text.
            let fits = || !quote || (!ends_word && code.read(start..at).inside == Inside::Code);
            if room && fits() {
                let text = format!("{typed}{closer}");
                return (Change::with_caret(at..at, text, width), true);
            }
        }
        // A closing bracket typed first on its line goes to the indent of the line that opened it.
        let follows = self.rules.indent == AutoIndent::Full;
        if follows && matches!(typed, ')' | ']' | '}') && before.trim().is_empty() {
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
