//! For `handshake_command_list`, `handshake_menus` and `handshake_messages`.

use handshake_command_list::{named, Choices};
use handshake_menus::{Bar, Shown};
use handshake_messages::Quiet;
use handshake_settings_registry::{Kind, Level, Place, Setting};
use handshake_settings_values::{Settings, IN_ALL_PROFILES};
use serde_json::json;

const MOST: i64 = 1000;
const BARS: [(&str, &str); 3] = [("visible", "Always"), ("toggle", "After pressing Alt"), ("hidden", "Never")];

const SCREENS: [(&str, &str); 2] = [("ui", "As a page with every setting"), ("json", "As JSON")];
const WHILE_SEARCHING: [(&str, &str); 2] = [("filter", "Only the places where something was found"), ("hide", "Nothing")];

/// How the settings themselves are shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Screen {
    /// The settings open as JSON.
    pub json: bool,
    /// The start values stand under the JSON each time the settings open, or always.
    pub starts_open: bool,
    pub starts_always: bool,
    /// The start keys of a changed shortcut are shown.
    pub start_keys: bool,
    pub advanced: bool,
    /// A question finds what fits best.
    pub questions: bool,
    /// Without places in the list while the person searches.
    pub hides_places: bool,
}

pub fn settings() -> Vec<Setting> {
    let (start, start_bar) = (Choices::default(), Bar::default());
    vec![
        Setting::new(
            "workbench.commandPalette.history",
            Place::TabsAndWindows,
            Kind::Whole { least: 0, most: MOST },
            json!(start.history),
            "Recently used commands",
            "How many commands that you used last stand at the top of the list of commands. 0 for none.",
            "handshake_command_list: entries",
        )
        .up_to(Level::Workspace)
        .other_words("command palette history"),
        Setting::new(
            "workbench.commandPalette.preserveInput",
            Place::TabsAndWindows,
            Kind::OnOff,
            json!(start.keep_typed),
            "Keep what was typed in the list of commands",
            "What you typed last stands there again when the list of commands opens.",
            "handshake_workbench_pages: CommandSource",
        )
        .up_to(Level::Workspace)
        .other_words("command palette"),
        Setting::new(
            "handshake.commandPalette.pinned",
            Place::TabsAndWindows,
            Kind::list(Kind::TextThat(is_command)),
            json!([]),
            "Pinned commands",
            "These commands always stand at the top of the list of commands, in this order.",
            "handshake_command_list: entries",
        )
        .up_to(Level::Workspace)
        .other_words("command palette favourites"),
        Setting::new(
            "handshake.messages.quiet",
            Place::TabsAndWindows,
            Kind::OnOff,
            json!(false),
            "Do not disturb",
            "Only errors come up. All other messages can still be read in the list of messages.",
            "handshake_messages: Quiet",
        )
        .up_to(Level::Person)
        .other_words("notifications messages silence"),
        Setting::new(
            "handshake.messages.quietFrom",
            Place::TabsAndWindows,
            Kind::list(Kind::Text),
            json!([]),
            "No messages from",
            "Messages from these parts of Handshake do not come up, errors neither. They can still be read in the list.",
            "handshake_messages: Quiet",
        )
        .up_to(Level::Person)
        .other_words("notifications messages mute"),
        Setting::new(
            "window.menuBarVisibility",
            Place::Appearance,
            Kind::Choice(&BARS),
            json!("visible"),
            "Menu bar",
            "When the menu bar stands at the top of the window.",
            "handshake_shell_parts: menus",
        )
        .up_to(Level::Workspace)
        .other_words("menu bar hide"),
        Setting::new(
            "window.enableMenuBarMnemonics",
            Place::Appearance,
            Kind::OnOff,
            json!(start_bar.letters),
            "Open menus with Alt and a letter",
            "Alt with the first letter of a menu opens it, unless these keys are a shortcut.",
            "handshake_shell_parts: menus",
        )
        .up_to(Level::Person)
        .other_words("menu bar mnemonics keyboard"),
        Setting::new(
            "window.customMenuBarAltFocus",
            Place::Appearance,
            Kind::OnOff,
            json!(start_bar.alt),
            "Go to the menu bar with Alt",
            "Pressing Alt alone gives the keyboard to the menu bar.",
            "handshake_shell_parts: menus",
        )
        .up_to(Level::Person)
        .other_words("menu bar focus keyboard"),
        Setting::new(
            "output.smartScroll.enabled",
            Place::DebuggingAndTasks,
            Kind::OnOff,
            json!(true),
            "Stay at a line of the output",
            "The output follows new lines until you go to an earlier line. Without this it always follows.",
            "handshake_workbench_pages: OutputPage",
        )
        .up_to(Level::Workspace)
        .other_words("scroll lock output"),
        Setting::new(
            "workbench.settings.editor",
            Place::TabsAndWindows,
            Kind::Choice(&SCREENS),
            json!("ui"),
            "How the settings open",
            "What the command Settings shows first. The other one stays in the list at the left.",
            "handshake_settings_view: part",
        )
        .up_to(Level::Workspace)
        .other_words("settings editor json"),
        Setting::new(
            "workbench.settings.useSplitJSON",
            Place::TabsAndWindows,
            Kind::OnOff,
            json!(false),
            "Start values beside the JSON",
            "The page with your settings as JSON always shows all settings with their start values under it.",
            "handshake_settings_pages: JsonPage",
        )
        .up_to(Level::Workspace)
        .other_words("split json default settings"),
        Setting::new(
            "workbench.settings.openDefaultSettings",
            Place::TabsAndWindows,
            Kind::OnOff,
            json!(false),
            "Open the start values with the settings",
            "The start values stand open on the JSON page each time you open the settings. You can close them there.",
            "handshake_settings_pages: JsonPage",
        )
        .up_to(Level::Workspace)
        .other_words("default settings json"),
        Setting::new(
            "workbench.settings.openDefaultKeybindings",
            Place::TabsAndWindows,
            Kind::OnOff,
            json!(false),
            "Show the start keys of shortcuts",
            "A command that you gave other keys also shows the keys that it had at the start.",
            "handshake_shortcuts_page: ShortcutsPage",
        )
        .up_to(Level::Workspace)
        .other_words("default keybindings keyboard shortcuts"),
        Setting::new(
            "workbench.settings.alwaysShowAdvancedSettings",
            Place::TabsAndWindows,
            Kind::OnOff,
            json!(true),
            "Show settings for special cases",
            "Without this they stand on their page only when you changed them. Search for @tag:advanced to see them all.",
            "handshake_settings_view: ValuesPage",
        )
        .up_to(Level::Workspace)
        .other_words("advanced settings"),
        Setting::new(
            "workbench.settings.enableNaturalLanguageSearch",
            Place::TabsAndWindows,
            Kind::OnOff,
            json!(true),
            "Search the settings with a question",
            "When no setting has all the typed words, those that fit best are shown.",
            "handshake_settings_view: ValuesPage",
        )
        .up_to(Level::Workspace)
        .other_words("natural language search sentence"),
        Setting::new(
            "workbench.settings.settingsSearchTocBehavior",
            Place::TabsAndWindows,
            Kind::Choice(&WHILE_SEARCHING),
            json!("filter"),
            "Places while you search the settings",
            "What the list at the left shows while the field for searching is in use.",
            "handshake_settings_view: PlacesPage",
        )
        .up_to(Level::Workspace)
        .other_words("search toc behavior table of contents"),
        Setting::new(
            IN_ALL_PROFILES,
            Place::TabsAndWindows,
            Kind::list(Kind::Text),
            json!([]),
            "The same in all profiles",
            "Settings, by their key such as \"editor.fontSize\", that every profile takes from the profile Default.",
            "handshake_settings_values: Settings",
        )
        .up_to(Level::Person)
        .other_words("apply setting to all profiles"),
    ]
}

