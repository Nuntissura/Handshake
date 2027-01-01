//! The body of a snippet: text, stops and variables. What is not valid stays as plain text, as in VS Code.

use std::iter::Peekable;
use std::str::Chars;

use crate::transform::Transform;

/// Stops inside each other deeper than this are read as text.
const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone)]
pub(crate) enum Part {
    Text(String),
    Stop { number: u32, default: Vec<Part>, choices: Vec<String>, transform: Option<Transform> },
    Variable { name: String, default: Vec<Part>, transform: Option<Transform> },
}

enum Name {
    Number(u32),
    Word(String),
}

pub(crate) fn parse(body: &str) -> Vec<Part> {
    parts(&mut body.chars().peekable(), 0).0
}

/// Reads to the end, or inside a stop to its `}`. Also tells whether that `}` was there.
fn parts(chars: &mut Peekable<Chars<'_>>, depth: usize) -> (Vec<Part>, bool) {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut closed = false;
    while let Some(ch) = chars.next() {
        match ch {
            '}' if depth > 0 => {
                closed = true;
                break;
            }
            '\\' => text.push(chars.next_if(|next| matches!(next, '$' | '}' | '\\')).unwrap_or('\\')),
            '$' => {
                let mut ahead = chars.clone();
                match marker(&mut ahead, depth) {
                    Some(part) => {
                        *chars = ahead;
                        if !text.is_empty() {
                            parts.push(Part::Text(std::mem::take(&mut text)));
                        }
                        parts.push(part);
                    }
                    None => text.push('$'),
                }
            }
            other => text.push(other),
        }
    }
    if !text.is_empty() {
        parts.push(Part::Text(text));
    }
    (parts, closed)
}

fn name(chars: &mut Peekable<Chars<'_>>) -> Option<Name> {
    let mut text = String::new();
    if chars.peek()?.is_ascii_digit() {
        while let Some(digit) = chars.next_if(char::is_ascii_digit) {
            text.push(digit);
        }
        return text.parse().ok().map(Name::Number);
    }
    while let Some(ch) = chars.next_if(|ch| ch.is_ascii_alphanumeric() || *ch == '_') {
        text.push(ch);
    }
    (!text.is_empty()).then_some(Name::Word(text))
}

fn choices(chars: &mut Peekable<Chars<'_>>) -> Option<Vec<String>> {
    let mut choices = vec![String::new()];
    loop {
        match chars.next()? {
            '\\' => {
                let escaped = chars.next_if(|next| matches!(next, ',' | '|' | '\\')).unwrap_or('\\');
                choices.last_mut()?.push(escaped);
            }
            ',' => choices.push(String::new()),
            '|' => return chars.next_if_eq(&'}').map(|_| choices),
            other => choices.last_mut()?.push(other),
        }
    }
}

/// What follows a `$`.
fn marker(chars: &mut Peekable<Chars<'_>>, depth: usize) -> Option<Part> {
    let braces = chars.next_if_eq(&'{').is_some();
    let name = name(chars)?;
    let (mut default, mut listed, mut transform) = (Vec::new(), Vec::new(), None);
    if braces {
        match chars.next()? {
            '}' => {}
            ':' if depth < MAX_DEPTH => {
                let (inside, closed) = parts(chars, depth + 1);
                if !closed {
                    return None;
                }
                default = inside;
            }
            '|' if matches!(name, Name::Number(_)) => listed = choices(chars)?,
            '/' => transform = Some(Transform::read(chars)?),
            _ => return None,
        }
    }
    Some(match name {
        Name::Number(number) => Part::Stop { number, default, choices: listed, transform },
        Name::Word(name) => Part::Variable { name, default, transform },
    })
}
