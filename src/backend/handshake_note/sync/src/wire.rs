//! What a window and the backend say to each other, as JSON.
//!
//! - `POST /workspaces/:workspace/notes/:note/windows` with [`Open`] gives [`Opened`];
//! - `.../windows/:window/send` with [`Send`] gives [`Sent`] once everything in it is safe on disk;
//! - `.../windows/:window/wait` with [`Wait`] gives [`News`], at once or as soon as there is any;
//! - `.../windows/:window/close`.

use base64::{engine::general_purpose::STANDARD, Engine};
use handshake_note_interface::{Actor, By, Left, NoteId};
use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

/// Bytes, in Base64.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

impl Serialize for Bytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map(Bytes).map_err(D::Error::custom)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Open {
    /// The id that this window had before the connection or the backend went away.
    pub again: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Opened {
    pub window: u64,
    /// The whole text with its history for the CRDT.
    pub state: Bytes,
    /// The last own request that is safe on disk; what came after it has to be sent again.
    pub saved: u64,
    /// Whether this login may change the note.
    pub may_write: bool,
}

/// Something that a window asks for, in the order of its number.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// 1, 2, 3 and so on for one window. One that came before is not carried out twice.
    pub number: u64,
    pub what: What,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum What {
    Change {
        update: Bytes,
        by: By,
        /// In the words of the history.
        what: String,
        /// Belongs to the undo step of the change before it.
        continues: bool,
    },
    /// The last step of this person or model.
    Undo {
        who: Actor,
    },
    Redo {
        who: Actor,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    pub requests: Vec<Request>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sent {
    pub saved: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    /// The last news that this window has.
    pub after: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct News {
    pub news: Vec<Remote>,
}

/// A change that did not come from this window itself.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Remote {
    pub number: u64,
    pub update: Bytes,
    pub by: By,
}

/// Whether a login may make a change with these names. A model that works in the window of a person is named as what it
/// is, and only that person can accept its text. A model with a login of its own only acts as itself.
pub fn may_say(login: &Actor, by: &By) -> bool {
    match (login, &by.author, &by.accepted_by) {
        (Actor::Person(me), Actor::Model(_), Some(person)) => me == person,
        (Actor::Person(_), Actor::Model(_), None) => true,
        (login, author, None) => login == author,
        _ => false,
    }
}

/// `POST /workspaces/:workspace/notes` with [`Make`] gives [`Made`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Make {
    pub notes: Vec<NewNote>,
    pub by: By,
    /// In the words of the history, for example "Imported".
    pub what: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewNote {
    pub folder: String,
    pub title: String,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Made {
    pub notes: Vec<NoteId>,
    pub left: Vec<Left>,
}

/// `POST .../notes/:note/history` gives entries, the newest first.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub before: Option<u64>,
    pub limit: usize,
}

/// `POST .../notes/:note/rename` gives what the action did.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rename {
    pub title: String,
}
