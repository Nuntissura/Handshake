//! Changes to files and folders.

use std::path::{Path, PathBuf};

use handshake_app_state_document_lifecycle::code_path;
use handshake_code_editor_files::{copy_into, delete_for_good, keep_inside, move_into, new_file, new_folder, recycle, rename};

use crate::undo::Back;

/// Nothing here replaces another file, and deleting goes to the Recycle Bin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    NewFile { dir: PathBuf, name: String },
    NewFolder { dir: PathBuf, name: String },
    Rename { path: PathBuf, name: String },
    /// `from` can also come from another program.
    Copy { from: Vec<PathBuf>, into: PathBuf },
    Move { from: Vec<PathBuf>, into: PathBuf },
    Delete { paths: Vec<PathBuf> },
}

/// A file in a tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFile {
    pub path: PathBuf,
    pub unsaved: bool,
}

/// What became of a [`Work`]. A part of it can have gone well.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Done {
    pub made: Vec<PathBuf>,
    /// Open this new file.
    pub to_open: Option<PathBuf>,
    /// Old and new place; without a new place it was deleted. Tabs and the file history follow these.
    pub moved: Vec<(PathBuf, Option<PathBuf>)>,
    /// How it is taken back, in the order in which it was done.
    pub undo: Vec<Back>,
    /// Nothing was done yet: the person is asked this first, and [`start_sure`](crate::Explorer::start_sure) does it.
    pub ask: Option<(String, Work)>,
    /// Sentences for the person.
    pub failed: Vec<String>,
}

impl Done {
    fn made(&mut self, path: PathBuf) {
        self.undo.push(Back::Remove { path: path.clone() });
        self.made.push(path);
    }

    fn moved(&mut self, from: PathBuf, to: PathBuf) {
        self.undo.push(Back::Move { from: to.clone(), to: from.clone() });
        self.moved.push((from, Some(to)));
    }
}

pub(crate) fn name_of(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Opened folders, and the files in tabs.
pub(crate) struct Around<'a> {
    pub roots: &'a [PathBuf],
    pub open: &'a [OpenFile],
}

impl Around<'_> {
    pub fn allow_dir(&self, dir: Option<&Path>) -> Result<(), String> {
        let root = self.roots.iter().find(|root| keep_inside(Some(root), dir).is_ok());
        keep_inside(root.map(PathBuf::as_path), dir)
    }

    /// Only what lies in an opened folder leaves its place, never an opened folder itself, and no file whose text in
    /// a tab is not saved.
    pub fn allow_leaving(&self, path: &Path) -> Result<(), String> {
        if self.roots.iter().any(|root| root == path) {
            return Err(format!("{} is an opened folder. It was not changed.", name_of(path)));
        }
        self.allow_dir(path.parent())?;
        let below = code_path::key(path);
        let start = format!("{below}/");
        let unsaved = self.open.iter().filter(|file| file.unsaved).map(|file| code_path::key(&file.path));
        if unsaved.into_iter().any(|key| key == below || key.starts_with(&start)) {
            return Err(format!("{} has unsaved text. Save or close it first; it was not changed.", name_of(path)));
        }
        Ok(())
    }
}

/// Without the Recycle Bin. It is no [`Work`], so that it is never done where the other ways to delete were meant.
pub(crate) fn run_for_good(paths: Vec<PathBuf>, open: &[OpenFile], roots: &[PathBuf]) -> Done {
    let mut done = Done::default();
    let around = Around { roots, open };
    for path in paths {
        match around.allow_leaving(&path).and_then(|()| delete_for_good(&path)) {
            Ok(()) => done.moved.push((path, None)),
            Err(why) => done.failed.push(why),
        }
    }
    done
}

pub(crate) fn run(work: Work, open: &[OpenFile], roots: &[PathBuf]) -> Done {
    let around = Around { roots, open };
    let mut done = Done::default();
    let result = match work {
        Work::NewFile { dir, name } => around.allow_dir(Some(&dir)).and_then(|()| new_file(&dir, &name)).map(|path| {
            done.made(path.clone());
            done.to_open = Some(path);
        }),
        Work::NewFolder { dir, name } => {
            around.allow_dir(Some(&dir)).and_then(|()| new_folder(&dir, &name)).map(|path| done.made(path))
        }
        Work::Rename { path, name } => around
            .allow_leaving(&path)
            .and_then(|()| rename(&path, &name))
            .map(|new| done.moved(path, new)),
        Work::Copy { from, into } => around.allow_dir(Some(&into)).map(|()| {
            for path in from {
                match copy_into(&path, &into) {
                    Ok((copy, left_out)) => {
                        done.made(copy);
                        if !left_out.is_empty() {
                            done.failed.push(format!("{} links in {} were not copied.", left_out.len(), name_of(&path)));
                        }
                    }
                    Err(why) => done.failed.push(why),
                }
            }
        }),
        Work::Move { from, into } => around.allow_dir(Some(&into)).map(|()| {
            for path in from.into_iter().filter(|path| path.parent() != Some(into.as_path())) {
                match around.allow_leaving(&path).and_then(|()| move_into(&path, &into)) {
                    Ok(new) => done.moved(path, new),
                    Err(why) => done.failed.push(why),
                }
            }
        }),
        Work::Delete { paths } => {
            for path in paths {
                match around.allow_leaving(&path).and_then(|()| recycle(&path)) {
                    Ok(in_the_bin) => {
                        done.undo.push(Back::Restore { in_the_bin, path: path.clone() });
                        done.moved.push((path, None));
                    }
                    Err(why) => done.failed.push(why),
                }
            }
            Ok(())
        }
    };
    done.failed.extend(result.err());
    done
}
