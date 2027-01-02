//! One `settings.json`.

use jsonc_parser::cst::{CstInputValue, CstObject, CstObjectProp, CstRootNode};
use jsonc_parser::{parse_to_ast, CollectOptions, ParseOptions};
use serde_json::{Map, Value};

/// JSON with comments and with a comma after the last entry, as VS Code reads it.
pub(crate) const FORM: ParseOptions = ParseOptions {
    allow_comments: true,
    allow_loose_object_property_names: false,
    allow_trailing_commas: true,
    allow_missing_commas: false,
    allow_single_quoted_strings: false,
    allow_hexadecimal_numbers: false,
    allow_unary_plus_numbers: false,
    allow_bare_decimal_point_numbers: false,
    allow_non_finite_numbers: false,
    allow_extended_string_escapes: false,
};

/// The values in the text, by key.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Layer {
    pub everywhere: Map<String, Value>,
    /// Blocks such as `"[rust]": {}` and `"[html][css]": {}`, in the order of the text.
    pub languages: Vec<(Vec<String>, Map<String, Value>)>,
}

/// The languages that a key such as `[html][css]` names.
pub(crate) fn languages_of(key: &str) -> Option<Vec<String>> {
    let inside = key.strip_prefix('[')?.strip_suffix(']')?;
    let names: Vec<String> = inside.split("][").map(|name| name.trim().to_owned()).collect();
    names.iter().all(|name| !name.is_empty() && !name.contains(['[', ']'])).then_some(names)
}

/// Some programs put a mark before the first character of a file.
pub(crate) fn without_mark(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

impl Layer {
    pub fn read(text: &str) -> Result<Self, String> {
        let text = without_mark(text);
        let read = parse_to_ast(text, &CollectOptions::default(), &FORM).map_err(|error| {
            format!("Line {}: {}", error.line_display(), error.kind())
        })?;
        let values = match read.value.map(Value::from) {
            None => Map::new(),
            Some(Value::Object(values)) => values,
            Some(_) => return Err("The settings have to stand between { and }.".to_owned()),
        };
        let mut layer = Self::default();
        for (key, value) in values {
            match (languages_of(&key), value) {
                (Some(languages), Value::Object(values)) => layer.languages.push((languages, values)),
                (Some(_), _) => {}
                (None, value) => drop(layer.everywhere.insert(key, value)),
            }
        }
        // A block for one language counts over a block for several.
        layer.languages.sort_by_key(|(languages, _)| std::cmp::Reverse(languages.len()));
        Ok(layer)
    }

    /// Has for these keys what `other` has, also when that is nothing.
    pub fn take_over(&mut self, other: &Self, keys: &[String]) {
        let is_theirs = |key: &String| keys.contains(key);
        self.everywhere.retain(|key, _| !is_theirs(key));
        for (_, values) in &mut self.languages {
            values.retain(|key, _| !is_theirs(key));
        }
        let of = |values: &Map<String, Value>| -> Map<String, Value> {
            values.iter().filter(|(key, _)| is_theirs(key)).map(|(key, value)| (key.clone(), value.clone())).collect()
        };
        self.everywhere.extend(of(&other.everywhere));
        let languages = other.languages.iter().map(|(names, values)| (names.clone(), of(values)));
        self.languages.extend(languages.filter(|(_, values)| !values.is_empty()));
    }

    pub fn get(&self, key: &str, language: Option<&str>) -> Option<&Value> {
        let Some(language) = language else { return self.everywhere.get(key) };
        let blocks = self.languages.iter().rev();
        blocks.filter(|(languages, _)| languages.iter().any(|name| name == language)).find_map(|(_, values)| values.get(key))
    }

    /// Every key with the languages it is chosen for; `None` for everywhere.
    pub fn entries(&self) -> impl Iterator<Item = (&str, Option<&[String]>, &Value)> {
        let everywhere = self.everywhere.iter().map(|(key, value)| (key.as_str(), None, value));
        let languages = self.languages.iter().flat_map(|(languages, values)| {
            values.iter().map(move |(key, value)| (key.as_str(), Some(languages.as_slice()), value))
        });
        everywhere.chain(languages)
    }
}

fn input(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(value) => CstInputValue::Bool(*value),
        Value::Number(value) => CstInputValue::Number(value.to_string()),
        Value::String(value) => CstInputValue::String(value.clone()),
        Value::Array(values) => CstInputValue::Array(values.iter().map(input).collect()),
        Value::Object(values) => {
            CstInputValue::Object(values.iter().map(|(name, value)| (name.clone(), input(value))).collect())
        }
    }
}

fn open(text: &str) -> Result<(CstRootNode, CstObject), String> {
    Layer::read(text)?;
    let root = CstRootNode::parse(without_mark(text), &FORM).map_err(|error| error.to_string())?;
    let object = root.object_value_or_set();
    Ok((root, object))
}

/// A key that stands there more than once counts the last time.
fn named(object: &CstObject, key: &str) -> Vec<CstObjectProp> {
    object.properties().into_iter().filter(|property| property.decoded_name().as_deref() == Some(key)).collect()
}

fn put(object: &CstObject, key: &str, value: &Value) {
    match named(object, key).pop() {
        Some(property) => property.set_value(input(value)),
        None => drop(object.append(key, input(value))),
    }
}

/// The text with this value in it. Comments and everything else stay.
pub(crate) fn set(text: &str, key: &str, language: Option<&str>, value: &Value) -> Result<String, String> {
    let (root, object) = open(text)?;
    match language {
        None => put(&object, key, value),
        Some(language) => {
            let block = format!("[{language}]");
            let block = match named(&object, &block).pop() {
                Some(block) => block,
                None => object.append(&block, CstInputValue::Object(Vec::new())),
            };
            put(&block.object_value_or_set(), key, value);
        }
    }
    Ok(root.to_string())
}

/// The text without this value.
pub(crate) fn reset(text: &str, key: &str, language: Option<&str>) -> Result<String, String> {
    let (root, object) = open(text)?;
    match language {
        None => named(&object, key).into_iter().for_each(CstObjectProp::remove),
        Some(language) => {
            for block in named(&object, &format!("[{language}]")) {
                let Some(values) = block.object_value() else { continue };
                named(&values, key).into_iter().for_each(CstObjectProp::remove);
                if values.properties().is_empty() {
                    block.remove();
                }
            }
        }
    }
    let text = root.to_string();
    if Layer::read(&text)?.get(key, language).is_some() {
        return Err("This is chosen for several languages together. Change it in the JSON.".to_owned());
    }
    Ok(text)
}
