//! Files that two sides changed.

use std::fs;

use sha2::{Digest, Sha256};

use crate::{
    file_changes::{disk, is_binary, replace_file},
    names,
    repository::MAX_TEXT,
    Conflict, Done, Error, ErrorKind, Operation, Repository, TextState, Version,
};

fn version(text: Vec<u8>) -> Version {
    let nothing = |state| Version { state, text: String::new() };
    if text.len() > MAX_TEXT {
        return nothing(TextState::TooLarge);
    }
    if is_binary(&text) {
        return nothing(TextState::Binary);
    }
    // Text in another encoding would be damaged when it is written back.
    String::from_utf8(text).map_or(nothing(TextState::Binary), |text| Version { state: TextState::Text, text })
}

/// The real size of a file that Git LFS keeps elsewhere.
fn lfs_size(stored: &[u8]) -> Option<u64> {
    let note = std::str::from_utf8(stored).ok()?;
    if !note.starts_with("version https://git-lfs.github.com/spec/") {
        return None;
    }
    note.lines().find_map(|line| line.strip_prefix("size ")).and_then(|size| size.trim().parse().ok())
}

impl Repository {
    pub(crate) fn check_in_conflict(&self, path: &str) -> Result<String, Error> {
        let path = names::inside(path)?;
        if self.conflicts()?.contains(&path) {
            return Ok(path);
        }
        Err(Error::new(ErrorKind::Changed, format!("{path} is not in conflict any more.")))
    }

    /// The file in the folder, and a value that changes with it.
    fn text_in_folder(&self, path: &str) -> Result<(Option<Vec<u8>>, String), Error> {
        let file = self.file_in_folder(path)?;
        match fs::symlink_metadata(&file) {
            Ok(facts) if !facts.is_file() => {
                Err(Error::new(ErrorKind::Refused, format!("{path} is not a normal file. Take one side as a whole.")))
            }
            Ok(_) => {
                let text = fs::read(&file).map_err(|error| disk(path, &error))?;
                let seen = format!("{:x}", Sha256::digest(&text));
                Ok((Some(text), seen))
            }
            Err(_) => Ok((None, "absent".to_owned())),
        }
    }

    pub(crate) fn has_side(&self, path: &str, stage: u8) -> Result<bool, Error> {
        Ok(self.ask_line(&["rev-parse", "--verify", "--quiet", &format!(":{stage}:{path}")])?.is_some())
    }

    /// With the line ends of the folder, so that the result can be written as it is.
    fn side(&self, path: &str, stage: u8) -> Result<Version, Error> {
        if !self.has_side(path, stage)? {
            return Ok(Version { state: TextState::Absent, text: String::new() });
        }
        self.text_of(&format!(":{stage}:{path}"))
    }

    /// `object` names a file in the history or in what is staged.
    pub(crate) fn text_of(&self, object: &str) -> Result<Version, Error> {
        let too_large = Version { state: TextState::TooLarge, text: String::new() };
        let size = self.ask_line(&["cat-file", "-s", object])?.and_then(|size| size.parse().ok());
        let size: usize = size.unwrap_or(usize::MAX);
        if size > MAX_TEXT {
            return Ok(too_large);
        }
        // A note of Git LFS is short; the file it stands for may be very large.
        if size < 1024 && lfs_size(&self.ask(&["cat-file", "blob", object])?).is_some_and(|size| size > MAX_TEXT as u64) {
            return Ok(too_large);
        }
        Ok(version(self.ask(&["cat-file", "--filters", object])?))
    }

    pub(crate) fn conflict(&self, path: &str) -> Result<Conflict, Error> {
        let path = self.check_in_conflict(path)?;
        let (in_folder, seen) = self.text_in_folder(&path)?;
        let (current_name, incoming_name) = self.side_names()?;
        Ok(Conflict {
            base: self.side(&path, 1)?,
            current: self.side(&path, 2)?,
            incoming: self.side(&path, 3)?,
            current_name,
            incoming_name,
            in_folder: in_folder.map_or(Version { state: TextState::Absent, text: String::new() }, version),
            seen,
            path,
        })
    }

    fn side_names(&self) -> Result<(String, String), Error> {
        let named = |commit: &str| -> Result<String, Error> {
            let branch = self.ask_text(&["for-each-ref", "--points-at", commit, "--format=%(refname:short)", "refs/heads", "refs/remotes"])?;
            match branch.lines().next() {
                Some(branch) => Ok(branch.to_owned()),
                None => Ok(self.ask_line(&["log", "--no-walk", "--format=%h %s", commit])?.unwrap_or_default()),
            }
        };
        let current = match self.current_branch()? {
            Some(branch) => branch,
            None => named("HEAD")?,
        };
        let incoming = match self.operation() {
            Some(Operation::Merge) => named("MERGE_HEAD")?,
            Some(Operation::Rebase) => named("REBASE_HEAD")?,
            Some(Operation::CherryPick) => named("CHERRY_PICK_HEAD")?,
            Some(Operation::Revert) => format!("before {}", named("REVERT_HEAD")?),
            None => "stash".to_owned(),
        };
        Ok((current, incoming))
    }

    pub(crate) fn resolve(&self, path: &str, text: &str, seen: &str) -> Result<Done, Error> {
        let path = self.check_in_conflict(path)?;
        if self.text_in_folder(&path)?.1 != seen {
            return Err(Error::new(ErrorKind::Changed, format!("{path} changed meanwhile. Open the conflict again.")));
        }
        replace_file(&self.file_in_folder(&path)?, text.as_bytes()).map_err(|error| disk(&path, &error))?;
        self.write(&["add", "--", &path])?;
        Ok(Done { told: format!("Resolved {path}."), ..Done::default() })
    }
}
