//! The list of all commands. It is shown above the window.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use handshake_app_state_settings_host::Shared;
use handshake_code_editor_files::{atomic_save, read_text_file};
use handshake_command_list::{entries, Choices, Entry, Group, Recent};
use handshake_page_view::{Act, Actor, Block, Button, Command, Field, List, Look, Page, Row, Wish, Words};
use handshake_shortcuts::{Context, Shortcuts};
use serde_json::{json, Value};

use crate::{setting, COMMANDS};

const TYPED: &str = "commands.search";
const LIST: &str = "commands.list";
const PIN: &str = "commands.pin.";
const SHOWN: usize = 14;

pub struct CommandsPage {
    settings: Shared,
    shortcuts: Rc<RefCell<Shortcuts>>,
    /// Where the person worked before the list opened. The window writes it.
    place: Rc<RefCell<Context>>,
    recent: Recent,
    /// Where the names of the recently used commands are kept.
    file: Option<PathBuf>,
    typed: String,
    selected: usize,
    entries: Rc<Vec<Entry>>,
    /// What `entries` were made from.
    made_from: Option<(Context, Choices, String)>,
    wishes: Vec<Wish>,
}

impl CommandsPage {
    /// `file` keeps the recently used commands of this person; without it they are forgotten when the app ends.
    pub fn new(
        settings: Shared,
        shortcuts: Rc<RefCell<Shortcuts>>,
        place: Rc<RefCell<Context>>,
        file: Option<PathBuf>,
    ) -> Self {
        // The first time there is no such file.
        let kept = file.as_deref().and_then(|file| read_text_file(file).ok());
        let recent = kept.map(|kept| Recent::read(&kept.text)).unwrap_or_default();
        Self {
            settings,
            shortcuts,
            place,
            recent,
            file,
            typed: String::new(),
            selected: 0,
            entries: Rc::default(),
            made_from: None,
            wishes: Vec::new(),
        }
    }

    fn run(&mut self, number: usize, actor: Actor) -> Result<(), String> {
        let Some(command) = self.entries.get(number).map(|entry| entry.command.name) else { return Ok(()) };
        let choices = self.settings.borrow().options().commands.clone();
        self.wishes.extend([Wish::Hide, Wish::Run(command)]);
        if actor == Actor::Person {
            self.recent.ran(command, choices.history);
        }
        if !choices.keep_typed {
            self.typed.clear();
        }
        (self.selected, self.made_from) = (0, None);
        match &self.file {
            Some(file) if actor == Actor::Person => atomic_save(file, self.recent.text().as_bytes(), None)
                .map_err(|why| format!("The list of recently used commands was not kept: {why}")),
            _ => Ok(()),
        }
    }

    fn pin(&mut self, name: &str, actor: Actor) -> Result<(), String> {
        let mut pinned = self.settings.borrow().options().commands.pinned.clone();
        match pinned.iter().position(|known| known == name) {
            Some(at) => drop(pinned.remove(at)),
            None => pinned.push(name.to_owned()),
        }
        setting::set(&self.settings, "handshake.commandPalette.pinned", json!(pinned), actor)
    }
}

fn row(entry: &Entry) -> Row {
    let title = entry.command.title;
    let mut words = Vec::new();
    let mut at = 0;
    for found in &entry.found {
        words.push(Words::new(&title[at..found.start], Look::Normal));
        words.push(Words::new(&title[found.clone()], Look::Found));
        at = found.end;
    }
    words.push(Words::new(&title[at..], Look::Normal));
    words.retain(|part| !part.text.is_empty());
    if let Some(keys) = &entry.keys {
        words.push(Words::new(format!("   {keys}"), Look::Code));
    }
    if entry.group == Group::Recent {
        words.push(Words::new("   recently used", Look::Quiet));
    }
    let (label, name) = match entry.group {
        Group::Pinned => ("Unpin", format!("Unpin {title}")),
        _ => ("Pin", format!("Keep {title} at the top")),
    };
    let id = format!("{PIN}{}", entry.command.name.replace('_', "-"));
    let button = Button { id, label: label.to_owned(), name, ask: None, disabled: None, on: Some(entry.group == Group::Pinned) };
    Row { words, button: Some(button), ..Row::default() }
}

impl Page for CommandsPage {
    fn blocks(&self) -> Vec<Block> {
        let entries = Rc::clone(&self.entries);
        vec![
            Block::Field(Field {
                id: TYPED.to_owned(),
                name: "Search a command".to_owned(),
                value: self.typed.clone(),
                hint: "Search a command".to_owned(),
                error: self.entries.is_empty().then(|| "No command has these words.".to_owned()),
            }),
            Block::List(List {
                id: LIST.to_owned(),
                name: "Commands".to_owned(),
                rows: entries.len(),
                selected: (!entries.is_empty()).then_some(self.selected),
                shown: SHOWN,
                field: Some(TYPED.to_owned()),
                row: Rc::new(move |number| entries.get(number).map(row).unwrap_or_default()),
            }),
        ]
    }

    fn act(&mut self, act: Act, actor: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) if id == TYPED => (self.typed, self.selected) = (text, 0),
            Act::Move(id, number) if id == LIST => self.selected = number,
            Act::Pick(id, number) if id == LIST => return self.run(number, actor),
            Act::Press(id) => {
                if let Some(name) = id.strip_prefix(PIN) {
                    return self.pin(&name.replace('-', "_"), actor);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn update(&mut self) {
        let wanted =
            (self.place.borrow().clone(), self.settings.borrow().options().commands.clone(), self.typed.clone());
        if self.made_from.as_ref() == Some(&wanted) {
            return;
        }
        let (context, choices, typed) = &wanted;
        self.entries = Rc::new(entries(&self.shortcuts.borrow(), context, typed, choices, &self.recent));
        self.selected = self.selected.min(self.entries.len().saturating_sub(1));
        self.made_from = Some(wanted);
    }

    fn runs(&self) -> &[&'static str] {
        &["open_command_palette"]
    }

    fn run(&mut self, _command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        self.wishes.push(Wish::Show(COMMANDS));
        true
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
