//! Worktrees: more than one folder with files of the same repository.

use std::path::{Path, PathBuf};

use crate::{names, Done, Error, ErrorKind, Repository, Worktree};

pub(crate) fn same_folder(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

impl Repository {
    pub(crate) fn worktrees(&self) -> Result<Vec<Worktree>, Error> {
        let text = self.ask_text(&["worktree", "list", "--porcelain", "-z"])?;
        let mut worktrees: Vec<Worktree> = Vec::new();
        for field in text.split('\0') {
            let (word, rest) = field.split_once(' ').unwrap_or((field, ""));
            if word == "worktree" {
                let path = PathBuf::from(rest);
                worktrees.push(Worktree {
                    current: same_folder(&path, &self.root),
                    missing: !path.exists(),
                    path,
                    branch: None,
                    commit: None,
                    main: worktrees.is_empty(),
                    locked: None,
                });
            }
            let Some(last) = worktrees.last_mut() else { continue };
            match word {
                "HEAD" => last.commit = Some(rest.to_owned()).filter(|id| id.bytes().any(|byte| byte != b'0')),
                "branch" => last.branch = rest.strip_prefix("refs/heads/").map(str::to_owned),
                "locked" => last.locked = Some(rest.to_owned()),
                _ => {}
            }
        }
        Ok(worktrees)
    }

    /// Git refuses a folder that already holds something and a branch that is checked out elsewhere.
    pub(crate) fn add_worktree(&self, path: &Path, branch: &str, new_from: Option<&str>) -> Result<Done, Error> {
        if !path.is_absolute() {
            return Err(Error::new(ErrorKind::Invalid, "Name the new folder in full."));
        }
        let branch = names::plain("branch", branch)?;
        let folder = path.to_string_lossy();
        match new_from {
            Some(from) => {
                let from = self.commit_of(from)?;
                self.write(&["worktree", "add", "--no-track", "-b", branch, "--", &folder, &from])?;
            }
            None => self.write(&["worktree", "add", "--no-guess-remote", "--", &folder, branch])?,
        }
        Ok(Done { told: format!("Made the worktree {folder} with the branch {branch}."), ..Done::default() })
    }
}

/// A link to another folder inside this one. Removing the files behind it would hit that other folder.
pub(crate) fn folder_link_in(folder: &Path) -> std::io::Result<Option<PathBuf>> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        // A junction counts as a link here too.
        if kind.is_symlink() {
            if entry.path().is_dir() {
                return Ok(Some(entry.path()));
            }
        } else if kind.is_dir() {
            if let Some(link) = folder_link_in(&entry.path())? {
                return Ok(Some(link));
            }
        }
    }
    Ok(None)
}
