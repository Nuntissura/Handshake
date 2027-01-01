//! The tabs of the terminal. A tab holds one terminal, or several side by side. Only the arrangement: no shells.

use serde::{Deserialize, Serialize};

/// Stays with a terminal as long as it is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TerminalId(pub u64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Location {
    #[default]
    Panel,
    /// Among the tabs of the code editor.
    Editor,
    OwnWindow,
}

/// Names, icons and colours a person gave. Empty means: what the shell itself has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Label {
    pub name: Option<String>,
    pub icon: Option<String>,
    pub color: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pane<T> {
    pub terminal: T,
    /// Part of the width of the tab; the parts of a tab add up to 1.
    pub part: f32,
    pub label: Label,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tab<T> {
    pub panes: Vec<Pane<T>>,
    /// The pane that keys go to when the tab is in front.
    pub active: usize,
    pub location: Location,
}

impl<T> Tab<T> {
    pub fn active_pane(&self) -> &Pane<T> {
        &self.panes[self.active]
    }

    fn even(&mut self) {
        let part = 1.0 / self.panes.len() as f32;
        self.panes.iter_mut().for_each(|pane| pane.part = part);
    }
}

/// The arrangement. Every tab has at least one pane.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tabs<T> {
    tabs: Vec<Tab<T>>,
    active: usize,
}

impl<T> Default for Tabs<T> {
    fn default() -> Self {
        Self { tabs: Vec::new(), active: 0 }
    }
}

/// Narrowest pane that dragging an edge leaves.
const NARROWEST: f32 = 0.05;

