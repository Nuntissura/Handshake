//! What is compared.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use handshake_code_documents::FileId;
use handshake_code_editor_text_encoding::Encoding;
use handshake_shell_part::PartWaker;
use handshake_text_pane::Options;

use crate::section::Choices;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    /// The text of an open file, also when it was never saved.
    Open(FileId),
    /// A file, with its unsaved text when it is open.
    File(PathBuf),
    /// What the file holds on disk, also while it is open.
    Saved(PathBuf),
    /// Text that does not change, such as an older version. It is empty for a file that was not there. The path decides
    /// the language.
    Text { name: String, path: Option<PathBuf>, text: String },
}

/// Two versions of one text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pair {
    /// Stands above it among others: for example the path in its folder.
    pub name: String,
    pub old: Content,
    pub new: Content,
}

/// One pair can be edited on its new side; of many, only the files that are open already.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparison {
    pub title: String,
    pub pairs: Vec<Pair>,
}

impl Comparison {
    pub fn of(title: String, old: Content, new: Content) -> Self {
        Self { pairs: vec![Pair { name: title.clone(), old, new }], title }
    }

    /// Two files.
    pub fn of_files(old: &Path, new: &Path) -> Self {
        let title = format!("{} \u{2194} {}", name_of(old), name_of(new));
        Self::of(title, Content::File(old.to_owned()), Content::File(new.to_owned()))
    }
}

pub(crate) fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy()).into_owned()
}

#[derive(Default)]
struct Asked {
    comparison: Option<Comparison>,
    look: Option<Options>,
    /// What the settings say, and whether the part has to take it over.
    choices: (Choices, bool),
    other: Encoding,
    waker: Option<PartWaker>,
}

/// Shows a comparison in the window. A clone is the same one.
#[derive(Clone, Default)]
pub struct Comparisons(Arc<Mutex<Asked>>);

impl Comparisons {
    fn lock(&self) -> MutexGuard<'_, Asked> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn change(&self, change: impl FnOnce(&mut Asked)) {
        let mut asked = self.lock();
        change(&mut asked);
        let waker = asked.waker.clone();
        drop(asked);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Shows this instead of what was compared before. Text that was edited there stays in its open file.
    pub fn show(&self, comparison: Comparison) {
        self.change(|asked| asked.comparison = Some(comparison));
    }

    /// What the person chose about the look of text.
    pub fn set_look(&self, options: Options) {
        self.change(|asked| asked.look = Some(options));
    }

    /// How a comparison begins. What was switched in the view itself stays until the settings change.
    pub fn set_choices(&self, choices: Choices) {
        if self.lock().choices.0 != choices {
            self.change(|asked| asked.choices = (choices, true));
        }
    }

    pub(crate) fn take_choices(&self) -> Option<Choices> {
        let mut asked = self.lock();
        std::mem::take(&mut asked.choices.1).then_some(asked.choices.0)
    }

    /// The encoding of files and older versions that are not Unicode, as the person chose it.
    pub fn set_other_encoding(&self, other: Encoding) {
        self.lock().other = other;
    }

    pub(crate) fn other_encoding(&self) -> Encoding {
        self.lock().other
    }

    pub(crate) fn started(&self, waker: PartWaker) {
        self.lock().waker = Some(waker);
    }

    pub(crate) fn take(&self) -> Option<Comparison> {
        self.lock().comparison.take()
    }

    pub(crate) fn take_look(&self) -> Option<Options> {
        self.lock().look.take()
    }
}
