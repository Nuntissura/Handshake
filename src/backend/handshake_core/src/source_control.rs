use std::{
    collections::BTreeSet,
    ffi::OsStr,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The largest version of a file that is returned as text for a comparison.
const MAX_VERSION_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct SourceControlRepository {
    root: PathBuf,
    /// Set when nobody waits for the answer any more; a running git is then ended.
    stop: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlStatus {
    pub repo_root: PathBuf,
    pub branch: Option<String>,
    pub entries: Vec<StatusEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusEntry {
    pub path: String,
    /// The name before a rename or copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub index: Option<StatusCode>,
    pub worktree: Option<StatusCode>,
}

impl StatusEntry {
    fn in_conflict(&self) -> bool {
        use StatusCode::{Added, Deleted, Unmerged};
        matches!(
            (self.index, self.worktree),
            (Some(Unmerged), _)
                | (_, Some(Unmerged))
                | (Some(Added), Some(Added))
                | (Some(Deleted), Some(Deleted))
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusCode {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    Untracked,
    Ignored,
    Unmerged,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffScope {
    Worktree,
    Staged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlDiff {
    pub path: String,
    pub scope: DiffScope,
    pub patch: String,
}

/// A version of a file that git holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredVersion {
    /// The last commit.
    Head,
    /// What is staged.
    Index,
    /// A named commit.
    Commit,
    /// The commit before the named one.
    Parent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionState {
    Text,
    /// Git holds no such version: the file is new or was deleted there.
    Absent,
    Binary,
    TooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlFileVersion {
    pub path: String,
    pub version: StoredVersion,
    pub state: VersionState,
    pub text: String,
}

/// The files that a commit changed against the commit before it; their code stands in `index`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlCommitFiles {
    pub commit: String,
    pub entries: Vec<StatusEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlReceipt {
    pub operation: String,
    pub paths: Vec<String>,
    /// Repositories of their own among or in these paths; a discard does not touch them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_alone: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_ledger_event_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlCommit {
    pub id: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_ledger_event_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlLog {
    pub entries: Vec<SourceControlLogEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlLogEntry {
    pub id: String,
    pub author: String,
    pub timestamp: i64,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlBranch {
    pub name: String,
    pub current: bool,
    pub commit_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlBlame {
    pub path: String,
    pub lines: Vec<SourceControlBlameLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceControlBlameLine {
    pub line_number: usize,
    pub commit_id: String,
    pub author: String,
    pub content: String,
}

#[derive(Debug, Error)]
pub enum SourceControlError {
    #[error("git process failed: {0}")]
    GitIo(#[from] io::Error),
    #[error("git command failed in {repo} with args {args:?}: {stderr}")]
    GitCommandFailed {
        repo: String,
        args: Vec<String>,
        code: Option<i32>,
        stderr: String,
    },
    #[error("{path} is in conflict. Resolve it first; nothing was discarded.")]
    DiscardInConflict { path: String },
    #[error("There is nothing to discard in {path}: what changed there is staged or new.")]
    NothingToDiscard { path: String },
    #[error("{path} is a repository of its own. It was left as it is.")]
    RepositoryLeftAlone { path: String },
    #[error("git was stopped")]
    Stopped,
    #[error("invalid git repository {path}: {reason}")]
    InvalidRepository { path: String, reason: String },
    #[error("invalid source-control path {path}: {reason}")]
    InvalidPath { path: String, reason: String },
    #[error("discard requires explicit confirmation")]
    DiscardRequiresConfirmation,
    #[error("commit message must not be empty")]
    EmptyCommitMessage,
    #[error("branch name must not be empty")]
    EmptyBranchName,
    #[error("invalid branch name {name}: {reason}")]
    InvalidBranchName { name: String, reason: String },
}

impl SourceControlRepository {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SourceControlError> {
        Self::open_with(path.as_ref(), None)
    }

    /// A repository for reading only: once `stop` is set, its git processes are ended.
    pub fn open_stoppable(
        path: impl AsRef<Path>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self, SourceControlError> {
        Self::open_with(path.as_ref(), Some(stop))
    }

    fn open_with(path: &Path, stop: Option<Arc<AtomicBool>>) -> Result<Self, SourceControlError> {
        let output = run_git_bytes(
            path,
            stop.as_deref(),
            None,
            ["rev-parse", "--show-toplevel"],
        )?;
        let root = String::from_utf8_lossy(&output).trim().to_string();
        if root.is_empty() {
            return Err(SourceControlError::InvalidRepository {
                path: path.display().to_string(),
                reason: "git returned an empty repository root".to_string(),
            });
        }
        Ok(Self {
            root: PathBuf::from(root),
            stop,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn status(&self) -> Result<SourceControlStatus, SourceControlError> {
        self.status_with(false)
    }

    /// With `all_untracked` each new file is named; without it a new folder is one entry.
    pub fn status_with(
        &self,
        all_untracked: bool,
    ) -> Result<SourceControlStatus, SourceControlError> {
        let untracked = if all_untracked {
            "--untracked-files=all"
        } else {
            "--untracked-files=normal"
        };
        let stdout = self.git_bytes(["status", "--porcelain=v1", "-z", untracked])?;
        let branch = self.current_branch()?;
        Ok(SourceControlStatus {
            repo_root: self.root.clone(),
            branch,
            entries: parse_status_entries(&stdout),
        })
    }

    pub fn diff(
        &self,
        path: &str,
        scope: DiffScope,
    ) -> Result<SourceControlDiff, SourceControlError> {
        let normalized = normalize_repo_path(path)?;
        let mut args = vec!["diff".to_string(), "--no-color".to_string()];
        if scope == DiffScope::Staged {
            args.push("--cached".to_string());
        }
        args.push("--".to_string());
        args.push(literal_pathspec(&normalized));
        let patch = String::from_utf8_lossy(&self.git_bytes(args)?).to_string();
        Ok(SourceControlDiff {
            path: normalized,
            scope,
            patch,
        })
    }

    /// The text of a file as it was committed or staged, with the line ends git writes to disk.
    /// `commit` names the commit for the versions that need one.
    pub fn file_version(
        &self,
        path: &str,
        version: StoredVersion,
        commit: Option<&str>,
    ) -> Result<SourceControlFileVersion, SourceControlError> {
        let path = normalize_repo_path(path)?;
        let commit = || commit_id(commit.unwrap_or_default());
        let object = match version {
            StoredVersion::Head => format!("HEAD:{path}"),
            StoredVersion::Index => format!(":{path}"),
            StoredVersion::Commit => format!("{}:{path}", commit()?),
            StoredVersion::Parent => format!("{}^:{path}", commit()?),
        };
        let answer = |state: VersionState, text: String| SourceControlFileVersion {
            path: path.clone(),
            version,
            state,
            text,
        };
        let size = match self.git_bytes(["cat-file", "-s", object.as_str()]) {
            Ok(size) => String::from_utf8_lossy(&size)
                .trim()
                .parse::<u64>()
                .unwrap_or(u64::MAX),
            Err(SourceControlError::GitCommandFailed { .. }) => {
                return Ok(answer(VersionState::Absent, String::new()));
            }
            Err(error) => return Err(error),
        };
        if size > MAX_VERSION_BYTES {
            return Ok(answer(VersionState::TooLarge, String::new()));
        }
        // A note of Git LFS is short; the file it stands for may be very large.
        if size < 1024 {
            let stored = self.git_bytes(["cat-file", "blob", object.as_str()])?;
            if lfs_size(&stored).is_some_and(|size| size > MAX_VERSION_BYTES) {
                return Ok(answer(VersionState::TooLarge, String::new()));
            }
        }
        let bytes = run_git_bytes(
            &self.root,
            self.stop.as_deref(),
            Some(MAX_VERSION_BYTES),
            ["cat-file", "--filters", object.as_str()],
        )?;
        if bytes.len() as u64 > MAX_VERSION_BYTES {
            return Ok(answer(VersionState::TooLarge, String::new()));
        }
        Ok(match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => answer(VersionState::Text, text),
            _ => answer(VersionState::Binary, String::new()),
        })
    }

    pub fn stage(&self, paths: &[&str]) -> Result<SourceControlReceipt, SourceControlError> {
        let paths = normalize_paths(paths)?;
        self.git_with_paths(&["add", "--"], &paths)?;
        Ok(SourceControlReceipt {
            operation: "stage".to_string(),
            paths,
            left_alone: Vec::new(),
            event_ledger_event_id: None,
        })
    }

    pub fn unstage(&self, paths: &[&str]) -> Result<SourceControlReceipt, SourceControlError> {
        let paths = normalize_paths(paths)?;
        let has_commit = match self.git_bytes(["rev-parse", "--verify", "--quiet", "HEAD"]) {
            Ok(_) => true,
            Err(SourceControlError::GitCommandFailed { .. }) => false,
            Err(error) => return Err(error),
        };
        // Before the first commit there is nothing to restore from: the file only leaves the index.
        let args: &[&str] = if has_commit {
            &["restore", "--staged", "--"]
        } else {
            &["rm", "--cached", "-r", "-f", "--quiet", "--"]
        };
        self.git_with_paths(args, &paths)?;
        Ok(SourceControlReceipt {
            operation: "unstage".to_string(),
            paths,
            left_alone: Vec::new(),
            event_ledger_event_id: None,
        })
    }

    /// Put the staged version, or else the committed one, back in the folder. What is staged stays.
    pub fn discard_unstaged(
        &self,
        paths: &[&str],
        confirmed: bool,
    ) -> Result<SourceControlReceipt, SourceControlError> {
        if !confirmed {
            return Err(SourceControlError::DiscardRequiresConfirmation);
        }
        let paths = normalize_paths(paths)?;
        self.git_with_paths(&["restore", "--worktree", "--"], &paths)?;
        Ok(SourceControlReceipt {
            operation: "discard_unstaged".to_string(),
            paths,
            left_alone: Vec::new(),
            event_ledger_event_id: None,
        })
    }

    pub fn discard(
        &self,
        paths: &[&str],
        confirmed: bool,
    ) -> Result<SourceControlReceipt, SourceControlError> {
        if !confirmed {
            return Err(SourceControlError::DiscardRequiresConfirmation);
        }

        let paths = normalize_paths(paths)?;
        let status = self.status()?;
        let untracked: BTreeSet<String> = status
            .entries
            .iter()
            .filter(|entry| {
                entry.index == Some(StatusCode::Untracked)
                    && entry.worktree == Some(StatusCode::Untracked)
            })
            .flat_map(|entry| {
                let trimmed = entry.path.trim_end_matches('/').to_string();
                [entry.path.clone(), trimmed]
            })
            .collect();

        // A file with a staged and an unstaged change loses only the unstaged one.
        let mixed: BTreeSet<&str> = status
            .entries
            .iter()
            .filter(|entry| match (entry.index, entry.worktree) {
                (Some(index), Some(worktree)) => ![index, worktree]
                    .iter()
                    .any(|code| matches!(code, StatusCode::Untracked | StatusCode::Unmerged)),
                _ => false,
            })
            .map(|entry| entry.path.as_str())
            .collect();

        // Git names a repository inside the folder with a slash at its end, and nothing in it.
        let left_alone: Vec<String> = if untracked.iter().any(|path| path.ends_with('/')) {
            self.status_with(true)?
                .entries
                .into_iter()
                .filter(|entry| entry.worktree == Some(StatusCode::Untracked))
                .filter_map(|entry| entry.path.strip_suffix('/').map(str::to_string))
                .filter(|inner| {
                    paths
                        .iter()
                        .any(|path| path == inner || is_below(path, inner))
                })
                .collect()
        } else {
            Vec::new()
        };

        let mut tracked_paths = Vec::new();
        let mut untracked_paths = Vec::new();
        let mut mixed_paths = Vec::new();
        for path in &paths {
            if left_alone.contains(path) {
                if paths.len() == 1 {
                    return Err(SourceControlError::RepositoryLeftAlone { path: path.clone() });
                }
            } else if untracked.contains(path) {
                untracked_paths.push(path.clone());
            } else if mixed.contains(path.as_str()) {
                mixed_paths.push(path.as_str());
            } else {
                let inside: Vec<&StatusEntry> = status
                    .entries
                    .iter()
                    .filter(|entry| is_below(path, &entry.path))
                    .collect();
                if inside.is_empty() {
                    tracked_paths.push(path.clone());
                    continue;
                }
                // A folder: each changed file in it goes back to its staged or committed version.
                // What is staged stays, and so do new files, because git could not bring them back.
                if let Some(entry) = inside.iter().find(|entry| entry.in_conflict()) {
                    return Err(SourceControlError::DiscardInConflict {
                        path: entry.path.clone(),
                    });
                }
                let before = mixed_paths.len();
                mixed_paths.extend(
                    inside
                        .iter()
                        .filter(|entry| {
                            !matches!(
                                entry.worktree,
                                None | Some(
                                    StatusCode::Untracked
                                        | StatusCode::Added
                                        | StatusCode::Renamed
                                        | StatusCode::Copied
                                )
                            )
                        })
                        .map(|entry| entry.path.as_str()),
                );
                if mixed_paths.len() == before {
                    return Err(SourceControlError::NothingToDiscard { path: path.clone() });
                }
            }
        }

        if !mixed_paths.is_empty() {
            self.discard_unstaged(&mixed_paths, true)?;
        }

        if !tracked_paths.is_empty() {
            let mut args = vec![
                "restore".to_string(),
                "--staged".to_string(),
                "--worktree".to_string(),
                "--".to_string(),
            ];
            args.extend(tracked_paths.iter().map(|path| literal_pathspec(path)));
            self.git_bytes(args)?;
        }

        if !untracked_paths.is_empty() {
            let mut args = vec!["clean".to_string(), "-f".to_string(), "--".to_string()];
            args.extend(untracked_paths.iter().map(|path| literal_pathspec(path)));
            self.git_bytes(args)?;
        }

        Ok(SourceControlReceipt {
            operation: "discard".to_string(),
            paths,
            left_alone,
            event_ledger_event_id: None,
        })
    }

    pub fn commit(&self, message: &str) -> Result<SourceControlCommit, SourceControlError> {
        let message = message.trim();
        if message.is_empty() {
            return Err(SourceControlError::EmptyCommitMessage);
        }
        self.git_bytes(["commit", "--no-gpg-sign", "-m", message])?;
        let id = String::from_utf8_lossy(&self.git_bytes(["rev-parse", "HEAD"])?)
            .trim()
            .to_string();
        Ok(SourceControlCommit {
            id,
            message: message.to_string(),
            event_ledger_event_id: None,
        })
    }

    pub fn log(&self, limit: usize) -> Result<SourceControlLog, SourceControlError> {
        let limit = limit.clamp(1, 100).to_string();
        let format = "%H%x00%an%x00%at%x00%s%x00";
        let output = match self.git_bytes([
            "log",
            "-n",
            limit.as_str(),
            "--pretty=format:%H%x00%an%x00%at%x00%s%x00",
        ]) {
            Ok(output) => output,
            Err(SourceControlError::GitCommandFailed { stderr, .. })
                if stderr.contains("does not have any commits yet")
                    || stderr.contains("your current branch")
                    || stderr.contains("unknown revision or path not in the working tree") =>
            {
                Vec::new()
            }
            Err(error) => return Err(error),
        };
        Ok(SourceControlLog {
            entries: parse_log_entries(&output, format),
        })
    }

    pub fn commit_files(
        &self,
        commit: &str,
    ) -> Result<SourceControlCommitFiles, SourceControlError> {
        let commit = commit_id(commit)?;
        let output = self.git_bytes([
            "show",
            "-m",
            "--first-parent",
            "-M",
            "--name-status",
            "-z",
            "--format=",
            commit.as_str(),
        ])?;
        let text = String::from_utf8_lossy(&output);
        let mut fields = text.split('\0');
        let mut entries = Vec::new();
        while let Some(letter) = fields.next().and_then(|field| field.chars().next()) {
            let code = match letter {
                'A' => StatusCode::Added,
                'D' => StatusCode::Deleted,
                'R' => StatusCode::Renamed,
                'C' => StatusCode::Copied,
                _ => StatusCode::Modified,
            };
            let old_path = matches!(code, StatusCode::Renamed | StatusCode::Copied)
                .then(|| fields.next().unwrap_or_default().to_string());
            let Some(path) = fields.next() else { break };
            entries.push(StatusEntry {
                path: path.to_string(),
                old_path,
                index: Some(code),
                worktree: None,
            });
        }
        Ok(SourceControlCommitFiles { commit, entries })
    }

    /// A folder that is not inside a repository yet. `init` makes it one.
    pub fn without_history(path: impl AsRef<Path>) -> Result<Self, SourceControlError> {
        let path = path.as_ref();
        match Self::open(path) {
            Ok(repo) => Err(SourceControlError::InvalidRepository {
                path: path.display().to_string(),
                reason: format!("git already keeps its history in {}", repo.root.display()),
            }),
            Err(SourceControlError::GitCommandFailed { stderr, .. })
                if stderr.contains("not a git repository") =>
            {
                Ok(Self {
                    root: path.to_path_buf(),
                    stop: None,
                })
            }
            Err(error) => Err(error),
        }
    }

    pub fn init(&self) -> Result<SourceControlReceipt, SourceControlError> {
        self.git_bytes(["init"])?;
        Ok(SourceControlReceipt {
            operation: "init".to_string(),
            paths: Vec::new(),
            left_alone: Vec::new(),
            event_ledger_event_id: None,
        })
    }

    pub fn branches(&self) -> Result<Vec<SourceControlBranch>, SourceControlError> {
        let current = self.current_branch()?.unwrap_or_default();
        let output = self.git_bytes([
            "for-each-ref",
            "--format=%(refname:short)%00%(objectname)",
            "refs/heads",
        ])?;
        let text = String::from_utf8_lossy(&output);
        let mut branches = Vec::new();
        for line in text.lines() {
            let mut fields = line.split('\0');
            let Some(name) = fields.next() else {
                continue;
            };
            let Some(commit_id) = fields.next() else {
                continue;
            };
            branches.push(SourceControlBranch {
                name: name.to_string(),
                current: name == current,
                commit_id: commit_id.to_string(),
            });
        }
        Ok(branches)
    }

    pub fn create_branch(&self, name: &str) -> Result<SourceControlReceipt, SourceControlError> {
        let name = validate_branch_name(name)?;
        self.git_bytes(["check-ref-format", "--branch", name.as_str()])?;
        self.git_bytes(["branch", name.as_str()])?;
        Ok(SourceControlReceipt {
            operation: "create_branch".to_string(),
            paths: vec![name],
            left_alone: Vec::new(),
            event_ledger_event_id: None,
        })
    }

    pub fn switch_branch(&self, name: &str) -> Result<SourceControlReceipt, SourceControlError> {
        let name = validate_branch_name(name)?;
        self.git_bytes(["check-ref-format", "--branch", name.as_str()])?;
        self.git_bytes(["switch", name.as_str()])?;
        Ok(SourceControlReceipt {
            operation: "switch_branch".to_string(),
            paths: vec![name],
            left_alone: Vec::new(),
            event_ledger_event_id: None,
        })
    }

    pub fn blame(&self, path: &str) -> Result<SourceControlBlame, SourceControlError> {
        let normalized = normalize_repo_path(path)?;
        let output = self.git_bytes(["blame", "--line-porcelain", "--", normalized.as_str()])?;
        Ok(SourceControlBlame {
            path: normalized,
            lines: parse_blame_lines(&output),
        })
    }

    fn current_branch(&self) -> Result<Option<String>, SourceControlError> {
        let output = self.git_bytes(["branch", "--show-current"])?;
        let branch = String::from_utf8_lossy(&output).trim().to_string();
        Ok((!branch.is_empty()).then_some(branch))
    }

    /// Run one command over many paths, in parts that fit on a Windows command line.
    fn git_with_paths(&self, command: &[&str], paths: &[String]) -> Result<(), SourceControlError> {
        const MAX_PART: usize = 20_000;
        let mut rest = paths;
        while !rest.is_empty() {
            let mut length = 0;
            let fits = rest
                .iter()
                .take_while(|path| {
                    length += path.len() + 16;
                    length <= MAX_PART
                })
                .count()
                .max(1);
            let (part, after) = rest.split_at(fits);
            let mut args: Vec<String> = command.iter().map(|arg| arg.to_string()).collect();
            args.extend(part.iter().map(|path| literal_pathspec(path)));
            self.git_bytes(args)?;
            rest = after;
        }
        Ok(())
    }

    fn git_bytes<I, S>(&self, args: I) -> Result<Vec<u8>, SourceControlError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_git_bytes(&self.root, self.stop.as_deref(), None, args)
    }
}

fn run_git_bytes<I, S>(
    repo: &Path,
    stop: Option<&AtomicBool>,
    most: Option<u64>,
    args: I,
) -> Result<Vec<u8>, SourceControlError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string_lossy().to_string())
        .collect();
    let mut command = Command::new("git");
    // Reading the status must not leave a lock behind when it is stopped.
    command
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo)
        .args(["-c", "core.longpaths=true"])
        .args(&args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Without this every git call flashes a console window over the app.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = match (stop, most) {
        (None, None) => command.output()?,
        (stop, most) => watched_output(command, stop, most.unwrap_or(u64::MAX - 1))?,
    };

    // Git ends with an error when its reader stops early; the caller sees that it got too much.
    let cut_off = most.is_some_and(|most| output.stdout.len() as u64 > most);
    if output.status.success() || cut_off {
        return Ok(output.stdout);
    }

    // Some refusals, such as "nothing to commit", are written to the normal output.
    let told = [&output.stderr, &output.stdout]
        .into_iter()
        .map(|text| String::from_utf8_lossy(text).trim().to_string())
        .find(|text| !text.is_empty())
        .unwrap_or_default();
    Err(SourceControlError::GitCommandFailed {
        repo: repo.display().to_string(),
        args,
        code: output.status.code(),
        stderr: told,
    })
}

/// Reads at most one byte more than `most` and then closes the pipe.
fn read_all(pipe: impl io::Read + Send + 'static, most: u64) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.take(most + 1).read_to_end(&mut bytes);
        bytes
    })
}

/// Run a reading git command to its end, or end it when `stop` is set.
fn watched_output(
    mut command: Command,
    stop: Option<&AtomicBool>,
    most: u64,
) -> Result<std::process::Output, SourceControlError> {
    let stopped = || stop.is_some_and(|stop| stop.load(Ordering::Acquire));
    if stopped() {
        return Err(SourceControlError::Stopped);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().map(|pipe| read_all(pipe, most));
    let stderr = child.stderr.take().map(|pipe| read_all(pipe, u64::MAX - 1));
    let mut wait = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if stopped() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SourceControlError::Stopped);
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_millis(20));
    };
    let bytes = |reader: Option<std::thread::JoinHandle<Vec<u8>>>| {
        reader
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default()
    };
    Ok(std::process::Output {
        status,
        stdout: bytes(stdout),
        stderr: bytes(stderr),
    })
}

fn parse_status_entries(stdout: &[u8]) -> Vec<StatusEntry> {
    let mut entries = Vec::new();
    let mut records = stdout.split(|byte| *byte == 0);
    while let Some(record) = records.next() {
        if record.len() < 4 {
            continue;
        }
        let index = record[0] as char;
        let worktree = record[1] as char;
        let path = String::from_utf8_lossy(&record[3..]).replace('\\', "/");
        let old_path = if matches!(index, 'R' | 'C') || matches!(worktree, 'R' | 'C') {
            records
                .next()
                .map(|old| String::from_utf8_lossy(old).replace('\\', "/"))
        } else {
            None
        };
        entries.push(StatusEntry {
            path,
            old_path,
            index: status_code(index),
            worktree: status_code(worktree),
        });
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    entries
}

fn status_code(code: char) -> Option<StatusCode> {
    match code {
        ' ' => None,
        'A' => Some(StatusCode::Added),
        'M' => Some(StatusCode::Modified),
        'D' => Some(StatusCode::Deleted),
        'R' => Some(StatusCode::Renamed),
        'C' => Some(StatusCode::Copied),
        '?' => Some(StatusCode::Untracked),
        '!' => Some(StatusCode::Ignored),
        'U' => Some(StatusCode::Unmerged),
        _ => Some(StatusCode::Unknown),
    }
}

fn parse_log_entries(stdout: &[u8], _format: &str) -> Vec<SourceControlLogEntry> {
    let text = String::from_utf8_lossy(stdout);
    let fields: Vec<&str> = text.split('\0').filter(|field| !field.is_empty()).collect();
    let mut entries = Vec::new();
    let mut index = 0;
    while index + 3 < fields.len() {
        entries.push(SourceControlLogEntry {
            id: fields[index].to_string(),
            author: fields[index + 1].to_string(),
            timestamp: fields[index + 2].parse().unwrap_or_default(),
            message: fields[index + 3].to_string(),
        });
        index += 4;
    }
    entries
}

fn parse_blame_lines(stdout: &[u8]) -> Vec<SourceControlBlameLine> {
    let text = String::from_utf8_lossy(stdout);
    let mut lines = Vec::new();
    let mut commit_id = String::new();
    let mut author = String::new();
    let mut line_number = 0usize;

    for line in text.lines() {
        if let Some(content) = line.strip_prefix('\t') {
            lines.push(SourceControlBlameLine {
                line_number,
                commit_id: commit_id.clone(),
                author: author.clone(),
                content: content.to_string(),
            });
            continue;
        }

        if let Some(next_author) = line.strip_prefix("author ") {
            author = next_author.to_string();
            continue;
        }

        let mut fields = line.split_whitespace();
        let Some(first) = fields.next() else {
            continue;
        };
        if first.len() == 40 && first.chars().all(|ch| ch.is_ascii_hexdigit()) {
            let _original = fields.next();
            if let Some(final_line) = fields.next() {
                commit_id = first.to_string();
                line_number = final_line.parse().unwrap_or_default();
                author.clear();
            }
        }
    }

    lines
}

pub(crate) fn normalize_paths(paths: &[&str]) -> Result<Vec<String>, SourceControlError> {
    let mut normalized = Vec::new();
    for path in paths {
        normalized.push(normalize_repo_path(path)?);
    }
    if normalized.is_empty() {
        return Err(SourceControlError::InvalidPath {
            path: String::new(),
            reason: "at least one path is required".to_string(),
        });
    }
    Ok(normalized)
}

fn normalize_repo_path(path: &str) -> Result<String, SourceControlError> {
    let raw = path.trim();
    if raw.is_empty() {
        return Err(SourceControlError::InvalidPath {
            path: path.to_string(),
            reason: "path must not be empty".to_string(),
        });
    }

    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        return Err(SourceControlError::InvalidPath {
            path: path.to_string(),
            reason: "absolute paths are not allowed".to_string(),
        });
    }

    let mut parts = Vec::new();
    for component in candidate.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(SourceControlError::InvalidPath {
                    path: path.to_string(),
                    reason: "parent-directory traversal is not allowed".to_string(),
                });
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(SourceControlError::InvalidPath {
                    path: path.to_string(),
                    reason: "rooted paths are not allowed".to_string(),
                });
            }
        }
    }

    if parts.is_empty() {
        return Err(SourceControlError::InvalidPath {
            path: path.to_string(),
            reason: "path must name a file or directory".to_string(),
        });
    }

    Ok(parts.join("/"))
}

/// Only the id of a commit, never an option or another name that git would understand.
fn commit_id(commit: &str) -> Result<String, SourceControlError> {
    let commit = commit.trim();
    if (7..=64).contains(&commit.len()) && commit.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Ok(commit.to_string());
    }
    Err(SourceControlError::InvalidPath {
        path: commit.to_string(),
        reason: "this is not the id of a commit".to_string(),
    })
}

fn is_below(folder: &str, path: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
}

/// The real size of a file that Git LFS keeps elsewhere; git itself stores only a short note of it.
fn lfs_size(stored: &[u8]) -> Option<u64> {
    let note = std::str::from_utf8(stored).ok()?;
    if !note.starts_with("version https://git-lfs.github.com/spec/") {
        return None;
    }
    note.lines()
        .find_map(|line| line.strip_prefix("size "))
        .and_then(|size| size.trim().parse().ok())
}

fn literal_pathspec(path: &str) -> String {
    format!(":(literal){path}")
}

pub(crate) fn validate_branch_name(name: &str) -> Result<String, SourceControlError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(SourceControlError::EmptyBranchName);
    }
    if trimmed.starts_with('-') {
        return Err(SourceControlError::InvalidBranchName {
            name: name.to_string(),
            reason: "branch names must not start with '-'".to_string(),
        });
    }
    if trimmed.starts_with("refs/") {
        return Err(SourceControlError::InvalidBranchName {
            name: name.to_string(),
            reason: "full refs are not accepted; pass a local branch name".to_string(),
        });
    }
    if trimmed == "@" || trimmed.starts_with("@{") || trimmed.contains("@{") {
        return Err(SourceControlError::InvalidBranchName {
            name: name.to_string(),
            reason: "git branch shorthand is not accepted".to_string(),
        });
    }
    Ok(trimmed.to_string())
}
