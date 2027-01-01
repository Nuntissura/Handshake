//! Changed files as groups of rows.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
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
    #[serde(other)]
    Unknown,
}

/// The answer of `GET /source-control/status`.
#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    pub repo_root: PathBuf,
    pub branch: Option<String>,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Entry {
    pub path: String,
    #[serde(default)]
    pub old_path: Option<String>,
    pub index: Option<Code>,
    pub worktree: Option<Code>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    Merge,
    Staged,
    Changes,
}

impl Group {
    pub const ALL: [Self; 3] = [Self::Merge, Self::Staged, Self::Changes];

    pub fn title(self) -> &'static str {
        match self {
            Self::Merge => "Merge conflicts",
            Self::Staged => "Staged changes",
            Self::Changes => "Changes",
        }
    }

    /// For stable addresses.
    pub fn name(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Staged => "staged",
            Self::Changes => "changes",
        }
    }
}

/// One file in one group. A file with a staged and an unstaged change has a row in both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub group: Group,
    pub path: String,
    pub old_path: Option<String>,
    pub code: Code,
}

impl Row {
    pub fn letter(&self) -> &'static str {
        match self.code {
            _ if self.group == Group::Merge => "!",
            Code::Added => "A",
            Code::Deleted => "D",
            Code::Renamed => "R",
            Code::Copied => "C",
            Code::Untracked => "U",
            _ => "M",
        }
    }

    pub fn word(&self) -> &'static str {
        match self.code {
            _ if self.group == Group::Merge => "in conflict",
            Code::Added => "added",
            Code::Deleted => "deleted",
            Code::Renamed => "renamed",
            Code::Copied => "copied",
            Code::Untracked => "new",
            _ => "changed",
        }
    }

    /// A repository of its own inside the folder; Git names it with a slash at the end.
    pub fn is_repository(&self) -> bool {
        self.path.ends_with('/')
    }

    pub fn name(&self) -> &str {
        self.path.trim_end_matches('/').rsplit('/').next().unwrap_or(&self.path)
    }

    /// What is sent to Git for this row. Both halves of a rename belong together.
    pub fn git_paths(&self) -> Vec<String> {
        let old = self.old_path.clone().filter(|_| self.code == Code::Renamed);
        [Some(self.path.clone()), old].into_iter().flatten().collect()
    }
}

/// One line of the tree of a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeLine<'a> {
    /// A folder. Folders that only hold one other folder are on one line with it.
    Folder { path: String, name: String, depth: usize },
    File { row: &'a Row, depth: usize },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub root: PathBuf,
    /// `None` while no branch is checked out.
    pub branch: Option<String>,
    /// In the order of the groups.
    pub rows: Vec<Row>,
    marks: HashMap<String, usize>,
}

impl Changes {
    pub fn new(status: Status) -> Self {
        let mut rows = Vec::new();
        for entry in status.entries {
            let mut add = |group, code| {
                rows.push(Row { group, path: entry.path.clone(), old_path: entry.old_path.clone(), code });
            };
            match (entry.index, entry.worktree) {
                (Some(Code::Ignored), _) | (_, Some(Code::Ignored)) => {}
                (Some(Code::Unmerged), _)
                | (_, Some(Code::Unmerged))
                | (Some(Code::Added), Some(Code::Added))
                | (Some(Code::Deleted), Some(Code::Deleted)) => add(Group::Merge, Code::Unmerged),
                (Some(Code::Untracked), _) => add(Group::Changes, Code::Untracked),
                (index, folder) => {
                    if let Some(code) = index {
                        add(Group::Staged, code);
                    }
                    if let Some(code) = folder {
                        add(Group::Changes, code);
                    }
                }
            }
        }
        rows.sort_by(|left, right| (left.group, &left.path).cmp(&(right.group, &right.path)));
        // A later group wins: what is not staged is what the file looks like now. A conflict wins over all.
        let mut marks: HashMap<String, usize> = HashMap::new();
        for (place, row) in rows.iter().enumerate() {
            let conflict = |at: &usize| rows[*at].group == Group::Merge;
            if !marks.get(&row.path).is_some_and(conflict) {
                marks.insert(row.path.clone(), place);
            }
        }
        Self { root: status.repo_root, branch: status.branch, rows, marks }
    }

