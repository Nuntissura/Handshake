//! Opening a file by typing part of its name.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use handshake_code_documents::OpenFiles;
use handshake_code_editor_folder_search::{split_place, Names, Scope, ALWAYS_HIDDEN};
use handshake_page_view::{Act, Actor, Block, Field, List, Look, Page, Row, Wish, Words};
use handshake_shell_part::shortcuts::Command;
use handshake_shell_part::{OpenTarget, PartWaker};
use serde_json::Value;

use crate::wake::Wake;

pub const PART: &str = "open-file";
const NAME: &str = "open-file.name";
const FILES: &str = "open-file.files";
const STATUS: &str = "open-file.status";
/// More than a person looks at.
const MOST: usize = 200;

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
    paths: Vec<PathBuf>,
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

impl OpenFile {
    pub fn new(files: OpenFiles) -> Self {
        Self {
            files,
            wake: Wake::default(),
            typed: String::new(),
            names: Vec::new(),
            reading: None,
            error: None,
            paths: Vec::new(),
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

    fn find(&mut self) {
        let (name, _) = split_place(&self.typed);
        let (mut rows, mut paths) = (Vec::new(), Vec::new());
        if name.is_empty() {
            for path in self.files.recent_files().into_iter().take(MOST) {
                rows.push(row(&path.to_string_lossy().replace('\\', "/"), &[], ""));
                paths.push(path);
            }
        } else {
            let most = MOST / self.names.len().max(1);
            for (folder, names) in &self.names {
                let shown = if self.names.len() > 1 { last_name(folder) } else { String::new() };
                for found in names.find(name, most) {
                    rows.push(row(&found.name, &found.marks, &shown));
                    paths.push(folder.join(found.name));
                }
            }
        }
        self.rows = Rc::new(rows);
        self.paths = paths;
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }

    fn open(&mut self, row: usize) {
        let Some(path) = self.paths.get(row).cloned() else { return };
        let number = |number: usize| u32::try_from(number).ok();
        let place = split_place(&self.typed).1;
        let (line, column) = place.map_or((None, None), |(line, column)| (number(line), number(column)));
        self.wishes.extend([Wish::Open(OpenTarget::File { path, line, column }), Wish::Hide]);
        self.typed.clear();
        self.selected = 0;
        self.find();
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
            None => Words::new("No file has this in its name.", Look::Quiet),
        };
        let rows = Rc::clone(&self.rows);
        vec![
            Block::Field(Field {
                id: NAME.to_owned(),
                name: "Name of the file".to_owned(),
                value: self.typed.clone(),
                hint: "Part of the name, and :12 for a line".to_owned(),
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
                self.typed = text;
                self.selected = 0;
                self.find();
            }
            Act::Move(id, row) if id == FILES => self.selected = row,
            Act::Pick(id, row) if id == FILES => self.open(row),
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
            self.typed.clear();
            self.selected = 0;
            self.find();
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
