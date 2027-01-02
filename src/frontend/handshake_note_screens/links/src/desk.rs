use std::cell::RefCell;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{mpsc, Arc};

use handshake_note_client::NoteClient;
use handshake_note_interface::{Actor, NoteError, NoteId};
use handshake_note_link_finding::Finder;
use handshake_note_link_typing::{Choices, Source};
use handshake_note_links::{find_heading, Heading, Spot};
use handshake_note_part::{InFront, Links, Media};
use handshake_shell_backend::Backend;
use handshake_shell_part::OpenTarget;

use crate::follow::Following;

/// What the window gives.
pub struct Given {
    pub backend: Rc<Backend>,
    /// The open workspace, when the backend confirmed it.
    pub workspace: Box<dyn Fn() -> Option<String>>,
    pub choices: Rc<dyn Fn() -> Choices>,
    pub in_front: InFront,
    /// Tells the person something that is about no place on a page.
    pub say: Box<dyn Fn(String)>,
    /// Asks for a frame, from any thread.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// The notes of one workspace for one person.
#[derive(Clone)]
pub(crate) struct Notes {
    pub client: NoteClient,
    pub finder: Arc<Finder>,
}

struct Owner {
    account: String,
    session: String,
    workspace: String,
}

/// What a link leads to; the error is for the person.
pub(crate) type Led = Result<OpenTarget, String>;

struct Inner {
    given: Given,
    media: Media,
    /// Gives the folder of Notes Media as the settings have it now.
    media_folder: RefCell<Option<Box<dyn Fn() -> Option<PathBuf>>>>,
    open: RefCell<Option<(Owner, Notes)>>,
    /// The headings of the note in the outline, for those that are dragged out of it.
    headings: RefCell<Option<(NoteId, Rc<Vec<Heading>>)>>,
    led: (mpsc::Sender<Led>, mpsc::Receiver<Led>),
}

/// The notes of the open workspace, for all that has to do with links. Clones share it.
#[derive(Clone)]
pub struct Desk(Rc<Inner>);

pub(crate) fn why(error: NoteError) -> String {
    match error {
        NoteError::NotFound => "The note is not there any more.".to_owned(),
        NoteError::NotAllowed => "You may not do this with the note.".to_owned(),
        NoteError::Unavailable(why) => why,
    }
}

/// The text of a heading, with as many of those above it as are needed to mean no other one.
fn names_of(all: &[Heading], index: usize) -> Vec<String> {
    let mut names = vec![all[index].text.clone()];
    let mut level = all[index].level;
    for above in all[..index].iter().rev() {
        if find_heading(all, &names).and_then(|found| found.last().copied()) == Some(index) {
            break;
        }
        if above.level < level {
            level = above.level;
            names.insert(0, above.text.clone());
        }
    }
    names
}

impl Desk {
    pub fn new(given: Given) -> Self {
        Self(Rc::new(Inner { given, media: Media::default(), media_folder: RefCell::default(), open: RefCell::default(), headings: RefCell::default(), led: mpsc::channel() }))
    }

    /// For the lists while typing, in any editor of a note.
    pub fn source(&self) -> Source {
        let desk = self.clone();
        Source {
            finder: Rc::new(move || desk.notes().map(|notes| notes.finder)),
            choices: Rc::clone(&self.0.given.choices),
            wake: Arc::clone(&self.0.given.wake),
        }
    }

    /// For the part with the notes.
    pub fn links(&self) -> Box<dyn Links> {
        Box::new(Following::new(self.clone()))
    }

    /// Where the settings say that Notes Media is.
    pub fn keeps_media_in(&self, folder: Box<dyn Fn() -> Option<PathBuf>>) {
        *self.0.media_folder.borrow_mut() = Some(folder);
        self.media();
    }

    /// Notes Media at the place that counts now, also for those who asked earlier.
    pub fn media(&self) -> Media {
        if let Some(folder) = &*self.0.media_folder.borrow() {
            self.0.media.set_folder(folder());
        }
        self.0.media.clone()
    }

    pub(crate) fn given(&self) -> &Given {
        &self.0.given
    }

    /// Nothing of another person or workspace stays. None: nobody is signed in, or no workspace is open.
    pub(crate) fn notes(&self) -> Option<Notes> {
        let Given { backend, workspace, .. } = &self.0.given;
        let account = backend.account().filter(|account| account.is_active());
        let mut open = self.0.open.borrow_mut();
        let (Some(account), Some(workspace)) = (account, workspace()) else {
            *open = None;
            return None;
        };
        if let Some((owner, notes)) = open.as_mut() {
            if owner.account == account.account_id && owner.workspace == workspace {
                if owner.session != account.session_id {
                    owner.session.clone_from(&account.session_id);
                    notes.client.signed_in(account);
                }
                return Some(notes.clone());
            }
        }
        let owner = Owner {
            account: account.account_id.clone(),
            session: account.session_id.clone(),
            workspace: workspace.clone(),
        };
        let who = Actor::Person(account.account_id.clone());
        let client = NoteClient::new(backend.address(), workspace, account, who, backend.runtime().clone());
        let notes = Notes { finder: Arc::new(Finder::new(Arc::new(client.clone()))), client };
        *open = Some((owner, notes.clone()));
        Some(notes)
    }

    pub(crate) fn set_headings(&self, headings: Option<(NoteId, Rc<Vec<Heading>>)>) {
        *self.0.headings.borrow_mut() = headings;
    }

    /// How a link names the heading of the outline at this place.
    pub(crate) fn heading_at(&self, note: &str, place: &Range<usize>) -> Option<Spot> {
        let headings = self.0.headings.borrow();
        let (_, all) = headings.as_ref().filter(|(own, _)| own.0 == note)?;
        let index = all.iter().position(|heading| heading.range == *place)?;
        Some(Spot::Heading(names_of(all, index)))
    }

    /// Does work that waits for the backend on a thread of its own, and asks for a frame when it is done.
    pub(crate) fn work<T: Send + 'static>(
        &self,
        to: &mpsc::Sender<T>,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<(), String> {
        let (to, wake) = (to.clone(), Arc::clone(&self.0.given.wake));
        let started = std::thread::Builder::new().name("note-links".to_owned()).spawn(move || {
            // Nobody waits any more when the window closed.
            if to.send(work()).is_ok() {
                wake();
            }
        });
        started.map(drop).map_err(|error| format!("Windows gave no thread: {error}"))
    }

    pub(crate) fn lead(&self, work: impl FnOnce() -> Led + Send + 'static) {
        if let Err(why) = self.work(&self.0.led.0, work) {
            (self.0.given.say)(why);
        }
    }

    /// What the links that were followed lead to.
    pub(crate) fn take_led(&self) -> Vec<OpenTarget> {
        let mut targets = Vec::new();
        for led in self.0.led.1.try_iter() {
            match led {
                Ok(target) => targets.push(target),
                Err(why) => (self.0.given.say)(why),
            }
        }
        targets
    }
}
