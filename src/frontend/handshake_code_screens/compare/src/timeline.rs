//! The list of the older versions of a file, beside the comparison.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_page_view::{Act, Actor, Ask, Block, Button, List, Look, Page, Row, Words};

use crate::older::Entry;

const LIST: &str = "compare.older.list";
const PUT_BACK: &str = "compare.older.put-back";
const CLOSE: &str = "compare.older.close";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wanted {
    Show(usize),
    PutBack(Actor),
    Close,
}

#[derive(Default)]
pub(crate) struct Listed {
    pub file: String,
    pub entries: Rc<Vec<Entry>>,
    pub chosen: Option<usize>,
    pub messages: Vec<String>,
    pub is_reading: bool,
    /// The chosen version was read, and the file is open.
    pub can_put_back: bool,
    pub wanted: Option<Wanted>,
}

pub(crate) struct Timeline(pub Rc<RefCell<Listed>>);

impl Page for Timeline {
    fn blocks(&self) -> Vec<Block> {
        let listed = self.0.borrow();
        let state = match (listed.is_reading, listed.entries.len()) {
            (true, _) => "Reading\u{2026}".to_owned(),
            (_, 0) => "No older versions".to_owned(),
            (_, count) => format!("{count} versions"),
        };
        let title = Words::new(format!("Older versions of {}", listed.file), Look::Strong);
        let mut blocks = vec![Block::Heading(title), Block::Text(Words::new(state, Look::Quiet))];
        blocks.extend(listed.messages.iter().enumerate().map(|(at, text)| Block::Message {
            id: format!("compare.older.message-{at}"),
            words: Words::new(text.clone(), Look::Bad),
        }));
        let question = format!("Make this version the text of {} again, and save it? Undo brings back the text of now.", listed.file);
        let button = |id: &str, label: &str, ask, disabled: Option<&str>| Button {
            id: id.to_owned(),
            label: label.to_owned(),
            name: label.to_owned(),
            ask,
            disabled: disabled.map(ToOwned::to_owned),
            on: None,
        };
        let why = (!listed.can_put_back).then_some("Choose a version in the list first.");
        blocks.push(Block::Buttons(vec![
            button(PUT_BACK, "Put back", Some(Ask::Yes(question)), why),
            button(CLOSE, "Close the list", None, None),
        ]));
        let entries = Rc::clone(&listed.entries);
        let row = move |at: usize| {
            let Some(entry) = entries.get(at) else { return Row::default() };
            let look = if entry.is_commit() { Look::Normal } else { Look::Good };
            Row { words: vec![Words::new(format!("{}  ", entry.when()), Look::Quiet), Words::new(entry.words(), look)], ..Row::default() }
        };
        blocks.push(Block::List(List {
            id: LIST.to_owned(),
            name: "Older versions".to_owned(),
            rows: listed.entries.len(),
            selected: listed.chosen,
            shown: 0,
            field: None,
            row: Rc::new(row),
        }));
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let wanted = match act {
            Act::Pick(_, at) | Act::Move(_, at) => Wanted::Show(at),
            Act::Press(id) if id == PUT_BACK && by == Actor::Model => {
                return Err("Only a person can put back an older version.".to_owned());
            }
            Act::Press(id) if id == PUT_BACK => Wanted::PutBack(by),
            Act::Press(id) if id == CLOSE => Wanted::Close,
            _ => return Ok(()),
        };
        self.0.borrow_mut().wanted = Some(wanted);
        Ok(())
    }
}
