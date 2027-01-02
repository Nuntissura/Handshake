//! The notes that are open, and those on their way from the backend.

use std::ops::Range;
use std::sync::Arc;

use handshake_note_client::NoteClient;
use handshake_note_interface::{Actor as Who, AllNotes, Arrange, NoteError, NoteId, NoteText, Notes, Saved};
use handshake_note_media::Media;
use handshake_note_pane::{NotePane, TextDocument, View};
use handshake_shell_backend::{Backend, Running};
use handshake_shell_part::PartWaker;
use handshake_text_view_session::Language;

use crate::embedded::Embedded;
use crate::kept::{Kept, Telling, Told};
use crate::Links;

/// Whose notes these are.
pub(crate) struct Owner {
    pub account: String,
    pub workspace: String,
    /// Another sign-in of the same person is another session.
    pub session: String,
}

pub(crate) struct Opened {
    pub id: NoteId,
    pub title: String,
    pub pane: NotePane,
    /// The reading view beside it.
    pub beside: Option<NotePane>,
    telling: Telling,
}

impl Opened {
    pub fn told(&self) -> Told {
        self.telling.told()
    }

    pub fn is_saved(&self) -> bool {
        self.told().saved == Saved::Yes
    }

    /// Opens or closes the reading view beside it.
    fn split(&mut self, waker: &PartWaker, links: Option<&dyn Links>, embedded: Option<&Embedded>) {
        self.beside = match self.beside {
            Some(_) => None,
            None => {
                let document = Arc::clone(self.pane.document());
                let name = format!("{}, reading view", self.title);
                let mut beside = NotePane::new("notes.beside", &name, document, View::Reading, waker.clone());
                if let Some(embedded) = embedded {
                    beside.set_embeds(embedded.of(&self.id, waker));
                }
                if let Some(links) = links {
                    beside.set_assist(links.assist(&self.id));
                }
                Some(beside)
            }
        };
    }
}

/// A note, its name and its text.
type Brought = Result<(NoteId, String, Box<dyn NoteText>), String>;

struct Coming {
    /// `None`: the backend still makes it.
    id: Option<NoteId>,
    /// What is selected in it when it is there.
    place: Option<Range<usize>>,
    brought: Running<Brought>,
}

fn open_note(client: &NoteClient, who: &Who, note: NoteId) -> Brought {
    let all = client.list().map_err(why)?;
    let info = all.into_iter().find(|info| info.id == note).ok_or_else(|| why(NoteError::NotFound))?;
    let text = client.open(&note, who).map_err(why)?;
    Ok((note, info.title, text))
}

#[derive(Default)]
pub(crate) struct Notebook {
    client: Option<(Owner, NoteClient)>,
    embedded: Option<Embedded>,
    media: Media,
    /// The person is signed in. When their sign-in ended, their notes are kept but not shown: what is not saved goes on
    /// its way when they come back.
    is_present: bool,
    coming: Vec<Coming>,
    pub notes: Vec<Opened>,
    /// The number of the one that is shown.
    pub at: usize,
}

impl Notebook {
    pub fn new(media: Media) -> Self {
        Self { media, ..Self::default() }
    }

    pub fn is_ready(&self) -> bool {
        self.is_present
    }

    pub fn is_opening(&self) -> bool {
        !self.coming.is_empty()
    }

    pub fn front(&self) -> Option<&Opened> {
        self.notes.get(self.at).filter(|_| self.is_present)
    }

    pub fn front_mut(&mut self) -> Option<&mut Opened> {
        self.notes.get_mut(self.at).filter(|_| self.is_present)
    }

    /// Follows who is signed in and which workspace is open. Nothing of another person stays.
    pub fn follow(&mut self, backend: &Backend, workspace: Option<String>, waker: &PartWaker) {
        let account = backend.account().filter(|account| account.is_active());
        let (Some(account), Some(workspace)) = (account, workspace) else {
            self.is_present = false;
            return;
        };
        let is_same = |owner: &Owner| owner.account == account.account_id && owner.workspace == workspace;
        match &mut self.client {
            Some((owner, client)) if is_same(owner) => {
                if owner.session != account.session_id {
                    owner.session.clone_from(&account.session_id);
                    client.signed_in(account);
                    let embedded = Embedded::new(&workspace, client, backend, &self.media);
                    for note in &mut self.notes {
                        for pane in [Some(&mut note.pane), note.beside.as_mut()].into_iter().flatten() {
                            pane.set_embeds(embedded.of(&note.id, waker));
                        }
                    }
                    self.embedded = Some(embedded);
                }
            }
            _ => {
                self.notes.clear();
                self.coming.clear();
                self.at = 0;
                let who = Who::Person(account.account_id.clone());
                let owner = Owner {
                    account: account.account_id.clone(),
                    workspace: workspace.clone(),
                    session: account.session_id.clone(),
                };
                let runtime = backend.runtime().clone();
                let client = NoteClient::new(backend.address(), workspace.clone(), account, who, runtime);
                self.embedded = Some(Embedded::new(&workspace, &client, backend, &self.media));
                self.client = Some((owner, client));
            }
        }
        self.is_present = true;
    }