fn is_command(name: &str) -> Result<(), String> {
    named(name).map(drop).ok_or_else(|| format!("Handshake has no command \"{name}\"."))
}

pub fn commands(settings: &Settings) -> Result<Choices, String> {
    Ok(Choices {
        pinned: settings.get("handshake.commandPalette.pinned", None)?,
        history: settings.get("workbench.commandPalette.history", None)?,
        keep_typed: settings.get("workbench.commandPalette.preserveInput", None)?,
    })
}

pub fn screen(settings: &Settings) -> Result<Screen, String> {
    let is = |key: &str| settings.get::<bool>(key, None);
    Ok(Screen {
        json: settings.get::<String>("workbench.settings.editor", None)? == "json",
        starts_open: is("workbench.settings.openDefaultSettings")?,
        starts_always: is("workbench.settings.useSplitJSON")?,
        start_keys: is("workbench.settings.openDefaultKeybindings")?,
        advanced: is("workbench.settings.alwaysShowAdvancedSettings")?,
        questions: is("workbench.settings.enableNaturalLanguageSearch")?,
        hides_places: settings.get::<String>("workbench.settings.settingsSearchTocBehavior", None)? == "hide",
    })
}

pub fn menu_bar(settings: &Settings) -> Result<Bar, String> {
    let shown = match settings.get::<String>("window.menuBarVisibility", None)?.as_str() {
        "toggle" => Shown::WithAlt,
        "hidden" => Shown::Never,
        _ => Shown::Always,
    };
    let letters = settings.get("window.enableMenuBarMnemonics", None)?;
    Ok(Bar { shown, letters, alt: settings.get("window.customMenuBarAltFocus", None)? })
}

pub fn quiet(settings: &Settings) -> Result<Quiet, String> {
    Ok(Quiet { all: settings.get("handshake.messages.quiet", None)?, from: settings.get("handshake.messages.quietFrom", None)? })
}

pub fn smart_scroll(settings: &Settings) -> Result<bool, String> {
    settings.get("output.smartScroll.enabled", None)
}
