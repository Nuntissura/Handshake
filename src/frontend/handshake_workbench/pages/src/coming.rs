//! The messages that come up in the corner of the window. They never take the keyboard: with it a person reads and
//! answers them in the list of messages.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use handshake_app_state_settings_host::Shared;
use handshake_messages::Messages;
use handshake_page_view::{Act, Actor, Block, Page, Wish};

use crate::card::{card, pressed, Pressed};

const ONE: &str = "messages.coming.m";

pub struct ComingMessages {
    messages: Rc<RefCell<Messages>>,
    settings: Shared,
    /// When the next one goes away by itself.
    until: Option<Instant>,
    wishes: Vec<Wish>,
}

impl ComingMessages {
    pub fn new(messages: Rc<RefCell<Messages>>, settings: Shared) -> Self {
        Self { messages, settings, until: None, wishes: Vec::new() }
    }
}

impl Page for ComingMessages {
    fn blocks(&self) -> Vec<Block> {
        let settings = self.settings.borrow();
        let messages = self.messages.borrow();
        messages.in_view(&settings.options().quiet).map(|message| card(message, ONE, "Close")).collect()
    }

    fn act(&mut self, act: Act, _actor: Actor) -> Result<(), String> {
        let Act::Press(id) = act else { return Ok(()) };
        let mut messages = self.messages.borrow_mut();
        match pressed(&messages, ONE, &id) {
            Some(Pressed::Away(id)) => messages.close(id),
            Some(Pressed::Command(id, command)) => {
                messages.close(id);
                self.wishes.push(Wish::Run(command));
            }
            None => {}
        }
        Ok(())
    }

    fn update(&mut self) {
        self.until = self.messages.borrow_mut().update(Instant::now());
    }

    fn again(&self) -> Option<Duration> {
        self.until.map(|until| until.saturating_duration_since(Instant::now()))
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
