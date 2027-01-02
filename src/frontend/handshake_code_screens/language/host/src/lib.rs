//! The language servers of the open files, in the product window.
//!
//! - [`Languages`] is one for the window: it gives the texts to the servers of their language, puts what is wrong as marks
//!   in the texts, and does renaming, formatting and edits over several files. What an edit would change is shown first.
//! - [`parts`] are the list of problems, where a person also answers whether a folder is trusted and agrees to an edit, and
//!   the field for a new name.
//!
//! What helps while typing stands on top of it: it asks the server of [`Languages::place`].

mod languages;
mod places;
mod problems;
mod rename;
mod saving;
mod state;
mod tabs;

pub use handshake_code_editor_language_server::LspClient;
pub use handshake_code_trust::AccountTrust;
pub use languages::{Home, Languages, Served};
pub use places::{position, range};

use handshake_page_view::Place;
use handshake_shell_part::Part;

/// The list of problems beside the other parts, and the field for a new name above them.
pub fn parts(languages: &Languages) -> Vec<Box<dyn Part>> {
    let problems = problems::ProblemsPage::new(languages.clone());
    let rename = rename::RenamePage::new(languages.clone());
    let above = Place::Above { width: 480.0, height: 190.0 };
    vec![
        handshake_page_view::part(problems::PART, "Problems", Place::Beside, Box::new(problems)),
        handshake_page_view::part(rename::PART, "Rename", above, Box::new(rename)),
    ]
}
