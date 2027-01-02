//! The list of problems. Above it stands what the person has to decide: trust in a folder, and edits over several files.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use handshake_app_state_language_host::{Health, Shown, ShownStep};
use handshake_page_view::{Act, Actor, Block, Button, Card, Command, List, Look, OpenTarget, Page, Row, Wish, Words};
use handshake_text_view_session::MarkKind;
use serde_json::Value;

use crate::languages::{Languages, Problem};

pub(crate) const PART: &str = "problems";
const LIST: &str = "problems.list";
/// Followed by the numbers of the step and of the first place in this list.
const CHANGE: &str = "problems.change.";
/// How many changed lines of one file are in view.
const LINES: usize = 10;

pub(crate) struct ProblemsPage {
    languages: Languages,
    problems: Rc<Vec<Problem>>,
    folders: Vec<PathBuf>,
    selected: Option<usize>,
    shown: Option<Shown>,
    /// The places of the shown edit that stay as they are: the step, and the place in it.
    without: BTreeSet<(usize, usize)>,
    wishes: Vec<Wish>,
}

fn button(id: &str, label: impl Into<String>) -> Button {
    let label = label.into();
    Button { id: format!("problems.{id}"), name: label.clone(), label, ask: None, disabled: None, on: None }
}

fn list(id: String, name: String, rows: usize, row: impl Fn(usize) -> Row + 'static) -> Block {
    Block::List(List { id, name, rows, selected: None, shown: rows.min(LINES), field: None, row: Rc::new(row) })
}

/// As short as the person knows it: from the opened folder on.
fn short(path: &Path, folders: &[PathBuf]) -> String {
    let inside = folders.iter().find_map(|folder| path.strip_prefix(folder).ok());
    inside.unwrap_or(path).display().to_string()
}

fn look(kind: MarkKind) -> (&'static str, Look) {
    match kind {
        MarkKind::Error => ("Error", Look::Bad),
        MarkKind::Warning => ("Warning", Look::Busy),
        MarkKind::Information => ("Information", Look::Quiet),
        MarkKind::Hint | MarkKind::Spelling => ("Hint", Look::Quiet),
    }
}

impl ProblemsPage {
    pub fn new(languages: Languages) -> Self {
        Self {
            languages,
            problems: Rc::default(),
            folders: Vec::new(),
            selected: None,
            shown: None,
            without: BTreeSet::new(),
            wishes: Vec::new(),
        }
    }

    fn question(&self) -> Option<Block> {
        let question = format!("Do you trust the files in {}?", self.languages.question()?.display());
        let words = "The programs that help with code can run parts of a project, such as its build script. Handshake \
                     starts none of them for this folder before you trust it.";
        Some(Block::Card(Card {
            id: "problems.trust".to_owned(),
            name: question.clone(),
            value: String::new(),
            blocks: vec![
                Block::Heading(Words::new(question, Look::Strong)),
                Block::Text(Words::new(words, Look::Normal)),
                Block::Buttons(vec![
                    button("trust.yes", "Trust This Folder"),
                    button("trust.no", "Do Not Trust It"),
                    button("trust.later", "Not Now"),
                ]),
            ],
        }))
    }

