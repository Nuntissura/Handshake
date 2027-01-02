use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use handshake_loom_search_query::wire::{Answer, Ask, Hit, Sort};
use handshake_loom_search_query::{Line, Query};
use handshake_note_place::target;
use handshake_shell_part::OpenTarget;
use handshake_page_view::{Act, Block, Button, Choice, List, Look, Row, Wish, Words};
use handshake_search_rows::{button, field, list, many, toggle};
use handshake_shell_backend::Backend;

use crate::ask::{ask, Asked};
use crate::copy::{Form, BEFORES, LINKS};
use crate::rows::{rows, Place, FOLD};
use crate::window::ID;
use crate::Given;

const FIND: &str = "note-search.find";
const CASE: &str = "note-search.case";
const MORE: &str = "note-search.more-context";
const FOLD_ALL: &str = "note-search.fold-all";
const EXPLAIN: &str = "note-search.explain";
const SORT: &str = "note-search.sort";
const COPY: &str = "note-search.copy";
const COPY_FOLDER: &str = "note-search.copy-folder";
const COPY_LINK: &str = "note-search.copy-link";
const COPY_BEFORE: &str = "note-search.copy-before";
const COPY_NOW: &str = "note-search.copy-now";
const COPIED: &str = "note-search.copied";
const STATUS: &str = "note-search.status";
const RESULTS: &str = "note-search.results";
const NEXT: &str = "note-search.next";
const RECENT: &str = "note-search.recent";

/// After the last letter that was typed.
const PAUSE: Duration = Duration::from_millis(120);
/// While the backend still reads the notes.
const ASK_AGAIN: Duration = Duration::from_millis(400);
const AT_ONCE: usize = 50;
const MOST_RECENT: usize = 20;

const SORTS: [(Sort, &str); 7] = [
    (Sort::Relevance, "Best fit first"),
    (Sort::NameUp, "Name, A to Z"),
    (Sort::NameDown, "Name, Z to A"),
    (Sort::ChangedNewest, "Changed, newest first"),
    (Sort::ChangedOldest, "Changed, oldest first"),
    (Sort::MadeNewest, "Made, newest first"),
    (Sort::MadeOldest, "Made, oldest first"),
];

pub struct Search {
    given: Given,
    backend: Option<Rc<Backend>>,
    /// The account and the workspace of everything below.
    whose: Option<(String, String)>,
    typed: String,
    match_case: bool,
    more_context: bool,
    sort: Sort,
    explains: bool,
    /// Empty while nothing is looked for.
    explained: Vec<Line>,
    fold_all: bool,
    /// The notes that are folded otherwise than `fold_all` says.
    otherwise: HashSet<String>,
    /// The newest first.
    recent: Vec<String>,
    /// When to ask the backend.
    due: Option<Instant>,
    /// With the number of results that it comes after.
    asked: Option<(usize, Asked)>,
    /// Without the hits.
    answer: Option<Answer>,
    hits: Vec<Hit>,
    rows: Rc<Vec<Row>>,
    places: Vec<Place>,
    problem: Option<String>,
    copies: Option<Copying>,
    wishes: Vec<Wish>,
}

/// The part of the page where the results are copied.
#[derive(Default)]
struct Copying {
    form: Form,
    asked: Option<Asked>,
    /// Of all notes that fit, once the backend gave them.
    paths: Option<Vec<String>>,
    /// For the clipboard.
    text: Option<String>,
    said: Option<Words>,
}

impl Search {
    pub fn new(given: Given) -> Self {
        Self {
            given,
            backend: None,
            whose: None,
            typed: String::new(),
            match_case: false,
            more_context: false,
            sort: Sort::default(),
            explains: false,
            explained: Vec::new(),
            fold_all: false,
            otherwise: HashSet::new(),
            recent: Vec::new(),
            due: None,
            asked: None,
            answer: None,
            hits: Vec::new(),
            rows: Rc::default(),
            places: Vec::new(),
            problem: None,
            copies: None,
            wishes: Vec::new(),
        }
    }

    pub fn backend(&mut self, backend: &Rc<Backend>) {
        self.backend = Some(Rc::clone(backend));
        self.follow();
        // It may answer again now.
        if self.whose.is_some() && !self.explained.is_empty() {
            self.due = Some(Instant::now());
        }
    }

    /// The next person begins with an empty page.
    pub fn person_left(&mut self) {
        self.whose = None;
        self.typed.clear();
        self.recent.clear();
        self.otherwise.clear();
        self.wishes.clear();
        self.copies = None;
        self.changed(Duration::ZERO);
    }

