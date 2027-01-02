//! The text of a note of the backend as the text of a document on the screen.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use handshake_note_interface::{Actor as Who, By, Change, Edit, NoteText, Refused, Saved};
use handshake_text_view_session::{Actor, Replacement, Source};

/// A model that works in the window of a person. The window does not know which one it is.
const MODEL: &str = "window";

/// How a note is doing, for the line above it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Told {
    pub saved: Saved,
    /// Why the last change did not stay.
    pub refused: Option<&'static str>,
}

#[derive(Clone)]
pub(crate) struct Telling(Arc<Mutex<Told>>);

impl Telling {
    pub fn told(&self) -> Told {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Told> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) struct Kept {
    note: Box<dyn NoteText>,
    me: Who,
    telling: Telling,
    /// How long the text of the document is since a change of it was refused. Until the document has the text of the note
    /// again, nothing else goes to the note.
    strayed: Option<usize>,
}

impl Kept {
    pub fn new(note: Box<dyn NoteText>, me: Who) -> (Self, Telling) {
        let telling = Telling(Arc::new(Mutex::new(Told { saved: note.saved(), refused: None })));
        (Self { note, me, telling: telling.clone(), strayed: None }, telling)
    }

    fn who(&self, actor: Actor) -> Who {
        match actor {
            Actor::Person => self.me.clone(),
            Actor::Model => Who::Model(MODEL.to_owned()),
        }
    }

    fn tell(&self) {
        self.telling.lock().saved = self.note.saved();
    }
}

impl Source for Kept {
    fn text(&self) -> String {
        self.note.text().to_owned()
    }

    fn changed(&mut self, actor: Actor, what: &str, replacements: Vec<Replacement>, joins: bool) {
        let length = |from: usize| {
            replacements.iter().fold(from, |length, (range, text)| length - range.len() + text.len())
        };
        if let Some(strayed) = self.strayed {
            self.strayed = Some(length(strayed));
            return;
        }
        let after = length(self.note.text().len());
        let changes = replacements.into_iter().map(|(range, text)| Change { range, text }).collect();
        let by = By { author: self.who(actor), accepted_by: None };
        let refused = match self.note.change(Edit { changes, by, what: what.to_owned(), continues: joins }) {
            Ok(()) => None,
            Err(why) => {
                self.strayed = Some(after);
                Some(match why {
                    Refused::ReadOnly => "You may read this note, but not change it.",
                    Refused::Actor => "The note does not take changes of this model.",
                    Refused::Outdated | Refused::Place => "The text changed at the same time. Try it again.",
                })
            }
        };
        self.telling.lock().refused = refused;
        self.tell();
    }

    fn undo(&mut self, actor: Actor) {
        self.note.undo_as(&self.who(actor));
        self.tell();
    }

    fn redo(&mut self, actor: Actor) {
        self.note.redo_as(&self.who(actor));
        self.tell();
    }

    fn incoming(&mut self) -> Vec<(Actor, Vec<Replacement>)> {
        let incoming = self.note.take_incoming();
        self.tell();
        if let Some(length) = self.strayed.take() {
            return vec![(Actor::Person, vec![(0..length, self.note.text().to_owned())])];
        }
        let replacements = |changes: Vec<Change>| changes.into_iter().map(|one| (one.range, one.text)).collect();
        let actor = |by: Option<By>| match by.map(|by| by.author) {
            Some(Who::Model(_)) => Actor::Model,
            Some(Who::Person(_)) | None => Actor::Person,
        };
        incoming.into_iter().map(|one| (actor(one.by), replacements(one.changes))).collect()
    }
}
