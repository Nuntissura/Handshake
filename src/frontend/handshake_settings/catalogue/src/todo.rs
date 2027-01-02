//! For `handshake_code_editor_todo_comments`.

use handshake_code_editor_todo_comments::Tags;
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

pub fn settings() -> Vec<Setting> {
    vec![Setting::new(
        "handshake.todo.tags",
        Place::Search,
        Kind::list(Kind::Text),
        json!(["TODO", "FIXME", "BUG", "HACK", "XXX"]),
        "Words that mark a comment",
        "Comments in code that start with one of these words come in the list of things to do. Capitals count.",
        "handshake_code_editor_todo_comments: Tags",
    )
    .other_words("todo fixme tags")]
}

pub fn tags(settings: &Settings) -> Result<Tags, String> {
    settings.get::<Vec<String>>("handshake.todo.tags", None).map(Tags::new)
}
