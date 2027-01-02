//! What the pages beside the text show, and what was pressed on them. The part carries it out.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use handshake_note_pane::{Actor, View};
use handshake_page_view::Button;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Press {
    View(View),
    Beside,
    Footnotes,
    /// The opened note with this number.
    Note(usize),
    Close,
    /// Put the text of what is not saved on the clipboard.
    CopyUnsaved,
    /// The window closes although not everything is saved.
    CloseWindow,
    Stay,
    /// To the first place that names this footnote.
    GoTo(usize),
    /// The new text of a footnote.
    Write(usize, String),
}

/// A footnote of the note in front.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Note {
    pub number: usize,
    /// Empty for one that is written in the sentence.
    pub label: String,
    /// The first place that names it.
    pub named: usize,
    /// Its text, without the label: where it stands, as it stands there, and as it is edited.
    pub text: Option<(Range<usize>, String, String)>,
}

/// The note in front.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Front {
    pub title: String,
    pub saved: String,
    /// Something is wrong with saving.
    pub is_bad: bool,
    pub view: View,
    pub beside: bool,
    pub footnotes: bool,
}

#[derive(Default)]
pub(crate) struct Shown {
    /// The names of the opened notes, and which one is in front.
    pub notes: Vec<String>,
    pub at: usize,
    pub front: Option<Front>,
    pub signed_in: bool,
    pub opening: bool,
    pub messages: Vec<String>,
    /// The names of notes that are not saved while the window closes.
    pub closing: Option<Vec<String>>,
    pub footnotes: Vec<Note>,
    pub pressed: Vec<(Press, Actor)>,
}

pub(crate) type Shared = Rc<RefCell<Shown>>;

pub(crate) fn button(id: &str, label: &str, on: Option<bool>) -> Button {
    Button { id: id.to_owned(), label: label.to_owned(), name: label.to_owned(), ask: None, disabled: None, on }
}
