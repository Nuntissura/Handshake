//! The earlier versions of a note. Its history has every change for good; a person looks at it in steps of some minutes,
//! and as far back as they chose. Every function waits for the backend: call them off the thread of a window.

use std::time::{Duration, Instant};

use handshake_note_interface::{Actor, By, Change, Edit, Entry, NoteError, NoteId, Notes, Refused, Saved};
use similar::{DiffTag, TextDiff};

/// Entries of the history in one question.
const PAGE: usize = 200;
/// Two very different texts are compared more roughly after this time.
const LONGEST: Duration = Duration::from_secs(5);
/// How long a version that was put back may take to be saved.
const SAVING: Duration = Duration::from_secs(30);

/// What the person chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules {
    /// Changes this soon after each other are one version. Zero: every change is one.
    pub every: Duration,
    /// How far back versions are shown. Nothing: all of them.
    pub back: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    /// The last entry of the history that is in it.
    pub entry: u64,
    /// When that was, in milliseconds since 1970.
    pub at: i64,
    /// Everybody who wrote in it.
    pub by: Vec<Actor>,
    /// In the words of the history, the newest first, each once.
    pub what: Vec<String>,
}

/// The newest first. `now` is in milliseconds since 1970.
pub fn versions(notes: &dyn Notes, note: &NoteId, rules: Rules, now: i64) -> Result<Vec<Version>, NoteError> {
    let oldest = rules.back.map(|back| now.saturating_sub(back.as_millis() as i64));
    let mut found: Vec<Version> = Vec::new();
    let mut before = None;
    loop {
        let page = notes.history(note, before, PAGE)?;
        let Some(last) = page.last() else { return Ok(found) };
        before = Some(last.number);
        for entry in page {
            // The text as it was when the time begins is the oldest version.
            let is_before = oldest.is_some_and(|oldest| entry.at < oldest);
            add(&mut found, entry, rules.every);
            if is_before {
                return Ok(found);
            }
        }
        if before == Some(1) {
            return Ok(found);
        }
    }
}

fn add(found: &mut Vec<Version>, entry: Entry, every: Duration) {
    let Entry { number, at, by, what, .. } = entry;
    let same = found.last_mut().filter(|version| version.at.saturating_sub(at) < every.as_millis() as i64);
    let Some(version) = same else {
        found.push(Version { entry: number, at, by: vec![by.author], what: vec![what] });
        return;
    };
    if !version.by.contains(&by.author) {
        version.by.push(by.author);
    }
    if !version.what.contains(&what) {
        version.what.push(what);
    }
}

/// Makes the note as it was after an entry. That is a change like any other, so it stands in the history and can be
/// undone; only lines that differ change. `me` is who is signed in, and `who` does it.
pub fn put_back(notes: &dyn Notes, note: &NoteId, entry: u64, what: &str, me: &Actor, who: Actor) -> Result<(), NoteError> {
    let wanted = notes.text_at(note, entry)?;
    let mut open = notes.open(note, me)?;
    let changes = changes(open.text(), &wanted);
    if changes.is_empty() {
        return Ok(());
    }
    let by = By { author: who, accepted_by: None };
    let refused = |refused| match refused {
        Refused::ReadOnly | Refused::Actor => NoteError::NotAllowed,
        Refused::Place | Refused::Outdated => NoteError::Unavailable("The note changed at the same moment. Try it again.".to_owned()),
    };
    open.change(Edit { changes, by, what: what.to_owned(), continues: false }).map_err(refused)?;
    let begin = Instant::now();
    loop {
        match open.saved() {
            Saved::Yes => return Ok(()),
            Saved::Failed(why) => return Err(NoteError::Unavailable(why)),
            Saved::Waiting(_) if begin.elapsed() > SAVING => {
                return Err(NoteError::Unavailable("The backend does not answer. It is not sure that the version was put back.".to_owned()));
            }
            Saved::Waiting(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// From the end of the text to its begin, so that no change moves the next one.
fn changes(old: &str, new: &str) -> Vec<Change> {
    let diff = TextDiff::configure().timeout(LONGEST).diff_lines(old, new);
    let (mut starts, mut at) = (vec![0], 0);
    for line in diff.old_slices() {
        at += line.len();
        starts.push(at);
    }
    let differs = diff.ops().iter().rev().filter(|op| op.tag() != DiffTag::Equal);
    differs
        .map(|op| {
            let lines = op.old_range();
            Change { range: starts[lines.start]..starts[lines.end], text: diff.new_slices()[op.new_range()].concat() }
        })
        .collect()
}
