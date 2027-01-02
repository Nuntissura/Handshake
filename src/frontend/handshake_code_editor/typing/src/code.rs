//! What the text says about a place: in a string, in a comment, which bracket is open.

use std::ops::Range;

use handshake_code_editor_highlight::{Deeper, Language, Quiet, QuietKind};
use handshake_code_editor_selection::lines::{
    indent_of, line_end, line_of, line_start, seen_column,
};
use handshake_text_mechanics::buffer::TextBuffer;

use crate::Place;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Inside {
    Code,
    String,
    /// Where the comment starts, counted from the start of the part that was read.
    LineComment(usize),
    BlockComment,
}

pub(crate) struct LineState {
    /// What the end of the part is in.
    pub inside: Inside,
    /// The brackets that the part opens and does not close, the innermost last.
    pub open: Vec<char>,
    /// The brackets that it closes without having opened them.
    pub closed: Vec<char>,
}

pub(crate) fn closing(opening: char) -> Option<char> {
    match opening {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        _ => None,
    }
}

/// A key has to be answered at once, so of a long text only this much is read around the change, in bytes.
pub(crate) const REACH: usize = 32 * 1024;

/// Where to start reading for what stands at `at`: at the start of a short text, and otherwise far enough above, if
/// possible at a line without an indent behind an empty one. Such a line is hardly ever inside a string or comment.
fn reading_start(at: usize, buffer: &TextBuffer) -> usize {
    let line = line_start(line_of(at, buffer), buffer);
    let Some(far) = at.checked_sub(REACH) else {
        return 0;
    };
    let first = line_start(line_of(far, buffer) + 1, buffer);
    if first >= line {
        return line;
    }
    let text = buffer.byte_slice_to_string(first..line.min(first + REACH / 2));
    let mut empty = false;
    let mut start = first;
    for line in text.split_inclusive('\n') {
        if empty && !line.starts_with(char::is_whitespace) {
            return start;
        }
        empty = line.trim().is_empty();
        start += line.len();
    }
    first
}

/// Where to stop reading for what stands around `at`.
pub(crate) fn reading_end(at: usize, buffer: &TextBuffer) -> usize {
    if buffer.len_bytes() - at <= REACH {
        return buffer.len_bytes();
    }
    line_end(line_of(at + REACH, buffer), buffer)
}

/// The text around a change, before that change, with its comments and strings. Places count from the start of the
/// document.
pub(crate) struct Code {
    source: String,
    /// Where `source` starts in the document.
    pub from: usize,
    quiet: Vec<Quiet>,
}

impl Code {
    /// `part` and what stands above it, at most about [`REACH`].
    pub fn of(part: Range<usize>, place: &Place) -> Self {
        let from = reading_start(part.start, place.buffer);
        let source = place.buffer.byte_slice_to_string(from..part.end);
        let quiet = place.language.quiet_parts(&source, from, place.tree);
        Self {
            source,
            from,
            quiet,
        }
    }

    /// The text around `at` as it is when `typed` is put in there.
    pub fn with_typed(at: usize, typed: &str, place: &Place) -> Self {
        let from = reading_start(at, place.buffer);
        let end = reading_end(at, place.buffer);
        let source = place.buffer.byte_slice_to_string(from..at)
            + typed
            + &place.buffer.byte_slice_to_string(at..end);
        let quiet = place.language.quiet_parts(&source, from, None);
        Self {
            source,
            from,
            quiet,
        }
    }

    /// A text on its own.
    pub fn of_text(source: String, language: &Language) -> Self {
        let quiet = language.quiet_parts(&source, 0, None);
        Self {
            source,
            from: 0,
            quiet,
        }
    }

    /// The text that was read.
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn text(&self, part: Range<usize>) -> &str {
        &self.source[part.start - self.from..part.end - self.from]
    }

    /// The comment or string around `at`.
    pub fn quiet_at(&self, at: usize) -> Option<&Quiet> {
        let next = self.quiet.partition_point(|part| part.range.start < at);
        self.quiet[..next]
            .last()
            .filter(|part| part.carets.contains(&at))
    }

    /// Whether the line that starts at `start` goes on with a string or comment from above.
    pub fn goes_on(&self, start: usize) -> bool {
        self.quiet_at(start)
            .is_some_and(|part| part.range.start < start)
    }

