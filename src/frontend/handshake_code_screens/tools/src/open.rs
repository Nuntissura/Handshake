//! Opening a file by typing part of its name. Some first letters look for something else: [`PREFIXES`].

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use handshake_code_documents::OpenFiles;
use handshake_code_editor_folder_search::{split_place, Names, Scope, ALWAYS_HIDDEN};
use handshake_page_view::{Act, Actor, Block, Button, Field, List, Look, Page, Row, Wish, Words};
use handshake_shell_part::shortcuts::{Command, COMMANDS};
use handshake_shell_part::{OpenTarget, PartWaker};
use serde_json::Value;

use crate::wake::Wake;

pub const PART: &str = "open-file";
const NAME: &str = "open-file.name";
const FILES: &str = "open-file.files";
const STATUS: &str = "open-file.status";
/// More than a person looks at.
const MOST: usize = 200;
const BEHIND: &str = "open-file.behind-";

/// What can be typed first, and what it does.
const PREFIXES: &[(&str, &str, Looks)] = &[
    (">", "Commands", Looks::Elsewhere("open_command_palette")),
    ("@", "Symbols in the file", Looks::Elsewhere("go_to_symbol_in_file")),
    ("#", "Symbols in the folder", Looks::Elsewhere("go_to_symbol_in_workspace")),
    (":", "A line of the file", Looks::Elsewhere("go_to_line")),
    ("%", "Text in files", Looks::Elsewhere("quick_search")),
    ("edt ", "Open files", Looks::OpenFiles),
    ("view ", "Parts of the window", Looks::Commands(VIEWS)),
    ("term ", "Terminals", Looks::Commands(TERMINAL)),
    ("debug ", "Running and debugging", Looks::Commands(DEBUG)),
];

const VIEWS: &[&str] = &[
    "show_explorer",
    "show_outline",
    "show_search",
    "show_note_search",
    "show_todos",
    "show_source_control",
    "show_debug",
    "show_problems",
    "show_output",
    "show_messages",
    "show_remarks",
];
const TERMINAL: &[&str] =
    &["new_terminal", "new_terminal_with_profile", "toggle_terminal", "split_terminal", "rename_terminal", "close_terminal"];
const DEBUG: &[&str] = &["start_debugging", "run_without_debugging", "restart_debugging", "stop_debugging"];

#[derive(Clone, Copy)]
enum Looks {
    /// Another part asks further.
    Elsewhere(&'static str),
    Commands(&'static [&'static str]),
    OpenFiles,
}

