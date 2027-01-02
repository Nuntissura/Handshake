//! The quick search: type, and go to one of the places in the files.

use std::rc::Rc;
use std::sync::Arc;

use handshake_code_documents::OpenFiles;
use handshake_code_editor_folder_search::{FolderSearch, Query};
use handshake_code_tools::Wake;
use handshake_page_view::{Act, Actor, Block, List, Look, Page, Row, Wish, Words};
use handshake_search_rows::{field, many};
use handshake_shell_part::shortcuts::Command;
use handshake_shell_part::{OpenTarget, PartWaker};
use serde_json::Value;

use crate::common::{place_words, target, Rules};

pub const PART: &str = "quick-search";
const TEXT: &str = "quick-search.text";
const PLACES: &str = "quick-search.places";
const STATUS: &str = "quick-search.status";
/// More than a person looks at; the search view has them all.
const MOST: usize = 500;

pub struct QuickSearch {
    files: OpenFiles,
    rules: Rules,
    wake: Wake,
    typed: String,
    /// A search for each opened folder.
    searches: Vec<FolderSearch>,
    rows: Rc<Vec<Row>>,
    targets: Vec<OpenTarget>,
    selected: usize,
    error: Option<String>,
    wishes: Vec<Wish>,
}

impl QuickSearch {
    pub fn new(files: OpenFiles, rules: Rules) -> Self {
        Self {
            files,
            rules,
            wake: Wake::default(),
            typed: String::new(),
            searches: Vec::new(),
            rows: Rc::default(),
            targets: Vec::new(),
            selected: 0,
            error: None,
            wishes: Vec::new(),
        }
    }

    /// Searches again. The search that runs ends, because it is dropped.
    fn search(&mut self) {
        self.searches.clear();
        self.error = None;
        self.selected = 0;
        if !self.typed.is_empty() {
            let mut query = Query { text: self.typed.clone(), ..Query::default() };
            if (self.rules)().choices.smart_case {
                query = query.with_smart_case();
            }
            for root in self.files.folders() {
                let wake = self.wake.clone();
                let mut search = FolderSearch::new(Arc::new(move || wake.wake()));
                match search.search(&(self.rules)().scope(root), &query) {
                    Ok(()) => self.searches.push(search),
                    Err(error) => self.error = Some(error),
                }
            }
        }
        self.list();
    }

    fn list(&mut self) {
        let numbered = (self.rules)().choices.line_numbers;
        let found = self.searches.iter().flat_map(FolderSearch::found);
        let places = found.flat_map(|file| file.places.iter().map(move |place| (file, place))).take(MOST);
        let (rows, targets) = places
            .map(|(file, place)| {
                let mut words = place_words(place, None, numbered);
                words.push(Words::new(format!("   {}", file.name), Look::Quiet));
                (Row { words, ..Row::default() }, target(file, Some(place)))
            })
            .unzip();
        self.rows = Rc::new(rows);
        self.targets = targets;
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }

    fn open(&mut self, row: usize) {
        if let Some(target) = self.targets.get(row) {
            self.wishes.extend([Wish::Hide, Wish::Open(target.clone())]);
        }
    }

    fn status(&self) -> Words {
        let busy = self.searches.iter().any(FolderSearch::busy);
        match &self.error {
            Some(error) => Words::new(error.clone(), Look::Bad),
            None if self.files.folders().is_empty() => Words::new("Open a folder first.", Look::Quiet),
            None if self.typed.is_empty() => Words::new("", Look::Quiet),
            None if busy => Words::new("Searching", Look::Busy),
            None if self.rows.is_empty() => Words::new("Nothing found.", Look::Quiet),
            None if self.rows.len() == MOST => Words::new("There are more. The search view has them all.", Look::Quiet),
            None => Words::new(many(self.rows.len(), "place", "places"), Look::Quiet),
        }
    }
}

impl Page for QuickSearch {
    fn started(&mut self, waker: PartWaker) {
        self.wake.set(waker);
    }

    fn person_left(&mut self) {
        *self = Self { wake: self.wake.clone(), ..Self::new(self.files.clone(), Rc::clone(&self.rules)) };
    }

    fn blocks(&self) -> Vec<Block> {
        let rows = Rc::clone(&self.rows);
        vec![
            field(TEXT, "Search in all files", &self.typed, "Text in the files of the folder"),
            Block::List(List {
                id: PLACES.to_owned(),
                name: "Places".to_owned(),
                rows: rows.len(),
                selected: (!rows.is_empty()).then_some(self.selected),
                shown: 0,
                field: Some(TEXT.to_owned()),
                row: Rc::new(move |row| rows.get(row).cloned().unwrap_or_default()),
            }),
            Block::Message { id: STATUS.to_owned(), words: self.status() },
        ]
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) if id == TEXT && text != self.typed => {
                self.typed = text;
                self.search();
            }
            Act::Move(id, row) if id == PLACES => self.selected = row,
            Act::Pick(id, row) if id == PLACES => self.open(row),
            _ => {}
        }
        Ok(())
    }

    fn runs(&self) -> &[&'static str] {
        &["quick_search"]
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        let is_own = command.name == "quick_search";
        if is_own {
            if !(self.rules)().choices.keeps_quick {
                self.typed.clear();
            }
            // The files can have changed since the last time.
            self.search();
            self.wishes.extend([Wish::Show(PART), Wish::Focus(TEXT.to_owned())]);
        }
        is_own
    }

    fn update(&mut self) {
        let mut news = false;
        for search in &mut self.searches {
            news |= search.poll();
            self.error = search.take_error().or(self.error.take());
        }
        if news {
            self.list();
        }
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
