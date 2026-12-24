//! The tree of a code folder, without the screen toolkit.
//!
//! A directory is listed only when it is opened, on a worker thread, so a folder with 100,000 files is shown
//! at once and `node_modules` or `target` are read only when a person opens them. `.git` is not shown.
//! Links to other places are shown and not followed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::SystemTime;

/// egui frame flag: this workspace has no code index.
pub const NO_INDEX_FLAG: &str = "code-index-absent";
/// egui frame flag: the code editor looked for references and found none.
pub const NOTHING_FOUND_FLAG: &str = "code-references-nothing-found";
/// What symbols, references and code search say while there is no index.
pub const NO_INDEX_NOTE: &str =
    "No code index yet: symbols, references and code search need \"Index this folder\" (left rail).";

/// One name in a listed directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_link: bool,
}

/// One line of the tree as it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    Entry {
        entry: Entry,
        /// Path below the folder, with `/`.
        relative: String,
        depth: usize,
        open: bool,
    },
    /// "Loading…", or why a directory could not be read.
    Note { text: String, depth: usize },
}

type Listed = (Vec<Entry>, Option<SystemTime>);

enum Request {
    List(PathBuf),
    /// List the directories that changed since these times.
    Look(Vec<(PathBuf, Option<SystemTime>)>),
}

enum Listing {
    Loading,
    Ready(Vec<Entry>, Option<SystemTime>),
    Failed(String),
}

fn modified(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|meta| meta.modified()).ok()
}

/// Folders first, then by name without regard to case.
fn list(dir: &Path) -> Result<Listed, String> {
    let time = modified(dir);
    let mut entries = Vec::new();
    for found in std::fs::read_dir(dir).map_err(|error| error.to_string())?.flatten() {
        let name = found.file_name().to_string_lossy().into_owned();
        if name.eq_ignore_ascii_case(".git") {
            continue;
        }
        let kind = found.file_type().ok();
        entries.push(Entry {
            name,
            path: found.path(),
            is_dir: kind.is_some_and(|kind| kind.is_dir()),
            is_link: kind.is_some_and(|kind| kind.is_symlink()),
        });
    }
    entries.sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase(), entry.name.clone()));
    Ok((entries, time))
}

pub struct Tree {
    root: PathBuf,
    listings: HashMap<PathBuf, Listing>,
    open: HashSet<PathBuf>,
    selected: Option<PathBuf>,
    requests: mpsc::Sender<Request>,
    answers: mpsc::Receiver<(PathBuf, Result<Listed, String>)>,
    waiting: usize,
    rows: Vec<Row>,
    stale: bool,
}

