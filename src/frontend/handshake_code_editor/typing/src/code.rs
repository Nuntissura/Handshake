//! What one line of code says about the place behind it: in a string, in a comment, which bracket is open.

use handshake_code_editor_highlight::Language;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Inside {
    Code,
    String,
    /// The byte of the line where a comment up to the end of the line starts.
    LineComment(usize),
    BlockComment,
}

pub(crate) struct LineState {
    pub inside: Inside,
    /// The brackets that the line opens and does not close, the innermost last.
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

/// Reads `line` from its start. What a line above left open is not known here.
pub(crate) fn read(line: &str, language: &Language) -> LineState {
    let mut state = LineState {
        inside: Inside::Code,
        open: Vec::new(),
        closed: Vec::new(),
    };
    let mut at = 0;
    let mut previous: Option<char> = None;
    while let Some(character) = line[at..].chars().next() {
        let rest = &line[at..];
        let after_space = previous.is_none_or(char::is_whitespace);
        if let Some((open, close)) = language
            .comments
            .block
            .filter(|(open, _)| rest.starts_with(open))
        {
            match rest[open.len()..].find(close) {
                Some(found) => at += open.len() + found + close.len(),
                None => {
                    state.inside = Inside::BlockComment;
                    return state;
                }
            }
            previous = None;
            continue;
        }
        let mut marks = language.comments.line.iter();
        // `$#` in a shell and `a::b` elsewhere are no comments.
        if marks
            .any(|mark| rest.starts_with(mark) && (*mark == "//" || *mark == "--" || after_space))
        {
            state.inside = Inside::LineComment(at);
            return state;
        }
        let apostrophe_in_word = character == '\'' && previous.is_some_and(char::is_alphanumeric);
        if language.quotes.contains(character) && !apostrophe_in_word {
            match string_end(rest, character) {
                Some(end) => at += end,
                None => {
                    state.inside = Inside::String;
                    return state;
                }
            }
            previous = Some(character);
            continue;
        }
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
        previous = Some(character);
    }
    state
}

/// The end of the string that starts `text`.
fn string_end(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (at, character) in text.char_indices().skip(1) {
        match character {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            _ if character == quote => return Some(at + character.len_utf8()),
            _ => {}
        }
    }
    None
}
