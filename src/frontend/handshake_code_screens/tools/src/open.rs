//! Files by a part of their name, the open files, and a line of the file in front, for the search bar.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use handshake_code_documents::OpenFiles;
use handshake_code_editor_folder_search::{split_place, Names, Scope, ALWAYS_HIDDEN};
use handshake_page_view::{Actor, Look, Row, Wish, Words};
use handshake_search_bar::{button, DeliveryStatus, Found, Item, Query, ResultCategory, Source};
use handshake_shell_part::{OpenTarget, PartWaker};

use crate::wake::Wake;

/// More than a person looks at.
const MOST: usize = 200;
const EDITORS: &str = "editors";
const LINE: &str = "line";
const TEXT: &str = "text";

struct Reading {
    stop: Arc<AtomicBool>,
    done: mpsc::Receiver<Result<(PathBuf, Names), String>>,
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub struct FindFiles {
    files: OpenFiles,
    wake: Wake,
    names: Vec<(PathBuf, Names)>,
    reading: Option<Reading>,
    error: Option<String>,
    /// The names were read since the bar opened.
    is_read: bool,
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

/// `12`, `12:5` or `12,5`, counted from 1.
fn place_of(typed: &str) -> Option<(u32, u32)> {
    let typed = typed.trim();
    let (line, column) = typed.split_once([':', ',']).unwrap_or((typed, "1"));
    let number = |text: &str| text.trim().parse::<u32>().ok().map(|number| number.max(1));
    Some((number(line)?, number(column).unwrap_or(1)))
}

/// A file that can also be opened without going to it.
fn file(path: &Path, mut row: Row) -> Item {
    row.button = Some(button("Open behind", format!("Open {} without going to it", last_name(path)), None));
    Item { key: path.to_string_lossy().into_owned(), row }
}

fn shown(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

impl FindFiles {
    pub fn new(files: OpenFiles) -> Self {
        Self { files, wake: Wake::default(), names: Vec::new(), reading: None, error: None, is_read: false }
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

    fn by_name(&mut self, typed: &str) -> Found {
        let (name, _) = split_place(typed);
        let mut items = Vec::new();
        if name.is_empty() {
            for path in self.files.recent_files().into_iter().take(MOST) {
                items.push(file(&path, row(&shown(&path), &[], "")));
            }
        } else {
            if !self.is_read {
                self.is_read = true;
                self.error = None;
                self.read();
            }
            let most = MOST / self.names.len().max(1);
            for (folder, names) in &self.names {
                let inside = if self.names.len() > 1 { last_name(folder) } else { String::new() };
                items.extend(names.find(name, most).into_iter().map(|found| {
                    // With one kind of slashes.
                    let path: PathBuf = folder.join(&found.name).components().collect();
                    file(&path, row(&found.name, &found.marks, &inside))
                }));
            }
        }
        let (status, say) = match &self.error {
            Some(error) => (DeliveryStatus::Failed, error.as_str()),
            None if self.reading.is_some() => (DeliveryStatus::Partial, "Reading the names of the files."),
            None if name.is_empty() => (DeliveryStatus::Complete, "Type part of a name, or ? for more."),
            None => (DeliveryStatus::Complete, "No file has this in its name."),
        };
        Found { items, category: ResultCategory::Files, status, say: say.to_owned() }
    }

    fn open_ones(&self, typed: &str) -> Found {
        let open = self.files.files().into_iter();
        let fitting = open.filter_map(|open| {
            let name = open.path.as_deref().map_or_else(|| open.name.clone(), shown);
            has_words(&name, typed).then(|| Item { key: open.id.number().to_string(), row: row(&name, &[], "") })
        });
        Found {
            items: fitting.collect(),
            category: ResultCategory::Files,
            status: DeliveryStatus::Complete,
            say: "No open file has this in its name.".to_owned(),
        }
    }

    fn a_line(&self, typed: &str) -> Found {
        let text = self.files.front().and_then(|id| self.files.text(id));
        let (items, say) = match (text, place_of(typed)) {
            (None, _) => (Vec::new(), "No text is open.".to_owned()),
            (Some(_), Some((line, column))) => {
                let words = vec![Words::new(format!("Go to line {line}, column {column}"), Look::Normal)];
                (vec![Item { key: format!("{line}:{column}"), row: Row { words, ..Row::default() } }], String::new())
            }
            (Some(text), None) => {
                (Vec::new(), format!("Type a line from 1 to {}, and a column after a colon.", text.text().0.len_lines()))
            }
        };
        Found { items, category: ResultCategory::Actions, status: DeliveryStatus::Complete, say }
    }
}

impl Source for FindFiles {
    fn lists(&self) -> &[&'static str] {
        &["files", EDITORS, LINE, TEXT]
    }

    fn commands(&self) -> &[(&'static str, &'static str)] {
        &[("quick_open", "files"), ("go_to_line", LINE)]
    }

    fn elsewhere(&self, list: &str) -> Option<&'static str> {
        (list == TEXT).then_some("quick_search")
    }

    fn started(&mut self, waker: PartWaker) {
        self.wake.set(waker);
    }

    fn person_left(&mut self) {
        (self.reading, self.error, self.is_read) = (None, None, false);
        self.names.clear();
    }

    fn opened(&mut self, _list: &str) -> String {
        self.is_read = false;
        String::new()
    }

    fn find(&mut self, query: Query<'_>) -> Found {
        match query.list {
            EDITORS => self.open_ones(query.text),
            LINE => self.a_line(query.text),
            _ => self.by_name(query.text),
        }
    }

    fn changed(&mut self, _list: &str) -> bool {
        let Some(reading) = self.reading.take() else { return false };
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
                    return changed;
                }
                Err(mpsc::TryRecvError::Disconnected) => return true,
            }
            changed = true;
        }
    }

    fn pick(&mut self, key: &str, query: Query<'_>, _by: Actor, wishes: &mut Vec<Wish>) -> Result<(), String> {
        match query.list {
            EDITORS => {
                if let Some(open) = self.files.files().into_iter().find(|open| open.id.number().to_string() == key) {
                    self.files.go_to(open.id, None, None);
                }
            }
            LINE => {
                if let (Some(id), Some((line, column))) = (self.files.front(), place_of(key)) {
                    self.files.go_to(id, Some(line), Some(column));
                }
            }
            _ => {
                let number = |number: usize| u32::try_from(number).ok();
                let place = split_place(query.text).1;
                let (line, column) = place.map_or((None, None), |(line, column)| (number(line), number(column)));
                wishes.push(Wish::Open(OpenTarget::File { path: PathBuf::from(key), line, column }));
            }
        }
        Ok(())
    }

    fn goes_beside(&self, list: &str) -> bool {
        list == "files"
    }

    fn pick_beside(&mut self, key: &str, query: Query<'_>, _by: Actor, wishes: &mut Vec<Wish>) -> Result<(), String> {
        let id = self.files.open_beside(Path::new(key));
        if let Some((line, column)) = split_place(query.text).1 {
            let number = |number: usize| u32::try_from(number).ok();
            self.files.go_to(id, number(line), number(column));
        }
        wishes.push(Wish::Show(TEXT));
        Ok(())
    }

    fn press(&mut self, key: &str, _by: Actor) -> Result<(), String> {
        self.files.read_in(Path::new(key));
        Ok(())
    }
}
