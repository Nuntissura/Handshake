//! What the rest of the window can ask.

use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use handshake_app_state_language_host::{By, Health, Shown};
use handshake_code_documents::{Actor, OpenFiles, TextDocument};
use handshake_code_editor_language_server::LspClient;
use handshake_code_editor_panels_model::same_lsp_document_uri;
use handshake_code_editor_selection::lines::word_around;
use handshake_code_trust::AccountTrust;
use handshake_messages::{Button, Messages, Weight};
use handshake_text_view_session::{Mark, MarkKind, TextView};
use lsp_types::WorkspaceEdit;
use tokio::runtime::Handle;

use crate::places::{before, position};
use crate::saving::Background;
use crate::state::{Arrived, Formatting, Renaming, State};
use crate::tabs::{Tab, Tabs};

/// Who says it, in the messages of the window.
const FROM: &str = "Languages";

/// What it needs of the window.
pub struct Home {
    pub files: OpenFiles,
    pub trust: AccountTrust,
    pub runtime: Handle,
    pub messages: Rc<RefCell<Messages>>,
    /// Asks for a frame, from any thread.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// What answers for a document. It has the text of now.
#[derive(Clone)]
pub struct Served {
    pub client: Arc<LspClient>,
    pub uri: String,
}

/// Something that is wrong, for the list. Line and column count from 1.
#[derive(Clone)]
pub(crate) struct Problem {
    pub path: PathBuf,
    pub kind: MarkKind,
    pub line: u32,
    pub column: u32,
    pub message: String,
}

struct Own {
    home: Home,
    state: RefCell<State>,
}

/// The languages of the open files. A clone is the same one. It stays on the thread of the window.
#[derive(Clone)]
pub struct Languages(Rc<Own>);

fn by_of(actor: Actor) -> By {
    if actor == Actor::Person { By::Person } else { By::Model }
}

impl Languages {
    pub fn new(home: Home) -> Self {
        Self(Rc::new(Own { home, state: RefCell::new(State::new()) }))
    }

    pub fn files(&self) -> &OpenFiles {
        &self.0.home.files
    }

    pub fn runtime(&self) -> &Handle {
        &self.0.home.runtime
    }

    pub fn wake(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::clone(&self.0.home.wake)
    }

    /// Says something to the person.
    pub fn tell(&self, text: impl Into<String>) {
        self.say(text.into(), Vec::new());
    }

    /// Something that the person decides above the list of problems.
    fn ask(&self, text: String, button: &str) {
        self.say(text, vec![Button { label: button.to_owned(), command: "show_problems" }]);
    }

    fn say(&self, text: String, buttons: Vec<Button>) {
        self.0.home.messages.borrow_mut().say(Weight::Info, FROM, text, buttons, Instant::now());
        (self.0.home.wake)();
    }

    fn tabs(&self) -> Tabs {
        Tabs::of(self.files(), Actor::Person)
    }

    /// Before each frame of a view, and right after a change of its text before a server is asked about it.
    pub fn frame(&self, view: &mut TextView) {
        let is_front = self.front().is_some_and(|front| Arc::ptr_eq(&front, view.document()));
        let wanted = if is_front { self.0.state.borrow_mut().format_selection.take() } else { None };
        if let Some(by) = wanted.filter(|_| !view.is_read_only()) {
            let selected = view.selections().cursors.primary().range();
            self.format(view.document(), Some(selected), by);
        }
        self.update();
    }

    /// The text of the file that the person works in.
    pub fn front(&self) -> Option<Arc<TextDocument>> {
        self.files().text(self.files().front()?)
    }

    /// What answers for this text. `None` when nothing does, or not yet: then ask again at the next frame.
    pub fn place(&self, document: &Arc<TextDocument>) -> Option<Served> {
        self.0.state.borrow().place(self.tabs().of_document(document)?)
    }

    /// How the help for the language of this text is doing. `None` while nobody is signed in, and for a text without a
    /// file.
    pub(crate) fn health(&self, document: &Arc<TextDocument>) -> Option<Health> {
        let state = self.0.state.borrow();
        Some(state.host()?.health(self.tabs().of_document(document)?.language()))
    }

    /// Why nothing answers for this text: nobody signed in, a folder that is not trusted, or nothing for its language.
    /// `None` when something does.
    pub fn why_not(&self, document: &Arc<TextDocument>) -> Option<String> {
        if self.place(document).is_some() {
            return None;
        }
        Some(match self.health(document) {
            Some(health) => health.sentence(document.language().label),
            None if document.path().is_none() => "Save this text in a file first.".to_owned(),
            None => "Sign in first: which folders are trusted belongs to your account.".to_owned(),
        })
    }

