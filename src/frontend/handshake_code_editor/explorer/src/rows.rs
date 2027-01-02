//! The lines of the tree.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use handshake_app_state_code_folder::{Directory, Entry, Tree};

use crate::View;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One of several opened folders.
    Root { open: bool },
    Folder { open: bool },
    /// `nested` says whether the files under it are shown; `None` when there are none.
    File { nested: Option<bool> },
    /// "Loading…", or why a directory could not be read.
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub kind: Kind,
    /// For a note, the directory that it is about.
    pub path: PathBuf,
    /// Folders that hold only one folder are on one line with it, with `/` between the names.
    pub name: String,
    pub depth: usize,
    /// What opening and closing acts on: the first folder of the line.
    pub(crate) top: PathBuf,
    /// Git leaves it out.
    pub ignored: bool,
    /// Bytes of `name` at which the letters of the filter start.
    pub found: Vec<usize>,
}

pub(crate) struct Build<'a> {
    pub view: &'a View,
    pub tree: &'a Tree,
    /// The rules for files on disk hold for it.
    pub on_disk: bool,
    /// Files whose nested files are shown.
    pub nests: &'a HashSet<PathBuf>,
    pub ignored: &'a HashSet<PathBuf>,
    pub rows: Vec<Row>,
    /// Folders on one line with the one above, which have to be listed.
    pub to_open: Vec<PathBuf>,
}

pub(crate) fn inside(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

pub(crate) fn root_name(root: &Path) -> String {
    root.file_name().map_or_else(|| root.to_string_lossy(), |name| name.to_string_lossy()).into_owned()
}

impl Build<'_> {
    fn note(&mut self, dir: &Path, text: String, depth: usize) {
        let (path, top) = (dir.to_owned(), dir.to_owned());
        self.rows.push(Row { kind: Kind::Note, path, name: text, depth, top, ignored: false, found: Vec::new() });
    }

    fn shown<'e>(&self, entries: &'e [Entry], ignored: bool) -> Vec<&'e Entry> {
        if !self.on_disk {
            return entries.iter().collect();
        }
        let names: HashSet<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        let hides = |entry: &&Entry| {
            (self.view.hide_ignored && (ignored || self.ignored.contains(&entry.path)))
                || self.view.hidden.hides(&inside(self.tree.root(), &entry.path), |name| names.contains(name))
        };
        entries.iter().filter(|entry| !hides(entry)).collect()
    }

    pub fn directory(&mut self, dir: &Path, depth: usize, ignored: bool) {
        let tree = self.tree;
        let entries = match tree.directory(dir) {
            Directory::Loading => return self.note(dir, "Loading…".to_owned(), depth),
            Directory::Failed(why) => return self.note(dir, format!("Cannot read this folder: {why}"), depth),
            Directory::Ready(entries) => self.shown(entries, ignored),
        };
        let (folders, files): (Vec<&Entry>, Vec<&Entry>) = entries.into_iter().partition(|entry| entry.is_dir);
        for folder in folders {
            self.folder(folder, depth, ignored);
        }
        let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
        let own = dir.file_name().map(|name| name.to_string_lossy()).unwrap_or_default();
        if !self.on_disk {
            return files.into_iter().for_each(|file| self.file(file, depth, None, false));
        }
        for nest in self.view.nesting.nest(&own, &names) {
            let file = files[nest.file];
            let open = self.nests.contains(&file.path);
            self.file(file, depth, (!nest.under.is_empty()).then_some(open), ignored);
            if open {
                nest.under.iter().for_each(|under| self.file(files[*under], depth + 1, None, ignored));
            }
        }
    }

    fn file(&mut self, file: &Entry, depth: usize, nested: Option<bool>, ignored: bool) {
        self.rows.push(Row {
            kind: Kind::File { nested },
            path: file.path.clone(),
            name: file.name.clone(),
            depth,
            top: file.path.clone(),
            ignored: ignored || self.ignored.contains(&file.path),
            found: Vec::new(),
        });
    }

    fn folder(&mut self, folder: &Entry, depth: usize, ignored: bool) {
        let tree = self.tree;
        let open = tree.is_open(&folder.path);
        let mut ignored = ignored || self.ignored.contains(&folder.path);
        let (mut path, mut name) = (folder.path.clone(), folder.name.clone());
        while open && self.view.compact {
            let Directory::Ready(entries) = tree.directory(&path) else { break };
            let shown = self.shown(entries, ignored);
            let [only] = shown.as_slice() else { break };
            if !only.is_dir || only.is_link {
                break;
            }
            if !tree.is_open(&only.path) {
                self.to_open.push(only.path.clone());
                break;
            }
            ignored |= self.ignored.contains(&only.path);
            (path, name) = (only.path.clone(), format!("{name}/{}", only.name));
        }
        let (kind, top) = (Kind::Folder { open }, folder.path.clone());
        self.rows.push(Row { kind, path: path.clone(), name, depth, top, ignored, found: Vec::new() });
        if open {
            self.directory(&path, depth + 1, ignored);
        }
    }
}
