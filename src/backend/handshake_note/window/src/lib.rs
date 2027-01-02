//! A note as one window has it. Typing changes the text at once and waits for nothing. Behind it:
//! - the keeper (a thread) has the document of this window, makes updates of what was typed and takes those of others;
//! - the sender (a thread) brings the updates to the backend, in order, and again after a broken connection;
//! - the listener (a thread) waits at the backend for what others do.

mod keeper;
mod line;

use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex, PoisonError};

use handshake_note_interface::{Actor, By, Edit, Incoming, NoteId, NoteText, Refused, Saved};
use handshake_note_sync::place::{self, Piece};
use handshake_note_sync::wire::{self, News, Open, Opened, Send as Requests, Sent, Wait};
use handshake_note_sync::{Document, SharedText};

use keeper::{Local, ToKeeper};

/// The connection to the backend for one login. Its functions may take their time; no window thread calls them.
pub trait Link: Send + Sync + 'static {
    fn open(&self, note: &NoteId, open: &Open) -> Result<Opened, Broken>;
    fn send(&self, note: &NoteId, window: u64, requests: &Requests) -> Result<Sent, Broken>;
    /// Answers as soon as there is news, and otherwise after a while with none.
    fn wait(&self, note: &NoteId, window: u64, wait: &Wait) -> Result<News, Broken>;
    fn close(&self, note: &NoteId, window: u64);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Broken {
    /// The backend does not know this window any more; it has to open again.
    Gone,
    /// Trying again helps.
    Away(String),
    /// Trying again does not help.
    Refused(String),
}

type Wake = Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>;

/// What the threads say to the window.
enum Said {
    Remote { number: u64, pieces: Vec<Piece>, taken: u64, by: Option<By> },
    Saved(u64),
    Trouble(Option<String>),
}

#[derive(Clone)]
struct ToWindow {
    news: mpsc::Sender<Said>,
    wake: Wake,
}

impl ToWindow {
    fn say(&self, news: Said) {
        // A closed window does not listen any more; what it typed is still sent.
        let _ = self.news.send(news);
        if let Some(wake) = &*self.wake.lock().unwrap_or_else(PoisonError::into_inner) {
            wake();
        }
    }
}

pub struct NoteWindow {
    id: NoteId,
    who: Actor,
    may_write: bool,
    text: String,
    revision: u64,
    /// The last own action, and the last one that is safe.
    made: u64,
    saved: u64,
    trouble: Option<String>,
    /// The last change of others that is in the text.
    seen: u64,
    /// Own changes that the keeper has not taken yet.
    under_way: VecDeque<(u64, Vec<Piece>)>,
    incoming: Vec<Incoming>,
    keeper: mpsc::Sender<ToKeeper>,
    news: mpsc::Receiver<Said>,
    wake: Wake,
}

/// Opens a note at the backend. Takes a moment, so not on the thread of a window.
pub fn open(link: Arc<dyn Link>, id: &NoteId, who: &Actor) -> Result<NoteWindow, Broken> {
    let opened = link.open(id, &Open { again: None })?;
    let document = Document::load(&opened.state.0, opened.window).map_err(|fault| Broken::Refused(fault.0))?;
    let text = document.text();
    let (to_keeper, for_keeper) = mpsc::channel();
    let (to_window, news) = mpsc::channel();
    let wake = Wake::default();
    let to_window = ToWindow { news: to_window, wake: wake.clone() };
    let requests = line::start(link, id.clone(), opened.window, to_keeper.clone(), to_window.clone());
    std::thread::spawn(move || keeper::run(document, for_keeper, requests, to_window));
    Ok(NoteWindow {
        id: id.clone(),
        who: who.clone(),
        may_write: opened.may_write,
        text,
        revision: 0,
        made: 0,
        saved: 0,
        trouble: None,
        seen: 0,
        under_way: VecDeque::new(),
        incoming: Vec::new(),
        keeper: to_keeper,
        news,
        wake,
    })
}

impl NoteWindow {
    fn read_news(&mut self) {
        while let Ok(news) = self.news.try_recv() {
            match news {
                Said::Saved(number) => self.saved = self.saved.max(number),
                Said::Trouble(trouble) => self.trouble = trouble,
                Said::Remote { number, mut pieces, taken, by } => {
                    self.seen = number;
                    while self.under_way.front().is_some_and(|own| own.0 <= taken) {
                        self.under_way.pop_front();
                    }
                    for (_, own) in &mut self.under_way {
                        (*own, pieces) = place::both(own, &pieces);
                    }
                    if pieces.is_empty() {
                        continue;
                    }
                    place::apply(&mut self.text, &pieces);
                    self.revision += 1;
                    self.incoming.push(Incoming { changes: place::changes(&pieces), by });
                }
            }
        }
    }

    fn step(&mut self, who: &Actor, step: fn(u64, Actor) -> ToKeeper) {
        if self.may_write && wire::may_say(&self.who, &By { author: who.clone(), accepted_by: None }) {
            self.made += 1;
            let _ = self.keeper.send(step(self.made, who.clone()));
        }
    }
}

impl NoteText for NoteWindow {
    fn id(&self) -> &NoteId {
        &self.id
    }

    fn text(&self) -> &str {
        &self.text
    }

    fn revision(&self) -> u64 {
        self.revision
    }

    fn change(&mut self, edit: Edit) -> Result<(), Refused> {
        if !self.may_write {
            return Err(Refused::ReadOnly);
        }
        if !wire::may_say(&self.who, &edit.by) {
            return Err(Refused::Actor);
        }
        let mut done = Vec::new();
        for change in &edit.changes {
            if self.text.get(change.range.clone()).is_none() {
                // Nothing of a refused edit stays.
                place::apply(&mut self.text, &place::inverse(&done));
                return Err(Refused::Place);
            }
            done.extend(place::splice(&mut self.text, &place::pieces(std::slice::from_ref(change))));
        }
        if done.is_empty() {
            return Ok(());
        }
        self.revision += 1;
        self.made += 1;
        let pieces = place::pieces(&edit.changes);
        self.under_way.push_back((self.made, pieces.clone()));
        let Edit { by, what, continues, .. } = edit;
        let local = Local { number: self.made, pieces, seen: self.seen, by, what, continues };
        let _ = self.keeper.send(ToKeeper::Local(local));
        Ok(())
    }

    fn undo(&mut self) {
        self.undo_as(&self.who.clone());
    }

    fn redo(&mut self) {
        self.redo_as(&self.who.clone());
    }

    fn undo_as(&mut self, who: &Actor) {
        self.step(who, ToKeeper::Undo);
    }

    fn redo_as(&mut self, who: &Actor) {
        self.step(who, ToKeeper::Redo);
    }

    fn take_incoming(&mut self) -> Vec<Incoming> {
        self.read_news();
        std::mem::take(&mut self.incoming)
    }

    fn saved(&self) -> Saved {
        match &self.trouble {
            // Without a connection too, everything that was typed is safe then.
            _ if self.saved >= self.made => Saved::Yes,
            Some(reason) => Saved::Failed(reason.clone()),
            None => Saved::Waiting((self.made - self.saved) as usize),
        }
    }

    fn on_news(&mut self, wake: Box<dyn Fn() + Send + Sync>) {
        *self.wake.lock().unwrap_or_else(PoisonError::into_inner) = Some(wake);
    }
}

impl Drop for NoteWindow {
    fn drop(&mut self) {
        let _ = self.keeper.send(ToKeeper::Stop);
    }
}