    /// Opens this note, or brings it to the front, and selects the place in it. False: nobody is signed in.
    pub fn open(&mut self, id: NoteId, place: Option<Range<usize>>, backend: &Backend) -> bool {
        if !self.is_present {
            return false;
        }
        if let Some(at) = self.notes.iter().position(|note| note.id == id) {
            self.at = at;
            if let Some(place) = place {
                self.notes[at].pane.select(place);
            }
            return true;
        }
        if let Some(coming) = self.coming.iter_mut().find(|coming| coming.id.as_ref() == Some(&id)) {
            coming.place = place.or(coming.place.take());
            return true;
        }
        self.bring(id, place, backend)
    }

    fn bring(&mut self, id: NoteId, place: Option<Range<usize>>, backend: &Backend) -> bool {
        let Some((owner, client)) = &self.client else { return false };
        let (client, who, note) = (client.clone(), Who::Person(owner.account.clone()), id.clone());
        let work = move || open_note(&client, &who, note);
        self.expect(Some(id), place, backend, work);
        true
    }

    /// Makes an empty note beside the one in front, and opens it. False: nobody is signed in.
    pub fn make(&mut self, backend: &Backend) -> bool {
        let Some((owner, client)) = self.client.as_ref().filter(|_| self.is_present) else { return false };
        let (client, who) = (client.clone(), Who::Person(owner.account.clone()));
        let beside = self.front().map(|note| note.id.clone());
        let work = move || {
            let all = client.list().map_err(why)?;
            let folder = beside.and_then(|note| all.iter().find(|info| info.id == note).map(|info| info.folder.clone()));
            let folder = folder.unwrap_or_default();
            let is_taken = |title: &str| {
                all.iter().any(|info| info.folder == folder && info.title.to_lowercase() == title.to_lowercase())
            };
            let numbered = (1..).map(|number| format!("Untitled {number}"));
            let title = std::iter::once("Untitled".to_owned()).chain(numbered).find(|title| !is_taken(title));
            let new = Arrange::New { folder, title: title.unwrap_or_default(), text: String::new() };
            let made = client.arrange(&new).map_err(why)?.made.pop().ok_or("The backend made no note.")?;
            open_note(&client, &who, made)
        };
        self.expect(None, None, backend, work);
        true
    }

    fn expect(
        &mut self,
        id: Option<NoteId>,
        place: Option<Range<usize>>,
        backend: &Backend,
        work: impl FnOnce() -> Brought + Send + 'static,
    ) {
        // The client waits for the backend, so this runs on a thread that may wait.
        let work = async move {
            let done = tokio::task::spawn_blocking(work).await;
            done.unwrap_or_else(|_| Err("Opening the note failed.".to_owned()))
        };
        self.coming.push(Coming { id, place, brought: backend.run(work) });
    }

    /// Takes over the notes that arrived. Gives why others did not come.
    pub fn take(&mut self, view: View, links: Option<&dyn Links>, waker: &PartWaker) -> Vec<String> {
        let mut problems = Vec::new();
        let Some((owner, _)) = &self.client else { return problems };
        let me = Who::Person(owner.account.clone());
        let Self { coming, notes, at, embedded, .. } = self;
        coming.retain_mut(|coming| {
            let (id, title, mut note) = match coming.brought.take() {
                None => return true,
                Some(Ok(brought)) => brought,
                Some(Err(why)) => {
                    problems.push(why);
                    return false;
                }
            };
            let wake = waker.clone();
            note.on_news(Box::new(move || wake.wake()));
            let text = note.text().to_owned();
            let (kept, telling) = Kept::new(note, me.clone());
            let document = TextDocument::kept_by(Box::new(kept), &text, markdown());
            let mut pane = NotePane::new("notes.text", &title, document, view, waker.clone());
            if let Some(embedded) = embedded {
                pane.set_embeds(embedded.of(&id, waker));
            }
            if let Some(links) = links {
                pane.set_assist(links.assist(&id));
            }
            if let Some(place) = coming.place.take() {
                pane.select(place);
            }
            notes.push(Opened { id, title, pane, beside: None, telling });
            *at = notes.len() - 1;
            false
        });
        problems
    }

    /// Opens or closes the reading view beside the one in front.
    pub fn split(&mut self, waker: &PartWaker, links: Option<&dyn Links>) {
        if let Some(note) = self.notes.get_mut(self.at) {
            note.split(waker, links, self.embedded.as_ref());
        }
    }

    /// Closes the one in front.
    pub fn close(&mut self) {
        if self.at < self.notes.len() {
            self.notes.remove(self.at);
            self.at = self.at.min(self.notes.len().saturating_sub(1));
        }
    }
}

pub(crate) fn why(error: NoteError) -> String {
    match error {
        NoteError::NotFound => "This note is not there any more.".to_owned(),
        NoteError::NotAllowed => "You may not open this note.".to_owned(),
        NoteError::Unavailable(why) => format!("The note could not be opened: {why}"),
    }
}

/// For the rules of typing; the colours of a note come from its own structure.
pub(crate) fn markdown() -> &'static Language {
    Language::all().iter().find(|language| language.id == "markdown").unwrap_or_else(|| Language::plain())
}
