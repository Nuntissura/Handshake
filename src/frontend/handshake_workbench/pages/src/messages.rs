//! All messages, to read again, and what does not come up.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_app_state_settings_host::Shared;
use handshake_messages::Messages;
use handshake_page_view::{Act, Actor, Ask, Block, Command, Look, Page, Wish, Words};
use serde_json::{json, Value};

use crate::card::{button, card, pressed, Pressed};
use crate::{setting, MESSAGES};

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
}

impl Page for MessagesPage {
    fn person_left(&mut self) {
        self.messages.borrow_mut().forget_all();
        self.wishes.clear();
    }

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
            blocks.extend(messages.all().map(|message| card(message, ONE, "Take away")));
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
                let mut messages = self.messages.borrow_mut();
                match pressed(&messages, ONE, &id) {
                    Some(Pressed::Away(id)) => messages.forget(id),
                    Some(Pressed::Command(_, command)) => self.wishes.push(Wish::Run(command)),
                    None => {}
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn runs(&self) -> &[&'static str] {
        &["show_messages", "close_messages", "toggle_do_not_disturb"]
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, by: Actor) -> bool {
        match command.name {
            "show_messages" => self.wishes.push(Wish::Show(MESSAGES)),
            "close_messages" => self.messages.borrow_mut().close_all(),
            "toggle_do_not_disturb" => {
                let quiet = self.settings.borrow().options().quiet.all;
                return setting::set(&self.settings, "handshake.messages.quiet", json!(!quiet), by).is_ok();
            }
            _ => return false,
        }
        true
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
