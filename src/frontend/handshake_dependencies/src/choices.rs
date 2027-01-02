//! What the person decided about the items, in one file for all of them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::folder::write_whole;
use crate::places::is_from_store;

const FILE: &str = "choices.json";
const LOCK: &str = "choices.lock";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Choices {
    /// The own copies: of each item its first program.
    pub own: BTreeMap<String, PathBuf>,
    /// Went back to an earlier version, so it is not updated by itself.
    pub held: BTreeSet<String>,
    /// Removed, so it is not fetched again by itself.
    pub removed: BTreeSet<String>,
}

impl Choices {
    pub(crate) fn read(folder: &Path) -> Self {
        fs::read(folder.join(FILE)).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default()
    }

    pub(crate) fn change(folder: &Path, change: impl FnOnce(&mut Self)) -> io::Result<()> {
        fs::create_dir_all(folder)?;
        let lock = File::create(folder.join(LOCK))?;
        lock.lock()?;
        let before = Self::read(folder);
        let mut choices = before.clone();
        change(&mut choices);
        if choices == before {
            return Ok(());
        }
        write_whole(&folder.join(FILE), &serde_json::to_vec_pretty(&choices)?)
    }

    pub(crate) fn delete(folder: &Path) {
        let _ = fs::remove_file(folder.join(FILE));
        let _ = fs::remove_file(folder.join(LOCK));
    }
}

/// Uses a copy of the person instead of ours; `file` is the first program of the item. Call this only when a person chose
/// this file, because Handshake will start it.
pub fn choose_own(id: &str, file: &Path, folder: &Path) -> io::Result<()> {
    if !file.is_absolute() || !file.is_file() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "there is no such file"));
    }
    if is_from_store(file) {
        return Err(io::Error::other("what a program of the Microsoft Store starts cannot be stopped, so it is not used"));
    }
    Choices::change(folder, |choices| {
        choices.own.insert(id.to_owned(), file.to_owned());
    })
}

/// Uses ours again.
pub fn forget_own(id: &str, folder: &Path) -> io::Result<()> {
    Choices::change(folder, |choices| {
        choices.own.remove(id);
    })
}
