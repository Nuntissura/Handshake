//! What both pages know together.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use handshake_git::{lines, Answer, Held, Read, Side, TextState, Version};
use handshake_page_view::{Actor, Ask, Block, Button, Field, List, Look, Row, Words};
use handshake_source_control::{same_file_key, Reply, RepositoryView, Request, SourceControl};

use crate::difference::Line;
use crate::host::{Folder, Host, News, OutputLine};
use crate::margin::Margins;

/// How many entries of a history are read at once.
pub(crate) const PAGE: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Difference,
    Conflict,
    History,
    FileHistory,
    Branches,
    Tags,
    Stashes,
    Worktrees,
    Remotes,
    New,
    Output,
}

/// A file as one commit changed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InCommit {
    pub commit: String,
    pub path: String,
    pub old_path: Option<String>,
    /// Compared with this commit, and not with the one before.
    pub from: Option<String>,
}

/// What a whole text that Git holds is read for. One at a time: a second question would replace the first.
enum Wanted {
    Margin(PathBuf),
    Before(InCommit),
    After(InCommit, String),
    /// A file as it was in the commit with this id.
    Older(PathBuf, String),
}

pub(crate) struct Screen {
    pub git: SourceControl,
    pub host: Box<dyn Host>,
    pub folders: Vec<Folder>,
    pub tab: Tab,
    /// The file whose changes are shown, and which ones.
    pub file: Option<(String, Side)>,
    pub chosen: lines::Selection,
    /// The ids of the texts that the lines were chosen in.
    chosen_in: (String, String),
    /// The file that is solved.
    pub conflict: Option<String>,
    /// The file whose history is shown.
    pub history_of: Option<String>,
    /// A file of a commit with its changed lines, or why they cannot be shown.
    pub in_commit: Option<(InCommit, Result<Vec<Line>, &'static str>)>,
    pub compare_from: Option<String>,
    /// The two commits whose files are compared.
    pub compared: Option<(String, String)>,
    pub as_tree: bool,
    pub closed: HashSet<String>,
    pub fields: BTreeMap<&'static str, String>,
    pub switches: BTreeMap<&'static str, bool>,
    /// The rows that the keys are at, by the id of the list.
    rows: BTreeMap<String, usize>,
    pub margins: Margins,
    /// The versions of files that were asked for, or why Git did not give them.
    pub older: BTreeMap<(PathBuf, String), Result<Version, String>>,
    pub output: Vec<OutputLine>,
    pub making: bool,
    /// What went wrong outside a repository.
    pub trouble: Option<String>,
    /// The person asked for an earlier message, and the messages are being read.
    recalls: bool,
    /// The repository whose messages were read since its last change.
    messages_of: Option<PathBuf>,
    texts: VecDeque<(usize, Read, Wanted)>,
    text_asked: Option<(u64, Wanted)>,
}

impl Screen {
    pub fn new(host: Box<dyn Host>) -> Self {
        Self {
            git: SourceControl::default(),
            host,
            folders: Vec::new(),
            tab: Tab::Difference,
            file: None,
            chosen: lines::Selection::default(),
            chosen_in: Default::default(),
            conflict: None,
            history_of: None,
            in_commit: None,
            compare_from: None,
            compared: None,
            as_tree: false,
            closed: HashSet::new(),
            fields: BTreeMap::new(),
            switches: BTreeMap::new(),
            rows: BTreeMap::new(),
            margins: Margins::default(),
            older: BTreeMap::new(),
            output: Vec::new(),
            making: false,
            trouble: None,
            recalls: false,
            messages_of: None,
            texts: VecDeque::new(),
            text_asked: None,
        }
    }

    pub fn view(&self) -> Option<&RepositoryView> {
        self.git.repositories.get(self.git.shown)
    }

    pub fn field(&self, name: &str) -> &str {
        self.fields.get(name).map_or("", |text| text.trim())
    }

    pub fn is_on(&self, name: &str) -> bool {
        self.switches.get(name).copied().unwrap_or_default()
    }

    /// The row that the keys are at.
    pub fn row(&self, list: &str) -> usize {
        self.rows.get(list).copied().unwrap_or_default()
    }

    pub fn set_row(&mut self, list: &str, row: usize) {
        self.rows.insert(list.to_owned(), row);
    }

