//! Changed lines and authors of the files that are open in the code editor.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use handshake_git::{Change, Read, Side, TextState, Version};
use handshake_page_view::Actor;
use handshake_source_control::{Marker, Markers, TextEdit};

use crate::screen::{inside, now, only_person, Screen};

/// How many commits of one file are read.
const HISTORY: usize = 200;

/// So long nobody types before Git is asked again who changed the lines.
const PAUSE: Duration = Duration::from_millis(600);
/// Of so many files it is known at which change Git was asked. It is asked again for the others.
const FILES: usize = 32;

/// The open files, with the staged text of each and what differs from it now.
#[derive(Default)]
pub(crate) struct Margins(BTreeMap<PathBuf, Open>);

struct Open {
    editor: String,
    /// `None` until Git answered, and for a file that Git does not know or that is no text.
    markers: Option<Markers>,
}

impl Margins {
    pub fn files(&self) -> Vec<PathBuf> {
        self.0.keys().cloned().collect()
    }

    pub fn stored(&mut self, file: &Path, version: &Version) {
        if let Some(open) = self.0.get_mut(file) {
            let is_text = version.state == TextState::Text;
            open.markers = is_text.then(|| Markers::new(version.text.clone(), &open.editor));
        }
    }
}

/// A commit that changed a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Older {
    pub id: String,
    pub subject: String,
    pub author: String,
    /// In seconds since 1970.
    pub time: i64,
    /// What the file was called then, from the folder of the repository on.
    pub path: String,
}

/// For the code editor: marks in the margin, and who changed a line for behind the line and for the status bar. Lines
/// are counted from 0. What comes from Git is there after a next wake of the window.
#[derive(Clone)]
pub struct Margin(pub(crate) Rc<RefCell<Screen>>);

impl Margin {
    /// A file opened in an editor with this text.
    pub fn open(&self, file: &Path, text: &str) {
        let mut screen = self.0.borrow_mut();
        screen.margins.0.insert(file.to_path_buf(), Open { editor: text.to_owned(), markers: None });
        screen.read_margin(file.to_path_buf());
        drop(screen);
        self.read_authors(file);
    }

    /// The text of the editor changed.
    pub fn edited(&self, file: &Path, text: &str) {
        if let Some(open) = self.0.borrow_mut().margins.0.get_mut(file) {
            open.editor = text.to_owned();
            if let Some(markers) = &mut open.markers {
                markers.update(text);
            }
        }
    }

    /// Ask again who changed each line, with the text as it is in the editor: when the person stops typing.
    pub fn read_authors(&self, file: &Path) {
        let mut screen = self.0.borrow_mut();
        let Some((at, path)) = place(&screen, file) else { return };
        let text = screen.margins.0.get(file).map(|open| open.editor.clone());
        let request = screen.git.read(at, Read::Blame { path, commit: None, text });
        screen.send(request);
    }

    pub fn close(&self, file: &Path) {
        let mut screen = self.0.borrow_mut();
        screen.margins.0.remove(file);
        screen.older.retain(|(of, _), _| of != file);
        if let Some((at, path)) = place(&screen, file) {
            screen.git.repositories[at].blames.remove(&path);
        }
    }

    /// The changed lines against what is staged.
    pub fn marks(&self, file: &Path) -> Vec<Marker> {
        self.with(file, |markers| markers.all.clone()).unwrap_or_default()
    }

    /// The lines that stood at a mark before, to show between the lines.
    pub fn old_text(&self, file: &Path, mark: &Marker) -> Option<String> {
        self.with(file, |markers| markers.old_text(mark))
    }

    /// The edit that puts the old lines back. The editor does it, so that undo works.
    pub fn put_back(&self, file: &Path, mark: &Marker) -> Option<TextEdit> {
        self.with(file, |markers| markers.put_back(mark))
    }

    /// Stage the lines of a mark.
    ///
    /// # Errors
    ///
    /// What the person reads, for example that the file is not saved.
    pub fn stage(&self, file: &Path, mark: &Marker, by: Actor) -> Result<(), String> {
        only_person(by)?;
        let mut screen = self.0.borrow_mut();
        if screen.host.unsaved().iter().any(|open| open == file) {
            return Err("Save the file first. Git takes only what is saved.".to_owned());
        }
        let (at, path) = place(&screen, file).ok_or("This file is in no opened repository.")?;
        let key = (path.clone(), Side::Unstaged);
        let Some(change) = screen.git.repositories[at].file_changes.get(&key) else {
            let request = screen.git.read(at, Read::FileChange { path, side: Side::Unstaged });
            screen.send(request);
            return Err("Git is still reading this file. Try again in a moment.".to_owned());
        };
        let (base, new) = (change.base.clone(), change.new.clone());
        let requests = screen.git.change(at, Change::StageLines { path, base, new, lines: Markers::selection(mark) });
        screen.send(requests);
        Ok(())
    }

