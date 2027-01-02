use std::path::Path;

use handshake_app_state_unsaved_code::{place_for, Keep, Mark, Open, Quit, RestoredTab, UnsavedCode};

fn open(version: u64, is_unsaved: bool) -> Open {
    Open { key: "a.rs".to_owned(), mark: Mark { document: 1, version }, is_unsaved }
}

fn write(workspace: &str) -> Option<Keep> {
    Some(Keep::Write { workspace: workspace.to_owned() })
}

#[test]
fn each_change_is_written_once_and_again_after_a_failure() {
    let mut code = UnsavedCode::default();
    assert_eq!(code.keep(&open(1, true), "one"), write("one"));
    assert_eq!(code.keep(&open(1, true), "one"), None);
    // Another workspace in front does not make a second copy.
    assert_eq!(code.keep(&open(2, true), "two"), write("one"));
    code.writing_failed();
    assert_eq!(code.keep(&open(2, true), "two"), write("one"));
    assert_eq!(code.keep(&open(3, false), "two"), Some(Keep::Remove { workspace: "one".to_owned() }));
    assert_eq!(code.keep(&open(3, false), "two"), None);
}

#[test]
fn a_record_written_while_the_old_ones_were_read_is_not_overwritten() {
    let mut code = UnsavedCode::default();
    assert!(code.wants_records("one"));
    code.reads_records("one");
    assert!(!code.wants_records("one") && !code.wants_records("two"));
    let (old, own) = (Path::new("old.json"), Path::new("own.json"));
    assert!(!code.is_outdated("a.rs", "one", own, own));
    code.touch(own.to_owned());
    assert!(code.is_outdated("a.rs", "one", own, own));
    assert!(!code.is_outdated("a.rs", "one", old, own));
    code.records_read();
    assert!(!code.wants_records("one") && code.wants_records("two"));
}

#[test]
fn text_typed_since_the_crash_keeps_its_document() {
    let place = |taken: &[&str]| place_for("c:/a.rs", "C:/a.rs", "1f", |id| taken.contains(&id));
    assert_eq!(place(&[]), ("c:/a.rs".to_owned(), "C:/a.rs".to_owned()));
    assert_eq!(place(&["c:/a.rs", "recovered:1f-2"]), ("recovered:1f-3".to_owned(), String::new()));
    assert_eq!(place_for("untitled:base", "", "9", |_| false).0, "recovered:9");
}

#[test]
fn the_same_text_has_one_copy() {
    let mut code = UnsavedCode::default();
    code.keep(&open(1, true), "one");
    let tab = |workspace: &str| RestoredTab {
        content_id: "a.rs".to_owned(),
        label: "a.rs".to_owned(),
        workspace: workspace.to_owned(),
    };
    assert_eq!(code.put_back("a.rs", 1, tab("two")).as_deref(), Some("one"));
    assert_eq!(code.put_back("a.rs", 1, tab("two")), None);
    assert_eq!(code.close("a.rs", Some(open(1, true).mark)).as_deref(), Some("two"));
    assert!(code.tabs.is_empty());
    assert_eq!(code.keep(&open(1, true), "two"), None);
    assert_eq!(code.keep(&open(2, true), "two"), write("two"));
}

#[test]
fn closing_asks_until_the_person_answered() {
    let mut code = UnsavedCode::default();
    assert!(!code.hold_close(false));
    assert!(code.hold_close(true));
    assert_eq!(code.quitting(), Some(Quit::Asks));
    code.save_first();
    // The cross is clicked again while the files are saved.
    assert!(code.hold_close(true));
    assert_eq!(code.quitting(), Some(Quit::Saves));
    code.close_now();
    assert!(!code.hold_close(true));
    // That close was for once.
    assert!(code.hold_close(true));
}
