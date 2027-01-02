//! The opened notes, as a part of the product window.
//!
//! [`part`] shows the note that [`handshake_shell_part::OpenTarget::Record`] of the kind `note` asked for. Its text and
//! history come from the backend through `handshake_note_client`; what happens in the text is the work of
//! `handshake_note_pane`. Notes are made, named and listed elsewhere.

mod arriving;
mod embedded;
mod footnotes;
mod head;
mod kept;
mod media;
mod opened;
mod part;
mod quick;
mod shown;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use handshake_shell_part::shortcuts::Shortcuts;
use handshake_shell_part::{OpenTarget, Part};
use handshake_text_view_session::{Assist, TextDocument};

pub use arriving::{Arrived, Arriving};
pub use handshake_note_interface::NoteId;
pub use handshake_note_media::Media;
pub use handshake_note_pane::embed_loading::naming;
pub use handshake_note_pane::{CalloutType, Followed, LinkKind, NoteOptions, View};
pub use quick::{name_of, Back, Earlier, Keeping, QuickNotes, FOLDER};

/// What the person chose in the settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choices {
    /// The view of a note that is opened.
    pub view: View,
    pub callouts: Vec<CalloutType>,
    pub options: NoteOptions,
}

/// The note in front.
#[derive(Clone)]
pub struct FrontNote {
    pub id: NoteId,
    pub title: String,
    pub document: Arc<TextDocument>,
    /// The byte at which the cursor stands.
    pub caret: usize,
}

/// What other parts ask about the note in front.
#[derive(Clone, Default)]
pub struct InFront {
    note: Rc<RefCell<Option<FrontNote>>>,
    selected: Rc<RefCell<Option<String>>>,
}

impl InFront {
    pub fn note(&self) -> Option<FrontNote> {
        self.note.borrow().clone()
    }

    /// What is selected, when it is within one line: to search for it.
    pub fn selected_words(&self) -> Option<String> {
        self.selected.borrow().clone()
    }
}

/// Where the links of a note lead.
pub trait Links {
    /// For the typing in one view of this note, such as the list of notes after `[[`.
    fn assist(&self, note: &NoteId) -> Box<dyn Assist>;

    /// A link in this note was followed: what the window opens. None: it is opened otherwise, or not known yet.
    fn follow(&mut self, note: &NoteId, link: Followed) -> Option<OpenTarget>;

    /// The text of the link to a file or folder that stays where it is. Files from outside come through [`Arriving`].
    fn to_file(&mut self, note: &NoteId, path: &Path) -> Option<String>;

    /// The text of the link to what is dragged over this note, such as another note. This does not wait. None: nothing can
    /// be linked to it, or not yet; it is asked again when the pointer moves and when it is dropped.
    fn to_target(&mut self, note: &NoteId, target: &OpenTarget) -> Option<String>;

    /// The folder for the pictures and other files of the notes, as the settings give it now.
    fn media(&self) -> Media;
}

/// What the part asks the window.
pub struct Given {
    /// The open workspace, when the backend confirmed it.
    pub workspace: Box<dyn Fn() -> Option<String>>,
    pub choices: Box<dyn Fn() -> Choices>,
    /// The part keeps it up to date; its clones are for other parts.
    pub in_front: InFront,
    pub links: Option<Box<dyn Links>>,
    /// For the keys that the buttons above the note show.
    pub shortcuts: Rc<RefCell<Shortcuts>>,
}

/// The part with the id `notes`.
pub fn part(given: Given) -> Box<dyn Part> {
    Box::new(part::NotesPart::new(given))
}
