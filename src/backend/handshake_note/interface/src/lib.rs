//! The text of a note, as screens and models use it. How it is stored and how the changes of several people come
//! together stays behind this interface. Places are byte offsets in the exact Markdown text, on character boundaries.
//!
//! What is only shown (suggestions, spelling marks, results) is never given to this interface, so it can reach
//! neither the store nor the search. A suggestion becomes a [`Edit`] at the moment that a person accepts it.
use serde::{Deserialize, Serialize};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NoteId(pub String);

/// A person or a model, by the id that the backend knows.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Actor {
    Person(String),
    Model(String),
}

/// Who made a change. Text that a model wrote and a person accepted names both.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct By {
    pub author: Actor,
    /// The person who accepted the text of a model.
    pub accepted_by: Option<String>,
}

impl By {
    pub fn person(id: impl Into<String>) -> Self {
        By { author: Actor::Person(id.into()), accepted_by: None }
    }
    pub fn model(id: impl Into<String>) -> Self {
        By { author: Actor::Model(id.into()), accepted_by: None }
    }
    pub fn model_accepted(model: impl Into<String>, person: impl Into<String>) -> Self {
        By { author: Actor::Model(model.into()), accepted_by: Some(person.into()) }
    }
}

/// Replaces the bytes of `range` by `text`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub range: Range<usize>,
    pub text: String,
}

/// What one action does to the text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    /// Each change counts in the text as the changes before it in this list left it.
    pub changes: Vec<Change>,
    pub by: By,
    /// What was done, in the words of the history, for example "Typing" or "Bold".
    pub what: String,
    /// Belongs to the undo step of the edit before it, as the letters of one word do.
    pub continues: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refused {
    /// A range lies outside the text or cuts a character.
    Place,
    /// Nobody writes as somebody else. In the window of a person a model may write, and is named; only that person
    /// can accept its text.
    Actor,
    /// The passage that the edit was made for has changed since.
    Outdated,
    /// This person or model may only read the note.
    ReadOnly,
}

/// What came into the text without [`NoteText::change`]: edits of others, and the result of undo and redo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incoming {
    /// In order, each in the text as the one before it left it. Move cursors and marks along with these.
    pub changes: Vec<Change>,
    /// Empty when several entries came together.
    pub by: Option<By>,
}

/// Shown apart from typing, which never waits for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Saved {
    /// Everything typed here survives the end of the program.
    Yes,
    /// So many own edits are still on their way.
    Waiting(usize),
    /// Saving has stopped; the text stays on the screen. The reason is for the person.
    Failed(String),
}

/// One note, open in one window for one person or model. No function here waits for a disk, a parser or a network, so
/// the thread of a window may call all of them. Every window opens its own.
pub trait NoteText: Send {
    fn id(&self) -> &NoteId;
    fn text(&self) -> &str;
    /// Goes up with every change of the text, own or of others.
    fn revision(&self) -> u64;
    /// Changes the text at once. Saving and sending follow by themselves.
    fn change(&mut self, edit: Edit) -> Result<(), Refused>;
    /// Takes back the last own step, also one from before a restart; what others wrote stays. The result comes
    /// through [`NoteText::take_incoming`].
    fn undo(&mut self);
    fn redo(&mut self);
    /// The same for a model that works in the window of a person: it takes back what it made there itself.
    fn undo_as(&mut self, who: &Actor);
    fn redo_as(&mut self, who: &Actor);
    /// Takes over what came in since the last call. Call it once per frame.
    fn take_incoming(&mut self) -> Vec<Incoming>;
    fn saved(&self) -> Saved;
    /// Called from another thread when [`NoteText::take_incoming`] or [`NoteText::saved`] has something new.
    fn on_news(&mut self, wake: Box<dyn Fn() + Send + Sync>);
}

/// One entry of the history of a note. Entries are never changed or removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub number: u64,
    /// Milliseconds since 1970, UTC.
    pub at: i64,
    pub by: By,
    pub what: String,
    /// The action over several notes that this entry is part of.
    pub action: Option<String>,
    pub changes: Vec<Replaced>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replaced {
    pub start: usize,
    pub removed: String,
    pub inserted: String,
}

/// Something in the history is not as it was written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tampered {
    pub note: NoteId,
    /// The first entry that is wrong or missing.
    pub entry: u64,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoteError {
    NotFound,
    NotAllowed,
    /// The store or the connection to it; the text is for the person.
    Unavailable(String),
}

