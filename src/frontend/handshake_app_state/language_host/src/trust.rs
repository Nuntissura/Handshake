use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};

use handshake_code_editor_files::{atomic_save, plain};
use handshake_code_editor_language_server::FolderTrust;

/// The folders that the person trusts, and those that they said no to. A decision counts for everything in the folder
/// that has no decision of its own. All parts of Handshake that start a program for a project ask here.
#[derive(Debug)]
pub struct TrustedFolders {
    file: PathBuf,
    decided: RwLock<BTreeMap<PathBuf, bool>>,
}

impl TrustedFolders {
    /// `file` belongs to one account. When it cannot be read, no folder is trusted.
    pub fn open(file: PathBuf) -> Self {
        let decided = RwLock::new(read(&file));
        Self { file, decided }
    }

    /// What was decided about the folder or the nearest one above it, and for which.
    pub fn decision(&self, folder: &Path) -> Option<(PathBuf, bool)> {
        let folder = resolved(folder).ok()?;
        let decided = self.decided.read().unwrap_or_else(PoisonError::into_inner);
        folder.ancestors().find_map(|above| decided.get_key_value(above)).map(|(folder, yes)| (folder.clone(), *yes))
    }

    /// For a page with all decisions.
    pub fn all(&self) -> BTreeMap<PathBuf, bool> {
        self.decided.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Keeps what the person decided; nothing makes it undecided again. It counts at once, also when the file cannot be
    /// written. Only for an answer of the person: a model cannot give trust.
    pub fn decide(&self, folder: &Path, decision: Option<bool>) -> io::Result<()> {
        // A folder that is gone can still be taken from the list.
        let folder = resolved(folder).unwrap_or_else(|_| folder.to_owned());
        let change = |decided: &mut BTreeMap<PathBuf, bool>| match decision {
            Some(yes) => drop(decided.insert(folder.clone(), yes)),
            None => drop(decided.remove(&folder)),
        };
        let mut decided = self.decided.write().unwrap_or_else(PoisonError::into_inner);
        change(&mut decided);
        // Another window may have added one.
        let mut kept = read(&self.file);
        change(&mut kept);
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_save(&self.file, &serde_json::to_vec_pretty(&kept)?, None).map_err(io::Error::other)
    }
}

impl FolderTrust for TrustedFolders {
    fn is_trusted(&self, folder: &Path) -> bool {
        self.decision(folder).is_some_and(|(_, yes)| yes)
    }
}

fn read(file: &Path) -> BTreeMap<PathBuf, bool> {
    std::fs::read(file).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default()
}

/// Where links lead to, so that a trusted link does not make another folder trusted.
fn resolved(folder: &Path) -> io::Result<PathBuf> {
    folder.canonicalize().map(|folder| plain(&folder).into())
}
