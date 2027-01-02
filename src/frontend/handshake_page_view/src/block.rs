//! What a page is made of.

use std::rc::Rc;

use document_state::Actor;
use handshake_shell_part::{OpenTarget, PartWaker};
use handshake_shortcuts::Chord;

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

    /// What it wants of the window. Asked after [`Page::act`] and [`Page::key`]; each wish is given once.
    fn wishes(&mut self) -> Vec<Wish> {
        Vec::new()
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
