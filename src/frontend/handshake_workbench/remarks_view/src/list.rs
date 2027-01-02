//! All remarks of the workspace as a part of the window.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use handshake_page_view::{part, Act, Actor, Block, Button, Command, Field, List, Look, Page, Place, Row, Wish, Words};
use handshake_remarks::{when, Kind, On, Thread};
use handshake_shell_part::{OpenTarget, Part, PartWaker};
use serde_json::Value;

use crate::held::Held;
use crate::LIST;

const TYPED: &str = "remarks.search";
const RESOLVED: &str = "remarks.resolved";
const ROWS: &str = "remarks.list";
const AGAIN: &str = "remarks.again";

struct ListPage {
    held: Rc<RefCell<Held>>,
    typed: String,
    with_resolved: bool,
    selected: usize,
    /// What the list shows now.
    threads: Rc<Vec<Thread>>,
    wishes: Vec<Wish>,
}

pub(crate) fn part_of(held: Rc<RefCell<Held>>) -> Box<dyn Part> {
    let page =
        ListPage { held, typed: String::new(), with_resolved: false, selected: 0, threads: Rc::default(), wishes: Vec::new() };
    part(LIST, "Remarks", Place::Beside, Box::new(page))
}

/// The last part of the path.
fn short(on: &On) -> &str {
    match on.kind {
        Kind::File => on.name.rsplit(['\\', '/']).next().unwrap_or(&on.name),
        Kind::Note => "Note",
    }
}

fn row(thread: &Thread, relative: bool) -> Row {
    let Some(first) = thread.remarks.first() else { return Row::default() };
    let text = first.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut words = vec![
        Words::new(format!("{}, line {}   ", short(&thread.on), thread.place.first + 1), Look::Strong),
        Words::new(format!("{}: ", first.author), Look::Quiet),
        Words::new(text, Look::Normal),
    ];
    let answers = thread.remarks.len() - 1;
    if answers > 0 {
        words.push(Words::new(format!("   {answers} answer{}", if answers == 1 { "" } else { "s" }), Look::Quiet));
    }
    if thread.resolved.is_some() {
        words.push(Words::new("   resolved", Look::Good));
    }
    let last = thread.remarks.last().unwrap_or(first);
    words.push(Words::new(format!("   {}", when(last.at, relative)), Look::Quiet));
    Row { words, ..Row::default() }
}

impl ListPage {
    /// The threads that have the typed words in them.
    fn choose(&mut self) {
        let words: Vec<String> = self.typed.split_whitespace().map(str::to_lowercase).collect();
        let fits = |thread: &&Thread| {
            let remarks = thread.remarks.iter().map(|remark| format!("{} {}", remark.author, remark.text));
            let all = format!("{} {}", thread.on.name, remarks.collect::<Vec<_>>().join(" ")).to_lowercase();
            (self.with_resolved || thread.resolved.is_none()) && words.iter().all(|word| all.contains(word))
        };
        let held = self.held.borrow();
        let now: Vec<Thread> = held.all.iter().flatten().filter(fits).cloned().collect();
        if now != *self.threads {
            self.selected = self.selected.min(now.len().saturating_sub(1));
            self.threads = Rc::new(now);
        }
    }

    fn open(&mut self, number: usize) -> Result<(), String> {
        let Some(thread) = self.threads.get(number) else { return Ok(()) };
        let on = &thread.on;
        let target = match on.kind {
            Kind::File if *on != On::file(&on.name) => {
                return Err(format!("This file is on another computer, {}.", on.computer));
            }
            Kind::File => OpenTarget::File {
                path: PathBuf::from(&on.name),
                line: u32::try_from(thread.place.first + 1).ok(),
                column: None,
            },
            Kind::Note => OpenTarget::Record { kind: "note".to_owned(), id: on.name.clone() },
        };
        self.held.borrow_mut().wanted = Some((on.clone(), thread.id.clone()));
        self.wishes.push(Wish::Open(target));
        Ok(())
    }
}

impl Page for ListPage {
    fn started(&mut self, waker: PartWaker) {
        self.held.borrow_mut().waker = Some(waker);
    }

    fn blocks(&self) -> Vec<Block> {
        let held = self.held.borrow();
        if !held.is_signed_in() {
            let why = "Remarks are kept with a workspace. Sign in and open one to see them.";
            return vec![Block::Text(Words::new(why, Look::Quiet))];
        }
        let mut blocks = vec![
            Block::Field(Field {
                id: TYPED.to_owned(),
                name: "Search remarks".to_owned(),
                value: self.typed.clone(),
                hint: "Search remarks".to_owned(),
                error: None,
            }),
            Block::Switch { id: RESOLVED.to_owned(), name: "Also resolved ones".to_owned(), on: self.with_resolved },
        ];
        if let Some(problem) = &held.all_problem {
            blocks.push(Block::Message { id: "remarks.problem".to_owned(), words: Words::new(&**problem, Look::Bad) });
            let label = "Try again".to_owned();
            let again = Button { id: AGAIN.to_owned(), name: label.clone(), label, ask: None, disabled: None, on: None };
            blocks.push(Block::Buttons(vec![again]));
        }
        let state = match &held.all {
            None if held.all_problem.is_none() => Some("Reading the remarks"),
            Some(all) if all.is_empty() => Some("There are no remarks. Select lines in a text and choose Add Remark on These Lines."),
            Some(_) if self.threads.is_empty() => Some("No remark fits."),
            _ => None,
        };
        if let Some(state) = state {
            blocks.push(Block::Message { id: "remarks.state".to_owned(), words: Words::new(state, Look::Quiet) });
        }
        let (threads, relative) = (Rc::clone(&self.threads), held.choices().relative_time);
        blocks.push(Block::List(List {
            id: ROWS.to_owned(),
            name: "Remarks".to_owned(),
            rows: threads.len(),
            selected: (!threads.is_empty()).then_some(self.selected),
            shown: 0,
            field: Some(TYPED.to_owned()),
            row: Rc::new(move |number| threads.get(number).map(|thread| row(thread, relative)).unwrap_or_default()),
        }));
        blocks
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, typed) if id == TYPED => (self.typed, self.selected) = (typed, 0),
            Act::Switch(id, on) if id == RESOLVED => self.with_resolved = on,
            Act::Move(id, number) if id == ROWS => self.selected = number,
            Act::Pick(id, number) if id == ROWS => {
                self.selected = number;
                return self.open(number);
            }
            Act::Press(id) if id == AGAIN => self.held.borrow_mut().read_all_again(),
            _ => {}
        }
        Ok(())
    }

    fn update(&mut self) {
        self.held.borrow_mut().follow_all();
        self.choose();
    }

    fn again(&self) -> Option<Duration> {
        // What others wrote meanwhile.
        Some(Duration::from_secs(31))
    }

    fn wishes(&mut self) -> Vec<Wish> {
        let mut wishes = std::mem::take(&mut self.wishes);
        if std::mem::take(&mut self.held.borrow_mut().shows_list) {
            wishes.push(Wish::Reveal(LIST));
        }
        wishes
    }

    fn runs(&self) -> &[&'static str] {
        &["show_remarks"]
    }

    fn run(&mut self, _command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        self.wishes.push(Wish::Show(LIST));
        true
    }
}