    /// Nothing of one account or workspace stays for another.
    fn follow(&mut self) {
        let account = self.backend.as_ref().and_then(|backend| backend.account());
        let whose = account.and_then(|account| Some((account.account_id.clone(), (self.given.workspace)()?)));
        if whose != self.whose {
            self.whose = whose;
            self.typed.clear();
            self.recent.clear();
            self.otherwise.clear();
            self.changed(Duration::ZERO);
        }
    }

    /// With the selected text, when there is one.
    pub fn begin(&mut self) {
        self.follow();
        let selected = (self.given.selected)().map(|text| text.trim().to_owned()).filter(|text| !text.is_empty());
        if let Some(selected) = selected.filter(|_| self.whose.is_some()) {
            // More than a word is looked for as it stands there.
            self.typed = if selected.chars().all(char::is_alphanumeric) {
                selected
            } else {
                format!("\"{}\"", selected.replace('"', "\\\""))
            };
            self.changed(Duration::ZERO);
        } else if self.answer.is_none() && self.asked.is_none() {
            // The backend gets the notes ready.
            self.due = Some(Instant::now());
        }
        self.wishes.push(Wish::Show(ID));
    }

    /// Something else is looked for.
    fn changed(&mut self, pause: Duration) {
        (self.asked, self.answer, self.copies, self.problem) = (None, None, None, None);
        (self.explained, self.due) = (Vec::new(), None);
        match Query::read(&self.typed, self.match_case) {
            Ok(query) if query.is_empty() || self.whose.is_none() => {}
            Ok(query) => {
                self.explained = query.explain();
                self.due = Some(Instant::now() + pause);
            }
            Err(problem) => self.problem = Some(problem),
        }
        if self.due.is_none() {
            self.hits.clear();
            self.list();
        }
    }

    fn wanted(&self) -> Ask {
        Ask {
            typed: self.typed.clone(),
            match_case: self.match_case,
            sort: self.sort,
            more_context: self.more_context,
            excluded: (self.given.excluded)(),
            ..Ask::default()
        }
    }

    fn send(&self, wanted: &Ask) -> Option<Asked> {
        let ((_, workspace), backend) = (self.whose.as_ref()?, self.backend.as_ref()?);
        Some(ask(backend, workspace, wanted))
    }

    fn find(&mut self, from: usize, notes: usize) {
        self.due = None;
        let asked = self.send(&Ask { from, notes, ..self.wanted() });
        self.asked = asked.map(|asked| (from, asked));
    }

    pub fn update(&mut self) {
        self.follow();
        if let Some((from, Some(answer))) = self.asked.as_mut().map(|(from, asked)| (*from, asked.take())) {
            self.asked = None;
            self.take(from, answer);
        }
        if let Some(copies) = &mut self.copies {
            if let Some(answer) = copies.asked.as_mut().and_then(Asked::take) {
                copies.asked = None;
                match answer {
                    Ok(answer) => copies.paths = Some(answer.paths),
                    Err(problem) => copies.said = Some(Words::new(problem, Look::Bad)),
                }
            }
        }
        if self.due.is_some_and(|due| due <= Instant::now()) {
            // While the notes are still read, as many stay in view as there are.
            let notes = if self.answer.is_some() { self.hits.len().max(AT_ONCE) } else { AT_ONCE };
            self.find(0, notes);
        }
    }

    fn take(&mut self, from: usize, answer: Result<Answer, String>) {
        match answer {
            // The notes are only being made ready.
            Ok(_) if self.explained.is_empty() => {}
            Ok(mut answer) => {
                self.problem = None;
                self.hits.truncate(from);
                self.hits.append(&mut answer.hits);
                self.due = answer.loading.then(|| Instant::now() + ASK_AGAIN);
                self.answer = Some(answer);
            }
            Err(problem) => {
                self.problem = Some(problem);
                self.answer = None;
                self.hits.clear();
            }
        }
        self.list();
    }

    pub fn again(&self) -> Option<Duration> {
        self.due.map(|due| due.saturating_duration_since(Instant::now()))
    }

    fn list(&mut self) {
        let (fold_all, otherwise) = (self.fold_all, &self.otherwise);
        let (rows, places) = rows(&self.hits, |note| fold_all != otherwise.contains(note));
        (self.rows, self.places) = (Rc::new(rows), places);
    }

