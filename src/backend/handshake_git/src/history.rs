//! Commits: the graph, one commit, comparisons and the history of a file or of lines.

use sha2::{Digest, Sha256};

use crate::{
    names, ChangedFile, Commit, CommitDetails, Error, ErrorKind, FileChangeKind, FileHistoryPage, GraphPage, Ref,
    RefKind, Repository,
};

/// The fields of a commit, each ended by a zero byte.
const COMMIT: &str = "--format=tformat:%H%x00%P%x00%an%x00%ae%x00%at%x00%s%x00%D";
const MOST: usize = 1000;

fn commit<'a>(fields: &mut impl Iterator<Item = &'a str>) -> Option<Commit> {
    let id = fields.next().filter(|id| id.len() >= 40)?;
    Some(Commit {
        id: id.to_owned(),
        parents: fields.next()?.split(' ').filter(|id| !id.is_empty()).map(str::to_owned).collect(),
        author: fields.next()?.to_owned(),
        mail: fields.next()?.to_owned(),
        time: fields.next()?.parse().unwrap_or_default(),
        subject: fields.next()?.to_owned(),
        refs: fields.next()?.split(", ").filter_map(reference).collect(),
    })
}

fn reference(text: &str) -> Option<Ref> {
    let (kind, name) = if let Some(name) = text.strip_prefix("HEAD -> refs/heads/") {
        (RefKind::CurrentBranch, name)
    } else if let Some(name) = text.strip_prefix("tag: refs/tags/") {
        (RefKind::Tag, name)
    } else if let Some(name) = text.strip_prefix("refs/heads/") {
        (RefKind::Branch, name)
    } else if let Some(name) = text.strip_prefix("refs/remotes/").filter(|name| !name.ends_with("/HEAD")) {
        (RefKind::RemoteBranch, name)
    } else if text == "HEAD" {
        (RefKind::Head, text)
    } else {
        return None;
    };
    Some(Ref { kind, name: name.to_owned() })
}

fn commits(text: &str) -> Vec<Commit> {
    let mut fields = text.split('\0');
    std::iter::from_fn(|| commit(&mut fields)).collect()
}

/// One entry of `--name-status -z`. `letter` is the field with the kind of change.
fn changed_file<'a>(letter: &str, fields: &mut impl Iterator<Item = &'a str>) -> Option<ChangedFile> {
    let kind = match letter.chars().next()? {
        'A' => FileChangeKind::Added,
        'D' => FileChangeKind::Deleted,
        'R' => FileChangeKind::Renamed,
        'C' => FileChangeKind::Copied,
        _ => FileChangeKind::Modified,
    };
    let old_path = match kind {
        FileChangeKind::Renamed | FileChangeKind::Copied => Some(fields.next()?.to_owned()),
        _ => None,
    };
    Some(ChangedFile { path: fields.next()?.to_owned(), old_path, kind })
}

fn changed_files(text: &str) -> Vec<ChangedFile> {
    let mut fields = text.split('\0');
    std::iter::from_fn(|| fields.next().and_then(|letter| changed_file(letter, &mut fields))).collect()
}

impl Repository {
    /// A value that changes when any branch, tag or the checked-out commit moves.
    fn refs_seen(&self) -> Result<String, Error> {
        let mut all = self.ask(&["for-each-ref", "--format=%(objectname) %(refname)"])?;
        all.extend(self.head()?.unwrap_or_default().bytes());
        Ok(format!("{:x}", Sha256::digest(&all)))
    }

    pub(crate) fn graph(&self, skip: usize, limit: usize, seen: Option<&str>, only: &[String]) -> Result<GraphPage, Error> {
        let now = self.refs_seen()?;
        if seen.is_some_and(|seen| seen != now) {
            return Err(Error::new(ErrorKind::Changed, "The branches changed. Read the graph from the start."));
        }
        let limit = limit.clamp(1, MOST);
        let (skip, count) = (format!("--skip={skip}"), format!("--max-count={}", limit + 1));
        let mut args = vec!["log", "-z", "--date-order", "--decorate=full", COMMIT, &skip, &count];
        let tips = only.iter().map(|name| self.commit_of(name)).collect::<Result<Vec<_>, _>>()?;
        if tips.is_empty() {
            args.extend(["--branches", "--remotes", "--tags"]);
            if self.head()?.is_some() {
                args.push("HEAD");
            }
        } else {
            args.extend(tips.iter().map(String::as_str));
        }
        args.push("--");
        let mut commits = commits(&self.ask_text(&args)?);
        let more = commits.len() > limit;
        commits.truncate(limit);
        Ok(GraphPage { commits, more, seen: now })
    }

