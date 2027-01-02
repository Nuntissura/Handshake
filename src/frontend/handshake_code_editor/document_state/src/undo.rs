use std::borrow::Cow;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Typing within this time is one undo step.
const BATCH_WINDOW: Duration = Duration::from_millis(500);

/// What kind of change an edit is, which decides whether it joins the undo step before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    /// Typed text without a space.
    Typing,
    /// A typed space.
    Space,
    DeleteLeft,
    DeleteRight,
    /// A command, a paste or a new line: always a step of its own.
    Other,
}

impl EditKind {
    /// A step is a word with the space before it, or a row of deletions in one direction. `before_last` is what
    /// came before `last` in the same step.
    fn joins(self, last: EditKind, before_last: Option<EditKind>) -> bool {
        match (last, self) {
            (EditKind::Other, _) | (_, EditKind::Other) => false,
            // `a  b`: after several spaces the next word is a new step.
            (EditKind::Space, EditKind::Typing) => before_last != Some(EditKind::Space),
            (last, next) => last == next,
        }
    }
}

/// One undo step that the host still has to put in its history.
#[derive(Clone, Debug)]
pub struct PendingUndo<B> {
    pub before: B,
    pub after: B,
    pub description: Cow<'static, str>,
    /// This step takes the place of the last one in the history.
    pub replace_tail: bool,
}

/// The undo steps of one document in the order of the edits. `B` is what an undo puts back: the text, or the text
/// with the cursors that belong to it.
pub struct UndoQueue<B> {
    batch_before: Option<B>,
    last_edit_at: Option<Instant>,
    /// The last edit of the running step and the one before it in that step.
    last_kinds: Option<(EditKind, Option<EditKind>)>,
    pending: VecDeque<PendingUndo<B>>,
}

impl<B> Default for UndoQueue<B> {
    fn default() -> Self {
        Self {
            batch_before: None,
            last_edit_at: None,
            last_kinds: None,
            pending: VecDeque::new(),
        }
    }
}

impl<B: Clone> UndoQueue<B> {
    pub fn record(
        &mut self,
        before: B,
        after: B,
        description: impl Into<Cow<'static, str>>,
        now: Instant,
    ) {
        let replace_tail = self
            .last_edit_at
            .is_some_and(|last| now.duration_since(last) <= BATCH_WINDOW);
        self.push(before, after, description.into(), replace_tail);
        self.last_edit_at = Some(now);
    }

    /// Records an edit by what it did instead of by the time. The host calls [`Self::break_batch`] when the
    /// cursors move without an edit.
    pub fn record_kind(
        &mut self,
        before: B,
        after: B,
        description: impl Into<Cow<'static, str>>,
        kind: EditKind,
    ) {
        let joins = self
            .last_kinds
            .is_some_and(|(last, before_last)| kind.joins(last, before_last));
        self.push(before, after, description.into(), joins);
        let held = self.last_kinds.filter(|_| joins).map(|(last, _)| last);
        self.last_kinds = Some((kind, held));
    }

    fn push(&mut self, before: B, after: B, description: Cow<'static, str>, replace_tail: bool) {
        let before = match self.batch_before.take().filter(|_| replace_tail) {
            Some(batch_before) => batch_before,
            None => before,
        };
        self.batch_before = Some(before.clone());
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
    pub fn record_alone(&mut self, before: B, after: B, description: impl Into<Cow<'static, str>>) {
        self.break_batch();
        self.record(before, after, description, Instant::now());
        self.break_batch();
    }

    /// The next typed text starts a new step.
    pub fn break_batch(&mut self) {
        self.batch_before = None;
        self.last_edit_at = None;
        self.last_kinds = None;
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