    /// What changes in one file, each place with a box to tick.
    fn changes(&self, step: usize, shown: &ShownStep) -> Vec<Block> {
        let mut blocks = vec![Block::Text(Words::new(&shown.sentence, Look::Normal))];
        let is_ticked = |place| !self.without.contains(&(step, place));
        if shown.places.iter().all(|place| place.before.len() == 1 && place.after.len() == 1) {
            if !shown.places.is_empty() {
                let rows: Vec<Row> = (shown.places.iter().enumerate())
                    .map(|(at, place)| Row {
                        words: vec![
                            Words::new(format!("{}  ", place.line), Look::Quiet),
                            Words::new(place.before[0].trim(), Look::Old),
                            Words::new("  ", Look::Normal),
                            Words::new(place.after[0].trim(), Look::New),
                        ],
                        tick: Some(is_ticked(at)),
                        ..Row::default()
                    })
                    .collect();
                let id = format!("{CHANGE}{step}.0");
                blocks.push(list(id, shown.sentence.clone(), rows.len(), move |at| rows[at].clone()));
            }
            return blocks;
        }
        for (at, place) in shown.places.iter().enumerate() {
            let words = vec![Words::new(format!("Change from line {} on", place.line), Look::Normal)];
            let row = Row { words, tick: Some(is_ticked(at)), ..Row::default() };
            blocks.push(list(format!("{CHANGE}{step}.{at}"), shown.sentence.clone(), 1, move |_| row.clone()));
            let old = place.before.iter().map(|line| Words::new(line, Look::Old));
            let lines: Vec<Words> = old.chain(place.after.iter().map(|line| Words::new(line, Look::New))).collect();
            let name = format!("Old and new lines from {} on", place.line);
            let rows = lines.len();
            let row = move |at: usize| Row { words: vec![lines[at].clone()], ..Row::default() };
            blocks.push(list(format!("problems.lines.{step}.{at}"), name, rows, row));
        }
        blocks
    }

    fn edit(&self) -> Option<Block> {
        let shown = self.shown.as_ref()?;
        let mut blocks = vec![Block::Heading(Words::new(&shown.label, Look::Strong))];
        blocks.extend(shown.steps.iter().enumerate().flat_map(|(at, step)| self.changes(at, step)));
        let mut yes = button("edit.yes", "Make These Changes");
        let places: usize = shown.steps.iter().map(|step| step.places.len()).sum();
        if shown.steps.iter().all(|step| !step.places.is_empty()) && self.without.len() == places {
            yes.disabled = Some("No change is ticked.".to_owned());
        }
        blocks.push(Block::Buttons(vec![yes, button("edit.no", "Cancel")]));
        let value = match shown.steps.len() {
            1 => "1 step".to_owned(),
            steps => format!("{steps} steps"),
        };
        Some(Block::Card(Card { id: "problems.edit".to_owned(), name: shown.label.clone(), value, blocks }))
    }

    /// How the help for the file in front is doing.
    fn health(&self) -> Vec<Block> {
        let Some(front) = self.languages.front() else { return Vec::new() };
        let Some(health) = self.languages.health(&front) else { return Vec::new() };
        let look = match &health {
            Health::Looking | Health::Starting(_) | Health::Running(_, Some(_)) => Look::Busy,
            Health::Running(_, None) => Look::Quiet,
            Health::Nothing(_) | Health::NotTrusted { .. } | Health::Down { .. } => Look::Bad,
        };
        let words = Words::new(health.sentence(front.language().label), look);
        let mut blocks = vec![Block::Message { id: "problems.health".to_owned(), words }];
        match health {
            Health::NotTrusted { .. } if self.languages.question().is_none() => {
                blocks.push(Block::Buttons(vec![button("health.ask", "Decide About This Folder")]));
            }
            Health::Down { .. } => blocks.push(Block::Buttons(vec![button("health.again", "Try Again")])),
            _ => {}
        }
        blocks
    }

    fn list(&self) -> Vec<Block> {
        let count = |kind| self.problems.iter().filter(|problem| problem.kind == kind).count();
        let (errors, warnings) = (count(MarkKind::Error), count(MarkKind::Warning));
        let words = match self.problems.len() {
            0 => "No problems are known.".to_owned(),
            all => format!("Errors: {errors}. Warnings: {warnings}. Others: {}.", all - errors - warnings),
        };
        let mut blocks = vec![Block::Message { id: "problems.count".to_owned(), words: Words::new(words, Look::Quiet) }];
        if self.problems.is_empty() {
            return blocks;
        }
        let (problems, folders) = (Rc::clone(&self.problems), self.folders.clone());
        let row = move |at: usize| {
            let problem = &problems[at];
            let (word, look) = look(problem.kind);
            let place = format!("   {}:{}:{}", short(&problem.path, &folders), problem.line, problem.column);
            let message = problem.message.lines().collect::<Vec<_>>().join(" ");
            let words = vec![
                Words::new(format!("{word}  "), look),
                Words::new(message, Look::Normal),
                Words::new(place, Look::Quiet),
            ];
            Row { words, ..Row::default() }
        };
        blocks.push(Block::List(List {
            id: LIST.to_owned(),
            name: "Problems".to_owned(),
            rows: self.problems.len(),
            selected: self.selected,
            shown: 0,
            field: None,
            row: Rc::new(row),
        }));
        blocks
    }

