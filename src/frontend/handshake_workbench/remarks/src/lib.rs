//! Remarks of persons and models on lines of a file or note.
//!
//! [`Ask`] is what can be asked of the store of the backend, and [`threads`] reads its answer. [`TextRemarks`] holds the
//! threads on one open text and knows where their lines are while the text changes.

mod ask;
mod choices;
mod text;
mod time;

use serde::{Deserialize, Serialize};

pub use ask::{all, moved, threads, Ask};
pub use choices::{Choices, OpenList};
pub use text::{Located, TextRemarks};
pub use time::when;

/// What a remark is on.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct On {
    pub kind: Kind,
    /// The computer that the file is on; empty for a note.
    pub computer: String,
    /// The full path of the file, or the id of the note.
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Note,
}

impl On {
    /// A file on this computer.
    pub fn file(path: &str) -> Self {
        Self { kind: Kind::File, computer: std::env::var("COMPUTERNAME").unwrap_or_default(), name: path.to_owned() }
    }

    pub fn note(id: &str) -> Self {
        Self { kind: Kind::Note, computer: String::new(), name: id.to_owned() }
    }
}

/// The first and the last line, from 0, and their text, by which they are found again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub first: usize,
    pub last: usize,
    pub quote: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Remark {
    pub id: String,
    /// The name of a model, or the id of a person's account.
    pub author: String,
    /// A model wrote it, and not a person.
    pub is_model: bool,
    /// Who is signed in wrote it.
    pub own: bool,
    /// Milliseconds since 1970, in UTC.
    pub at: i64,
    pub changed: Option<i64>,
    /// Markdown.
    pub text: String,
}

impl Remark {
    /// Who wrote it, for the person who reads it. Of a person only an id is kept, which says nothing to others.
    pub fn by(&self) -> &str {
        match (self.is_model, self.own) {
            (true, _) => &self.author,
            (false, true) => "You",
            (false, false) => "Another person",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Thread {
    pub id: String,
    pub on: On,
    #[serde(flatten)]
    pub place: Place,
    /// Who resolved it.
    pub resolved: Option<String>,
    /// From old to new; at least one.
    pub remarks: Vec<Remark>,
}
