//! Notes that have no document on the backend yet: their first saves, and closing or leaving while they still hold
//! text that is stored nowhere.

use std::collections::HashMap;
use std::sync::Arc;

pub type PaneId = Arc<str>;

/// One first save under way. `T` is what it sends, with what the host noted down for it.
#[derive(Debug, Clone)]
pub struct Running<T> {
    pub id: u64,
    pub sent: T,
    /// An earlier try whose outcome is not known. Its document is looked for first.
    pub earlier: Option<T>,
}

/// Where the person goes while a new note still has text that is stored nowhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Leaving {
    App,
    Workspace(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseChoice {
    Save,
    Discard,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveChoice {
    Again,
    GiveUp,
    Stay,
}

/// What leaving comes to now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Leave {
    Go(Leaving),
    /// The person reads this. A new try makes no sense while one is under way.
    Waits { message: String, can_try_again: bool },
}

#[derive(Debug)]
pub struct NewNotes<T> {
    running: HashMap<String, Running<T>>,
    unanswered: HashMap<String, T>,
    last_id: u64,
    /// The tab the person is asked about.
    asks_about: Option<(PaneId, String)>,
    /// The tab that closes when its note is stored. Another one can be asked about meanwhile.
    closes_after_save: Option<(PaneId, String)>,
    leaving: Option<Leaving>,
    /// The person leaves without the text of the new notes.
    gives_up_text: bool,
}

impl<T> Default for NewNotes<T> {
    fn default() -> Self {
        Self {
            running: HashMap::new(),
            unanswered: HashMap::new(),
            last_id: 0,
            asks_about: None,
            closes_after_save: None,
            leaving: None,
            gives_up_text: false,
        }
    }
}

impl<T: Clone> NewNotes<T> {
    /// Forgets everything. An answer that is still under way belongs to nothing any more.
    pub fn clear(&mut self) {
        *self = Self { last_id: self.last_id, ..Self::default() };
    }

    pub fn is_saving(&self, note: &str) -> bool {
        self.running.contains_key(note)
    }

    pub fn is_leaving(&self) -> bool {
        self.leaving.is_some()
    }

    pub fn gives_up_text(&self) -> bool {
        self.gives_up_text
    }

    /// One save at a time for a note: the host asks [`Self::is_saving`] before it makes up what to send.
    pub fn start(&mut self, note: &str, sent: T) -> Running<T> {
        self.last_id += 1;
        let running = Running { id: self.last_id, sent, earlier: self.unanswered.get(note).cloned() };
        self.running.insert(note.to_owned(), running.clone());
        running
    }

    /// An answer came. None when nobody waits for it any more.
    pub fn answered(&mut self, note: &str, id: u64) -> Option<Running<T>> {
        self.running.get(note).filter(|running| running.id == id)?;
        self.running.remove(note)
    }

    /// It is not known whether the document was made. A try that was only looked for stays the one to look for.
    pub fn stays_open(&mut self, note: &str, run: Running<T>, created_nothing: bool) {
        let open = if created_nothing { run.earlier } else { None }.unwrap_or(run.sent);
        self.unanswered.insert(note.to_owned(), open);
    }

    /// The note is a document now.
    pub fn stored(&mut self, note: &str) {
        self.unanswered.remove(note);
    }

    /// A tab with unsaved text is to be closed: it waits for the save under way, or the person is asked.
    pub fn hold_close(&mut self, pane: PaneId, note: &str) {
        let close = Some((pane, note.to_owned()));
        if self.is_saving(note) {
            self.closes_after_save = close;
        } else {
            self.asks_about = close;
        }
    }

    pub fn holds_a_close(&self) -> bool {
        self.asks_about.is_some() || self.closes_after_save.is_some()
    }

    /// The tab that the person is asked about.
    pub fn asks_about(&self) -> Option<(&PaneId, &str)> {
        self.asks_about.as_ref().map(|(pane, note)| (pane, note.as_str()))
    }

    /// `Save`: the host sends the first save. `Discard`: it closes the tab. None when nobody was asked.
    pub fn choose_close(&mut self, choice: CloseChoice) -> Option<(PaneId, String)> {
        let asked = self.asks_about.take()?;
        if choice == CloseChoice::Save {
            self.closes_after_save = Some(asked.clone());
        }
        Some(asked)
    }

    /// The save of this note ended, one way or another: the tab that waited for it.
    pub fn close_after_save(&mut self, note: &str) -> Option<PaneId> {
        self.closes_after_save.take_if(|(_, of)| of == note).map(|(pane, _)| pane)
    }

    /// Whether leaving has to wait for these notes. The host sends their first saves then.
    pub fn hold_leaving(&mut self, to: Leaving, unsaved: &[String]) -> bool {
        if self.gives_up_text || unsaved.is_empty() {
            return false;
        }
        self.leaving = Some(to);
        true
    }

    /// `problem` is why one of the unsaved notes could not be stored.
    pub fn leave(&mut self, unsaved: &[String], problem: Option<&str>) -> Option<Leave> {
        self.leaving.as_ref()?;
        if unsaved.is_empty() || self.gives_up_text {
            return self.leaving.take().map(Leave::Go);
        }
        let is_saving = unsaved.iter().any(|note| self.is_saving(note));
        let message = match problem.filter(|_| !is_saving) {
            None => "Your new notes are being saved first.".to_owned(),
            Some(problem) => format!(
                "Not saved yet: {} new note(s). Their text is lost if you leave now.\n{problem}",
                unsaved.len(),
            ),
        };
        Some(Leave::Waits { message, can_try_again: !is_saving })
    }

    /// The other workspace is opened. What the person gave up counted for that only.
    pub fn left(&mut self) {
        self.gives_up_text = false;
    }

    /// `Again`: the host sends the first saves once more.
    pub fn choose_leave(&mut self, choice: LeaveChoice) {
        match choice {
            LeaveChoice::Again => {}
            LeaveChoice::GiveUp => self.gives_up_text = true,
            LeaveChoice::Stay => self.leaving = None,
        }
    }
}
