//! JSON and YAML by their schema.
//!
//! - [`address_for`]: which schema a document has. It names one itself, or its file name is known, as in VS Code.
//! - [`Store::schema`]: reads that schema. The drafts of JSON Schema themselves are built in, as in VS Code. Everything
//!   else comes from the web or from a file, and only when the caller says that the person trusts the folder. What was
//!   fetched stays in a folder of Handshake, so that it also works without internet.
//! - [`Schema::check`] and [`Schema::complete`] only compute; for a large text call them away from the screen.
//!
//! A schema only describes: nothing of it runs.

mod check;
mod complete;
mod cursor;
mod known;
mod read;
mod schema;
mod store;

pub use check::Finding;
pub use complete::{Suggestion, SuggestionKind};
pub use known::{address_for, Address};
pub use schema::Schema;
pub use store::Store;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Json,
    /// YAML has JSON with comments in it, but not the other way round.
    Yaml,
}
