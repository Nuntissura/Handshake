//! The small tools of the code editor, as pages that `handshake_page_view` draws.
//!
//! - [`OpenFile`]: a file by part of its name;
//! - [`InsertSnippet`]: the list of snippets;
//! - [`CsvPage`]: a CSV file as a table.
//!
//! The first two are parts of the window, each made by its function. The table is for the pane that shows an open file:
//! it puts the page in a `handshake_page_view::PageView` of its own.

mod csv;
mod open;
mod snippets;
mod wake;

use handshake_code_documents::OpenFiles;
use handshake_shell_part::{Part, Place};

pub use csv::CsvPage;
pub use open::OpenFile;
pub use snippets::{InsertSnippet, Target};
pub use wake::Wake;

/// For `PartContext::show`.
pub const OPEN_FILE: &str = open::PART;
/// For `PartContext::show`.
pub const INSERT_SNIPPET: &str = snippets::PART;

const ABOVE: Place = Place::Above { width: 640.0, height: 440.0 };

pub fn open_file(files: OpenFiles) -> Box<dyn Part> {
    handshake_page_view::part(OPEN_FILE, "Open a file", ABOVE, Box::new(OpenFile::new(files)))
}

pub fn insert_snippet(target: Box<dyn Target>) -> Box<dyn Part> {
    handshake_page_view::part(INSERT_SNIPPET, "Insert a snippet", ABOVE, Box::new(InsertSnippet::new(target)))
}
