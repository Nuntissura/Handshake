//! Requests and answers. They travel between the server and the screen as JSON.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::lines::Selection;

/// Something to look at. Nothing changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ask", rename_all = "snake_case")]
pub enum Read {
    /// The changed files.
    Status,
    /// Branch, distance to the remote and what is in progress.
    State,
    Branches,
    Tags,
    Remotes,
    Stashes,
    Worktrees,
    Submodules,
    /// The changed lines of one file.
    FileChange { path: String, side: Side },
    /// The whole text of a file as Git holds it, to compare with.
    File { path: String, at: Held },
    /// Commits of all branches, or only of `only`, newest first. `seen` is the value of the first page.
    Graph {
        #[serde(default)]
        skip: usize,
        limit: usize,
        #[serde(default)]
        seen: Option<String>,
        #[serde(default)]
        only: Vec<String>,
    },
    /// Also for a stash: its id is that of a commit.
    Commit { id: String },
    Compare { from: String, to: String },
    FileHistory {
        path: String,
        #[serde(default)]
        skip: usize,
        limit: usize,
    },
    /// Lines are counted from 1; `last` is included.
    LineHistory { path: String, first: u32, last: u32, limit: usize },
    /// Who changed each line last. `text` is the text in the editor when it is not saved.
    Blame {
        path: String,
        #[serde(default)]
        commit: Option<String>,
        #[serde(default)]
        text: Option<String>,
    },
    Conflicts,
    Conflict { path: String },
    /// The last commit messages, to use one again.
    Messages { limit: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", content = "data", rename_all = "snake_case")]
pub enum Answer {
    Status(Status),
    State(State),
    Branches(Vec<Branch>),
    Tags(Vec<Tag>),
    Remotes(Vec<Remote>),
    Stashes(Vec<Stash>),
    Worktrees(Vec<Worktree>),
    Submodules(Vec<Submodule>),
    FileChange(FileChange),
    File(Version),
    Graph(GraphPage),
    Commit(CommitDetails),
    Compare(Vec<ChangedFile>),
    FileHistory(FileHistoryPage),
    LineHistory(Vec<Commit>),
    Blame(Blame),
    Conflicts(Vec<String>),
    Conflict(Conflict),
    Messages(Vec<String>),
}

/// Changes that lose no work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    /// Whole files. A deleted file is staged as deleted.
    Stage { paths: Vec<String> },
    Unstage { paths: Vec<String> },
    /// Commit what is staged.
    Commit { message: String },
    /// `base` and `new` are the ids of the [`FileChange`] that the lines were chosen in.
    StageLines { path: String, base: String, new: String, lines: Selection },
    UnstageLines { path: String, base: String, new: String, lines: Selection },
    CreateBranch {
        name: String,
        /// A branch, tag or commit; the last commit when absent.
        #[serde(default)]
        from: Option<String>,
        switch: bool,
    },
    Switch { to: SwitchTo },
    RenameBranch { from: String, to: String },
    /// Follow `remote/branch`, or nothing.
    SetUpstream { branch: String, upstream: Option<String> },
    Merge { from: String, how: MergeHow },
    /// Refused when a commit that would be rewritten is already on a remote.
    Rebase { onto: String },
    CherryPick { commit: String },
    Revert { commit: String },
    /// Go on with a merge, rebase, cherry-pick or revert after its conflicts are resolved.
    Continue,
    /// Replace the last commit by one that also holds what is staged. Refused when it is already on a remote.
    Amend {
        #[serde(default)]
        message: Option<String>,
    },
    /// The changes of the last commit become staged again. Refused when it is already on a remote.
    UndoLastCommit,
    StashPush {
        #[serde(default)]
        message: String,
        what: StashWhat,
        /// Only these files; all when empty.
        #[serde(default)]
        paths: Vec<String>,
    },
    StashApply { id: String },
    StashPop { id: String },
    StashBranch { id: String, name: String },
    CreateTag {
        name: String,
        #[serde(default)]
        at: Option<String>,
        /// With a message the tag also holds who made it and when.
        #[serde(default)]
        message: String,
    },
    AddRemote { name: String, url: String },
    RenameRemote { from: String, to: String },
    SetRemoteUrl { name: String, url: String },
    AddWorktree {
        /// The new folder, in full.
        path: PathBuf,
        branch: String,
        /// Make the branch, from this branch, tag or commit.
        #[serde(default)]
        new_from: Option<String>,
    },
    /// Write the merged text of a file and tell Git that its conflict is resolved. `seen` comes from [`Conflict`].
    Resolve { path: String, text: String, seen: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum SwitchTo {
    Branch(String),
    /// `origin/work`: make the branch `work` that follows it.
    RemoteBranch(String),
    /// Look at a tag or commit without a branch.
    Commit(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeHow {
    /// Only move forward when that is possible, else make a merge commit.
    Normal,
    FastForwardOnly,
    AlwaysCommit,
    /// Stage the result without a commit.
    Squash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StashWhat {
    Changed,
    /// New files too.
    WithNew,
    StagedOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "network", rename_all = "snake_case")]
pub enum Network {
    /// Of all remotes when `remote` is absent. `unattended` never shows a sign-in window.
    Fetch {
        #[serde(default)]
        remote: Option<String>,
        /// Forget remote branches that no longer exist there.
        #[serde(default)]
        prune: bool,
        #[serde(default)]
        unattended: bool,
    },
    Pull { how: PullHow },
    /// Without `remote` the branch goes where it already belongs.
    Push {
        branch: String,
        /// Publish it there and follow it from now on.
        #[serde(default)]
        remote: Option<String>,
    },
    PushTag { remote: String, name: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullHow {
    Merge,
    Rebase,
    FastForwardOnly,
}

/// Actions that can lose work. They need the confirmation of a person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "risk", rename_all = "snake_case")]
pub enum Risk {
    /// Undo what is not staged. New files go to the Recycle Bin.
    Discard { paths: Vec<String> },
    DiscardLines { path: String, base: String, new: String, lines: Selection },
    /// Put a file back as it was in a commit.
    RestoreFile { path: String, commit: String },
    DeleteBranch { name: String },
    DeleteRemoteBranch { remote: String, name: String },
    DeleteTag { name: String },
    DeleteRemoteTag { remote: String, name: String },
    DropStash { id: String },
    ClearStashes,
    RemoveRemote { name: String },
    RemoveWorktree { path: PathBuf },
    /// Stop a merge, rebase, cherry-pick or revert and go back to before it.
    Abort,
    /// Leave out the commit at which a rebase stopped.
    SkipRebaseStep,
    /// Take one side of a file in conflict as a whole.
    TakeSide { path: String, side: MergeSide },
}

/// The names that an editor shows. During a rebase `Current` is the branch that is rebased onto.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeSide {
    Current,
    Incoming,
}

/// What a risky action would lose now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loss {
    pub risk: Risk,
    /// The question, for example `Delete the branch work?`.
    pub question: String,
    /// What is lost, at most 200 items.
    pub lost: Vec<LostItem>,
    /// How many items there are in total.
    pub total: usize,
    /// What stays, or how it can be brought back.
    pub notes: Vec<String>,
    /// Stands for exactly this loss. The confirmation returns it.
    pub seen: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostItem {
    /// A file, commit or line.
    pub name: String,
    pub what: String,
}

/// What an action did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Done {
    /// A sentence for the person.
    pub told: String,
    /// Files that are in conflict because of it. The action then waits for them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    /// The message of a commit that was undone, to use again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The id under which Git still finds what was deleted, until it cleans up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub still_at: Option<String>,
}

/// Where Git holds a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "at", content = "commit", rename_all = "snake_case")]
pub enum Held {
    LastCommit,
    Staged,
    Commit(String),
    /// The first parent of this commit.
    Before(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Absent when a commit is looked at without a branch.
    pub branch: Option<String>,
    pub entries: Vec<StatusEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusEntry {
    /// A repository of its own inside the folder ends with a slash.
    pub path: String,
    /// The name before a rename or copy.
    #[serde(default)]
    pub old_path: Option<String>,
    /// What is staged.
    pub index: Option<Code>,
    /// What is not staged.
    pub worktree: Option<Code>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    Untracked,
    Ignored,
    Unmerged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Absent when a commit is looked at without a branch.
    pub branch: Option<String>,
    /// Absent before the first commit.
    pub commit: Option<String>,
    pub upstream: Option<String>,
    /// The upstream no longer exists on the remote.
    pub upstream_gone: bool,
    /// Commits that are only here; at most 1000 ids.
    pub outgoing: Vec<String>,
    /// Fetched commits that the branch does not have; at most 1000 ids.
    pub incoming: Vec<String>,
    pub operation: Option<Operation>,
    pub conflicts: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Merge,
    Rebase,
    CherryPick,
    Revert,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    /// `work`, or `origin/work` for a remote branch.
    pub name: String,
    pub remote: bool,
    pub current: bool,
    pub commit: String,
    pub time: i64,
    pub subject: String,
    pub upstream: Option<String>,
    pub upstream_gone: bool,
    pub ahead: usize,
    pub behind: usize,
    /// The worktree in which it is checked out.
    pub worktree: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    pub name: String,
    pub commit: String,
    pub time: i64,
    /// The message of the tag, or else of its commit.
    pub subject: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub name: String,
    /// Without sign-in details.
    pub fetch_url: String,
    pub push_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stash {
    /// Its commit. It stays the same when other stashes come or go.
    pub id: String,
    pub time: i64,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub commit: Option<String>,
    /// The first one holds the repository and cannot be removed.
    pub main: bool,
    /// The one that was asked.
    pub current: bool,
    /// Why it is locked; empty when no reason was given.
    pub locked: Option<String>,
    /// Its folder no longer exists.
    pub missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submodule {
    pub path: String,
    pub commit: String,
    /// Its files are here, so it can be opened as a repository.
    pub present: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// The file in the folder against what is staged.
    Unstaged,
    /// What is staged against the last commit.
    Staged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextState {
    Text,
    Absent,
    Binary,
    TooLarge,
    /// A filter such as Git LFS changes the file between folder and repository, so single lines cannot be taken.
    Filtered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub side: Side,
    /// `Text` when lines can be taken. `Absent` is not used here: a new or deleted file is text with no lines.
    pub state: TextState,
    /// The ids of both texts; empty for a file that is not there.
    pub base: String,
    pub new: String,
    pub hunks: Vec<Hunk>,
}

/// Changed lines with up to three unchanged ones around them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hunk {
    pub lines: Vec<HunkLine>,
}

/// A line has a number in the old text, in the new one, or in both when it did not change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HunkLine {
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub text: String,
    pub end: LineEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineEnd {
    Lf,
    Crlf,
    None,
}

impl Hunk {
    /// All changed lines of this hunk, to stage, unstage or discard it as a whole.
    pub fn selection(&self) -> Selection {
        let mut lines = Selection::default();
        for line in &self.lines {
            match (line.old, line.new) {
                (Some(old), None) => drop(lines.removed.insert(old)),
                (None, Some(new)) => drop(lines.added.insert(new)),
                _ => {}
            }
        }
        lines
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub id: String,
    pub parents: Vec<String>,
    pub author: String,
    pub mail: String,
    pub time: i64,
    pub subject: String,
    pub refs: Vec<Ref>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ref {
    pub kind: RefKind,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    /// What is checked out without a branch.
    Head,
    /// The branch that is checked out.
    CurrentBranch,
    Branch,
    RemoteBranch,
    Tag,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphPage {
    pub commits: Vec<Commit>,
    pub more: bool,
    /// Ask the next page with it. When branches moved meanwhile, that page is refused as changed.
    pub seen: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDetails {
    pub commit: Commit,
    /// The whole message.
    pub message: String,
    /// Changed against its first parent.
    pub files: Vec<ChangedFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub old_path: Option<String>,
    pub kind: FileChangeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHistoryPage {
    /// Each commit with the name that the file had in it.
    pub entries: Vec<(Commit, ChangedFile)>,
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blame {
    pub path: String,
    pub commits: Vec<BlameCommit>,
    pub parts: Vec<BlamePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameCommit {
    /// Absent for lines that are not committed yet.
    pub id: Option<String>,
    pub author: String,
    pub mail: String,
    pub time: i64,
    pub subject: String,
    /// The name of the file in that commit.
    pub path: String,
    /// The commit and name before it, to look further back.
    pub previous: Option<(String, String)>,
}

/// Lines next to each other from one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlamePart {
    /// Counted from 1.
    pub first: u32,
    pub count: u32,
    /// The first line as it was numbered in that commit.
    pub first_there: u32,
    /// Place in [`Blame::commits`].
    pub commit: usize,
}

/// A file that two sides changed. The texts have the line ends of the folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub path: String,
    pub base: Version,
    pub current: Version,
    pub incoming: Version,
    pub current_name: String,
    pub incoming_name: String,
    /// The file in the folder, with Git's markers.
    pub in_folder: Version,
    pub seen: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub state: TextState,
    pub text: String,
}

/// Why an action was not done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    pub kind: ErrorKind,
    /// For the person, without sign-in details.
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Git is not installed or cannot be started.
    NoGit,
    NotARepository,
    /// The request itself is not right.
    Invalid,
    /// The files or branches are no longer as they were shown. Nothing was done; read them again.
    Changed,
    /// It would lose work or rewrite what others have. Nothing was done.
    Refused,
    /// Git could start programs that the folder names, and the person does not trust the folder. Nothing was done.
    NotTrusted,
    /// The request was ended by the one who asked.
    Stopped,
    /// Git or the disk said no.
    Failed,
}

impl Error {
    pub fn new(kind: ErrorKind, reason: impl Into<String>) -> Self {
        Self { kind, reason: reason.into() }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Error {}
