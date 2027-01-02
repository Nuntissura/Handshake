//! The open files as one of the sides next to each other sees them.

use std::ops::Deref;

use document_state::Actor;

use crate::{Asked, FileId, FileInfo, OpenFiles, SideId, Zone};

/// The open files with the tabs and the front of one side. Everything else is that of the whole window.
#[derive(Clone)]
pub struct OfSide {
    all: OpenFiles,
    side: SideId,
}

impl Deref for OfSide {
    type Target = OpenFiles;

    fn deref(&self) -> &OpenFiles {
        &self.all
    }
}

impl OfSide {
    pub fn new(all: OpenFiles, side: SideId) -> Self {
        Self { all, side }
    }

    /// Of the whole window.
    pub fn all(&self) -> &OpenFiles {
        &self.all
    }

    pub fn side(&self) -> SideId {
        self.side
    }

    /// The files of its tabs, in their order.
    pub fn files(&self) -> Vec<FileInfo> {
        self.all.files_of(self.side).into_iter().map(|(file, _)| file).collect()
    }

    /// The pinned ones, which stand before the others.
    pub fn pinned(&self) -> Vec<FileId> {
        self.all.files_of(self.side).into_iter().filter(|(_, tab)| tab.pinned).map(|(file, _)| file.id).collect()
    }

    /// The one that is only looked at: its tab gives way to the next.
    pub fn preview(&self) -> Option<FileId> {
        self.all.files_of(self.side).into_iter().find(|(_, tab)| tab.preview).map(|(file, _)| file.id)
    }

    /// The tab stays when another file is looked at.
    pub fn keep(&self, id: FileId) {
        self.change(|side| side.keep(id));
    }

    /// Takes a tab of this side to a place in this or another one, and goes there.
    pub fn drop_tab(&self, id: FileId, to: SideId, zone: Zone) {
        self.all.change_sides(|sides| sides.drop_tab(self.side, id, to, zone));
    }

    pub fn front(&self) -> Option<FileId> {
        self.all.with_sides(|sides| sides.get(self.side)?.front)
    }

    /// The file to show when there is none in front: the one that was used last, or the last tab, as the person chose.
    pub fn next_front(&self) -> Option<FileId> {
        self.all.next_front(self.side)
    }

    pub fn set_front(&self, id: Option<FileId>) {
        self.all.bring(self.side, id, true);
    }

    /// As [`OpenFiles::show`].
    pub fn show(&self, id: FileId) {
        self.all.bring(self.side, Some(id), false);
    }

    /// Moves a tab by one place, to the left or to the right.
    pub fn move_tab(&self, id: FileId, right: bool) {
        self.change(|side| side.move_tab(id, right));
    }

    /// Pins a tab, or lets it go again.
    pub fn pin(&self, id: FileId) {
        self.change(|side| side.pin(id));
    }

    fn change(&self, change: impl FnOnce(&mut crate::sides::Side)) {
        self.all.with_sides(|sides| sides.get(self.side).map(change));
        self.all.sides_changed();
    }

    /// The files to show here now, once.
    pub fn take_asked(&self) -> Vec<Asked> {
        self.all.take_asked(self.side)
    }

    /// As [`OpenFiles::set_cursors`]. A file that is in front in two sides has those of the one where the person works.
    pub fn set_cursors(&self, id: FileId, cursors: Vec<usize>) {
        if self.all.side() == self.side || self.all.front() != Some(id) {
            self.all.set_cursors(id, cursors);
        }
    }

    /// Closes the tab, and the file when no other side has it.
    ///
    /// # Errors
    ///
    /// As [`OpenFiles::close`].
    pub fn close(&self, id: FileId) -> Result<(), String> {
        if self.leave(id) {
            return Ok(());
        }
        self.all.close(id)
    }

    /// As [`close`](Self::close), and gives up unsaved text that no other side has.
    ///
    /// # Errors
    ///
    /// As [`OpenFiles::discard`].
    pub fn discard(&self, id: FileId, by: Actor) -> Result<(), String> {
        if self.leave(id) {
            return Ok(());
        }
        self.all.discard(id, by)
    }

    fn leave(&self, id: FileId) -> bool {
        let left = self.all.with_sides(|sides| sides.leave(self.side, id));
        if left {
            self.all.sides_changed();
        }
        left
    }
}
