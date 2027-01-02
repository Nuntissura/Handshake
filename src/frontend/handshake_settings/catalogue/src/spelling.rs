//! For `handshake_code_editor_spelling`.

use std::collections::BTreeSet;

use handshake_code_editor_spelling::{Language, OwnWords};
use handshake_settings_registry::{Kind, Level, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

pub fn settings() -> Vec<Setting> {
    let new = |key, kind, start, name, explanation, read_by| {
        Setting::new(key, Place::Editor, kind, start, name, explanation, read_by).other_words("spellcheck dictionary")
    };
    vec![
        new(
            "handshake.spelling.enabled",
            Kind::OnOff,
            json!(true),
            "Check spelling",
            "Marks unknown words in text, and in the comments and strings of code.",
            "handshake_code_editor_spelling: Speller::load",
        ),
        new(
            "handshake.spelling.languages",
            Kind::list(Kind::Choice(&[("nl", "Dutch"), ("en-US", "English, United States"), ("en-GB", "English, United Kingdom")])),
            json!(Language::ALL.map(Language::code)),
            "Languages of spelling",
            "A word is right when one of these languages has it.",
            "handshake_code_editor_spelling: Speller::load",
        ),
        new(
            "handshake.spelling.words",
            Kind::list(Kind::Text),
            json!([]),
            "Your own words",
            "Words that are right although no language has them. In small letters they are right with capitals too.",
            "handshake_code_editor_spelling: OwnWords",
        )
        .up_to(Level::Workspace),
    ]
}

/// For `Speller::load`; empty when spelling is not checked.
pub fn languages(settings: &Settings) -> Result<Vec<Language>, String> {
    if !settings.get::<bool>("handshake.spelling.enabled", None)? {
        return Ok(Vec::new());
    }
    let codes: Vec<String> = settings.get("handshake.spelling.languages", None)?;
    Ok(Language::ALL.into_iter().filter(|language| codes.iter().any(|code| code == language.code())).collect())
}

/// The words that the person added.
pub struct Words(BTreeSet<String>);

impl OwnWords for Words {
    fn contains(&self, word: &str) -> bool {
        self.0.contains(word)
    }
}

pub fn words(settings: &Settings) -> Result<Words, String> {
    settings.get("handshake.spelling.words", None).map(Words)
}
