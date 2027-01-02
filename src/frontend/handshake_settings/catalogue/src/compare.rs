//! How the compare view begins.

use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

/// For `Comparisons::set_choices` of the compare view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Start {
    pub side_by_side: bool,
    pub hides_unchanged: bool,
    pub ignores_blanks: bool,
}

pub fn settings() -> Vec<Setting> {
    let new = |key, start: bool, name, explanation| {
        let read_by = "handshake_compare_screen: Comparisons::set_choices";
        Setting::new(key, Place::Editor, Kind::OnOff, json!(start), name, explanation, read_by).other_words("diff compare")
    };
    vec![
        new(
            "diffEditor.renderSideBySide",
            true,
            "Compare side by side",
            "Without this the old and the new lines stand in one column. The view itself can switch it too.",
        ),
        new(
            "diffEditor.hideUnchangedRegions.enabled",
            false,
            "Hide what did not change",
            "Only the changes and a few lines around them are shown when two texts are compared.",
        ),
        new(
            "diffEditor.ignoreTrimWhitespace",
            false,
            "Blanks at the start and end of lines make no difference",
            "When two texts are compared.",
        )
        .other_words("white space indent"),
    ]
}

pub fn start(settings: &Settings) -> Result<Start, String> {
    let is_on = |key| settings.get::<bool>(key, None);
    Ok(Start {
        side_by_side: is_on("diffEditor.renderSideBySide")?,
        hides_unchanged: is_on("diffEditor.hideUnchangedRegions.enabled")?,
        ignores_blanks: is_on("diffEditor.ignoreTrimWhitespace")?,
    })
}
