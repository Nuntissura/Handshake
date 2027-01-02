//! What changed between two texts, side by side or in one column: two files, a file and what is saved or on the
//! clipboard, an older version, or many files in one view. The new side can be edited when it is an open file.
//!
//! Other parts show a comparison with [`Comparisons::show`], from any thread.

mod changes;
mod choose;
mod commands;
mod contents;
mod heads;
mod old_lines;
mod older;
mod part;
mod reading;
mod section;
mod side;
mod timeline;
mod top;

pub use contents::{Comparison, Comparisons, Content, Pair};
pub use handshake_text_pane::Options;
pub use older::Sources;
pub use part::part;
pub use section::Choices;

/// The id of the part.
pub const PART: &str = "compare";
