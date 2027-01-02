//! Which pane a command or a save is meant for.

use std::collections::BTreeSet;

use crate::pane::{PaneId, PaneType};
use crate::tabs::{TabBarState, TabState};
use crate::Panes;

/// The editor of a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Editor {
    Code,
    Note,
}

impl Editor {
    pub fn of(kind: &PaneType) -> Option<Self> {
        match kind {
            PaneType::CodeSymbol => Some(Self::Code),
            PaneType::LoomWikiPage => Some(Self::Note),
            _ => None,
        }
    }
}

impl Panes {
    /// A pane whose last tab was closed has no editor, whatever its record still says.
    pub fn is_empty(&self, pane: &PaneId) -> bool {
        self.bars.get(pane).is_some_and(|bar| bar.tabs.is_empty())
    }

    /// Whether the pane shows the start note or the code page without a file.
    pub fn shows_default(&self, pane: &PaneId) -> bool {
        let tab = self.bars.get(pane).and_then(TabBarState::active);
        tab.is_none_or(|tab| tab.content_id.as_deref().is_none_or(str::is_empty))
    }

    /// The first tab that is like this, with its pane.
    pub fn find(&self, matches: impl Fn(&TabState) -> bool) -> Option<(PaneId, usize)> {
        let places = self.bars.iter().filter_map(|(pane, bar)| Some((pane.clone(), bar.tabs.iter().position(&matches)?)));
        places.min_by(|a, b| a.0.cmp(&b.0))
    }

    /// The pane that shows the only note with unsaved text. A note behind another tab or in a hidden pane is never
    /// chosen.
    pub fn with_only_unsaved_note(
        &self,
        is_unsaved: impl Fn(&str) -> bool,
        is_hidden: impl Fn(&PaneId) -> bool,
    ) -> Option<PaneId> {
        let note = |tab: &TabState| {
            matches!(tab.pane_type, PaneType::LoomWikiPage).then(|| tab.content_id.clone().unwrap_or_default())
        };
        let notes = self.bars.values().flat_map(|bar| bar.tabs.iter().filter_map(note));
        let unsaved: BTreeSet<String> = notes.filter(|id| is_unsaved(id)).collect();
        let only = unsaved.first().filter(|_| unsaved.len() == 1)?;
        let shows_it = |(pane, bar): &(&PaneId, &TabBarState)| {
            bar.active().and_then(note).as_ref() == Some(only) && !is_hidden(pane)
        };
        self.bars.iter().filter(shows_it).map(|(pane, _)| pane.clone()).min()
    }
}
