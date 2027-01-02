//! One open file: what the tab knows of it, and reading it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use document_state::Actor;
use handshake_code_editor_files::Hash;
use handshake_code_editor_text_encoding::{Encoding, SAMPLE};
use handshake_text_view_session::TextDocument;

use crate::form::{self, FileForm, ReadError};
use crate::is_same;
use crate::viewer::Viewer;

/// One open file, as long as it is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub(crate) u64);

impl FileId {
    /// For the ids of what is drawn for it.
    pub fn number(self) -> u64 {
        self.0
    }
}

/// What another program did to an open file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outside {
    /// It has other content than the tab, which has unsaved text. The person decides.
    Changed,
    /// It is gone. A save makes it again.
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Reading,
    /// It can be shown so.
    Ready(Viewer),
    NotRead(String),
}

/// An open file, as it is at this moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub id: FileId,
    /// `None` for text that was never saved.
    pub path: Option<PathBuf>,
    pub name: String,
    pub state: State,
    pub unsaved: bool,
    pub saving: bool,
    pub outside: Option<Outside>,
    /// Why the last save did not write.
    pub problem: Option<String>,
    /// `None` for a file that is not shown as text.
    pub form: Option<FileForm>,
    /// Goes up when the file was read again. A picture is then drawn anew.
    pub read: u64,
}

pub(crate) struct File {
    pub id: FileId,
    pub path: Option<PathBuf>,
    pub name: String,
    pub state: State,
    pub text: Option<Arc<TextDocument>>,
    pub form: Option<FileForm>,
    /// What the file on disk holds, as far as this tab knows. `None`: there is no file.
    pub hash: Option<Hash>,
    /// The number of the text that the file has; `None` when it has none of this tab.
    pub saved: Option<u64>,
    pub saved_form: Option<FileForm>,
    pub stamp: Stamp,
    pub outside: Option<Outside>,
    /// Content of the file that the person saw and left undecided.
    pub later: Option<Option<Hash>>,
    pub problem: Option<String>,
    pub read: u64,
    pub saving: bool,
    /// Who asked for it while the file was being saved.
    pub save_again: Option<Actor>,
    /// Where the person types: a save that comes by itself leaves the spaces in these lines.
    pub cursors: Vec<usize>,
    /// The text that was seen last and since when, for the delay.
    pub seen: (u64, Instant),
    pub was_unsaved: bool,
    /// The text that could not be saved. It is not tried again by itself until it changes.
    pub refused: Option<u64>,
    /// How many views beside the editor use it, while it has no tab. `None`: it has one.
    pub held: Option<usize>,
}

pub(crate) type Stamp = Option<(Option<std::time::SystemTime>, u64)>;

impl File {
    pub fn new(id: FileId, path: Option<PathBuf>, name: String) -> Self {
        Self {
            id,
            path,
            name,
            state: State::Reading,
            text: None,
            form: None,
            hash: None,
            saved: None,
            saved_form: None,
            stamp: None,
            outside: None,
            later: None,
            problem: None,
            read: 0,
            saving: false,
            save_again: None,
            cursors: Vec::new(),
            seen: (0, Instant::now()),
            was_unsaved: false,
            refused: None,
            held: None,
        }
    }

    pub fn is_unsaved(&self) -> bool {
        self.text.as_ref().is_some_and(|text| Some(text.version()) != self.saved || self.form != self.saved_form)
    }

    pub fn is_at(&self, path: &Path) -> bool {
        self.path.as_deref().is_some_and(|own| is_same(own, path))
    }

    pub fn info(&self) -> FileInfo {
        FileInfo {
            id: self.id,
            path: self.path.clone(),
            name: self.name.clone(),
            state: self.state.clone(),
            unsaved: self.is_unsaved(),
            saving: self.saving,
            outside: self.outside,
            problem: self.problem.clone(),
            form: self.form,
            read: self.read,
        }
    }
}

pub(crate) fn stamp(path: &Path) -> std::io::Result<Stamp> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some((meta.modified().ok(), meta.len()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

pub(crate) enum Found {
    Text { text: form::ReadText, viewer: Viewer },
    Other(Viewer),
}

pub(crate) fn read_file(path: &Path, chosen: Option<Encoding>, other: Encoding) -> Result<Found, String> {
    use std::io::Read;
    let words = |error: std::io::Error| error.to_string();
    if !std::fs::metadata(path).map_err(words)?.is_file() {
        return Err("This is not a file.".to_owned());
    }
    let mut start = Vec::new();
    std::fs::File::open(path).and_then(|file| file.take(SAMPLE as u64).read_to_end(&mut start)).map_err(words)?;
    let viewer = match Viewer::of(path, &start, other) {
        Viewer::Bytes if chosen.is_some() => Viewer::Text,
        viewer => viewer,
    };
    if !matches!(viewer, Viewer::Text | Viewer::Table) {
        return Ok(Found::Other(viewer));
    }
    match form::read(path, chosen, other) {
        Ok(text) => Ok(Found::Text { text, viewer }),
        Err(ReadError::NotText(_)) if chosen.is_none() => Ok(Found::Other(Viewer::Bytes)),
        Err(ReadError::NotText(why) | ReadError::NotRead(why)) => Err(why),
    }
}
