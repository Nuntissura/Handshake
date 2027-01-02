//! What is wrong in a `settings.json`, for the JSON editor.

use std::ops::Range;

use handshake_settings_registry::{Level, Registry, Step};
use jsonc_parser::ast;
use jsonc_parser::common::Ranged;
use jsonc_parser::{parse_to_ast, CollectOptions};
use serde_json::Value;

use crate::layer::{languages_of, without_mark, FORM};
use crate::settings::refusal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weight {
    /// The text cannot be read, or the value cannot be used.
    Wrong,
    /// It is right but does not count here.
    Ignored,
    /// Handshake has no such setting. It stays in the text.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    /// In bytes of the text.
    pub range: Range<usize>,
    pub weight: Weight,
    pub text: String,
}

/// The part of the value where the fault is, or the nearest part around it.
fn at<'b, 'a>(mut value: &'b ast::Value<'a>, path: &[Step]) -> &'b ast::Value<'a> {
    for step in path {
        let inner = match (value, step) {
            (ast::Value::Object(object), Step::Name(name)) => {
                object.properties.iter().rev().find(|property| property.name.as_str() == name).map(|property| &property.value)
            }
            (ast::Value::Array(array), Step::At(at)) => array.elements.get(*at),
            _ => None,
        };
        match inner {
            Some(inner) => value = inner,
            None => break,
        }
    }
    value
}

/// Everything that is wrong or has no effect in this text, from top to bottom. `trusted` is about the folder.
pub fn marks(registry: &Registry, text: &str, level: Level, trusted: bool) -> Vec<Mark> {
    let bare = without_mark(text);
    let shift = text.len() - bare.len();
    let mut marks = Vec::new();
    let mut mark = |range: jsonc_parser::common::Range, weight, text| {
        marks.push(Mark { range: range.start + shift..range.end + shift, weight, text });
    };
    let root = match parse_to_ast(bare, &CollectOptions::default(), &FORM) {
        Err(error) => {
            mark(error.range(), Weight::Wrong, error.kind().to_string());
            return marks;
        }
        Ok(read) => read.value,
    };
    let object = match root {
        None => return marks,
        Some(ast::Value::Object(object)) => object,
        Some(other) => {
            mark(other.range(), Weight::Wrong, "The settings have to stand between { and }.".to_owned());
            return marks;
        }
    };
    let mut blocks = vec![(&object, false)];
    while let Some((object, for_language)) = blocks.pop() {
        for (index, property) in object.properties.iter().enumerate() {
            let (key, name) = (property.name.as_str(), property.name.range());
            if object.properties[index + 1..].iter().any(|later| later.name.as_str() == key) {
                mark(name, Weight::Ignored, format!("\"{key}\" stands here again further down. That one counts."));
                continue;
            }
            if !for_language && languages_of(key).is_some() {
                match &property.value {
                    ast::Value::Object(inside) => blocks.push((inside, true)),
                    other => mark(other.range(), Weight::Wrong, "The settings for a language have to stand between { and }.".to_owned()),
                }
                continue;
            }
            let Some(setting) = registry.get(key) else {
                mark(name, Weight::Unknown, format!("Handshake has no setting \"{key}\"."));
                continue;
            };
            for fault in setting.kind.faults(&Value::from(property.value.clone())) {
                mark(at(&property.value, &fault.path).range(), Weight::Wrong, fault.text);
            }
            if let Some(why) = refusal(setting, level, for_language, trusted) {
                mark(name, Weight::Ignored, why);
            }
        }
    }
    marks.sort_by_key(|mark| mark.range.start);
    marks
}
