//! What is read beside the lists of the folders: the files that Git leaves out, and the names for the filter.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use handshake_code_editor_folder_search::{Names, Scope};
use ignore::gitignore::GitignoreBuilder;
use ignore::Match;

use crate::place::Place;
use crate::undo::{self, Back};
use crate::work::{self, Done, OpenFile, Work};

/// A directory with its entries, and whether each is a folder.
pub(crate) type Listed = (PathBuf, Vec<(PathBuf, bool)>);

pub(crate) enum Answer {
    Ignored { root: PathBuf, ignored: HashSet<PathBuf> },
    Names { root: PathBuf, run: u64, names: Result<Names, String> },
    Done(Done),
}

pub(crate) struct Background {
    pub answers: mpsc::Receiver<Answer>,
    sender: mpsc::Sender<Answer>,
    wake: Arc<dyn Fn() + Send + Sync>,
    stop: Arc<AtomicBool>,
}

impl Background {
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (sender, answers) = mpsc::channel();
        Self { answers, sender, wake, stop: Arc::default() }
    }

    fn run(&self, work: impl FnOnce() -> Answer + Send + 'static) -> Result<(), String> {
        let (sender, wake) = (self.sender.clone(), Arc::clone(&self.wake));
        let thread = std::thread::Builder::new().name("explorer".to_owned());
        let started = thread.spawn(move || {
            // Nobody listens any more when the explorer is gone.
            let _ = sender.send(work());
            wake();
        });
        started.map(drop).map_err(|error| error.to_string())
    }

    /// Without an answer nothing is dimmed.
    pub fn look_for_ignored(&self, root: PathBuf, listed: Vec<Listed>) {
        let _ = self.run(move || {
            let ignored = listed.iter().flat_map(|(dir, entries)| ignored(&root, dir, entries)).collect();
            Answer::Ignored { root, ignored }
        });
    }

    pub fn read_names(&self, run: u64, scope: Scope) -> Result<(), String> {
        let stop = Arc::clone(&self.stop);
        self.run(move || Answer::Names { names: Names::read(&scope, &stop), root: scope.root, run })
    }

    pub fn read_names_of(&self, run: u64, root: PathBuf, place: Arc<dyn Place>) -> Result<(), String> {
        self.run(move || {
            let inside = |path: PathBuf| crate::rows::inside(&root, &path);
            let names = place.names().map(|names| Names::from(names.into_iter().map(inside).collect::<Vec<_>>()));
            Answer::Names { names, root, run }
        })
    }

    /// The names are not needed any more.
    pub fn stop_names(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.stop = Arc::default();
    }

    pub fn start(&self, work: Work, open: Vec<OpenFile>, roots: Vec<PathBuf>) -> Result<(), String> {
        self.run(move || Answer::Done(work::run(work, &open, &roots)))
    }

    pub fn delete_for_good(&self, paths: Vec<PathBuf>, open: Vec<OpenFile>, roots: Vec<PathBuf>) -> Result<(), String> {
        self.run(move || Answer::Done(work::run_for_good(paths, &open, &roots)))
    }

    /// `is_sure`: the person was asked already.
    pub fn start_in(&self, work: Work, place: Arc<dyn Place>, is_sure: bool) -> Result<(), String> {
        self.run(move || match place.question(&work) {
            Ok(Some(text)) if !is_sure => Answer::Done(Done { ask: Some((text, work)), ..Done::default() }),
            Ok(_) => Answer::Done(place.work(work)),
            Err(error) => Answer::Done(Done { failed: vec![error], ..Done::default() }),
        })
    }

    pub fn undo(&self, steps: Vec<Back>, open: Vec<OpenFile>, roots: Vec<PathBuf>) -> Result<(), String> {
        self.run(move || Answer::Done(undo::run(steps, &open, &roots)))
    }

    pub fn undo_in(&self, action: String, place: Arc<dyn Place>) -> Result<(), String> {
        self.run(move || Answer::Done(place.take_back(&action)))
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// By the rule files from `root` down to `dir`. The nearest file with an opinion counts.
fn ignored(root: &Path, dir: &Path, entries: &[(PathBuf, bool)]) -> Vec<PathBuf> {
    let mut rules = Vec::new();
    for folder in dir.ancestors().take_while(|folder| folder.starts_with(root)) {
        let mut builder = GitignoreBuilder::new(folder);
        // A missing file has no rules.
        let _ = builder.add(folder.join(".gitignore"));
        rules.extend(builder.build().ok().filter(|rules| !rules.is_empty()));
    }
    let mut own = GitignoreBuilder::new(root);
    let _ = own.add(root.join(".git").join("info").join("exclude"));
    rules.extend(own.build().ok());
    let is_ignored = |path: &Path, is_dir: bool| {
        let found = rules.iter().map(|rules| rules.matched(path, is_dir)).find(|found| !found.is_none());
        matches!(found, Some(Match::Ignore(_)))
    };
    entries.iter().filter(|(path, is_dir)| is_ignored(path, *is_dir)).map(|(path, _)| path.clone()).collect()
}