/// What a row stands for.
#[derive(Clone)]
enum Choice {
    File(PathBuf),
    Command(&'static str),
    Prefix(&'static str),
}

struct Reading {
    stop: Arc<AtomicBool>,
    done: mpsc::Receiver<Result<(PathBuf, Names), String>>,
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub struct OpenFile {
    files: OpenFiles,
    wake: Wake,
    typed: String,
    names: Vec<(PathBuf, Names)>,
    reading: Option<Reading>,
    error: Option<String>,
    choices: Vec<Choice>,
    rows: Rc<Vec<Row>>,
    selected: usize,
    wishes: Vec<Wish>,
}

/// Part of a path from the byte `from`, with the typed letters marked.
fn marked(words: &mut Vec<Words>, part: &str, from: usize, marks: &[usize], plain: Look) {
    let first = words.len();
    for (at, letter) in part.char_indices() {
        let look = if marks.binary_search(&(from + at)).is_ok() { Look::Found } else { plain };
        match words[first..].last_mut().filter(|last| last.look == look) {
            Some(last) => last.text.push(letter),
            None => words.push(Words::new(letter, look)),
        }
    }
}

/// The name of the file first, then where it is.
fn row(name: &str, marks: &[usize], folder: &str) -> Row {
    let file = name.rfind('/').map_or(0, |at| at + 1);
    let mut words = Vec::new();
    marked(&mut words, &name[file..], file, marks, Look::Normal);
    words.push(Words::new("   ", Look::Quiet));
    marked(&mut words, name[..file].trim_end_matches('/'), 0, marks, Look::Quiet);
    if !folder.is_empty() {
        words.push(Words::new(format!("  {folder}"), Look::Small));
    }
    Row { words, ..Row::default() }
}

fn last_name(path: &Path) -> String {
    path.file_name().map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// Every typed word is in it, in capitals or not.
fn has_words(text: &str, typed: &str) -> bool {
    let text = text.to_lowercase();
    typed.to_lowercase().split_whitespace().all(|word| text.contains(word))
}

/// A file that can also be opened without going to it.
fn file_row(mut row: Row, number: usize, path: &Path) -> Row {
    row.button = Some(Button {
        id: format!("{BEHIND}{number}"),
        label: "Open behind".to_owned(),
        name: format!("Open {} without going to it", last_name(path)),
        ask: None,
        disabled: None,
        on: None,
    });
    row
}

impl OpenFile {
    pub fn new(files: OpenFiles) -> Self {
        Self {
            files,
            wake: Wake::default(),
            typed: String::new(),
            names: Vec::new(),
            reading: None,
            error: None,
            choices: Vec::new(),
            rows: Rc::default(),
            selected: 0,
            wishes: Vec::new(),
        }
    }

    /// Reads the names of the files again. The earlier ones serve until then.
    fn read(&mut self) {
        let folders = self.files.folders();
        self.names.retain(|(folder, _)| folders.contains(folder));
        let (stop, wake) = (Arc::new(AtomicBool::new(false)), self.wake.clone());
        let (send, done) = mpsc::channel();
        let asked_to_stop = Arc::clone(&stop);
        let started = std::thread::Builder::new().name("file-names".to_owned()).spawn(move || {
            for root in folders {
                let hidden = ALWAYS_HIDDEN.iter().map(|hidden| (*hidden).to_owned()).collect();
                let scope = Scope { root: root.clone(), hidden, ..Scope::default() };
                let names = Names::read(&scope, &asked_to_stop).map(|names| (root, names));
                if asked_to_stop.load(Ordering::Relaxed) || send.send(names).is_err() {
                    return;
                }
                wake.wake();
            }
            drop(send);
            wake.wake();
        });
        match started {
            Ok(_) => self.reading = Some(Reading { stop, done }),
            Err(error) => self.error = Some(format!("The names of the files cannot be read: {error}")),
        }
    }

    /// The rows for what was typed, and what each stands for.
    fn found(&self) -> Vec<(Row, Choice)> {
        if let Some(typed) = self.typed.strip_prefix('?') {
            let fits = |(prefix, does, _): &&(&'static str, &str, Looks)| has_words(&format!("{prefix} {does}"), typed);
            let row = |(prefix, does, _): &(&'static str, &str, Looks)| {
                let words = vec![Words::new(*prefix, Look::Normal), Words::new(format!("   {does}"), Look::Quiet)];
                (Row { words, ..Row::default() }, Choice::Prefix(prefix))
            };
            return PREFIXES.iter().filter(fits).map(row).collect();
        }
        for (prefix, _, looks) in PREFIXES {
            let Some(typed) = self.typed.strip_prefix(prefix) else { continue };
            match looks {
                Looks::Elsewhere(_) => return Vec::new(),
                Looks::Commands(names) => {
                    let commands = names.iter().filter_map(|name| COMMANDS.iter().find(|command| command.name == *name));
                    let fitting = commands.filter(|command| has_words(command.title, typed));
                    let row = |command: &'static Command| {
                        let words = vec![Words::new(command.title, Look::Normal)];
                        (Row { words, ..Row::default() }, Choice::Command(command.name))
                    };
                    return fitting.map(row).collect();
                }
                Looks::OpenFiles => {
                    let open = self.files.files().into_iter().filter_map(|file| file.path);
                    let named = open.map(|path| (path.to_string_lossy().replace('\\', "/"), path));
                    let fitting = named.filter(|(name, _)| has_words(name, typed));
                    return fitting.map(|(name, path)| (row(&name, &[], ""), Choice::File(path))).collect();
                }
            }
        }
        let (name, _) = split_place(&self.typed);
        let mut all = Vec::new();
        if name.is_empty() {
            for path in self.files.recent_files().into_iter().take(MOST) {
                all.push((row(&path.to_string_lossy().replace('\\', "/"), &[], ""), path));
            }
        } else {
            let most = MOST / self.names.len().max(1);
            for (folder, names) in &self.names {
                let shown = if self.names.len() > 1 { last_name(folder) } else { String::new() };
                let found = names.find(name, most).into_iter();
                all.extend(found.map(|found| (row(&found.name, &found.marks, &shown), folder.join(found.name))));
            }
        }
        let with_button = |(at, (row, path)): (usize, (Row, PathBuf))| (file_row(row, at, &path), Choice::File(path));
        all.into_iter().enumerate().map(with_button).collect()
    }

    fn find(&mut self) {
        let (rows, choices) = self.found().into_iter().unzip();
        self.rows = Rc::new(rows);
        self.choices = choices;
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }

    fn take_typed(&mut self, text: String) {
        self.typed = text;
        self.selected = 0;
        let elsewhere = PREFIXES.iter().find_map(|(prefix, _, looks)| match looks {
            Looks::Elsewhere(command) if self.typed.starts_with(prefix) => Some(*command),
            _ => None,
        });
        if let Some(command) = elsewhere {
            self.typed.clear();
            self.wishes.extend([Wish::Hide, Wish::Run(command)]);
        }
        self.find();
    }

    fn open(&mut self, row: usize) {
        let Some(choice) = self.choices.get(row).cloned() else { return };
        let wish = match choice {
            Choice::Prefix(prefix) => {
                self.take_typed(prefix.to_owned());
                self.wishes.push(Wish::Focus(NAME.to_owned()));
                return;
            }
            Choice::Command(command) => Wish::Run(command),
            Choice::File(path) => {
                let number = |number: usize| u32::try_from(number).ok();
                let place = split_place(&self.typed).1;
                let (line, column) = place.map_or((None, None), |(line, column)| (number(line), number(column)));
                Wish::Open(OpenTarget::File { path, line, column })
            }
        };
        let is_file = matches!(wish, Wish::Open(_));
        // A command finds the part where the person was before this one.
        self.wishes.extend(if is_file { [wish, Wish::Hide] } else { [Wish::Hide, wish] });
        self.take_typed(String::new());
    }

    /// Opens the file of this row and stays here, to open more.
    fn open_behind(&self, row: usize) {
        if let Some(Choice::File(path)) = self.choices.get(row) {
            self.files.read_in(path);
        }
    }
}

impl Page for OpenFile {
    fn started(&mut self, waker: PartWaker) {
        self.wake.set(waker);
        self.find();
    }

    fn blocks(&self) -> Vec<Block> {
        let status = match &self.error {
            Some(error) => Words::new(error.clone(), Look::Bad),
            None if !self.rows.is_empty() => Words::new("", Look::Quiet),
            None if self.reading.is_some() => Words::new("Reading the names of the files.", Look::Busy),
            None if self.typed.is_empty() => Words::new("Type part of a name.", Look::Quiet),
            None => Words::new("Nothing with this name.", Look::Quiet),
        };
        let rows = Rc::clone(&self.rows);
        vec![
            Block::Field(Field {
                id: NAME.to_owned(),
                name: "Name of the file".to_owned(),
                value: self.typed.clone(),
                hint: "Part of the name, :12 for a line, or ? for more".to_owned(),
                error: None,
            }),
            Block::Message { id: STATUS.to_owned(), words: status },
            Block::List(List {
                id: FILES.to_owned(),
                name: if self.typed.is_empty() { "Files that were open last" } else { "Files" }.to_owned(),
                rows: rows.len(),
                selected: (!rows.is_empty()).then_some(self.selected),
                shown: 0,
                field: Some(NAME.to_owned()),
                row: Rc::new(move |row| rows.get(row).cloned().unwrap_or_default()),
            }),
        ]
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) if id == NAME => {
                if self.typed.is_empty() && !text.is_empty() {
                    self.error = None;
                    self.read();
                }
                self.take_typed(text);
            }
            Act::Move(id, row) if id == FILES => self.selected = row,
            Act::Pick(id, row) if id == FILES => self.open(row),
            Act::Press(id) => {
                if let Some(row) = id.strip_prefix(BEHIND).and_then(|row| row.parse().ok()) {
                    self.open_behind(row);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn runs(&self) -> &[&'static str] {
        &["quick_open"]
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        let is_own = command.name == "quick_open";
        if is_own {
            self.take_typed(String::new());
            self.wishes.extend([Wish::Show(PART), Wish::Focus(NAME.to_owned())]);
        }
        is_own
    }

    fn update(&mut self) {
        let Some(reading) = self.reading.take() else { return };
        let mut changed = false;
        loop {
            match reading.done.try_recv() {
                Ok(Ok((folder, names))) => {
                    self.names.retain(|(other, _)| *other != folder);
                    self.names.push((folder, names));
                }
                Ok(Err(error)) => self.error = Some(error),
                Err(mpsc::TryRecvError::Empty) => {
                    self.reading = Some(reading);
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    changed = true;
                    break;
                }
            }
            changed = true;
        }
        if changed {
            self.find();
        }
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
