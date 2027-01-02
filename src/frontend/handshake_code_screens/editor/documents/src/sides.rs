//! Which files have a tab in which of the sides, and the one in front of each. Sides stand in columns from the left, and in
//! a column one below the other.

use crate::{FileId, NewTab};

/// One of the sides, as long as it is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SideId(u64);

/// Where a tab is dropped in a side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    /// Before the tab with this number.
    At(usize),
    /// Behind its tabs.
    In,
    /// In a new side to the right of it.
    Right,
    /// In a new side below it.
    Below,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Above,
    Below,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tab {
    pub file: FileId,
    /// It stands before the others, and stays when many are closed at once.
    pub pinned: bool,
    /// The next file that is only looked at takes its place.
    pub preview: bool,
}

impl Tab {
    pub fn new(file: FileId) -> Self {
        Self { file, pinned: false, preview: false }
    }
}

#[derive(Debug)]
pub(crate) struct Side {
    pub id: SideId,
    /// It stands below the one before it, and not in a column of its own.
    pub below: bool,
    pub tabs: Vec<Tab>,
    pub front: Option<FileId>,
}

impl Side {
    fn position(&self, file: FileId) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.file == file)
    }

    pub fn has(&self, file: FileId) -> bool {
        self.position(file).is_some()
    }

    fn pinned(&self) -> usize {
        self.tabs.iter().take_while(|tab| tab.pinned).count()
    }

    fn add(&mut self, file: FileId) {
        if !self.has(file) {
            self.tabs.push(Tab::new(file));
        }
    }

    /// The number of the tab of a newly opened file.
    fn place_of_new(&self, new_tab: NewTab) -> usize {
        let last = self.tabs.len();
        let front = self.front.and_then(|front| self.position(front));
        match new_tab {
            NewTab::First => 0,
            NewTab::Last => last,
            NewTab::Before => front.unwrap_or(last),
            NewTab::Behind => front.map_or(last, |at| at + 1),
        }
    }

    pub fn show(&mut self, file: FileId) {
        self.add(file);
        self.front = Some(file);
    }

    fn remove(&mut self, file: FileId) -> Option<Tab> {
        self.front = self.front.filter(|front| *front != file);
        self.position(file).map(|at| self.tabs.remove(at))
    }

    /// Puts a tab before the one with this number. The pinned ones stay together.
    fn put(&mut self, tab: Tab, at: usize) {
        let pinned = self.pinned();
        let at = if tab.pinned { at.min(pinned) } else { at.clamp(pinned, self.tabs.len()) };
        self.tabs.insert(at, tab);
    }

    pub fn move_tab(&mut self, file: FileId, right: bool) {
        let Some(at) = self.position(file) else { return };
        let to = if right { at + 1 } else { at.wrapping_sub(1) };
        if self.tabs.get(to).is_some_and(|other| other.pinned == self.tabs[at].pinned) {
            self.tabs.swap(at, to);
        }
    }

    /// Pins a tab, or lets it go again.
    pub fn pin(&mut self, file: FileId) {
        let Some(at) = self.position(file) else { return };
        let tab = self.tabs.remove(at);
        self.put(Tab { pinned: !tab.pinned, preview: false, ..tab }, self.pinned());
    }

    /// The tab stays when another file is looked at.
    pub fn keep(&mut self, file: FileId) {
        if let Some(at) = self.position(file) {
            self.tabs[at].preview = false;
        }
    }

    /// The tab of a file that is only looked at takes the place of the one before, which is given.
    pub fn preview(&mut self, file: FileId) -> Option<FileId> {
        // A new tab is in its place already.
        let own = self.position(file).unwrap_or(self.tabs.len());
        let mut tab = self.remove(file).unwrap_or(Tab::new(file));
        tab.preview = true;
        let before = self.tabs.iter().position(|tab| tab.preview);
        let left = before.map(|at| self.tabs.remove(at).file);
        self.put(tab, before.unwrap_or(own));
        self.front = Some(file);
        left
    }
}

