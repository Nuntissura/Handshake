//! The small tools of the code editor, as pages that `handshake_page_view` draws.
//!
//! - [`ReplaceInFiles`]: search and replace in the opened folders, seen first and undone as one action;
//! - [`OpenFile`]: a file by part of its name;
//! - [`InsertSnippet`]: the list of snippets;
//! - [`CsvPage`]: a CSV file as a table.
//!
//! Each has a function that makes it a part of the window. What a tool needs of the app is a small trait beside it.

mod csv;
mod open;
mod replace;
mod snippets;
mod wake;

use std::path::PathBuf;

use handshake_shell_part::{Part, Place};

pub use csv::{CsvPage, Document};
pub use open::OpenFile;
pub use replace::{ReplaceInFiles, Written};
pub use snippets::{InsertSnippet, Target};

/// For `PartContext::show`.
pub const OPEN_FILE: &str = open::PART;
/// For `PartContext::show`.
pub const INSERT_SNIPPET: &str = snippets::PART;

const ABOVE: Place = Place::Above { width: 640.0, height: 440.0 };

/// The folders that the person opened.
pub trait Folders {
    fn now(&self) -> Vec<PathBuf>;
    /// The files that were open last, the newest first.
    fn recent(&self) -> Vec<PathBuf>;
}

pub fn replace_in_files(folders: Box<dyn Folders>, written: Box<dyn Written>) -> Box<dyn Part> {
    let page = ReplaceInFiles::new(folders, written);
    handshake_page_view::part(replace::PART, "Search and replace in files", Place::Beside, Box::new(page))
}

pub fn open_file(folders: Box<dyn Folders>) -> Box<dyn Part> {
    handshake_page_view::part(OPEN_FILE, "Open a file", ABOVE, Box::new(OpenFile::new(folders)))
}

pub fn insert_snippet(target: Box<dyn Target>) -> Box<dyn Part> {
    handshake_page_view::part(INSERT_SNIPPET, "Insert a snippet", ABOVE, Box::new(InsertSnippet::new(target)))
}

pub fn csv_table(document: Box<dyn Document>) -> Box<dyn Part> {
    handshake_page_view::part(csv::PART, "Table", Place::Beside, Box::new(CsvPage::new(document)))
}
