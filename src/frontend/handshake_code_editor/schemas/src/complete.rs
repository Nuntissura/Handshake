use std::ops::Range;

use referencing::ResourceRef;
use serde_json::{Map, Value};

use crate::cursor::{find, Step};
use crate::schema::Part;
use crate::{Language, Schema};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    Name,
    Value,
}

/// Something that may stand at the caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub kind: SuggestionKind,
    pub label: String,
    /// What kind of value it is.
    pub detail: Option<String>,
    pub documentation: Option<String>,
    /// In bytes of the text, and what takes its place.
    pub replace: Range<usize>,
    pub text: String,
    /// A further insertion behind it, such as the colon after the closing quote.
    pub also: Option<(usize, String)>,
    /// What has been typed of it.
    pub typed: String,
}

/// A schema can refer to itself.
const DEEPEST: usize = 24;

impl Schema {
    /// What may stand at the byte `at` of `text`, which may be half written.
    pub fn complete(&self, language: Language, text: &str, at: usize) -> Vec<Suggestion> {
        let (Some(cursor), Some(root)) = (find(language, text, at), self.root()) else { return Vec::new() };
        // The object that the neighbours are in.
        let object = if cursor.name { cursor.path.len() } else { cursor.path.len().saturating_sub(1) };
        let none = Map::new();
        let beside = |depth: usize| if depth == object { &cursor.beside } else { &none };
        let mut parts = opened(&root, beside(0));
        for (depth, step) in cursor.path.iter().enumerate() {
            parts = parts.iter().flat_map(|part| inside(part, step)).flat_map(|part| opened(&part, beside(depth + 1))).collect();
        }
        let mut found: Vec<Suggestion> = Vec::new();
        let mut add = |kind, label: String, detail, documentation, text: String, also| {
            if !found.iter().any(|known| known.kind == kind && known.label == label) {
                let (replace, typed) = (cursor.replace.clone(), cursor.typed.clone());
                found.push(Suggestion { kind, label, detail, documentation, replace, text, also, typed });
            }
        };
        for part in parts.iter().filter(|_| cursor.name) {
            let names = part.value["properties"].as_object().into_iter().flatten();
            let more = part.value["propertyNames"]["enum"].as_array().into_iter().flatten().filter_map(Value::as_str);
            let names = names.map(|(name, value)| (name.as_str(), Some(value))).chain(more.map(|name| (name, None)));
            for (name, value) in names.filter(|(name, _)| !cursor.beside.contains_key(*name)) {
                let about = value.and_then(|value| enter(part, value)).map(|part| opened(&part, &none)).unwrap_or_default();
                if about.iter().any(|part| is_old(part.value)) {
                    continue;
                }
                let written = match language {
                    Language::Json => Value::from(name).to_string(),
                    Language::Yaml => yaml_text(name),
                };
                let (text, also) = match (cursor.quoted, cursor.has_colon) {
                    (true, colon) => {
                        let also = (!colon).then(|| (cursor.replace.end + 1, ": ".to_owned()));
                        (written[1..written.len() - 1].to_owned(), also)
                    }
                    (false, true) => (written, None),
                    (false, false) => (format!("{written}: "), None),
                };
                add(SuggestionKind::Name, name.to_owned(), kinds(&about), described(&about), text, also);
            }
        }
        for part in parts.iter().filter(|_| cursor.value) {
            for value in values(part.value) {
                let label = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                let text = match (language, value.as_str()) {
                    (_, None) if cursor.quoted || !(value.is_number() || value.is_boolean() || value.is_null()) => continue,
                    (Language::Yaml, Some(text)) => yaml_text(text),
                    _ if cursor.quoted => {
                        let written = value.to_string();
                        written[1..written.len() - 1].to_owned()
                    }
                    _ => value.to_string(),
                };
                add(SuggestionKind::Value, label, None, described(std::slice::from_ref(part)), text, None);
            }
        }
        found
    }
}

/// The values that a schema names, and both truth values where one of them must stand.
fn values(schema: &Value) -> Vec<Value> {
    let mut all: Vec<Value> = schema["enum"].as_array().cloned().unwrap_or_default();
    all.extend(schema.get("const").cloned());
    if has_kind(schema, "boolean") {
        all.extend([Value::Bool(true), Value::Bool(false)]);
    }
    if has_kind(schema, "null") {
        all.push(Value::Null);
    }
    all.extend(schema.get("default").cloned());
    all.extend(schema["examples"].as_array().into_iter().flatten().cloned());
    all
}

fn has_kind(schema: &Value, kind: &str) -> bool {
    match &schema["type"] {
        Value::String(one) => one == kind,
        Value::Array(several) => several.iter().any(|one| one == kind),
        _ => false,
    }
}

fn is_old(schema: &Value) -> bool {
    schema["deprecated"] == Value::Bool(true) || schema["deprecationMessage"].is_string() || schema["doNotSuggest"] == Value::Bool(true)
}

