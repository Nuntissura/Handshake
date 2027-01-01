//! Snippets in the format of VS Code, and completion of file paths and package names, without a screen toolkit.

mod expand;
mod library;
mod parse;
mod paths;
mod session;
mod transform;
mod variables;

pub use expand::{Inserted, Layout, Stop, StopPlace};
pub use library::{Library, Snippet};
pub use paths::{suggest_in_string, Kind, Suggestion, Suggestions};
pub use session::Session;
pub use transform::Transform;
pub use variables::Facts;
