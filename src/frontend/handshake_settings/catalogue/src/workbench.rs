//! For `handshake_command_list`, `handshake_menus` and `handshake_messages`.

use handshake_command_list::{named, Choices};
use handshake_menus::{Bar, Shown};
use handshake_messages::Quiet;
use handshake_settings_registry::{Kind, Level, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

const MOST: i64 = 1000;
const BARS: [(&str, &str); 3] = [("visible", "Always"), ("toggle", "After pressing Alt"), ("hidden", "Never")];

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
            "handshake_workbench_pages: CommandsPage",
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
