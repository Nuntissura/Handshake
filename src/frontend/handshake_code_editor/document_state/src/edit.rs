use std::sync::atomic::Ordering;
use std::sync::MutexGuard;

use crate::DocumentState;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Actor {
    #[default]
    Person,
    Model,
}

/// Who changes which text. The correlation is the same from the request until the applied change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edit {
    /// The revision of the text that the change was made for.
    pub revision: u64,
    pub actor: Actor,
    pub correlation: u64,
}

/// The document changed after the edit was made for it. Nothing was applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaleEdit;

#[derive(Default)]
pub(crate) struct Edits {
    next_correlation: u64,
    last: Option<Edit>,
}

impl<B> DocumentState<B> {
    fn edits(&self) -> MutexGuard<'_, Edits> {
        self.edits.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// An edit for the text as it is now, to apply later.
    pub fn begin_edit(&self, actor: Actor) -> Edit {
        // The buffer is held, so the revision belongs to the text that the caller sees.
        let _buffer = self.lock_buffer();
        let mut edits = self.edits();
        edits.next_correlation += 1;
        Edit {
            revision: self.revision(),
            actor,
            correlation: edits.next_correlation,
        }
    }

    /// Runs `change` if the document is still at the edit's revision. `change` says whether it changed the
    /// buffer; then the document gets a new revision before anyone else can read the buffer.
    pub fn apply<R>(
        &self,
        edit: &Edit,
        change: impl FnOnce(&mut B) -> (bool, R),
    ) -> Result<R, StaleEdit> {
        let mut buffer = self.lock_buffer();
        if self.revision() != edit.revision {
            return Err(StaleEdit);
        }
        let (changed, result) = change(&mut buffer);
        if changed {
            self.edits().last = Some(*edit);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        Ok(result)
    }

    /// Makes and applies an edit in one step. `change` returns how many places it changed.
    pub fn edit_now(&self, actor: Actor, change: impl FnOnce(&mut B) -> usize) -> usize {
        let mut change = Some(change);
        loop {
            let edit = self.begin_edit(actor);
            let applied = self.apply(&edit, |buffer| {
                let count = change.take().map_or(0, |change| change(buffer));
                (count > 0, count)
            });
            // Another thread came in between: `change` did not run, so it can still follow that text.
            if let Ok(count) = applied {
                return count;
            }
        }
    }

    /// The edit that made the current revision.
    pub fn last_edit(&self) -> Option<Edit> {
        self.edits().last
    }
}
