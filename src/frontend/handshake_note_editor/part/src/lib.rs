//! The opened notes, as a part of the product window.
//!
//! [`part`] shows the note that [`handshake_shell_part::OpenTarget::Record`] of the kind `note` asked for. Its text and
//! history come from the backend through `handshake_note_client`; what happens in the text is the work of
//! `handshake_note_pane`. Notes are made, named and listed elsewhere.

mod footnotes;
mod head;
mod kept;
mod opened;
mod part;
mod shown;

use handshake_shell_part::Part;

pub use handshake_note_pane::{CalloutType, View};

/// What the person chose in the settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choices {
    /// The view of a note that is opened.
    pub view: View,
    pub callouts: Vec<CalloutType>,
}

/// What the part asks the window.
pub struct Given {
    /// The open workspace, when the backend confirmed it.
    pub workspace: Box<dyn Fn() -> Option<String>>,
    pub choices: Box<dyn Fn() -> Choices>,
}

/// The part with the id `notes`.
pub fn part(given: Given) -> Box<dyn Part> {
    Box::new(part::NotesPart::new(given))
}
