//! The search view: search and replace in all files of a folder.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_code_documents::{FileId, OpenFiles};
use handshake_code_editor_folder_search::{
    Edit, FileFound, FolderSearch, LeftAlone, Outcome, OutcomeKind, Place, Query, Replacement, Unsaved,
};
use handshake_code_tools::Wake;
use handshake_page_view::{Act, Actor, Ask, Block, Button, Look, Page, Row, Wish, Words};
use handshake_search_rows::{button, field, list, many, toggle};
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{OpenTarget, PartWaker};
use serde_json::Value;

use crate::common::{folder_choice, place_words, target, Rules};

pub const PART: &str = "search";
const FIND: &str = "search.find";
const WITH: &str = "search.with";
const INCLUDE: &str = "search.include";
const EXCLUDE: &str = "search.exclude";
const FOLDER: &str = "search.folder";
const CASE: &str = "search.case";
const WORD: &str = "search.word";
const REGEX: &str = "search.regex";
const KEEP_CASE: &str = "search.keep-case";
const HIDDEN: &str = "search.hidden";
const REPLACES: &str = "search.replaces";
const SEARCH: &str = "search.search";
const STOP: &str = "search.stop";
const REPLACE: &str = "search.replace";
const UNDO: &str = "search.undo";
const STATUS: &str = "search.status";
const RESULTS: &str = "search.results";
const IN_TAB: &str = "search.in-tab";
const CONTEXT: &str = "search.context";
/// Before the numbers of a file, and of a place in it, in the plan.
const ONE: &str = "search.one.";
const SKIPPED: &str = "search.skipped";

pub struct SearchView {
    files: OpenFiles,
    rules: Rules,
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
    /// The list goes to this row.
    selected: Option<usize>,
    /// How many lines around a place are in the results in a tab, when the person typed a number.
    context: Option<usize>,
    /// The search begins by itself then, after typing.
    due: Option<Instant>,
    /// The results as text, for a new tab that is being made.
    for_tab: Option<(FileId, String, Actor)>,
    /// Who asked for the results in a tab, while they are being written as text.
    tab_for: Option<Actor>,
    error: Option<String>,
    outcome: Option<Outcome>,
    rows: Rc<Vec<Row>>,
    /// The file and the place of each row; a file has a row of its own.
    places: Vec<(usize, Option<usize>)>,
    wishes: Vec<Wish>,
}

fn place_row(place: &Place, edit: Option<&Edit>, can_change: bool, button: Option<Button>, numbered: bool) -> Row {
    let words = place_words(place, edit.map(|edit| edit.new.as_str()), numbered);
    Row { words, tick: can_change.then_some(place.ticked), level: 1, button, ..Row::default() }
}

fn file_row(file: &FileFound, replaces: bool, button: Option<Button>) -> Row {
    let mut words = vec![
        Words::new(file.name.clone(), Look::Strong),
        Words::new(format!("  {}", file.places.len()), Look::Quiet),
    ];
    if replaces && file.is_large() {
        words.push(Words::new("  too large to change", Look::Quiet));
    }
    let can_change = replaces && !file.is_large();
    let tick = can_change.then(|| file.places.iter().any(|place| place.ticked));
    Row { words, tick, button, ..Row::default() }
}

fn left_row(left: &LeftAlone) -> Row {
    let why = Words::new(format!("  {}", left.why), Look::Quiet);
    Row { words: vec![Words::new(left.name.clone(), Look::Strong), why], ..Row::default() }
}

/// The button that replaces only this row.
fn row_button(id: String, name: String) -> Option<Button> {
    Some(Button { name, ..button(&id, "Replace", None) })
}

impl SearchView {
    pub fn new(files: OpenFiles, rules: Rules) -> Self {
        let wake = Wake::default();
        let waker = wake.clone();
        Self {
            files,
            rules,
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
            selected: None,
            context: None,
            due: None,
            for_tab: None,
            tab_for: None,
            error: None,
            outcome: None,
            rows: Rc::default(),
            places: Vec::new(),
            wishes: Vec::new(),
        }
    }

    fn start(&mut self) -> Result<(), String> {
        self.due = None;
        if self.query.text.is_empty() {
            self.search.clear();
            self.searched = false;
        } else {
            let folders = self.files.folders();
            let root = folders.get(self.folder).or(folders.first()).cloned().ok_or("Open a folder first.")?;
            let rules = (self.rules)();
            let query = if rules.choices.smart_case { self.query.clone().with_smart_case() } else { self.query.clone() };
            let mut scope = rules.scope(root);
            scope.include.clone_from(&self.include);
            scope.exclude.clone_from(&self.exclude);
            scope.also_hidden = self.also_hidden;
            self.search.search(&scope, &query)?;
            self.searched = true;
        }
        self.planned = false;
        self.selected = None;
        self.outcome = None;
        self.error = None;
        self.list();
        Ok(())
    }

