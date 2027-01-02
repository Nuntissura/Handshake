//! The tree of the code folder is in its crate; here are the marks that the surfaces of the egui host leave each other.

pub use handshake_app_state_code_folder::{Entry, Row, Tree};
pub use handshake_app_state_code_index::NO_INDEX_NOTE;

/// egui frame flag: this workspace has no code index.
pub const NO_INDEX_FLAG: &str = "code-index-absent";
/// egui frame flag: the code editor looked for references and found none.
pub const NOTHING_FOUND_FLAG: &str = "code-references-nothing-found";
