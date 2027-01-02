//! The notes that are open, and those on their way from the backend.

use std::sync::Arc;

use handshake_note_client::NoteClient;
use handshake_note_interface::{Actor as Who, AllNotes, NoteError, NoteId, NoteText, Notes, Saved};
use handshake_note_pane::{NotePane, TextDocument, View};
use handshake_shell_backend::{Backend, Running};
use handshake_shell_part::PartWaker;
use handshake_text_view_session::Language;

use crate::kept::{Kept, Telling, Told};

/// Whose notes these are.
struct Owner {
    account: String,
    workspace: String,
    /// Another sign-in of the same person is another session.
    session: String,
}

pub(crate) struct Opened {
    id: NoteId,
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
    pub fn split(&mut self, waker: &PartWaker) {
        self.beside = match self.beside {
            Some(_) => None,
            None => {
                let document = Arc::clone(self.pane.document());
                let name = format!("{}, reading view", self.title);
                Some(NotePane::new("notes.beside", &name, document, View::Reading, waker.clone()))
            }
        };
    }
}

/// The name of a note, and its text.
type Brought = Result<(String, Box<dyn NoteText>), String>;

#[derive(Default)]
pub(crate) struct Notebook {
    client: Option<(Owner, NoteClient)>,
    /// The person is signed in. When their sign-in ended, their notes are kept but not shown: what is not saved goes on
    /// its way when they come back.
    is_present: bool,
    coming: Vec<(NoteId, Running<Brought>)>,
    pub notes: Vec<Opened>,
    /// The number of the one that is shown.
    pub at: usize,
}

impl Notebook {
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
    pub fn follow(&mut self, backend: &Backend, workspace: Option<String>) {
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
                self.client = Some((owner, NoteClient::new(backend.address(), workspace, account, who, runtime)));
            }
        }
        self.is_present = true;
    }

    /// Opens this note, or brings it to the front. False: nobody is signed in.
    pub fn open(&mut self, id: NoteId, backend: &Backend) -> bool {
        if !self.is_present {
            return false;
        }
        if let Some(at) = self.notes.iter().position(|note| note.id == id) {
            self.at = at;
            return true;
        }
        self.coming.iter().any(|(coming, _)| *coming == id) || self.bring(id, backend)
    }

    fn bring(&mut self, id: NoteId, backend: &Backend) -> bool {
        let Some((owner, client)) = &self.client else { return false };
        let (client, who, note) = (client.clone(), Who::Person(owner.account.clone()), id.clone());
        let work = move || -> Brought {
            let all = client.list().map_err(why)?;
            let info = all.into_iter().find(|info| info.id == note).ok_or_else(|| why(NoteError::NotFound))?;
            Ok((info.title, client.open(&note, &who).map_err(why)?))
        };
        // The client waits for the backend, so this runs on a thread that may wait.
        let work = async move {
            let done = tokio::task::spawn_blocking(work).await;
            done.unwrap_or_else(|_| Err("Opening the note failed.".to_owned()))
        };
        self.coming.push((id, backend.run(work)));
        true
    }

    /// Takes over the notes that arrived. Gives why others did not come.
    pub fn take(&mut self, view: View, waker: &PartWaker) -> Vec<String> {
        let mut problems = Vec::new();
        let Some((owner, _)) = &self.client else { return problems };
        let me = Who::Person(owner.account.clone());
        let Self { coming, notes, at, .. } = self;
        coming.retain_mut(|(id, coming)| {
            let (title, mut note) = match coming.take() {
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
            let pane = NotePane::new("notes.text", &title, document, view, waker.clone());
            notes.push(Opened { id: id.clone(), title, pane, beside: None, telling });
            *at = notes.len() - 1;
            false
        });
        problems
    }

    /// Closes the one in front.
    pub fn close(&mut self) {
        if self.at < self.notes.len() {
            self.notes.remove(self.at);
            self.at = self.at.min(self.notes.len().saturating_sub(1));
        }
    }
}

fn why(error: NoteError) -> String {
    match error {
        NoteError::NotFound => "This note is not there any more.".to_owned(),
        NoteError::NotAllowed => "You may not open this note.".to_owned(),
        NoteError::Unavailable(why) => format!("The note could not be opened: {why}"),
    }
}

/// For the rules of typing; the colours of a note come from its own structure.
fn markdown() -> &'static Language {
    Language::all().iter().find(|language| language.id == "markdown").unwrap_or_else(|| Language::plain())
}
