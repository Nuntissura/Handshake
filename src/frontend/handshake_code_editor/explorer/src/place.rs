//! Opened folders that are not on the disk, such as the notes of a workspace.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use handshake_app_state_code_folder::{self as code_folder, Source};

use crate::{Done, Work};

/// One name in a folder of a [`Place`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
}

/// Stands in the tree beside the folders on disk. Its paths begin with the root that it was added under, which is no
/// path on a disk. Everything but [`name`](Self::name), [`new_file`](Self::new_file), [`record`](Self::record),
/// [`path_of`](Self::path_of), [`takes_files`](Self::takes_files) and [`on_disk`](Self::on_disk) is called on a thread of its own and may wait.
pub trait Place: Send + Sync {
    /// Shown for the root.
    fn name(&self) -> String;

    /// The name that a new file begins with.
    fn new_file(&self) -> &'static str;

    /// What is in a folder, in the order to show. Folders are shown before files all the same.
    fn list(&self, dir: &Path) -> Result<Vec<Entry>, String>;

    /// Every file, for the filter: whole paths.
    fn names(&self) -> Result<Vec<PathBuf>, String>;

    /// Carries out what the person did. Every path in it is of this place, but for the files that
    /// are copied from the disk.
    fn work(&self, work: Work) -> Done;

    /// What the person is asked before this is done. `Ok(None)` proceeds without a question. `Err` prevents the work.
    fn question(&self, _work: &Work) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Whether files of the disk can be copied into it, as a [`Work::Copy`].
    fn takes_files(&self) -> bool {
        false
    }

    /// Where this file is on the disk, when it is there. This does not wait.
    fn on_disk(&self, _path: &Path) -> Option<PathBuf> {
        None
    }

    /// The record that stands for the list of what uses this file, for a place that knows that. This does not wait.
    fn uses(&self, _path: &Path) -> Option<(String, String)> {
        None
    }

    /// Takes back work whose [`Done`] had [`Back::InPlace`](crate::Back::InPlace) with this action.
    fn take_back(&self, action: &str) -> Done;

    /// Another number than before: the lists are read again.
    fn revision(&self) -> u64;

    /// What a file is for the rest of the app: its kind and its id.
    fn record(&self, path: &Path) -> Option<(String, String)>;

    /// The file that is this record.
    fn path_of(&self, kind: &str, id: &str) -> Option<PathBuf>;
}

/// A place as the tree reads it.
pub(crate) struct Read(pub Arc<dyn Place>);

impl Source for Read {
    fn list(&self, dir: &Path) -> Result<Vec<code_folder::Entry>, String> {
        let entry = |entry: Entry| {
            let path = dir.join(&entry.name);
            code_folder::Entry { name: entry.name, path, is_dir: entry.is_dir, is_link: false }
        };
        Ok(self.0.list(dir)?.into_iter().map(entry).collect())
    }

    fn stamp(&self, _dir: &Path) -> Option<u128> {
        Some(self.0.revision().into())
    }
}

/// The paths that work is about.
pub(crate) fn paths(work: &Work) -> Vec<&Path> {
    match work {
        Work::NewFile { dir, .. } | Work::NewFolder { dir, .. } => vec![dir],
        Work::Rename { path, .. } => vec![path],
        Work::Copy { from, into } | Work::Move { from, into } => from.iter().chain([into]).map(PathBuf::as_path).collect(),
        Work::Delete { paths } => paths.iter().map(PathBuf::as_path).collect(),
    }
}
