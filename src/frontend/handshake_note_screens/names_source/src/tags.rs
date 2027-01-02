//! The tags of the notes, and the notes with a tag: `tag:name`, with more words behind it.

use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

use handshake_loom_search_query::wire::{Answer, Ask, Hit};
use handshake_note_link_finding::why;
use handshake_note_links::Tag;
use handshake_note_search::{ask, Asked};
use handshake_search_source::{Actor, DeliveryStatus, Found, Goal, Item, Look, Query, ResultCategory, Row, Source, Waker, Words};
use handshake_shell_backend::Backend;

use crate::Opened;

const TAGS: &str = "tags";
const TAGGED: &str = "tagged";
/// More than a person looks at.
const MOST: usize = 200;

type Read = Result<Vec<Tag>, String>;

pub struct Tags {
    opened: Opened,
    backend: Rc<Backend>,
    workspace: Box<dyn Fn() -> Option<String>>,
    waker: Option<Waker>,
    /// The workspace of `tags`.
    of: Option<String>,
    tags: Vec<Tag>,
    reading: Option<Receiver<Read>>,
    /// The tags were read since something was typed.
    is_read: bool,
    problem: Option<String>,
    /// What was asked for last, and what came.
    typed: String,
    asked: Option<Asked>,
    answer: Option<Result<Answer, String>>,
}

fn many(notes: usize) -> String {
    if notes == 1 { "   1 note".to_owned() } else { format!("   {notes} notes") }
}

fn tag_item(tag: &Tag) -> Item {
    let words = vec![Words::new(format!("#{}", tag.name), Look::Normal), Words::new(many(tag.notes), Look::Quiet)];
    Item { key: tag.name.clone(), row: Row { words, ..Row::default() } }
}

fn note_item(hit: &Hit) -> Item {
    let path = hit.path.strip_suffix(".md").unwrap_or(&hit.path);
    let (folder, title) = path.rsplit_once('/').map_or((String::new(), path), |(folder, title)| (format!("/{folder}"), title));
    let words = vec![Words::new(title, Look::Normal), Words::new(format!("   Notes{folder}"), Look::Quiet)];
    Item { key: hit.note.clone(), row: Row { words, ..Row::default() } }
}

impl Tags {
    pub fn new(opened: Opened, backend: Rc<Backend>, workspace: Box<dyn Fn() -> Option<String>>) -> Self {
        Self {
            opened,
            backend,
            workspace,
            waker: None,
            of: None,
            tags: Vec::new(),
            reading: None,
            is_read: false,
            problem: None,
            typed: String::new(),
            asked: None,
            answer: None,
        }
    }

    fn forget(&mut self) {
        (self.of, self.reading, self.is_read, self.problem) = (None, None, false, None);
        (self.asked, self.answer) = (None, None);
        self.tags.clear();
        self.typed.clear();
    }

    fn follow(&mut self) -> Option<String> {
        let now = (self.workspace)();
        if now != self.of {
            self.forget();
            self.of.clone_from(&now);
        }
        now
    }

    /// Reads the tags again, on a thread that may wait for the backend. The earlier ones serve until then.
    fn read(&mut self) {
        let (Some(waker), Some(finder)) = (self.waker.clone(), (self.opened)()) else { return };
        let (send, answer) = mpsc::channel();
        let started = std::thread::Builder::new().name("note-tags".to_owned()).spawn(move || {
            let notes = Arc::clone(finder.notes());
            // Who asked may have another workspace by now.
            if send.send(notes.tags().map_err(why)).is_ok() {
                waker();
            }
        });
        match started {
            Ok(_) => self.reading = Some(answer),
            Err(error) => self.problem = Some(format!("Windows gave no thread: {error}")),
        }
    }

