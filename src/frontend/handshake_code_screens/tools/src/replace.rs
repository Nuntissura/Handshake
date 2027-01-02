//! Search and replace in all files of a folder.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use handshake_code_editor_folder_search::{
    Edit, FileFound, FolderSearch, LeftAlone, Outcome, OutcomeKind, Place, Query, Replacement, Scope, Unsaved,
    ALWAYS_HIDDEN, HIDDEN_FROM_SEARCH,
};
use handshake_page_view::{Act, Actor, Ask, Block, Button, Choice, Field, List, Look, Page, Row, Wish, Words};
use handshake_shell_part::{OpenTarget, PartWaker};

use crate::wake::Wake;
use crate::Folders;

pub const PART: &str = "replace-in-files";
const FIND: &str = "replace-in-files.find";
const WITH: &str = "replace-in-files.with";
const INCLUDE: &str = "replace-in-files.include";
const EXCLUDE: &str = "replace-in-files.exclude";
const FOLDER: &str = "replace-in-files.folder";
const CASE: &str = "replace-in-files.case";
const WORD: &str = "replace-in-files.word";
const REGEX: &str = "replace-in-files.regex";
const KEEP_CASE: &str = "replace-in-files.keep-case";
const HIDDEN: &str = "replace-in-files.hidden";
const REPLACES: &str = "replace-in-files.replaces";
const SEARCH: &str = "replace-in-files.search";
const STOP: &str = "replace-in-files.stop";
const REPLACE: &str = "replace-in-files.replace";
const UNDO: &str = "replace-in-files.undo";
const STATUS: &str = "replace-in-files.status";
const RESULTS: &str = "replace-in-files.results";
const SKIPPED: &str = "replace-in-files.skipped";

/// The open tabs, for the files that are written.
pub trait Written {
    /// Whether a file has unsaved text in a tab. Asked from another thread, right before the file is written.
    fn unsaved(&self) -> Unsaved;
    /// These files have new content on disk, so their tabs read them again.
    fn written(&mut self, files: &[PathBuf]);
}

pub struct ReplaceInFiles {
    folders: Box<dyn Folders>,
    tabs: Box<dyn Written>,
    wake: Wake,
    search: FolderSearch,
    query: Query,
    replacement: Replacement,
    /// The fields for replacing are shown, and the results say what they become.
    replaces: bool,
    include: String,
    exclude: String,
    also_hidden: bool,
    folder: usize,
    searched: bool,
    /// What the places become was asked for since the last search.
    planned: bool,
    error: Option<String>,
    outcome: Option<Outcome>,
    rows: Rc<Vec<Row>>,
    /// The file and the place of each row; a file has a row of its own.
    places: Vec<(usize, Option<usize>)>,
    wishes: Vec<Wish>,
}

fn many(count: usize, one: &str, more: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { more })
}

/// On one line.
fn flat(text: &str) -> String {
    text.replace("\r\n", "\u{23ce}").replace('\n', "\u{23ce}").replace('\t', "    ")
}

fn place_row(place: &Place, edit: Option<&Edit>, can_change: bool) -> Row {
    let (before, rest) = place.shown.split_at(place.shown_match.start);
    let (matched, after) = rest.split_at(place.shown_match.len());
    let mut words = vec![
        Words::new(format!("{}  ", place.line + 1), Look::Quiet),
        Words::new(flat(before.trim_start()), Look::Code),
        Words::new(flat(matched), if edit.is_some() { Look::Old } else { Look::Found }),
    ];
    if let Some(edit) = edit {
        words.push(Words::new(flat(&edit.new), Look::New));
    }
    words.push(Words::new(flat(after.trim_end()), Look::Code));
    Row { words, tick: can_change.then_some(place.ticked), level: 1, button: None }
}

fn file_row(file: &FileFound, replaces: bool) -> Row {
    let mut words = vec![
        Words::new(file.name.clone(), Look::Strong),
        Words::new(format!("  {}", file.places.len()), Look::Quiet),
    ];
    if replaces && file.is_large() {
        words.push(Words::new("  too large to change", Look::Quiet));
    }
    let can_change = replaces && !file.is_large();
    let tick = can_change.then(|| file.places.iter().any(|place| place.ticked));
    Row { words, tick, level: 0, button: None }
}