impl Tree {
    /// `wake` is called from the worker when there is something new to show.
    pub fn new(root: PathBuf, wake: impl Fn() + Send + 'static) -> Self {
        let (requests, asked) = mpsc::channel::<Request>();
        let (answer, answers) = mpsc::channel();
        // Without a worker the folder stays "Loading…"; nothing else depends on it.
        let _ = std::thread::Builder::new().name("code-folder".to_owned()).spawn(move || {
            for request in asked {
                let changed: Vec<PathBuf> = match request {
                    Request::List(dir) => vec![dir],
                    Request::Look(dirs) => dirs
                        .into_iter()
                        .filter(|(dir, time)| modified(dir) != *time)
                        .map(|(dir, _)| dir)
                        .collect(),
                };
                for dir in changed {
                    let listed = list(&dir);
                    if answer.send((dir, listed)).is_err() {
                        return;
                    }
                    wake();
                }
            }
        });
        let mut tree = Self {
            root: root.clone(),
            listings: HashMap::new(),
            open: HashSet::new(),
            selected: None,
            requests,
            answers,
            waiting: 0,
            rows: Vec::new(),
            stale: true,
        };
        tree.load(&root);
        tree
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn selected(&self) -> Option<&Path> {
        self.selected.as_deref()
    }

    pub fn select(&mut self, path: Option<PathBuf>) {
        self.selected = path;
    }

    /// Whether the listing that shows `path` calls it a folder. No look at the disk, which may be slow. A
    /// link is no folder here.
    pub fn shows_folder(&self, path: &Path) -> bool {
        let listing = path.parent().and_then(|parent| self.listings.get(parent));
        matches!(listing, Some(Listing::Ready(entries, _)) if entries.iter().any(|entry| entry.is_dir && entry.path == path))
    }

    /// The directory a new file or folder goes into: the selected folder, or the one the selection is in.
    /// A link is never followed: a selected link counts as what lies beside it.
    pub fn target_dir(&self) -> PathBuf {
        match &self.selected {
            Some(path) if self.shows_folder(path) => path.clone(),
            Some(path) => path.parent().unwrap_or(&self.root).to_path_buf(),
            None => self.root.clone(),
        }
    }

    fn load(&mut self, dir: &Path) {
        if !matches!(self.listings.get(dir), Some(Listing::Ready(..))) {
            self.listings.insert(dir.to_path_buf(), Listing::Loading);
        }
        self.waiting += usize::from(self.requests.send(Request::List(dir.to_path_buf())).is_ok());
        self.stale = true;
    }

    /// Open or close a folder.
    pub fn toggle(&mut self, dir: &Path) {
        if !self.open.remove(dir) {
            self.open.insert(dir.to_path_buf());
            self.load(dir);
        }
        self.stale = true;
    }

    /// Show what is inside `dir` (after something was made in it).
    pub fn open_and_reload(&mut self, dir: &Path) {
        if dir != self.root {
            self.open.insert(dir.to_path_buf());
        }
        self.load(dir);
    }

    /// List again every directory that is shown.
    pub fn refresh(&mut self) {
        let shown: Vec<PathBuf> = std::iter::once(self.root.clone()).chain(self.open.iter().cloned()).collect();
        for dir in shown {
            self.load(&dir);
        }
    }

    /// Ask the worker to list again the shown directories that changed on disk.
    pub fn look_for_changes(&mut self) {
        let shown: Vec<(PathBuf, Option<SystemTime>)> = std::iter::once(&self.root)
            .chain(self.open.iter())
            .filter_map(|dir| match self.listings.get(dir) {
                Some(Listing::Ready(_, time)) => Some((dir.clone(), *time)),
                _ => None,
            })
            .collect();
        let _ = self.requests.send(Request::Look(shown));
    }

    /// Take what the worker listed. True when the tree changed.
    pub fn take_listings(&mut self) -> bool {
        let mut changed = false;
        while let Ok((dir, listed)) = self.answers.try_recv() {
            self.waiting = self.waiting.saturating_sub(1);
            let listing = match listed {
                Ok((entries, time)) => Listing::Ready(entries, time),
                Err(why) => Listing::Failed(why),
            };
            self.listings.insert(dir, listing);
            changed = true;
        }
        self.stale |= changed;
        changed
    }

    pub fn is_loading(&self) -> bool {
        self.waiting > 0
    }

    /// The lines of the tree, built again only after a change.
    pub fn rows(&mut self) -> &[Row] {
        if self.stale {
            let mut rows = Vec::new();
            self.add_rows(&self.root, 0, &mut rows);
            self.rows = rows;
            self.stale = false;
        }
        &self.rows
    }

    fn add_rows(&self, dir: &Path, depth: usize, rows: &mut Vec<Row>) {
        match self.listings.get(dir) {
            None | Some(Listing::Loading) => rows.push(Row::Note { text: "Loading…".to_owned(), depth }),
            Some(Listing::Failed(why)) => {
                rows.push(Row::Note { text: format!("Cannot read this folder: {why}"), depth });
            }
            Some(Listing::Ready(entries, _)) => {
                for entry in entries {
                    let open = entry.is_dir && self.open.contains(&entry.path);
                    let relative = entry
                        .path
                        .strip_prefix(&self.root)
                        .unwrap_or(&entry.path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    rows.push(Row::Entry { entry: entry.clone(), relative, depth, open });
                    if open {
                        self.add_rows(&entry.path, depth + 1, rows);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settle(tree: &mut Tree) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while tree.is_loading() && std::time::Instant::now() < end {
            tree.take_listings();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!tree.is_loading());
    }

    fn names(tree: &mut Tree) -> Vec<String> {
        tree.rows()
            .iter()
            .filter_map(|row| match row {
                Row::Entry { relative, .. } => Some(relative.clone()),
                Row::Note { .. } => None,
            })
            .collect()
    }

    #[test]
    fn a_folder_is_read_only_when_opened_and_follows_the_disk() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().to_path_buf();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        std::fs::write(root.join("Cargo.toml"), "").unwrap();

        let mut tree = Tree::new(root.clone(), || {});
        settle(&mut tree);
        assert_eq!(names(&mut tree), ["src", "Cargo.toml"]);
        tree.toggle(&root.join("src"));
        settle(&mut tree);
        assert_eq!(names(&mut tree), ["src", "src/lib.rs", "Cargo.toml"]);

        std::fs::write(root.join("src/main.rs"), "").unwrap();
        tree.open_and_reload(&root.join("src"));
        settle(&mut tree);
        assert_eq!(names(&mut tree), ["src", "src/lib.rs", "src/main.rs", "Cargo.toml"]);

        // With a link to elsewhere selected, a new file goes beside the link, not through it.
        #[cfg(windows)]
        {
            let outside = tempfile::tempdir().unwrap();
            let link = root.join("away");
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(outside.path())
                .output()
                .unwrap();
            assert!(made.status.success());
            tree.select(Some(link.clone()));
            assert_eq!(tree.target_dir(), root);
            std::fs::remove_dir(&link).unwrap();
        }
    }
}
