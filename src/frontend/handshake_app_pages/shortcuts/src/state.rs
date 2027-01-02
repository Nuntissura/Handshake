use std::cell::RefCell;
use std::rc::Rc;

use handshake_shortcuts::{Chord, Keys, Recorded, Recording, Row, Shortcuts, Source, When};

/// Stores the text of the person's shortcuts.
pub type Save = Box<dyn FnMut(&str) -> Result<(), String>>;

/// What the keys go to while a person presses them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum For {
    /// Find the commands on these keys.
    Search,
    /// Keys in place of those of the open line.
    Change,
    /// One more shortcut for the command of the open line.
    Add,
}

pub(crate) struct Pressing {
    what: For,
    recording: Recording,
    pub keys: Option<Keys>,
}

/// The line a person works on.
pub(crate) struct Open {
    pub row: Row,
    /// The condition as it is typed.
    pub when: String,
}

impl Open {
    /// What is wrong with the typed condition.
    pub fn problem(&self) -> Option<String> {
        When::parse(&self.when).err()
    }
}

/// The list of shortcuts and what a person does in it.
pub(crate) struct State {
    shortcuts: Rc<RefCell<Shortcuts>>,
    save: Save,
    /// Whether the start keys of a changed command are shown too.
    pub shows_start: Box<dyn Fn() -> bool>,
    /// Every command with its start keys.
    starts: Vec<Row>,
    /// The person's text, and how many lines there were in all, when the lines were found.
    seen: (String, usize),
    pub search: String,
    pub rows: Vec<Row>,
    pub open: Option<Open>,
    pub pressing: Option<Pressing>,
}

impl State {
    pub fn new(shortcuts: Rc<RefCell<Shortcuts>>, save: Save) -> Self {
        let mut state = Self {
            shortcuts,
            save,
            shows_start: Box::new(|| false),
            starts: Vec::new(),
            seen: Default::default(),
            search: String::new(),
            rows: Vec::new(),
            open: None,
            pressing: None,
        };
        state.find();
        state
    }

    /// Looks again: the person typed another search, or the shortcuts changed.
    pub fn find(&mut self) {
        let shortcuts = self.shortcuts.borrow();
        self.rows = shortcuts.search(&self.search);
        self.seen = (shortcuts.text().to_owned(), shortcuts.rows().len());
        let mut at_start = shortcuts.clone();
        at_start.read("");
        self.starts = at_start.rows();
    }

    /// Follows shortcuts that were changed elsewhere, as by signing in, and commands that came with another part.
    pub fn look_again(&mut self) {
        let is_same = {
            let shortcuts = self.shortcuts.borrow();
            shortcuts.text() == self.seen.0 && shortcuts.rows().len() == self.seen.1
        };
        if !is_same {
            self.close();
            self.find();
        }
    }

    pub fn search(&mut self, text: String) {
        (self.search, self.open, self.pressing) = (text, None, None);
        self.find();
    }

    pub fn open(&mut self, row: Row) {
        self.pressing = None;
        self.open = Some(Open { when: row.when.to_string(), row });
    }

    pub fn close(&mut self) {
        (self.open, self.pressing) = (None, None);
    }

    pub fn press_to_search(&mut self) {
        self.open = None;
        self.press_for(For::Search);
    }

    pub fn press_to_change(&mut self) {
        self.press_for(For::Change);
    }

    pub fn press_to_add(&mut self) {
        self.press_for(For::Add);
    }

    fn press_for(&mut self, what: For) {
        self.pressing = Some(Pressing { what, recording: Recording::default(), keys: None });
    }

    /// A key while [`State::pressing`] runs.
    pub fn key(&mut self, chord: Chord) -> Result<(), String> {
        let Some(pressing) = &mut self.pressing else { return Ok(()) };
        match pressing.recording.press(chord) {
            Recorded::Keys(keys) => pressing.keys = Some(keys),
            Recorded::Nothing => {}
            Recorded::Cancelled => self.pressing = None,
            Recorded::Taken(keys) => return self.take(&keys),
        }
        Ok(())
    }

