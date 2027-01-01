//! Repositories below a folder, and the submodules of one.

use std::path::{Path, PathBuf};

use crate::{Error, Repository, Submodule};

/// Folders with a repository of their own in and below `folder`, at most `depth` folders down. Links to other
/// folders are not followed, and neither are folders that only hold downloaded or built files.
pub fn find_repositories(folder: &Path, depth: usize) -> Vec<PathBuf> {
    let mut found = Vec::new();
    look(folder, depth, &mut found);
    found.sort();
    found
}

fn look(folder: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    // A worktree or submodule has a file with this name instead of a folder.
    if folder.join(".git").exists() {
        found.push(folder.to_path_buf());
    }
    if depth == 0 {
        return;
    }
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let is_folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let skipped = matches!(entry.file_name().to_str(), Some(".git" | "node_modules" | "target"));
        if is_folder && !skipped {
            look(&entry.path(), depth - 1, found);
        }
    }
}

impl Repository {
    pub(crate) fn submodules(&self) -> Result<Vec<Submodule>, Error> {
        let text = self.ask_text(&["ls-files", "--stage", "-z"])?;
        let submodule = |entry: &str| {
            let (facts, path) = entry.split_once('\t')?;
            let commit = facts.strip_prefix("160000 ")?.split(' ').next()?;
            let present = self.root.join(path).join(".git").exists();
            Some(Submodule { path: path.to_owned(), commit: commit.to_owned(), present })
        };
        Ok(text.split('\0').filter_map(submodule).collect())
    }
}