    /// An edit that began in this text, such as a quick fix. It is shown first and can be undone as one.
    pub fn want_edit(&self, document: &Arc<TextDocument>, label: String, edit: WorkspaceEdit) {
        let tabs = self.tabs();
        if let (Some(tab), Some(host)) = (tabs.of_document(document), self.0.state.borrow_mut().host_mut()) {
            host.want_edit(&tab.id, label, edit);
        }
        (self.0.home.wake)();
    }

    /// The same for an edit that did not begin in an open text, such as after a file moved in `folder`.
    pub fn want_edit_for(&self, folder: &Path, label: String, edit: WorkspaceEdit) {
        if let Some(host) = self.0.state.borrow_mut().host_mut() {
            host.want_edit_for(folder, label, edit);
        }
        (self.0.home.wake)();
    }

    /// Goes up when a server says that its colours, hints or use counts may be outdated: ask again then.
    pub fn refreshes(&self) -> u64 {
        self.0.state.borrow().host().map_or(0, |host| host.refreshes())
    }

    /// Programs of Handshake were installed or removed.
    pub fn look_again(&self) {
        if let Some(host) = self.0.state.borrow_mut().host_mut() {
            host.look_again();
        }
    }

    /// Gives the texts of now to their servers, and takes in what came meanwhile. Call it also when no text is in view.
    pub fn update(&self) {
        let news = self.0.state.borrow_mut().update(&self.0.home);
        if !news.moved.is_empty() {
            self.files().moved(&news.moved);
        }
        news.told.into_iter().for_each(|told| self.tell(told));
        news.saves.into_iter().for_each(|save| save());
        if let Some(folder) = news.question {
            let folder = folder.display();
            self.ask(format!("Do you trust the files in {folder}? Until you answer, no program starts for them."), "Answer");
        }
        if let Some(label) = news.offer {
            self.ask(format!("{label}: look at the changes before they are made."), "Show the Changes");
        }
    }

    // Trust and edits. Only the page calls these.

    pub(crate) fn question(&self) -> Option<PathBuf> {
        self.0.state.borrow().host()?.question().map(Path::to_owned)
    }

    pub(crate) fn decide(&self, folder: &Path, decision: Option<bool>, by: Actor) -> Result<(), String> {
        self.0.state.borrow_mut().host_mut().map_or(Ok(()), |host| host.decide(folder, decision, by_of(by)))
    }

    pub(crate) fn ask_again(&self, language: &str) {
        if let Some(host) = self.0.state.borrow_mut().host_mut() {
            host.ask_again(language);
        }
    }

    pub(crate) fn try_again(&self, language: &str) {
        if let Some(host) = self.0.state.borrow().host() {
            host.try_again(language);
        }
    }

    pub(crate) fn shown(&self) -> Option<Shown> {
        self.0.state.borrow().host()?.shown().cloned()
    }

    /// Makes the shown edit. `without` are the places that stay as they are.
    pub(crate) fn make(&self, without: &[(usize, usize)], by: Actor) -> Result<(), String> {
        let (tabs, mut state) = (self.tabs(), self.0.state.borrow_mut());
        let Some(host) = state.host_mut() else { return Ok(()) };
        host.answer_without(without, by_of(by), &tabs)?;
        state.by = by;
        Ok(())
    }

    pub(crate) fn cancel(&self, by: Actor) -> Result<(), String> {
        let (tabs, mut state) = (self.tabs(), self.0.state.borrow_mut());
        state.host_mut().map_or(Ok(()), |host| host.answer(false, by_of(by), &tabs))
    }

    pub(crate) fn can_undo(&self) -> Option<String> {
        self.0.state.borrow().host()?.can_undo().map(str::to_owned)
    }

    pub(crate) fn undo(&self, by: Actor) -> Result<(), String> {
        let (tabs, mut state) = (self.tabs(), self.0.state.borrow_mut());
        let Some(host) = state.host_mut() else { return Ok(()) };
        host.undo(&tabs)?;
        state.by = by;
        Ok(())
    }

    // Problems.

    /// Of the open files first, in the order of their tabs.
    pub(crate) fn problems(&self) -> Vec<Problem> {
        let tabs = self.tabs();
        let mut all: Vec<Problem> = tabs.all.iter().flat_map(problems_of).collect();
        let is_open = |uri: &str| tabs.all.iter().any(|tab| tab.uri().is_some_and(|own| same_lsp_document_uri(&own, uri)));
        let state = self.0.state.borrow();
        let elsewhere = state.elsewhere.iter().filter(|((_, uri), _)| !is_open(uri));
        all.extend(elsewhere.flat_map(|(_, problems)| problems.iter().cloned()));
        all
    }

