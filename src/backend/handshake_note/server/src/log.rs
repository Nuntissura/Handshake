//! An entry of the log of a note, the chain of hashes, and what undo takes from it.

use handshake_note_interface::{Actor, By, Entry, Replaced};
use handshake_note_sync::place::{self, both, Piece};
use handshake_note_sync::Splice;
use sha2::{Digest, Sha256};
use surrealdb_types::{Bytes, SurrealValue};

pub(crate) const START: &str = "start";
pub(crate) const CHANGE: &str = "change";
pub(crate) const UNDO: &str = "undo";
pub(crate) const REDO: &str = "redo";
pub(crate) const ACTION: &str = "action";

#[derive(SurrealValue, Clone, Debug)]
#[surreal(crate = "surrealdb_types")]
pub(crate) struct Record {
    pub note: String,
    pub number: i64,
    /// Milliseconds since 1970, UTC.
    pub at: i64,
    pub author_kind: String,
    pub author: String,
    pub accepted_by: Option<String>,
    pub kind: String,
    pub what: String,
    pub continues: bool,
    pub action: Option<String>,
    /// The login that it came through: a model that works in the window of a person has that of the person.
    pub login: String,
    /// The window that asked for it, and the number of its request.
    pub window: i64,
    pub request: i64,
    pub update: Bytes,
    /// As JSON; empty for the first entry, whose text is in its snapshot.
    pub changes: String,
    pub previous: String,
    pub hash: String,
}

/// What is known of a change before it has its place in the log.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Made {
    pub at: i64,
    pub by: By,
    pub kind: String,
    pub what: String,
    pub continues: bool,
    pub action: Option<String>,
    pub login: Actor,
    pub window: u64,
    pub request: u64,
}

pub(crate) fn sha(bytes: impl AsRef<[u8]>) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn now() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |since| since.as_millis() as i64)
}

pub(crate) fn login_name(login: &Actor) -> String {
    match login {
        Actor::Person(id) => format!("person:{id}"),
        Actor::Model(id) => format!("model:{id}"),
    }
}

/// The person or model that made or accepted it. Its undo takes the change back.
pub(crate) fn login(by: &By) -> Actor {
    match &by.accepted_by {
        Some(person) => Actor::Person(person.clone()),
        None => by.author.clone(),
    }
}

impl Record {
    pub fn new(note: &str, number: i64, made: Made, update: Vec<u8>, changes: &[Splice], previous: &str) -> Self {
        let (kind, author) = match made.by.author {
            Actor::Person(id) => ("person", id),
            Actor::Model(id) => ("model", id),
        };
        let mut record = Record {
            note: note.to_owned(),
            number,
            at: made.at,
            author_kind: kind.to_owned(),
            author,
            accepted_by: made.by.accepted_by,
            kind: made.kind,
            what: made.what,
            continues: made.continues,
            action: made.action,
            login: login_name(&made.login),
            window: made.window as i64,
            request: made.request as i64,
            update: update.into(),
            changes: serde_json::to_string(changes).expect("text and numbers"),
            previous: previous.to_owned(),
            hash: String::new(),
        };
        record.hash = record.right_hash();
        record
    }

    pub fn right_hash(&self) -> String {
        let parts = serde_json::json!([
            self.previous,
            self.note,
            self.number,
            self.at,
            self.author_kind,
            self.author,
            self.accepted_by,
            self.kind,
            self.what,
            self.continues,
            self.action,
            self.login,
            self.window,
            self.request,
            sha(&*self.update),
            sha(&self.changes),
        ]);
        sha(parts.to_string())
    }

    pub fn by(&self) -> By {
        let id = self.author.clone();
        let author = if self.author_kind == "person" { Actor::Person(id) } else { Actor::Model(id) };
        By { author, accepted_by: self.accepted_by.clone() }
    }

    pub fn splices(&self) -> Result<Vec<Splice>, String> {
        serde_json::from_str(&self.changes).map_err(|error| format!("entry {} cannot be read: {error}", self.number))
    }

    pub fn past(&self) -> Result<Past, String> {
        Ok(Past {
            login: login(&self.by()),
            kind: self.kind.clone(),
            continues: self.continues,
            splices: self.splices()?,
        })
    }

    pub fn entry(&self) -> Result<Entry, String> {
        let replaced =
            |splice: Splice| Replaced { start: splice.pos, removed: splice.removed, inserted: splice.inserted };
        Ok(Entry {
            number: self.number as u64,
            at: self.at,
            by: self.by(),
            what: self.what.clone(),
            action: self.action.clone(),
            changes: self.splices()?.into_iter().map(replaced).collect(),
        })
    }
}

/// What undo needs of an entry.
pub(crate) struct Past {
    pub login: Actor,
    pub kind: String,
    pub continues: bool,
    pub splices: Vec<Splice>,
}

impl Past {
    fn is_of(&self, who: &Actor) -> bool {
        self.login == *who && matches!(self.kind.as_str(), CHANGE | UNDO | REDO)
    }
}

/// Where the step begins that the next undo or redo of this login takes back. Redo takes back an undo.
pub(crate) fn step(past: &[Past], who: &Actor, redo: bool) -> Option<usize> {
    let (mut done, mut undone) = (Vec::new(), Vec::new());
    let mut before = "";
    for (index, entry) in past.iter().enumerate().filter(|(_, entry)| entry.is_of(who)) {
        match entry.kind.as_str() {
            UNDO => {
                done.pop();
                undone.push(index);
            }
            REDO => {
                undone.pop();
                done.push(index);
            }
            _ => {
                undone.clear();
                // The first change after an undo or redo begins a step of its own.
                if !entry.continues || before != CHANGE {
                    done.push(index);
                }
            }
        }
        before = &entry.kind;
    }
    if redo {
        undone.pop()
    } else {
        done.pop()
    }
}

/// The pieces that take back everything of this login from entry `start` on, for the text as it is now. Later steps of
/// the same login are undone already, so together they change nothing; what others wrote stays.
pub(crate) fn taking_back(past: &[Past], start: usize, who: &Actor) -> Vec<Piece> {
    // `others`: what others did after the entry we stand at, on the text without the own changes after it.
    let (mut others, mut back): (Vec<Piece>, Vec<Piece>) = (Vec::new(), Vec::new());
    for entry in past[start..].iter().rev() {
        if entry.is_of(who) {
            let (inverse, rest) = both(&place::inverse(&entry.splices), &others);
            back.extend(inverse);
            others = rest;
        } else {
            let mut pieces = place::of_splices(&entry.splices);
            pieces.append(&mut others);
            others = pieces;
        }
    }
    back
}
