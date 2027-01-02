//! Pane and tab decisions taken on a navigation request or a resumed close batch.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Opening content and switching modules share the same fallback when focus is stale.
pub fn module_target_pane<B>(
    active: Option<&Arc<str>>,
    bars: &HashMap<Arc<str>, B>,
) -> Option<Arc<str>> {
    active
        .filter(|id| bars.contains_key(*id))
        .or_else(|| bars.keys().min())
        .cloned()
}

/// Prefer the current note or file to the first matching page, even if it has no content ID.
pub fn module_start<'a, T>(
    active: Option<&'a T>,
    tabs: &'a [T],
    matches: impl Fn(&T) -> bool,
) -> Option<&'a T> {
    active
        .filter(|tab| matches(tab))
        .or_else(|| tabs.iter().find(|tab| matches(tab)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTabCloseTarget<P> {
    pub pane_id: Arc<str>,
    pub pane_type: P,
    pub content_id: Option<String>,
}

/// Consume stale requests and emit one close at a time. The host can suspend the batch
/// for an unsaved note or file. Each resume resolves against the current tab order.
pub fn resume_close<P: Eq, B, T>(
    pending: &mut VecDeque<PendingTabCloseTarget<P>>,
    bars: &HashMap<Arc<str>, B>,
    tabs: impl Fn(&B) -> &[T],
    identity: impl Fn(&T) -> (&P, Option<&str>),
) -> Option<(Arc<str>, usize)> {
    while let Some(target) = pending.pop_front() {
        let locate = |bar: &B| {
            tabs(bar)
                .iter()
                .position(|tab| identity(tab) == (&target.pane_type, target.content_id.as_deref()))
        };
        if let Some(index) = bars.get(&target.pane_id).and_then(&locate) {
            return Some((target.pane_id, index));
        }
        // A tab may have moved. Ties are resolved by pane ID, then tab order.
        if let Some((id, index)) = bars
            .iter()
            .filter_map(|(id, bar)| locate(bar).map(|index| (id, index)))
            .min_by_key(|(id, _)| *id)
        {
            return Some((id.clone(), index));
        }
    }
    None
}

/// A mounted tab was inserted or reactivated. Its pane becomes active.
pub enum Damage {
    TabActivated { pane_id: Arc<str> },
}

/// A block can also be a note. Resolve both effects before transferring the ID to the tab.
pub struct OpenEffects {
    pub damage: Damage,
    pub reload_document: Option<String>,
    pub bind_sidebar: Option<String>,
    pub bind_collection: Option<String>,
}

pub struct OpenRequest<'a> {
    pub pane_id: Arc<str>,
    pub content_id: Option<&'a str>,
    pub requested_block: bool,
    pub opens_note: bool,
    pub opens_collection: bool,
}

impl OpenRequest<'_> {
    /// Called once per open request. Apply the result only after insertion into a mounted pane.
    pub fn update(self, is_new_note: impl FnOnce(&str) -> bool) -> OpenEffects {
        let id = self.content_id.filter(|id| !id.is_empty());
        OpenEffects {
            damage: Damage::TabActivated {
                pane_id: self.pane_id,
            },
            reload_document: id
                .filter(|id| self.opens_note && !is_new_note(id))
                .map(str::to_owned),
            bind_sidebar: id.filter(|_| self.requested_block).map(str::to_owned),
            bind_collection: id.filter(|_| self.opens_collection).map(str::to_owned),
        }
    }
}
