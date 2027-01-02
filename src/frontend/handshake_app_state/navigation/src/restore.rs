//! The tabs of a stored layout around a restart: a tab names its content only, so that is fetched again. A file whose
//! drive is not there has no tab now, but stays in the stored layout and is asked for again at the next start.

use std::collections::{BTreeMap, BTreeSet};

use crate::pane::{PaneId, PaneType};
use crate::tabs::{TabBarState, TabState};
use crate::Panes;

/// What the tabs of the layout need.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Wanted {
    pub files: BTreeSet<String>,
    /// Those in front of their pane come first.
    pub notes: Vec<String>,
    /// New notes: nothing is stored of them, so their tabs go.
    pub new_notes: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Restore {
    /// Notes without an answer yet. Their views wait with loading.
    asked_notes: BTreeSet<String>,
    /// File tabs of the stored layout that could not be read now, with their pane.
    unread_files: Vec<(PaneId, TabState)>,
}

impl Restore {
    /// Whether the note is to be asked for now: once, however many tabs show it.
    pub fn ask_for_note(&mut self, note: &str) -> bool {
        self.asked_notes.insert(note.to_owned())
    }

    pub fn note_answered(&mut self, note: &str) {
        self.asked_notes.remove(note);
    }

    pub fn asks_for_note(&self, note: &str) -> bool {
        self.asked_notes.contains(note)
    }

    /// The file may still be there: its tabs are kept for the stored layout.
    pub fn file_not_read(&mut self, panes: &Panes, file: &str) {
        for (pane, bar) in &panes.bars {
            let tabs = bar.tabs.iter().filter(|tab| tab.shows(&PaneType::CodeSymbol, file));
            self.unread_files.extend(tabs.map(|tab| (pane.clone(), TabState { pinned: false, ..tab.clone() })));
        }
    }

    /// A file that was opened after all is an ordinary tab again.
    pub fn forget_open_files(&mut self, is_open: impl Fn(&str) -> bool) {
        self.unread_files.retain(|(_, tab)| !tab.content_id.as_deref().is_some_and(&is_open));
    }

    pub fn forget_unread_files(&mut self) {
        self.unread_files.clear();
    }

    /// Puts the files that could not be read back into the layout that is stored, behind the open tabs.
    pub fn keep_unread_files(&self, bars: &mut BTreeMap<PaneId, TabBarState>) {
        for (pane, tab) in &self.unread_files {
            if let Some(bar) = bars.get_mut(pane) {
                let front = bar.active_index;
                if !bar.tabs.iter().any(|open| open.content_id == tab.content_id) {
                    bar.tabs.push(tab.clone());
                    bar.active_index = front;
                }
            }
        }
    }
}

impl Panes {
    /// What has to be fetched for the tabs of the layout that was just applied.
    pub fn wanted(
        &self,
        file_is_open: impl Fn(&str) -> bool,
        note_is_open: impl Fn(&str) -> bool,
        is_new_note: impl Fn(&str) -> bool,
    ) -> Wanted {
        let mut wanted = Wanted::default();
        let mut behind = Vec::new();
        for bar in self.bars.values() {
            for (index, tab) in bar.tabs.iter().enumerate() {
                let Some(id) = tab.content_id.as_deref().filter(|id| !id.is_empty()) else { continue };
                match tab.pane_type {
                    PaneType::CodeSymbol if !file_is_open(id) => {
                        wanted.files.insert(id.to_owned());
                    }
                    PaneType::LoomWikiPage if note_is_open(id) => {}
                    PaneType::LoomWikiPage if is_new_note(id) => wanted.new_notes.push(id.to_owned()),
                    PaneType::LoomWikiPage if index == bar.active_index => wanted.notes.push(id.to_owned()),
                    PaneType::LoomWikiPage => behind.push(id.to_owned()),
                    _ => {}
                }
            }
        }
        wanted.notes.append(&mut behind);
        wanted
    }

    /// The tabs that would be lost with the window: those with content, and the ones that `keep` names. The tab in
    /// front of its pane comes last.
    pub fn tabs_with_content(&self, keep: impl Fn(&TabState) -> bool) -> Vec<(PaneId, TabState)> {
        let mut tabs = Vec::new();
        for (pane, bar) in &self.bars {
            let (front, behind): (Vec<_>, Vec<_>) =
                bar.tabs.iter().enumerate().partition(|(index, _)| *index == bar.active_index);
            let has_content = |tab: &&TabState| tab.content_id.as_deref().is_some_and(|id| !id.is_empty()) || keep(tab);
            let all = behind.into_iter().chain(front).map(|(_, tab)| tab);
            tabs.extend(all.filter(has_content).map(|tab| (pane.clone(), tab.clone())));
        }
        tabs
    }

    /// Opens tabs again that were open before the stored layout replaced the window. A tab whose pane is gone goes to
    /// the pane in front.
    pub fn open_again(&mut self, tabs: Vec<(PaneId, TabState)>, active: Option<PaneId>) {
        for (pane, tab) in tabs {
            let pane = if self.bars.contains_key(&pane) { Some(pane) } else { self.front() };
            let Some(pane) = pane else { continue };
            if let Some(bar) = self.bars.get_mut(&pane) {
                bar.insert_tab(tab);
            }
            if active.as_ref() == Some(&pane) {
                self.active = Some(pane);
            }
        }
    }
}
