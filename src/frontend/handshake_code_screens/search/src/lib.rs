//! Searching the files of the opened folders, as parts of the window:
//!
//! - [`search_view`]: search with pattern, case, whole words, and files to take or skip; replace one place, one file or
//!   all, after showing what changes; the results as text in a tab.
//! - [`quick_search`]: type, and go to one of the places.
//! - [`todo_list`]: the comments with a tag such as TODO.

mod common;
mod quick;
mod todos;
mod view;

use handshake_code_documents::OpenFiles;
use handshake_page_view::part;
use handshake_shell_part::{Part, Place};

pub use common::{Rules, SearchRules};

pub fn search_view(files: OpenFiles, rules: Rules) -> Box<dyn Part> {
    part(view::PART, "Search", Place::Beside, Box::new(view::SearchView::new(files, rules)))
}

pub fn quick_search(files: OpenFiles, rules: Rules) -> Box<dyn Part> {
    let above = Place::Above { width: 720.0, height: 460.0 };
    part(quick::PART, "Quick search", above, Box::new(quick::QuickSearch::new(files, rules)))
}

pub fn todo_list(files: OpenFiles, rules: Rules) -> Box<dyn Part> {
    part(todos::PART, "TODO comments", Place::Beside, Box::new(todos::TodoList::new(files, rules)))
}