    /// Limits the search to this folder. False: it is in no opened folder.
    fn look_in(&mut self, folder: &Path) -> bool {
        let folders = self.files.folders();
        let within = |root: &PathBuf| folder.strip_prefix(root).ok().map(Path::to_owned);
        let Some((number, rest)) =
            folders.iter().enumerate().find_map(|(number, root)| within(root).map(|rest| (number, rest)))
        else {
            return false;
        };
        self.folder = number;
        let rest = rest.to_string_lossy().replace('\\', "/");
        self.include = if rest.is_empty() { String::new() } else { format!("./{rest}") };
        if let Err(problem) = self.again() {
            self.error = Some(problem);
        }
        true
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
        let changes: HashMap<&Path, (usize, &[Edit])> =
            changes.iter().enumerate().map(|(at, change)| (change.path.as_path(), (at, &change.edits[..]))).collect();
        let (mut rows, mut places) = (Vec::new(), Vec::new());
        let choices = (self.rules)().choices;
        // The numbers stay those of the search; only the rows have another order.
        let mut files: Vec<_> = self.search.found().iter().enumerate().collect();
        files.sort_by(|(_, one), (_, other)| choices.order.compare(one, other));
        for (number, file) in files {
            let change = changes.get(file.path.as_path()).copied();
            let button = change.and_then(|(at, edits)| {
                let places = many(edits.len(), "place", "places");
                row_button(format!("{ONE}{at}"), format!("Replace {places} in {}", file.name))
            });
            rows.push(file_row(file, self.replaces, button));
            places.push((number, None));
            // Both are in the order of the text.
            let (at, edits) = change.unwrap_or_default();
            let mut edits = edits.iter().enumerate().peekable();
            for (index, place) in file.places.iter().enumerate() {
                let edit = edits.next_if(|(_, edit)| edit.place.range == place.range);
                let button = edit.and_then(|(edit, _)| {
                    let name = format!("Replace only line {} of {}", place.line + 1, file.name);
                    row_button(format!("{ONE}{at}.{edit}"), name)
                });
                let can_change = self.replaces && !file.is_large();
                rows.push(place_row(place, edit.map(|(_, edit)| edit), can_change, button, choices.line_numbers));
                places.push((number, Some(index)));
            }
        }
        self.rows = Rc::new(rows);
        self.places = places;
    }

    fn open(&mut self, row: usize) {
        let Some(&(file, place)) = self.places.get(row) else { return };
        let Some(file) = self.search.found().get(file) else { return };
        self.selected = Some(row);
        self.wishes.push(Wish::Open(target(file, place.and_then(|place| file.places.get(place)))));
    }

    /// The next place, or the one before, and around at the end.
    fn step(&mut self, back: bool) -> bool {
        let rows = self.places.len();
        let Some(now) = rows.checked_sub(1).map(|last| self.selected.unwrap_or(if back { 0 } else { last })) else {
            return false;
        };
        let next = (1..=rows).map(|by| if back { now + rows - by } else { now + by } % rows);
        let Some(row) = next.into_iter().find(|row| self.places[*row].1.is_some()) else { return false };
        self.open(row);
        true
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

    fn unsaved(&self) -> Unsaved {
        let files = self.files.clone();
        Arc::new(move |file| files.is_unsaved(file))
    }

    /// One file of the plan, or one place in it. The other results stay.
    fn write_one(&mut self, numbers: &str) -> Result<(), String> {
        let mut numbers = numbers.split('.').map(str::parse::<usize>);
        let Some(Ok(file)) = numbers.next() else { return Ok(()) };
        let unsaved = self.unsaved();
        let started = match numbers.next() {
            Some(Ok(place)) => self.search.replace_place(file, place, unsaved),
            _ => self.search.replace(Some(file), unsaved),
        };
        if !started {
            return Err("The results are not complete yet. Try again.".to_owned());
        }
        self.outcome = None;
        self.planned = false;
        self.selected = None;
        self.list();
        Ok(())
    }

    fn write(&mut self, undo: bool) -> Result<(), String> {
        let unsaved = self.unsaved();
        let started = if undo { self.search.undo(unsaved) } else { self.search.replace(None, unsaved) };
        if !started {
            return Err("The results are not complete yet. Try again.".to_owned());
        }
        self.outcome = None;
        self.searched = false;
        self.list();
        Ok(())
    }

    fn context(&self) -> usize {
        self.context.unwrap_or_else(|| (self.rules)().choices.context)
    }

    /// After typing, when the person wants that.
    fn start_soon(&mut self) {
        self.due = (self.rules)().choices.on_type.map(|pause| Instant::now() + pause);
    }

    /// Writes the results as text, for a tab of their own.
    fn to_tab(&mut self, by: Actor) -> Result<(), String> {
        if !self.search.write_text(self.context()) {
            return Err("The results are not complete yet. Try again.".to_owned());
        }
        self.tab_for = Some(by);
        Ok(())
    }

    /// Puts the text in a new tab, as soon as both are there.
    fn fill_tab(&mut self) {
        if let Some(by) = self.tab_for.filter(|_| !self.search.busy()) {
            self.tab_for = None;
            if let Some(results) = self.search.take_text() {
                self.for_tab = Some((self.files.new_file(), results.text(), by));
            }
        }
        let Some((id, text, by)) = self.for_tab.take() else { return };
        match self.files.text(id) {
            Some(document) => {
                // A new tab has no other text that this could be too late for.
                let _ = document.change(by, "Search results", document.revision(), &[(0..0, text)]);
            }
            None if self.files.file(id).is_some() => self.for_tab = Some((id, text, by)),
            None => {}
        }
    }

    fn press(&mut self, id: &str, by: Actor) -> Result<(), String> {
        let writes = [REPLACE, UNDO].contains(&id) || id.starts_with(ONE);
        if writes && by != Actor::Person {
            return Err("Only the person writes in files that are not open.".to_owned());
        }
        if let Some(numbers) = id.strip_prefix(ONE) {
            return self.write_one(numbers);
        }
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
            IN_TAB => return self.to_tab(by),
            REPLACE => return self.write(false),
            UNDO => return self.write(true),
            STOP => {
                self.search.stop();
                return Ok(());
            }
            _ => return Ok(()),
        }
        self.again()
    }
}