fn left_row(left: &LeftAlone) -> Row {
    let why = Words::new(format!("  {}", left.why), Look::Quiet);
    Row { words: vec![Words::new(left.name.clone(), Look::Strong), why], ..Row::default() }
}

fn button(id: &str, label: &str, disabled: Option<&str>) -> Button {
    Button {
        id: id.to_owned(),
        label: label.to_owned(),
        name: label.to_owned(),
        ask: None,
        disabled: disabled.map(str::to_owned),
        on: None,
    }
}

fn toggle(id: &str, label: &str, name: &str, on: bool) -> Button {
    Button { name: name.to_owned(), on: Some(on), ..button(id, label, None) }
}

fn field(id: &str, name: &str, value: &str, hint: &str) -> Block {
    Block::Field(Field {
        id: id.to_owned(),
        name: name.to_owned(),
        value: value.to_owned(),
        hint: hint.to_owned(),
        error: None,
    })
}

fn list(id: &str, name: &str, rows: Rc<Vec<Row>>, shown: usize) -> Block {
    Block::List(List {
        id: id.to_owned(),
        name: name.to_owned(),
        rows: rows.len(),
        selected: None,
        shown,
        field: None,
        row: Rc::new(move |row| rows.get(row).cloned().unwrap_or_default()),
    })
}

fn folder_name(folder: &Path) -> String {
    folder.file_name().map_or_else(|| folder.display().to_string(), |name| name.to_string_lossy().into_owned())
}

impl ReplaceInFiles {
    pub fn new(folders: Box<dyn Folders>, tabs: Box<dyn Written>) -> Self {
        let wake = Wake::default();
        let waker = wake.clone();
        Self {
            folders,
            tabs,
            wake,
            search: FolderSearch::new(Arc::new(move || waker.wake())),
            query: Query::default(),
            replacement: Replacement::default(),
            replaces: false,
            include: String::new(),
            exclude: String::new(),
            also_hidden: false,
            folder: 0,
            searched: false,
            planned: false,
            error: None,
            outcome: None,
            rows: Rc::default(),
            places: Vec::new(),
            wishes: Vec::new(),
        }
    }

    fn start(&mut self) -> Result<(), String> {
        if self.query.text.is_empty() {
            self.search.clear();
            self.searched = false;
        } else {
            let folders = self.folders.now();
            let root = folders.get(self.folder).or(folders.first()).cloned().ok_or("Open a folder first.")?;
            let scope = Scope {
                root,
                include: self.include.clone(),
                exclude: self.exclude.clone(),
                hidden: ALWAYS_HIDDEN.iter().chain(HIDDEN_FROM_SEARCH).map(|hidden| (*hidden).to_owned()).collect(),
                also_hidden: self.also_hidden,
                ..Scope::default()
            };
            self.search.search(&scope, &self.query)?;
            self.searched = true;
        }
        self.planned = false;
        self.outcome = None;
        self.error = None;
        self.list();
        Ok(())
    }

    /// A changed choice counts at once when there are results.
    fn again(&mut self) -> Result<(), String> {
        if self.searched { self.start() } else { Ok(()) }
    }

    /// Works out what the places become, so that the person sees it before anything is written. While the search still
    /// runs, this follows at its end.
    fn plan(&mut self) {
        if self.replaces && self.searched {
            self.planned = !self.search.busy() || self.planned;
            self.search.plan(self.replacement.clone());
        }
        self.list();
    }

    fn list(&mut self) {
        let changes = if self.replaces { self.search.changes().unwrap_or_default() } else { &[] };
        let changes: HashMap<&Path, &[Edit]> =
            changes.iter().map(|change| (change.path.as_path(), &change.edits[..])).collect();
        let (mut rows, mut places) = (Vec::new(), Vec::new());
        for (number, file) in self.search.found().iter().enumerate() {
            rows.push(file_row(file, self.replaces));
            places.push((number, None));
            // Both are in the order of the text.
            let mut edits = changes.get(file.path.as_path()).copied().unwrap_or_default().iter().peekable();
            for (index, place) in file.places.iter().enumerate() {
                let edit = edits.next_if(|edit| edit.place.range == place.range);
                rows.push(place_row(place, edit, self.replaces && !file.is_large()));
                places.push((number, Some(index)));
            }
        }
        self.rows = Rc::new(rows);
        self.places = places;
    }