    /// Why nothing can be changed now.
    pub fn held_up(&self) -> Option<String> {
        let view = self.view()?;
        let busy = view.busy.as_ref().map(|busy| format!("{} Wait until Git is ready.", busy.what));
        busy.or_else(|| view.question.is_some().then(|| "Answer the question first.".to_owned()))
    }

    pub fn send(&mut self, requests: impl IntoIterator<Item = Request>) {
        for request in requests {
            self.host.send(request);
        }
        for ticket in std::mem::take(&mut self.git.dropped) {
            self.host.stop(ticket);
            self.text_asked.take_if(|(asked, _)| *asked == ticket);
        }
        self.read_next_text();
    }

    pub fn read(&mut self, read: Read) {
        let request = self.git.read(self.git.shown, read);
        self.send(request);
    }

    /// The last message goes in the field as soon as the messages are there. Not when the oldest one is shown already.
    pub fn recall_when_read(&mut self) {
        let root = self.view().map(|view| view.root.clone());
        if self.messages_of == root {
            return;
        }
        (self.messages_of, self.recalls) = (root, true);
        self.read(Read::Messages { limit: 50 });
    }

    /// The innermost opened folder that holds this repository.
    pub fn opened_folder_of(&self, root: &Path) -> Option<&Path> {
        let holds = |folder: &&Folder| root.ancestors().any(|above| same_file_key(above) == same_file_key(&folder.path));
        let found = self.folders.iter().filter(holds).max_by_key(|folder| folder.path.components().count());
        found.map(|folder| folder.path.as_path())
    }

    // Whole texts.

    fn read_next_text(&mut self) {
        while self.text_asked.is_none() {
            let Some((at, read, wanted)) = self.texts.pop_front() else { return };
            let Some(request) = self.git.read(at, read) else { continue };
            self.text_asked = Some((request.ticket, wanted));
            self.host.send(request);
        }
    }

    pub fn read_margin(&mut self, file: PathBuf) {
        let place = self.git.repository_of(&file);
        let path = place.and_then(|at| inside(&self.git.repositories[at].root, &file));
        let (Some(at), Some(path)) = (place, path) else { return };
        self.texts.push_back((at, Read::File { path, at: Held::Staged }, Wanted::Margin(file)));
        self.read_next_text();
    }

    /// `path` is the name that the file had in that commit.
    pub fn read_older(&mut self, at: usize, file: PathBuf, path: String, id: String) {
        self.texts.push_back((at, Read::File { path, at: Held::Commit(id.clone()) }, Wanted::Older(file, id)));
        self.read_next_text();
    }

    pub fn compare(&mut self, from: String, to: String) {
        self.in_commit = None;
        self.compared = Some((from.clone(), to.clone()));
        self.read(Read::Compare { from, to });
    }

    pub fn open_in_commit(&mut self, file: InCommit) {
        let path = file.old_path.clone().unwrap_or_else(|| file.path.clone());
        let read = Read::File { path, at: file.from.clone().map_or(Held::Before(file.commit.clone()), Held::Commit) };
        self.in_commit = None;
        self.texts.push_back((self.git.shown, read, Wanted::Before(file)));
        self.read_next_text();
    }

    fn take_text(&mut self, wanted: Wanted, version: &Version) {
        match wanted {
            Wanted::Margin(file) => self.margins.stored(&file, version),
            Wanted::Before(file) => match text_of(version) {
                Ok(before) => {
                    let read = Read::File { path: file.path.clone(), at: Held::Commit(file.commit.clone()) };
                    self.texts.push_back((self.git.shown, read, Wanted::After(file, before.to_owned())));
                }
                Err(why) => self.in_commit = Some((file, Err(why))),
            },
            Wanted::After(file, before) => {
                let lines = text_of(version).map(|after| crate::difference::between(&before, after));
                self.in_commit = Some((file, lines));
            }
            Wanted::Older(file, id) => drop(self.older.insert((file, id), Ok(version.clone()))),
        }
    }

    /// The messages and everything that was looked at go. The repositories go with the opened folders.
    pub fn person_left(&mut self) {
        self.git.drafts = Default::default();
        (self.tab, self.file, self.conflict, self.history_of) = (Tab::Difference, None, None, None);
        (self.chosen, self.chosen_in) = Default::default();
        (self.in_commit, self.compare_from, self.compared, self.trouble) = (None, None, None, None);
        (self.recalls, self.messages_of, self.text_asked) = (false, None, None);
        self.closed.clear();
        self.fields.clear();
        self.switches.clear();
        self.rows.clear();
        self.older.clear();
        self.output.clear();
        self.texts.clear();
    }

