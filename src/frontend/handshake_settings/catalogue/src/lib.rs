//! Registers the settings of the parts of Handshake, and turns what the person chose into the options of each part.
//!
//! Every module belongs to one part: `settings()` is its list, and the other functions are what the host calls when
//! [`Settings::revision`](handshake_settings_values::Settings::revision) went up. A part with a new option adds it in
//! its module; a setting without code that reads it is not registered.
//!
//! Languages have the names of VS Code here, so that its `settings.json` fits: see [`language_name`].

pub mod app;
pub mod compare;
pub mod editor;
pub mod emmet;
pub mod files;
pub mod git;
pub mod history;
pub mod media;
pub mod notes;
pub mod remarks;
pub mod saving;
pub mod search;
pub mod snippets;
pub mod spelling;
pub mod suggestions;
pub mod tabs;
pub mod tasks;
pub mod terminal;
pub mod todo;
pub mod tree;
pub mod typing;
pub mod workbench;

use handshake_code_editor_file_patterns::Patterns;
use handshake_code_editor_highlight::Language;
use handshake_settings_registry::{Item, Place, Registry};

/// All settings that work now, with the helper programs on the page Dependencies.
///
/// Not among them, because nothing in the window reads them yet: [`emmet::settings`] until abbreviations expand in the
/// editor, and [`tasks::settings`] until tasks run from the window.
pub fn registry() -> Result<Registry, String> {
    let mut registry = Registry::default();
    for settings in [
        app::settings(),
        compare::settings(),
        editor::settings(),
        typing::settings(),
        files::settings(),
        tree::settings(),
        history::settings(),
        snippets::settings(),
        suggestions::settings(),
        spelling::settings(),
        search::settings(),
        todo::settings(),
        terminal::settings(),
        tabs::settings(),
        git::settings(),
        notes::settings(),
        media::settings(),
        remarks::settings(),
        saving::settings(),
        workbench::settings(),
    ] {
        registry.add(settings)?;
    }
    registry.set_items(Place::UpdatesAndSafety, app::items());
    let dependencies = handshake_dependencies::LIST.iter().map(|item| Item {
        id: item.id.clone(),
        place: Place::Dependencies,
        name: item.name.clone(),
        explanation: format!("{} {}", item.purpose, item.needed_for.join(", ")),
    });
    registry.set_items(Place::Dependencies, dependencies.collect());
    Ok(registry)
}

/// Languages that VS Code names in another way.
const OTHER_NAMES: [(&str, &str); 2] = [("shell", "shellscript"), ("cuda", "cuda-cpp")];

/// The name of a language in the settings.
pub fn language_name(language: &Language) -> &'static str {
    OTHER_NAMES.iter().find(|(own, _)| *own == language.id).map_or(language.id, |(_, name)| name)
}

/// The language with this name in the settings. The own name of Handshake is good too.
pub fn language_named(name: &str) -> Option<&'static Language> {
    let own = OTHER_NAMES.iter().find(|(_, other)| *other == name).map_or(name, |(own, _)| own);
    Language::by_id(own)
}

fn is_language(name: &str) -> Result<(), String> {
    language_named(name).map(drop).ok_or_else(|| format!("Handshake does not know the language \"{name}\"."))
}

fn is_pattern(pattern: &str) -> Result<(), String> {
    if pattern.trim().is_empty() {
        return Err("A pattern cannot be empty.".to_owned());
    }
    Patterns::whole([pattern]).map(drop)
}
