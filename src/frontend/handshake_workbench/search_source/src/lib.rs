//! What a part of Handshake gives to the search bar. A module implements [`Source`] and hands it to the bar; it needs no
//! window for that, and nothing of the bar.

use std::path::PathBuf;
use std::sync::Arc;

pub use document_state::Actor;
pub use handpick::{DeliveryStatus, ResultCategory};

/// Asks the bar to look again, from any thread.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// How a piece of a result looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Look {
    #[default]
    Normal,
    /// What was searched for.
    Found,
    /// Less important.
    Quiet,
    Small,
    /// Keys, or letters to type.
    Code,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Words {
    pub text: String,
    pub look: Look,
}

impl Words {
    pub fn new(text: impl Into<String>, look: Look) -> Self {
        Self { text: text.into(), look }
    }
}

/// Behind a result; a press comes back as [`Source::press`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    pub label: String,
    /// For a screen reader: it names the result too.
    pub name: String,
    /// For one that stays pressed.
    pub on: Option<bool>,
}

/// One line of the results.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    /// Joined without a gap, so that a part of a word can look different.
    pub words: Vec<Words>,
    /// How far it is moved to the right, for a tree.
    pub level: u8,
    pub button: Option<Button>,
}

impl Button {
    /// With these letters on it, and this name for a screen reader.
    pub fn new(label: impl Into<String>, name: impl Into<String>, on: Option<bool>) -> Self {
        Self { label: label.into(), name: name.into(), on }
    }
}

/// What the window does for a chosen result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Goal {
    /// At a line and column from 1.
    File { path: PathBuf, line: Option<u32>, column: Option<u32> },
    /// Anything that the backend keeps, such as a note, by its kind and its id there.
    Record { kind: String, id: String },
    /// The part of the window with this id.
    Part(&'static str),
    /// A command of the list of shortcuts, where the person worked before.
    Command(&'static str),
    /// The bar stays open and goes on with this text.
    Type(String),
}

/// What to look for.
#[derive(Clone, Copy, Debug)]
pub struct Query<'t> {
    /// The id of the list, one of [`Source::lists`].
    pub list: &'t str,
    /// What was typed, without the letters that chose the list.
    pub text: &'t str,
}

/// One result. What the bar knows of it stays the same when the order changes.
#[derive(Clone, Debug)]
pub struct Item {
    /// Its lasting name within the source: a path, or the name of a command.
    pub key: String,
    /// How it looks.
    pub row: Row,
}

pub struct Found {
    /// The best first.
    pub items: Vec<Item>,
    pub category: ResultCategory,
    /// `Partial` or `Pending` while more can come. `StaleIndex`: this source could not look now and says why, and what the
    /// others found counts without it.
    pub status: DeliveryStatus,
    /// For the person, when there is nothing or something went wrong.
    pub say: String,
}

pub trait Source {
    /// The ids of the lists that it fills, of `handshake_code_editor_quick_open::Lists::standard`.
    fn lists(&self) -> &[&'static str];

    /// The list of [`Source::lists`] that also finds something for plain text, without letters in front of it.
    fn plain(&self) -> Option<&'static str> {
        None
    }

    /// The commands that open the bar at one of its lists, with the id of the list.
    fn commands(&self) -> &[(&'static str, &'static str)] {
        &[]
    }

    /// The command of another part that shows this list by itself. The bar makes room for it at once.
    fn elsewhere(&self, _list: &str) -> Option<&'static str> {
        None
    }

    /// Called once, before the first search. The waker asks for a drawing from any thread.
    fn started(&mut self, _waker: Waker) {}

    /// The bar opened at this list. Gives the text that stands there already.
    fn opened(&mut self, _list: &str) -> String {
        String::new()
    }

    /// The person left: nothing that was typed or found here may stay.
    fn person_left(&mut self) {}

    /// Called for every change of the text, and after [`Source::changed`] said so.
    fn find(&mut self, query: Query<'_>) -> Found;

    /// Takes in what came from elsewhere. True: the results of this list are others now.
    fn changed(&mut self, _list: &str) -> bool {
        false
    }

    /// This result was chosen. The bar hides itself before the goals are carried out.
    ///
    /// # Errors
    ///
    /// What the person has to know. The goals that were added before are carried out all the same.
    fn pick(&mut self, key: &str, query: Query<'_>, by: Actor, goals: &mut Vec<Goal>) -> Result<(), String>;

    /// Whether the results of this list also open to the side, with Ctrl+Enter.
    fn goes_beside(&self, _list: &str) -> bool {
        false
    }

    /// As [`Source::pick`], in the side next to the one where the person works.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    fn pick_beside(&mut self, _key: &str, _query: Query<'_>, _by: Actor, _goals: &mut Vec<Goal>) -> Result<(), String> {
        Ok(())
    }

    /// The button of this result was pressed. The bar stays.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    fn press(&mut self, _key: &str, _by: Actor) -> Result<(), String> {
        Ok(())
    }
}