/// In their order: column after column, each from the top. There is always one.
#[derive(Debug)]
pub(crate) struct Sides {
    all: Vec<Side>,
    /// Where the person works.
    at: usize,
    next: u64,
    pub new_tab: NewTab,
}

impl Default for Sides {
    fn default() -> Self {
        Self { all: vec![Side { id: SideId(0), below: false, tabs: Vec::new(), front: None }], at: 0, next: 1, new_tab: NewTab::default() }
    }
}

impl Sides {
    /// Sides as they were kept, each with whether it is below the one before, its tabs and its front.
    pub fn restore(&mut self, sides: Vec<(bool, Vec<Tab>, Option<FileId>)>, at: usize) {
        self.all.clear();
        for (number, (below, tabs, front)) in sides.into_iter().enumerate() {
            self.insert(number, below);
            (self.all[number].tabs, self.all[number].front) = (tabs, front);
        }
        if self.all.is_empty() {
            self.insert(0, false);
        }
        self.all[0].below = false;
        self.at = at.min(self.all.len() - 1);
    }

    /// An empty one. It is filled before anything else is asked.
    fn insert(&mut self, at: usize, below: bool) {
        self.all.insert(at, Side { id: SideId(self.next), below, tabs: Vec::new(), front: None });
        self.next += 1;
    }

    /// `open`: the files that have a tab, and whether they are unsaved. One without gets it where the person works; an empty
    /// side goes.
    pub fn settle(&mut self, open: &[(FileId, bool)]) {
        let find = |id: FileId| open.iter().find(|(file, _)| *file == id);
        for side in &mut self.all {
            side.tabs.retain(|tab| find(tab.file).is_some());
            for tab in &mut side.tabs {
                // Who types in a file keeps it.
                tab.preview &= !find(tab.file).is_some_and(|(_, unsaved)| *unsaved);
            }
            side.front = side.front.filter(|front| find(*front).is_some());
        }
        for (file, _) in open {
            if !self.all.iter().any(|side| side.has(*file)) {
                let new_tab = self.new_tab;
                let side = self.now();
                side.put(Tab::new(*file), side.place_of_new(new_tab));
            }
        }
        if self.all.iter().all(|side| !side.tabs.is_empty()) {
            return;
        }
        let (active, at) = (self.all[self.at].id, self.at);
        if self.all.iter().all(|side| side.tabs.is_empty()) {
            self.all.truncate(1);
        } else {
            let mut is_top_gone = false;
            self.all.retain_mut(|side| {
                is_top_gone &= side.below;
                if side.tabs.is_empty() {
                    is_top_gone |= !side.below;
                    return false;
                }
                // The next one of the column is its first now.
                if std::mem::take(&mut is_top_gone) {
                    side.below = false;
                }
                true
            });
        }
        let found = self.all.iter().position(|side| side.id == active);
        // The one that took its place, or the last.
        self.at = found.unwrap_or(at.min(self.all.len() - 1));
    }

    pub fn all(&self) -> &[Side] {
        &self.all
    }

    pub fn at(&self) -> usize {
        self.at
    }

    /// Where the person works.
    pub fn now(&mut self) -> &mut Side {
        &mut self.all[self.at]
    }

    fn position(&self, id: SideId) -> Option<usize> {
        self.all.iter().position(|side| side.id == id)
    }

    pub fn get(&mut self, id: SideId) -> Option<&mut Side> {
        self.all.iter_mut().find(|side| side.id == id)
    }

    /// The person works in this one now. False: it did already, or it is gone.
    pub fn go_to(&mut self, id: SideId) -> bool {
        let found = self.position(id).filter(|at| *at != self.at);
        self.at = found.unwrap_or(self.at);
        found.is_some()
    }

    /// Goes to where the file has a tab, unless it has one where the person works.
    pub fn go_to_file(&mut self, file: FileId) {
        if !self.now().has(file) {
            self.at = self.all.iter().position(|side| side.has(file)).unwrap_or(self.at);
        }
    }

    /// The first side of the column after the one of this side, or how many sides there are.
    fn next_column(&self, at: usize) -> usize {
        let after = self.all.iter().skip(at + 1).position(|side| !side.below);
        after.map_or(self.all.len(), |found| at + 1 + found)
    }