fn kinds(parts: &[Part<'_>]) -> Option<String> {
    let mut all: Vec<&str> = Vec::new();
    for part in parts {
        let kinds = match &part.value["type"] {
            Value::Array(kinds) => kinds.iter().collect(),
            kind => vec![kind],
        };
        for kind in kinds.into_iter().filter_map(Value::as_str) {
            if !all.contains(&kind) {
                all.push(kind);
            }
        }
    }
    (!all.is_empty()).then(|| all.join(" or "))
}

fn described(parts: &[Part<'_>]) -> Option<String> {
    let of = |name: &str| parts.iter().find_map(|part| part.value[name].as_str()).filter(|text| !text.trim().is_empty());
    ["markdownDescription", "description", "title"].into_iter().find_map(of).map(str::to_owned)
}

/// Quotes only where YAML would otherwise read something else.
fn yaml_text(text: &str) -> String {
    let safe = text.starts_with(|first: char| first.is_alphanumeric() || "_./$".contains(first))
        && !text.contains(": ")
        && !text.contains(" #")
        && !text.ends_with([':', ' '])
        && !text.contains(char::is_control)
        && crate::read::plain(text).is_string();
    // YAML 1.1 read these as truth values, and many programs still do.
    let old_truth = ["yes", "no", "on", "off", "y", "n"].contains(&text.to_ascii_lowercase().as_str());
    if safe && (!old_truth || text == "on") { text.to_owned() } else { Value::from(text).to_string() }
}

fn enter<'a>(part: &Part<'a>, value: &'a Value) -> Option<Part<'a>> {
    let resolver = part.resolver.in_subresource(ResourceRef::from_contents(value)).ok()?;
    value.is_object().then_some(Part { value, resolver })
}

/// A schema and all that it is made of. Forms that the values beside the caret rule out are left away.
fn opened<'a>(part: &Part<'a>, beside: &Map<String, Value>) -> Vec<Part<'a>> {
    let mut all = Vec::new();
    open(part, beside, &mut all, 0);
    all
}

fn open<'a>(part: &Part<'a>, beside: &Map<String, Value>, all: &mut Vec<Part<'a>>, depth: usize) {
    if depth > DEEPEST || all.iter().any(|known| std::ptr::eq(known.value, part.value)) {
        return;
    }
    all.push(part.clone());
    let referred = [
        part.value["$ref"].as_str().and_then(|reference| part.resolver.lookup(reference).ok()),
        part.value["$dynamicRef"].as_str().and_then(|reference| part.resolver.lookup_dynamic_ref(reference).ok()),
        part.value["$recursiveRef"].as_str().and_then(|_| part.resolver.lookup_recursive_ref().ok()),
    ];
    for found in referred.into_iter().flatten() {
        let (value, resolver, _) = found.into_inner();
        if value.is_object() {
            open(&Part { value, resolver }, beside, all, depth + 1);
        }
    }
    let list = |name: &str| part.value[name].as_array().into_iter().flatten();
    for one in list("allOf").chain(["then", "else"].into_iter().filter_map(|name| part.value.get(name))) {
        if let Some(one) = enter(part, one) {
            open(&one, beside, all, depth + 1);
        }
    }
    for form in list("anyOf").chain(list("oneOf")).filter_map(|form| enter(part, form)) {
        let mut parts = Vec::new();
        open(&form, beside, &mut parts, depth + 1);
        if !parts.iter().any(|part| rules_out(part.value, beside)) {
            all.extend(parts);
        }
    }
}

/// Whether a value that is there, such as `"type": "a"`, belongs to another form.
fn rules_out(schema: &Value, beside: &Map<String, Value>) -> bool {
    let Some(properties) = schema["properties"].as_object() else { return false };
    beside.iter().filter(|(_, value)| !value.is_null()).any(|(name, value)| {
        let Some(wanted) = properties.get(name) else { return false };
        wanted.get("const").is_some_and(|only| only != value)
            || wanted["enum"].as_array().is_some_and(|allowed| !allowed.contains(value))
    })
}

fn inside<'a>(part: &Part<'a>, step: &Step) -> Vec<Part<'a>> {
    let schema = part.value;
    let found: Vec<&'a Value> = match step {
        Step::Name(name) => {
            let patterns = schema["patternProperties"].as_object().into_iter().flatten();
            let fits = |(pattern, _): &(&String, _)| regex::Regex::new(pattern).is_ok_and(|pattern| pattern.is_match(name));
            let own = schema["properties"].get(name);
            let mut found: Vec<_> = own.into_iter().chain(patterns.filter(fits).map(|(_, value)| value)).collect();
            if found.is_empty() {
                found.extend(schema.get("additionalProperties"));
            }
            found
        }
        Step::Item(item) => {
            let own = [&schema["prefixItems"], &schema["items"]].into_iter().find_map(|items| items.get(*item));
            let rest = schema["items"].as_object().map(|_| &schema["items"]).or_else(|| schema.get("additionalItems"));
            own.or(rest).into_iter().collect()
        }
    };
    found.into_iter().filter_map(|value| enter(part, value)).collect()
}
