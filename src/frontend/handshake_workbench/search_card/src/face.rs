//! The field, the results, and the question before the window closes, as a page.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use handshake_page_view::{Act, Actor, Block, Button, Context, Field, List, Look, Page, Row, Wish, Words};
use handshake_search_bar::{Done, Note, SearchBar, State, Turn};
use handshake_search_source as source;

pub(crate) const TYPED: &str = "search-bar.typed";
const STATUS: &str = "search-bar.status";
const LIST: &str = "search-bar.results";
const BUTTON: &str = "search-bar.button-";
const STAY: &str = "search-bar.stay";
const COPY: &str = "search-bar.copy";
const CLOSE_WINDOW: &str = "search-bar.close-window";

/// An answer to the question before the window closes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    Stay,
    Copy,
    CloseWindow,
}

/// What the page and the part have together.
pub(crate) struct Shared {
    pub bar: SearchBar,
    /// The card shows the results.
    pub results: bool,
    /// The bar became a note that is not shown yet.
    pub turned: Option<(Note, String)>,
    pub done: Vec<Done>,
    /// What went wrong last.
    pub problem: Option<String>,
    /// So many quick notes would be lost when the window closes.
    pub asks: Option<usize>,
    pub answers: Vec<Answer>,
    /// The keyboard goes to the field.
    pub wants_field: bool,
}

impl Shared {
    pub fn new(bar: SearchBar) -> Self {
        Self {
            bar,
            results: false,
            turned: None,
            done: Vec::new(),
            problem: None,
            asks: None,
            answers: Vec::new(),
            wants_field: false,
        }
    }

    pub fn take(&mut self, turn: Result<Turn, String>) {
        match turn {
            Ok(Turn::Search) => {}
            Ok(Turn::Note(note, text)) => {
                self.turned = Some((note, text));
                self.results = false;
            }
            Err(why) => self.problem = Some(why),
        }
    }

    pub fn pick(&mut self, row: usize, beside: bool, by: Actor) {
        let (done, result) = self.bar.pick(row, beside, by);
        self.done.push(done);
        self.problem = result.err();
    }

    fn typed(&mut self, text: String) -> Result<(), String> {
        let is_empty = text.is_empty();
        self.problem = None;
        let turn = self.bar.set_typed(text, Instant::now())?;
        // With a note under it the empty bar gives the card back to the note.
        self.results = !(is_empty && self.bar.note().is_some());
        self.take(Ok(turn));
        if self.turned.is_none() {
            let done = self.bar.elsewhere()?;
            self.done.push(done);
        }
        Ok(())
    }
}

pub(crate) struct Face(pub Rc<RefCell<Shared>>);

fn look(look: source::Look) -> Look {
    match look {
        source::Look::Normal => Look::Normal,
        source::Look::Found => Look::Found,
        source::Look::Quiet => Look::Quiet,
        source::Look::Small => Look::Small,
        source::Look::Code => Look::Code,
    }
}

fn button(id: &str, label: &str, name: &str, on: Option<bool>) -> Button {
    Button { id: id.to_owned(), label: label.to_owned(), name: name.to_owned(), ask: None, disabled: None, on }
}

fn row(number: usize, row: &source::Row) -> Row {
    Row {
        words: row.words.iter().map(|words| Words::new(&words.text, look(words.look))).collect(),
        level: row.level,
        button: row.button.as_ref().map(|one| button(&format!("{BUTTON}{number}"), &one.label, &one.name, one.on)),
        ..Row::default()
    }
}

impl Page for Face {
    fn blocks(&self) -> Vec<Block> {
        let shared = self.0.borrow();
        let bar = &shared.bar;
        let mut blocks = vec![Block::Field(Field {
            id: TYPED.to_owned(),
            name: "Search, or write a note".to_owned(),
            value: bar.typed().to_owned(),
            hint: bar.hint().to_owned(),
            error: None,
        })];
        if let Some(many) = shared.asks {
            let what = if many == 1 { "A quick note is".to_owned() } else { format!("{many} quick notes are") };
            let text = format!("{what} not kept yet, and will be lost when the window closes.");
            blocks.push(Block::Message { id: STATUS.to_owned(), words: Words::new(text, Look::Bad) });
            blocks.push(Block::Buttons(vec![
                button(STAY, "Stay", "Keep the window open", None),
                button(COPY, "Copy the text", "Copy the text of the quick notes that are not kept", None),
                button(CLOSE_WINDOW, "Close anyway", "Close the window and lose these quick notes", None),
            ]));
        } else if shared.results {
            let (say, state) = bar.say();
            let words = match (&shared.problem, state) {
                (Some(why), _) => Words::new(why, Look::Bad),
                (None, State::Bad) => Words::new(say, Look::Bad),
                (None, State::Busy) => Words::new(say, Look::Busy),
                (None, State::Quiet) => Words::new(say, Look::Quiet),
            };
            let rows = Rc::clone(bar.rows());
            blocks.push(Block::Message { id: STATUS.to_owned(), words });
            blocks.push(Block::List(List {
                id: LIST.to_owned(),
                name: bar.title().to_owned(),
                rows: rows.len(),
                selected: bar.chosen(),
                shown: 0,
                field: Some(TYPED.to_owned()),
                row: Rc::new(move |number| rows.get(number).map(|one| row(number, one)).unwrap_or_default()),
            }));
        }
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let mut shared = self.0.borrow_mut();
        match act {
            Act::Type(id, text) if id == TYPED => {
                let done = shared.typed(text);
                shared.problem = done.err();
            }
            Act::Move(id, row) if id == LIST => return shared.bar.choose(row),
            Act::Pick(id, row) if id == LIST => shared.pick(row, false, by),
            Act::Press(id) => match id.as_str() {
                STAY => shared.answers.push(Answer::Stay),
                COPY => shared.answers.push(Answer::Copy),
                // What would be lost is the person's to give up.
                CLOSE_WINDOW if by == Actor::Person => shared.answers.push(Answer::CloseWindow),
                CLOSE_WINDOW => return Err("Only the person can give up these notes.".to_owned()),
                id => {
                    if let Some(row) = id.strip_prefix(BUTTON).and_then(|row| row.parse().ok()) {
                        shared.problem = shared.bar.press(row, by).err();
                    }
                }
            },
            _ => {}
        }
        Ok(())
    }

    fn again(&self) -> Option<Duration> {
        self.0.borrow().bar.again(Instant::now())
    }

    fn key_context(&self) -> Context {
        Context::of(&["searchBarFocus"])
    }

    fn wishes(&mut self) -> Vec<Wish> {
        let wants = std::mem::take(&mut self.0.borrow_mut().wants_field);
        wants.then(|| Wish::Focus(TYPED.to_owned())).into_iter().collect()
    }
}