    /// Goes to the problem after the cursor, or before it with `back`; after the last one to the first.
    pub(crate) fn go_to_problem(&self, back: bool) -> bool {
        let all = self.problems();
        let front = self.front();
        let path = front.as_ref().and_then(|front| front.path());
        let here = |problem: &Problem| path.as_ref() == Some(&problem.path);
        let now = front.map_or((1, 1), |front| {
            let (line, before) = before(&front.text().0, self.caret());
            (line as u32 + 1, before.chars().count() as u32 + 1)
        });
        let place = |problem: &Problem| (problem.line, problem.column);
        let next = if back {
            let before = all.iter().rposition(|problem| here(problem) && place(problem) < now);
            let file_before = || all.iter().position(here).and_then(|first| first.checked_sub(1));
            before.or_else(file_before).or(all.len().checked_sub(1))
        } else {
            let after = all.iter().position(|problem| here(problem) && place(problem) > now);
            let file_after = || all.iter().rposition(here).map(|last| last + 1).filter(|next| *next < all.len());
            after.or_else(file_after).or(Some(0))
        };
        let Some(problem) = next.and_then(|next| all.get(next)) else { return false };
        self.files().open(&problem.path, Some(problem.line), Some(problem.column));
        true
    }

    /// The main cursor in the file in front.
    fn caret(&self) -> usize {
        let front = self.files().front();
        front.and_then(|front| self.files().cursors(front).first().copied()).unwrap_or_default()
    }

    // Formatting.

    /// Formats the whole text, or `range`, as soon as its server is there.
    pub fn format(&self, document: &Arc<TextDocument>, range: Option<Range<usize>>, by: Actor) {
        self.0.state.borrow_mut().formatting.push(Formatting { document: Arc::clone(document), range, by });
        (self.0.home.wake)();
    }

    /// Something for the next update.
    pub(crate) fn in_background(&self, put: impl FnOnce(&mut Background)) {
        put(&mut self.0.state.borrow_mut().background);
        (self.0.home.wake)();
    }

    /// The view in front knows what is selected.
    pub(crate) fn format_selection(&self, by: Actor) {
        self.0.state.borrow_mut().format_selection = Some(by);
        (self.0.home.wake)();
    }

    // Renaming.

    /// The name at the cursor is going to get another one. The answer is what it is called now.
    pub(crate) fn begin_rename(&self) -> Option<String> {
        let document = self.front()?;
        let (text, revision) = document.text();
        let word = word_around(self.caret(), &text);
        let old = text.byte_slice_to_string(word.clone());
        if old.is_empty() {
            return None;
        }
        self.0.state.borrow_mut().renaming = Some(Renaming { document, revision, at: word.start, old: old.clone() });
        Some(old)
    }

    pub(crate) fn rename(&self, new: &str) -> Result<(), String> {
        let (tabs, state) = (self.tabs(), self.0.state.borrow());
        let renaming = state.renaming.as_ref().ok_or("This name is no longer there.")?;
        let (text, revision) = renaming.document.text();
        if revision != renaming.revision {
            return Err("The text changed meanwhile. Close this and begin again.".to_owned());
        }
        let tab = tabs.of_document(&renaming.document).ok_or("This file is closed.")?;
        let host = state.host().ok_or("Sign in first: which folders are trusted belongs to your account.")?;
        let Some(Served { client, uri }) = state.place(tab) else {
            return Err(host.health(tab.language()).sentence(tab.document.language().label));
        };
        let at = position(&text, renaming.at);
        let (id, label) = (tab.id.clone(), format!("Rename {} to {new}", renaming.old));
        let (sender, wake, new) = (state.sender.clone(), self.wake(), new.to_owned());
        self.runtime().spawn(async move {
            let edit = client.rename(&uri, at, &new).await;
            // Nobody listens any more when the app ends.
            let _ = sender.send(Arrived::Renamed { id, label, edit });
            wake();
        });
        Ok(())
    }
}

fn problems_of(tab: &Tab) -> Vec<Problem> {
    let (text, _) = tab.document.text();
    let marks = tab.document.marks(0..text.len_bytes()).into_iter().filter(|mark| mark.kind != MarkKind::Spelling);
    let problem = |mark: Mark| {
        let (line, before) = before(&text, mark.range.start);
        Problem {
            path: tab.path.clone(),
            kind: mark.kind,
            line: line as u32 + 1,
            column: before.chars().count() as u32 + 1,
            message: mark.message,
        }
    };
    let mut all: Vec<Problem> = marks.map(problem).collect();
    all.sort_by_key(|problem| (problem.line, problem.column));
    all
}
