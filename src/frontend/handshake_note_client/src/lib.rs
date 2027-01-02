//! The notes of one workspace, at the person's own backend, for one sign-in. Every function but those of an open note
//! waits for the backend: call them on a thread that is neither that of a window nor one of the async runtime.

mod folder;
mod links;

use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use handshake_app_state_session::{context::ENDED, AuthenticatedContext};
use handshake_backend_connection::{shared_client, AuthenticatedRequest};
use handshake_note_interface::{
    Acted, Actor, AllNotes, Arrange, By, Deleted, Entry, NoteError, NoteId, NoteInfo, NoteText, Notes, Rebuilt, Tampered,
};
use handshake_note_sync::wire::{Made, Make, NewNote, News, Open, Opened, Page, Rename, Send as Requests, Sent, Wait};
use handshake_note_window::{Broken, Link};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::Serialize;

/// The backend answers a question for news after 25 seconds at the latest.
const SOON: Duration = Duration::from_secs(40);
/// For work on many notes.
const LONG: Duration = Duration::from_secs(30 * 60);

#[derive(Clone)]
pub struct NoteClient {
    address: String,
    workspace: String,
    /// The same for all clones, so for every open note.
    account: Arc<RwLock<Arc<AuthenticatedContext>>>,
    who: Actor,
    runtime: tokio::runtime::Handle,
}

impl NoteClient {
    /// `who` is the person or model of the sign-in.
    pub fn new(
        address: impl Into<String>,
        workspace: impl Into<String>,
        account: Arc<AuthenticatedContext>,
        who: Actor,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let account = Arc::new(RwLock::new(account));
        NoteClient { address: address.into(), workspace: workspace.into(), account, who, runtime }
    }

    /// The same account signed in again: every open note goes on with it and sends what waits. Says whether it did; the
    /// sign-in of another account never takes over an open note.
    pub fn signed_in(&self, account: Arc<AuthenticatedContext>) -> bool {
        let mut current = self.account.write().unwrap_or_else(PoisonError::into_inner);
        let is_same = current.account_id == account.account_id && current.principal_id == account.principal_id;
        if is_same {
            *current = account;
        }
        is_same
    }

    fn me(&self) -> By {
        By { author: self.who.clone(), accepted_by: None }
    }

    fn ask<R: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
        patience: Duration,
    ) -> Result<R, Broken> {
        let account = self.account.read().unwrap_or_else(PoisonError::into_inner).clone();
        let address = format!("{}/workspaces/{}{path}", self.address, self.workspace);
        let mut request = shared_client().request(method, address).timeout(patience);
        if let Some(body) = body {
            request = request.json(body);
        }
        let request = AuthenticatedRequest::new(shared_client(), Some(account.clone()), request);
        let (told, answer) = std::sync::mpsc::sync_channel(1);
        self.runtime.spawn(async move {
            let asked = async {
                let answer = request.send().await?;
                let status = answer.status();
                Ok((status, answer.bytes().await.map_err(|error| error.to_string())?))
            };
            // Nobody waits any more when the window closed.
            let _ = told.send(asked.await);
        });
        // When the window closes, its runtime drops the request.
        let answer = answer.recv().unwrap_or_else(|_| Err("Handshake is closing.".to_owned()));
        let (status, body) = match answer {
            Ok(answer) => answer,
            // The person may sign in again; until then the text waits.
            Err(_) if !account.is_active() => return Err(Broken::Away(ENDED.to_owned())),
            Err(why) => return Err(Broken::Away(why)),
        };
        if status.is_success() {
            let body = if body.is_empty() { &b"null"[..] } else { &body };
            let odd = |error: serde_json::Error| Broken::Away(format!("The backend answered something else: {error}"));
            return serde_json::from_slice(body).map_err(odd);
        }
        let reason = serde_json::from_slice::<serde_json::Value>(&body).ok();
        let reason = reason.and_then(|body| Some(body["reason"].as_str()?.to_owned()));
        let reason = reason.unwrap_or_else(|| match status {
            // What is missing in a workspace is named with a reason; without one the backend has no such address.
            StatusCode::NOT_FOUND => "This version of Handshake cannot do this with notes yet.".to_owned(),
            _ => format!("The backend answered with {status}."),
        });
        Err(match status {
            StatusCode::GONE => Broken::Gone,
            // A sign-in that ends is refused before this side knows of it.
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => Broken::Away(reason),
            _ if status.is_server_error() => Broken::Away(reason),
            _ => Broken::Refused(reason),
        })
    }

    fn get<R: DeserializeOwned>(&self, path: &str) -> Result<R, NoteError> {
        self.ask(Method::GET, &format!("/notes{path}"), None::<&()>, LONG).map_err(error)
    }

    fn post<R: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<R, NoteError> {
        self.ask(Method::POST, &format!("/notes{path}"), Some(body), LONG).map_err(error)
    }

    fn window<R: DeserializeOwned>(
        &self,
        note: &NoteId,
        window: u64,
        what: &str,
        body: &impl Serialize,
    ) -> Result<R, Broken> {
        self.ask(Method::POST, &format!("/notes/{}/windows/{window}/{what}", note.0), Some(body), SOON)
    }

    fn make(&self, notes: Vec<NewNote>, by: &By, what: &str) -> Result<Made, NoteError> {
        self.post("", &Make { notes, by: by.clone(), what: what.to_owned() })
    }
}

