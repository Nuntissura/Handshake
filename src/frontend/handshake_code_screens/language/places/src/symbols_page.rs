//! Going to a symbol by typing part of its name: in this file, or in the whole project.

use std::rc::Rc;
use std::sync::Arc;

use handshake_code_editor_language_server::ProjectSymbol;
use handshake_code_editor_panels_model::path_from_lsp_uri;
use handshake_code_editor_quick_open::best;
use handshake_page_view::{Act, Actor, Block, Command, Field, List, Look, OpenTarget, Page, Row, Wish, Words};
use handshake_text_view_session::TextDocument;
use serde_json::Value;

use crate::ask::Ask;
use crate::found::short;
use crate::outline::{kind, Entry};
use crate::state::Places;

pub(crate) const PART: &str = "go-to-symbol";
const NAME: &str = "go-to-symbol.name";
const SYMBOLS: &str = "go-to-symbol.symbols";
/// More than a person looks at.
const MOST: usize = 300;

enum In {
    File(Option<Arc<TextDocument>>, Rc<Vec<Entry>>),
    Project(Vec<ProjectSymbol>),
}

pub(crate) struct SymbolsPage {
    places: Places,
    looks_in: In,
    typed: String,
    /// A row for each symbol that fits, with its number.
    found: Rc<Vec<(usize, Row)>>,
    selected: usize,
    ask: Ask<Vec<ProjectSymbol>>,
    /// No server could be asked.
    nobody: bool,
    wishes: Vec<Wish>,
}

fn words(name: &str, marks: &[usize], rest: String) -> Vec<Words> {
    let letters = name.char_indices().map(|(at, letter)| {
        Words::new(letter, if marks.contains(&at) { Look::Found } else { Look::Normal })
    });
    let mut words: Vec<Words> = Vec::new();
    for letter in letters {
        match words.last_mut().filter(|last| last.look == letter.look) {
            Some(last) => last.text.push_str(&letter.text),
            None => words.push(letter),
        }
    }
    words.push(Words::new(rest, Look::Small));
    words
}

impl SymbolsPage {
    pub fn new(places: Places) -> Self {
        Self {
            places,
            looks_in: In::Project(Vec::new()),
            typed: String::new(),
            found: Rc::default(),
            selected: 0,
            ask: Ask::default(),
            nobody: false,
            wishes: Vec::new(),
        }
    }

    fn find(&mut self) {
        let query = self.typed.trim();
        let rows = match &self.looks_in {
            In::File(_, entries) => {
                let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
                best(&names, |name| 0..name.len(), query, MOST)
                    .into_iter()
                    .map(|found| {
                        let entry = &entries[found.index];
                        let level = if query.is_empty() { entry.level } else { 0 };
                        let words = words(&entry.name, &found.marks, format!("   {}  {}", entry.kind, entry.detail));
                        (found.index, Row { words, level, ..Row::default() })
                    })
                    .collect()
            }
            In::Project(symbols) => {
                let folders = self.places.folders();
                let names: Vec<&str> = symbols.iter().map(|symbol| symbol.name.as_str()).collect();
                best(&names, |name| 0..name.len(), query, MOST)
                    .into_iter()
                    .map(|found| {
                        let symbol = &symbols[found.index];
                        let inside = symbol.container.as_ref().map(|name| format!(" in {name}")).unwrap_or_default();
                        let file = path_from_lsp_uri(&symbol.uri).map(|path| short(&path, &folders)).unwrap_or_default();
                        let rest = format!("   {}{inside}   {file}", kind(symbol.kind).1);
                        (found.index, Row { words: words(&symbol.name, &found.marks, rest), ..Row::default() })
                    })
                    .collect()
            }
        };
        self.found = Rc::new(rows);
        self.selected = self.selected.min(self.found.len().saturating_sub(1));
    }

    /// Asks the servers; the symbols that came before serve until then.
    fn ask(&mut self) {
        let clients = self.places.clients();
        self.nobody = clients.is_empty();
        let query = self.typed.trim().to_owned();
        if self.nobody || query.is_empty() {
            return self.ask.stop();
        }
        self.ask.begin(self.places.languages(), async move {
            let mut all = Vec::new();
            for client in clients {
                all.extend(client.project_symbols(&query).await);
            }
            all
        });
    }

