//! The search bar under the menus, and the one card that opens below it.
//!
//! What the bar does is in `handshake_search_bar`, which needs no window. Here it is drawn: the field with its x, the pins
//! of the quick notes above it, and the card with the results or with a quick note. That note is the editor of
//! `handshake_note_pane`, as in the part for notes.

mod around;
mod card;
mod face;
mod reveal;

use std::cell::RefCell;
use std::rc::Rc;

use handshake_search_bar::SearchBar;
use handshake_search_source::Source;
use handshake_shell_part::Part;
use handshake_shortcuts::Shortcuts;

/// The id of the part.
pub const SEARCH: &str = "search-bar";

/// The bar as a part of the window. Of two sources with the same list the last one counts.
///
/// # Errors
///
/// A mistake in the code of Handshake, not of the person.
pub fn part(sources: Vec<Box<dyn Source>>, shortcuts: Rc<RefCell<Shortcuts>>) -> Result<Box<dyn Part>, String> {
    Ok(Box::new(card::SearchCard::new(SearchBar::new(sources)?, shortcuts)))
}
