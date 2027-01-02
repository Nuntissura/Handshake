//! For the file tree of `handshake_code_editor_explorer`; what it hides and groups is in `files`.

use handshake_code_editor_explorer::{Choices, Order, Separator};
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

const ORDERS: [(&str, &str); 4] = [
    ("default", "Folders first, by name"),
    ("filesFirst", "Files first, by name"),
    ("mixed", "Folders and files together, by name"),
    ("type", "Folders first, files by the ending of their names"),
];
const SEPARATORS: [(&str, &str); 3] = [("auto", "As this computer writes it"), ("/", "/"), ("\\", "\\")];

pub fn settings() -> Vec<Setting> {
    let start = Choices::default();
    let new = |key, kind, start, name, explanation| {
        let read_by = "handshake_code_editor_explorer: Explorer::set_choices";
        Setting::new(key, Place::FilesAndLinks, kind, start, name, explanation, read_by)
    };
    vec![
        new(
            "explorer.sortOrder",
            Kind::Choice(&ORDERS),
            json!("default"),
            "Order in the file tree",
            "Of the files and folders on disk.",
        )
        .other_words("sort explorer"),
        new(
            "explorer.sortOrderReverse",
            Kind::OnOff,
            json!(start.is_reversed),
            "Turn the order of the file tree around",
            "What would be last comes first, also of folders and files.",
        )
        .other_words("sort reverse descending"),
        new(
            "explorer.autoReveal",
            Kind::OnOff,
            json!(start.follows_front),
            "The file tree follows the open file",
            "The file that comes to the front is shown and chosen in the tree.",
        )
        .other_words("reveal select active"),
        new(
            "explorer.decorations.colors",
            Kind::OnOff,
            json!(start.colors),
            "Colours of changes and problems in the file tree",
            "The names have the colour of what Git and the help for languages say about the files.",
        )
        .other_words("decorations git status"),
        new(
            "explorer.decorations.badges",
            Kind::OnOff,
            json!(start.letters),
            "Letters of changes and problems in the file tree",
            "Behind a name stand the letter of Git and the number of problems.",
        )
        .other_words("decorations badges git status"),
        new(
            "explorer.copyPathSeparator",
            Kind::Choice(&SEPARATORS),
            json!("auto"),
            "Sign between folders in a copied path",
            "For Copy Path in the file tree.",
        )
        .advanced()
        .other_words("slash backslash"),
        new(
            "explorer.copyRelativePathSeparator",
            Kind::Choice(&SEPARATORS),
            json!("/"),
            "Sign between folders in a copied relative path",
            "For Copy Relative Path in the file tree.",
        )
        .advanced()
        .other_words("slash backslash"),
    ]
}

pub fn choices(settings: &Settings) -> Result<Choices, String> {
    let is_on = |key| settings.get::<bool>(key, None);
    let separator = |key| {
        settings.get::<String>(key, None).map(|chosen| match chosen.as_str() {
            "/" => Separator::Slash,
            "\\" => Separator::Backslash,
            _ => Separator::OfSystem,
        })
    };
    Ok(Choices {
        order: match settings.get::<String>("explorer.sortOrder", None)?.as_str() {
            "filesFirst" => Order::FilesFirst,
            "mixed" => Order::Mixed,
            "type" => Order::Ending,
            _ => Order::FoldersFirst,
        },
        is_reversed: is_on("explorer.sortOrderReverse")?,
        follows_front: is_on("explorer.autoReveal")?,
        colors: is_on("explorer.decorations.colors")?,
        letters: is_on("explorer.decorations.badges")?,
        full_paths: separator("explorer.copyPathSeparator")?,
        relative_paths: separator("explorer.copyRelativePathSeparator")?,
    })
}
