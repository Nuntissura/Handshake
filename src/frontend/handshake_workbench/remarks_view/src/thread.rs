//! One thread, or a new one, as a page between two rows of the text.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_page_view::{part, part_up_to, Act, Actor, Area, Ask as Question, Block, Button, Card, Command, Context, Look, Page, Place, Wish, Words};
use handshake_remarks::{when, Ask, Choices, Located, On, Remark};
use handshake_shell_part::Part;
use serde_json::Value;

use crate::held::{Held, Open, Text};

const ID: &str = "remark";
/// In logical pixels, for a thread that scrolls.
const MOST_HEIGHT: f32 = 320.0;
const NEW: &str = "remark.new-text";
const SEND: &str = "remark.send";
const RESOLVE: &str = "remark.resolve";
const CLOSE: &str = "remark.close";
// Before the id of a remark.
const CHANGE: &str = "remark.change.";
const TAKE_AWAY: &str = "remark.take-away.";
const TEXT: &str = "remark.text.";
const SAVE: &str = "remark.save.";
const LEAVE: &str = "remark.leave.";

struct ThreadPage {
    held: Rc<RefCell<Held>>,
    on: On,
    wishes: Vec<Wish>,
}

pub(crate) fn part_of(held: Rc<RefCell<Held>>, on: On, limited: bool) -> Box<dyn Part> {
    let page = Box::new(ThreadPage { held, on, wishes: vec![Wish::Focus(NEW.to_owned())] });
    if limited {
        part_up_to(ID, "Remark", Place::Beside, page, MOST_HEIGHT)
    } else {
        part(ID, "Remark", Place::Beside, page)
    }
}

fn button(id: String, label: &str) -> Button {
    Button { id, label: label.to_owned(), name: label.to_owned(), ask: None, disabled: None, on: None }
}

/// The signs of Markdown for bold and code are left out; every line of the text is one on the page.
fn text(text: &str) -> impl Iterator<Item = Block> + '_ {
    let mut code = false;
    text.lines().filter_map(move |line| {
        if line.trim_start().starts_with("```") {
            code = !code;
            return None;
        }
        let words = if code { Words::new(line, Look::Code) } else { Words::new(line.replace("**", "").replace('`', ""), Look::Normal) };
        (!line.trim().is_empty()).then_some(Block::Text(words))
    })
}

fn area(id: String, name: &str, value: &str) -> Block {
    Block::Area(Area {
        id,
        name: name.to_owned(),
        value: value.to_owned(),
        hint: format!("{name} (Ctrl+Enter sends it)"),
        shown: 3,
        ..Area::default()
    })
}

fn remark(remark: &Remark, text_of: &Text, choices: Choices) -> Block {
    let mut head = vec![Words::new(&*remark.author, Look::Strong)];
    if remark.is_model {
        head.push(Words::new("model", Look::Quiet));
    }
    head.push(Words::new(when(remark.at, choices.relative_time), Look::Quiet));
    if let Some(changed) = remark.changed {
        head.push(Words::new(format!("changed {}", when(changed, choices.relative_time)), Look::Quiet));
    }
    let mut blocks = vec![Block::Line(head, None)];
    let id = &remark.id;
    if let Some(draft) = text_of.drafts.get(id) {
        blocks.push(area(format!("{TEXT}{id}"), "New text of this remark", draft));
        blocks.push(Block::Buttons(vec![
            button(format!("{SAVE}{id}"), "Save"),
            button(format!("{LEAVE}{id}"), "Leave as it was"),
        ]));
    } else {
        blocks.extend(text(&remark.text));
        let mut buttons = Vec::new();
        if remark.own {
            buttons.push(button(format!("{CHANGE}{id}"), "Change"));
        }
        let ask = Some(Question::Yes("Take this remark away? It cannot be brought back.".to_owned()));
        buttons.push(Button { ask, ..button(format!("{TAKE_AWAY}{id}"), "Take away") });
        blocks.push(Block::Buttons(buttons));
    }
    Block::Card(Card { id: format!("remark.card.{id}"), name: remark.author.clone(), value: remark.text.clone(), blocks })
}

impl ThreadPage {
    fn of_thread(located: &Located, held: &Text, choices: Choices) -> Vec<Block> {
        let thread = &located.thread;
        let mut blocks = Vec::new();
        if let Some(who) = &thread.resolved {
            blocks.push(Block::Text(Words::new(format!("Resolved by {who}"), Look::Good)));
        }
        if located.is_lost {
            let why = "The lines of this remark are not in the text any more. They were:";
            blocks.push(Block::Text(Words::new(why, Look::Quiet)));
            blocks.extend(thread.place.quote.lines().take(5).map(|line| Block::Text(Words::new(line, Look::Code))));
        }
        blocks.extend(thread.remarks.iter().map(|one| remark(one, held, choices)));
        blocks
    }

    fn send(&self, held: &mut Held) -> Result<(), String> {
        let text = held.text(&self.on).ok_or("The text is not open any more.")?;
        let Some(open) = text.open.clone() else { return Ok(()) };
        let key = if let Open::Thread(id) = &open { id.as_str() } else { "" };
        let draft = text.drafts.get(key).map(|draft| draft.trim().to_owned()).filter(|draft| !draft.is_empty());
        let draft = draft.ok_or("Write something first.")?;
        let ask = match open {
            Open::Thread(thread) => Ask::Answer { thread, text: draft },
            Open::New(range) => {
                let place = held.place(&self.on, range).ok_or("The text is not open any more.")?;
                Ask::Begin { place, text: draft }
            }
        };
        held.ask(&self.on, ask);
        Ok(())
    }

