//! What a screen or a model asks the backend about links, and the answers.

use std::ops::Range;

use handshake_note_interface::{Acted, NoteError, NoteId, NoteInfo};
use serde::{Deserialize, Serialize};

use crate::link::Style;
use crate::names::Named;

/// A place in a note, with the passage around it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// In the text of the note.
    pub range: Range<usize>,
    pub around: String,
    /// The same place in `around`.
    pub inside: Range<usize>,
}

/// A note that links to another one or has its name, with the places.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FromNote {
    pub note: NoteInfo,
    pub places: Vec<Place>,
}

/// A name of a note without a link, which is to become one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mention {
    pub note: NoteId,
    pub range: Range<usize>,
    /// What stands there. When something else does by now, it stays as it is.
    pub words: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkMentions {
    pub mentions: Vec<Mention>,
    pub style: Style,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpotKind {
    Heading,
    Block,
}

/// A search for headings or blocks, in one note or in all.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spots {
    pub kind: SpotKind,
    pub note: Option<NoteId>,
    /// Words that it has, in any order.
    pub words: String,
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotFound {
    pub note: NoteId,
    pub range: Range<usize>,
    /// 1 to 6 for a heading, 0 for a block.
    pub level: u8,
    pub text: String,
    /// The name of a block, when it has one. Without it [`LinkedNotes::name_block`] gives it one.
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameHeading {
    /// Where its text begins in the note.
    pub at: usize,
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameBlock {
    pub from: String,
    pub to: String,
}

/// A tag that notes have.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    /// Without the `#`, as it is written most often: large and small letters are the same.
    pub name: String,
    /// How many notes have it.
    pub notes: usize,
}

/// The links between all notes. These functions may take a moment: call them outside the thread of a window. Every
/// action is one that can be taken back.
pub trait LinkedNotes: Send + Sync {
    /// The names of all notes, with a number that changes with them. `None`: still as at the number `known`.
    fn names(&self, known: Option<u64>) -> Result<Option<(u64, Vec<Named>)>, NoteError>;
    fn spots(&self, wanted: &Spots) -> Result<Vec<SpotFound>, NoteError>;
    /// All tags, those of most notes first.
    fn tags(&self) -> Result<Vec<Tag>, NoteError>;
    /// The name of this block, and a new one when it has none.
    fn name_block(&self, block: &SpotFound) -> Result<String, NoteError>;
    fn links_to(&self, note: &NoteId) -> Result<Vec<FromNote>, NoteError>;
    /// Where other notes have a name of this one without a link.
    fn mentions_of(&self, note: &NoteId) -> Result<Vec<FromNote>, NoteError>;
    fn link_mentions(&self, to: &NoteId, which: &LinkMentions) -> Result<Acted, NoteError>;
    /// Gives a heading another text and changes every link to it.
    fn rename_heading(&self, note: &NoteId, rename: &RenameHeading) -> Result<Acted, NoteError>;
    fn rename_block(&self, note: &NoteId, rename: &RenameBlock) -> Result<Acted, NoteError>;
}
