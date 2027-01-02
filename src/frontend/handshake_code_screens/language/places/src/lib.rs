//! Where a name in the code is defined and used, on top of `handshake_code_language`.
//!
//! - [`Places`] is one for the window. It answers jumps from a text, holds the small editor between the lines, and gives
//!   the path above a text.
//! - [`parts`] are the list of references, calls and types with the earlier ones, and the outline of the file in front.
//!   The first also carries out the commands that jump.
//! - [`symbols`] finds the symbols of the file and the project for the search bar.

mod ask;
mod found;
mod outline;
mod outline_page;
mod path;
mod references;
mod state;
mod symbols;
mod tree;

pub use ask::Ask;
pub use outline::follow;
pub use state::{How, Places, What};

use handshake_page_view::Place;
use handshake_search_source::Source;
use handshake_shell_part::Part;

pub fn symbols(places: &Places) -> Box<dyn Source> {
    Box::new(symbols::Symbols::new(places.clone()))
}

/// References and outline beside the other parts.
pub fn parts(places: &Places) -> Vec<Box<dyn Part>> {
    let list = references::ReferencesPage::new(places.clone());
    let outline = outline_page::OutlinePage::new(places.clone());
    vec![
        handshake_page_view::part(references::PART, "References", Place::Beside, Box::new(list)),
        handshake_page_view::part(outline_page::PART, "Outline", Place::Beside, Box::new(outline)),
    ]
}
