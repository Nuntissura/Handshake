//! Symbols by part of their name, in the file in front or in the whole project, for the search bar.

use std::rc::Rc;

use handshake_code_editor_language_server::ProjectSymbol;
use handshake_code_editor_panels_model::path_from_lsp_uri;
use handshake_code_editor_quick_open::best;
use handshake_page_view::{Actor, Look, OpenTarget, Row, Wish, Words};
use handshake_search_bar::{DeliveryStatus, Found, Item, Query, ResultCategory, Source};

use crate::ask::Ask;
use crate::found::short;
use crate::outline::{kind, Entry};
use crate::state::Places;

const IN_FILE: &str = "symbols";
const BY_KIND: &str = "symbols_by_kind";
const IN_PROJECT: &str = "folder_symbols";
/// More than a person looks at.
const MOST: usize = 300;

pub(crate) struct Symbols {
    places: Places,
    /// Of the file in front, as they were found last.
    of_file: Rc<Vec<Entry>>,
    of_project: Vec<ProjectSymbol>,
    /// What the servers were asked for.
    asked: String,
    ask: Ask<Vec<ProjectSymbol>>,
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

fn key_in_file(entry: &Entry) -> String {
    format!("{} {}", entry.at.start, entry.name)
}

fn key_in_project(symbol: &ProjectSymbol) -> String {
    let start = symbol.range.map(|range| (range.start.line, range.start.character)).unwrap_or_default();
    format!("{} {} {} {}", symbol.uri, start.0, start.1, symbol.name)
}

impl Symbols {
    pub fn new(places: Places) -> Self {
        Self { places, of_file: Rc::default(), of_project: Vec::new(), asked: String::new(), ask: Ask::default() }
    }

    fn in_file(&mut self, query: &str, by_kind: bool) -> Found {
        let here = self.places.here().map(|(document, _)| document);
        self.of_file = here.as_ref().map(|document| self.places.outline(document)).unwrap_or_default();
        let entries = &self.of_file;
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        let mut found = best(&names, |name| 0..name.len(), query, MOST);
        if by_kind {
            found.sort_by(|one, other| entries[one.index].kind.cmp(entries[other.index].kind));
        }
        let item = |found: handshake_code_editor_quick_open::Found| {
            let entry = &entries[found.index];
            let level = if query.is_empty() && !by_kind { entry.level } else { 0 };
            let words = words(&entry.name, &found.marks, format!("   {}  {}", entry.kind, entry.detail));
            Item { key: key_in_file(entry), row: Row { words, level, ..Row::default() } }
        };
        let say = match &here {
            None => "No text is open.".to_owned(),
            Some(document) if entries.is_empty() => {
                self.places.languages().why_not(document).unwrap_or_else(|| "No symbols are known in this file.".to_owned())
            }
            Some(_) => "No symbol has this in its name.".to_owned(),
        };
        let items = found.into_iter().map(item).collect();
        Found { items, category: ResultCategory::Files, status: DeliveryStatus::Complete, say }
    }

    /// Asks the servers; the symbols that came before serve until then. False: nobody can be asked.
    fn ask(&mut self, query: &str) -> bool {
        let clients = self.places.clients();
        let has_servers = !clients.is_empty();
        if clients.is_empty() || query.is_empty() {
            self.asked.clear();
            self.ask.stop();
        } else if self.asked != query {
            self.asked = query.to_owned();
            let query = query.to_owned();
            self.ask.begin(self.places.languages(), async move {
                let mut all = Vec::new();
                for client in &clients {
                    all.extend(client.project_symbols(&query).await);
                }
                all
            });
        }
        has_servers
    }

    fn in_project(&mut self, query: &str) -> Found {
        let has_servers = self.ask(query);
        let folders = self.places.folders();
        let names: Vec<&str> = self.of_project.iter().map(|symbol| symbol.name.as_str()).collect();
        let items = best(&names, |name| 0..name.len(), query, MOST).into_iter().map(|found| {
            let symbol = &self.of_project[found.index];
            let inside = symbol.container.as_ref().map(|name| format!(" in {name}")).unwrap_or_default();
            let file = path_from_lsp_uri(&symbol.uri).map(|path| short(&path, &folders)).unwrap_or_default();
            let rest = format!("   {}{inside}   {file}", kind(symbol.kind).1);
            Item { key: key_in_project(symbol), row: Row { words: words(&symbol.name, &found.marks, rest), ..Row::default() } }
        });
        let (status, say) = if !has_servers {
            let why = "Open a file of the project first, in a folder that is trusted and a language that has help.";
            (DeliveryStatus::Complete, why)
        } else if query.is_empty() {
            (DeliveryStatus::Complete, "Type part of a name.")
        } else if self.ask.is_running() {
            (DeliveryStatus::Partial, "Looking for it.")
        } else {
            (DeliveryStatus::Complete, "No symbol has this in its name.")
        };
        Found { items: items.collect(), category: ResultCategory::Files, status, say: say.to_owned() }
    }
}

impl Source for Symbols {
    fn person_left(&mut self) {
        self.of_file = Rc::default();
        self.of_project.clear();
        self.asked.clear();
        self.ask.stop();
    }

    fn lists(&self) -> &[&'static str] {
        &[IN_FILE, BY_KIND, IN_PROJECT]
    }

    fn commands(&self) -> &[(&'static str, &'static str)] {
        &[("go_to_symbol_in_file", IN_FILE), ("go_to_symbol_in_workspace", IN_PROJECT)]
    }

    fn opened(&mut self, _list: &str) -> String {
        self.ask.stop();
        self.asked.clear();
        self.of_project.clear();
        String::new()
    }

    fn find(&mut self, query: Query<'_>) -> Found {
        match query.list {
            IN_PROJECT => self.in_project(query.text.trim()),
            list => self.in_file(query.text.trim(), list == BY_KIND),
        }
    }

    fn changed(&mut self, list: &str) -> bool {
        if list == IN_PROJECT {
            let symbols = self.ask.take();
            let came = symbols.is_some();
            self.of_project = symbols.unwrap_or_else(|| std::mem::take(&mut self.of_project));
            return came;
        }
        // The symbols of the file come when its server has read it.
        let here = self.places.here().map(|(document, _)| document);
        here.is_some_and(|document| !Rc::ptr_eq(&self.places.outline(&document), &self.of_file))
    }

    fn pick(&mut self, key: &str, query: Query<'_>, _by: Actor, wishes: &mut Vec<Wish>) -> Result<(), String> {
        if query.list == IN_PROJECT {
            let Some(symbol) = self.of_project.iter().find(|symbol| key_in_project(symbol) == key) else { return Ok(()) };
            let Some(path) = path_from_lsp_uri(&symbol.uri) else { return Ok(()) };
            let start = symbol.range.map(|range| range.start);
            let (line, column) = (start.map(|start| start.line + 1), start.map(|start| start.character + 1));
            wishes.push(Wish::Open(OpenTarget::File { path, line, column }));
        } else if let Some(entry) = self.of_file.iter().find(|entry| key_in_file(entry) == key) {
            if let Some((document, _)) = self.places.here() {
                self.places.open_symbol(&document, entry.at.start);
            }
        }
        Ok(())
    }
}
