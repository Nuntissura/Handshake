//! That shortcuts and the start page come back from the stored settings, and that nothing else in them is lost.

use handshake_app_state_settings::model::{default_workspace_settings_state, normalize_workspace_settings_state};
use handshake_app_state_settings::shortcut::QUICK_SWITCHER;
use handshake_app_state_start_page::{opening, StartPage};
use handshake_shortcuts::{Context, Keys, When, COMMANDS};

#[test]
fn a_changed_shortcut_and_start_page_come_back() {
    let fallback = default_workspace_settings_state();
    let runs = || COMMANDS.iter().map(|command| command.name);
    let code = Context::of(&["editorTextFocus", "textInputFocus"]);

    // Stored by an older version, with something this version does not know.
    let mut stored = fallback.to_settings_state();
    stored["from_later"] = "kept".into();
    stored["keybindings"][QUICK_SWITCHER] = "Mod-Shift-y".into();
    let mut settings = normalize_workspace_settings_state(&stored, &fallback);
    assert_eq!(settings.shortcut(QUICK_SWITCHER).unwrap().label(), "Ctrl+Shift+Y");
    assert!(settings.to_settings_state() == stored, "reading alone changes nothing");

    let mut shortcuts = settings.all_shortcuts(runs());
    shortcuts.set("save", None, &Keys::parse("ctrl+alt+s").unwrap(), &When::default(), false).unwrap();
    settings.shortcuts = shortcuts.text().to_owned();
    settings.start_page = StartPage::Models.id();

    let stored = settings.to_settings_state();
    assert_eq!(stored["from_later"], "kept");
    let again = normalize_workspace_settings_state(&stored, &fallback);
    let shortcuts = again.all_shortcuts(runs());
    assert_eq!(shortcuts.label("save", &code).as_deref(), Some("Ctrl+Alt+S"));
    assert_eq!(shortcuts.label("quick_open", &code).as_deref(), Some("Ctrl+Shift+Y"), "the earlier choice is kept");

    let page = StartPage::from_id(&again.start_page).unwrap();
    assert_eq!(opening(&page, false, |_| true).page, Some(StartPage::Models));
    let closed = opening(&page, false, |_| false);
    assert_eq!((closed.last_tabs, closed.page, closed.missing), (true, None, Some(StartPage::Models)));
}
