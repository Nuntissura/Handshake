//! What is kept for the next start: the opened folders and the tabs of each workspace, and the folders and files opened
//! lately. Each account has a list of its own.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use handshake_code_editor_files::opened_folders;
use serde::{Deserialize, Serialize};

const FILE: &str = "code-window.json";
/// How many folders opened lately are kept.
const MOST_FOLDERS: usize = 50;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Kept {
    /// The opened folders by workspace, in their order.
    pub folders: BTreeMap<String, Vec<PathBuf>>,
    pub recent_folders: Vec<PathBuf>,
    pub recent_files: Vec<String>,
    /// The tabs by workspace.
    pub tabs: BTreeMap<String, KeptSides>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct KeptSides {
    pub sides: Vec<KeptSide>,
    /// The number of the one where the person worked.
    pub at: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct KeptSide {
    pub below: bool,
    pub tabs: Vec<KeptTab>,
    /// The number of its tab.
    pub front: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct KeptTab {
    pub path: PathBuf,
    pub pinned: bool,
    pub preview: bool,
    /// The byte where the cursor was.
    pub cursor: usize,
}

/// A cursor that moved is no reason to write the list.
impl PartialEq for KeptTab {
    fn eq(&self, other: &Self) -> bool {
        (&self.path, self.pinned, self.preview) == (&other.path, other.pinned, other.preview)
    }
}

impl Kept {
    /// Of one account. Nothing kept yet: the folder that the window before this one had open in each workspace.
    pub fn read(dir: &Path) -> Result<Self, String> {
        match std::fs::read(dir.join(FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| format!("The list of opened folders cannot be read: {error}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let folders = opened_folders(dir).into_iter().map(|(workspace, folder)| (workspace, vec![folder.into()]));
                Ok(Self { folders: folders.collect(), ..Self::default() })
            }
            Err(error) => Err(format!("The list of opened folders cannot be read: {error}")),
        }
    }

    /// Reads the list and puts it aside under another name; `None` when there is none.
    pub fn take(dir: &Path) -> Result<Option<Self>, String> {
        let file = dir.join(FILE);
        if !file.exists() {
            return Ok(None);
        }
        let kept = Self::read(dir)?;
        std::fs::rename(&file, file.with_extension("taken.json"))
            .map_err(|error| format!("The list of opened folders cannot be put aside: {error}"))?;
        Ok(Some(kept))
    }

    /// In one step: a forced end leaves the old list or the new one.
    pub fn write(&self, dir: &Path) -> Result<(), String> {
        let write = || {
            std::fs::create_dir_all(dir)?;
            let temporary = dir.join(FILE).with_extension("tmp");
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temporary, dir.join(FILE))
        };
        write().map_err(|error: std::io::Error| format!("The list of opened folders cannot be kept: {error}"))
    }

    /// After those that are known.
    pub fn folder_offered(&mut self, folder: PathBuf) {
        if self.recent_folders.len() < MOST_FOLDERS && !self.recent_folders.iter().any(|known| crate::is_same(known, &folder)) {
            self.recent_folders.push(folder);
        }
    }

    pub fn folder_opened(&mut self, folder: &Path) {
        self.recent_folders.retain(|known| !crate::is_same(known, folder));
        self.recent_folders.insert(0, folder.to_owned());
        self.recent_folders.truncate(MOST_FOLDERS);
    }
}