    /// Who changed a line last, for example `Ann, 3 days ago: Repair the door`.
    pub fn author(&self, file: &Path, line: u32) -> Option<String> {
        let screen = self.0.borrow();
        let (at, path) = place(&screen, file)?;
        screen.git.repositories[at].blames.get(&path)?.text(line + 1, now())
    }

    /// Asks for the commits that changed a file, the newest first. `false`: it is in no opened repository.
    pub fn read_history(&self, file: &Path) -> bool {
        let mut screen = self.0.borrow_mut();
        let Some((at, path)) = place(&screen, file) else { return false };
        let request = screen.git.read(at, Read::FileHistory { path, skip: 0, limit: HISTORY });
        screen.send(request);
        true
    }

    /// `None` until Git answered.
    pub fn history(&self, file: &Path) -> Option<Vec<Older>> {
        let screen = self.0.borrow();
        let (at, path) = place(&screen, file)?;
        let page = screen.git.repositories[at].file_histories.get(&path)?;
        let older = page.entries.iter().map(|(commit, file)| Older {
            id: commit.id.clone(),
            subject: commit.subject.clone(),
            author: commit.author.clone(),
            time: commit.time,
            path: file.path.clone(),
        });
        Some(older.collect())
    }

    /// Asks for the whole text of a file as it was in a commit of its history.
    pub fn read_version(&self, file: &Path, older: &Older) {
        let mut screen = self.0.borrow_mut();
        if let Some((at, _)) = place(&screen, file) {
            screen.read_older(at, file.to_path_buf(), older.path.clone(), older.id.clone());
        }
    }

    /// `None` until Git answered; an error says why it has no text. It is kept until the file is closed.
    pub fn version(&self, file: &Path, older: &Older) -> Option<Result<Version, String>> {
        self.0.borrow().older.get(&(file.to_path_buf(), older.id.clone())).cloned()
    }

    fn with<T>(&self, file: &Path, ask: impl FnOnce(&Markers) -> T) -> Option<T> {
        self.0.borrow().margins.0.get(file)?.markers.as_ref().map(ask)
    }
}

/// Who changed a line of the files in the code editor, by the text as it is there.
pub struct Authors {
    margin: Margin,
    files: RefCell<BTreeMap<PathBuf, Typed>>,
}

struct Typed {
    /// The change of the text that was seen last, and when.
    revision: u64,
    since: Instant,
    /// The commit of the branch when Git was asked.
    asked_at: Option<Option<String>>,
}

/// The answer for one line.
pub enum Author {
    Nobody,
    /// Ask again after this time.
    Later(Duration),
    Says(String),
}

impl Authors {
    pub fn new(margin: Margin) -> Self {
        Self { margin, files: RefCell::default() }
    }

    /// `text` is the whole text at this `revision`, `line` counts from 0. Git is asked when nobody typed for a moment.
    pub fn of_line(&self, file: &Path, revision: u64, text: impl FnOnce() -> String, line: u32) -> Author {
        let mut screen = self.margin.0.borrow_mut();
        let Some((at, path)) = place(&screen, file) else { return Author::Nobody };
        let mut files = self.files.borrow_mut();
        if files.len() >= FILES && !files.contains_key(file) {
            files.clear();
        }
        let is_new = !files.contains_key(file);
        let commit = screen.git.repositories[at].state.as_ref().and_then(|state| state.commit.clone());
        let typed = files.entry(file.to_path_buf()).or_insert(Typed { revision, since: Instant::now(), asked_at: None });
        if typed.revision != revision {
            *typed = Typed { revision, since: Instant::now(), asked_at: None };
            // Its lines are not at the same places any more.
            screen.git.repositories[at].blames.remove(&path);
        }
        if typed.asked_at.as_ref() != Some(&commit) {
            let left = PAUSE.saturating_sub(typed.since.elapsed());
            if !is_new && !left.is_zero() {
                return Author::Later(left);
            }
            typed.asked_at = Some(commit);
            let request = screen.git.read(at, Read::Blame { path: path.clone(), commit: None, text: Some(text()) });
            screen.send(request);
        }
        let says = screen.git.repositories[at].blames.get(&path).and_then(|blame| blame.text(line + 1, now()));
        says.map_or(Author::Nobody, Author::Says)
    }
}

fn place(screen: &Screen, file: &Path) -> Option<(usize, String)> {
    let at = screen.git.repository_of(file)?;
    Some((at, inside(&screen.git.repositories[at].root, file)?))
}
