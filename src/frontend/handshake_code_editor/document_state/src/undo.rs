use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Typing within this time is one undo step.
const BATCH_WINDOW: Duration = Duration::from_millis(500);

/// One undo step that the host still has to put in its history.
#[derive(Clone, Debug)]
pub struct PendingUndo<B> {
    pub before: B,
    pub after: B,
    pub description: &'static str,
    /// This step takes the place of the last one in the history.
    pub replace_tail: bool,
}

/// The undo steps of one document in the order of the edits.
pub struct UndoQueue<B> {
    batch_before: Option<B>,
    last_edit_at: Option<Instant>,
    pending: VecDeque<PendingUndo<B>>,
}

impl<B> Default for UndoQueue<B> {
    fn default() -> Self {
        Self {
            batch_before: None,
            last_edit_at: None,
            pending: VecDeque::new(),
        }
    }
}

impl<B: Clone> UndoQueue<B> {
    pub fn record(&mut self, before: B, after: B, description: &'static str, now: Instant) {
        let replace_tail = self
            .last_edit_at
            .is_some_and(|last| now.duration_since(last) <= BATCH_WINDOW);
        let before = match self.batch_before.take().filter(|_| replace_tail) {
            Some(batch_before) => batch_before,
            None => before,
        };
        self.batch_before = Some(before.clone());
        self.last_edit_at = Some(now);
        if let Some(tail) = self.pending.back_mut().filter(|_| replace_tail) {
            tail.after = after;
            tail.description = description;
            return;
        }
        self.pending.push_back(PendingUndo {
            before,
            after,
            description,
            replace_tail,
        });
    }

    /// One step of its own, whatever was typed just before or after it.
    pub fn record_alone(&mut self, before: B, after: B, description: &'static str) {
        self.break_batch();
        self.record(before, after, description, Instant::now());
        self.break_batch();
    }

    /// The next typed text starts a new step.
    pub fn break_batch(&mut self) {
        self.batch_before = None;
        self.last_edit_at = None;
    }

    pub fn clear(&mut self) {
        self.break_batch();
        self.pending.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn take_next(&mut self) -> Option<PendingUndo<B>> {
        self.pending.pop_front()
    }

    pub fn take_last(&mut self, description: &str) -> Option<PendingUndo<B>> {
        let index = self
            .pending
            .iter()
            .rposition(|step| step.description == description)?;
        self.pending.remove(index)
    }
}
