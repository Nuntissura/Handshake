//! For `handshake_remarks`.

use handshake_remarks::{Choices, OpenList};
use handshake_settings_registry::{Kind, Level, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::{json, Value};

const OPEN_LIST: [(&str, &str); 4] = [
    ("never", "Never"),
    ("file", "When a text with remarks opens"),
    ("firstFile", "For the first text with remarks"),
    ("firstFileUnresolved", "For the first text with remarks that are not resolved"),
];
const ON_CLOSE: [(&str, &str); 2] = [("whenHasUnsubmittedComments", "When an answer was not sent"), ("never", "Never")];

pub fn settings() -> Vec<Setting> {
    let new = |key, kind, start: Value, name, explanation| {
        Setting::new(key, Place::Editor, kind, start, name, explanation, "handshake_remarks: Choices")
            .up_to(Level::Workspace)
            .other_words("comments review threads remarks")
    };
    vec![
        new(
            "comments.visible",
            Kind::OnOff,
            json!(true),
            "Remarks in texts",
            "Remarks on lines of a file or note show beside and behind these lines.",
        ),
        new(
            "comments.openView",
            Kind::Choice(&OPEN_LIST),
            json!("firstFile"),
            "When the list of remarks opens",
            "It opens by itself and does not take the keyboard.",
        ),
        new(
            "comments.useRelativeTime",
            Kind::OnOff,
            json!(true),
            "Time of remarks in words",
            "Such as \"2 days ago\" and not the date and time.",
        ),
        new(
            "comments.maxHeight",
            Kind::OnOff,
            json!(true),
            "Long remarks scroll",
            "Off: an open remark is as high as everything in it.",
        ),
        new(
            "comments.collapseOnResolve",
            Kind::OnOff,
            json!(true),
            "Close a remark that is resolved",
            "It can still be opened from the list and from its sign.",
        ),
        new(
            "comments.thread.confirmOnCollapse",
            Kind::Choice(&ON_CLOSE),
            json!("whenHasUnsubmittedComments"),
            "Ask before a remark closes",
            "What was typed and not sent is kept until Handshake is closed.",
        ),
    ]
}

pub fn choices(settings: &Settings) -> Result<Choices, String> {
    let open_list = match settings.get::<String>("comments.openView", None)?.as_str() {
        "never" => OpenList::Never,
        "file" => OpenList::EveryText,
        "firstFileUnresolved" => OpenList::FirstUnresolved,
        _ => OpenList::FirstText,
    };
    Ok(Choices {
        visible: settings.get("comments.visible", None)?,
        open_list,
        relative_time: settings.get("comments.useRelativeTime", None)?,
        limited_height: settings.get("comments.maxHeight", None)?,
        close_when_resolved: settings.get("comments.collapseOnResolve", None)?,
        ask_before_closing: settings.get::<String>("comments.thread.confirmOnCollapse", None)? != "never",
    })
}