    pub fn group(&self, group: Group) -> impl Iterator<Item = &Row> {
        self.rows.iter().filter(move |row| row.group == group)
    }

    /// For the badge: how many files changed. A file in two groups counts once.
    pub fn count(&self) -> usize {
        self.marks.len()
    }

    /// For the letter and color of a file in the explorer and on its tab. `path` is inside the repository.
    pub fn mark(&self, path: &str) -> Option<&Row> {
        self.marks.get(path).map(|place| &self.rows[*place])
    }

    /// For the color of a folder in the explorer.
    pub fn folder_changed(&self, folder: &str) -> bool {
        let start = format!("{}/", folder.trim_end_matches('/'));
        self.rows.iter().any(|row| row.path.starts_with(&start))
    }

    /// Repositories inside the folder that Git does not look into.
    pub fn repositories(&self) -> Vec<&str> {
        self.rows.iter().filter(|row| row.is_repository()).map(|row| row.path.trim_end_matches('/')).collect()
    }

    /// The files of a group as a tree, without what is in a closed folder.
    pub fn tree(&self, group: Group, closed: &HashSet<String>) -> Vec<TreeLine<'_>> {
        let rows: Vec<&Row> = self.group(group).collect();
        let mut lines = Vec::new();
        tree_below("", 0, &rows, closed, &mut lines);
        lines
    }

    pub fn file(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    pub fn branch_name(&self) -> &str {
        self.branch.as_deref().unwrap_or("no branch")
    }

    /// How many of `open` (files with text that is not saved) are among `paths` or in a folder among them.
    pub(crate) fn unsaved_among<'a>(&self, paths: impl IntoIterator<Item = &'a str>, open: &[PathBuf]) -> usize {
        if open.is_empty() {
            return 0;
        }
        let changed: HashSet<String> = paths.into_iter().map(|path| same_file_key(&self.root.join(path))).collect();
        let hit = |key: &String| {
            changed.contains(key) || key.match_indices('/').any(|(end, _)| changed.contains(&key[..end]))
        };
        open.iter().map(|path| same_file_key(path)).filter(hit).count()
    }
}

fn tree_below<'a>(
    folder: &str,
    depth: usize,
    rows: &[&'a Row],
    closed: &HashSet<String>,
    lines: &mut Vec<TreeLine<'a>>,
) {
    let inner = |row: &Row| row.path[folder.len()..].trim_end_matches('/').split_once('/').map(|(name, _)| name.to_owned());
    let folders: BTreeSet<String> = rows.iter().filter_map(|row| inner(row)).collect();
    for name in folders {
        let mut path = format!("{folder}{name}/");
        let below: Vec<&Row> = rows.iter().copied().filter(|row| row.path.starts_with(&path) && row.path != path).collect();
        loop {
            let next = |row: &&Row| row.path[path.len()..].trim_end_matches('/').split_once('/').map(|(name, _)| name.to_owned());
            let Some(only) = below.first().and_then(next) else { break };
            if !below.iter().all(|row| next(row).as_ref() == Some(&only)) {
                break;
            }
            path = format!("{path}{only}/");
        }
        let shown = path.trim_end_matches('/').to_owned();
        let is_closed = closed.contains(&shown);
        lines.push(TreeLine::Folder { name: shown[folder.len()..].to_owned(), path: shown, depth });
        if !is_closed {
            tree_below(&path, depth + 1, &below, closed, lines);
        }
    }
    let files = rows.iter().copied().filter(|row| inner(row).is_none());
    lines.extend(files.map(|row| TreeLine::File { row, depth }));
}

/// The same file has the same key, however its path is written. Windows does not look at capitals.
pub fn same_file_key(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let path = path.trim_start_matches("//?/").trim_end_matches('/');
    if cfg!(windows) { path.to_lowercase() } else { path.to_owned() }
}