    pub(crate) fn commit_details(&self, id: &str) -> Result<CommitDetails, Error> {
        let id = names::id(id)?;
        let text = self.ask_text(&["log", "-z", "--no-walk", "--decorate=full", COMMIT, id, "--"])?;
        let commit = commits(&text)
            .pop()
            .ok_or_else(|| Error::new(ErrorKind::Invalid, "There is no such commit."))?;
        let message = self.ask_text(&["show", "--no-patch", "--format=%B", id, "--"])?.trim_end().to_owned();
        // A stash is a commit too, but its new files are in a commit beside it.
        let files = if self.stashes()?.iter().any(|stash| stash.id == commit.id) {
            self.ask_text(&["stash", "show", "--include-untracked", "-M", "--name-status", "-z", id])?
        } else {
            self.ask_text(&["show", "-m", "--first-parent", "-M", "--name-status", "-z", "--format=", id, "--"])?
        };
        Ok(CommitDetails { commit, message, files: changed_files(files.trim_start_matches('\n')) })
    }

    pub(crate) fn compare(&self, from: &str, to: &str) -> Result<Vec<ChangedFile>, Error> {
        let (from, to) = (self.commit_of(from)?, self.commit_of(to)?);
        Ok(changed_files(&self.ask_text(&["diff", "-M", "--name-status", "-z", &from, &to, "--"])?))
    }

    pub(crate) fn file_history(&self, path: &str, skip: usize, limit: usize) -> Result<FileHistoryPage, Error> {
        let path = names::inside(path)?;
        if self.head()?.is_none() {
            return Ok(FileHistoryPage { entries: Vec::new(), more: false });
        }
        let limit = limit.clamp(1, MOST);
        // With --skip Git does not see the renames in the commits that it leaves out, so they are left out here.
        let count = format!("--max-count={}", skip.saturating_add(limit + 1));
        let text = self.ask_text(&[
            "log", "-z", "--follow", "-M", "--name-status", "--decorate=full", COMMIT, &count, "--", &path,
        ])?;
        let mut fields = text.split('\0');
        let mut entries = Vec::new();
        while let Some(commit) = commit(&mut fields) {
            // A line end stands between a commit and its file.
            let file = fields.next().and_then(|letter| changed_file(letter.trim_start_matches('\n'), &mut fields));
            entries.extend(file.map(|file| (commit, file)));
        }
        entries.drain(..skip.min(entries.len()));
        let more = entries.len() > limit;
        entries.truncate(limit);
        Ok(FileHistoryPage { entries, more })
    }

    pub(crate) fn line_history(&self, path: &str, first: u32, last: u32, limit: usize) -> Result<Vec<Commit>, Error> {
        let path = names::inside(path)?;
        let count = format!("--max-count={}", limit.clamp(1, MOST));
        let lines = format!("-L{},{}:{path}", first.max(1), last.max(first).max(1));
        Ok(commits(&self.ask_text(&["log", "-z", "--no-patch", "--decorate=full", COMMIT, &count, &lines])?))
    }

    pub(crate) fn messages(&self, limit: usize) -> Result<Vec<String>, Error> {
        if self.head()?.is_none() {
            return Ok(Vec::new());
        }
        let count = format!("--max-count={}", limit.clamp(1, 100));
        let text = self.ask_text(&["log", "-z", "--format=tformat:%B", &count])?;
        Ok(text.split('\0').map(|message| message.trim_end().to_owned()).filter(|message| !message.is_empty()).collect())
    }
}
