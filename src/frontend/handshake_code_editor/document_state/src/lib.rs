//! The document of the code editor: its buffer, revisions and edits, and what its file looks like.

mod edit;
pub mod file_meta;
mod undo;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

pub use edit::{Actor, Edit, StaleEdit};
pub use undo::{EditKind, PendingUndo, UndoQueue};

/// Owns one buffer and the live and durable revisions associated with it.
pub struct DocumentState<B> {
    buffer: Mutex<B>,
    revision: AtomicU64,
    saved_revision: AtomicU64,
    edits: Mutex<edit::Edits>,
}

impl<B> DocumentState<B> {
    pub fn new(buffer: B) -> Self {
        Self {
            buffer: Mutex::new(buffer),
            revision: AtomicU64::new(1),
            saved_revision: AtomicU64::new(1),
            edits: Mutex::default(),
        }
    }

    /// The buffer for reading. A change goes through [`Self::edit_now`] or [`Self::apply`].
    pub fn lock_buffer(&self) -> MutexGuard<'_, B> {
        self.buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn snapshot(&self) -> B
    where
        B: Clone,
    {
        self.lock_buffer().clone()
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn saved_revision(&self) -> u64 {
        self.saved_revision.load(Ordering::Relaxed)
    }

    pub fn mark_revision_saved(&self, revision: u64) {
        self.saved_revision.store(revision, Ordering::Relaxed);
    }

    pub fn mark_current_revision_saved(&self) {
        self.mark_revision_saved(self.revision());
    }
}
