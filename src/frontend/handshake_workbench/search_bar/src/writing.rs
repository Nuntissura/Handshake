//! When the bar is a quick note, and which quick notes are pinned. The text of a note is with whoever shows it.

use handpick::{
    Channel, ContextId, DeliveryStatus, EditorId, Limits, PinId, QueryPurpose, QuicknoteClose, SearchItem, SessionId,
    WritingSession,
};

/// More than anybody finds again. Handpick needs one place beside them to let go of a text.
const MOST_PINS: usize = 64;

/// One quick note, as long as the window is there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Note(u64);

impl Note {
    pub fn number(self) -> u64 {
        self.0
    }

    fn editor(self) -> Result<EditorId, String> {
        EditorId::new(self.0.to_string()).map_err(told)
    }

    fn pin(self) -> Result<PinId, String> {
        PinId::new(self.0.to_string()).map_err(told)
    }
}

pub(crate) struct Writing {
    session: WritingSession,
    /// The one that is open, or that the text in the bar becomes.
    now: Option<Note>,
    pins: Vec<Note>,
    last: u64,
    /// Goes up with every change, of whichever note.
    revision: u64,
}

fn told(problem: impl std::fmt::Display) -> String {
    format!("The quick note cannot do this: {problem}")
}

/// As Handpick counts: UTF-16 units and lines.
fn size(text: &str) -> (u32, u32) {
    let number = |many: usize| u32::try_from(many).unwrap_or(u32::MAX);
    (number(text.encode_utf16().count()), number(text.split('\n').count()))
}

impl Writing {
    pub fn new() -> Result<Self, String> {
        let limits =
            Limits { max_text_bytes: 0, max_pins: MOST_PINS + 1, max_items: 1, max_item_bytes: 65_536, max_actions_per_item: 1 };
        let (context, bar) = (ContextId::new("window").map_err(told)?, SessionId::new("bar").map_err(told)?);
        let session = WritingSession::with_limits(context, bar, limits);
        Ok(Self { session, now: None, pins: Vec::new(), last: 0, revision: 0 })
    }

    /// The quick note that is open.
    pub fn open(&self) -> Option<Note> {
        self.now.filter(|_| self.session.expanded())
    }

    pub fn pins(&self) -> &[Note] {
        &self.pins
    }

    fn edited(&mut self) -> Result<(), String> {
        self.revision += 1;
        let fence = self.session.fence().map_err(told)?;
        self.session.edited(&fence, self.revision).map_err(told)
    }

    /// The text in the bar changed, and is meant for this.
    pub fn typed(&mut self, purpose: QueryPurpose) -> Result<(), String> {
        if self.now.is_none() {
            let note = Note(self.last + 1);
            self.session.bind(note.editor()?, self.revision).map_err(told)?;
            (self.now, self.last) = (Some(note), note.0);
        }
        self.session.set_query_purpose(purpose).map_err(told)?;
        self.edited()
    }

    /// What all sources together have for the text. One result is enough.
    pub fn found(&mut self, status: DeliveryStatus, first: Option<SearchItem>) -> Result<(), String> {
        let fence = self.session.fence().map_err(told)?;
        self.session.deliver(&fence, Channel::Suggestions, status, first.into_iter().collect()).map_err(told)
    }

    /// Whether the text in the bar is a note now, because it is long or nothing was found.
    pub fn is_note(&mut self, text: &str) -> Result<bool, String> {
        let fence = self.session.fence().map_err(told)?;
        let (units, lines) = size(text);
        self.session.present_draft(&fence, units, lines, text.trim().is_empty(), "").map_err(told)
    }

    /// The same, by its length alone.
    pub fn is_long(&mut self, text: &str) -> Result<bool, String> {
        let fence = self.session.fence().map_err(told)?;
        let (units, lines) = size(text);
        self.session.expand_for_prose(&fence, units, lines).map_err(told)
    }

    /// The same, because it is wider than the bar.
    pub fn overflows(&mut self, text: &str) -> Result<bool, String> {
        let fence = self.session.fence().map_err(told)?;
        self.session.expand_for_overflow(&fence, !text.trim().is_empty(), true).map_err(told)
    }

    /// Nothing is open any more. `keeps`: it is pinned, and can be opened again.
    pub fn close(&mut self, keeps: bool) -> Result<(), String> {
        let Some(note) = self.now else { return Ok(()) };
        let is_pinned = self.pins.contains(&note);
        if keeps && !is_pinned && self.pins.len() >= MOST_PINS {
            return Err(format!("{MOST_PINS} quick notes are pinned already. Empty one of them to close this one."));
        }
        // Handpick lets go only of what is pinned.
        if !is_pinned {
            let fence = self.session.fence().map_err(told)?;
            self.session.bookmark(&fence, note.pin()?).map_err(told)?;
        }
        let fence = self.session.fence().map_err(told)?;
        if self.session.close_quicknote(&fence).map_err(told)? != QuicknoteClose::Closed {
            return Err("The quick note could not be closed.".to_owned());
        }
        self.now = None;
        if !keeps {
            self.session.remove_bookmark(&note.pin()?).map_err(told)?;
            self.pins.retain(|pin| *pin != note);
        } else if !is_pinned {
            self.pins.push(note);
        }
        Ok(())
    }

    /// A note from before a restart, which is a pin at once. Nothing else may be open.
    pub fn bring_back(&mut self) -> Result<Note, String> {
        let note = Note(self.last + 1);
        self.session.bind(note.editor()?, self.revision).map_err(told)?;
        (self.now, self.last) = (Some(note), note.0);
        self.close(true).map(|()| note)
    }

    /// Opens a pinned one. Nothing else may be open.
    pub fn open_pin(&mut self, note: Note) -> Result<(), String> {
        self.session.open_bookmark(&note.pin()?).map_err(told)?;
        self.now = Some(note);
        self.session.set_query_purpose(QueryPurpose::SearchWrite).map_err(told)?;
        self.edited()
    }
}
