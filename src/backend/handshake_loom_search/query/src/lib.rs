//! Finding notes with the search words of Obsidian: words, `"phrases"`, `/patterns/`, `OR`, `-`, brackets, the operators
//! from `file:` to `task-done:`, and `[property:value]`.
//!
//! [`Query::read`] takes what was typed, [`Query::find`] looks in one [`Note`], [`Query::explain`] says in words what is
//! looked for. Nothing here reads a store.

mod excluded;
mod explain;
mod find;
mod note;
mod read;
mod term;
pub mod wire;

pub use excluded::Excluded;
pub use explain::Line;
pub use find::Found;
pub use handshake_note_parse::Derived;
pub use note::Note;

use term::Term;

/// What was typed, read once and used for every note.
#[derive(Clone, Debug)]
pub struct Query {
    root: Node,
}

#[derive(Clone, Debug)]
pub(crate) enum Node {
    Text(Term),
    All(Vec<Node>),
    Any(Vec<Node>),
    Not(Box<Node>),
    /// The same file name, tag, line and so on has to fit all of it.
    In(Part, Box<Node>),
    Property(Box<Node>, Value),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    File,
    Path,
    Content,
    Tag,
    Line,
    Block,
    Section,
    Task,
    TaskTodo,
    TaskDone,
}

/// What a property has to hold.
#[derive(Clone, Debug)]
pub(crate) enum Value {
    Anything,
    Empty,
    Less(String),
    Greater(String),
    Fits(Box<Node>),
}

impl Query {
    /// # Errors
    ///
    /// What the person is told: a pattern between slashes that cannot be read.
    pub fn read(typed: &str, match_case: bool) -> Result<Self, String> {
        Ok(Self { root: read::read(typed, match_case)? })
    }

    /// Nothing was typed that could be looked for.
    pub fn is_empty(&self) -> bool {
        matches!(&self.root, Node::All(all) if all.is_empty())
    }
}
