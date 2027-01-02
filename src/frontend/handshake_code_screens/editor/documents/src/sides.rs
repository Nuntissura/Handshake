//! Which files have a tab in which of the sides that stand next to each other, and the one in front of each.

use crate::FileId;

/// One of the sides, as long as it is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SideId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tab {
    pub file: FileId,
    /// It stands before the others, and stays when many are closed at once.
    pub pinned: bool,
}

#[derive(Debug)]
pub(crate) struct Side {
    pub id: SideId,
    pub tabs: Vec<Tab>,
    pub front: Option<FileId>,
}

impl Side {
    pub fn has(&self, file: FileId) -> bool {
        self.tabs.iter().any(|tab| tab.file == file)
    }

    fn add(&mut self, file: FileId) {
        if !self.has(file) {
            self.tabs.push(Tab { file, pinned: false });
        }
    }

    pub fn show(&mut self, file: FileId) {
        self.add(file);
        self.front = Some(file);
    }

    fn remove(&mut self, file: FileId) {
        self.tabs.retain(|tab| tab.file != file);
        self.front = self.front.filter(|front| *front != file);
    }

    pub fn move_tab(&mut self, file: FileId, right: bool) {
        let Some(at) = self.tabs.iter().position(|tab| tab.file == file) else { return };
        let to = if right { at + 1 } else { at.wrapping_sub(1) };
        // The pinned ones stay together.
        if self.tabs.get(to).is_some_and(|other| other.pinned == self.tabs[at].pinned) {
            self.tabs.swap(at, to);
        }
    }

    /// Pins a tab, or lets it go again.
    pub fn pin(&mut self, file: FileId) {
        let Some(at) = self.tabs.iter().position(|tab| tab.file == file) else { return };
        let tab = self.tabs.remove(at);
        let first_free = self.tabs.iter().take_while(|tab| tab.pinned).count();
        self.tabs.insert(first_free, Tab { pinned: !tab.pinned, ..tab });
    }
}

/// From the left. There is always one.
#[derive(Debug)]
pub(crate) struct Sides {
    all: Vec<Side>,
    /// Where the person works.
    at: usize,
    next: u64,
}

impl Default for Sides {
    fn default() -> Self {
        Self { all: vec![Side { id: SideId(0), tabs: Vec::new(), front: None }], at: 0, next: 1 }
    }
}

impl Sides {
    /// `open`: the files that have a tab. One without gets it where the person works; an empty side goes.
    pub fn settle(&mut self, open: &[FileId]) {
        for side in &mut self.all {
            side.tabs.retain(|tab| open.contains(&tab.file));
            side.front = side.front.filter(|front| open.contains(front));
        }
        for file in open {
            if !self.all.iter().any(|side| side.has(*file)) {
                self.now().add(*file);
            }
        }
        let active = self.all[self.at].id;
        let at = self.at;
        if self.all.iter().any(|side| !side.tabs.is_empty()) {
            self.all.retain(|side| !side.tabs.is_empty());
        } else {
            self.all.truncate(1);
        }
        let found = self.all.iter().position(|side| side.id == active);
        // The one that took its place, or the last.
        self.at = found.unwrap_or(at.min(self.all.len() - 1));
    }

    pub fn all(&self) -> &[Side] {
        &self.all
    }

    /// Where the person works.
    pub fn now(&mut self) -> &mut Side {
        &mut self.all[self.at]
    }

    pub fn get(&mut self, id: SideId) -> Option<&mut Side> {
        self.all.iter_mut().find(|side| side.id == id)
    }

    /// The person works in this one now. False: it did already, or it is gone.
    pub fn go_to(&mut self, id: SideId) -> bool {
        let found = self.all.iter().position(|side| side.id == id).filter(|at| *at != self.at);
        self.at = found.unwrap_or(self.at);
        found.is_some()
    }

    /// Goes to where the file has a tab, unless it has one where the person works.
    pub fn go_to_file(&mut self, file: FileId) {
        if !self.now().has(file) {
            self.at = self.all.iter().position(|side| side.has(file)).unwrap_or(self.at);
        }
    }

    /// Shows a file in the next side, which is made when there is none, and goes there.
    pub fn show_beside(&mut self, file: FileId) {
        if self.at + 1 == self.all.len() {
            self.all.push(Side { id: SideId(self.next), tabs: Vec::new(), front: None });
            self.next += 1;
        }
        self.at += 1;
        self.now().show(file);
    }

    /// Takes the tab in front to the next side or the one before, and goes with it. False: there is nowhere to go.
    pub fn take_along(&mut self, right: bool) -> bool {
        let Some(file) = self.now().front else { return false };
        // The only tab of the last side would only leave an empty one.
        let is_last = self.at + 1 == self.all.len();
        if (right && is_last && self.now().tabs.len() == 1) || (!right && self.at == 0) {
            return false;
        }
        self.now().remove(file);
        if right {
            self.show_beside(file);
        } else {
            self.at -= 1;
            self.now().show(file);
        }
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
