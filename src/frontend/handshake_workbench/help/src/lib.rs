//! The help of Handshake as a page: the user manual of the backend, which can be searched.

mod manual;

use std::rc::Rc;
use std::sync::mpsc;

use handshake_page_view::{part, Act, Actor, Block, Button, Command, Field, List, Look, Page, Place, Row, Wish, Words};
use handshake_shell_part::{Part, PartWaker};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use manual::{Entry, Manual, ManualPage};

const HELP: &str = "help";
const TYPED: &str = "help.search";
const LIST: &str = "help.list";
const BACK: &str = "help.back";
const AGAIN: &str = "help.again";
const LINK: &str = "help.page.";

enum Answer {
    All(Result<Vec<Entry>, String>),
    Found(Result<Vec<Entry>, String>),
    Page(Result<ManualPage, String>),
}

/// What was asked last. What was asked before it is stopped.
struct Asked {
    answer: mpsc::Receiver<Answer>,
    work: AbortHandle,
}

impl Drop for Asked {
    fn drop(&mut self) {
        self.work.abort();
    }
}

struct HelpPage {
    manual: Manual,
    runtime: Handle,
    waker: Option<PartWaker>,
    asked: Option<Asked>,
    typed: String,
    /// All pages, in the order of the manual, once they are read. They also give the links their titles.
    pages: Option<Rc<Vec<Entry>>>,
    /// What was found, while something is typed.
    found: Option<Rc<Vec<Entry>>>,
    selected: usize,
    /// The names of the pages that were opened after each other; the last one is shown.
    way: Vec<String>,
    open: Option<ManualPage>,
    problem: Option<String>,
    wishes: Vec<Wish>,
}

/// The help as a part of the product window. `address` is the one of the backend.
pub fn help(address: &str, runtime: Handle) -> Box<dyn Part> {
    let page = HelpPage {
        manual: Manual::new(address),
        runtime,
        waker: None,
        asked: None,
        typed: String::new(),
        pages: None,
        found: None,
        selected: 0,
        way: Vec::new(),
        open: None,
        problem: None,
        wishes: Vec::new(),
    };
    part(HELP, "Help", Place::Beside, Box::new(page))
}

impl HelpPage {
    /// Asks the backend for what has to be shown now and is not there.
    fn ask(&mut self) {
        let (manual, typed, name) = (self.manual.clone(), self.typed.trim().to_owned(), self.way.last().cloned());
        let (sender, answer) = mpsc::channel();
        let (waker, all) = (self.waker.clone(), self.pages.is_none());
        let work = self.runtime.spawn(async move {
            // Nobody listens any more when the window ends.
            if all {
                let _ = sender.send(Answer::All(manual.pages().await));
            }
            if let Some(name) = name {
                let _ = sender.send(Answer::Page(manual.page(&name).await));
            } else if !typed.is_empty() {
                let _ = sender.send(Answer::Found(manual.search(&typed).await));
            }
            drop(sender);
            if let Some(waker) = waker {
                waker.wake();
            }
        });
        self.problem = None;
        self.asked = Some(Asked { answer, work: work.abort_handle() });
    }

    fn entries(&self) -> Rc<Vec<Entry>> {
        self.found.clone().or_else(|| self.pages.clone()).unwrap_or_default()
    }

    fn page(&self, name: &str) -> Option<&Entry> {
        self.pages.iter().flat_map(|pages| pages.iter()).find(|page| page.page == name)
    }

    fn open(&mut self, name: String) {
        self.way.push(name);
        self.open = None;
        self.ask();
    }

    fn title<'a>(&'a self, name: &'a str) -> &'a str {
        self.page(name).map_or(name, |page| &page.title)
    }

    fn list(&self) -> Vec<Block> {
        let entries = self.entries();
        let rows = entries.len();
        let nothing = self.found.is_some() && rows == 0 && self.asked.is_none();
        let row = move |number: usize| {
            let Some(entry) = entries.get(number) else { return Row::default() };
            let mut words = vec![Words::new(&*entry.title, Look::Normal)];
            if !entry.excerpt.is_empty() {
                let excerpt = entry.excerpt.split_whitespace().collect::<Vec<_>>().join(" ");
                words.push(Words::new(format!("   {excerpt}"), Look::Quiet));
            }
            Row { words, ..Row::default() }
        };
        vec![
            Block::Field(Field {
                id: TYPED.to_owned(),
                name: "Search the help".to_owned(),
                value: self.typed.clone(),
                hint: "Search the help".to_owned(),
                error: nothing.then(|| "No page has these words.".to_owned()),
            }),
            Block::List(List {
                id: LIST.to_owned(),
                name: "Pages of the help".to_owned(),
                rows,
                selected: (rows > 0).then_some(self.selected),
                shown: 0,
                field: Some(TYPED.to_owned()),
                row: Rc::new(row),
            }),
        ]
    }

