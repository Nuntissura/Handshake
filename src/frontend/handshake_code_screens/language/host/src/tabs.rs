//! The open files, as the language host needs them.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use handshake_app_state_language_host::{Document, Editor};
use handshake_code_documents::{Actor, FileInfo, OpenFiles, TextDocument};
use lsp_types::Url;

/// A file with a place on disk, shown as text.
pub(crate) struct Tab {
    /// For the language host.
    pub id: String,
    pub path: PathBuf,
    pub info: FileInfo,
    pub document: Arc<TextDocument>,
}

impl Tab {
    pub fn language(&self) -> &'static str {
        self.document.language().id
    }

    pub fn uri(&self) -> Option<String> {
        Url::from_file_path(&self.path).ok().map(|uri| uri.to_string())
    }
}

pub(crate) struct Tabs {
    pub all: Vec<Tab>,
    /// What an edit moved or deleted.
    pub moved: Vec<(PathBuf, Option<PathBuf>)>,
    /// Who agreed to the edit that changes the texts.
    by: Actor,
}

impl Tabs {
    pub fn of(files: &OpenFiles, by: Actor) -> Self {
        let tab = |info: FileInfo| {
            let (path, document) = (info.path.clone()?, files.text(info.id)?);
            Some(Tab { id: info.id.number().to_string(), path, info, document })
        };
        Self { all: files.files().into_iter().filter_map(tab).collect(), moved: Vec::new(), by }
    }

    pub fn find(&self, id: &str) -> Option<&Tab> {
        self.all.iter().find(|tab| tab.id == id)
    }

    pub fn of_document(&self, document: &Arc<TextDocument>) -> Option<&Tab> {
        self.all.iter().find(|tab| Arc::ptr_eq(&tab.document, document))
    }
}

/// The part that differs, so that cursors and marks elsewhere keep their places.
fn difference(before: &str, after: &str) -> (Range<usize>, String) {
    let same = before.chars().zip(after.chars()).take_while(|(before, after)| before == after);
    let start: usize = same.map(|(letter, _)| letter.len_utf8()).sum();
    let same = before[start..].chars().rev().zip(after[start..].chars().rev()).take_while(|(one, other)| one == other);
    let end: usize = same.map(|(letter, _)| letter.len_utf8()).sum();
    (start..before.len() - end, after[start..after.len() - end].to_owned())
}

impl Editor for Tabs {
    fn documents(&self) -> Vec<Document> {
        let document = |tab: &Tab| Document {
            id: tab.id.clone(),
            language: tab.language().to_owned(),
            file: tab.path.display().to_string(),
            version: tab.document.revision(),
        };
        self.all.iter().map(document).collect()
    }

    fn uri(&self, id: &str) -> Option<String> {
        self.find(id)?.uri()
    }

    fn text(&self, id: &str) -> String {
        self.find(id).map(|tab| tab.document.text().0.to_string()).unwrap_or_default()
    }

    fn is_unsaved(&self, id: &str) -> bool {
        self.find(id).is_some_and(|tab| tab.info.unsaved || tab.document.is_unsaved())
    }

    fn put_text(&mut self, id: &str, before: &str, after: &str, label: &str) -> bool {
        let Some(tab) = self.find(id) else { return false };
        let (text, revision) = tab.document.text();
        text.to_string() == before
            && tab.document.change(self.by, label.to_owned(), revision, &[difference(before, after)]).is_ok()
    }

    fn moved(&mut self, from: &Path, to: Option<&Path>) {
        self.moved.push((from.to_owned(), to.map(Path::to_owned)));
    }
}
