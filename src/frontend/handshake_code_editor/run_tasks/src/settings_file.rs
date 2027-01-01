//! What tasks.json and launch.json have in common.

use std::path::Path;
use std::{fs, io};

use serde::Deserialize;
use serde_json::{Map, Value};

/// Something the file wants to know from the person before it can be used: `${input:id}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Input {
    pub id: String,
    #[serde(flatten)]
    pub kind: InputKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type")]
pub enum InputKind {
    #[serde(rename = "promptString")]
    Text {
        #[serde(default)]
        description: String,
        default: Option<String>,
        /// Do not show what is typed.
        #[serde(default)]
        password: bool,
    },
    #[serde(rename = "pickString")]
    Choice {
        #[serde(default)]
        description: String,
        options: Vec<Choice>,
        default: Option<String>,
    },
    /// The answer comes from a command of the editor.
    #[serde(rename = "command")]
    Command {
        command: String,
        #[serde(default)]
        args: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "ChoiceText")]
pub struct Choice {
    pub label: String,
    pub value: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ChoiceText {
    Plain(String),
    Named { label: String, value: String },
}

impl From<ChoiceText> for Choice {
    fn from(text: ChoiceText) -> Self {
        match text {
            ChoiceText::Plain(value) => Self { label: value.clone(), value },
            ChoiceText::Named { label, value } => Self { label, value },
        }
    }
}

/// JSON with comments and with commas after the last element. `None` when there is no such file.
pub(crate) fn read(file: &Path) -> Result<Option<Map<String, Value>>, String> {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{} cannot be read: {error}", file.display())),
    };
    let text = text.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value: Value = jsonc_parser::parse_to_serde_value(text, &jsonc_parser::ParseOptions::default())
        .map_err(|error| format!("{}: {error}", file.display()))?;
    match value {
        Value::Object(fields) => Ok(Some(fields)),
        _ => Err(format!("{} must hold an object", file.display())),
    }
}

/// Lays the part for this system over the rest: `"windows": { .. }`.
pub(crate) fn for_this_system(mut fields: Map<String, Value>) -> Map<String, Value> {
    let parts = ["windows", "osx", "linux"].map(|name| (name, fields.remove(name)));
    let ours = if cfg!(windows) { "windows" } else if cfg!(target_os = "macos") { "osx" } else { "linux" };
    for (name, part) in parts {
        if let (true, Some(Value::Object(part))) = (name == ours, part) {
            merge(&mut fields, part);
        }
    }
    fields
}

pub(crate) fn merge(fields: &mut Map<String, Value>, over: Map<String, Value>) {
    for (name, value) in over {
        match (fields.get_mut(&name), value) {
            // `options` and `env` are added to, other fields replaced.
            (Some(Value::Object(known)), Value::Object(value)) if name == "options" || name == "env" => merge(known, value),
            (_, value) => drop(fields.insert(name, value)),
        }
    }
}

/// The readable entries of a list; what is wrong with the others goes to `problems`.
pub(crate) fn entries<T>(
    list: Option<&Value>,
    problems: &mut Vec<String>,
    read: impl Fn(&Value) -> Result<T, String>,
) -> Vec<T> {
    let mut found = Vec::new();
    for entry in list.and_then(Value::as_array).into_iter().flatten() {
        match read(entry) {
            Ok(entry) => found.push(entry),
            Err(problem) => problems.push(problem),
        }
    }
    found
}

pub(crate) fn inputs(fields: &Map<String, Value>, problems: &mut Vec<String>) -> Vec<Input> {
    entries(fields.get("inputs"), problems, |input| {
        Input::deserialize(input).map_err(|error| format!("input {}: {error}", input["id"]))
    })
}
