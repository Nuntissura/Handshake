use std::collections::BTreeMap;
use std::time::Instant;

use handshake_app_state_debug_export::Setting;
use handshake_app_state_settings_host::{By, Shared};
use handshake_settings_registry::{Kind, Level};
use handshake_settings_values::{Change, Settings};
use serde_json::Value;

/// Keeps a text in the profile of the person.
pub fn keep(settings: &Shared, key: &str, text: &str, by: By) -> Result<(), String> {
    let mut host = settings.borrow_mut();
    let target = host.settings().target(Level::Person).ok_or("Sign in first.")?;
    let change = Change::Set { target, key: key.to_owned(), language: None, value: Value::from(text) };
    host.change(change, by, Instant::now())
}

/// The settings that are a switch, a number or a fixed word.
pub fn for_debug_file(settings: &Settings) -> BTreeMap<&'static str, Setting> {
    let all = settings.registry().all();
    all.filter_map(|setting| Some((setting.key, fixed(&setting.kind, &settings.found(setting.key, None)?.value)?))).collect()
}

fn fixed(kind: &Kind, value: &Value) -> Option<Setting> {
    match kind {
        Kind::OnOff => value.as_bool().map(Setting::Switch),
        Kind::Whole { .. } | Kind::Number { .. } => value.as_f64().map(Setting::Number),
        Kind::Choice(words) => words.iter().find(|(word, _)| value == word).map(|(word, _)| Setting::Word(word)),
        Kind::Either(kinds) => kinds.iter().find_map(|kind| fixed(kind, value)),
        _ => None,
    }
}