/// All notes that one person or model may see. These functions may take a moment: call them outside the thread of a window.
pub trait Notes: Send + Sync {
    fn open(&self, note: &NoteId, who: &Actor) -> Result<Box<dyn NoteText>, NoteError>;
    fn create(&self, title: &str, text: &str, by: &By) -> Result<NoteId, NoteError>;
    /// Newest first; `before` is the number of the last entry of the page that is already shown.
    fn history(&self, note: &NoteId, before: Option<u64>, limit: usize) -> Result<Vec<Entry>, NoteError>;
    /// The exact text right after an entry.
    fn text_at(&self, note: &NoteId, entry: u64) -> Result<String, NoteError>;
    /// Reads the whole history of a note and compares it with what was seen before.
    fn check_history(&self, note: &NoteId) -> Result<Option<Tampered>, NoteError>;
}

/// A note in a list. Its name in a folder on disk is `folder/title.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteInfo {
    pub id: NoteId,
    pub title: String,
    /// With `/` between the parts; empty for the top.
    pub folder: String,
    /// Milliseconds since 1970, UTC.
    pub made_at: i64,
    pub changed_at: i64,
}

/// A note that was deleted. It can be put back with everything in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deleted {
    pub note: NoteInfo,
    pub at: i64,
}

/// What to do with notes and folders as one action. A folder is named by its whole path. Links to the notes keep
/// meaning them. A name that is taken is never replaced: what could not be done is named.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arrange {
    /// A title that is taken gets a number.
    New { folder: String, title: String, text: String },
    NewFolder { folder: String },
    /// `into` is a folder, empty for the top.
    Move { notes: Vec<NoteId>, folders: Vec<String>, into: String },
    /// `name` is the last part of the path.
    RenameFolder { folder: String, name: String },
    /// A name that is taken gets a number.
    Copy { notes: Vec<NoteId>, folders: Vec<String>, into: String },
    /// Notes can be put back; [`AllNotes::take_back`] also brings back the folders.
    Delete { notes: Vec<NoteId>, folders: Vec<String> },
    PutBack { notes: Vec<NoteId> },
    /// Puts the texts of `notes` in this order under the one of `into`, and deletes `notes`.
    Merge { into: NoteId, notes: Vec<NoteId> },
    /// Makes a note of a passage. `text` is the passage as the person sees it, at byte `at`.
    TakeOut { note: NoteId, at: usize, text: String, folder: String, title: String, leave: Leave },
    /// Files got another name or place; the links to them follow. Each pair is how links named the file and how they
    /// name it now: its name in the media folder of the notes, or a `file:///` address as it stands in a link, with
    /// `%20` for a blank. The address of a folder moves everything in it.
    FilesMoved { moved: Vec<(String, String)> },
}

/// What stands where a passage was taken out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Leave {
    Link,
    Embed,
    Nothing,
}

/// One action over many notes, which is saved for all of them or for none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acted {
    /// For [`AllNotes::take_back`].
    pub action: String,
    pub notes: usize,
    pub places: usize,
    /// What the action did not touch, and why.
    pub left: Vec<Left>,
    /// New notes.
    pub made: Vec<NoteId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Left {
    /// A note, or the path of a file.
    pub name: String,
    pub reason: String,
}

/// What building the index again did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rebuilt {
    pub notes: usize,
    /// Rows of search, links, tags and properties.
    pub rows: usize,
    /// Rows that were not as the text of their note says. Zero means that the lists were right.
    pub repaired: usize,
}

/// What concerns several notes at once.
pub trait AllNotes: Notes {
    fn list(&self) -> Result<Vec<NoteInfo>, NoteError>;
    /// All folders, also those without a note, sorted by path.
    fn folders(&self) -> Result<Vec<String>, NoteError>;
    fn arrange(&self, what: &Arrange) -> Result<Acted, NoteError>;
    /// The newest first.
    fn deleted(&self) -> Result<Vec<Deleted>, NoteError>;
    /// Another number after every change of a text, a name or a place.
    fn revision(&self) -> Result<u64, NoteError>;
    /// Gives a note another title and changes every link to it.
    fn rename(&self, note: &NoteId, title: &str) -> Result<Acted, NoteError>;
    /// Takes back an action over many notes as one. A place that someone changed since stays, and is named.
    fn take_back(&self, action: &str) -> Result<Acted, NoteError>;
    /// Makes a note of every `.md` file under a folder, byte for byte.
    fn take_in(&self, from: &std::path::Path) -> Result<Acted, NoteError>;
    /// Writes every note as a file under an empty or new folder, byte for byte.
    fn give_out(&self, to: &std::path::Path) -> Result<Acted, NoteError>;
    /// Builds search, links, tags and properties again from the texts.
    fn rebuild(&self) -> Result<Rebuilt, NoteError>;
}