    // What comes in.

    /// True: something came.
    pub fn take_news(&mut self) -> bool {
        let news = self.host.news();
        let came = !news.is_empty();
        for news in news {
            match news {
                News::Folders { opened, repositories } => {
                    self.folders = opened;
                    let requests = self.git.open(repositories);
                    self.send(requests);
                    self.read_margins();
                }
                News::Reply(ticket, reply) => self.take_reply(ticket, reply),
                News::Said(ticket, text) => self.git.progress(ticket, &text),
                News::Changed(root) => {
                    if let Some(at) = self.git.repositories.iter().position(|view| view.root == root) {
                        let requests = self.git.refresh(at);
                        self.send(requests);
                        self.read_margins();
                    }
                }
                News::Made(made) => {
                    self.making = false;
                    self.trouble = made.err();
                }
                News::Output(lines) => self.output = lines,
                News::Time => {
                    self.git.fetch_every = self.host.choices().fetch_every;
                    let requests = self.git.fetch_when_due(now());
                    self.send(requests);
                }
                News::Trouble(text) => self.trouble = Some(text),
            }
        }
        came
    }

    fn take_reply(&mut self, ticket: u64, reply: Result<Reply, handshake_git::Error>) {
        let wanted = self.text_asked.take_if(|(asked, _)| *asked == ticket);
        let text = wanted.and_then(|(_, wanted)| match &reply {
            Ok(Reply::Answer(Answer::File(version))) => Some((wanted, version.clone())),
            Err(why) => {
                if let Wanted::Older(file, id) = wanted {
                    self.older.insert((file, id), Err(why.reason.clone()));
                }
                None
            }
            _ => None,
        });
        let changed = matches!(reply, Ok(Reply::Done(_)));
        let recalls = matches!(reply, Ok(Reply::Answer(Answer::Messages(_)))) && std::mem::take(&mut self.recalls);
        let requests = self.git.finish(ticket, reply);
        if let Some((wanted, version)) = text {
            self.take_text(wanted, &version);
        }
        if recalls {
            self.recall();
        }
        self.send(requests);
        self.forget_old_choice();
        if changed {
            self.messages_of = None;
            self.read_tab();
            self.read_margins();
        }
    }

    fn recall(&mut self) {
        let Some(view) = self.git.repositories.get_mut(self.git.shown) else { return };
        let typed = self.git.drafts.get(&view.root).to_owned();
        if let Some(text) = view.recall.older(&typed) {
            self.git.drafts.set(&view.root, text);
        }
    }

    fn read_margins(&mut self) {
        for file in self.margins.files() {
            self.read_margin(file);
        }
    }

    /// Lines that were chosen in a text that is no longer there.
    fn forget_old_choice(&mut self) {
        let change = self.file.as_ref().and_then(|file| self.view()?.file_changes.get(file));
        let ids = change.map(|change| (change.base.clone(), change.new.clone())).unwrap_or_default();
        if ids != self.chosen_in {
            self.chosen_in = ids;
            self.chosen = lines::Selection::default();
        }
    }

    // Where the person goes.

    pub fn show(&mut self, tab: Tab) {
        self.tab = tab;
        self.read_tab();
    }

    fn read_tab(&mut self) {
        match self.tab {
            Tab::History if self.view().is_some_and(|view| !view.graph.is_read()) => {
                let request = self.git.read_graph(self.git.shown, true);
                self.send(request);
            }
            Tab::Tags => self.read(Read::Tags),
            Tab::Worktrees => {
                self.read(Read::Worktrees);
                self.read(Read::Submodules);
            }
            Tab::Output => self.host.read_output(),
            _ => {}
        }
    }

    pub fn show_repository(&mut self, at: usize) {
        if at == self.git.shown || at >= self.git.repositories.len() {
            return;
        }
        self.git.shown = at;
        (self.file, self.conflict, self.history_of) = (None, None, None);
        (self.in_commit, self.compare_from, self.compared) = (None, None, None);
        self.rows.retain(|list, _| list == crate::changes::REPOSITORIES);
        self.forget_old_choice();
        self.read_tab();
    }

    pub fn show_file(&mut self, path: String, side: Side) {
        self.file = Some((path.clone(), side));
        self.tab = Tab::Difference;
        self.read(Read::FileChange { path, side });
        self.forget_old_choice();
    }

