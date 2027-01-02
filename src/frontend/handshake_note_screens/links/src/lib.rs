//! The links between notes in the product window.
//!
//! - [`Desk`] knows the notes of the open workspace for everything here; one for the window.
//! - [`Desk::source`] is for the lists after `[[` and `#` in any editor of a note, see `handshake_note_link_typing`.
//! - [`Desk::links`] is what the part with the notes asks about links: follow one, or write one to a file.
//! - [`outline`] shows the headings of the note in front, renames and moves them.
//! - [`part`] shows what links to the note in front, what it links to, and names of notes that are no link yet.

mod desk;
mod follow;
mod gather;
mod outline;
mod page;
mod rows;

use handshake_shell_part::{Part, Place};

pub use desk::{Desk, Given};
pub use handshake_note_link_typing::{Choices, LinkTyping, Source};

/// The id of [`outline`].
pub const OUTLINE: &str = "note-outline";
/// The id of [`part`].
pub const ID: &str = "note-links";

pub fn part(desk: &Desk) -> Box<dyn Part> {
    handshake_page_view::part(ID, "Links of the note", Place::Beside, Box::new(page::LinksPage::new(desk.clone())))
}

pub fn outline(desk: &Desk) -> Box<dyn Part> {
    let page = Box::new(outline::OutlinePage::new(desk.clone()));
    handshake_page_view::part(OUTLINE, "Headings of the note", Place::Beside, page)
}
