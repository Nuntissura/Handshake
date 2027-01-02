//! What can be typed at a place in a `settings.json`.

use std::ops::Range;

use handshake_settings_registry::{Kind, Level, Registry, Setting, Step};
use jsonc_parser::tokens::Token;
use jsonc_parser::{Scanner, ScannerOptions};
use serde_json::Value;

use crate::layer::languages_of;
use crate::settings::refusal;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    /// The bytes that it replaces.
    pub range: Range<usize>,
    pub insert: String,
    pub name: String,
    pub explanation: String,
}

/// An object or list that is open at the cursor.
enum Open {
    Object { key: Option<String>, colon: bool, known: Vec<String> },
    List { at: usize },
}

/// What stands before the cursor: what is open, and where the word being typed begins.
struct Before {
    open: Vec<Open>,
    word: Option<usize>,
}

const FORM: ScannerOptions = ScannerOptions {
    allow_single_quoted_strings: false,
    allow_hexadecimal_numbers: false,
    allow_unary_plus_numbers: false,
    allow_bare_decimal_point_numbers: false,
    allow_non_finite_numbers: false,
    allow_extended_string_escapes: false,
};

fn before(text: &str) -> Option<Before> {
    let mut scanner = Scanner::new(text, &FORM);
    let mut open = Vec::new();
    loop {
        let token = match scanner.scan() {
            Ok(Some(token)) => token,
            Ok(None) => return Some(Before { open, word: None }),
            // Text in quotes that are not closed yet. Anything else that cannot be read has no completions.
            Err(_) if text[scanner.token_start()..].starts_with('"') => {
                return Some(Before { open, word: Some(scanner.token_start()) });
            }
            Err(_) => return None,
        };
        let is_last = scanner.token_end() == text.len();
        match token {
            Token::CommentLine(_) | Token::CommentBlock(_) if is_last => return None,
            Token::Word(_) | Token::Boolean(_) | Token::Number(_) | Token::Null if is_last => {
                return Some(Before { open, word: Some(scanner.token_start()) });
            }
            Token::OpenBrace => open.push(Open::Object { key: None, colon: false, known: Vec::new() }),
            Token::OpenBracket => open.push(Open::List { at: 0 }),
            Token::CloseBrace | Token::CloseBracket => drop(open.pop()),
            Token::Colon => {
                if let Some(Open::Object { colon, .. }) = open.last_mut() {
                    *colon = true;
                }
            }
            Token::Comma => match open.last_mut() {
                Some(Open::Object { key, colon, .. }) => (*key, *colon) = (None, false),
                Some(Open::List { at }) => *at += 1,
                None => {}
            },
            Token::String(name) => {
                if let Some(Open::Object { key, colon: false, known }) = open.last_mut() {
                    known.push(name.clone().into_owned());
                    *key = Some(name.into_owned());
                }
            }
            _ => {}
        }
    }
}

/// The end of the word that begins at `start`, and whether a colon follows.
fn rest(text: &str, start: usize, cursor: usize) -> (usize, bool) {
    let line = text[cursor..].find(['\r', '\n']).map_or(text.len(), |end| cursor + end);
    let mut scanner = Scanner::new(&text[start..line], &FORM);
    let end = match scanner.scan() {
        Ok(Some(_)) => (start + scanner.token_end()).max(cursor),
        _ => cursor,
    };
    (end, text[end..].trim_start().starts_with(':'))
}

fn values(kind: &Kind, found: &mut Vec<(String, String)>) {
    match kind {
        Kind::OnOff => found.extend([("true".to_owned(), "On".to_owned()), ("false".to_owned(), "Off".to_owned())]),
        Kind::Choice(choices) => {
            found.extend(choices.iter().map(|(name, meaning)| (format!("\"{name}\""), (*meaning).to_owned())));
        }
        Kind::Nothing => found.push(("null".to_owned(), "Nothing chosen".to_owned())),
        Kind::List(_) => found.push(("[]".to_owned(), "An empty list".to_owned())),
        Kind::Table(_) | Kind::TableOf(..) | Kind::Record(_) => found.push(("{}".to_owned(), "An empty table".to_owned())),
        Kind::Either(kinds) => kinds.iter().for_each(|kind| values(kind, found)),
        Kind::Private(kind) => values(kind, found),
        Kind::Whole { .. } | Kind::Number { .. } | Kind::Text | Kind::TextThat(_) => {}
    }
}

fn fields(kind: &Kind) -> Vec<(&str, &str)> {
    match kind {
        Kind::Record(fields) => fields.iter().map(|field| (field.name, field.explanation)).collect(),
        Kind::Either(kinds) => kinds.iter().flat_map(fields).collect(),
        Kind::Private(kind) => fields(kind),
        _ => Vec::new(),
    }
}

/// What can stand at the cursor, which is a byte of the text. The typed word is not used to leave anything out.
pub fn complete(registry: &Registry, text: &str, cursor: usize, level: Level, trusted: bool) -> Vec<Completion> {
    let Some(Before { mut open, word }) = text.get(..cursor).and_then(before) else { return Vec::new() };
    let start = word.unwrap_or(cursor);
    let (end, colon_follows) = word.map_or((cursor, false), |start| rest(text, start, cursor));
    let make = |insert: String, name: String, explanation: String| Completion { range: start..end, insert, name, explanation };

    // At a name the innermost object is where the name goes; at a value its name is part of the path.
    let names = match open.last() {
        Some(Open::Object { key: None, .. }) => match open.pop() {
            Some(Open::Object { known, .. }) => Some(known),
            _ => None,
        },
        Some(Open::Object { colon: false, .. }) | None => return Vec::new(),
        _ => None,
    };
    let mut path: Vec<Step> = Vec::new();
    for part in open {
        match part {
            Open::Object { key: Some(key), .. } => path.push(Step::Name(key)),
            Open::Object { key: None, .. } => return Vec::new(),
            Open::List { at } => path.push(Step::At(at)),
        }
    }
    let for_language = matches!(path.first(), Some(Step::Name(key)) if languages_of(key).is_some());
    if for_language {
        path.remove(0);
    }
    let fits = |setting: &&Setting| refusal(setting, level, for_language, trusted).is_none();

    let Some((first, inside)) = path.split_first() else {
        let Some(known) = names else { return Vec::new() };
        let offered = registry.all().filter(fits).filter(|setting| !known.iter().any(|key| key == setting.key));
        let named = offered.map(|setting| {
            let value = if colon_follows { String::new() } else { format!(": {}", setting.start) };
            make(format!("\"{}\"{value}", setting.key), setting.key.to_owned(), format!("{}. {}", setting.name, setting.explanation))
        });
        return named.collect();
    };
    let Step::Name(key) = first else { return Vec::new() };
    let Some(setting) = registry.get(key).filter(fits) else { return Vec::new() };
    let Some(kind) = inside.iter().try_fold(&setting.kind, |kind, step| kind.inside(step)) else { return Vec::new() };
    if let Some(known) = names {
        let offered = fields(kind).into_iter().filter(|(name, _)| !known.iter().any(|key| key == name));
        let after = if colon_follows { "" } else { ": " };
        return offered.map(|(name, explanation)| make(format!("\"{name}\"{after}"), name.to_owned(), explanation.to_owned())).collect();
    }
    let mut found = Vec::new();
    values(kind, &mut found);
    let start_value = setting.start.to_string();
    if inside.is_empty() && setting.start != Value::Null && !found.iter().any(|(value, _)| *value == start_value) {
        found.push((start_value, "The start value".to_owned()));
    }
    found.into_iter().map(|(value, meaning)| make(value.clone(), value, meaning)).collect()
}