    /// The pressed keys are right. The same as Enter.
    pub fn take_pressed(&mut self) -> Result<(), String> {
        match self.pressing.as_ref().and_then(|pressing| pressing.keys.clone()) {
            Some(keys) => self.take(&keys),
            None => Err("Press the keys first.".to_owned()),
        }
    }

    fn take(&mut self, keys: &Keys) -> Result<(), String> {
        let Some(Pressing { what, .. }) = self.pressing.take() else { return Ok(()) };
        if what == For::Search {
            self.search(format!("\"{}\"", keys));
            return Ok(());
        }
        let Some(Open { row, when }) = &self.open else { return Ok(()) };
        let (row, when) = (row.clone(), When::parse(when)?);
        let instead = (what == For::Change).then_some(&row);
        self.set(&row, instead, keys, &when)
    }

    /// The typed condition counts from now on.
    pub fn take_condition(&mut self) -> Result<(), String> {
        let Some(Open { row, when }) = &self.open else { return Ok(()) };
        let (row, when) = (row.clone(), When::parse(when)?);
        let Some(keys) = &row.keys else { return Err("Choose the keys first.".to_owned()) };
        self.set(&row, Some(&row), keys, &when)
    }

    fn set(&mut self, row: &Row, instead: Option<&Row>, keys: &Keys, when: &When) -> Result<(), String> {
        self.change(|shortcuts| shortcuts.set(row.command.name, instead, keys, when, false))
    }

    pub fn remove(&mut self) -> Result<(), String> {
        let Some(row) = self.open.as_ref().map(|open| open.row.clone()) else { return Ok(()) };
        self.change(|shortcuts| shortcuts.remove(&row, false))
    }

    pub fn reset(&mut self) -> Result<(), String> {
        let Some(name) = self.open.as_ref().map(|open| open.row.command.name) else { return Ok(()) };
        self.change(|shortcuts| shortcuts.reset(name, false))
    }

    fn change(
        &mut self,
        what: impl FnOnce(&mut Shortcuts) -> Result<(), handshake_shortcuts::Refused>,
    ) -> Result<(), String> {
        what(&mut self.shortcuts.borrow_mut()).map_err(|refused| refused.to_string())?;
        self.close();
        self.find();
        let text = self.shortcuts.borrow().text().to_owned();
        (self.save)(&text)
    }

    /// Whether the command of this line has other keys than at the start.
    pub fn changed(&self, row: &Row) -> bool {
        let shortcuts = self.shortcuts.borrow();
        let mut as_at_start = shortcuts.clone();
        as_at_start.reset(row.command.name, false).is_ok() && as_at_start.text() != shortcuts.text()
    }

    /// The start keys of the command of this line, when the person chose others and wants to see them.
    pub fn start_keys(&self, row: &Row) -> Option<String> {
        if !(self.shows_start)() || !self.changed(row) {
            return None;
        }
        let of_command = self.starts.iter().filter(|start| start.command == row.command);
        let keys: Vec<String> = of_command.filter_map(|start| start.keys.as_ref()).map(ToString::to_string).collect();
        Some(if keys.is_empty() { "no keys".to_owned() } else { keys.join(", ") })
    }

    /// The commands that the pressed keys belong to already, where the open line works.
    pub fn in_the_way(&self) -> Vec<Row> {
        let pressed = self.pressing.as_ref().filter(|pressing| pressing.what != For::Search);
        let Some((keys, open)) = pressed.and_then(|pressing| pressing.keys.as_ref()).zip(self.open.as_ref()) else {
            return Vec::new();
        };
        let when = When::parse(&open.when).unwrap_or_default();
        self.shortcuts.borrow().others_on(keys, &when, open.row.command)
    }

    /// The commands that share keys with a line, when the person set one of the two.
    pub fn double_uses(&self) -> Vec<(Row, Row)> {
        self.shortcuts.borrow().double_uses()
    }

    pub fn problems(&self) -> Vec<String> {
        self.shortcuts.borrow().problems().iter().map(|problem| format!("Line {} of your shortcuts: {}", problem.line, problem.text)).collect()
    }
}

pub(crate) fn same(one: &Row, other: &Row) -> bool {
    one.command == other.command && one.keys == other.keys && one.when == other.when && one.source == other.source
}

pub(crate) fn by_person(row: &Row) -> bool {
    row.source == Source::Person
}
