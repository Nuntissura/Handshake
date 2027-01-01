//! Colours for the languages without a grammar: comments, strings, numbers, keywords and keys, found in one pass
//! with what the language table says.

use crate::languages::{Colours, Language};
use crate::{HighlightScope, HighlightSpan};

/// A longer text stays plain.
const LARGEST: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keys {
    None,
    /// Inside braces, a name followed by `:`.
    Colon,
    /// A name followed by `=`, and `[section]` lines.
    Equals,
}

#[derive(Clone, Copy)]
pub(crate) struct Words {
    pub words: &'static [&'static str],
    /// The words count in capitals and small letters. They are in small letters here.
    pub any_case: bool,
    /// Quotes whose string goes on over the end of a line.
    pub long_quotes: &'static str,
    pub keys: Keys,
    /// Tags with attributes. Quotes and names count only inside a tag.
    pub markup: bool,
}

impl Words {
    fn contains(&self, word: &str) -> bool {
        if self.any_case {
            self.words.contains(&word.to_ascii_lowercase().as_str())
        } else {
            self.words.contains(&word)
        }
    }
}

fn is_name(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// The end of the line that holds `at`, before its break.
fn line_end(source: &str, at: usize) -> usize {
    source[at..]
        .find(['\n', '\r'])
        .map_or(source.len(), |found| at + found)
}

/// The end of the string that opens at `at`. Without a closing quote it ends with the line.
fn string_end(source: &str, at: usize, quote: char, long: bool) -> usize {
    let mut escaped = false;
    for (index, character) in source[at + 1..].char_indices() {
        let here = at + 1 + index;
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == quote {
            return here + 1;
        } else if !long && matches!(character, '\n' | '\r') {
            return here;
        }
    }
    source.len()
}

/// The coloured ranges of `source`, in order and without overlap. Empty for a language with a grammar.
pub(crate) fn scan(language: &Language, source: &str) -> Vec<HighlightSpan> {
    let mut spans = Vec::new();
    let Colours::Words(words) = &language.colours else {
        return spans;
    };
    if source.len() > LARGEST {
        return spans;
    }
    let mut push = |start: usize, end: usize, scope| {
        if end > start {
            let byte_range = start..end;
            spans.push(HighlightSpan { byte_range, scope });
        }
    };
    // Style sheets have names with a dash in them.
    let name = |character: char| {
        is_name(character) || (character == '-' && (words.markup || words.keys == Keys::Colon))
    };
    let mut at = 0;
    let mut in_tag = false;
    let mut braces = 0usize;
    let mut line_is_blank = true;
    let mut previous: Option<char> = None;
    while let Some(character) = source[at..].chars().next() {
        let rest = &source[at..];
        let first_on_line = line_is_blank;
        line_is_blank = character == '\n' || (line_is_blank && character.is_whitespace());

        let block = language
            .comments
            .block
            .filter(|(open, _)| rest.starts_with(open));
        let line_comment = language.comments.line.iter().any(|mark| {
            let head = rest.get(..mark.len());
            // A word as a mark, or a mark that also means something else, counts only at the start of a line.
            let needs_start = mark.ends_with(' ') || words.keys == Keys::Equals || *mark == "::";
            head.is_some_and(|head| head.eq_ignore_ascii_case(mark))
                && (!needs_start || first_on_line)
                && !(*mark == "#" && previous.is_some_and(|previous| !previous.is_whitespace()))
        });
        if block.is_some() || line_comment {
            let end = match block {
                Some((open, close)) => rest[open.len()..]
                    .find(close)
                    .map_or(source.len(), |found| at + open.len() + found + close.len()),
                None => line_end(source, at),
            };
            push(at, end, HighlightScope::Comment);
            at = end;
            previous = None;
            continue;
        }

        if words.markup {
            if character == '<' {
                let tag = rest[1..].trim_start_matches(['/', '!', '?']);
                let start = source.len() - tag.len();
                let end = source.len()
                    - tag
                        .trim_start_matches(|c| name(c) || c == ':' || c == '.')
                        .len();
                if end > start {
                    push(start, end, HighlightScope::Keyword);
                    in_tag = true;
                    at = end;
                    previous = None;
                    continue;
                }
            }
            if character == '>' {
                in_tag = false;
            }
            if !in_tag {
                at += character.len_utf8();
                previous = Some(character);
                continue;
            }
        }

        // An apostrophe inside a word opens nothing.
        if language.quotes.contains(character)
            && !(character == '\'' && previous.is_some_and(char::is_alphanumeric))
        {
            let end = string_end(source, at, character, words.long_quotes.contains(character));
            push(at, end, HighlightScope::String);
            at = end;
            previous = Some(character);
            continue;
        }
        match character {
            '{' => braces += 1,
            '}' => braces = braces.saturating_sub(1),
            _ => {}
        }
        if words.keys == Keys::Equals && character == '[' && first_on_line {
            let end = line_end(source, at);
            let end = source[at..end]
                .rfind(']')
                .map_or(end, |found| at + found + 1);
            push(at, end, HighlightScope::Type);
            at = end;
            previous = Some(']');
            continue;
        }
        let hex_colour = words.keys == Keys::Colon && character == '#' && braces > 0;
        if !previous.is_some_and(is_name) && (character.is_ascii_digit() || hex_colour) {
            let tail = rest[1..].trim_start_matches(|c| is_name(c) || c == '.' || c == '%');
            let end = source.len() - tail.len();
            push(at, end, HighlightScope::Number);
            at = end;
            previous = source[..end].chars().next_back();
            continue;
        }
        if character.is_alphabetic() || character == '_' {
            let end = source.len() - rest.trim_start_matches(name).len();
            let word = &source[at..end];
            let after = source[end..].trim_start_matches([' ', '\t']);
            let key = match words.keys {
                // `a:hover` has no space behind its colon.
                Keys::Colon => {
                    braces > 0
                        && after.starts_with(':')
                        && !after[1..].starts_with(|c| name(c) || c == ':')
                }
                Keys::Equals => after.starts_with('=') || (after.starts_with('.') && first_on_line),
                Keys::None => false,
            };
            if words.markup || key {
                push(at, end, HighlightScope::Type);
            } else if words.contains(word) && previous != Some('.') {
                push(at, end, HighlightScope::Keyword);
            } else if after.starts_with('(') {
                push(at, end, HighlightScope::Function);
            }
            at = end;
            previous = word.chars().next_back();
            continue;
        }
        at += character.len_utf8();
        previous = Some(character);
    }
    spans
}