    fn names(&mut self, typed: &str) -> Found {
        let wanted = typed.trim().trim_start_matches('#').to_lowercase();
        if wanted.is_empty() {
            self.is_read = false;
        } else if !self.is_read {
            self.is_read = true;
            self.read();
        }
        let fits = |tag: &&Tag| !wanted.is_empty() && tag.name.to_lowercase().contains(&wanted);
        let mut tags: Vec<_> = self.tags.iter().filter(fits).collect();
        tags.sort_by_key(|tag| !tag.name.to_lowercase().starts_with(&wanted));
        let (status, say) = match &self.problem {
            // The notes themselves say when nothing of them can be searched.
            Some(_) => (DeliveryStatus::StaleIndex, String::new()),
            None if self.reading.is_some() => (DeliveryStatus::Partial, "Reading the tags.".to_owned()),
            None => (DeliveryStatus::Complete, "No tag has this name.".to_owned()),
        };
        Found { items: tags.into_iter().take(MOST).map(tag_item).collect(), category: ResultCategory::Tags, status, say }
    }

    fn tagged(&mut self, typed: &str, workspace: Option<&str>) -> Found {
        let found = |items, status, say: &str| Found { items, category: ResultCategory::Notes, status, say: say.to_owned() };
        let Some(workspace) = workspace else {
            return found(Vec::new(), DeliveryStatus::Offline, "No workspace is open.");
        };
        if typed != self.typed {
            typed.clone_into(&mut self.typed);
            let wanted = typed.trim().trim_start_matches('#');
            let request = Ask { typed: format!("tag:#{wanted}"), notes: MOST, ..Ask::default() };
            self.answer = None;
            self.asked = (!wanted.is_empty()).then(|| ask(&self.backend, workspace, &request));
        }
        match &self.answer {
            _ if self.asked.is_some() => found(Vec::new(), DeliveryStatus::Pending, "Looking for notes with this tag."),
            None => found(Vec::new(), DeliveryStatus::Complete, "Type the name of a tag."),
            Some(Err(why)) => found(Vec::new(), DeliveryStatus::Failed, why),
            Some(Ok(answer)) => {
                let is_part = answer.loading || answer.cut_short;
                let status = if is_part { DeliveryStatus::Partial } else { DeliveryStatus::Complete };
                let say = if is_part { "The notes are still being read.." } else { "No note has this tag." };
                found(answer.hits.iter().map(note_item).collect(), status, say)
            }
        }
    }
}

impl Source for Tags {
    fn lists(&self) -> &[&'static str] {
        &[TAGS, TAGGED]
    }

    fn plain(&self) -> Option<&'static str> {
        Some(TAGS)
    }

    fn started(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn person_left(&mut self) {
        self.forget();
    }

    fn find(&mut self, query: Query<'_>) -> Found {
        let workspace = self.follow();
        match query.list {
            TAGGED => self.tagged(query.text, workspace.as_deref()),
            _ => self.names(query.text),
        }
    }

    fn changed(&mut self, list: &str) -> bool {
        if list == TAGGED {
            let Some(answer) = self.asked.as_mut().and_then(|asked| asked.take()) else { return false };
            if answer.as_ref().is_ok_and(|answer| answer.loading) {
                // The bar looks again at once, which asks again until all notes are read.
                self.typed.clear();
            }
            (self.asked, self.answer) = (None, Some(answer));
            return true;
        }
        let Some(reading) = &self.reading else { return false };
        match reading.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => self.problem = Some("reading them stopped.".to_owned()),
            Ok(Ok(tags)) => (self.tags, self.problem) = (tags, None),
            Ok(Err(why)) => self.problem = Some(why),
        }
        self.reading = None;
        true
    }

    /// A tag goes on with its notes, and a note opens.
    fn pick(&mut self, key: &str, query: Query<'_>, _by: Actor, goals: &mut Vec<Goal>) -> Result<(), String> {
        goals.push(match query.list {
            TAGGED => Goal::Record { kind: "note".to_owned(), id: key.to_owned() },
            _ => Goal::Type(format!("tag:{key} ")),
        });
        Ok(())
    }
}
