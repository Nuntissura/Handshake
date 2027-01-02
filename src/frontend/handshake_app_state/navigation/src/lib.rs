//! Which panes there are, which tabs they have, and where something opens. Nothing here happens by itself: a call is
//! the reason, and what it returns is what the host still has to do.

use std::collections::{HashMap, VecDeque};

pub mod modules;
pub mod pane;
pub mod restore;
pub mod start;
pub mod tabs;
pub mod target;

use modules::ModuleId;
use pane::{PaneId, PaneType};
use tabs::{TabBarState, TabState};

/// Where something opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// The pane in front.
    Front,
    /// The tab that shows it already, in whichever pane. Without one: the pane that fits it best.
    Shown,
    /// This pane and no other.
    Pane(PaneId),
}

/// A tab that waits to be closed. It is found again by what it shows, because tabs move in the meantime.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Closing {
    pane: PaneId,
    kind: PaneType,
    content: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Panes {
    pub bars: HashMap<PaneId, TabBarState>,
    /// The pane in front.
    pub active: Option<PaneId>,
    /// The file with unsaved text that a person is asked about before its tab closes.
    pub asks_about: Option<String>,
    closing: VecDeque<Closing>,
}

impl Panes {
    pub fn new(bars: HashMap<PaneId, TabBarState>) -> Self {
        Self { bars, ..Self::default() }
    }

    /// The pane in front, or the first one while none is.
    pub fn front(&self) -> Option<PaneId> {
        self.active.as_ref().filter(|id| self.bars.contains_key(*id)).or_else(|| self.bars.keys().min()).cloned()
    }

    /// The first pane with a tab like this.
    pub fn with_tab(&self, matches: impl Fn(&TabState) -> bool) -> Option<PaneId> {
        self.bars.iter().filter(|(_, bar)| bar.tabs.iter().any(&matches)).map(|(id, _)| id).min().cloned()
    }

    fn in_front(&self, kind: &PaneType) -> Option<PaneId> {
        let pane = self.active.as_ref()?;
        self.bars.get(pane)?.active().filter(|tab| tab.pane_type == *kind)?;
        Some(pane.clone())
    }

    /// The pane for a page of this kind. A note goes to the pane that has notes, other pages to the pane in front.
    pub fn best_for(&self, kind: &PaneType) -> Option<PaneId> {
        let has_one = || self.with_tab(|tab| tab.pane_type == *kind);
        let active = || self.active.clone().filter(|pane| self.bars.contains_key(pane));
        self.in_front(kind)
            .or_else(|| (*kind == PaneType::LoomWikiPage).then(has_one).flatten())
            .or_else(active)
            .or_else(has_one)
            .or_else(|| self.front())
    }

    /// Opens a tab, or goes to it when the pane has it. The pane comes to the front. None without such a pane.
    pub fn open(&mut self, place: Place, tab: TabState) -> Option<PaneId> {
        let pane = match place {
            Place::Front => self.front(),
            Place::Pane(pane) => Some(pane),
            Place::Shown => self
                .with_tab(|open| open.pane_type == tab.pane_type && open.content_id == tab.content_id)
                .or_else(|| self.best_for(&tab.pane_type)),
        }?;
        self.bars.get_mut(&pane)?.insert_tab(tab);
        self.active = Some(pane.clone());
        Some(pane)
    }

    /// Shows a page of this kind, whatever it holds: the one in front, else the first one in the pane, else a new one.
    pub fn show_kind(&mut self, place: Place, kind: &PaneType) -> Option<PaneId> {
        let pane = match place {
            Place::Pane(pane) => Some(pane),
            Place::Front => self.front(),
            Place::Shown => self
                .in_front(kind)
                .or_else(|| self.with_tab(|tab| tab.pane_type == *kind))
                .or_else(|| self.best_for(kind)),
        }?;
        let bar = self.bars.get_mut(&pane)?;
        if bar.active().is_none_or(|tab| tab.pane_type != *kind) {
            match bar.tabs.iter().position(|tab| tab.pane_type == *kind) {
                Some(index) => bar.activate(index),
                None => {
                    bar.insert_tab(TabState::new(kind.clone()));
                }
            }
        }
        self.active = Some(pane.clone());
        Some(pane)
    }

    /// Gives the pane in front the pages of a module, beside what is open in it. The page that is in front stays in
    /// front when it is the module's start page.
    pub fn show_module(&mut self, module: ModuleId) {
        let Some(bar) = self.front().and_then(|pane| self.bars.get_mut(&pane)) else { return };
        let start = module.start_tab();
        let is_start = |tab: &&TabState| modules::is_module_page(tab, &start);
        let content = bar
            .active()
            .filter(is_start)
            .or_else(|| bar.tabs.iter().find(is_start))
            .and_then(|tab| tab.content_id.clone());
        let mut next = TabBarState::new(bar.pane_id.clone(), modules::module_tab_list(module, &bar.tabs));
        let index = next.tabs.iter().position(|tab| tab.pane_type == start && tab.content_id == content);
        next.activate(index.unwrap_or(0));
        *bar = next;
    }

    /// Notes tabs that are to be closed, by their place now. [`Self::next_close`] gives them one at a time.
    pub fn close_later(&mut self, tabs: impl IntoIterator<Item = (PaneId, usize)>) {
        for (pane, index) in tabs {
            let Some(tab) = self.bars.get(&pane).and_then(|bar| bar.tabs.get(index)) else { continue };
            self.closing.push_back(Closing { kind: tab.pane_type.clone(), content: tab.content_id.clone(), pane });
        }
    }

    /// The next tab to close, where it is now. The host stops asking while a person is asked about one.
    pub fn next_close(&mut self) -> Option<(PaneId, usize)> {
        while let Some(closing) = self.closing.pop_front() {
            let place = |bar: &TabBarState| {
                bar.tabs.iter().position(|tab| tab.pane_type == closing.kind && tab.content_id == closing.content)
            };
            let here = self.bars.get(&closing.pane).and_then(place).map(|index| (closing.pane.clone(), index));
            let found = here.or_else(|| {
                let moved = self.bars.iter().filter_map(|(id, bar)| Some((id.clone(), place(bar)?)));
                moved.min_by(|a, b| a.0.cmp(&b.0))
            });
            if found.is_some() {
                return found;
            }
        }
        None
    }

    /// The person keeps the tabs: what still waited stays open.
    pub fn keep_open(&mut self) {
        self.closing.clear();
    }
}
