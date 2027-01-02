//! Comments, strings, numbers, keywords and keys, found in one pass with what the language table says. They are the
//! first colours of a language without a tree-sitter grammar, and the only ones when its TextMate grammar fails.

use crate::languages::{Colours, Language};
use crate::{HighlightScope, HighlightSpan, Quiet, QuietKind};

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
    pub keys: Keys,
    /// Tags with attributes. Quotes and names count only inside a tag.
    pub markup: bool,
    /// Words that start with a backslash or an at sign are commands.
    pub commands: bool,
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

/// The end of the string that opens at `at` with `mark`, and whether it is closed. Without a closing mark it ends
/// with the line or, if `long`, with the text.
fn string_end(source: &str, at: usize, mark: &str, long: bool) -> (usize, bool) {
    let inside = at + mark.len();
    let mut escaped = false;
    for (index, character) in source[inside..].char_indices() {
        let here = inside + index;
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if source[here..].starts_with(mark) {
            return (here + mark.len(), true);
        } else if !long && matches!(character, '\n' | '\r') {
            return (here, false);
        }
    }
    (source.len(), false)
}

/// The end of a stretch of a template string from `at` on, and whether the string is closed there. Without that it
/// stops before the `${` of code, or at the end of the text.
fn template_end(source: &str, at: usize) -> (usize, bool) {
    let mut escaped = false;
    for (index, character) in source[at..].char_indices() {
        let here = at + index;
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '`' {
            return (here + 1, true);
        } else if source[here..].starts_with("${") {
            return (here, false);
        }
    }
    (source.len(), false)
}

/// The comments and strings of `source`, for a language with or without a grammar.
pub(crate) fn scan_quiet(language: &Language, source: &str) -> Vec<Quiet> {
    let words = match &language.colours {
        Colours::Words(words) => *words,
        _ => Words {
            words: &[],
            any_case: false,
            keys: Keys::None,
            markup: language
                .comments
                .block
                .is_some_and(|(open, _)| open == "<!--"),
            commands: false,
        },
    };
    let mut parts = Vec::new();
    read(
        language,
        &words,
        source,
        |_, _, _| {},
        |part| parts.push(part),
    );
    parts
}

/// The coloured ranges of `source`, in order and without overlap. Empty for a language with a grammar.
pub(crate) fn scan(language: &Language, source: &str) -> Vec<HighlightSpan> {
    let mut spans = Vec::new();
    if let Colours::Words(words) = &language.colours {
        let colour = |start: usize, end: usize, scope| {
            if end > start {
                let byte_range = start..end;
                spans.push(HighlightSpan { byte_range, scope });
            }
        };
        read(language, words, source, colour, |_| {});
    }
    spans
}

/// The one pass over a text. Every coloured range goes to `push`, and comments and strings to `quiet` too.
fn read(
    language: &Language,
    words: &Words,
    source: &str,
    mut push: impl FnMut(usize, usize, HighlightScope),
    mut quiet: impl FnMut(Quiet),
) {
    if source.len() > LARGEST {
        return;
    }
    // Style sheets have names with a dash in them.
    let name = |character: char| {
        is_name(character) || (character == '-' && (words.markup || words.keys == Keys::Colon))
    };
    let mut at = 0;
    let mut in_tag = false;
    let has_templates = matches!(language.id, "javascript" | "typescript" | "typescriptreact");
    // For each template string whose code is being read, how many braces are open around that code.
    let mut templates: Vec<usize> = Vec::new();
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
            let (end, kind, closed) = match block {
                Some((open, close)) => match rest[open.len()..].find(close) {
                    Some(found) => (
                        at + open.len() + found + close.len(),
                        QuietKind::BlockComment,
                        true,
                    ),
                    None => (source.len(), QuietKind::BlockComment, false),
                },
                None => (line_end(source, at), QuietKind::LineComment, false),
            };
            push(at, end, HighlightScope::Comment);
            quiet(Quiet::whole(at..end, kind, closed));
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

        let goes_on = character == '}' && templates.last() == Some(&braces);
        if goes_on || (has_templates && character == '`') {
            if goes_on {
                templates.pop();
                at += 1;
            }
            let (end, closed) = template_end(source, at + usize::from(!goes_on));
            push(at, end, HighlightScope::String);
            quiet(Quiet::piece(at..end, !goes_on, closed));
            at = end;
            if !closed && end < source.len() {
                templates.push(braces);
                at += 2;
            }
            previous = Some('`');
            continue;
        }

        // An apostrophe inside a word opens nothing.
        if language.quotes.contains(character)
            && !(character == '\'' && previous.is_some_and(char::is_alphanumeric))
        {
            let long = language
                .long_quotes
                .iter()
                .filter(|mark| rest.starts_with(**mark));
            let long = long.max_by_key(|mark| mark.len());
            let mark = long.copied().unwrap_or(&rest[..character.len_utf8()]);
            let (end, closed) = string_end(source, at, mark, long.is_some());
            push(at, end, HighlightScope::String);
            quiet(Quiet::whole(at..end, QuietKind::String, closed));
            at = end;
            previous = Some(character);
            continue;
        }
        // Where the apostrophe opens no string, `'"'` is still one character.
        if character == '\'' {
            let inside = rest[1..].strip_prefix('\\').unwrap_or(&rest[1..]);
            let behind = inside.chars().next().map(|held| &inside[held.len_utf8()..]);
            if let Some(after) = behind.and_then(|behind| behind.strip_prefix('\'')) {
                let end = source.len() - after.len();
                push(at, end, HighlightScope::String);
                quiet(Quiet::whole(at..end, QuietKind::String, true));
                at = end;
                previous = Some(character);
                continue;
            }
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
        if words.commands && matches!(character, '\\' | '@') {
            let tail = rest[1..].trim_start_matches(char::is_alphabetic);
            // `\%` is a sign, not a comment.
            let sign = rest[1..].chars().next().map_or(0, char::len_utf8);
            let end = (source.len() - tail.len()).max(at + 1 + sign);
            push(at, end, HighlightScope::Keyword);
            at = end;
            previous = None;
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
}