    fn save(&self, held: &mut Held, remark: &str) -> Result<(), String> {
        let draft = held.text(&self.on).and_then(|text| text.drafts.get(remark)).map(|draft| draft.trim().to_owned());
        let text = draft.filter(|draft| !draft.is_empty()).ok_or("Write something first, or take the remark away.")?;
        held.ask(&self.on, Ask::Change { remark: remark.to_owned(), text });
        Ok(())
    }
}

impl Page for ThreadPage {
    fn blocks(&self) -> Vec<Block> {
        let held = self.held.borrow();
        let choices = held.choices();
        let Some(text) = held.text(&self.on) else { return Vec::new() };
        let (mut blocks, name, key, thread) = match &text.open {
            None => return Vec::new(),
            Some(Open::New(_)) => (Vec::new(), "Remark", "", None),
            Some(Open::Thread(id)) => {
                let Some(located) = text.remarks.thread(id) else { return Vec::new() };
                (Self::of_thread(located, text, choices), "Answer", id.as_str(), Some(&located.thread))
            }
        };
        blocks.push(area(NEW.to_owned(), name, text.drafts.get(key).map_or("", String::as_str)));
        if let Some(problem) = &text.problem {
            blocks.push(Block::Message { id: "remark.problem".to_owned(), words: Words::new(&**problem, Look::Bad) });
        }
        let waits = text.is_busy().then(|| "The last request is not answered yet.".to_owned());
        let mut buttons = vec![Button { disabled: waits.clone(), ..button(SEND.to_owned(), if thread.is_some() { "Answer" } else { "Add" }) }];
        if let Some(thread) = thread {
            let label = if thread.resolved.is_some() { "Open again" } else { "Resolve" };
            buttons.push(Button { disabled: waits, ..button(RESOLVE.to_owned(), label) });
        }
        let asks = choices.ask_before_closing && text.has_draft();
        let ask = asks.then(|| Question::Yes("What you typed was not sent. Close this remark?".to_owned()));
        buttons.push(Button { ask, ..button(CLOSE.to_owned(), "Close") });
        blocks.push(Block::Buttons(buttons));
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let mut held = self.held.borrow_mut();
        let writes = match &act {
            Act::Enter(_) => true,
            Act::Press(id) => id != CLOSE && !id.starts_with(CHANGE) && !id.starts_with(LEAVE),
            _ => false,
        };
        if writes && by == Actor::Model {
            return Err("A model writes remarks with a sign-in of its own, by the requests of the backend.".to_owned());
        }
        match act {
            Act::Type(id, typed) => {
                let Some(text) = held.text_mut(&self.on) else { return Ok(()) };
                let key = match (&text.open, id.strip_prefix(TEXT)) {
                    (_, Some(remark)) => remark.to_owned(),
                    (Some(Open::Thread(thread)), None) => thread.clone(),
                    _ => String::new(),
                };
                text.drafts.insert(key, typed);
            }
            Act::Enter(id) => match id.strip_prefix(TEXT) {
                Some(remark) => self.save(&mut held, remark)?,
                None => self.send(&mut held)?,
            },
            Act::Press(id) if id == SEND => self.send(&mut held)?,
            Act::Press(id) if id == CLOSE => {
                if let Some(text) = held.text_mut(&self.on) {
                    text.set_open(None);
                }
            }
            Act::Press(id) if id == RESOLVE => {
                let open = held.text(&self.on).and_then(|text| match &text.open {
                    Some(Open::Thread(id)) => text.remarks.thread(id),
                    _ => None,
                });
                let ask = open.map(|open| Ask::Resolve { thread: open.thread.id.clone(), resolved: open.thread.resolved.is_none() });
                if let Some(ask) = ask {
                    held.ask(&self.on, ask);
                }
            }
            Act::Press(id) => {
                if let Some(remark) = id.strip_prefix(TAKE_AWAY) {
                    held.ask(&self.on, Ask::TakeAway { remark: remark.to_owned() });
                } else if let Some(remark) = id.strip_prefix(SAVE) {
                    self.save(&mut held, remark)?;
                } else if let Some(text) = held.text_mut(&self.on) {
                    if let Some(remark) = id.strip_prefix(LEAVE) {
                        text.drafts.remove(remark);
                    } else if let Some(remark) = id.strip_prefix(CHANGE) {
                        let all = text.remarks.threads().iter().flat_map(|one| &one.thread.remarks);
                        let now = all.into_iter().find(|one| one.id == remark).map(|one| one.text.clone());
                        text.drafts.insert(remark.to_owned(), now.unwrap_or_default());
                        self.wishes.push(Wish::Focus(format!("{TEXT}{remark}")));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn key_context(&self) -> Context {
        Context::of(&["remarkFocus"])
    }

    fn runs(&self) -> &[&'static str] {
        &["hide_remark"]
    }

    fn run(&mut self, _command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        let mut held = self.held.borrow_mut();
        let asks = held.choices().ask_before_closing;
        let Some(text) = held.text_mut(&self.on) else { return false };
        if asks && text.has_draft() {
            // The button asks; the keyboard goes to it.
            self.wishes.push(Wish::Focus(CLOSE.to_owned()));
        } else {
            text.set_open(None);
        }
        true
    }
}
