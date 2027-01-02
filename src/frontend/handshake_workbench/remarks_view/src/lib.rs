//! Remarks of persons and models in the product window.
//!
//! [`Remarks`] is one for the whole window. Every view of a text gets [`Remarks::assist`], which shows signs beside the
//! lines and carries out the commands. The pane of that text asks [`Remarks::inset`] before it draws: that is the open
//! thread, to stand between two rows. [`Remarks::list`] is the part with all remarks of the workspace.
//!
//! Whoever is signed in is the one who writes. A model in this window would write as the person, so it cannot: it uses
//! the requests of the backend with a sign-in of its own.

mod assist;
mod held;
mod list;
mod thread;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use handshake_remarks::{Choices, On};
use handshake_shell_part::backend::Backend;
use handshake_shell_part::Part;
use handshake_text_view_session::{Assist, TextDocument};

use held::Held;

/// The id of the part with all remarks.
pub const LIST: &str = "remarks";

/// What it needs of the window.
pub struct Given {
    pub backend: Rc<Backend>,
    /// The open workspace, when the backend confirmed it.
    pub workspace: Box<dyn Fn() -> Option<String>>,
    pub choices: Box<dyn Fn() -> Choices>,
}

/// An open thread, to draw under a line.
pub struct Inset {
    pub line: usize,
    pub part: Box<dyn Part>,
}

#[derive(Clone)]
pub struct Remarks(Rc<RefCell<Held>>);

impl Remarks {
    pub fn new(given: Given) -> Self {
        Self(Rc::new(RefCell::new(Held::new(given))))
    }

    /// For one view of a text. `on`: the note that it shows; for a file None, then the path of the text counts.
    pub fn assist(&self, on: Option<On>) -> Box<dyn Assist> {
        Box::new(assist::RemarksAssist::new(Rc::clone(&self.0), on))
    }

    /// What is to stand between the rows of this text now, when that changed since `seen`, which begins at 0. An inner
    /// None: nothing.
    pub fn inset(&self, document: &Arc<TextDocument>, seen: &mut u64) -> Option<Option<Inset>> {
        let (on, line, rows) = {
            let held = self.0.borrow();
            let (on, text) = held.text_of(document)?;
            if text.opened == *seen {
                return None;
            }
            *seen = text.opened;
            (on.clone(), text.open_line(document), held.choices().limited_height)
        };
        Some(line.map(|line| Inset { line, part: thread::part_of(Rc::clone(&self.0), on, rows) }))
    }

    /// Files or folders got another name here. Their remarks go along.
    pub fn moved(&self, moved: &[(PathBuf, PathBuf)]) {
        let names = moved.iter().filter_map(|(from, to)| Some((from.to_str()?, to.to_str()?)));
        names.for_each(|(from, to)| self.0.borrow_mut().moved(from, to));
    }

    pub fn list(&self) -> Box<dyn Part> {
        list::part_of(Rc::clone(&self.0))
    }
}
