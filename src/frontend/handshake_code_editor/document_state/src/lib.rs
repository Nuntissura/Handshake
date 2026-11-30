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

#[cfg(test)]
mod tests {
    use super::DocumentState;

    #[test]
    fn snapshot_keeps_text_from_before_later_edits() {
        let state = DocumentState::new(String::from("first"));
        let snapshot = state.snapshot();

        state.lock_buffer().push_str(" edit");

        assert_eq!(snapshot, "first");
        assert_eq!(state.snapshot(), "first edit");
    }

    #[test]
    fn completed_save_keeps_the_captured_revision() {
        let state = DocumentState::new(String::new());
        assert_eq!(state.revision(), 1);
        assert_eq!(state.saved_revision(), 1);

        state.bump_revision();
        let saving_revision = state.revision_acquire();
        state.bump_revision();
        assert_eq!(state.revision(), 3);
        assert_eq!(state.saved_revision(), 1);

        state.mark_revision_saved(saving_revision);
        assert_eq!(state.saved_revision(), 2);

        state.mark_current_revision_saved();
        assert_eq!(state.saved_revision(), 3);
    }

    #[test]
    fn poisoned_lock_recovers_the_retained_buffer() {
        let state = DocumentState::new(String::from("first"));

        let edit = std::panic::catch_unwind(|| {
            let mut buffer = state.lock_buffer();
            buffer.push_str(" edit");
            panic!("test buffer lock recovery");
        });

        assert!(edit.is_err());
        assert_eq!(state.snapshot(), "first edit");
    }
}
