//! An edit that a language server proposes: changes in the text of files, and files that it creates, renames or deletes.
//!
//! - [`plan`] turns it into [`Step`]s for the person to look at, and changes nothing. Each step reads as one sentence,
//!   and a change of text has the text before and after.
//! - [`Plan::apply`] does it after the yes of the person. When something has changed since, it does nothing. When a step
//!   fails, it takes the earlier ones back. Call it away from the thread of the window.
//! - Only files in the trusted folder are touched, and nothing of Git's own. What it deletes or replaces goes to the
//!   Recycle Bin. The text of an open document is not written: the editor gets it in [`Applied`], as one step to undo.

mod apply;
mod place;
mod plan;

use std::path::{Path, PathBuf};

pub use apply::{Applied, Failure, OpenText};
pub use plan::{plan, Plan};

/// A document that is open in the editor.
#[derive(Debug, Clone, Copy)]
pub struct OpenDocument<'a> {
    pub path: &'a Path,
    pub text: &'a str,
    /// It has changes that are not in the file yet.
    pub unsaved: bool,
}

/// One step. The paths are those at that moment: after a rename a file has its new one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Text { path: PathBuf, before: String, after: String, places: usize },
    Create { path: PathBuf },
    Rename { from: PathBuf, to: PathBuf },
    /// To the Recycle Bin. `files` is how many go with it when it is a folder.
    Delete { path: PathBuf, files: Option<usize> },
}

impl Step {
    /// For a person, with paths from the folder on.
    pub fn sentence(&self, folder: &Path) -> String {
        let short = |path: &Path| path.strip_prefix(folder).unwrap_or(path).display().to_string();
        match self {
            Self::Text { path, places: 1, .. } => format!("Change {} in 1 place", short(path)),
            Self::Text { path, places, .. } => format!("Change {} in {places} places", short(path)),
            Self::Create { path } => format!("Create {}", short(path)),
            Self::Rename { from, to } => format!("Rename {} to {}", short(from), short(to)),
            Self::Delete { path, files: None } => format!("Move {} to the Recycle Bin", short(path)),
            Self::Delete { path, files: Some(1) } => {
                format!("Move the folder {} with 1 file to the Recycle Bin", short(path))
            }
            Self::Delete { path, files: Some(files) } => {
                format!("Move the folder {} with {files} files to the Recycle Bin", short(path))
            }
        }
    }
}
