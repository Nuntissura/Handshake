//! Where the embeds of a note come from: files and other notes of the workspace.

use std::sync::Arc;

use handshake_asset_resolver::EmbedError;
use handshake_backend_embeds::EmbedBackend;
use handshake_backend_loom::LoomBackend;
use handshake_note_client::NoteClient;
use handshake_note_media::Media;
use handshake_note_interface::{AllNotes, NoteError, NoteId, Notes};
use handshake_note_links::{Named, Names};
use handshake_note_pane::embed_loading::{Answer, EmbedNotes, NoteEmbeds};
use handshake_shell_backend::Backend;
use handshake_shell_part::PartWaker;
use tokio::runtime::Handle;

use crate::media::MediaFiles;

/// Other notes, as one note names them.
struct FromNote {
    client: NoteClient,
    note: NoteId,
}

impl EmbedNotes for FromNote {
    fn text<'a>(&'a self, name: &'a str) -> Answer<'a, String> {
        let (client, from, name) = (self.client.clone(), self.note.clone(), name.to_owned());
        Box::pin(async move {
            // The client waits for the backend, so this runs on a thread that may wait.
            let read = tokio::task::spawn_blocking(move || read(&client, &from, &name)).await;
            read.unwrap_or_else(|_| Err(NoteError::Unavailable("Reading the note failed.".to_owned()))).map_err(why)
        })
    }
}

fn read(client: &NoteClient, from: &NoteId, name: &str) -> Result<String, NoteError> {
    let named = client.list()?.into_iter().map(|note| Named {
        id: note.id.0,
        folder: note.folder,
        title: note.title,
        ..Named::default()
    });
    let names = Names::new(named.collect());
    let (found, _) = names.find(name, &from.0).ok_or(NoteError::NotFound)?;
    let note = NoteId(found.id.clone());
    match client.history(&note, None, 1)?.first() {
        Some(last) => client.text_at(&note, last.number),
        None => Ok(String::new()),
    }
}

fn why(error: NoteError) -> EmbedError {
    match error {
        NoteError::NotFound => EmbedError::NotFound("there is no note with this name".to_owned()),
        NoteError::NotAllowed => EmbedError::Forbidden("this note is not yours to read".to_owned()),
        NoteError::Unavailable(why) => EmbedError::NetworkError(why),
    }
}

/// What the notes of a workspace embed, for one sign-in.
pub(crate) struct Embedded {
    workspace: String,
    client: NoteClient,
    files: Arc<MediaFiles>,
    runtime: Handle,
}

impl Embedded {
    pub fn new(workspace: &str, client: &NoteClient, backend: &Backend, media: &Media) -> Self {
        let files = EmbedBackend::new(LoomBackend::new(backend.address(), backend.account()));
        let files = Arc::new(MediaFiles::new(files, media.clone()));
        Self { workspace: workspace.to_owned(), client: client.clone(), files, runtime: backend.runtime().clone() }
    }

    /// For one view of this note.
    pub fn of(&self, note: &NoteId, waker: &PartWaker) -> NoteEmbeds {
        let notes = Arc::new(FromNote { client: self.client.clone(), note: note.clone() });
        let waker = waker.clone();
        let wake = Arc::new(move || waker.wake());
        NoteEmbeds::new(&self.workspace, self.files.clone(), notes, self.runtime.clone(), wake)
    }
}
