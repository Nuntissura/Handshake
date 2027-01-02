//! Where a name in the code is defined and used, on top of `handshake_code_language`.
//!
//! - [`Places`] is one for the window. It answers jumps from a text, holds the small editor between the lines, and gives
//!   the path above a text.
//! - [`parts`] are the list of references, calls and types with the earlier ones, the outline of the file in front, and
//!   the field to go to a symbol of the file or project. The first also carries out the commands that jump.

mod ask;
mod found;
mod outline;
mod outline_page;
mod path;
mod references;
mod state;
mod symbols_page;
mod tree;

pub use ask::Ask;
pub use outline::follow;
pub use state::{How, Places, What};

use handshake_page_view::Place;
use handshake_shell_part::Part;

/// References and outline beside the other parts, and the field for a symbol above them.
pub fn parts(places: &Places) -> Vec<Box<dyn Part>> {
    let list = references::ReferencesPage::new(places.clone());
    let outline = outline_page::OutlinePage::new(places.clone());
    let symbols = symbols_page::SymbolsPage::new(places.clone());
    let above = Place::Above { width: 640.0, height: 420.0 };
    vec![
        handshake_page_view::part(references::PART, "References", Place::Beside, Box::new(list)),
        handshake_page_view::part(outline_page::PART, "Outline", Place::Beside, Box::new(outline)),
        handshake_page_view::part(symbols_page::PART, "Go to Symbol", above, Box::new(symbols)),
    ]
}
