//! The tree of the code folder is in its crate; here are the marks that the surfaces of the egui host leave each other.

pub use handshake_app_state_code_folder::{Entry, Row, Tree};

/// egui frame flag: this workspace has no code index.
pub const NO_INDEX_FLAG: &str = "code-index-absent";
/// egui frame flag: the code editor looked for references and found none.
pub const NOTHING_FOUND_FLAG: &str = "code-references-nothing-found";
/// What symbols, references and code search say while there is no index.
pub const NO_INDEX_NOTE: &str =
    "No code index yet: symbols, references and code search need \"Index this folder\" (left rail).";
