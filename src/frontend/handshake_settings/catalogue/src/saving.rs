//! When files are saved by themselves, and what formats them: for `handshake_code_documents` and `handshake_text_part`.

use std::collections::BTreeMap;
use std::time::Duration;

use handshake_code_editor_highlight::Language;
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::{json, Value};

use crate::language_name;

const WHEN: &[(&str, &str)] = &[
    ("off", "Never: only when you save"),
    ("afterDelay", "A moment after the last change"),
    ("onFocusChange", "When you go to another file or window"),
    ("onWindowChange", "When you go to another window"),
];

const ACTIONS: &[(&str, &str)] = &[
    ("explicit", "When you save"),
    ("always", "When you save too: a file that is saved by itself stays as it is"),
    ("never", "Never"),
];

pub fn settings() -> Vec<Setting> {
    let formats = |key, name, explanation| {
        let read_by = "handshake_text_part: FormatChoice";
        Setting::new(key, Place::Editor, Kind::OnOff, json!(false), name, explanation, read_by)
            .per_language()
            .other_words("formatter beautify")
    };
    vec![
        Setting::new(
            "files.autoSave",
            Place::FilesAndLinks,
            Kind::Choice(WHEN),
            json!("off"),
            "Save files by themselves",
            "When changed files are saved without you asking for it.",
            "handshake_code_documents: AutoSave",
        )
        .other_words("auto save automatic"),
        Setting::new(
            "files.autoSaveDelay",
            Place::FilesAndLinks,
            Kind::Whole { least: 100, most: 3_600_000 },
            json!(1000),
            "Wait before saving",
            "In thousandths of a second after the last change, when files are saved after a moment.",
            "handshake_code_documents: AutoSave::AfterDelay",
        )
        .other_words("auto save automatic"),
        formats("editor.formatOnSave", "Format when saving", "Not when a file is saved by itself."),
        formats("editor.formatOnPaste", "Format what is pasted", "For languages whose program can format a part of a text."),
        formats(
            "editor.formatOnType",
            "Format while typing",
            "After characters such as ; and a new line, for languages whose program does that.",
        ),
        Setting::new(
            "editor.codeActionsOnSave",
            Place::Editor,
            Kind::table(Kind::Either(vec![Kind::OnOff, Kind::Choice(ACTIONS)])),
            json!({}),
            "Repairs when saving",
            "Kinds of changes that the program of a language makes when you save, such as source.organizeImports and \
             source.fixAll.",
            "handshake_text_part: FormatChoice",
        )
        .per_language()
        .other_words("organize imports fix all code actions"),
    ]
}

/// When a file is saved by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    Never,
    After(Duration),
    FileLeft,
    WindowLeft,
}

pub fn by_itself(settings: &Settings) -> Result<When, String> {
    Ok(match settings.get::<String>("files.autoSave", None)?.as_str() {
        "afterDelay" => When::After(Duration::from_millis(settings.get("files.autoSaveDelay", None)?)),
        "onFocusChange" => When::FileLeft,
        "onWindowChange" => When::WindowLeft,
        _ => When::Never,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Formatting {
    pub on_save: bool,
    pub on_paste: bool,
    pub on_type: bool,
    /// The kinds of code actions when the person saves.
    pub actions_on_save: Vec<String>,
}

pub fn formatting(settings: &Settings, language: &Language) -> Result<Formatting, String> {
    let name = Some(language_name(language));
    let actions: BTreeMap<String, Value> = settings.get("editor.codeActionsOnSave", name)?;
    let is_on = |chosen: &Value| chosen.as_bool().unwrap_or_else(|| chosen.as_str() != Some("never"));
    Ok(Formatting {
        on_save: settings.get("editor.formatOnSave", name)?,
        on_paste: settings.get("editor.formatOnPaste", name)?,
        on_type: settings.get("editor.formatOnType", name)?,
        actions_on_save: actions.into_iter().filter(|(_, chosen)| is_on(chosen)).map(|(kind, _)| kind).collect(),
    })
}