    fn go(&mut self, row: usize) {
        let Some((at, _)) = self.found.get(row) else { return };
        self.wishes.push(Wish::Hide);
        match &self.looks_in {
            In::File(Some(document), entries) => self.places.open_symbol(document, entries[*at].at.start),
            In::File(None, _) => {}
            In::Project(symbols) => {
                let symbol = &symbols[*at];
                let Some(path) = path_from_lsp_uri(&symbol.uri) else { return };
                let start = symbol.range.map(|range| range.start);
                let (line, column) = (start.map(|start| start.line + 1), start.map(|start| start.character + 1));
                self.wishes.push(Wish::Open(OpenTarget::File { path, line, column }));
            }
        }
    }
}

impl Page for SymbolsPage {
    fn update(&mut self) {
        if let Some(symbols) = self.ask.take() {
            if matches!(self.looks_in, In::Project(_)) {
                self.looks_in = In::Project(symbols);
                self.find();
            }
        }
        // The symbols of the file come when its server has read it.
        if let In::File(Some(document), entries) = &self.looks_in {
            let now = self.places.outline(document);
            if !Rc::ptr_eq(&now, entries) {
                self.looks_in = In::File(Some(Arc::clone(document)), now);
                self.find();
            }
        }
    }

    fn blocks(&self) -> Vec<Block> {
        let is_project = matches!(self.looks_in, In::Project(_));
        let why = match &self.looks_in {
            _ if !self.found.is_empty() => String::new(),
            In::Project(_) if self.nobody => {
                "Open a file of the project first, in a folder that is trusted and a language that has help.".to_owned()
            }
            In::Project(_) if self.typed.trim().is_empty() => "Type part of a name.".to_owned(),
            In::Project(_) if self.ask.is_running() => "Looking for it.".to_owned(),
            In::File(None, _) => "No text is open.".to_owned(),
            In::File(Some(document), entries) if entries.is_empty() => {
                self.places.languages().why_not(document).unwrap_or_else(|| "No symbols are known in this file.".to_owned())
            }
            _ => "No symbol has this in its name.".to_owned(),
        };
        let found = Rc::clone(&self.found);
        vec![
            Block::Field(Field {
                id: NAME.to_owned(),
                name: "Name of the symbol".to_owned(),
                value: self.typed.clone(),
                hint: if is_project { "Symbol in the project" } else { "Symbol in this file" }.to_owned(),
                error: None,
            }),
            Block::Message { id: "go-to-symbol.status".to_owned(), words: Words::new(why, Look::Quiet) },
            Block::List(List {
                id: SYMBOLS.to_owned(),
                name: if is_project { "Symbols of the project" } else { "Symbols of this file" }.to_owned(),
                rows: found.len(),
                selected: (!found.is_empty()).then_some(self.selected),
                shown: 0,
                field: Some(NAME.to_owned()),
                row: Rc::new(move |row| found.get(row).map(|(_, row)| row.clone()).unwrap_or_default()),
            }),
        ]
    }

    fn act(&mut self, act: Act, _: Actor) -> Result<(), String> {
        match act {
            Act::Type(_, text) => {
                (self.typed, self.selected) = (text, 0);
                if matches!(self.looks_in, In::Project(_)) {
                    self.ask();
                }
                self.find();
            }
            Act::Move(_, row) => self.selected = row,
            Act::Pick(_, row) => self.go(row),
            _ => {}
        }
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn runs(&self) -> &[&'static str] {
        &["go_to_symbol_in_file", "go_to_symbol_in_workspace"]
    }

    fn run(&mut self, command: &'static Command, _: Option<&Value>, _: Actor) -> bool {
        self.ask.stop();
        self.typed.clear();
        (self.selected, self.nobody) = (0, false);
        self.looks_in = if command.name == "go_to_symbol_in_file" {
            In::File(self.places.here().map(|(document, _)| document), Rc::default())
        } else {
            In::Project(Vec::new())
        };
        self.find();
        self.wishes = vec![Wish::Show(PART), Wish::Focus(NAME.to_owned())];
        true
    }
}
