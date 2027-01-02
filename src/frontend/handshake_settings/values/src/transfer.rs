//! Passing a profile on, and taking one over.

use std::sync::LazyLock;

use handshake_settings_registry::{Kind, Level, Registry, Step};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::layer::Layer;
use crate::settings::refusal;
use crate::Profile;

const SCHEMA: &str = "hsk.settings_profile@1";

/// Something that did not go along.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeftOut {
    /// The setting, with the place in it: `terminal.integrated.env.windows > TOKEN`.
    pub what: String,
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exported {
    pub text: String,
    pub left_out: Vec<LeftOut>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Imported {
    /// For [`Change::AddProfile`](crate::Change::AddProfile), after the person agreed to the name.
    pub profile: Profile,
    pub left_out: Vec<LeftOut>,
    /// Settings that start a program or open access. They are left out until the person agrees.
    pub asks: Vec<LeftOut>,
}

/// Forms that passwords and keys have in practice.
static SECRET: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i:-----BEGIN [A-Z ]*PRIVATE KEY)",
        r"|(?i:\b[a-z][a-z0-9+.-]*://[^\s/@:]*:[^\s/@]+@)",
        r"|(?i:\b(?:bearer|basic)\s+[a-z0-9+/=_.-]{8,})",
        r"|(?i:(?:passw(?:or)?d|passphrase|secret|token|api[_-]?key|access[_-]?key|credentials?)[\w-]*[\x22']?\s*[=: ]\s*\S)",
        r"|\b(?:gh[pousr]_|github_pat_|glpat-|sk-|xox[a-z]-|hf_|npm_|pypi-|AKIA|ASIA|AIza)[A-Za-z0-9_-]{8,}",
        r"|\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+",
    ))
    .ok()
});

/// A long word in which letters and digits are mixed, as made by a machine.
fn is_random(text: &str) -> bool {
    text.split(|letter: char| !letter.is_ascii_alphanumeric()).any(|word| {
        word.len() >= 32 && word.contains(|letter: char| letter.is_ascii_digit()) && word.contains(|letter: char| letter.is_ascii_alphabetic())
    })
}

fn looks_secret(text: &str) -> bool {
    SECRET.as_ref().is_none_or(|secret| secret.is_match(text)) || is_random(text)
}

fn names_secret(name: &str) -> bool {
    let name: String = name.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect();
    ["password", "passwd", "passphrase", "secret", "token", "apikey", "accesskey", "privatekey", "credential"]
        .iter()
        .any(|word| name.contains(word))
}

fn cleaned(kind: &Kind, value: &Value, path: &str, left_out: &mut Vec<LeftOut>) -> Option<Value> {
    let mut leave = |why: &str| {
        left_out.push(LeftOut { what: path.to_owned(), why: why.to_owned() });
        None
    };
    match (kind, value) {
        (Kind::Private(_), _) => leave("It may hold a password or key."),
        (Kind::Either(kinds), _) => {
            // A value that fits a private form is private, whatever other form it fits too.
            let fitting = || kinds.iter().filter(|kind| kind.faults(value).is_empty());
            let kind = fitting().find(|kind| matches!(kind, Kind::Private(_))).or_else(|| fitting().next())?;
            cleaned(kind, value, path, left_out)
        }
        (_, Value::String(text)) if looks_secret(text) => leave("It looks like a password or key."),
        (_, Value::Array(values)) => {
            let cleaned = values.iter().enumerate().filter_map(|(at, value)| {
                cleaned(kind.inside(&Step::At(at))?, value, &format!("{path} > {}", at + 1), left_out)
            });
            Some(Value::Array(cleaned.collect()))
        }
        (_, Value::Object(values)) => {
            let mut kept = Map::new();
            for (name, value) in values {
                // The name itself is not repeated when that is the secret.
                if looks_secret(name) {
                    left_out.push(LeftOut { what: path.to_owned(), why: "A name in it looks like a password or key.".to_owned() });
                    continue;
                }
                let inner = format!("{path} > {name}");
                if names_secret(name) && !value.is_boolean() && !value.is_number() {
                    left_out.push(LeftOut { what: inner, why: "It is named as a password or key.".to_owned() });
                    continue;
                }
                let Some(kind) = kind.inside(&Step::Name(name.clone())) else { continue };
                if let Some(value) = cleaned(kind, value, &inner, left_out) {
                    kept.insert(name.clone(), value);
                }
            }
            Some(Value::Object(kept))
        }
        _ => Some(value.clone()),
    }
}

