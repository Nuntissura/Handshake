//! The output of programs, one list for each.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_app_state_settings_host::Shared;
use handshake_messages::{Channel, Output};
use handshake_page_view::{Act, Actor, Block, Button, Choice, Command, List, Look, Page, Row, Wish, Words};
use serde_json::Value;

use crate::OUTPUT;

const PROGRAM: &str = "output.program";
const LINES: &str = "output.lines";
const CLEAR: &str = "output.clear";

pub struct OutputPage {
    output: Rc<RefCell<Output>>,
    settings: Shared,
    program: String,
    /// The line where the person is. `None`: at the end, and new lines come into view.
    line: Option<usize>,
    wishes: Vec<Wish>,
}

impl OutputPage {
    pub fn new(output: Rc<RefCell<Output>>, settings: Shared) -> Self {
        Self { output, settings, program: String::new(), line: None, wishes: Vec::new() }
    }

    fn choose(&mut self, program: &str) {
        (self.program, self.line) = (program.to_owned(), None);
    }

    /// The chosen program, or the first one.
    fn chosen(&self, channels: &[Channel]) -> usize {
        channels.iter().position(|channel| channel.name == self.program).unwrap_or(0)
    }
}

impl Page for OutputPage {
    fn person_left(&mut self) {
        self.output.borrow_mut().forget_all();
        self.program.clear();
        self.line = None;
        self.wishes.clear();
    }

    fn blocks(&self) -> Vec<Block> {
        let output = self.output.borrow();
        let channels = output.channels();
        let chosen = self.chosen(channels);
        let Some(channel) = channels.get(chosen) else {
            return vec![Block::Text(Words::new("No program has written anything yet.", Look::Quiet))];
        };
        let clear = Button {
            id: CLEAR.to_owned(),
            label: "Clear".to_owned(),
            name: format!("Clear the output of {}", channel.name),
            ask: None,
            disabled: None,
            on: None,
        };
        let stays = self.settings.borrow().options().output_stays;
        let last = channel.len().checked_sub(1);
        let (lines, program) = (Rc::clone(&self.output), chosen);
        let row = move |number: usize| {
            let lines = lines.borrow();
            let line = lines.channels().get(program).and_then(|channel| channel.line(number)).unwrap_or_default();
            Row { words: vec![Words::new(line, Look::Code)], ..Row::default() }
        };
        vec![
            Block::Choice(Choice {
                id: PROGRAM.to_owned(),
                name: "Output of".to_owned(),
                options: channels.iter().map(|channel| channel.name.clone()).collect(),
                chosen,
            }),
            Block::Buttons(vec![clear]),
            Block::List(List {
                id: LINES.to_owned(),
                name: format!("Output of {}", channel.name),
                rows: channel.len(),
                selected: self.line.filter(|_| stays).or(last),
                shown: 0,
                field: None,
                row: Rc::new(row),
            }),
        ]
    }

    fn act(&mut self, act: Act, _actor: Actor) -> Result<(), String> {
        let (name, lines) = {
            let output = self.output.borrow();
            let channels = output.channels();
            let at = if let Act::Choose(id, number) = &act { (id == PROGRAM).then_some(*number) } else { None };
            let Some(channel) = channels.get(at.unwrap_or_else(|| self.chosen(channels))) else { return Ok(()) };
            (channel.name.clone(), channel.len())
        };
        match act {
            Act::Choose(id, _) if id == PROGRAM => self.choose(&name),
            Act::Move(id, line) if id == LINES => self.line = (line + 1 < lines).then_some(line),
            Act::Press(id) if id == CLEAR => {
                self.output.borrow_mut().clear(&name);
                self.line = None;
            }
            _ => {}
        }
        Ok(())
    }

    fn runs(&self) -> &[&'static str] {
        &["show_output"]
    }

    fn run(&mut self, _command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        self.wishes.push(Wish::Show(OUTPUT));
        true
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