    pub fn show_conflict(&mut self, path: String) {
        self.conflict = Some(path.clone());
        self.tab = Tab::Conflict;
        // What was chosen in it stays.
        if self.view().is_some_and(|view| !view.merges.contains_key(&path)) {
            self.read(Read::Conflict { path });
        }
    }

    pub fn show_file_history(&mut self, path: String) {
        self.history_of = Some(path.clone());
        self.in_commit = None;
        self.tab = Tab::FileHistory;
        self.read(Read::FileHistory { path, skip: 0, limit: PAGE });
    }

    pub fn change(&mut self, change: handshake_git::Change) {
        let requests = self.git.change(self.git.shown, change);
        self.send(requests);
    }

    pub fn network(&mut self, action: handshake_git::Network) {
        let requests = self.git.network(self.git.shown, action);
        self.send(requests);
    }

    /// Ask what it would lose; the person answers on the page with the changes.
    pub fn risk(&mut self, risk: handshake_git::Risk) {
        let unsaved = self.host.unsaved();
        let requests = self.git.risk(self.git.shown, risk, &unsaved);
        self.send(requests);
    }
}

fn text_of(version: &Version) -> Result<&str, &'static str> {
    match version.state {
        TextState::Text => Ok(&version.text),
        TextState::Absent => Ok(""),
        TextState::Binary => Err("This file is no text."),
        TextState::TooLarge => Err("This file is too large to compare here."),
        TextState::Filtered => Err("Git keeps the text of this file elsewhere."),
    }
}

/// The path of a file in its repository, as Git writes it.
pub(crate) fn inside(root: &Path, file: &Path) -> Option<String> {
    let parts = |path: &Path| -> Vec<String> {
        let path = path.to_string_lossy().replace('\\', "/");
        path.trim_start_matches("//?/").split('/').filter(|part| !part.is_empty()).map(str::to_owned).collect()
    };
    let (root, file) = (parts(root), parts(file));
    (file.len() > root.len()).then(|| file[root.len()..].join("/"))
}

pub(crate) fn now() -> i64 {
    SystemTime::UNIX_EPOCH.elapsed().map_or(0, |since| since.as_secs() as i64)
}

pub(crate) fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

/// The changes go to the backend with the sign-in of the person, so a model cannot make them here.
pub(crate) fn only_person(by: Actor) -> Result<(), String> {
    match by {
        Actor::Person => Ok(()),
        Actor::Model => Err("Only a person can do this here. A model works with Git under its own name.".to_owned()),
    }
}

// Pieces of pages. `name` is the part of an id after "source-control.".

pub(crate) fn id(name: &str) -> String {
    format!("source-control.{name}")
}

pub(crate) fn button(name: &str, label: &str, disabled: Option<String>) -> Button {
    Button { id: id(name), label: label.to_owned(), name: label.to_owned(), ask: None, disabled, on: None }
}

pub(crate) fn text_button(name: &str, label: &str, question: &str, disabled: Option<String>) -> Button {
    let ask = Ask::Text { question: question.to_owned(), hint: String::new() };
    Button { ask: Some(ask), ..button(name, label, disabled) }
}

pub(crate) fn field(screen: &Screen, key: &'static str, name: &str, hint: &str) -> Block {
    Block::Field(Field {
        id: id(key),
        name: name.to_owned(),
        value: screen.fields.get(key).cloned().unwrap_or_default(),
        hint: hint.to_owned(),
        error: None,
    })
}

/// `shown`: how many rows are in view; 0 for all the room that is left.
pub(crate) fn list(screen: &Screen, list: &str, name: &str, rows: Vec<Row>, shown: usize) -> Block {
    let rows = Rc::new(rows);
    Block::List(List {
        id: list.to_owned(),
        name: name.to_owned(),
        rows: rows.len(),
        selected: (!rows.is_empty()).then(|| screen.row(list).min(rows.len() - 1)),
        shown,
        field: None,
        row: Rc::new(move |row| rows.get(row).cloned().unwrap_or_default()),
    })
}

pub(crate) fn row(words: impl IntoIterator<Item = (String, Look)>) -> Row {
    Row { words: words.into_iter().map(|(text, look)| Words::new(text, look)).collect(), ..Row::default() }
}

pub(crate) fn quiet(text: impl Into<String>) -> Block {
    Block::Text(Words::new(text, Look::Quiet))
}

pub(crate) fn short(commit: &str) -> &str {
    commit.get(..8).unwrap_or(commit)
}
