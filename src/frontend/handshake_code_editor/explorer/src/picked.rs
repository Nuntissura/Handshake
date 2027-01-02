//! What a person holds down while selecting, and what a selection is about.

use std::path::PathBuf;

/// The keys that are down with a click or an arrow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Keys {
    pub ctrl: bool,
    pub shift: bool,
}

/// What lies in a selected folder goes with that folder. Cabinet would also leave out a file that is only shown under
/// another file, and that one does not go along.
pub(crate) fn without_covered(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let covered = |path: &PathBuf| path.ancestors().skip(1).any(|above| paths.iter().any(|path| path == above));
    paths.iter().filter(|path| !covered(path)).cloned().collect()
}
