//! Changed lines and authors of the files that are open in the code editor.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use handshake_git::{Change, Read, Side, TextState, Version};
use handshake_page_view::Actor;
use handshake_source_control::{Marker, Markers, TextEdit};

use crate::screen::{inside, now, only_person, Screen};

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

    fn with<T>(&self, file: &Path, ask: impl FnOnce(&Markers) -> T) -> Option<T> {
        self.0.borrow().margins.0.get(file)?.markers.as_ref().map(ask)
    }
}

fn place(screen: &Screen, file: &Path) -> Option<(usize, String)> {
    let at = screen.git.repository_of(file)?;
    Some((at, inside(&screen.git.repositories[at].root, file)?))
}
