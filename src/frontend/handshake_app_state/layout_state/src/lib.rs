//! Owns the generation and in-flight flag for a layout load, and the baseline autosave compares against.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

#[derive(Debug, PartialEq, Eq)]
pub struct LayoutLoadGeneration(u64);

impl LayoutLoadGeneration {
    pub fn as_u64(&self) -> u64 {
        self.0
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LayoutLoadCompletion {
    Current,
    Retired,
}

impl LayoutLoadCompletion {
    /// Evaluate the host's shutdown flag only for the completing owner.
    /// The caller still holds its publication gate through delivery and wake.
    pub fn may_publish(self, is_shutting_down: impl FnOnce() -> bool) -> bool {
        self == Self::Current && !is_shutting_down()
    }
}

/// The frame owner serializes claim and retirement. Retirement, worker
/// completion and any publication share the host publication gate.
/// Claim does not acquire that gate or wait for a worker.
#[derive(Default)]
pub struct LayoutLoadOwnership {
    in_flight: AtomicBool,
    generation: AtomicU64,
    last_cleared_generation: AtomicU64,
}

impl LayoutLoadOwnership {
    pub fn is_in_flight(&self) -> bool {
        self.in_flight.load(SeqCst)
    }

    /// The frame owner marks its project as loaded after acquiring the flag
    /// and before assigning the generation to a worker.
    pub fn try_claim(&self, mark_loaded: impl FnOnce()) -> Option<LayoutLoadGeneration> {
        if self.in_flight.swap(true, SeqCst) {
            return None;
        }
        mark_loaded();
        Some(LayoutLoadGeneration(
            self.generation.fetch_add(1, SeqCst).wrapping_add(1),
        ))
    }

    /// Hold the host publication gate while invalidating the old generation.
    pub fn retire_under_gate(&self) {
        self.generation.fetch_add(1, SeqCst);
        self.in_flight.store(false, SeqCst);
    }

    /// Hold the host publication gate while completing the worker's generation.
    /// Completion clears ownership independently of whether the result can publish.
    pub fn complete_under_gate(&self, generation: LayoutLoadGeneration) -> LayoutLoadCompletion {
        let generation = generation.0;
        if self.generation.load(SeqCst) != generation {
            return LayoutLoadCompletion::Retired;
        }
        self.in_flight.store(false, SeqCst);
        self.last_cleared_generation.store(generation, SeqCst);
        LayoutLoadCompletion::Current
    }

    /// Diagnostic sample: current generation, last cleared generation, in-flight
    /// flag. These are separate observations, as in the host diagnostic read.
    pub fn snapshot(&self) -> (u64, u64, bool) {
        (
            self.generation.load(SeqCst),
            self.last_cleared_generation.load(SeqCst),
            self.in_flight.load(SeqCst),
        )
    }
}

/// Finds layout edits nobody announced by comparing each frame's layout with a baseline.
///
/// The baseline moves past an edit only when the host has recorded it as dirty. That handoff may be
/// refused, because a save worker can own the layout manager for the length of a request; the edit then
/// stays detected and is offered again on the next frame.
#[derive(Debug)]
pub struct LayoutChangeDetector<T> {
    baseline: Option<T>,
}

impl<T> Default for LayoutChangeDetector<T> {
    fn default() -> Self {
        Self { baseline: None }
    }
}

impl<T: PartialEq> LayoutChangeDetector<T> {
    /// Accepts `layout` as already settled: a seeded default, a restore, or another project's layout.
    pub fn rebaseline(&mut self, layout: T) {
        self.baseline = Some(layout);
    }

    /// Compares this frame's layout. `mark_dirty` runs at most once, for a detected or an `announced`
    /// edit, and returns whether the host recorded it. `observe` returns the same value, and the host
    /// clears its announcement only on `true`. A first observation is a baseline, not an edit.
    pub fn observe(
        &mut self,
        layout: T,
        announced: bool,
        mark_dirty: impl FnOnce() -> bool,
    ) -> bool {
        let edited = self
            .baseline
            .as_ref()
            .is_some_and(|baseline| *baseline != layout);
        let recorded = (edited || announced) && mark_dirty();
        if recorded || !edited {
            self.baseline = Some(layout);
        }
        recorded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, sync::Mutex};

    #[test]
    fn overlap_does_not_stamp_the_project_or_advance_generation() {
        let ownership = LayoutLoadOwnership::default();
        let project = Cell::new(None);
        assert_eq!(ownership.snapshot(), (0, 0, false));

        let first = ownership
            .try_claim(|| {
                assert!(ownership.is_in_flight());
                assert_eq!(ownership.snapshot(), (0, 0, true));
                project.set(Some("first"));
            })
            .unwrap();
        assert_eq!(first.as_u64(), 1);
        assert!(ownership
            .try_claim(|| project.set(Some("second")))
            .is_none());

        assert_eq!(project.get(), Some("first"));
        assert_eq!(ownership.snapshot(), (1, 0, true));
    }

    #[test]
    fn retired_load_cannot_clear_or_publish_during_replacement() {
        let ownership = LayoutLoadOwnership::default();
        let gate = Mutex::new(());
        let retired = ownership.try_claim(|| {}).unwrap();
        {
            let _guard = gate.lock().unwrap();
            ownership.retire_under_gate();
            assert_eq!(ownership.snapshot(), (2, 0, false));
        }
        let replacement = ownership.try_claim(|| {}).unwrap();

        let _guard = gate.lock().unwrap();
        let completion = ownership.complete_under_gate(retired);
        assert_eq!(completion, LayoutLoadCompletion::Retired);
        assert!(!completion.may_publish(|| panic!("retired load must not read shutdown")));
        assert_eq!(ownership.snapshot(), (3, 0, true));

        assert!(ownership
            .complete_under_gate(replacement)
            .may_publish(|| false));
        assert_eq!(ownership.snapshot(), (3, 3, false));
    }

    #[test]
    fn current_completion_clears_during_shutdown_without_publishing() {
        let ownership = LayoutLoadOwnership::default();
        let gate = Mutex::new(());
        let generation = ownership.try_claim(|| {}).unwrap();

        let _guard = gate.lock().unwrap();
        let completion = ownership.complete_under_gate(generation);
        assert_eq!(completion, LayoutLoadCompletion::Current);
        assert_eq!(ownership.snapshot(), (1, 1, false));
        assert!(!completion.may_publish(|| true));
    }

    #[test]
    fn zero_is_a_current_generation_after_wrap() {
        let ownership = LayoutLoadOwnership {
            generation: AtomicU64::new(u64::MAX - 1),
            ..LayoutLoadOwnership::default()
        };
        let gate = Mutex::new(());
        let last = ownership.try_claim(|| {}).unwrap();
        assert_eq!(last.as_u64(), u64::MAX);
        {
            let _guard = gate.lock().unwrap();
            assert!(ownership.complete_under_gate(last).may_publish(|| false));
        }

        let zero = ownership.try_claim(|| {}).unwrap();
        assert_eq!(zero.as_u64(), 0);
        let _guard = gate.lock().unwrap();
        assert_eq!(ownership.snapshot(), (0, u64::MAX, true));
        assert!(ownership.complete_under_gate(zero).may_publish(|| false));
        assert_eq!(ownership.snapshot(), (0, 0, false));
    }

    fn unexpected() -> bool {
        panic!("nothing changed, so nothing may be marked dirty")
    }

    #[test]
    fn first_layout_is_a_baseline_and_not_an_edit() {
        let mut detector = LayoutChangeDetector::default();
        assert!(!detector.observe("a", false, unexpected));
        assert!(!detector.observe("a", false, unexpected));
    }

    #[test]
    fn refused_edit_is_offered_again_until_recorded_once() {
        let mut detector = LayoutChangeDetector::default();
        detector.rebaseline("a");
        assert!(!detector.observe("b", false, || false));
        assert!(!detector.observe("b", false, || false));
        assert!(detector.observe("b", false, || true));
        assert!(!detector.observe("b", false, unexpected));
    }

    #[test]
    fn refused_edit_that_is_undone_is_not_recorded() {
        let mut detector = LayoutChangeDetector::default();
        detector.rebaseline("a");
        assert!(!detector.observe("b", false, || false));
        assert!(!detector.observe("a", false, unexpected));
    }

    #[test]
    fn announcement_stays_with_the_host_until_recorded() {
        let mut detector = LayoutChangeDetector::default();
        detector.rebaseline("a");
        assert!(!detector.observe("a", true, || false));
        assert!(detector.observe("a", true, || true));
        assert!(!detector.observe("a", false, unexpected));
    }

    #[test]
    fn rebaseline_drops_an_edit_of_the_previous_layout() {
        let mut detector = LayoutChangeDetector::default();
        detector.rebaseline("a");
        assert!(!detector.observe("b", false, || false));
        detector.rebaseline("c");
        assert!(!detector.observe("c", false, unexpected));
        assert!(detector.observe("b", false, || true));
    }
}
