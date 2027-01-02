//! A document as plain values, with the place of each in the text.

use std::collections::HashMap;
use std::ops::Range;

use jsonc_parser::ast;
use jsonc_parser::common::Ranged;
use jsonc_parser::{parse_to_ast, CollectOptions, ParseOptions};
use saphyr_parser::{Event, Parser, ScalarStyle, Span};
use serde_json::{Map, Number, Value};

use crate::Language;

/// Deeper or larger is no file that a person writes; a few lines of YAML can ask for billions of values.
const DEEPEST: usize = 100;
const MOST: usize = 500_000;

/// Byte ranges.
#[derive(Debug, Clone)]
pub(crate) struct Spot {
    /// Of its name in the object around it.
    pub name: Option<Range<usize>>,
    pub value: Range<usize>,
}

#[derive(Debug, Default)]
pub(crate) struct Document {
    pub value: Value,
    /// By JSON pointer.
    pub spots: HashMap<String, Spot>,
    /// The pointers of values with a tag of their own: only the program that reads the file knows what they become.
    pub unknown: Vec<String>,
}

/// Nothing when the text has an error; that is reported elsewhere.
pub(crate) fn read(language: Language, text: &str) -> Option<Vec<Document>> {
    match language {
        Language::Json => json(text).map(|document| vec![document]),
        Language::Yaml => yaml(text),
    }
}

pub(crate) fn below(pointer: &str, name: &str) -> String {
    format!("{pointer}/{}", name.replace('~', "~0").replace('/', "~1"))
}

fn json(text: &str) -> Option<Document> {
    // Whether comments may be there is checked elsewhere.
    let rules = ParseOptions { allow_comments: true, allow_trailing_commas: true, ..ParseOptions::default() };
    let parsed = parse_to_ast(text, &CollectOptions::default(), &rules).ok()?.value?;
    let mut document = Document::default();
    document.value = json_value(&parsed, String::new(), None, &mut document, 0)?;
    Some(document)
}

fn json_value(
    value: &ast::Value<'_>,
    pointer: String,
    name: Option<Range<usize>>,
    document: &mut Document,
    depth: usize,
) -> Option<Value> {
    if depth > DEEPEST {
        return None;
    }
    let range = value.range();
    let read = match value {
        ast::Value::Object(object) => {
            let mut map = Map::new();
            for property in &object.properties {
                let name = property.name.as_str();
                let spot = property.name.range();
                let pointer = below(&pointer, name);
                let value = json_value(&property.value, pointer, Some(spot.start..spot.end), document, depth + 1)?;
                map.insert(name.to_owned(), value);
            }
            Value::Object(map)
        }
        ast::Value::Array(array) => {
            let read = |(at, value)| json_value(value, format!("{pointer}/{at}"), None, document, depth + 1);
            Value::Array(array.elements.iter().enumerate().map(read).collect::<Option<_>>()?)
        }
        ast::Value::StringLit(text) => Value::String(text.value.to_string()),
        ast::Value::NumberLit(number) => number.value.parse::<Number>().map_or(Value::Null, Value::Number),
        ast::Value::BooleanLit(is) => Value::Bool(is.value),
        ast::Value::NullKeyword(_) => Value::Null,
    };
    document.spots.insert(pointer, Spot { name, value: range.start..range.end });
    Some(read)
}

/// The values of a mapping or a list that is not complete yet.
struct Open {
    pointer: String,
    name: Option<Range<usize>>,
    start: usize,
    anchor: usize,
    parts: Parts,
}

enum Parts {
    List(Vec<Value>),
    /// With the name that waits for its value, and what `<<` brings in.
    Mapping(Map<String, Value>, Option<(String, Range<usize>)>, Vec<Value>),
}

