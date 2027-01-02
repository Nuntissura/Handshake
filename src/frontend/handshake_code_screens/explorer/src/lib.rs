//! The file tree of the product window, as a part of it.
//!
//! [`part`] draws the opened folders and the open files of [`OpenFiles`]. [`Signs`] takes what is shown beside the names,
//! and what the settings hide. A click or Enter on a file asks the window to open it.

mod around;
mod choose;
mod commands;
mod draw;
mod field;
mod foot;
mod input;
mod lines;
mod part;
mod signs;

pub use handshake_code_documents::OpenFiles;
pub use handshake_code_editor_explorer::{Choices, Entry, Place};
pub use part::part;
pub use signs::Signs;

/// The id of the part.
pub const PART: &str = "explorer";