    fn open(&mut self, row: usize) {
        let Some(&(file, place)) = self.places.get(row) else { return };
        let Some(file) = self.search.found().get(file) else { return };
        let place = file.places.get(place.unwrap_or(0));
        let line = place.and_then(|place| u32::try_from(place.line + 1).ok());
        let column = place.and_then(|place| {
            // Of a long line the start is not there, and then only its bytes are known.
            let before = place.shown.get(..place.shown_match.start).filter(|before| before.len() == place.column);
            u32::try_from(before.map_or(place.column, |before| before.chars().count()) + 1).ok()
        });
        self.wishes.push(Wish::Open(OpenTarget::File { path: file.path.clone(), line, column }));
    }

    fn outcome_text(outcome: &Outcome) -> Words {
        let files = many(outcome.files.len(), "file", "files");
        let mut text = match outcome.kind {
            OutcomeKind::Replaced => format!("Replaced {} in {files}.", many(outcome.places, "place", "places")),
            OutcomeKind::PutBack => format!("{files} put back as before."),
        };
        if !outcome.left.is_empty() {
            text += &format!(" Left as they are: {}.", many(outcome.left.len(), "file", "files"));
        }
        if outcome.unfinished {
            text += " It was stopped before all files were done.";
        }
        let all = outcome.left.is_empty() && !outcome.unfinished;
        Words::new(text, if all { Look::Good } else { Look::Strong })
    }

    fn status(&self) -> Words {
        if let Some(error) = &self.error {
            return Words::new(error.clone(), Look::Bad);
        }
        if let Some(outcome) = &self.outcome {
            return Self::outcome_text(outcome);
        }
        if !self.searched {
            return Words::new(if self.search.busy() { "Writing the files." } else { "" }, Look::Busy);
        }
        let found = self.search.found();
        let places = found.iter().map(|file| file.places.len()).sum();
        let mut text = if places > 0 {
            format!("{} in {}.", many(places, "place", "places"), many(found.len(), "file", "files"))
        } else if self.search.busy() {
            format!("Searching: {} looked at.", many(self.search.looked(), "file", "files"))
        } else {
            "Nothing found.".to_owned()
        };
        if self.search.unfinished() {
            text += " There are more, which are not shown and not replaced.";
        }
        Words::new(text, Look::Quiet)
    }

    /// Files that were or will be left alone, with the reason.
    fn skipped(&self) -> Vec<Row> {
        match &self.outcome {
            Some(outcome) => outcome.left.iter().map(left_row).collect(),
            None => self.search.unchanged().iter().chain(self.search.passed_by()).map(left_row).collect(),
        }
    }

    fn replace_button(&self) -> Button {
        let changes = self.search.changes().unwrap_or_default();
        let places = changes.iter().map(|change| change.edits.len()).sum();
        let why = match () {
            () if self.search.busy() => Some("The results are not complete yet."),
            () if places == 0 => Some("There is nothing to replace."),
            () => None,
        };
        let question =
            format!("Replace {} in {}?", many(places, "place", "places"), many(changes.len(), "file", "files"));
        Button { ask: Some(Ask::Yes(question)), ..button(REPLACE, "Replace all", why) }
    }

    fn write(&mut self, undo: bool, by: Actor) -> Result<(), String> {
        if by == Actor::Model {
            return Err("Only the person writes in all files at once.".to_owned());
        }
        let unsaved = self.tabs.unsaved();
        let started = if undo { self.search.undo(unsaved) } else { self.search.replace(None, unsaved) };
        if !started {
            return Err("The results are not complete yet. Try again.".to_owned());
        }
        self.outcome = None;
        self.searched = false;
        self.list();
        Ok(())
    }

    fn press(&mut self, id: &str, by: Actor) -> Result<(), String> {
        match id {
            CASE => self.query.case_sensitive = !self.query.case_sensitive,
            WORD => self.query.whole_word = !self.query.whole_word,
            REGEX => self.query.is_regex = !self.query.is_regex,
            KEEP_CASE => {
                self.replacement.keep_case = !self.replacement.keep_case;
                self.plan();
                return Ok(());
            }
            SEARCH => return self.start(),
            REPLACE => return self.write(false, by),
            UNDO => return self.write(true, by),
            STOP => {
                self.search.stop();
                return Ok(());
            }
            _ => return Ok(()),
        }
        self.again()
    }
}