pub(crate) fn yaml(text: &str) -> Option<Vec<Document>> {
    let bytes: Vec<usize> = text.char_indices().map(|(at, _)| at).chain([text.len()]).collect();
    let range = |span: Span| {
        let byte = |at: usize| bytes[at.min(bytes.len() - 1)];
        byte(span.start.index())..byte(span.end.index())
    };
    let mut documents = Vec::new();
    let mut document = Document::default();
    let mut open: Vec<Open> = Vec::new();
    let mut anchors: HashMap<usize, Value> = HashMap::new();
    let mut left = MOST;
    for event in Parser::new_from_str(text) {
        let (event, span) = event.ok()?;
        let span = range(span);
        let (value, anchor, spot) = match event {
            Event::DocumentStart(_) => {
                document = Document::default();
                anchors.clear();
                continue;
            }
            Event::DocumentEnd => {
                documents.push(std::mem::take(&mut document));
                continue;
            }
            Event::MappingStart(anchor, ref tag) | Event::SequenceStart(anchor, ref tag) => {
                let (pointer, name) = place(&open);
                if tag.as_ref().is_some_and(|tag| !is_standard(&tag.handle)) {
                    document.unknown.push(pointer.clone());
                }
                let parts = match event {
                    Event::MappingStart(..) => Parts::Mapping(Map::new(), None, Vec::new()),
                    _ => Parts::List(Vec::new()),
                };
                open.push(Open { pointer, name, start: span.start, anchor, parts });
                if open.len() > DEEPEST {
                    return None;
                }
                continue;
            }
            Event::MappingEnd | Event::SequenceEnd => {
                let done = open.pop()?;
                let value = match done.parts {
                    Parts::List(values) => Value::Array(values),
                    Parts::Mapping(mut own, _, merged) => {
                        // What stands there itself counts more than what is merged in.
                        for (name, value) in merged.into_iter().flat_map(flat).flatten() {
                            own.entry(name).or_insert(value);
                        }
                        Value::Object(own)
                    }
                };
                // The end of a block is where the next thing begins.
                let written = text[done.start..span.start.max(done.start)].trim_end().len();
                let end = if span.is_empty() { done.start + written } else { span.end };
                (value, done.anchor, Spot { name: done.name, value: done.start..end })
            }
            Event::Scalar(text, style, anchor, tag) => {
                if let Some(name) = waits_for_name(&mut open) {
                    *name = Some((text.into_owned(), span));
                    continue;
                }
                let tagged = tag.as_deref().map(|tag| (is_standard(&tag.handle), tag.suffix.as_str()));
                let (pointer, name) = place(&open);
                let value = match tagged {
                    Some((true, "str")) => Value::String(text.into_owned()),
                    None | Some((true, _)) if matches!(style, ScalarStyle::Plain) => plain(&text),
                    Some((false, _)) => {
                        document.unknown.push(pointer);
                        Value::String(text.into_owned())
                    }
                    _ => Value::String(text.into_owned()),
                };
                (value, anchor, Spot { name, value: span })
            }
            Event::Alias(anchor) => {
                let value = anchors.get(&anchor).cloned().unwrap_or_default();
                left = left.checked_sub(count(&value))?;
                if let Some(name) = waits_for_name(&mut open) {
                    *name = Some((value.as_str().unwrap_or_default().to_owned(), span));
                    continue;
                }
                let (_, name) = place(&open);
                (value, 0, Spot { name, value: span })
            }
            _ => continue,
        };
        if anchor > 0 {
            left = left.checked_sub(count(&value))?;
            anchors.insert(anchor, value.clone());
        }
        document.spots.insert(place(&open).0, spot);
        match open.last_mut().map(|open| &mut open.parts) {
            None => document.value = value,
            Some(Parts::List(values)) => values.push(value),
            Some(Parts::Mapping(values, name, merged)) => match name.take() {
                Some((name, _)) if name == "<<" => merged.push(value),
                Some((name, _)) => {
                    values.insert(name, value);
                }
                // A mapping or a list as a name: no schema speaks about it.
                None => *name = Some((String::new(), 0..0)),
            },
        }
    }
    Some(documents)
}

/// The mapping that now gets a name, when there is one.
fn waits_for_name(open: &mut [Open]) -> Option<&mut Option<(String, Range<usize>)>> {
    match &mut open.last_mut()?.parts {
        Parts::Mapping(_, name, _) if name.is_none() => Some(name),
        _ => None,
    }
}

/// The pointer of the value that comes now, and the place of its name.
fn place(open: &[Open]) -> (String, Option<Range<usize>>) {
    match open.last() {
        None => (String::new(), None),
        Some(open) => match &open.parts {
            Parts::List(values) => (format!("{}/{}", open.pointer, values.len()), None),
            Parts::Mapping(_, Some((name, range)), _) => (below(&open.pointer, name), Some(range.clone())),
            Parts::Mapping(_, None, _) => (below(&open.pointer, ""), None),
        },
    }
}

fn flat(value: Value) -> Vec<Map<String, Value>> {
    match value {
        Value::Object(map) => vec![map],
        Value::Array(values) => values.into_iter().flat_map(flat).collect(),
        _ => Vec::new(),
    }
}

fn count(value: &Value) -> usize {
    match value {
        Value::Array(values) => 1 + values.iter().map(count).sum::<usize>(),
        Value::Object(values) => 1 + values.values().map(count).sum::<usize>(),
        _ => 1,
    }
}

fn is_standard(handle: &str) -> bool {
    handle == "!!" || handle == "tag:yaml.org,2002:"
}

/// What a word without quotes means in YAML 1.2.
pub(crate) fn plain(text: &str) -> Value {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Value::Null,
        "true" | "True" | "TRUE" => return Value::Bool(true),
        "false" | "False" | "FALSE" => return Value::Bool(false),
        _ => {}
    }
    let whole = match (text.strip_prefix("0x"), text.strip_prefix("0o")) {
        (Some(digits), _) => i64::from_str_radix(digits, 16).ok(),
        (_, Some(digits)) => i64::from_str_radix(digits, 8).ok(),
        _ => text.parse().ok(),
    };
    if let Some(whole) = whole {
        return Value::Number(whole.into());
    }
    let looks_so = text.trim_start_matches(['-', '+']).starts_with(|first: char| first.is_ascii_digit() || first == '.')
        && text.contains(|letter: char| letter.is_ascii_digit());
    let number = text.parse::<f64>().ok().filter(|_| looks_so).and_then(Number::from_f64);
    number.map_or_else(|| Value::String(text.to_owned()), Value::Number)
}
