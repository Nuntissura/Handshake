//! What a page is made of.

use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use document_state::Actor;
use handshake_shell_part::{OpenTarget, PartWaker};
use handshake_shortcuts::{Chord, Command, Context};
use serde_json::Value;

/// A page as data. It knows nothing of drawing.
pub trait Page {
    /// Called once, before the first drawing. The waker asks for a drawing from any thread.
    fn started(&mut self, _waker: PartWaker) {}

    /// What stands on it now, from top to bottom.
    fn blocks(&self) -> Vec<Block>;

    /// What was done. An error is shown to the person.
    fn act(&mut self, act: Act, by: Actor) -> Result<(), String>;

    /// Takes in what came from elsewhere. Called before every drawing.
    fn update(&mut self) {}

    /// After how long it has to be drawn again although nothing is done. Asked after every drawing.
    fn again(&self) -> Option<Duration> {
        None
    }

    /// What it wants of the window. Asked after everything that it was told or asked to do, and after
    /// every wake of the window, also while it is not shown; each wish is given once.
    fn wishes(&mut self) -> Vec<Wish> {
        Vec::new()
    }

    /// What a row of a list is when it is dragged to another part, for example into a note.
    fn carries(&self, _list: &str, _row: usize) -> Option<OpenTarget> {
        None
    }

    /// Whether this can be dropped on a row of a list.
    fn takes(&self, _list: &str, _row: usize, _what: &[OpenTarget]) -> bool {
        false
    }

    /// It was dropped there. An error is shown to the person.
    fn dropped(&mut self, _list: &str, _row: usize, _what: &[OpenTarget], _by: Actor) -> Result<(), String> {
        Ok(())
    }

    /// The commands of `handshake_shortcuts` that it carries out. Asked once.
    fn runs(&self) -> &[&'static str] {
        &[]
    }

    /// Where the person works on it, beside what the view knows itself: that the keyboard is in a field or a list.
    fn key_context(&self) -> Context {
        Context::default()
    }

    /// Carries out a command of [`Page::runs`]. False: not now.
    fn run(&mut self, _command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        false
    }

    /// The person logged out, or another one signed in: nothing that was typed or found here may stay.
    fn person_left(&mut self) {}

    /// Opens this, if it can. False: it is for another part.
    fn open(&mut self, _target: &OpenTarget, _by: Actor) -> bool {
        false
    }

    /// True while it records a shortcut: then every key goes to [`Page::key`], also Tab, Escape and Enter, and none runs
    /// a command.
    fn records(&self) -> bool {
        false
    }

    fn key(&mut self, _chord: Chord, _by: Actor) -> Result<(), String> {
        Ok(())
    }
}

