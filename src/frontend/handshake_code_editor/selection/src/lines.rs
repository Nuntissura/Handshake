//! Where lines and words are in a buffer. Nothing here copies more than one line.

use std::ops::Range;

use handshake_text_mechanics::buffer::TextBuffer;

/// The characters at which the buffer starts a new line.
const BREAKS: [char; 7] = [
    '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
];

/// The number of the line that holds byte `at`.
pub fn line_of(at: usize, buffer: &TextBuffer) -> usize {
    buffer.byte_to_line(at.min(buffer.len_bytes())).unwrap_or(0)
}

/// The start of `line`, or the end of the text when there is no such line.
pub fn line_start(line: usize, buffer: &TextBuffer) -> usize {
    if line >= buffer.len_lines() {
        return buffer.len_bytes();
    }
    buffer
        .line_to_byte(line)
        .unwrap_or_else(|| buffer.len_bytes())
}

/// The text of `line` and, apart from it, its line break.
pub fn line_and_break(line: usize, buffer: &TextBuffer) -> (String, String) {
    let mut text =
        buffer.byte_slice_to_string(line_start(line, buffer)..line_start(line + 1, buffer));
    let kept = match text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix(BREAKS))
    {
        Some(kept) => kept.len(),
        None => text.len(),
    };
    let line_break = text.split_off(kept);
    (text, line_break)
}

/// The text of `line` without its break.
pub fn line_text(line: usize, buffer: &TextBuffer) -> String {
    line_and_break(line, buffer).0
}

/// The end of `line`, before its break.
pub fn line_end(line: usize, buffer: &TextBuffer) -> usize {
    line_start(line, buffer) + line_text(line, buffer).len()
}

/// Where Home goes from `at`: to the first character behind the indent, and from there to the start of the line.
pub fn home_of(at: usize, buffer: &TextBuffer) -> usize {
    let line = line_of(at, buffer);
    let start = line_start(line, buffer);
    let first = start + indent_of(&line_text(line, buffer)).len();
    if at == first {
        start
    } else {
        first
    }
}

/// The line break of this text: that of its first line.
pub fn line_break(buffer: &TextBuffer) -> &'static str {
    if line_and_break(0, buffer).1 == "\r\n" {
        "\r\n"
    } else {
        "\n"
    }
}

/// The spaces and tabs at the start of `line`.
pub fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

pub fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// The characters of one kind around `at` on its line; `kind` names the kind of a character.
fn run_at<K: PartialEq>(
    at: usize,
    buffer: &TextBuffer,
    kind: impl Fn(char) -> Option<K>,
) -> Range<usize> {
    let line = line_of(at, buffer);
    let start = line_start(line, buffer);
    let text = line_text(line, buffer);
    let inside = at.saturating_sub(start).min(text.len());
    let Some((before, after)) = text.split_at_checked(inside) else {
        return at..at;
    };
    let wanted = after
        .chars()
        .next()
        .and_then(&kind)
        .or_else(|| before.chars().next_back().and_then(&kind));
    if wanted.is_none() {
        return at..at;
    }
    let same = |character: char| kind(character) == wanted;
    let from = start + before.trim_end_matches(same).len();
    let to = start + text.len() - after.trim_start_matches(same).len();
    from..to
}

/// The word at `at` or just before it. Empty beside words.
pub fn word_around(at: usize, buffer: &TextBuffer) -> Range<usize> {
    run_at(at, buffer, |character| is_word(character).then_some(()))
}

/// The word at `at`, or the spaces or signs there.
pub(crate) fn run_around(at: usize, buffer: &TextBuffer) -> Range<usize> {
    let word = word_around(at, buffer);
    if !word.is_empty() {
        return word;
    }
    run_at(at, buffer, |character| Some(character.is_whitespace()))
}

/// The column of byte `inside` of `line` as it is seen, with tabs `tab` wide.
pub fn seen_column(line: &str, inside: usize, tab: usize) -> usize {
    let before = line.char_indices().take_while(|(at, _)| *at < inside);
    before.fold(0, |column, (_, character)| after(column, character, tab))
}

/// The byte of `line` nearest to the seen `column`.
pub fn byte_at_column(line: &str, column: usize, tab: usize) -> usize {
    let mut seen = 0;
    for (at, character) in line.char_indices() {
        let next = after(seen, character, tab);
        if next > column {
            return if column - seen < next - column {
                at
            } else {
                at + character.len_utf8()
            };
        }
        seen = next;
    }
    line.len()
}

fn after(column: usize, character: char, tab: usize) -> usize {
    if character == '\t' {
        let tab = tab.max(1);
        (column / tab + 1) * tab
    } else {
        column + 1
    }
}
