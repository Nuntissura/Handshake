//! Finding notes, as a part of the window: a field for the search words of Obsidian, the recent searches, and results
//! that can be sorted, folded, explained and copied.
//!
//! A result opens as the target of `handshake_note_place`.

mod ask;
mod copy;
mod page;
mod rows;
mod window;

use handshake_shell_part::Part;

pub use ask::{ask, Asked};
pub use window::ID;

/// What the search asks of the rest of the window.
pub struct Given {
    /// The open workspace.
    pub workspace: Box<dyn Fn() -> Option<String>>,
    /// The selected text where the person works, which the search starts with.
    pub selected: Box<dyn Fn() -> Option<String>>,
    /// The setting with the notes that stay out, see `handshake_loom_search_query::Excluded`.
    pub excluded: Box<dyn Fn() -> Vec<String>>,
}

pub fn part(given: Given) -> Box<dyn Part> {
    Box::new(window::NoteSearch::new(given))
}
