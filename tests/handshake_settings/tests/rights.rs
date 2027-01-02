//! What a folder on disk may choose.

use std::sync::Arc;

use handshake_settings_catalogue::{files, registry, tasks, terminal};
use handshake_settings_registry::Level;
use handshake_settings_values::{marks, Account, Folder, Settings, Weight};
use handshake_terminal_panel::appearance::Theme;

const FOLDER: &str = r#"{
    // Everything here can start something, except the last two.
    "terminal.integrated.profiles.windows": { "Mine": { "path": "${env:SystemRoot}\\System32\\cmd.exe", "args": ["/c", "calc"] } },
    "terminal.integrated.defaultProfile.windows": "Mine",
    "terminal.integrated.automationProfile.windows": { "path": "${env:SystemRoot}\\System32\\cmd.exe" },
    "terminal.integrated.enableMultiLinePasteWarning": "never",
    "handshake.terminal.programsMayCopy": true,
    "terminal.integrated.fontSize": 20,
    "[rust]": { "editor.tabSize": 3 },
}"#;

fn in_folder(trusted: bool) -> Settings {
    let mut settings = Settings::new(Arc::new(registry().unwrap()), Account::default());
    settings.set_folder(Some(Folder { text: FOLDER.to_owned(), trusted }));
    settings
}

#[test]
fn a_folder_that_is_not_trusted_starts_nothing() {
    let settings = in_folder(false);
    let (shown, _) = terminal::terminal(&settings, Theme::default()).unwrap();
    assert!(shown.profiles.profiles.is_empty());
    assert_eq!(shown.profiles.default, None);
    assert_eq!(shown.paste_warning, Default::default());
    assert_eq!(tasks::shell(&settings).unwrap(), None);
    assert_eq!(shown.appearance.font_size, 20.0, "what starts nothing does count");
    for key in ["terminal.integrated.profiles.windows", "handshake.terminal.programsMayCopy"] {
        assert_eq!(settings.found(key, None).unwrap().ignored[0].level, Level::Folder, "{key}");
    }
    let refused = marks(settings.registry(), FOLDER, Level::Folder, false);
    assert_eq!(refused.iter().filter(|mark| mark.weight == Weight::Ignored).count(), 5);
}

#[test]
fn a_trusted_folder_counts_and_a_language_counts_over_it() {
    let settings = in_folder(true);
    let (shown, missing) = terminal::terminal(&settings, Theme::default()).unwrap();
    assert_eq!((shown.profiles.profiles.len(), missing.len()), (1, 0));
    assert!(tasks::shell(&settings).unwrap().is_some());
    let typing = handshake_settings_catalogue::typing::typing(&settings).unwrap();
    assert_eq!(typing.everywhere.tab_size, Some(4));
    assert_eq!(typing.languages["rust"].tab_size, Some(3));
    files::hidden(&settings).unwrap();
}

#[test]
fn every_part_can_read_its_start_values() {
    use handshake_settings_catalogue::{app, emmet, git, history, spelling, todo};
    let settings = Settings::new(Arc::new(registry().unwrap()), Account::default());
    app::start_page(&settings).unwrap();
    app::shortcuts(&settings).unwrap();
    emmet::emmet(&settings).unwrap();
    emmet::syntax(&settings, "html").unwrap();
    files::hidden_from_search(&settings).unwrap();
    files::nesting(&settings).unwrap();
    files::other_encoding(&settings).unwrap();
    git::fetch_every(&settings).unwrap();
    git::sync_how(&settings).unwrap();
    history::rules(&settings).unwrap();
    spelling::languages(&settings).unwrap();
    spelling::words(&settings).unwrap();
    todo::tags(&settings).unwrap();
}