    fn press(&self, id: &str, by: Actor) -> Result<(), String> {
        let decide = |decision| match self.languages.question() {
            Some(folder) => self.languages.decide(&folder, decision, by),
            None => Ok(()),
        };
        let language = self.languages.front().map(|front| front.language().id);
        match id {
            "problems.trust.yes" => decide(Some(true)),
            "problems.trust.no" => decide(Some(false)),
            "problems.trust.later" => decide(None),
            "problems.edit.yes" => self.languages.make(&self.without.iter().copied().collect::<Vec<_>>(), by),
            "problems.edit.no" => self.languages.cancel(by),
            "problems.undo" => self.languages.undo(by),
            "problems.health.ask" => {
                language.into_iter().for_each(|language| self.languages.ask_again(language));
                Ok(())
            }
            "problems.health.again" => {
                language.into_iter().for_each(|language| self.languages.try_again(language));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn tick(&mut self, id: &str, row: usize, on: bool) -> Option<()> {
        let (step, first) = id.strip_prefix(CHANGE)?.split_once('.')?;
        let place = (step.parse().ok()?, first.parse::<usize>().ok()? + row);
        if on {
            self.without.remove(&place);
        } else {
            self.without.insert(place);
        }
        Some(())
    }
}

impl Page for ProblemsPage {
    fn person_left(&mut self) {
        (self.problems, self.selected, self.shown) = (Rc::default(), None, None);
        self.folders.clear();
        self.without.clear();
        self.wishes.clear();
    }

    fn update(&mut self) {
        self.languages.update();
        self.problems = Rc::new(self.languages.problems());
        self.folders = self.languages.files().folders();
        self.selected = self.selected.filter(|selected| *selected < self.problems.len());
        let shown = self.languages.shown();
        if shown != self.shown {
            self.without.clear();
            self.shown = shown;
        }
    }

    fn blocks(&self) -> Vec<Block> {
        let mut blocks: Vec<Block> = self.question().into_iter().chain(self.edit()).collect();
        if let Some(label) = self.languages.can_undo() {
            blocks.push(Block::Buttons(vec![button("undo", format!("Undo: {label}"))]));
        }
        blocks.extend(self.health());
        blocks.extend(self.list());
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        match act {
            Act::Press(id) => return self.press(&id, by),
            Act::Move(id, at) if id == LIST => self.selected = Some(at),
            Act::Pick(id, at) if id == LIST => {
                self.selected = Some(at);
                if let Some(problem) = self.problems.get(at) {
                    let (line, column) = (Some(problem.line), Some(problem.column));
                    self.wishes.push(Wish::Open(OpenTarget::File { path: problem.path.clone(), line, column }));
                }
            }
            Act::Tick(id, row, on) => {
                self.tick(&id, row, on);
            }
            _ => {}
        }
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn runs(&self) -> &[&'static str] {
        &["show_problems", "format_document", "format_selection", "go_to_next_diagnostic", "go_to_prev_diagnostic"]
    }

    fn run(&mut self, command: &'static Command, _: Option<&Value>, by: Actor) -> bool {
        match command.name {
            "show_problems" => self.wishes.push(Wish::Show(PART)),
            "format_document" => {
                let Some(front) = self.languages.front() else { return false };
                self.languages.format(&front, None, by);
            }
            "format_selection" if self.languages.front().is_some() => self.languages.format_selection(by),
            "go_to_next_diagnostic" => return self.languages.go_to_problem(false),
            "go_to_prev_diagnostic" => return self.languages.go_to_problem(true),
            _ => return false,
        }
        true
    }
}
