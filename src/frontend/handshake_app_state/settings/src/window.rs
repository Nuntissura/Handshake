//! Whether the settings are open, and whether in the main window or in one of their own.

/// `E` is what happens once the own window is gone: the settings close, or come back into the main window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window<E> {
    open: bool,
    /// Rises with every opening, so the pages start anew.
    opened: u64,
    detached: bool,
    leaving: Option<E>,
}

impl<E> Default for Window<E> {
    fn default() -> Self {
        Self { open: false, opened: 0, detached: false, leaving: None }
    }
}

impl<E> Window<E> {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn opened(&self) -> u64 {
        self.opened
    }

    pub fn is_detached(&self) -> bool {
        self.detached
    }

    /// Whether that opened them. An opening while they are open keeps what is typed.
    pub fn open(&mut self) -> bool {
        if self.open {
            return false;
        }
        self.open = true;
        self.opened = self.opened.wrapping_add(1);
        true
    }

    /// Whether they were open.
    pub fn close(&mut self) -> bool {
        self.attach();
        std::mem::take(&mut self.open)
    }

    /// Whether they now get a window of their own.
    pub fn detach(&mut self) -> bool {
        let moves = self.open && !self.detached;
        self.detached |= moves;
        moves
    }

    /// Whether they now come back into the main window.
    pub fn redock(&mut self) -> bool {
        let moves = self.open && self.detached;
        if moves {
            self.attach();
        }
        moves
    }

    /// The own window is gone without anybody choosing it; open settings show in the main window again.
    pub fn attach(&mut self) {
        self.detached = false;
        self.leaving = None;
    }

    /// The own window closes first, then this happens.
    pub fn leave(&mut self, then: E) {
        self.leaving = Some(then);
    }

    /// Nothing is taken from the own window any more.
    pub fn is_leaving(&self) -> bool {
        self.leaving.is_some()
    }

    /// The own window is closed: what happens now.
    pub fn left(&mut self) -> Option<E> {
        self.leaving.take()
    }
}
