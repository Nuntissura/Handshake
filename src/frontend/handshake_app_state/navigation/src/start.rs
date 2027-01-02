//! What a work surface starts with, and which page shows a content.

use std::collections::HashMap;

use crate::pane::{DirtyState, LockState, PaneAuthority, PaneId, PaneRecord, PaneType};
use crate::tabs::{TabBarState, TabState};
use crate::Panes;

/// The panes of a new work surface: code, notes and the model chat.
pub fn start_panes(project: &str) -> Vec<PaneRecord> {
    let seeds = [
        ("pane-a", PaneType::CodeSymbol),
        ("pane-b", PaneType::LoomWikiPage),
        ("pane-c", PaneType::RuntimeChat),
    ];
    let record = |(id, kind)| {
        let (lock, dirty) = (LockState::Unlocked, DirtyState::Clean);
        PaneRecord::new(PaneId::from(id), kind, project, None, lock, dirty, PaneAuthority::System)
    };
    seeds.into_iter().map(record).collect()
}

/// One tab for each of these panes, with its page.
pub fn start_tabs() -> HashMap<PaneId, TabBarState> {
    let bar = |pane: PaneRecord| {
        let tabs = vec![TabState::new(pane.pane_type)];
        (pane.pane_id.clone(), TabBarState::new(pane.pane_id, tabs))
    };
    start_panes("").into_iter().map(bar).collect()
}

/// The page that shows this content. The Loom block of a note has the id of its document (`KRD-`), so it opens as the
/// note.
pub fn page_of(kind: PaneType, content: Option<&str>) -> PaneType {
    match content {
        Some(id) if kind == PaneType::LoomBlock && id.starts_with("KRD-") => PaneType::LoomWikiPage,
        _ => kind,
    }
}

impl PaneRecord {
    /// Takes over what the pane shows from its active tab. Whether the record changed.
    pub fn mirror(&mut self, tab: &TabState) -> bool {
        let dirty = if tab.dirty { DirtyState::Dirty } else { DirtyState::Clean };
        if self.pane_type == tab.pane_type && self.content_id == tab.content_id && self.dirty == dirty {
            return false;
        }
        self.pane_type = tab.pane_type.clone();
        self.content_id = tab.content_id.clone();
        self.dirty = dirty;
        true
    }
}

impl Panes {
    /// The next or the previous pane by name comes to the front; after the last comes the first. Whether that is
    /// another pane than before.
    pub fn step(&mut self, forward: bool) -> bool {
        let mut ids: Vec<&PaneId> = self.bars.keys().collect();
        ids.sort();
        let (Some(first), Some(last)) = (ids.first(), ids.last()) else { return false };
        let here = self.active.as_ref().and_then(|active| ids.iter().position(|id| *id == active));
        let next = match here {
            Some(here) if forward => ids[(here + 1) % ids.len()],
            Some(here) => ids[(here + ids.len() - 1) % ids.len()],
            None if forward => first,
            None => last,
        };
        let changed = self.active.as_ref() != Some(next);
        self.active = Some(next.clone());
        changed
    }
}
