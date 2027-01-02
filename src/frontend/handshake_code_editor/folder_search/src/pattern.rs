//! The searched text as a regular expression.

use std::ops::{ControlFlow, Range};

use fancy_regex::{Captures, Regex, RegexBuilder};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub is_regex: bool,
}

#[derive(Debug, Clone)]
pub struct Pattern {
    regex: Regex,
    /// The expression without the boundaries of whole words, which are slow to look for. A text in which this
    /// finds nothing has no match.
    quick: Regex,
    pub(crate) is_regex: bool,
    /// The line breaks in a match. An expression that names none cannot find one, so a match stays inside one
    /// line. `None` when it depends on the text.
    pub(crate) breaks: Option<usize>,
}

/// A line break in the expression also finds the Windows one. True when there is such a break.
fn with_line_breaks(text: &str) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let (mut any, mut in_class, mut after_return) = (false, false, false);
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        let (token, is_break) = match ch {
            '\\' => match chars.next() {
                Some(next) => (format!("\\{next}"), next == 'n'),
                None => ("\\".to_owned(), false),
            },
            other => (other.to_string(), other == '\n'),
        };
        match token.as_str() {
            "[" => in_class = true,
            "]" => in_class = false,
            _ => {}
        }
        any |= is_break;
        if is_break && !in_class && !after_return {
            out.push_str(r"\r?\n");
        } else {
            out.push_str(&token);
        }
        after_return = token == r"\r" || token == "\r";
    }
    (out, any)
}

impl Query {
    /// Capitals count when the text has one. What stands behind a backslash in an expression is no letter to search for.
    pub fn with_smart_case(mut self) -> Self {
        let mut letters = self.text.chars();
        while let Some(letter) = letters.next() {
            if self.is_regex && letter == '\\' {
                letters.next();
            } else if letter.is_uppercase() {
                self.case_sensitive = true;
            }
        }
        self
    }
}

fn is_word(ch: Option<char>) -> bool {
    ch.is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
}

impl Pattern {
    /// The error is a sentence for the person.
    pub fn new(query: &Query) -> Result<Self, String> {
        if query.text.is_empty() {
            return Err("Type what to search for.".to_owned());
        }
        let text = if query.is_regex { query.text.clone() } else { fancy_regex::escape(&query.text).into_owned() };
        let (mut text, breaks) = with_line_breaks(&text);
        let build = |text: &str| {
            RegexBuilder::new(text)
                .case_insensitive(!query.case_sensitive)
                .multi_line(true)
                .crlf(true)
                .build()
                .map_err(|error| format!("This regular expression is not valid: {error}"))
        };
        let quick = build(&text)?;
        if query.whole_word {
            // For plain text only an end that is a letter, digit or underscore needs a boundary.
            let (first, last) = (query.text.chars().next(), query.text.chars().next_back());
            let before = if query.is_regex || is_word(first) { r"\b{start-half}" } else { "" };
            let after = if query.is_regex || is_word(last) { r"\b{end-half}" } else { "" };
            text = format!("{before}(?:{text}){after}");
        }
        let breaks = match (breaks, query.is_regex) {
            (false, _) => Some(0),
            (true, false) => Some(query.text.matches('\n').count()),
            (true, true) => None,
        };
        Ok(Self { regex: build(&text)?, quick, is_regex: query.is_regex, breaks })
    }

    /// Every match that is not empty, with its range in the text, in order, until `found` breaks off. An
    /// error is an expression that takes too long on this text.
    pub(crate) fn each<'t>(
        &self,
        text: &'t str,
        mut found: impl FnMut(Captures<'t, str>, Range<usize>) -> ControlFlow<()>,
    ) -> Result<(), String> {
        let mut part = |from: usize, part: &'t str| -> Result<ControlFlow<()>, String> {
            for captures in self.regex.captures_iter(part) {
                let captures = captures.map_err(|error| format!("the search was given up: {error}"))?;
                let Some(whole) = captures.get(0).map(|whole| whole.range()) else { continue };
                if whole.is_empty() {
                    continue;
                }
                let range = from + whole.start..from + whole.end;
                if found(captures, range).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            Ok(ControlFlow::Continue(()))
        };
        if self.breaks != Some(0) {
            return part(0, text).map(drop);
        }
        if !self.is_regex && !self.quick.is_match(text).unwrap_or(true) {
            return Ok(());
        }
        let mut from = 0;
        for line in text.split_inclusive('\n') {
            let own = line.trim_end_matches(['\n', '\r']);
            // Most lines have no match. An expression that takes too long gives its error in `part`.
            if self.quick.is_match(own).unwrap_or(true) && part(from, own)?.is_break() {
                break;
            }
            from += line.len();
        }
        Ok(())
    }
}
