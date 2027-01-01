//! `/regular expression/format/options`, which changes the text of a stop or variable.

use std::iter::Peekable;
use std::str::Chars;

use fancy_regex::{Captures, Regex, RegexBuilder};

#[derive(Debug, Clone)]
enum Change {
    Nothing,
    Upcase,
    Downcase,
    Capitalize,
    Camel,
    Pascal,
    Snake,
    Kebab,
    /// One text when the group matched, the other when it did not.
    If { yes: String, no: String },
    /// This text when the group did not match.
    Or(String),
}

#[derive(Debug, Clone)]
enum Format {
    Text(String),
    Group { number: usize, change: Change },
}

#[derive(Debug, Clone)]
pub struct Transform {
    regex: Regex,
    every: bool,
    format: Vec<Format>,
}

/// The characters up to one of `ends`, which is consumed. A backslash before an end, or before one of `also`,
/// makes it an ordinary character.
fn until(chars: &mut Peekable<Chars<'_>>, ends: &[char], also: &[char]) -> Option<(String, char)> {
    let mut out = String::new();
    loop {
        match chars.next()? {
            '\\' => match chars.next_if(|next| ends.contains(next) || also.contains(next)) {
                Some(next) => out.push(next),
                None => out.push('\\'),
            },
            end if ends.contains(&end) => return Some((out, end)),
            other => out.push(other),
        }
    }
}

fn number(chars: &mut Peekable<Chars<'_>>) -> Option<usize> {
    let mut digits = String::new();
    while let Some(digit) = chars.next_if(char::is_ascii_digit) {
        digits.push(digit);
    }
    digits.parse().ok()
}

/// What follows a `$` in the format.
fn group(chars: &mut Peekable<Chars<'_>>) -> Option<Format> {
    if chars.next_if_eq(&'{').is_none() {
        return Some(Format::Group { number: number(chars)?, change: Change::Nothing });
    }
    let number = number(chars)?;
    let change = match chars.next()? {
        '}' => Change::Nothing,
        ':' => match chars.peek()? {
            '/' => {
                chars.next();
                match until(chars, &['}'], &[])?.0.as_str() {
                    "upcase" => Change::Upcase,
                    "downcase" => Change::Downcase,
                    "capitalize" => Change::Capitalize,
                    "camelcase" => Change::Camel,
                    "pascalcase" => Change::Pascal,
                    "snakecase" => Change::Snake,
                    "kebabcase" => Change::Kebab,
                    _ => Change::Nothing,
                }
            }
            '+' => {
                chars.next();
                Change::If { yes: until(chars, &['}'], &[])?.0, no: String::new() }
            }
            '?' => {
                chars.next();
                let yes = until(chars, &[':'], &[])?.0;
                Change::If { yes, no: until(chars, &['}'], &[])?.0 }
            }
            '-' => {
                chars.next();
                Change::Or(until(chars, &['}'], &[])?.0)
            }
            _ => Change::Or(until(chars, &['}'], &[])?.0),
        },
        _ => return None,
    };
    Some(Format::Group { number, change })
}

fn format(chars: &mut Peekable<Chars<'_>>) -> Option<Vec<Format>> {
    let mut parts = Vec::new();
    let mut text = String::new();
    loop {
        match chars.next()? {
            '/' => break,
            '\\' => text.push(chars.next_if(|next| matches!(next, '\\' | '/' | '$')).unwrap_or('\\')),
            '$' => {
                let mut ahead = chars.clone();
                match group(&mut ahead) {
                    Some(part) => {
                        *chars = ahead;
                        parts.push(Format::Text(std::mem::take(&mut text)));
                        parts.push(part);
                    }
                    None => text.push('$'),
                }
            }
            other => text.push(other),
        }
    }
    parts.push(Format::Text(text));
    Some(parts)
}

fn first_as(word: &str, upper: bool) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else { return String::new() };
    let first: String = if upper { first.to_uppercase().collect() } else { first.to_lowercase().collect() };
    first + chars.as_str()
}

/// The words of a name with capitals, as `firstSecond` or `FirstSecond`.
fn joined(value: &str, upper: bool) -> String {
    value
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .enumerate()
        .map(|(index, word)| first_as(word, upper || index > 0))
        .collect()
}

/// The words of a name in small letters with `joint` between them.
fn apart(value: &str, joint: char) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::new();
    for (at, ch) in chars.iter().enumerate() {
        if ch.is_whitespace() || matches!(ch, '-' | '_') {
            out.push(joint);
            continue;
        }
        let before = at.checked_sub(1).map(|before| chars[before]);
        let after = chars.get(at + 1);
        let starts = ch.is_uppercase()
            && before.is_some_and(|before| {
                before.is_lowercase()
                    || ((before.is_uppercase() || before.is_numeric()) && after.is_some_and(|after| after.is_lowercase()))
            });
        if starts {
            out.push(joint);
        }
        out.extend(ch.to_lowercase());
    }
    out
}

impl Change {
    fn of(&self, value: &str) -> String {
        match self {
            Self::Nothing => value.to_owned(),
            Self::Upcase => value.to_uppercase(),
            Self::Downcase => value.to_lowercase(),
            Self::Capitalize => first_as(value, true),
            Self::Camel => joined(value, false),
            Self::Pascal => joined(value, true),
            Self::Snake => apart(value, '_'),
            Self::Kebab => apart(value, '-'),
            Self::If { yes, no } => if value.is_empty() { no } else { yes }.clone(),
            Self::Or(other) => if value.is_empty() { other } else { value }.to_owned(),
        }
    }
}

impl Transform {
    /// Reads from after the first `/` up to and with the closing `}`.
    pub(crate) fn read(chars: &mut Peekable<Chars<'_>>) -> Option<Self> {
        let mut expression = String::new();
        loop {
            match chars.next()? {
                '/' => break,
                '\\' => match chars.next()? {
                    '/' => expression.push('/'),
                    other => expression.extend(['\\', other]),
                },
                other => expression.push(other),
            }
        }
        let format = format(chars)?;
        let options = until(chars, &['}'], &[])?.0;
        let regex = RegexBuilder::new(&expression)
            .case_insensitive(options.contains('i'))
            .multi_line(options.contains('m'))
            .dot_matches_new_line(options.contains('s'))
            .build()
            .ok()?;
        Some(Self { regex, every: options.contains('g'), format })
    }

    fn formatted(&self, captures: Option<&Captures<'_, str>>) -> String {
        self.format
            .iter()
            .map(|part| match part {
                Format::Text(text) => text.clone(),
                Format::Group { number, change } => {
                    let group = captures.and_then(|captures| captures.get(*number));
                    change.of(group.map_or("", |group| group.as_str()))
                }
            })
            .collect()
    }

    /// The changed text. What the expression does not match stays as it is.
    pub fn apply(&self, text: &str) -> String {
        let mut out = String::new();
        let mut done = 0;
        let mut any = false;
        for captures in self.regex.captures_iter(text).take(if self.every { usize::MAX } else { 1 }) {
            // An expression that takes too long on this text leaves the rest as it is.
            let Ok(captures) = captures else { break };
            let Some(whole) = captures.get(0) else { continue };
            any = true;
            out.push_str(&text[done..whole.start()]);
            out.push_str(&self.formatted(Some(&captures)));
            done = whole.end();
        }
        let has_else = |part: &Format| {
            matches!(part, Format::Group { change: Change::Or(no) | Change::If { no, .. }, .. } if !no.is_empty())
        };
        if !any && self.format.iter().any(has_else) {
            return self.formatted(None);
        }
        out + &text[done..]
    }
}
