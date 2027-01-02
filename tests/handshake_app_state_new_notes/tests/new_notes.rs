use std::sync::Arc;

use handshake_app_state_document_lifecycle::new_notes::{CloseChoice, Leave, LeaveChoice, Leaving, NewNotes};

#[test]
fn a_try_without_an_answer_is_looked_for_until_it_is_settled() {
    let mut notes = NewNotes::default();
    let first = notes.start("note", "first text");
    let lost = notes.answered("note", first.id).unwrap();
    notes.stays_open("note", lost, false);

    // The next try could not even look for it: the first stays the one to look for.
    let second = notes.start("note", "second text");
    assert_eq!(second.earlier, Some("first text"));
    let lost = notes.answered("note", second.id).unwrap();
    notes.stays_open("note", lost, true);
    let third = notes.start("note", "third text");
    assert_eq!(third.earlier, Some("first text"));

    assert!(notes.answered("note", second.id).is_none());
    notes.answered("note", third.id).unwrap();
    notes.stored("note");
    assert_eq!(notes.start("note", "later").earlier, None);
}

#[test]
fn a_tab_closes_after_its_own_save_only() {
    let mut notes = NewNotes::default();
    notes.hold_close(Arc::from("pane-a"), "note");
    assert!(notes.asks_about().is_some());
    notes.choose_close(CloseChoice::Save);
    assert!(notes.asks_about().is_none() && notes.holds_a_close());
    notes.start("note", "text");
    // Another tab is asked about meanwhile, and the first still closes.
    notes.hold_close(Arc::from("pane-b"), "other");
    assert_eq!(notes.asks_about().map(|(_, note)| note), Some("other"));
    notes.choose_close(CloseChoice::Cancel);
    assert_eq!(notes.close_after_save("other"), None);
    assert_eq!(notes.close_after_save("note").as_deref(), Some("pane-a"));
    assert!(!notes.holds_a_close());
}

#[test]
fn leaving_waits_for_the_text_or_the_persons_word() {
    let unsaved = ["note".to_owned()];
    let there = || Leaving::Workspace("other".to_owned());
    let mut notes = NewNotes::default();
    assert!(!notes.hold_leaving(there(), &[]));
    assert!(notes.hold_leaving(there(), &unsaved));
    let run = notes.start("note", "text");
    assert!(matches!(notes.leave(&unsaved, Some("no")), Some(Leave::Waits { can_try_again: false, .. })));
    notes.answered("note", run.id);
    assert!(matches!(notes.leave(&unsaved, Some("no")), Some(Leave::Waits { can_try_again: true, .. })));
    notes.choose_leave(LeaveChoice::GiveUp);
    assert_eq!(notes.leave(&unsaved, None), Some(Leave::Go(there())));
    // Opening the workspace asks again whether it has to wait.
    assert!(!notes.hold_leaving(there(), &unsaved));
    notes.left();
    assert!(notes.hold_leaving(there(), &unsaved));
}
