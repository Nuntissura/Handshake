//! Saving a document: the save state machine, the first save of a new note and the content hash.

pub mod canonical_hash;
pub mod first_save;
mod save_manager;

pub use save_manager::*;
