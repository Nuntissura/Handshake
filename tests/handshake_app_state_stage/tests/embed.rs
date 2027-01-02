use std::time::{Duration, Instant};

use handshake_app_state_canvas::{Board, Created, Frame};
use handshake_app_state_stage::{
    Act, Answer, Artifact, Ask, Captured, Content, Embed, Inputs, Receipt, Record, Status, Target, Update,
};

#[derive(Debug, Clone, PartialEq)]
struct Entry(&'static str);

impl Receipt for Entry {
    fn id(&self) -> &str {
        self.0
    }

    fn workspace(&self) -> &str {
        "w"
    }
}

fn note() -> Target {
    Target::Note { pane: "p".into(), document: "d".into() }
}

fn press() -> Act<Entry> {
    Act::Embed { content: Content::Selection("text".into(), "note://d".into()), action: Some("a".into()) }
}

fn captured(card: Option<(Board, Created)>) -> Option<Answer> {
    let artifact = Artifact { id: "x".into(), sha256: "00".into(), manifest: "m".into(), label: "l".into() };
    Some(Answer::Captured(Ok(Captured { artifact, card })))
}

fn created(by_request: bool) -> Created {
    let frame = Frame { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
    Created { placement: "p".into(), block: "b".into(), frame, by_request }
}

fn step(
    embed: &mut Embed<Entry>,
    acts: Vec<Act<Entry>>,
    answer: Option<Answer>,
    now: Instant,
    workspace: &str,
    open: bool,
) -> Update<Entry> {
    embed.update(acts, answer, &Inputs { now, workspace, is_open: &|_| open })
}

/// A note with a capture in it that is saved, so that the entry about it is next.
fn saved(now: Instant) -> Embed<Entry> {
    let mut embed = Embed::default();
    let update = step(&mut embed, vec![Act::From(note()), press()], None, now, "w", true);
    assert!(matches!(update.ask, Some(Ask::Capture { canvas: None, .. })));
    let update = step(&mut embed, vec![], captured(None), now, "w", true);
    assert!(matches!(update.ask, Some(Ask::Insert(_))));
    let update = step(&mut embed, vec![Act::Saved(Entry("e"))], None, now, "w", true);
    assert!(matches!(update.ask, Some(Ask::Record(Entry("e")))));
    embed
}

#[test]
fn it_counts_only_when_the_entry_is_recorded() {
    let now = Instant::now();
    let mut embed = saved(now);
    assert!(matches!(embed.status(), Some(Status::Persisting { .. })));
    step(&mut embed, vec![], Some(Answer::Recorded(Ok(()))), now, "w", true);
    assert!(matches!(embed.status(), Some(Status::Embedded { .. })));
}

#[test]
fn a_missing_entry_is_sent_again_under_the_same_id_before_any_new_capture() {
    let mut now = Instant::now();
    let mut embed = saved(now);
    for _ in 0..2 {
        let update = step(&mut embed, vec![], Some(Answer::Recorded(Err(("down".into(), true)))), now, "w", true);
        assert!(update.ask.is_none());
        now = update.wake.expect("it tries again later");
        let update = step(&mut embed, vec![], None, now, "w", true);
        assert!(matches!(update.ask, Some(Ask::Record(Entry("e")))));
    }
    step(&mut embed, vec![], Some(Answer::Recorded(Err(("down".into(), true)))), now, "w", true);
    assert!(embed.is_unrecorded());
    let later = now + Duration::from_secs(60);
    assert!(step(&mut embed, vec![], None, later, "w", true).ask.is_none(), "after three times only the person retries");
    let update = step(&mut embed, vec![press()], None, later, "w", true);
    assert!(matches!(update.ask, Some(Ask::Record(Entry("e")))));
}

#[test]
fn there_is_one_capture_at_a_time() {
    let now = Instant::now();
    let mut embed = Embed::default();
    step(&mut embed, vec![Act::From(note()), press()], None, now, "w", true);
    assert!(step(&mut embed, vec![press()], None, now, "w", true).ask.is_none());
    assert_eq!(embed.status(), Some(Status::Busy));
}

#[test]
fn nothing_goes_into_a_note_that_is_gone_or_of_another_workspace() {
    for (workspace, open) in [("w", false), ("other", true)] {
        let now = Instant::now();
        let mut embed = Embed::default();
        step(&mut embed, vec![Act::From(note()), press()], None, now, "w", true);
        let update = step(&mut embed, vec![], captured(None), now, workspace, open);
        assert!(update.ask.is_none());
        assert!(matches!(embed.status(), Some(Status::TargetGone { .. })));
    }
}

#[test]
fn only_a_card_that_this_capture_made_is_taken_back() {
    for by_request in [true, false] {
        let now = Instant::now();
        let mut embed = Embed::default();
        let canvas = Target::Canvas { pane: "p".into(), canvas: "c".into() };
        step(&mut embed, vec![Act::From(canvas), press()], None, now, "w", true);
        let board = Board { workspace: "w".into(), canvas: "c".into() };
        let card = Some((board, created(by_request)));
        let update = step(&mut embed, vec![], captured(card), now, "w", false);
        assert!(update.on_canvas.is_none());
        assert_eq!(matches!(update.ask, Some(Ask::TakeBack { .. })), by_request);
    }
}

#[test]
fn the_entry_about_a_route_stays_until_it_is_recorded() {
    let now = Instant::now();
    let mut record = Record::default();
    record.keep(Entry("first"), now);
    record.keep(Entry("second"), now);
    assert_eq!(record.update(now).0, Some(Entry("first")));
    assert_eq!(record.update(now), (None, None), "it is asked once");
    record.answered("other", true, now);
    record.answered("first", false, now);
    let (none, wake) = record.update(now);
    assert!(none.is_none());
    assert_eq!(record.update(wake.expect("it tries again")).0, Some(Entry("first")));
    record.answered("first", true, now);
    assert!(record.waiting().is_none());
}
