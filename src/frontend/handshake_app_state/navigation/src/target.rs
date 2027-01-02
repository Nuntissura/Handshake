//! Which pane a command or a save is meant for.

use std::collections::{BTreeSet, HashMap};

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

impl TabState {
    /// The code file this tab shows: empty for the code page without a file, which also stands in for a file that is
    /// not loaded. Nothing for a tab of another kind.
    pub fn code_file(&self, is_loaded: impl Fn(&str) -> bool) -> Option<&str> {
        let file = self.content_id.as_deref().unwrap_or_default();
        (self.pane_type == PaneType::CodeSymbol).then(|| if is_loaded(file) { file } else { "" })
    }
}

impl TabState {
    /// The note this tab shows: nothing for the start note or a tab of another kind.
    pub fn note(&self) -> Option<&str> {
        let id = self.content_id.as_deref().filter(|id| !id.trim().is_empty());
        id.filter(|_| self.pane_type == PaneType::LoomWikiPage)
    }
}

/// Which document the editor of each pane showed last. A page that is no editor changes nothing, so its user still
/// gets the document before it.
#[derive(Debug, Clone, Default)]
pub struct EditorsSeen(HashMap<PaneId, (String, PaneType, String)>);

impl EditorsSeen {
    /// The panes whose editor shows another document than before. New notes do not count yet.
    pub fn changed(&mut self, workspace: &str, panes: &Panes, is_new_note: impl Fn(&str) -> bool) -> Vec<PaneId> {
        let mut changed = Vec::new();
        for (pane, tab) in panes.bars.iter().filter_map(|(pane, bar)| Some((pane, bar.active()?))) {
            let document = tab.content_id.as_deref().unwrap_or_default().trim();
            if Editor::of(&tab.pane_type).is_none() || document.is_empty() || is_new_note(document) {
                continue;
            }
            let now = (workspace.to_owned(), tab.pane_type.clone(), document.to_owned());
            if self.0.insert(pane.clone(), now.clone()).is_some_and(|before| before != now) {
                changed.push(pane.clone());
            }
        }
        changed
    }
}

impl Panes {
    /// Every note in front of a pane, as pane and note.
    pub fn notes_in_front(&self) -> Vec<(String, String)> {
        let note = |(pane, bar): (&PaneId, &TabBarState)| Some((pane.to_string(), bar.active()?.note()?.to_owned()));
        self.bars.iter().filter_map(note).collect()
    }

    /// The panes that have the start note in front.
    pub fn with_start_note(&self) -> Vec<String> {
        let is_start = |tab: &TabState| tab.pane_type == PaneType::LoomWikiPage && tab.note().is_none();
        let shows = |(_, bar): &(&PaneId, &TabBarState)| bar.active().is_some_and(is_start);
        let mut panes: Vec<String> = self.bars.iter().filter(shows).map(|(pane, _)| pane.to_string()).collect();
        panes.sort();
        panes
    }

    /// The panes that have this note in a tab.
    pub fn with_note(&self, note: &str) -> Vec<String> {
        let has = |(_, bar): &(&PaneId, &TabBarState)| bar.tabs.iter().any(|tab| tab.note() == Some(note));
        self.bars.iter().filter(has).map(|(pane, _)| pane.to_string()).collect()
    }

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

    /// The first pane that has a tab like this in front.
    pub fn showing(&self, matches: impl Fn(&TabState) -> bool) -> Option<PaneId> {
        let shows = |(_, bar): &(&PaneId, &TabBarState)| bar.active().is_some_and(&matches);
        self.bars.iter().filter(shows).map(|(pane, _)| pane.clone()).min()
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