impl Page for SearchView {
    fn started(&mut self, waker: PartWaker) {
        self.wake.set(waker);
    }

    fn person_left(&mut self) {
        let wake = self.wake.clone();
        *self = Self { wake: wake.clone(), search: FolderSearch::new(Arc::new(move || wake.wake())), ..Self::new(self.files.clone(), Rc::clone(&self.rules)) };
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
        blocks.extend(folder_choice(FOLDER, &self.files.folders(), self.folder));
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
        if self.searched && !self.rows.is_empty() && !self.search.busy() {
            blocks.push(Block::Buttons(vec![button(IN_TAB, "Open the results in a tab", None)]));
            let lines = self.context().to_string();
            let words = Words::new("Lines around each place, in the tab", Look::Quiet);
            blocks.push(Block::Message { id: "search.context-words".to_owned(), words });
            blocks.push(field(CONTEXT, "Lines around each place, in the tab", &lines, "Lines around each place"));
        }
        blocks.push(Block::Message { id: STATUS.to_owned(), words: self.status() });
        let skipped = self.skipped();
        if !skipped.is_empty() {
            let shown = skipped.len().min(5);
            blocks.push(list(SKIPPED, "Left as they are", Rc::new(skipped), None, shown));
        }
        if !self.rows.is_empty() {
            blocks.push(list(RESULTS, "Results", Rc::clone(&self.rows), self.selected, 0));
        }
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) => match id.as_str() {
                FIND => {
                    self.query.text = text;
                    self.start_soon();
                }
                INCLUDE => {
                    self.include = text;
                    self.start_soon();
                }
                EXCLUDE => {
                    self.exclude = text;
                    self.start_soon();
                }
                CONTEXT => self.context = Some(text.trim().parse().unwrap_or(0).min(50)),
                WITH => {
                    self.replacement.text = text;
                    self.outcome = None;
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

    fn runs(&self) -> &[&'static str] {
        &[
            "show_search",
            "replace_in_files",
            "toggle_search_case",
            "toggle_search_word",
            "toggle_search_regex",
            "next_search_result",
            "previous_search_result",
        ]
    }

    fn key_context(&self) -> Context {
        let mut names = vec!["searchInputBoxFocus"];
        names.extend((!self.places.is_empty()).then_some("hasSearchResult"));
        Context::of(&names)
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        let pressed = match command.name {
            "show_search" | "replace_in_files" => {
                self.replaces |= command.name == "replace_in_files";
                self.plan();
                self.wishes.extend([Wish::Show(PART), Wish::Focus(FIND.to_owned())]);
                return true;
            }
            "next_search_result" => return self.step(false),
            "previous_search_result" => return self.step(true),
            "toggle_search_case" => CASE,
            "toggle_search_word" => WORD,
            "toggle_search_regex" => REGEX,
            _ => return false,
        };
        if let Err(problem) = self.press(pressed, Actor::Person) {
            self.error = Some(problem);
        }
        true
    }

    fn open(&mut self, target: &OpenTarget, _by: Actor) -> bool {
        let is_own = matches!(target, OpenTarget::Search { folder } if self.look_in(folder));
        if is_own {
            self.wishes.push(Wish::Focus(FIND.to_owned()));
        }
        is_own
    }

    fn again(&self) -> Option<Duration> {
        self.due.map(|due| due.saturating_duration_since(Instant::now()))
    }

    fn update(&mut self) {
        if self.due.is_some_and(|due| due <= Instant::now()) {
            if let Err(problem) = self.start() {
                self.error = Some(problem);
            }
        }
        let news = self.search.poll();
        self.fill_tab();
        if !news {
            return;
        }
        if let Some(error) = self.search.take_error() {
            self.error = Some(error);
        }
        if let Some(outcome) = self.search.take_outcome() {
            self.files.written(&outcome.files);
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