impl Page for ReplaceInFiles {
    fn started(&mut self, waker: PartWaker) {
        self.wake.set(waker);
    }

    fn blocks(&self) -> Vec<Block> {
        let mut blocks = vec![
            field(FIND, "Search for", &self.query.text, "Search for"),
            Block::Buttons(vec![
                toggle(CASE, "Aa", "Capitals count", self.query.case_sensitive),
                toggle(WORD, "ab|", "Whole words", self.query.whole_word),
                toggle(REGEX, ".*", "Regular expression", self.query.is_regex),
            ]),
            Block::Switch { id: REPLACES.to_owned(), name: "Replace".to_owned(), on: self.replaces },
        ];
        if self.replaces {
            let keeps = "Keep the capitals of what is replaced";
            blocks.push(field(WITH, "Replace with", &self.replacement.text, "Replace with (empty: take it away)"));
            blocks.push(Block::Buttons(vec![toggle(KEEP_CASE, "AB", keeps, self.replacement.keep_case)]));
        }
        let folders = self.folders.now();
        if folders.len() > 1 {
            blocks.push(Block::Choice(Choice {
                id: FOLDER.to_owned(),
                name: "Folder".to_owned(),
                options: folders.iter().map(|folder| folder_name(folder)).collect(),
                chosen: self.folder.min(folders.len() - 1),
            }));
        }
        blocks.push(field(INCLUDE, "Only these files", &self.include, "Only in, such as *.rs, src"));
        blocks.push(field(EXCLUDE, "Not these files", &self.exclude, "Not in, such as *.min.js, docs"));
        blocks.push(Block::Switch {
            id: HIDDEN.to_owned(),
            name: "Also files that .gitignore leaves out".to_owned(),
            on: self.also_hidden,
        });
        let mut buttons =
            vec![if self.search.busy() { button(STOP, "Stop", None) } else { button(SEARCH, "Search", None) }];
        if self.replaces {
            buttons.push(self.replace_button());
        }
        if self.search.can_undo() {
            buttons.push(button(UNDO, "Undo the last replacement", None));
        }
        blocks.push(Block::Buttons(buttons));
        blocks.push(Block::Message { id: STATUS.to_owned(), words: self.status() });
        let skipped = self.skipped();
        if !skipped.is_empty() {
            let shown = skipped.len().min(5);
            blocks.push(list(SKIPPED, "Left as they are", Rc::new(skipped), shown));
        }
        if !self.rows.is_empty() {
            blocks.push(list(RESULTS, "Results", Rc::clone(&self.rows), 0));
        }
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) => match id.as_str() {
                FIND => self.query.text = text,
                INCLUDE => self.include = text,
                EXCLUDE => self.exclude = text,
                WITH => {
                    self.replacement.text = text;
                    self.plan();
                }
                _ => {}
            },
            Act::Enter(_) => return self.start(),
            Act::Press(id) => return self.press(&id, by),
            Act::Switch(id, on) if id == REPLACES => {
                self.replaces = on;
                self.plan();
            }
            Act::Switch(id, on) if id == HIDDEN => {
                self.also_hidden = on;
                return self.again();
            }
            Act::Choose(id, number) if id == FOLDER => {
                self.folder = number;
                return self.again();
            }
            Act::Tick(id, row, on) if id == RESULTS => {
                if let Some(&(file, place)) = self.places.get(row) {
                    self.search.tick(file, place, on);
                    self.plan();
                }
            }
            Act::Pick(id, row) if id == RESULTS => self.open(row),
            _ => {}
        }
        Ok(())
    }

    fn update(&mut self) {
        if !self.search.poll() {
            return;
        }
        if let Some(error) = self.search.take_error() {
            self.error = Some(error);
        }
        if let Some(outcome) = self.search.take_outcome() {
            self.tabs.written(&outcome.files);
            self.outcome = Some(outcome);
        }
        if self.search.busy() || self.planned {
            self.list();
        } else {
            self.plan();
        }
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
