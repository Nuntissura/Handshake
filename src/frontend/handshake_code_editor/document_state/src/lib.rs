use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Owns one buffer and the live and durable revisions associated with it.
pub struct DocumentState<B> {
    buffer: Mutex<B>,
    revision: AtomicU64,
    saved_revision: AtomicU64,
}

impl<B> DocumentState<B> {
    pub fn new(buffer: B) -> Self {
        Self {
            buffer: Mutex::new(buffer),
            revision: AtomicU64::new(1),
            saved_revision: AtomicU64::new(1),
        }
    }

    pub fn lock_buffer(&self) -> MutexGuard<'_, B> {
        self.buffer.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn snapshot(&self) -> B
    where
        B: Clone,
    {
        self.lock_buffer().clone()
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn revision_acquire(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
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
