//! For the tabs and sides of `handshake_code_documents`.

use handshake_code_documents::{NewTab, TabChoices};
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

const PLACES: [(&str, &str); 4] = [
    ("left", "Before the tab in front"),
    ("right", "Behind the tab in front"),
    ("first", "Before all tabs"),
    ("last", "Behind all tabs"),
];
const DIRECTIONS: [(&str, &str); 2] = [("right", "To the right"), ("down", "Below")];

pub fn settings() -> Vec<Setting> {
    let start = TabChoices::default();
    let new = |key, kind, start, name, explanation| {
        Setting::new(key, Place::TabsAndWindows, kind, start, name, explanation, "handshake_code_documents: Options::tabs")
    };
    vec![
        new(
            "workbench.editor.enablePreview",
            Kind::OnOff,
            json!(start.previews),
            "Look at a file without keeping its tab",
            "One click in the file tree shows a file in a tab that the next one takes over. Without this every file keeps its tab.",
        )
        .other_words("preview tab"),
        new(
            "workbench.editor.openPositioning",
            Kind::Choice(&PLACES),
            json!("right"),
            "Place of a new tab",
            "Where the tab of a newly opened file goes. Pinned tabs stay before the others.",
        )
        .other_words("open position"),
        new(
            "workbench.editor.openSideBySideDirection",
            Kind::Choice(&DIRECTIONS),
            json!("right"),
            "Where opening to the side goes",
            "The side in which a file opens beside the one that you work in.",
        )
        .other_words("split side by side direction"),
        new(
            "workbench.editor.revealIfOpen",
            Kind::OnOff,
            json!(start.shows_where_open),
            "Go to the side that has the file",
            "A file with a tab in another side is shown there. Without this it also gets a tab where you work.",
        )
        .other_words("reveal open group"),
        new(
            "workbench.editor.focusRecentEditorAfterClose",
            Kind::OnOff,
            json!(start.goes_to_recent),
            "After closing, the file used before",
            "When the tab in front is closed, the file that you used before it comes to the front. Without this the last tab does.",
        )
        .other_words("recent focus close"),
        new(
            "workbench.editor.closeOnFileDelete",
            Kind::OnOff,
            json!(start.closes_deleted),
            "Close the tab of a deleted file",
            "When another program deletes an open file. A tab with unsaved text stays.",
        )
        .other_words("delete close"),
    ]
}

pub fn choices(settings: &Settings) -> Result<TabChoices, String> {
    let is_on = |key| settings.get::<bool>(key, None);
    Ok(TabChoices {
        previews: is_on("workbench.editor.enablePreview")?,
        new_tab: match settings.get::<String>("workbench.editor.openPositioning", None)?.as_str() {
            "left" => NewTab::Before,
            "first" => NewTab::First,
            "last" => NewTab::Last,
            _ => NewTab::Behind,
        },
        beside_is_below: settings.get::<String>("workbench.editor.openSideBySideDirection", None)? == "down",
        shows_where_open: is_on("workbench.editor.revealIfOpen")?,
        goes_to_recent: is_on("workbench.editor.focusRecentEditorAfterClose")?,
        closes_deleted: is_on("workbench.editor.closeOnFileDelete")?,
    })
}
