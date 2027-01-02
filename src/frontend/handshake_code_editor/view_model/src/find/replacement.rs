//! What a match becomes: a fixed text, or one built from the groups of a regular expression.

use std::ops::Range;

use handshake_find_replace::{FindQuery, Match};
use handshake_text_mechanics::buffer::TextBuffer;
use regex::{Captures, Regex, RegexBuilder};

pub(super) fn line_break(text: &TextBuffer) -> &'static str {
    // The first line tells for the whole text, as everywhere in the editor.
    if text.slice_to_string(0..1).ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// `\n` in a pattern finds the line break of either kind. In a set such as `[\n]` it stays what it is.
pub(super) fn any_line_break(pattern: &str) -> String {
    let mut result = String::with_capacity(pattern.len());
    let mut characters = pattern.chars();
    let mut in_set = false;
    while let Some(character) = characters.next() {
        match character {
            '\\' => match characters.next() {
                Some('n') if !in_set => result.push_str("(?:\\r?\\n)"),
                Some(escaped) => result.extend(['\\', escaped]),
                None => result.push('\\'),
            },
            '\n' if !in_set => result.push_str("(?:\\r?\\n)"),
            _ => {
                match character {
                    '[' => in_set = true,
                    ']' => in_set = false,
                    _ => {}
                }
                result.push(character);
            }
        }
    }
    result
}

/// How `\u`, `\l`, `\U` and `\L` change the group behind them.
#[derive(Clone, Copy)]
enum Case {
    UpperOne,
    LowerOne,
    Upper,
    Lower,
}

enum Piece {
    Text(String),
    Group(usize, Vec<Case>),
}

pub(super) struct Replacement {
    pieces: Vec<Piece>,
    /// For a replacement with groups, what finds them again.
    regex: Option<Regex>,
    preserve_case: bool,
    text: String,
}

impl Replacement {
    /// `query` is there for a regular expression, `text` is the searched text.
    pub fn new(
        replace: &str,
        query: Option<&FindQuery>,
        preserve_case: bool,
        text: &TextBuffer,
    ) -> Self {
        let breaks = line_break(text);
        let Some(query) = query else {
            return Self {
                pieces: vec![Piece::Text(
                    replace.replace("\r\n", "\n").replace('\n', breaks),
                )],
                regex: None,
                preserve_case,
                text: text.to_string(),
            };
        };
        let pieces = parse(replace, breaks);
        let groups = pieces.iter().any(|piece| matches!(piece, Piece::Group(..)));
        let regex = groups.then(|| {
            RegexBuilder::new(&query.pattern)
                .case_insensitive(!query.case_sensitive)
                .build()
                .ok()
        });
        Self {
            pieces,
            regex: regex.flatten(),
            // The capitals of groups come from the text already.
            preserve_case: preserve_case && !groups,
            text: text.to_string(),
        }
    }

    pub fn texts_for(&self, matches: &[Match]) -> Vec<String> {
        matches
            .iter()
            .map(|found| self.text_for(&found.byte_range))
            .collect()
    }

    pub fn text_for(&self, range: &Range<usize>) -> String {
        let found = &self.text[range.clone()];
        let captures = self
            .regex
            .as_ref()
            .and_then(|regex| regex.captures_at(&self.text, range.start))
            .filter(|captures| captures.get(0).is_some_and(|whole| whole.range() == *range));
        let mut result = String::new();
        for piece in &self.pieces {
            match piece {
                Piece::Text(text) => result.push_str(text),
                Piece::Group(0, cases) => result.push_str(&with_case(found, cases)),
                Piece::Group(group, cases) => {
                    result.push_str(&group_text(captures.as_ref(), *group, cases));
                }
            }
        }
        if self.preserve_case {
            like(found, &result)
        } else {
            result
        }
    }
}

/// `$12` is group 12, or group 1 and a 2 when there is no group 12.
fn group_text(captures: Option<&Captures>, group: usize, cases: &[Case]) -> String {
    let Some(captures) = captures else {
        return String::new();
    };
    if group < captures.len() {
        return with_case(captures.get(group).map_or("", |held| held.as_str()), cases);
    }
    if group >= 10 && group / 10 < captures.len() {
        return group_text(Some(captures), group / 10, cases) + &(group % 10).to_string();
    }
    format!("${group}")
}

/// One of `\u` and `\l` counts for one character, `\U` and `\L` for all that follow.
fn with_case(text: &str, cases: &[Case]) -> String {
    let mut cases = cases.iter().peekable();
    let mut result = String::with_capacity(text.len());
    for character in text.chars() {
        match cases.peek().copied() {
            Some(Case::Upper) => result.extend(character.to_uppercase()),
            Some(Case::Lower) => result.extend(character.to_lowercase()),
            Some(Case::UpperOne) => {
                cases.next();
                result.extend(character.to_uppercase());
            }
            Some(Case::LowerOne) => {
                cases.next();
                result.extend(character.to_lowercase());
            }
            None => result.push(character),
        }
    }
    result
}

fn parse(replace: &str, breaks: &str) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut cases = Vec::new();
    let mut characters = replace.replace("\r\n", "\n").chars().collect::<Vec<_>>();
    characters.push('\0');
    let mut at = 0;
    while at + 1 < characters.len() {
        let (character, next) = (characters[at], characters[at + 1]);
        at += 2;
        match (character, next) {
            ('\n', _) => {
                text.push_str(breaks);
                at -= 1;
            }
            ('\\', 'n') => text.push_str(breaks),
            ('\\', 't') => text.push('\t'),
            ('\\', '\\') => text.push('\\'),
            ('\\', 'u') => cases.push(Case::UpperOne),
            ('\\', 'l') => cases.push(Case::LowerOne),
            ('\\', 'U') => cases.push(Case::Upper),
            ('\\', 'L') => cases.push(Case::Lower),
            ('$', '$') => text.push('$'),
            ('$', '&' | '0'..='9') => {
                let mut group = next.to_digit(10).unwrap_or(0) as usize;
                if let Some(digit) = characters[at].to_digit(10).filter(|_| group > 0) {
                    group = group * 10 + digit as usize;
                    at += 1;
                }
                pieces.push(Piece::Text(std::mem::take(&mut text)));
                pieces.push(Piece::Group(group, std::mem::take(&mut cases)));
            }
            _ => {
                text.push(character);
                at -= 1;
            }
        }
    }
    pieces.push(Piece::Text(text));
    pieces
}

/// `text` with the capitals of `found`: all, none, or those of the first letter, and of each part between dashes or
/// underscores when both have as many parts.
fn like(found: &str, text: &str) -> String {
    for separator in ['-', '_'] {
        let parts = found.split(separator).count();
        if parts > 1 && parts == text.split(separator).count() {
            let pairs = found.split(separator).zip(text.split(separator));
            let parts: Vec<String> = pairs.map(|(found, text)| like(found, text)).collect();
            return parts.join(&separator.to_string());
        }
    }
    let (upper, lower) = (found.to_uppercase(), found.to_lowercase());
    if upper == lower {
        return text.to_owned();
    }
    if found == upper {
        return text.to_uppercase();
    }
    if found == lower {
        return text.to_lowercase();
    }
    let mut characters = text.chars();
    let first = characters.next().into_iter();
    let rest = characters.as_str();
    if found.starts_with(char::is_uppercase) {
        first.flat_map(char::to_uppercase).collect::<String>() + rest
    } else if found.starts_with(char::is_lowercase) {
        first.flat_map(char::to_lowercase).collect::<String>() + rest
    } else {
        text.to_owned()
    }
}