    /// The search was of use.
    fn remember(&mut self) {
        let typed = self.typed.trim().to_owned();
        if !typed.is_empty() {
            self.recent.retain(|other| *other != typed);
            self.recent.insert(0, typed);
            self.recent.truncate(MOST_RECENT);
        }
    }

    fn press(&mut self, id: &str) {
        match id {
            CASE => {
                self.match_case = !self.match_case;
                self.changed(Duration::ZERO);
            }
            MORE => {
                self.more_context = !self.more_context;
                self.changed(Duration::ZERO);
            }
            EXPLAIN => self.explains = !self.explains,
            FOLD_ALL => {
                self.fold_all = !self.fold_all;
                self.otherwise.clear();
                self.list();
            }
            NEXT => self.find(self.hits.len(), AT_ONCE),
            COPY if self.copies.is_some() => self.copies = None,
            COPY => {
                let asked = self.send(&Ask { only_paths: true, ..self.wanted() });
                self.copies = Some(Copying { asked, ..Copying::default() });
            }
            COPY_NOW => {
                if let Some(copies) = &mut self.copies {
                    copies.text = copies.paths.as_ref().map(|paths| copies.form.text(paths));
                }
                self.remember();
            }
            _ => {
                let hit = id.strip_prefix(FOLD).and_then(|number| self.hits.get(number.parse::<usize>().ok()?));
                let Some(note) = hit.map(|hit| hit.note.clone()) else { return };
                if !self.otherwise.remove(&note) {
                    self.otherwise.insert(note);
                }
                self.list();
            }
        }
    }

    pub fn act(&mut self, act: Act) {
        match act {
            Act::Type(id, text) if id == FIND => {
                self.typed = text;
                self.changed(PAUSE);
            }
            Act::Enter(id) if id == FIND => {
                self.remember();
                if self.due.is_some() {
                    self.due = Some(Instant::now());
                }
            }
            Act::Press(id) => self.press(&id),
            Act::Pick(id, row) if id == RECENT => {
                if let Some(recent) = self.recent.get(row) {
                    self.typed.clone_from(recent);
                    self.changed(Duration::ZERO);
                }
            }
            Act::Pick(id, row) if id == RESULTS => {
                let Some(&(hit, place)) = self.places.get(row) else { return };
                let hit = &self.hits[hit];
                let place = hit.excerpts.get(place.unwrap_or(0));
                self.wishes.push(Wish::Open(target(&hit.note, place.map(|place| &place.at))));
                self.remember();
            }
            Act::Choose(id, number) if id == SORT => {
                self.sort = SORTS.get(number).map_or(self.sort, |(sort, _)| *sort);
                self.changed(Duration::ZERO);
            }
            Act::Choose(id, number) => {
                let Some(Copying { form, .. }) = &mut self.copies else { return };
                match id.as_str() {
                    COPY_LINK => form.link = LINKS.get(number).map_or(form.link, |(link, _)| *link),
                    COPY_BEFORE => form.before = BEFORES.get(number).map_or(form.before, |(before, _)| *before),
                    _ => {}
                }
            }
            Act::Switch(id, on) if id == COPY_FOLDER => {
                if let Some(copies) = &mut self.copies {
                    copies.form.folder = on;
                }
            }
            _ => {}
        }
    }

    /// The note of a row, to drag it into another one.
    pub fn carries(&self, list: &str, row: usize) -> Option<OpenTarget> {
        let (hit, _) = self.places.get(row).filter(|_| list == RESULTS)?;
        Some(target(&self.hits[*hit].note, None))
    }

    pub fn take_copy(&mut self) -> Option<String> {
        self.copies.as_mut()?.text.take()
    }

    pub fn copied(&mut self, done: Result<(), &'static str>) {
        if let Some(copies) = &mut self.copies {
            let paths = copies.paths.as_ref().map_or(0, Vec::len);
            copies.said = Some(match done {
                Ok(()) => Words::new(format!("{} copied.", many(paths, "note", "notes")), Look::Good),
                Err(code) => Words::new(format!("It was not copied ({code})."), Look::Bad),
            });
        }
    }

    pub fn take_wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn status(&self) -> Words {
        if let Some(problem) = &self.problem {
            return Words::new(problem.clone(), Look::Bad);
        }
        let Some(answer) = &self.answer else {
            return Words::new(if self.explained.is_empty() { "" } else { "Searching." }, Look::Busy);
        };
        let mut text = match answer.notes {
            0 if answer.loading => String::new(),
            0 => "No note fits.".to_owned(),
            notes => format!("{} in {}.", many(answer.places, "place", "places"), many(notes, "note", "notes")),
        };
        if answer.loading {
            text += " The notes are still being read.";
        } else if answer.cut_short {
            text += " It took too long, so there may be more.";
        }
        Words::new(text.trim_start(), Look::Quiet)
    }

