//! What another program did to the files of open documents.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::text::{disk_hash, read_text_file, Baseline, DiskText, Hash};

/// What is at the path of an open document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnDisk {
    Text(DiskText),
    /// A file that is not opened as text any more.
    Other { hash: Option<Hash>, why: String },
    Gone,
}

impl OnDisk {
    pub fn hash(&self) -> Option<Hash> {
        match self {
            OnDisk::Text(disk) => disk.form.hash,
            OnDisk::Other { hash, .. } => *hash,
            OnDisk::Gone => None,
        }
    }
}

/// Time and length of a file, to read it only after it was touched.
pub type Stamp = Option<(Option<SystemTime>, u64)>;

/// `None` when the file still has the stamp `seen`; otherwise its new stamp and content.
pub fn look(path: &Path, seen: Option<Stamp>) -> Option<(Stamp, OnDisk)> {
    let stamp = match std::fs::metadata(path) {
        Ok(meta) => Some((meta.modified().ok(), meta.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        // Not readable at this moment: look again later.
        Err(_) => return None,
    };
    if seen == Some(stamp) {
        return None;
    }
    let disk = if stamp.is_none() {
        OnDisk::Gone
    } else {
        match read_text_file(path) {
            Ok(text) => OnDisk::Text(text),
            Err(why) => OnDisk::Other { hash: disk_hash(path).ok()?, why },
        }
    };
    Some((stamp, disk))
}

/// An outside change that the person has to decide about.
pub struct Conflict {
    pub key: String,
    pub path: PathBuf,
    /// What the file holds now; `None` while it is read.
    pub theirs: Option<OnDisk>,
}

/// What the app does about a look at an open file.
#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    Nothing,
    /// The tab has no unsaved text: it takes the new content.
    Reload(DiskText),
    /// The person decides; a [`Conflict`] is open.
    Ask,
    /// The file of a tab without unsaved text is gone.
    Gone,
}

/// The outside changes of the open files.
#[derive(Default)]
pub struct Watch {
    pub stamps: HashMap<String, Stamp>,
    /// Content that the person already saw and left undecided.
    dismissed: HashMap<String, Option<Hash>>,
    pub conflicts: Vec<Conflict>,
}

impl Watch {
    pub fn forget(&mut self, key: &str) {
        self.stamps.remove(key);
        self.dismissed.remove(key);
        self.conflicts.retain(|conflict| conflict.key != key);
    }

    fn open(&mut self, key: &str, path: &Path, theirs: Option<OnDisk>) {
        match self.conflicts.iter_mut().find(|conflict| conflict.key == key) {
            Some(conflict) => conflict.theirs = theirs,
            None => self.conflicts.push(Conflict { key: key.to_owned(), path: path.to_owned(), theirs }),
        }
    }

    /// A save did not write: ask, after the file is read.
    pub fn ask(&mut self, key: &str, path: &Path) {
        self.stamps.remove(key);
        self.dismissed.remove(key);
        self.open(key, path, None);
    }

    /// Decide later. The next save asks again; the same content does not ask again by itself.
    pub fn later(&mut self, key: &str) {
        if let Some(theirs) = self.take(key).and_then(|conflict| conflict.theirs) {
            self.dismissed.insert(key.to_owned(), theirs.hash());
        }
    }

    pub fn take(&mut self, key: &str) -> Option<Conflict> {
        let index = self.conflicts.iter().position(|conflict| conflict.key == key)?;
        Some(self.conflicts.remove(index))
    }

    pub fn seen(&mut self, key: &str, path: &Path, disk: OnDisk, baseline: Baseline, dirty: bool) -> Seen {
        if disk.hash() == baseline.hash {
            self.dismissed.remove(key);
            self.take(key);
            return Seen::Nothing;
        }
        if self.conflicts.iter().any(|conflict| conflict.key == key) {
            self.open(key, path, Some(disk));
            return Seen::Nothing;
        }
        match disk {
            OnDisk::Text(text) if !dirty => Seen::Reload(text),
            OnDisk::Gone if !dirty => Seen::Gone,
            disk => {
                if self.dismissed.get(key) == Some(&disk.hash()) {
                    return Seen::Nothing;
                }
                self.open(key, path, Some(disk));
                Seen::Ask
            }
        }
    }
}
