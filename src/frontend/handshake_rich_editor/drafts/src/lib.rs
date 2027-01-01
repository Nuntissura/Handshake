//! Draft timing and recovery decisions for a single rich document.

mod draft_manager;

pub use draft_manager::*;

use std::time::{Duration, Instant};

pub const DRAFT_DEBOUNCE: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct DraftProgress {
    dirty_since: Option<Instant>,
    recovery_loaded: bool,
    next_load_request: u64,
}

impl DraftProgress {
    pub fn next_load_request(&mut self) -> Option<u64> {
        self.next_load_request = self.next_load_request.checked_add(1)?;
        Some(self.next_load_request)
    }

    /// The caller has verified the delivery identity and the current editor revision.
    /// A current response can settle recovery even when it offers no draft.
    pub fn finish_load<T>(
        &mut self,
        admitted_version: u64,
        response: Option<(u64, Option<T>)>,
        inspect: impl FnOnce(&T) -> (u64, bool),
    ) -> Option<T> {
        self.recovery_loaded = response.as_ref().is_some_and(|(version, _)| *version == admitted_version);
        if !self.recovery_loaded {
            return None;
        }
        let (version, draft) = response?;
        let draft = draft?;
        let (base, has_content) = inspect(&draft);
        (base == version && has_content).then_some(draft)
    }

    pub fn mark_dirty(&mut self, now: Instant) {
        self.dirty_since.get_or_insert(now);
    }

    pub fn has_waiting_edit(&self) -> bool {
        self.dirty_since.is_some()
    }

    pub fn upsert_due(&self, now: Instant) -> bool {
        self.dirty_since.is_some_and(|since| now.duration_since(since) >= DRAFT_DEBOUNCE)
    }

    pub fn may_upsert(&self, now: Instant, save_in_flight: bool) -> bool {
        !save_in_flight && self.upsert_due(now)
    }

    pub fn reset_debounce(&mut self) {
        self.dirty_since = None;
    }

    pub fn keep_server(&mut self) {
        self.reset_debounce();
        self.recovery_loaded = false;
    }

    pub fn release_ready(&self, confirmed_clear: bool, pending: bool, unresolved: bool) -> bool {
        !self.has_waiting_edit() && (self.recovery_loaded || confirmed_clear) && !pending && !unresolved
    }
}
