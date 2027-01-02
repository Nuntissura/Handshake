//! Search and replace in the files of a folder, and quick open by file name, without a screen toolkit.
//!
//! A replacement first lists what it changes. It writes exactly that, and only in files that still have the
//! content that was searched and no unsaved text. It can be put back as one action. Edits in the text of the
//! results go the same way.

mod change;
mod choices;
mod names;
mod pattern;
mod read;
mod replacement;
mod results_text;
mod run;
mod scope;
mod search;

pub use change::{Edit, FileChange, LeftAlone};
pub use choices::{Choices, Order, Walk};
pub use names::{split_place, Names, NameFound};
pub use pattern::{Pattern, Query};
pub use replacement::Replacement;
pub use results_text::{target, Header, ResultsText, Target};
pub use run::{FolderSearch, Outcome, OutcomeKind, Unsaved};
pub use scope::{Scope, ALWAYS_HIDDEN, HIDDEN_FROM_SEARCH};
pub use search::{FileFound, Place, MAX_PLACES};