    pub fn blocks(&self) -> Vec<Block> {
        if self.whose.is_none() {
            let text = "Notes belong to a workspace. Sign in and open one to search in them.";
            return vec![Block::Text(Words::new(text, Look::Quiet))];
        }
        let hint = "Words, \"a phrase\", OR, -not, file:, tag:, task:, [property:value]";
        let mut blocks = vec![
            field(FIND, "Search in notes", &self.typed, hint),
            Block::Buttons(vec![
                toggle(CASE, "Aa", "Match capitals", self.match_case),
                toggle(FOLD_ALL, "Fold all", "Fold all results", self.fold_all),
                toggle(MORE, "More context", "Show more of the text around each place", self.more_context),
                toggle(EXPLAIN, "Explain", "Explain what is searched for", self.explains),
            ]),
            choice(SORT, "Order of the results", &SORTS, self.sort),
        ];
        if self.explains {
            blocks.extend(self.explained.iter().map(|line| {
                Block::Text(Words::new("\u{2003}".repeat(line.depth) + &line.text, Look::Small))
            }));
        }
        blocks.push(Block::Message { id: STATUS.to_owned(), words: self.status() });
        self.recent_blocks(&mut blocks);
        if self.typed.trim().is_empty() {
            return blocks;
        }
        self.copy_blocks(&mut blocks);
        if !self.rows.is_empty() {
            blocks.push(Block::List(List {
                id: RESULTS.to_owned(),
                name: "Results".to_owned(),
                rows: self.rows.len(),
                selected: None,
                shown: 0,
                // The up, down and Enter keys work in the results while the field is typed in.
                field: Some(FIND.to_owned()),
                row: {
                    let rows = Rc::clone(&self.rows);
                    Rc::new(move |row| rows.get(row).cloned().unwrap_or_default())
                },
            }));
        }
        let rest = self.answer.as_ref().map_or(0, |answer| answer.notes.saturating_sub(self.hits.len()));
        if rest > 0 {
            let label = format!("Show more ({rest} left)");
            blocks.push(Block::Buttons(vec![button(NEXT, &label, self.asked.as_ref().map(|_| "More are coming."))]));
        }
        blocks
    }

    fn recent_blocks(&self, blocks: &mut Vec<Block>) {
        if self.recent.is_empty() {
            return;
        }
        let row = |typed: &String| Row { words: vec![Words::new(typed.clone(), Look::Normal)], ..Row::default() };
        let rows = Rc::new(self.recent.iter().map(row).collect());
        blocks.push(Block::Heading(Words::new("Recent searches", Look::Strong)));
        let shown = if self.typed.trim().is_empty() { self.recent.len() } else { self.recent.len().min(3) };
        blocks.push(list(RECENT, "Recent searches", rows, None, shown));
    }

    fn copy_blocks(&self, blocks: &mut Vec<Block>) {
        let nothing = self.hits.is_empty().then(|| "There are no results.".to_owned());
        let open = toggle(COPY, "Copy results", "Copy the found notes", self.copies.is_some());
        blocks.push(Block::Buttons(vec![Button { disabled: nothing, ..open }]));
        let Some(copies) = &self.copies else { return };
        let folder = "With the folder".to_owned();
        blocks.push(Block::Switch { id: COPY_FOLDER.to_owned(), name: folder, on: copies.form.folder });
        blocks.push(choice(COPY_LINK, "How each note is written", &LINKS, copies.form.link));
        blocks.push(choice(COPY_BEFORE, "Before each note", &BEFORES, copies.form.before));
        let waits = copies.paths.is_none().then_some("The names of all found notes are still coming.");
        blocks.push(Block::Buttons(vec![button(COPY_NOW, "Copy", waits)]));
        blocks.extend(copies.said.clone().map(|words| Block::Message { id: COPIED.to_owned(), words }));
    }
}

fn choice<T: Copy + PartialEq>(id: &str, name: &str, options: &[(T, &str)], chosen: T) -> Block {
    Block::Choice(Choice {
        id: id.to_owned(),
        name: name.to_owned(),
        options: options.iter().map(|(_, name)| (*name).to_owned()).collect(),
        chosen: options.iter().position(|(option, _)| *option == chosen).unwrap_or(0),
    })
}
