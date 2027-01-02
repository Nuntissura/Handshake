//! Earlier versions of the files that were saved, over a [`Store`] that the host gives.
//!
//! Saving never waits for the store: what was saved goes into a queue, and a thread of the history keeps it. While the
//! store cannot be reached the queue waits; what does not fit in it is a gap that [`History::state`] shows, and that
//! the next version carries as [`Version::missed`].

mod history;
mod rules;
mod store;
mod versions;

pub use history::{FileLeft, History, Left, State, CLOSING};
pub use rules::{Limits, Rules, ALWAYS_LEFT_OUT};
pub use store::{Fault, FileKey, Store, Version, Why};
