use serde_json::Value as Json;

use crate::{Chord, Command, Context, Key, Keys, Shortcuts};

/// One pressed key that is not a modifier.
#[derive(Clone, Copy, Debug)]
pub struct Press {
    pub chord: Chord,
    /// The keyboard layout makes a character of it. Ctrl and Alt together are AltGr then, and the character is typed.
    pub writes: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Run { command: &'static Command, args: Option<Json> },
    /// The first keys of a longer shortcut. Nobody else gets this key; the text says what was pressed.
    Waiting(String),
    /// Nothing belongs to the keys after a first key. Nobody else gets this key either.
    Unknown(String),
    /// Not a shortcut: the key belongs to the text or control that has the keyboard.
    Pass,
}

/// The keys of one window on their way to a command.
#[derive(Clone, Debug, Default)]
pub struct Keyboard {
    waiting: Vec<Chord>,
}

impl Keyboard {
    pub fn press(&mut self, shortcuts: &Shortcuts, press: Press, context: &Context) -> Outcome {
        let mut chord = press.chord;
        chord.key = chord.key.unshifted();
        if self.waiting.is_empty() && (chord.key == Key::Other || press.writes && chord.ctrl && chord.alt) {
            return Outcome::Pass;
        }
        self.waiting.push(chord);
        let found = shortcuts.first(&self.waiting, context);
        if let Some(rule) = found.filter(|rule| rule.keys.chords().len() > self.waiting.len()) {
            debug_assert!(rule.keys.starts_with(&self.waiting));
            return Outcome::Waiting(self.pressed());
        }
        let first = self.waiting.len() == 1;
        let pressed = self.pressed();
        self.waiting.clear();
        match found.and_then(|rule| Some((rule.command?, rule.args.clone()))) {
            Some((command, args)) => Outcome::Run { command, args },
            None if first => Outcome::Pass,
            None => Outcome::Unknown(pressed),
        }
    }

    /// The keyboard went to another window or place: a started shortcut ends.
    pub fn forget(&mut self) {
        self.waiting.clear();
    }

    fn pressed(&self) -> String {
        Keys::new(self.waiting.clone()).map(|keys| keys.to_string()).unwrap_or_default()
    }
}