    fn top_of(&self, at: usize) -> usize {
        self.all[..=at].iter().rposition(|side| !side.below).unwrap_or(0)
    }

    /// Goes to the side next to this one. False: there is none.
    pub fn go(&mut self, to: Direction) -> bool {
        let (top, next) = (self.top_of(self.at), self.next_column(self.at));
        let row = self.at - top;
        let found = match to {
            Direction::Above => (row > 0).then(|| self.at - 1),
            Direction::Below => (self.at + 1 < next).then(|| self.at + 1),
            Direction::Left => top.checked_sub(1).map(|last| (self.top_of(last) + row).min(last)),
            Direction::Right => (next < self.all.len()).then(|| (next + row).min(self.next_column(next) - 1)),
        };
        self.at = found.unwrap_or(self.at);
        found.is_some()
    }

    /// Shows a file in the next column, which is made when there is none, and goes there.
    pub fn show_beside(&mut self, file: FileId) {
        self.side_for_open(false).show(file);
    }

    /// Shows a file in a new side below this one, and goes there.
    pub fn show_below(&mut self, file: FileId) {
        self.side_for_open(true).show(file);
    }

    pub(crate) fn open_beside(&mut self, file: FileId, below: bool) {
        let new_tab = self.new_tab;
        let side = self.side_for_open(below);
        if !side.has(file) {
            side.put(Tab::new(file), side.place_of_new(new_tab));
        }
        side.front = Some(file);
    }

    fn side_for_open(&mut self, below: bool) -> &mut Side {
        let to = if below { self.at + 1 } else { self.next_column(self.at) };
        if below || to == self.all.len() {
            self.insert(to, below);
        }
        self.at = to;
        self.now()
    }

    /// Takes the tab in front to the next side or the one before, and goes with it. False: there is nowhere to go.
    pub fn take_along(&mut self, right: bool) -> bool {
        let Some(file) = self.now().front else { return false };
        let to = if right { Some(self.at + 1) } else { self.at.checked_sub(1) };
        match to.and_then(|to| self.all.get(to)) {
            Some(to) => self.drop_tab(self.all[self.at].id, file, to.id, Zone::In),
            None if right => self.drop_tab(self.all[self.at].id, file, self.all[self.at].id, Zone::Right),
            None => false,
        }
    }

    /// Takes a tab out of one side to this place in the same or another one, and goes there. False: nothing changes.
    pub fn drop_tab(&mut self, from: SideId, file: FileId, to: SideId, zone: Zone) -> bool {
        let (Some(source), Some(target)) = (self.position(from), self.position(to)) else { return false };
        let Some(was_at) = self.all[source].position(file) else { return false };
        let is_same = source == target;
        // The only tab of a side would only leave an empty one.
        if is_same && (zone == Zone::In || (!matches!(zone, Zone::At(_)) && self.all[source].tabs.len() == 1)) {
            return false;
        }
        let Some(tab) = self.all[source].remove(file) else { return false };
        let other = Tab { pinned: false, ..tab };
        match zone {
            Zone::At(at) if is_same => self.all[target].put(tab, if was_at < at { at - 1 } else { at }),
            Zone::At(at) if !self.all[target].has(file) => self.all[target].put(other, at),
            Zone::At(_) => {}
            Zone::In => self.all[target].add(file),
            Zone::Right | Zone::Below => {
                let below = zone == Zone::Below;
                let at = if below { target + 1 } else { self.next_column(target) };
                self.insert(at, below);
                self.all[at].put(Tab { preview: false, ..other }, 0);
                self.at = at;
                self.now().show(file);
                return true;
            }
        }
        self.at = target;
        self.now().show(file);
        true
    }

    /// Takes the tab out of this side. False: no other side has the file, so that it would be closed.
    pub fn leave(&mut self, id: SideId, file: FileId) -> bool {
        if !self.all.iter().any(|side| side.id != id && side.has(file)) {
            return false;
        }
        if let Some(side) = self.get(id) {
            side.remove(file);
        }
        true
    }
}