/// The registered settings in the text that can be used. `go` says what goes along.
fn chosen(
    registry: &Registry,
    text: &str,
    left_out: &mut Vec<LeftOut>,
    mut go: impl FnMut(&handshake_settings_registry::Setting, &Value, &mut Vec<LeftOut>) -> Option<Value>,
) -> Result<Value, String> {
    let layer = Layer::read(text)?;
    let mut all = Map::new();
    for (key, languages, value) in layer.entries() {
        let mut leave = |why: String| left_out.push(LeftOut { what: key.to_owned(), why });
        let Some(setting) = registry.get(key) else {
            leave("Handshake has no such setting.".to_owned());
            continue;
        };
        if let Some(why) = refusal(setting, Level::Person, languages.is_some(), true) {
            leave(why);
            continue;
        }
        if let Some(fault) = setting.kind.faults(value).into_iter().next() {
            leave(fault.text);
            continue;
        }
        let Some(value) = go(setting, value, left_out) else { continue };
        // What is left after leaving something out may miss a part that it needs.
        if !setting.kind.faults(&value).is_empty() {
            left_out.push(LeftOut { what: key.to_owned(), why: "It cannot be used without the part that was left out.".to_owned() });
            continue;
        }
        let into = match languages {
            None => &mut all,
            Some(languages) => {
                let block = all.entry(format!("[{}]", languages.join("][")));
                let Value::Object(block) = block.or_insert_with(|| json!({})) else { continue };
                block
            }
        };
        into.insert(key.to_owned(), value);
    }
    Ok(Value::Object(all))
}

fn pretty(value: &Value) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|error| error.to_string())
}

/// A file with the profile. Comments, unknown settings and whatever may be a password or key stay behind.
pub fn export(registry: &Registry, profile: &Profile) -> Result<Exported, String> {
    let mut left_out = Vec::new();
    let settings = chosen(registry, &profile.settings, &mut left_out, |setting, value, left_out| {
        cleaned(&setting.kind, value, setting.key, left_out)
    })?;
    let text = pretty(&json!({ "schema": SCHEMA, "name": profile.name, "settings": settings }))?;
    Ok(Exported { text, left_out })
}

/// A profile from a file made by [`export`], or from the `settings.json` of VS Code; `name` is for the latter. With
/// `dangers_agreed` also what [`Imported::asks`] named goes along.
pub fn import(registry: &Registry, text: &str, name: &str, dangers_agreed: bool) -> Result<Imported, String> {
    let file = Layer::read(text)?.everywhere;
    let (name, text) = match file.get("schema").and_then(Value::as_str) {
        Some(SCHEMA) => {
            let name = file.get("name").and_then(Value::as_str).unwrap_or(name);
            (name, pretty(file.get("settings").unwrap_or(&json!({})))?)
        }
        Some(schema) if schema.starts_with("hsk.") => {
            return Err("This file was made by another version of Handshake, or is no profile.".to_owned());
        }
        _ => (name, text.to_owned()),
    };
    let (mut left_out, mut asks) = (Vec::new(), Vec::new());
    let settings = chosen(registry, &text, &mut left_out, |setting, value, _| match setting.danger {
        Some(danger) if !dangers_agreed => {
            asks.push(LeftOut { what: setting.key.to_owned(), why: danger.to_owned() });
            None
        }
        _ => Some(value.clone()),
    })?;
    let profile = Profile { name: name.to_owned(), settings: pretty(&settings)? };
    Ok(Imported { profile, left_out, asks })
}
