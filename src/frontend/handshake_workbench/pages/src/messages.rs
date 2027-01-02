//! All messages, to read again, and what does not come up.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::SystemTime;

use handshake_app_state_settings_host::Shared;
use handshake_messages::{Id, Message, Messages, Weight};
use handshake_page_view::{Act, Actor, Ask, Bar, Block, Button, Card, Look, Page, Wish, Words};
use serde_json::json;

use crate::setting;

const QUIET: &str = "messages.quiet";
const FORGET_ALL: &str = "messages.forget-all";
const FROM: &str = "messages.from.";
const ONE: &str = "messages.m";

pub struct MessagesPage {
    messages: Rc<RefCell<Messages>>,
    settings: Shared,
    wishes: Vec<Wish>,
}

impl MessagesPage {
    pub fn new(messages: Rc<RefCell<Messages>>, settings: Shared) -> Self {
        Self { messages, settings, wishes: Vec::new() }
    }

    /// The parts that said something or are silent, in a fixed order; true for those whose messages come up.
    fn parts(&self) -> Vec<(String, bool)> {
        let quiet = self.settings.borrow().options().quiet.from.clone();
        let mut names: Vec<String> = self.messages.borrow().all().map(|message| message.from.clone()).collect();
        names.extend(quiet.iter().cloned());
        names.sort_unstable();
        names.dedup();
        names.into_iter().map(|name| (!quiet.contains(&name), name)).map(|(on, name)| (name, on)).collect()
    }

    fn set_part(&self, number: usize, comes_up: bool, actor: Actor) -> Result<(), String> {
        let parts = self.parts();
        let (name, _) = parts.get(number).ok_or("This part is not there any more.")?;
        let mut quiet = self.settings.borrow().options().quiet.from.clone();
        if comes_up {
            quiet.remove(name);
        } else {
            quiet.insert(name.clone());
        }
        setting::set(&self.settings, "handshake.messages.quietFrom", json!(quiet), actor)
    }

    fn press(&mut self, id: &str) {
        let Some((number, what)) = id.strip_prefix(ONE).and_then(|rest| rest.split_once('.')) else { return };
        let Ok(id) = number.parse().map(Id) else { return };
        if what == "forget" {
            self.messages.borrow_mut().forget(id);
            return;
        }
        let messages = self.messages.borrow();
        let button = what.strip_prefix("do-").and_then(|at| messages.get(id)?.buttons.get(at.parse::<usize>().ok()?));
        self.wishes.extend(button.map(|button| Wish::Run(button.command)));
    }
}

fn ago(at: SystemTime) -> String {
    let minutes = at.elapsed().map_or(0, |time| time.as_secs() / 60);
    match (minutes, minutes / 60) {
        (0, _) => "just now".to_owned(),
        (1, _) => "a minute ago".to_owned(),
        (minutes, 0) => format!("{minutes} minutes ago"),
        (_, 1) => "an hour ago".to_owned(),
        (_, hours) => format!("{hours} hours ago"),
    }
}

fn button(id: String, label: &str, name: String, ask: Option<Ask>) -> Button {
    Button { id, label: label.to_owned(), name, ask, disabled: None, on: None }
}

fn card(message: &Message) -> Block {
    let id = format!("{ONE}{}", message.id.0);
    let (look, weight) = match message.weight {
        Weight::Info => (Look::Strong, ""),
        Weight::Warning => (Look::Busy, "Warning. "),
        Weight::Error => (Look::Bad, "Error. "),
    };
    let times = if message.times > 1 { format!(", {} times", message.times) } else { String::new() };
    let when = format!("{}{times}", ago(message.at));
    let mut blocks = vec![
        Block::Line(vec![Words::new(&message.from, look)], Some(Words::new(when, Look::Small))),
        Block::Text(Words::new(format!("{weight}{}", message.text), Look::Normal)),
    ];
    if let Some(part) = message.part {
        let text = format!("{:.0} %", part * 100.0);
        blocks.push(Block::Bar(Bar { id: format!("{id}.part"), name: message.text.clone(), text, part }));
    }
    let numbered = message.buttons.iter().enumerate();
    let mut buttons: Vec<Button> =
        numbered.map(|(at, known)| button(format!("{id}.do-{at}"), &known.label, known.label.clone(), None)).collect();
    if message.part.is_none() {
        buttons.push(button(format!("{id}.forget"), "Take away", format!("Take away: {}", message.text), None));
    }
    blocks.push(Block::Buttons(buttons));
    let value = format!("{weight}{}", message.text);
    Block::Card(Card { id, name: message.from.clone(), value, blocks })
}

impl Page for MessagesPage {
    fn blocks(&self) -> Vec<Block> {
        let quiet = self.settings.borrow().options().quiet.all;
        let mut blocks = vec![
            Block::Heading(Words::new("Messages", Look::Normal)),
            Block::Switch { id: QUIET.to_owned(), name: "Do not disturb: only errors come up".to_owned(), on: quiet },
        ];
        let messages = self.messages.borrow();
        if messages.all().next().is_none() {
            blocks.push(Block::Text(Words::new("There are no messages.", Look::Quiet)));
        } else {
            let ask = Ask::Yes("Take away all messages?".to_owned());
            let all = button(FORGET_ALL.to_owned(), "Take all away", "Take away all messages".to_owned(), Some(ask));
            blocks.push(Block::Buttons(vec![all]));
            blocks.extend(messages.all().map(card));
        }
        let parts = self.parts();
        if !parts.is_empty() {
            blocks.push(Block::Heading(Words::new("Which messages come up", Look::Normal)));
        }
        let switches = parts.into_iter().enumerate();
        blocks.extend(switches.map(|(at, (name, on))| Block::Switch { id: format!("{FROM}{at}"), name, on }));
        blocks
    }

    fn act(&mut self, act: Act, actor: Actor) -> Result<(), String> {
        match act {
            Act::Switch(id, on) if id == QUIET => {
                setting::set(&self.settings, "handshake.messages.quiet", json!(on), actor)
            }
            Act::Switch(id, on) => match id.strip_prefix(FROM).and_then(|at| at.parse().ok()) {
                Some(number) => self.set_part(number, on, actor),
                None => Ok(()),
            },
            Act::Press(id) if id == FORGET_ALL => {
                self.messages.borrow_mut().forget_all();
                Ok(())
            }
            Act::Press(id) => {
                self.press(&id);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    /// Whoever sees the list has read it.
    fn update(&mut self) {
        let mut messages = self.messages.borrow_mut();
        if messages.unread() > 0 {
            messages.read_all();
        }
    }
}
