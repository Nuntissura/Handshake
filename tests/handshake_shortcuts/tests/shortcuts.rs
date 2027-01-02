//! That a person's shortcut works, is stored and comes back, and that a model cannot set one.

use handshake_shortcuts::{
    Chord, Context, Keyboard, Keys, Old, Outcome, Press, Refused, Shortcuts, Source, When, COMMANDS, NAMES,
};

const CODE: &[&str] = &["editorTextFocus", "textInputFocus", "inputFocus"];
const NOTE: &[&str] = &["noteFocus", "textInputFocus", "inputFocus"];
const TERMINAL: &[&str] = &["terminalFocus"];

fn all() -> Shortcuts {
    Shortcuts::new(COMMANDS.iter().map(|command| command.name))
}

fn press(shortcuts: &Shortcuts, keys: &str, place: &[&'static str]) -> String {
    let (mut keyboard, context) = (Keyboard::default(), Context::of(place));
    let mut last = Outcome::Pass;
    for chord in keys.split(' ') {
        last = keyboard.press(shortcuts, Press { chord: Chord::parse(chord).unwrap(), writes: false }, &context);
    }
    match last {
        Outcome::Run { command, .. } => command.name.to_owned(),
        other => format!("{other:?}"),
    }
}

fn keys(text: &str) -> Keys {
    Keys::parse(text).unwrap()
}

#[test]
fn the_start_keys_fit_the_place() {
    let shortcuts = all();
    for (pressed, place, command) in [
        ("ctrl+p", CODE, "quick_open"),
        ("ctrl+p", NOTE, "open_command_palette"),
        ("ctrl+k ctrl+s", CODE, "open_shortcuts"),
        ("ctrl+k", NOTE, "insert_link"),
        ("ctrl+b", NOTE, "toggle_bold"),
        ("ctrl+b", CODE, "toggle_sidebar"),
        ("ctrl+w", TERMINAL, "Pass"),
        ("a", CODE, "Pass"),
        ("ctrl+k ctrl+y", CODE, "Unknown(\"Ctrl+K Ctrl+Y\")"),
    ] {
        assert_eq!(press(&shortcuts, pressed, place), command, "{pressed} in {place:?}");
    }
    // AltGr writes a character, also where Ctrl+Alt has a command.
    let altgr = Press { chord: Chord::parse("ctrl+alt+2").unwrap(), writes: true };
    assert_eq!(Keyboard::default().press(&shortcuts, altgr, &Context::of(NOTE)), Outcome::Pass);
}

#[test]
fn a_menu_shows_only_keys_that_work() {
    let shortcuts = all();
    assert!(shortcuts.rows().iter().filter(|row| row.keys.is_some()).count() > 250);
    for place in [CODE, NOTE, TERMINAL, &[]] {
        for command in COMMANDS {
            if let Some(label) = shortcuts.label(command.name, &Context::of(place)) {
                assert_eq!(press(&shortcuts, &label, place), command.name, "{label} in {place:?}");
            }
        }
    }
    assert_eq!(shortcuts.label("open_shortcuts", &Context::of(NOTE)), None, "Ctrl+K is the link in a note");
    let few = Shortcuts::new(["save"]);
    assert_eq!(few.label("save_all", &Context::of(CODE)), None, "the host does not carry it out");
    // Every name in a start key is one a host can set.
    for row in shortcuts.rows() {
        for name in row.when.to_string().split(|c: char| !c.is_alphanumeric()).filter(|name| !name.is_empty()) {
            assert!(NAMES.iter().any(|(known, _)| *known == name) || ["running", "stopped"].contains(&name), "{name}");
        }
    }
}

#[test]
fn a_change_works_is_stored_and_goes_back() {
    let mut shortcuts = all();
    shortcuts.read("// mine\n[\n    // search\n    { \"key\": \"ctrl+alt+u\", \"command\": \"workbench.view.search\", \"args\": {\"query\": \"a,]\"} }, // last\n]\n");
    assert!(shortcuts.problems().is_empty(), "{:?}", shortcuts.problems());
    let old = shortcuts.search("\"ctrl+s\"").remove(0);
    shortcuts.set("save", Some(&old), &keys("ctrl+alt+s"), &old.when, false).unwrap();
    let mut again = all();
    again.read(shortcuts.text());
    for set in [&shortcuts, &again] {
        assert_eq!(press(set, "ctrl+alt+s", CODE), "save");
        assert_eq!(press(set, "ctrl+s", CODE), "Pass");
        assert_eq!(press(set, "ctrl+alt+u", CODE), "show_search");
    }
    assert!(again.text().contains("// search") && again.text().contains("// last"), "{}", again.text());

    // The same keys for another command are shown, and the one set last works.
    let code = When::parse("editorTextFocus").unwrap();
    again.set("go_to_line", None, &keys("ctrl+alt+s"), &code, false).unwrap();
    assert_eq!(press(&again, "ctrl+alt+s", CODE), "go_to_line");
    assert_eq!(again.double_uses().len(), 1);
    let row = again.rows().into_iter().find(|row| row.command.name == "go_to_line" && row.source == Source::Person);
    again.remove(&row.unwrap(), false).unwrap();
    assert!(again.double_uses().is_empty());

    again.reset("save", false).unwrap();
    assert_eq!(press(&again, "ctrl+s", CODE), "save");
    again.reset("show_search", false).unwrap();
    assert!(again.rows().iter().all(|row| row.source == Source::Start), "{}", again.text());
}

#[test]
fn what_is_refused() {
    let mut shortcuts = all();
    let none = When::default();
    assert_eq!(shortcuts.set("save", None, &keys("f7"), &none, true), Err(Refused::ByModel));
    assert_eq!(shortcuts.reset("save", true), Err(Refused::ByModel));
    assert_eq!(shortcuts.set("save", None, &keys("x"), &none, false), Err(Refused::TakesTyping));
    shortcuts.read("[ { \"key\": \"x\", \"command\": \"save\" }, { \"key\": \"f7\", \"command\": \"nothing\" } ]");
    assert_eq!(shortcuts.problems().len(), 2);
    // A file that cannot be read is kept as it is.
    shortcuts.read("[ { \"key\": ");
    assert_eq!(shortcuts.set("save", None, &keys("f7"), &none, false), Err(Refused::FileBroken));
    assert_eq!((shortcuts.text(), press(&shortcuts, "ctrl+s", CODE).as_str()), ("[ { \"key\": ", "save"));
}

#[test]
fn choices_from_before_the_file_are_kept() {
    let mut shortcuts = all();
    shortcuts.take_over(&[
        (Old::App, "app.quick_switcher.open", "Mod-Shift-y"),
        (Old::Code, "code.undo", "Ctrl+Alt+J"),
        (Old::Notes, "rich.toggle_bold", "Mod+Shift+J"),
    ]);
    for (pressed, place, command) in [
        ("ctrl+shift+y", CODE, "quick_open"),
        ("ctrl+p", CODE, "Pass"),
        ("ctrl+p", NOTE, "open_command_palette"),
        ("ctrl+alt+j", CODE, "undo"),
        ("ctrl+z", CODE, "Pass"),
        ("ctrl+z", NOTE, "undo"),
        ("ctrl+shift+j", NOTE, "toggle_bold"),
        ("ctrl+b", NOTE, "toggle_sidebar"),
    ] {
        assert_eq!(press(&shortcuts, pressed, place), command, "{pressed} in {place:?}");
    }
}
