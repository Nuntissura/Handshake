//! For `handshake_code_editor_snippets`.

use std::collections::BTreeMap;

use handshake_code_editor_snippets::Library;
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

pub fn settings() -> Vec<Setting> {
    vec![Setting::new(
        "handshake.snippets",
        Place::Languages,
        Kind::table_of(is_file_name, Kind::TextThat(are_snippets)),
        json!({}),
        "Your own snippets",
        "Files of snippets as VS Code has them. \"rust.json\" is for one language; a name that ends with .code-snippets \
         is for the languages that it names itself.",
        "handshake_code_editor_snippets: Library::set",
    )
    .other_words("template prefix")]
}

/// The language of a file of snippets; `Some(None)` when the file names its languages itself.
fn language(file: &str) -> Option<Option<&str>> {
    if file.ends_with(".code-snippets") {
        return Some(None);
    }
    file.strip_suffix(".json").filter(|language| !language.is_empty()).map(Some)
}

fn is_file_name(file: &str) -> Result<(), String> {
    language(file).map(drop).ok_or_else(|| format!("\"{file}\" has to end with .json or .code-snippets."))
}

fn are_snippets(text: &str) -> Result<(), String> {
    Library::default().set("", text, None)
}

/// The snippets that come with the editor and those of the person.
pub fn library(settings: &Settings) -> Result<Library, String> {
    let files: BTreeMap<String, String> = settings.get("handshake.snippets", None)?;
    let mut library = Library::with_built_in();
    for (name, text) in &files {
        if let Some(language) = language(name) {
            library.set(name, text, language)?;
        }
    }
    Ok(library)
}