fn error(broken: Broken) -> NoteError {
    match broken {
        Broken::Gone => NoteError::NotFound,
        Broken::Away(why) | Broken::Refused(why) => NoteError::Unavailable(why),
    }
}

impl Link for NoteClient {
    fn open(&self, note: &NoteId, open: &Open) -> Result<Opened, Broken> {
        self.ask(Method::POST, &format!("/notes/{}/windows", note.0), Some(open), SOON)
    }

    fn send(&self, note: &NoteId, window: u64, requests: &Requests) -> Result<Sent, Broken> {
        self.window(note, window, "send", requests)
    }

    fn wait(&self, note: &NoteId, window: u64, wait: &Wait) -> Result<News, Broken> {
        self.window(note, window, "wait", wait)
    }

    fn close(&self, note: &NoteId, window: u64) {
        // A window that is not closed here is forgotten by the backend after a while.
        let _: Result<(), Broken> = self.window(note, window, "close", &());
    }
}

impl Notes for NoteClient {
    fn open(&self, note: &NoteId, who: &Actor) -> Result<Box<dyn NoteText>, NoteError> {
        if *who != self.who {
            return Err(NoteError::NotAllowed);
        }
        let window = handshake_note_window::open(Arc::new(self.clone()), note, who).map_err(error)?;
        Ok(Box::new(window))
    }

    fn create(&self, title: &str, text: &str, by: &By) -> Result<NoteId, NoteError> {
        let note = NewNote { folder: String::new(), title: title.to_owned(), text: text.to_owned() };
        let Made { mut notes, left } = self.make(vec![note], by, "Made")?;
        notes
            .pop()
            .ok_or_else(|| NoteError::Unavailable(left.into_iter().next().map_or_else(String::new, |left| left.reason)))
    }

    fn history(&self, note: &NoteId, before: Option<u64>, limit: usize) -> Result<Vec<Entry>, NoteError> {
        self.post(&format!("/{}/history", note.0), &Page { before, limit })
    }

    fn text_at(&self, note: &NoteId, entry: u64) -> Result<String, NoteError> {
        self.get(&format!("/{}/text/{entry}", note.0))
    }

    fn check_history(&self, note: &NoteId) -> Result<Option<Tampered>, NoteError> {
        self.post(&format!("/{}/check", note.0), &())
    }
}

impl AllNotes for NoteClient {
    fn list(&self) -> Result<Vec<NoteInfo>, NoteError> {
        self.get("")
    }

    fn folders(&self) -> Result<Vec<String>, NoteError> {
        self.get("/folders")
    }

    fn arrange(&self, what: &Arrange) -> Result<Acted, NoteError> {
        self.post("/arrange", what)
    }

    fn deleted(&self) -> Result<Vec<Deleted>, NoteError> {
        self.get("/deleted")
    }

    fn revision(&self) -> Result<u64, NoteError> {
        self.get("/revision")
    }

    fn rename(&self, note: &NoteId, title: &str) -> Result<Acted, NoteError> {
        self.post(&format!("/{}/rename", note.0), &Rename { title: title.to_owned() })
    }

    fn take_back(&self, action: &str) -> Result<Acted, NoteError> {
        self.post(&format!("/actions/{action}/take-back"), &())
    }

    fn take_in(&self, from: &Path) -> Result<Acted, NoteError> {
        folder::take_in(self, from)
    }

    fn give_out(&self, to: &Path) -> Result<Acted, NoteError> {
        folder::give_out(self, to)
    }

    fn rebuild(&self) -> Result<Rebuilt, NoteError> {
        self.post("/rebuild", &())
    }
}