/// What a page can ask of the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wish {
    Open(OpenTarget),
    /// The part with this id.
    Show(&'static str),
    /// The same, but the keyboard stays where it is.
    Reveal(&'static str),
    /// A command of `handshake_shortcuts`, where the person works.
    Run(&'static str),
    /// The keyboard for the block with this id.
    Focus(String),
    /// The part that the page is in, when it is shown above the others.
    Hide,
}

/// With the id of the block that it was done to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// A button, after a yes to its question.
    Press(String),
    /// The text of a field, after every change; or the answer to [`Ask::Text`] of a button.
    Type(String, String),
    /// Enter in a field.
    Enter(String),
    Switch(String, bool),
    /// The number of the option, from 0.
    Choose(String, usize),
    /// A row of a list, with Enter or a click.
    Pick(String, usize),
    /// A row of a list became the selected one.
    Move(String, usize),
    Tick(String, usize, bool),
    /// A head of a table, by its column.
    Sort(String, usize),
    /// The row, the column and the new text of a cell.
    Edit(String, usize, usize, String),
    /// The caret of an area moved to this byte of its text.
    Caret(String, usize),
    /// One of the completions of an area, by its number.
    Take(String, usize),
}

#[derive(Clone)]
pub enum Block {
    Heading(Words),
    /// Wraps.
    Text(Words),
    /// A text that a screen reader reads aloud when it changes.
    Message { id: String, words: Words },
    /// On one line: these from the left, and one at the right end. What does not fit is cut off.
    Line(Vec<Words>, Option<Words>),
    Card(Card),
    /// Beside each other, on more lines when they do not fit.
    Buttons(Vec<Button>),
    Bar(Bar),
    Field(Field),
    /// For a password: drawn and read aloud as dots, not copied, not undone, without an input method. The page keeps what
    /// it got in [`Act::Type`] and gives the same as the value; an empty value empties the field.
    Secret(Field),
    Area(Area),
    Switch { id: String, name: String, on: bool },
    Choice(Choice),
    List(List),
    Table(Table),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Words {
    pub text: String,
    pub look: Look,
}

impl Words {
    pub fn new(text: impl Into<String>, look: Look) -> Self {
        Self { text: text.into(), look }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Normal,
    Strong,
    /// Less important.
    Quiet,
    Small,
    Code,
    Good,
    Busy,
    Bad,
    /// What was searched for, in a row of a list.
    Found,
    /// Goes away, in a row of a list: struck through.
    Old,
    /// Comes instead, in a row of a list.
    New,
}

/// Things that belong together, as one group for a screen reader.
#[derive(Clone)]
pub struct Card {
    pub id: String,
    pub name: String,
    /// What is read aloud after the name.
    pub value: String,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Button {
    pub id: String,
    pub label: String,
    /// For a screen reader.
    pub name: String,
    pub ask: Option<Ask>,
    /// Why it does not work now.
    pub disabled: Option<String>,
    /// For a button that stays pressed.
    pub on: Option<bool>,
}

/// What a person answers before a button does something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    Yes(String),
    /// The answer comes as [`Act::Type`].
    Text { question: String, hint: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bar {
    pub id: String,
    pub name: String,
    pub text: String,
    /// From 0 to 1.
    pub part: f32,
}

/// One line to type in.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub id: String,
    pub name: String,
    pub value: String,
    /// Shown while it is empty.
    pub hint: String,
    pub error: Option<String>,
}

/// One of a list, which opens above the page.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub id: String,
    pub name: String,
    pub options: Vec<String>,
    /// The number of the one that counts now.
    pub chosen: usize,
}

/// Rows of one line, of which only those in view are asked for.
#[derive(Clone)]
pub struct List {
    pub id: String,
    pub name: String,
    pub rows: usize,
    pub selected: Option<usize>,
    /// How many rows are in view. 0: as many as the page has room for.
    pub shown: usize,
    /// The id of a field of which the up, down, page and Enter keys work in this list.
    pub field: Option<String>,
    pub row: Rc<dyn Fn(usize) -> Row>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Row {
    /// Joined without a gap, so that a part of a word can look different.
    pub words: Vec<Words>,
    /// For a row with a box to tick.
    pub tick: Option<bool>,
    /// The lines of a graph in front of it.
    pub lanes: Option<Lanes>,
    /// How far it is moved to the right, for a tree.
    pub level: u8,
    /// At the right end. Its id has to name the row.
    pub button: Option<Button>,
}

/// Like [`List`], with columns.
#[derive(Clone)]
pub struct Table {
    pub id: String,
    pub name: String,
    pub heads: Vec<Head>,
    pub rows: usize,
    /// When this changes, the keys go to that row.
    pub selected: Option<usize>,
    /// How many rows are in view. 0: as many as the page has room for.
    pub shown: usize,
    /// The cells can be changed: with Enter, F2 or a double click.
    pub edits: bool,
    /// The text of a cell, by row and column.
    pub cell: Rc<dyn Fn(usize, usize) -> String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub label: String,
    /// True: the rows are sorted by this column, from low to high. False: from high to low.
    pub sorted: Option<bool>,
}

/// More lines to type in. Enter makes a new line, Ctrl+Enter is [`Act::Enter`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Area {
    pub id: String,
    pub name: String,
    pub value: String,
    /// Shown while it is empty.
    pub hint: String,
    /// How many lines are in view.
    pub shown: usize,
    /// In letters of the same width.
    pub mono: bool,
    /// Underlined in the text. What is wrong there is said elsewhere on the page.
    pub marks: Vec<Mark>,
    /// Completions, shown at the caret. Enter or Tab gives [`Act::Take`], and the page then gives the new value.
    pub offers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    /// Bytes of the value.
    pub range: Range<usize>,
    /// An error and not a warning.
    pub bad: bool,
}

/// The part of a graph that stands in one row of a list. Lanes and colours are numbers from 0; the colours begin again
/// after the last one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lanes {
    /// How many lanes there is room for. The same in every row.
    pub width: u8,
    /// The lane and colour of the dot.
    pub dot: (u8, u8),
    /// Lines from the top of the row to its middle: from a lane, to a lane, with a colour.
    pub above: Vec<(u8, u8, u8)>,
    /// From the middle to the bottom.
    pub below: Vec<(u8, u8, u8)>,
}
