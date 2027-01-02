//! Snippets, file paths and spelling marks in the code editor of the window.
//!
//! - [`CodeHelp`] is one for the window: the snippets, the spelling check, and what the settings and the account say.
//! - [`CodeHelp::view`] makes the [`Assist`](handshake_text_view_session::Assist) of one view of a file.
//! - [`CodeHelp::snippet_target`] is what the list of snippets (`handshake_code_tools::insert_snippet`) writes in.

mod help;
mod own_words;
mod place;
mod view;

pub use help::CodeHelp;