    /// Reads a line, or the start of one.
    pub fn read(&self, part: Range<usize>) -> LineState {
        let mut state = LineState {
            inside: Inside::Code,
            open: Vec::new(),
            closed: Vec::new(),
        };
        let mut at = part.start;
        let first = self
            .quiet
            .partition_point(|held| held.range.end <= part.start);
        let mut quiet = self.quiet[first..].iter().peekable();
        while at < part.end {
            while quiet.next_if(|held| held.range.end <= at).is_some() {}
            if let Some(held) = quiet.peek().filter(|held| held.range.start <= at) {
                at = held.range.end;
                continue;
            }
            let Some(character) = self.source[at - self.from..].chars().next() else {
                break;
            };
            if closing(character).is_some() {
                state.open.push(character);
            } else if matches!(character, ')' | ']' | '}') {
                match state.open.last().copied().and_then(closing) {
                    Some(closer) if closer == character => {
                        state.open.pop();
                    }
                    _ => state.closed.push(character),
                }
            }
            at += character.len_utf8();
        }
        if let Some(held) = self.quiet_at(part.end) {
            state.inside = match held.kind {
                QuietKind::String => Inside::String,
                QuietKind::BlockComment => Inside::BlockComment,
                QuietKind::LineComment => {
                    Inside::LineComment(held.range.start.saturating_sub(part.start))
                }
            };
        }
        state
    }
}

/// HTML elements without an end.
pub(crate) const VOID: [&str; 13] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

/// Whether `code` ends with a tag that opens an element.
fn ends_with_opening_tag(code: &str) -> bool {
    let Some(start) = code.strip_suffix('>').and_then(|tag| tag.rfind('<')) else {
        return false;
    };
    let tag = &code[start + 1..code.len() - 1];
    let name = tag.split(|c: char| c.is_whitespace()).next().unwrap_or("");
    // `Array<string>` is a type.
    let is_type = code[..start].ends_with(|c: char| c.is_alphanumeric() || c == '_');
    let fragment = tag.is_empty();
    !is_type
        && !tag.ends_with('/')
        && (fragment || name.starts_with(|c: char| c.is_alphabetic()))
        && !VOID.contains(&name.to_ascii_lowercase().as_str())
}

/// Whether the end of `code` asks for a deeper line by the rule of its language, brackets aside.
pub(crate) fn opens_by_rule(code: &str, language: &Language) -> bool {
    match language.deeper {
        Deeper::Brackets => false,
        Deeper::Colon => code.ends_with(':'),
        Deeper::Words(words) => {
            let word = code
                .rsplit(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("");
            words.contains(&word)
        }
        Deeper::Tags => ends_with_opening_tag(code),
    }
}

/// The column where a line belongs whose first characters are `text` and whose lines above are `above`, the
/// nearest first. `None` where the language does not say, as behind a block that only its indent ends.
pub(crate) fn column_below(
    above: impl Iterator<Item = usize>,
    text: &str,
    code: &Code,
    place: &Place,
) -> Option<usize> {
    let width = place.indent.width.max(1);
    let only_opens = place.language.deeper == Deeper::Colon;
    for line in above {
        let part = line_start(line, place.buffer)..line_end(line, place.buffer);
        if part.start < code.from {
            break;
        }
        let held = code.text(part.clone());
        if held.trim().is_empty() || code.goes_on(part.start) {
            continue;
        }
        let state = code.read(part);
        let indent = indent_of(held);
        let (held, in_code) = match state.inside {
            Inside::Code => (held, true),
            Inside::LineComment(at) => (&held[..at], true),
            Inside::String | Inside::BlockComment => (held, false),
        };
        let deeper =
            in_code && (!state.open.is_empty() || opens_by_rule(held.trim_end(), place.language));
        if only_opens && !deeper {
            return None;
        }
        let closes = text.starts_with([')', ']', '}'])
            || (place.language.deeper == Deeper::Tags && text.starts_with("</"));
        let column = seen_column(indent, indent.len(), width) + if deeper { width } else { 0 };
        return Some(column.saturating_sub(if closes { width } else { 0 }));
    }
    (!only_opens).then_some(0)
}

/// `line` with its indent `by` columns further in, or out when negative.
pub(crate) fn shifted(line: &str, by: isize, place: &Place) -> String {
    let indent = indent_of(line);
    if by == 0 || indent.len() == line.len() {
        return line.to_owned();
    }
    let column = seen_column(indent, indent.len(), place.indent.width.max(1));
    place.indent.to_column(column.saturating_add_signed(by)) + &line[indent.len()..]
}
