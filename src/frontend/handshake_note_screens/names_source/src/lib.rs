//! The notes of the open workspace in the search bar: by title, other name and folder, and by their tags.

mod tags;

use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

use handshake_note_link_finding::Finder;
use handshake_note_links::{Named, Names};
use handshake_search_source::{Actor, DeliveryStatus, Found, Goal, Item, Look, Query, ResultCategory, Row, Source, Waker, Words};

const NOTES: &str = "notes";
/// More than a person looks at.
const MOST: usize = 200;

pub use tags::Tags;

/// For the open workspace. None: nobody is signed in, or no workspace is open.
pub type Opened = Rc<dyn Fn() -> Option<Arc<Finder>>>;

pub struct NoteNames {
    opened: Opened,
    waker: Option<Waker>,
    /// The workspace whose names are here or on their way.
    finder: Option<Arc<Finder>>,
    names: Option<Arc<Names>>,
    reading: Option<Receiver<Result<Arc<Names>, String>>>,
    problem: Option<String>,
    /// The names were read since something was typed.
    is_read: bool,
}

/// A note whose title begins with the words comes first, then one that has them in its title, then the others.
fn fit(named: &Named, words: &[String]) -> Option<(u8, usize)> {
    let title = named.title.to_lowercase();
    let others: Vec<_> = named.others.iter().map(|other| other.to_lowercase()).collect();
    let path = named.path().to_lowercase();
    let has = |text: &str| words.iter().all(|word| text.contains(word));
    let kind = if words.first().is_some_and(|first| title.starts_with(first)) && has(&title) {
        0
    } else if has(&title) {
        1
    } else if others.iter().any(|other| has(other)) {
        2
    } else if has(&path) {
        3
    } else {
        return None;
    };
    Some((kind, title.len()))
}

fn row(named: &Named, words: &[String]) -> Row {
    let mut row = Row { words: vec![Words::new(&named.title, Look::Normal)], ..Row::default() };
    let has = |other: &&String| words.iter().all(|word| other.to_lowercase().contains(word));
    if let Some(other) = named.others.iter().find(has).filter(|_| !has(&&named.title)) {
        row.words.push(Words::new(format!("   also {other}"), Look::Quiet));
    }
    let place = if named.folder.is_empty() { "Notes".to_owned() } else { format!("Notes/{}", named.folder) };
    row.words.push(Words::new(format!("   {place}"), Look::Quiet));
    row
}

impl NoteNames {
    pub fn new(opened: Opened) -> Self {
        Self { opened, waker: None, finder: None, names: None, reading: None, problem: None, is_read: false }
    }

    /// Reads the names again, on a thread that may wait for the backend. The earlier ones serve until then.
    fn read(&mut self, finder: &Arc<Finder>) {
        let (Some(waker), finder) = (self.waker.clone(), Arc::clone(finder)) else { return };
        let (send, answer) = mpsc::channel();
        let started = std::thread::Builder::new().name("note-names".to_owned()).spawn(move || {
            // Who asked may have another workspace by now.
            if send.send(finder.names()).is_ok() {
                waker();
            }
        });
        match started {
            Ok(_) => self.reading = Some(answer),
            Err(error) => self.problem = Some(format!("Windows gave no thread: {error}")),
        }
    }

    fn follow(&mut self) -> Option<Arc<Finder>> {
        let finder = (self.opened)();
        let is_same = match (&finder, &self.finder) {
            (Some(now), Some(before)) => Arc::ptr_eq(now, before),
            (now, before) => now.is_none() && before.is_none(),
        };
        if !is_same {
            (self.names, self.reading, self.problem, self.is_read) = (None, None, None, false);
            self.finder.clone_from(&finder);
        }
        finder
    }
}

impl Source for NoteNames {
    fn lists(&self) -> &[&'static str] {
        &[NOTES]
    }

    fn plain(&self) -> Option<&'static str> {
        Some(NOTES)
    }

    fn started(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn person_left(&mut self) {
        (self.finder, self.names, self.reading, self.problem, self.is_read) = (None, None, None, None, false);
    }

    fn find(&mut self, query: Query<'_>) -> Found {
        let finder = self.follow();
        let words: Vec<String> = query.text.split_whitespace().map(str::to_lowercase).collect();
        if words.is_empty() {
            self.is_read = false;
        } else if let Some(finder) = finder.filter(|_| !self.is_read) {
            self.is_read = true;
            self.read(&finder);
        }
        let mut fits: Vec<_> = Vec::new();
        if let Some(names) = self.names.as_ref().filter(|_| !words.is_empty()) {
            fits = names.all().iter().filter_map(|named| Some((fit(named, &words)?, named))).collect();
            fits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.title.cmp(&b.1.title)));
        }
        let (status, say) = match &self.problem {
            // The other sources can still be right that there is nothing.
            Some(why) => (DeliveryStatus::StaleIndex, format!("The notes could not be searched: {why}")),
            None if self.reading.is_some() => (DeliveryStatus::Partial, "Reading the names of the notes.".to_owned()),
            None => (DeliveryStatus::Complete, "No note has this name.".to_owned()),
        };
        let item = |named: &Named| Item { key: named.id.clone(), row: row(named, &words) };
        Found { items: fits.into_iter().take(MOST).map(|(_, named)| item(named)).collect(), category: ResultCategory::Notes, status, say }
    }

    fn changed(&mut self, _list: &str) -> bool {
        let Some(reading) = &self.reading else { return false };
        match reading.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => self.problem = Some("reading them stopped.".to_owned()),
            Ok(Ok(names)) => (self.names, self.problem) = (Some(names), None),
            Ok(Err(why)) => self.problem = Some(why),
        }
        self.reading = None;
        true
    }

    fn pick(&mut self, key: &str, _query: Query<'_>, _by: Actor, goals: &mut Vec<Goal>) -> Result<(), String> {
        goals.push(Goal::Record { kind: "note".to_owned(), id: key.to_owned() });
        Ok(())
    }
}
