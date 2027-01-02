//! The lines of the tree.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use cabinet::ChildrenState;
use handshake_app_state_code_folder::{Directory, Entry, Tree};

use crate::shown::{Line, Lines, What};
use crate::{Choices, View};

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
    /// Git leaves it out.
    pub ignored: bool,
    /// Bytes of `name` at which the letters of the filter start.
    pub found: Vec<usize>,
}

/// Everything that was read of an opened folder, also below folders that are closed now.
pub(crate) struct Build<'a> {
    pub view: &'a View,
    pub choices: Choices,
    pub tree: &'a Tree,
    /// The rules for files on disk hold for it.
    pub on_disk: bool,
    pub ignored: &'a HashSet<PathBuf>,
    pub lines: &'a mut Lines,
}

pub(crate) fn inside(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

pub(crate) fn root_name(root: &Path) -> String {
    root.file_name().map_or_else(|| root.to_string_lossy(), |name| name.to_string_lossy()).into_owned()
}

impl Build<'_> {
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

    pub fn directory(&mut self, dir: &Path, under: Option<usize>, ignored: bool) {
        let tree = self.tree;
        let entries = match tree.directory(dir) {
            Directory::Loading => return self.lines.state(under, dir, ChildrenState::Loading),
            Directory::Failed(why) => return self.lines.state(under, dir, ChildrenState::Failed(why.to_owned())),
            Directory::Ready(entries) => self.shown(entries, ignored),
        };
        let (folders, files): (Vec<&Entry>, Vec<&Entry>) = entries.into_iter().partition(|entry| entry.is_dir);
        if !self.on_disk {
            for folder in folders {
                self.folder(folder, under, ignored);
            }
            for file in files {
                self.file(file, under, false, false);
            }
            return;
        }
        let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
        let own = dir.file_name().map(|name| name.to_string_lossy()).unwrap_or_default();
        let mut all: Vec<(&Entry, Vec<usize>)> = folders.into_iter().map(|folder| (folder, Vec::new())).collect();
        all.extend(self.view.nesting.nest(&own, &names).into_iter().map(|nest| (files[nest.file], nest.under)));
        all.sort_by(|(one, _), (other, _)| self.choices.compare(one, other));
        for (entry, nested) in all {
            if entry.is_dir {
                self.folder(entry, under, ignored);
                continue;
            }
            let over = self.file(entry, under, !nested.is_empty(), ignored);
            for below in nested {
                self.file(files[below], Some(over), false, ignored);
            }
        }
    }

    fn file(&mut self, file: &Entry, under: Option<usize>, nests: bool, ignored: bool) -> usize {
        let ignored = ignored || self.ignored.contains(&file.path);
        let (what, path) = (What::File { nests }, file.path.clone());
        self.lines.add(under, file.name.clone(), Line { what, path, dirs: Vec::new(), ignored, found: Vec::new() })
    }

    fn folder(&mut self, folder: &Entry, under: Option<usize>, ignored: bool) {
        let tree = self.tree;
        let mut ignored = ignored || self.ignored.contains(&folder.path);
        let (mut path, mut name, mut dirs) = (folder.path.clone(), folder.name.clone(), vec![folder.path.clone()]);
        while self.view.compact {
            let Directory::Ready(entries) = tree.directory(&path) else { break };
            let shown = self.shown(entries, ignored);
            let [only] = shown.as_slice() else { break };
            if !only.is_dir || only.is_link {
                break;
            }
            ignored |= self.ignored.contains(&only.path);
            (path, name) = (only.path.clone(), format!("{name}/{}", only.name));
            dirs.push(path.clone());
        }
        let line = Line { what: What::Folder, path: path.clone(), dirs, ignored, found: Vec::new() };
        let at = self.lines.add(under, name, line);
        self.directory(&path, Some(at), ignored);
    }
}
