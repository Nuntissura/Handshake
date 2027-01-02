//! For `handshake_code_assist`: what is listed under the cursor in files.

use handshake_code_assist::Offers;
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

pub fn settings() -> Vec<Setting> {
    let start = Offers::default();
    let new = |key, start: bool, name, explanation| {
        Setting::new(key, Place::Editor, Kind::OnOff, json!(start), name, explanation, "handshake_code_assist: Assist::set_offers")
            .other_words("completion intellisense autocomplete")
    };
    vec![
        new(
            "editor.quickSuggestions",
            start.while_typing,
            "Suggestions while typing",
            "Without this they come only when you ask for them, with Ctrl and the space bar at the start.",
        ),
        new("editor.suggest.showSnippets", start.snippets, "Suggest snippets", "Those of Handshake, of your folders and your own."),
        new("editor.suggest.showFiles", start.paths, "Suggest files and folders", "Inside quotes, where a path is typed."),
    ]
}

pub fn offers(settings: &Settings) -> Result<Offers, String> {
    let is_on = |key| settings.get::<bool>(key, None);
    Ok(Offers {
        while_typing: is_on("editor.quickSuggestions")?,
        snippets: is_on("editor.suggest.showSnippets")?,
        paths: is_on("editor.suggest.showFiles")?,
    })
}
