//! The commands in the search bar: all of them, and those for the parts of the window, terminals, tasks and debugging.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use handshake_app_state_settings_host::Shared;
use handshake_code_editor_files::{atomic_save, read_text_file};
use handshake_command_list::{entries, named, Choices, Entry, Group, Recent};
use handshake_search_source::{
    Actor, Button, DeliveryStatus, Found, Goal, Item, Look, Query, ResultCategory, Row, Source, Words,
};
use handshake_shortcuts::{Context, Shortcuts};
use serde_json::json;

use crate::setting;

const COMMANDS: &str = "commands";

/// The lists with only some of the commands, in this order. The app shows those that it runs.
const SOME: &[(&str, &[&str])] = &[
    (
        "views",
        &[
            "show_explorer",
            "show_outline",
            "show_search",
            "show_note_search",
            "show_todos",
            "show_source_control",
            "show_debug",
            "show_extensions",
            "show_problems",
            "show_output",
            "show_messages",
            "show_remarks",
        ],
    ),
    (
        "terminals",
        &[
            "new_terminal",
            "new_terminal_with_profile",
            "toggle_terminal",
            "split_terminal",
            "next_terminal",
            "previous_terminal",
            "rename_terminal",
            "close_terminal",
        ],
    ),
    ("tasks", &["run_task", "run_build_task", "run_test_task", "rerun_last_task", "stop_task"]),
    ("debug", &["start_debugging", "run_without_debugging", "restart_debugging", "stop_debugging"]),
];

pub struct CommandSource {
    settings: Shared,
    shortcuts: Rc<RefCell<Shortcuts>>,
    /// Where the person worked before the search bar opened. The window writes it.
    place: Rc<RefCell<Context>>,
    recent: Recent,
    /// Where the names of the recently used commands of the person are kept who is signed in now.
    kept_in: Rc<dyn Fn() -> Option<PathBuf>>,
    /// Where `recent` came from.
    file: Option<PathBuf>,
    /// What was typed when a command was chosen last.
    typed: String,
    /// What the results were made from.
    made_from: Option<(Context, Choices)>,
}

impl CommandSource {
    /// `kept_in` gives the file with the recently used commands of the person; without it they are forgotten.
    pub fn new(
        settings: Shared,
        shortcuts: Rc<RefCell<Shortcuts>>,
        place: Rc<RefCell<Context>>,
        kept_in: Rc<dyn Fn() -> Option<PathBuf>>,
    ) -> Self {
        let (recent, typed) = (Recent::default(), String::new());
        Self { settings, shortcuts, place, recent, kept_in, file: None, typed, made_from: None }
    }

    /// Takes the list of the person who is signed in now.
    fn follow_person(&mut self) {
        let file = (self.kept_in)();
        if file == self.file {
            return;
        }
        // The first time there is no such file.
        let kept = file.as_deref().and_then(|file| read_text_file(file).ok());
        self.recent = kept.map(|kept| Recent::read(&kept.text)).unwrap_or_default();
        self.file = file;
    }

    fn now(&self) -> (Context, Choices) {
        (self.place.borrow().clone(), self.settings.borrow().options().commands.clone())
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
    let button = Button::new(label, name, Some(entry.group == Group::Pinned));
    Row { words, button: Some(button), ..Row::default() }
}

impl Source for CommandSource {
    fn lists(&self) -> &[&'static str] {
        &[COMMANDS, "views", "terminals", "tasks", "debug"]
    }

    fn plain(&self) -> Option<&'static str> {
        Some(COMMANDS)
    }

    fn commands(&self) -> &[(&'static str, &'static str)] {
        &[("open_command_palette", COMMANDS), ("open_view", "views")]
    }

    fn opened(&mut self, list: &str) -> String {
        let keeps = list == COMMANDS && self.settings.borrow().options().commands.keep_typed;
        if keeps { self.typed.clone() } else { String::new() }
    }

    fn person_left(&mut self) {
        self.typed.clear();
        (self.recent, self.file, self.made_from) = (Recent::default(), None, None);
    }

    fn find(&mut self, query: Query<'_>) -> Found {
        self.follow_person();
        let now = self.now();
        let (context, choices) = &now;
        let mut found = entries(&self.shortcuts.borrow(), context, query.text, choices, &self.recent);
        if let Some((_, names)) = SOME.iter().find(|(list, _)| *list == query.list) {
            found.retain(|entry| names.contains(&entry.command.name));
            if query.text.is_empty() {
                found.sort_by_key(|entry| names.iter().position(|name| *name == entry.command.name));
            }
        }
        if query.settings_only {
            found.retain(|entry| entry.command.name.contains("settings"));
        }
        self.made_from = Some(now);
        Found {
            items: found.iter().map(|entry| Item { key: entry.command.name.to_owned(), row: row(entry) }).collect(),
            category: ResultCategory::Actions,
            status: DeliveryStatus::Complete,
            say: "No command has these words.".to_owned(),
        }
    }

    fn changed(&mut self, _list: &str) -> bool {
        self.made_from.as_ref().is_some_and(|before| *before != self.now())
    }

    fn pick(&mut self, key: &str, query: Query<'_>, by: Actor, goals: &mut Vec<Goal>) -> Result<(), String> {
        let Some(command) = named(key).map(|command| command.name) else { return Ok(()) };
        goals.push(Goal::Command(command));
        if by != Actor::Person {
            return Ok(());
        }
        if query.list == COMMANDS {
            self.typed = query.text.to_owned();
        }
        self.follow_person();
        let history = self.settings.borrow().options().commands.history;
        self.recent.ran(command, history);
        self.file.as_ref().map_or(Ok(()), |file| {
            atomic_save(file, self.recent.text().as_bytes(), None)
                .map(drop)
                .map_err(|why| format!("The list of recently used commands was not kept: {why}"))
        })
    }

    /// Pins a command, or takes its pin away.
    fn press(&mut self, key: &str, by: Actor) -> Result<(), String> {
        let mut pinned = self.settings.borrow().options().commands.pinned.clone();
        match pinned.iter().position(|known| known == key) {
            Some(at) => drop(pinned.remove(at)),
            None => pinned.push(key.to_owned()),
        }
        setting::set(&self.settings, "handshake.commandPalette.pinned", json!(pinned), by)
    }
}
