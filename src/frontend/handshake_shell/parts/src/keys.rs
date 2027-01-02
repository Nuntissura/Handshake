//! Every key of the window goes through the shortcuts first. What is no shortcut where the person works goes on to the part.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_shell_input::KeyInput;
use handshake_shell_window::{Control, Modifiers};
use handshake_shortcuts::{Command, Context, Keyboard, Outcome, Shortcuts};

use serde_json::Value as Json;

use crate::state::{By, State};

pub(crate) struct Keys {
    pub(crate) shortcuts: Rc<RefCell<Shortcuts>>,
    keyboard: Keyboard,
    /// The first key of a longer shortcut was pressed.
    waiting: bool,
    /// The key was a shortcut, so what it types is not for the part.
    taken: bool,
    /// What the window says about the keys: that it waits for the next one, or that nothing belongs to them.
    pub(crate) said: Option<String>,
}

impl Keys {
    /// From now on the shortcuts hold what these parts carry out.
    pub(crate) fn new(shortcuts: Rc<RefCell<Shortcuts>>, runs: impl Iterator<Item = &'static str>) -> Self {
        shortcuts.borrow_mut().runs_also(runs);
        Self { shortcuts, keyboard: Keyboard::default(), waiting: false, taken: false, said: None }
    }

    /// The person went to another place: a begun shortcut ends.
    pub(crate) fn forget(&mut self) {
        self.keyboard.forget();
        (self.waiting, self.said) = (false, None);
    }

    fn press(&mut self, key: &KeyInput, held: Modifiers, repeat: bool, context: &Context) -> Outcome {
        let Some(press) = handshake_window_keys::press(key, held) else { return Outcome::Pass };
        if self.waiting && repeat {
            // The first key is still held down.
            return Outcome::Waiting(self.said.take().unwrap_or_default());
        }
        let outcome = match self.keyboard.press(&self.shortcuts.borrow(), press, context) {
            Outcome::Waiting(keys) => Outcome::Waiting(format!("{keys} was pressed. Waiting for the next key.")),
            Outcome::Unknown(keys) => Outcome::Unknown(format!("{keys} is not a shortcut here.")),
            outcome => outcome,
        };
        self.waiting = matches!(outcome, Outcome::Waiting(_));
        outcome
    }
}

impl State {
    /// Whether the part with the keyboard records a shortcut: then it gets every key, those of the window too.
    pub(crate) fn records(&mut self) -> bool {
        let records = self.slots[self.focus].part.records();
        if records {
            self.keys_of.forget();
            self.keys_of.taken = true;
        }
        records
    }

    /// Carries out the shortcut that a key belongs to. Whether it was one.
    pub(crate) fn shortcut(&mut self, control: &Control, by: By<'_>, key: &KeyInput, held: Modifiers, repeat: bool) -> bool {
        if handshake_window_keys::press(key, held).is_none() {
            return false;
        }
        let context = self.slots[self.focus].part.key_context();
        let outcome = self.keys_of.press(key, held, repeat, &context);
        let said = self.keys_of.said.take();
        self.keys_of.taken = !matches!(outcome, Outcome::Pass);
        match outcome {
            Outcome::Waiting(text) | Outcome::Unknown(text) => self.keys_of.said = Some(text),
            Outcome::Run { command, args } => {
                let ran = self.run_command(control, by, command, args.as_ref());
                self.keys_of.taken = ran;
            }
            Outcome::Pass => {}
        }
        self.todo.redraw |= self.keys_of.taken || said != self.keys_of.said;
        self.keys_of.taken
    }

    /// Has the part with the keyboard, or else another one, carry out a command. False: none does it now.
    fn run_command(&mut self, control: &Control, by: By<'_>, command: &'static Command, args: Option<&Json>) -> bool {
        // Delete in a search field never takes something out of the open file.
        let only_here = command.is_for_cursor() && self.slots[self.focus].part.key_context().holds("textInputFocus");
        let others = (0..self.slots.len()).filter(|part| *part != self.focus && !only_here);
        let parts: Vec<usize> = std::iter::once(self.focus).chain(others).collect();
        parts.into_iter().any(|part| {
            if !self.is_free(part) || !self.slots[part].part.runs().contains(&command.name) {
                return false;
            }
            let (ran, wishes) = self.call(control, by, part, |part, context| part.run(command, args, context));
            self.carry_out(control, by, part, wishes);
            ran
        })
    }

    /// Carries out a command that was chosen from a menu or a list. When none does it now, the window says so.
    pub(crate) fn ask_command(&mut self, control: &Control, by: By<'_>, command: &'static Command) {
        self.todo.redraw = true;
        if !self.run_command(control, by, command, None) {
            self.keys_of.said = Some(format!("{} cannot be done here now.", command.title));
        }
    }

    /// Whether a typed text belongs to a key that was a shortcut.
    pub(crate) fn typed_by_shortcut(&self) -> bool {
        self.keys_of.taken
    }
}
