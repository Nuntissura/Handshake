//! For the whole app: `handshake_app_state_start_page` and `handshake_shortcuts`.

use std::sync::LazyLock;

use handshake_app_state_start_page::StartPage;
use handshake_settings_registry::{Item, Kind, Level, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

static PAGES: LazyLock<Vec<(String, &'static str)>> =
    LazyLock::new(|| StartPage::CHOICES.iter().map(|page| (page.id(), page.label())).collect());
static CHOICES: LazyLock<Vec<(&'static str, &'static str)>> =
    LazyLock::new(|| PAGES.iter().map(|(id, label)| (id.as_str(), *label)).collect());

pub fn settings() -> Vec<Setting> {
    vec![
        Setting::new(
            "handshake.startPage",
            Place::TabsAndWindows,
            Kind::Either(vec![Kind::Choice(&CHOICES), Kind::TextThat(is_page)]),
            json!(StartPage::default().id()),
            "Page at the start",
            "What Handshake opens when it starts.",
            "handshake_app_state_start_page: opening",
        )
        .up_to(Level::Workspace)
        .other_words("startup welcome home"),
        Setting::new(
            "handshake.shortcuts",
            Place::Shortcuts,
            Kind::Text,
            json!(""),
            "Shortcuts",
            "The keys that you chose yourself. They have a page of their own.",
            "handshake_shortcuts: Shortcuts::read",
        )
        .up_to(Level::Person)
        .other_words("keys keyboard hotkeys keybindings"),
    ]
}

/// The pages that hold no settings but have to be found.
pub fn items() -> Vec<Item> {
    vec![Item {
        id: "health".to_owned(),
        place: Place::UpdatesAndSafety,
        name: "Health and debug file".to_owned(),
        explanation: "How Handshake is doing, and a file without private data to hand over when something is wrong.".to_owned(),
    }]
}

fn is_page(id: &str) -> Result<(), String> {
    StartPage::from_id(id).map(drop).ok_or_else(|| format!("Handshake has no page \"{id}\" to start with."))
}

pub fn start_page(settings: &Settings) -> Result<StartPage, String> {
    Ok(StartPage::from_id(&settings.get::<String>("handshake.startPage", None)?).unwrap_or_default())
}

/// For `Shortcuts::read`.
pub fn shortcuts(settings: &Settings) -> Result<String, String> {
    settings.get("handshake.shortcuts", None)
}
