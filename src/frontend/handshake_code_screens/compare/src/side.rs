//! One of the two texts of a pair, and its view.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use handshake_code_documents::{FileId, OpenFiles, State, TextDocument};
use handshake_text_pane::{Options, TextPane};
use kumihimo_ui::geom::Rect;

use crate::contents::{name_of, Content};

pub(crate) struct Side {
    /// Of the field for assistive tools.
    id: String,
    pub name: String,
    content: Content,
    /// The open file whose text this is.
    pub file: Option<FileId>,
    is_new: bool,
    pub document: Option<Arc<TextDocument>>,
    /// How many documents it had: each counts its revisions from 0.
    pub documents: u64,
    pub pane: Option<TextPane>,
    pub error: Option<String>,
    /// Where it was drawn last; `None` when it is out of sight.
    pub place: Option<Rect>,
    /// The revision of the open file when it was last the same as on disk.
    clean: Option<u64>,
}

impl Side {
    /// `opens`: a file is opened, so that its text can be changed here; otherwise only when it is open already. The old
    /// side is never changed here.
    pub fn new(id: String, content: Content, is_new: bool, opens: bool, files: &OpenFiles) -> Self {
        let open = |path: &Path| files.files().into_iter().find(|file| file.path.as_deref() == Some(path)).map(|file| file.id);
        let (name, file) = match &content {
            Content::Open(id) => (files.file(*id).map(|file| file.name).unwrap_or_default(), Some(*id)),
            Content::File(path) => (name_of(path), if opens { Some(files.read_in(path)) } else { open(path) }),
            Content::Saved(path) => (format!("{} (saved)", name_of(path)), None),
            Content::Text { name, .. } => (name.clone(), None),
        };
        Self { id, name, content, file, is_new, document: None, documents: 0, pane: None, error: None, place: None, clean: None }
    }

    /// The file that has to be read from disk.
    pub fn to_read(&self) -> Option<PathBuf> {
        match &self.content {
            Content::File(path) | Content::Saved(path) if self.file.is_none() => Some(path.clone()),
            _ => None,
        }
    }

    /// The path, when this is what a file holds on disk and the open file was saved or read since it was read here.
    pub fn saved_again(&mut self, files: &OpenFiles) -> Option<PathBuf> {
        let Content::Saved(path) = &self.content else { return None };
        // Before the first text is there, that is still on its way.
        self.document.as_ref()?;
        let open = files.files().into_iter().find(|file| file.path.as_ref() == Some(path))?;
        let clean = (!open.unsaved && !open.saving).then(|| files.text(open.id).map(|text| text.revision())).flatten();
        let is_new = clean.is_some() && clean != self.clean;
        self.clean = clean;
        is_new.then(|| path.clone())
    }

    pub fn path(&self) -> Option<&Path> {
        match &self.content {
            Content::File(path) | Content::Saved(path) => Some(path),
            Content::Text { path, .. } => path.as_deref(),
            Content::Open(_) => None,
        }
    }

    pub fn was_read(&mut self, text: Result<String, String>, look: &Options) {
        match text {
            Ok(text) => {
                self.error = None;
                self.set_document(TextDocument::new(&text, self.path()), look);
            }
            Err(why) => self.error = Some(why),
        }
    }

    /// Takes the text as it is now.
    pub fn update(&mut self, files: &OpenFiles, look: &Options) {
        if let (Content::Text { text, path, .. }, None) = (&self.content, &self.document) {
            return self.set_document(TextDocument::new(text, path.as_deref()), look);
        }
        let Some(id) = self.file else { return };
        let Some(file) = files.file(id) else {
            // It was closed in the editor. Its last text stays, but nothing saves it any more.
            self.file = None;
            if let Some(pane) = &mut self.pane {
                pane.view().set_read_only(true);
            }
            return;
        };
        let text = files.text(id);
        self.error = match file.state {
            State::NotRead(why) => Some(why),
            State::Ready(_) if text.is_none() => Some("It is not a text file.".to_owned()),
            _ => file.problem.map(|why| format!("Not saved: {why}")),
        };
        if let Some(text) = text {
            self.set_document(text, look);
        }
    }

    fn set_document(&mut self, document: Arc<TextDocument>, look: &Options) {
        if self.document.as_ref().is_some_and(|own| Arc::ptr_eq(own, &document)) {
            return;
        }
        let mut pane = TextPane::new(&self.id, &self.name, Arc::clone(&document));
        pane.set_options(look);
        pane.set_bar(false);
        pane.view().set_read_only(!self.is_new || self.file.is_none());
        // Lines are only hidden on both sides together, so none are looked for here.
        pane.view().set_folds(Vec::new());
        self.pane = Some(pane);
        self.document = Some(document);
        self.documents += 1;
    }
}