    fn opened(&self, page: &ManualPage) -> Vec<Block> {
        let mut blocks = vec![Block::Heading(Words::new(&*page.title, Look::Strong))];
        for section in &page.sections {
            if section.title != page.title {
                blocks.push(Block::Heading(Words::new(&*section.title, Look::Strong)));
            }
            blocks.extend(self.text(&section.text));
        }
        // By its number: not every name of a page can stand in an id.
        let links = page.links.iter().enumerate().filter(|(_, name)| self.page(name).is_some());
        let links: Vec<_> = links.map(|(at, name)| button(format!("{LINK}{at}"), self.title(name))).collect();
        if !links.is_empty() {
            blocks.push(Block::Heading(Words::new("See also", Look::Strong)));
            blocks.push(Block::Buttons(links));
        }
        blocks
    }

    /// The manual is written in Markdown with one paragraph or point on a line.
    fn text(&self, text: &str) -> Vec<Block> {
        let mut blocks = Vec::new();
        let mut code = false;
        for line in text.lines() {
            if line.trim_start().starts_with("```") {
                code = !code;
            } else if code {
                blocks.push(Block::Text(Words::new(line, Look::Code)));
            } else if let Some(heading) = line.strip_prefix('#') {
                blocks.push(Block::Heading(Words::new(self.plain(heading.trim_start_matches('#').trim()), Look::Strong)));
            } else if !line.trim().is_empty() {
                blocks.push(Block::Text(Words::new(self.plain(line.trim()), Look::Normal)));
            }
        }
        blocks
    }

    /// Without the signs of Markdown, and with the titles of the pages that it names.
    fn plain(&self, line: &str) -> String {
        let mut plain = String::new();
        let mut rest = line;
        while let Some((before, (name, after))) =
            rest.split_once("[[").and_then(|(before, link)| Some((before, link.split_once("]]")?)))
        {
            plain.push_str(before);
            plain.push_str(self.title(name));
            rest = after;
        }
        plain.push_str(rest);
        plain.replace("**", "").replace('`', "")
    }
}

fn button(id: String, label: &str) -> Button {
    Button { id, label: label.to_owned(), name: label.to_owned(), ask: None, disabled: None, on: None }
}

impl Page for HelpPage {
    fn person_left(&mut self) {
        self.typed.clear();
        self.way.clear();
        (self.asked, self.found, self.open, self.problem) = (None, None, None, None);
        self.selected = 0;
        self.wishes.clear();
    }

    fn started(&mut self, waker: PartWaker) {
        self.waker = Some(waker);
    }

    fn blocks(&self) -> Vec<Block> {
        let mut blocks = Vec::new();
        if self.way.is_empty() {
            blocks.extend(self.list());
        } else {
            blocks.push(Block::Buttons(vec![button(BACK.to_owned(), "Back")]));
            blocks.extend(self.open.iter().flat_map(|page| self.opened(page)));
        }
        if let Some(problem) = &self.problem {
            let words = Words::new(&**problem, Look::Bad);
            blocks.push(Block::Message { id: "help.problem".to_owned(), words });
            blocks.push(Block::Buttons(vec![button(AGAIN.to_owned(), "Try again")]));
        }
        blocks
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, typed) if id == TYPED => {
                self.typed = typed;
                if self.typed.trim().is_empty() {
                    (self.found, self.selected, self.asked) = (None, 0, None);
                } else {
                    self.ask();
                }
            }
            Act::Pick(id, number) if id == LIST => {
                if let Some(name) = self.entries().get(number).map(|entry| entry.page.clone()) {
                    self.selected = number;
                    self.open(name);
                }
            }
            Act::Move(id, number) if id == LIST => self.selected = number,
            Act::Press(id) if id == BACK => {
                self.way.pop();
                (self.open, self.asked, self.problem) = (None, None, None);
                if !self.way.is_empty() {
                    self.ask();
                }
            }
            Act::Press(id) if id == AGAIN => self.ask(),
            Act::Press(id) => {
                let at = id.strip_prefix(LINK).and_then(|at| at.parse::<usize>().ok());
                let name = at.zip(self.open.as_ref()).and_then(|(at, page)| page.links.get(at).cloned());
                if let Some(name) = name {
                    self.open(name);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn update(&mut self) {
        // The first time that it is shown.
        if self.asked.is_none() && self.pages.is_none() && self.problem.is_none() {
            self.ask();
        }
        while let Some(asked) = &self.asked {
            match asked.answer.try_recv() {
                Ok(Answer::All(Ok(pages))) => self.pages = Some(Rc::new(pages)),
                Ok(Answer::Found(Ok(found))) => (self.found, self.selected) = (Some(Rc::new(found)), 0),
                Ok(Answer::Page(Ok(page))) => self.open = Some(page),
                Ok(Answer::All(Err(why)) | Answer::Found(Err(why)) | Answer::Page(Err(why))) => self.problem = Some(why),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => self.asked = None,
            }
        }
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn runs(&self) -> &[&'static str] {
        &["open_manual"]
    }

    fn run(&mut self, _command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        self.wishes.push(Wish::Show(HELP));
        true
    }
}