impl<T: Copy + PartialEq> Tabs<T> {
    pub fn all(&self) -> &[Tab<T>] {
        &self.tabs
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn terminals(&self) -> impl Iterator<Item = T> + '_ {
        self.tabs.iter().flat_map(|tab| tab.panes.iter().map(|pane| pane.terminal))
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    /// The terminal that keys go to while the terminal has the focus.
    pub fn active(&self) -> Option<T> {
        self.tabs.get(self.active).map(|tab| tab.active_pane().terminal)
    }

    /// Tab and pane.
    pub fn find(&self, terminal: T) -> Option<(usize, usize)> {
        self.tabs.iter().enumerate().find_map(|(index, tab)| {
            tab.panes.iter().position(|pane| pane.terminal == terminal).map(|pane| (index, pane))
        })
    }

    pub fn label(&self, terminal: T) -> Option<&Label> {
        self.find(terminal).map(|(tab, pane)| &self.tabs[tab].panes[pane].label)
    }

    pub fn label_mut(&mut self, terminal: T) -> Option<&mut Label> {
        self.find(terminal).map(|(tab, pane)| &mut self.tabs[tab].panes[pane].label)
    }

    /// A new tab behind the active one, which becomes the active one.
    pub fn open(&mut self, terminal: T, label: Label, location: Location) {
        let at = if self.tabs.is_empty() { 0 } else { self.active + 1 };
        self.tabs.insert(at, Tab { panes: vec![Pane { terminal, part: 1.0, label }], active: 0, location });
        self.active = at;
    }

    /// Puts a new terminal to the right of another, in the same tab.
    pub fn split(&mut self, beside: T, terminal: T, label: Label) -> bool {
        let Some((tab, pane)) = self.find(beside) else {
            return false;
        };
        let group = &mut self.tabs[tab];
        group.panes.insert(pane + 1, Pane { terminal, part: 0.0, label });
        group.active = pane + 1;
        group.even();
        self.active = tab;
        true
    }

    /// Takes a terminal out. Its neighbour becomes active.
    pub fn remove(&mut self, terminal: T) -> Option<Pane<T>> {
        let (index, pane) = self.find(terminal)?;
        let tab = &mut self.tabs[index];
        let removed = tab.panes.remove(pane);
        if tab.panes.is_empty() {
            self.tabs.remove(index);
            if index < self.active {
                self.active -= 1;
            }
            self.active = self.active.min(self.tabs.len().saturating_sub(1));
        } else {
            tab.active = if pane < tab.active { tab.active - 1 } else { tab.active.min(tab.panes.len() - 1) };
            tab.even();
        }
        Some(removed)
    }

    /// Another terminal in the place of this one, as after a restart.
    pub fn replace(&mut self, terminal: T, with: T) -> bool {
        let Some((tab, pane)) = self.find(terminal) else {
            return false;
        };
        self.tabs[tab].panes[pane].terminal = with;
        true
    }

    pub fn activate(&mut self, terminal: T) -> bool {
        let Some((tab, pane)) = self.find(terminal) else {
            return false;
        };
        self.active = tab;
        self.tabs[tab].active = pane;
        true
    }

    /// The next tab, or the one before; round at the ends.
    pub fn next_tab(&mut self, back: bool) {
        self.active = around(self.active, self.tabs.len(), back);
    }

    /// The next pane of the active tab, or the one before.
    pub fn next_pane(&mut self, back: bool) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.active = around(tab.active, tab.panes.len(), back);
        }
    }

    /// Moves a tab to another position.
    pub fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let active = self.active();
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        if let Some(active) = active {
            self.activate(active);
        }
    }

    /// Puts a pane beside another one, also from another tab.
    pub fn join(&mut self, terminal: T, beside: T) -> bool {
        if terminal == beside || self.find(beside).is_none() {
            return false;
        }
        let Some(pane) = self.remove(terminal) else {
            return false;
        };
        self.split(beside, pane.terminal, pane.label)
    }

    /// Gives a pane a tab of its own.
    pub fn unsplit(&mut self, terminal: T) -> bool {
        let Some((tab, _)) = self.find(terminal).filter(|(tab, _)| self.tabs[*tab].panes.len() > 1) else {
            return false;
        };
        let location = self.tabs[tab].location;
        self.active = tab;
        if let Some(pane) = self.remove(terminal) {
            self.open(pane.terminal, pane.label, location);
        }
        true
    }

    pub fn set_location(&mut self, terminal: T, location: Location) -> bool {
        let Some((tab, _)) = self.find(terminal) else {
            return false;
        };
        self.tabs[tab].location = location;
        true
    }

    /// Moves the edge to the right of a pane by a part of the width of the tab.
    pub fn drag_edge(&mut self, terminal: T, by: f32) {
        let Some((tab, pane)) = self.find(terminal) else {
            return;
        };
        if let [left, right, ..] = &mut self.tabs[tab].panes[pane..] {
            let both = left.part + right.part;
            let least = NARROWEST.min(both / 2.0);
            left.part = (left.part + by).clamp(least, both - least);
            right.part = both - left.part;
        }
    }
}

impl<T> Tabs<T> {
    /// The same arrangement over something else, such as what is stored of a terminal. Panes without one are left out.
    pub fn map<U>(&self, mut to: impl FnMut(&T) -> Option<U>) -> Tabs<U> {
        let mut active = 0;
        let mut tabs = Vec::new();
        for (index, tab) in self.tabs.iter().enumerate() {
            let mut kept = Tab { panes: Vec::new(), active: 0, location: tab.location };
            for (at, pane) in tab.panes.iter().enumerate() {
                if let Some(terminal) = to(&pane.terminal) {
                    if at <= tab.active {
                        kept.active = kept.panes.len();
                    }
                    kept.panes.push(Pane { terminal, part: pane.part, label: pane.label.clone() });
                }
            }
            if !kept.panes.is_empty() {
                if index <= self.active {
                    active = tabs.len();
                }
                if kept.panes.len() < tab.panes.len() {
                    kept.even();
                }
                tabs.push(kept);
            }
        }
        Tabs { tabs, active }
    }
}

fn around(at: usize, count: usize, back: bool) -> usize {
    match count {
        0 => 0,
        _ if back => (at + count - 1) % count,
        _ => (at + 1) % count,
    }
}
