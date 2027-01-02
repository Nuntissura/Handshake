//! The one search bar of the window.
//!
//! Handpick reads what is typed, keeps late answers of an earlier search out, and holds the results and the choice.
//! A [`Source`] gives the results in its own order, because Handpick has no ranking. `handshake_page_view` draws.
//! What Handpick does not have either, the first letters of VS Code except `>`, comes from
//! `handshake_code_editor_quick_open`.

mod bar;
mod results;
mod source;

use handshake_page_view::Place;
use handshake_shell_part::Part;

pub use bar::{button, SearchBar};
pub use handpick::{DeliveryStatus, ResultCategory};
pub use handshake_code_editor_quick_open::List;
pub use source::{Found, Item, Query, Source};

/// For `PartContext::show`.
pub const SEARCH: &str = "search-bar";

/// The bar as a part of the window. Of two sources with the same list the last one counts.
///
/// # Errors
///
/// A mistake in the code of Handshake, not of the person.
pub fn part(sources: Vec<Box<dyn Source>>) -> Result<Box<dyn Part>, String> {
    let place = Place::Above { width: 640.0, height: 480.0 };
    Ok(handshake_page_view::part(SEARCH, "Search", place, Box::new(SearchBar::new(sources)?)))
}
