//! The language host of the signed-in person, and what came from the servers.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, PoisonError};

use handshake_app_state_language_host::{Health, LanguageHost, TrustedFolders};
use handshake_code_documents::{Actor, TextDocument};
use handshake_code_editor_language_server::{FormattingOptions, LspClient, LspError, LspRange, LspTextEdit};
use handshake_code_editor_panels_model::{path_from_lsp_uri, same_lsp_document_uri};
use handshake_text_view_session::{Mark, MarkKind, TextBuffer};
use lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Url, WorkspaceEdit};
use tokio::sync::broadcast::error::RecvError;

use crate::languages::{Home, Problem, Served};
use crate::places::{before, position, range};
use crate::saving::Background;
use crate::tabs::{Tab, Tabs};

const KINDS: [MarkKind; 4] = [MarkKind::Error, MarkKind::Warning, MarkKind::Information, MarkKind::Hint];

/// The language whose server it is from, the address of the file, and the version of the text that it is about.
type Report = (String, String, Option<i64>);

pub(crate) struct Formatting {
    pub document: Arc<TextDocument>,
    pub range: Option<Range<usize>>,
    pub by: Actor,
}

pub(crate) enum Arrived {
    Formatted { job: Formatting, text: TextBuffer, revision: u64, edits: Result<Vec<LspTextEdit>, LspError> },
    Renamed { id: String, label: String, edit: Result<WorkspaceEdit, LspError> },
}

/// The name that gets another one.
pub(crate) struct Renaming {
    pub document: Arc<TextDocument>,
    pub revision: u64,
    pub at: usize,
    pub old: String,
}

/// What the window has to do after [`State::update`].
#[derive(Default)]
pub(crate) struct News {
    pub told: Vec<String>,
    /// What an edit moved or deleted.
    pub moved: Vec<(PathBuf, Option<PathBuf>)>,
    /// Whether this folder is trusted. Given once.
    pub question: Option<PathBuf>,
    /// The name of an edit that waits for a yes. Given once.
    pub offer: Option<String>,
    /// Saves that go on, once the state is no longer held.
    pub saves: Vec<Box<dyn FnOnce()>>,
}

pub(crate) struct State {
    host: Option<(Arc<TrustedFolders>, LanguageHost)>,
    /// The clients that are listened to, by language.
    heard: BTreeMap<String, Arc<LspClient>>,
    reports: Arc<Mutex<Vec<Report>>>,
    /// What is wrong in files that are not open, by language and address.
    pub elsewhere: BTreeMap<(String, String), Vec<Problem>>,
    pub sender: mpsc::Sender<Arrived>,
    arrived: mpsc::Receiver<Arrived>,
    /// These wait for their server.
    pub formatting: Vec<Formatting>,
    pub format_selection: Option<Actor>,
    pub background: Background,
    pub renaming: Option<Renaming>,
    /// The files that were being saved.
    saving: BTreeSet<String>,
    asked: Option<PathBuf>,
    offered: bool,
    /// Who agreed to the last edit, or undid it.
    pub by: Actor,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(host) = self.host_mut() {
            host.shutdown();
        }
    }
}

fn in_words(problem: &Diagnostic) -> String {
    let code = problem.code.as_ref().map(|code| match code {
        NumberOrString::Number(number) => number.to_string(),
        NumberOrString::String(text) => text.clone(),
    });
    let from: Vec<String> = problem.source.iter().cloned().chain(code).collect();
    if from.is_empty() { problem.message.clone() } else { format!("{} ({})", problem.message, from.join(" ")) }
}

fn kind_of(problem: &Diagnostic) -> MarkKind {
    match problem.severity {
        Some(DiagnosticSeverity::WARNING) => MarkKind::Warning,
        Some(DiagnosticSeverity::INFORMATION) => MarkKind::Information,
        Some(DiagnosticSeverity::HINT) => MarkKind::Hint,
        _ => MarkKind::Error,
    }
}

/// An empty place gets the letter after it, or the one before it at the end of a line, so that there is something to see.
fn visible(text: &TextBuffer, place: Range<usize>) -> Range<usize> {
    if !place.is_empty() {
        return place;
    }
    let (line, before) = before(text, place.start);
    let end = text.line_to_byte(line + 1).unwrap_or(text.len_bytes());
    let after = text.byte_slice_to_string(place.start..end);
    match after.chars().next().filter(|letter| !matches!(letter, '\n' | '\r')) {
        Some(letter) => place.start..place.start + letter.len_utf8(),
        None => place.start - before.chars().next_back().map_or(0, char::len_utf8)..place.start,
    }
}

fn clear_marks(document: &TextDocument) {
    for kind in KINDS {
        // Refused when the text changes at this moment; the next report replaces them then.
        let _ = document.set_marks(kind, document.revision(), Vec::new());
    }
}

impl State {
    pub fn new() -> Self {
        let (sender, arrived) = mpsc::channel();
        Self {
            host: None,
            heard: BTreeMap::new(),
            reports: Arc::default(),
            elsewhere: BTreeMap::new(),
            sender,
            arrived,
            formatting: Vec::new(),
            format_selection: None,
            background: Background::default(),
            renaming: None,
            saving: BTreeSet::new(),
            asked: None,
            offered: false,
            by: Actor::Person,
        }
    }

    /// `None` while nobody is signed in.
    pub fn host(&self) -> Option<&LanguageHost> {
        self.host.as_ref().map(|(_, host)| host)
    }

    pub fn host_mut(&mut self) -> Option<&mut LanguageHost> {
        self.host.as_mut().map(|(_, host)| host)
    }

    pub fn place(&self, tab: &Tab) -> Option<Served> {
        let client = self.host()?.client(tab.language())?;
        let uri = tab.uri()?;
        let version = i64::try_from(tab.document.revision()).ok()?;
        client.has_version(&uri, version).then_some(Served { client, uri })
    }

    pub fn update(&mut self, home: &Home) -> News {
        let mut news = News::default();
        let mut tabs = Tabs::of(&home.files, self.by);
        self.follow_account(home, &tabs);
        let Some(host) = self.host_mut() else {
            news.saves = self.background.give_up();
            if !std::mem::take(&mut self.formatting).is_empty() {
                let why = "Sign in to format texts: which folders are trusted belongs to your account.";
                news.told.push(why.to_owned());
            }
            return news;
        };
        host.update(&mut tabs, &home.files.folders());
        news.told = host.take_told();
        news.moved = std::mem::take(&mut tabs.moved);
        self.hear(home, &tabs);
        self.notice_saves(&tabs);
        self.take_reports(&tabs);
        self.take_arrived(&tabs, &mut news.told);
        self.start_formatting(home, &tabs, &mut news.told);
        let mut background = std::mem::take(&mut self.background);
        news.saves = background.update(home, &tabs, self);
        self.background = background;
        let Some(host) = self.host() else { return news };
        let (question, shown) = (host.question().map(Path::to_owned), host.shown().map(|shown| shown.label.clone()));
        if self.asked != question {
            self.asked.clone_from(&question);
            news.question = question;
        }
        let offered = std::mem::replace(&mut self.offered, shown.is_some());
        news.offer = shown.filter(|_| !offered);
        news
    }

    /// What is trusted belongs to the account, so each has its own servers.
    fn follow_account(&mut self, home: &Home, tabs: &Tabs) {
        let trust = home.trust.now();
        let same = match (&self.host, &trust) {
            (Some((known, _)), Some(now)) => Arc::ptr_eq(known, now),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        if let Some((_, mut host)) = self.host.take() {
            // The goodbye of the servers takes a moment.
            home.runtime.spawn_blocking(move || host.shutdown());
        }
        self.heard.clear();
        self.elsewhere.clear();
        self.formatting.clear();
        self.renaming = None;
        self.asked = None;
        tabs.all.iter().for_each(|tab| clear_marks(&tab.document));
        self.host = trust.map(|trust| {
            let host = LanguageHost::new(Arc::clone(&trust), home.runtime.clone(), Arc::clone(&home.wake));
            (trust, host)
        });
    }

    /// Listens to each new client, and forgets what those said that ended.
    fn hear(&mut self, home: &Home, tabs: &Tabs) {
        let Some((_, host)) = &self.host else { return };
        self.heard.retain(|language, known| {
            let goes_on = host.client(language).is_some_and(|client| Arc::ptr_eq(&client, known));
            if !goes_on {
                self.elsewhere.retain(|(of, _), _| of != language);
                tabs.all.iter().filter(|tab| tab.language() == language).for_each(|tab| clear_marks(&tab.document));
            }
            goes_on
        });
        for language in tabs.all.iter().map(Tab::language) {
            let Some(client) = host.client(language).filter(|_| !self.heard.contains_key(language)) else { continue };
            let mut news = client.subscribe_diagnostics();
            let (reports, wake) = (Arc::clone(&self.reports), Arc::clone(&home.wake));
            self.heard.insert(language.to_owned(), client);
            home.runtime.spawn(async move {
                loop {
                    match news.recv().await {
                        Ok(report) => {
                            let report = (language.to_owned(), report.uri, report.version);
                            reports.lock().unwrap_or_else(PoisonError::into_inner).push(report);
                            wake();
                        }
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => break,
                    }
                }
            });
        }
    }

    /// Some servers check a project only after a save.
    fn notice_saves(&mut self, tabs: &Tabs) {
        let Some((_, host)) = &self.host else { return };
        let now: BTreeSet<String> = tabs.all.iter().filter(|tab| tab.info.saving).map(|tab| tab.id.clone()).collect();
        for id in self.saving.difference(&now) {
            if tabs.find(id).is_some_and(|tab| tab.info.problem.is_none()) {
                host.saved(id);
            }
        }
        self.saving = now;
    }

    fn take_reports(&mut self, tabs: &Tabs) {
        let reports = std::mem::take(&mut *self.reports.lock().unwrap_or_else(PoisonError::into_inner));
        for (language, uri, version) in reports {
            let Some(client) = self.heard.get(&language) else { continue };
            let problems = client.diagnostics(&uri);
            let open = tabs.all.iter().find(|tab| tab.uri().is_some_and(|own| same_lsp_document_uri(&own, &uri)));
            if let Some(tab) = open {
                show_marks(&tab.document, version, &problems);
                continue;
            }
            let Some(path) = Url::parse(&uri).ok().as_ref().and_then(path_from_lsp_uri) else { continue };
            if problems.is_empty() {
                self.elsewhere.remove(&(language, uri));
                continue;
            }
            let problem = |problem: &Diagnostic| Problem {
                path: path.clone(),
                kind: kind_of(problem),
                line: problem.range.start.line + 1,
                column: problem.range.start.character + 1,
                message: in_words(problem),
            };
            self.elsewhere.insert((language, uri), problems.iter().map(problem).collect());
        }
    }

    fn take_arrived(&mut self, tabs: &Tabs, told: &mut Vec<String>) {
        while let Ok(arrived) = self.arrived.try_recv() {
            match arrived {
                Arrived::Renamed { label, edit: Err(error), .. } => told.push(format!("{label}: {error}")),
                Arrived::Renamed { id, label, edit: Ok(edit) } => {
                    self.renaming = None;
                    if let Some(host) = self.host_mut() {
                        host.want_edit(&id, label, edit);
                    }
                }
                Arrived::Formatted { job, text, revision, edits } => {
                    let name = tabs.of_document(&job.document).map_or("The text", |tab| tab.info.name.as_str());
                    match edits {
                        Ok(edits) => if !put_edits(&job.document, job.by, "Format", &text, revision, edits) {
                            told.push(format!("{name} was not formatted, because its text changed meanwhile."));
                        }
                        Err(error) => told.push(format!("{name} was not formatted: {error}")),
                    }
                }
            }
        }
    }

    fn start_formatting(&mut self, home: &Home, tabs: &Tabs, told: &mut Vec<String>) {
        for job in std::mem::take(&mut self.formatting) {
            let (Some(tab), Some(host)) = (tabs.of_document(&job.document), self.host()) else { continue };
            let language = job.document.language().label;
            let health = host.health(tab.language());
            if matches!(health, Health::Nothing(_) | Health::NotTrusted { .. } | Health::Down { .. }) {
                told.push(format!("{} was not formatted. {}", tab.info.name, health.sentence(language)));
                continue;
            }
            let Some(Served { client, uri }) = self.place(tab).filter(|served| !served.client.is_initializing()) else {
                self.formatting.push(job);
                continue;
            };
            let can = match job.range {
                Some(_) => client.supports_document_range_formatting(),
                None => client.supports_document_formatting(),
            };
            if !can {
                let what = if job.range.is_some() { "a part of a text" } else { "a text" };
                told.push(format!("The program for {language} cannot format {what}."));
                continue;
            }
            let ((text, revision), indent) = (tab.document.text(), tab.document.indent());
            let part = job.range.as_ref().map(|range| {
                LspRange::from_lsp(lsp_types::Range::new(position(&text, range.start), position(&text, range.end)))
            });
            let options = FormattingOptions { tab_size: indent.width as u32, insert_spaces: indent.spaces };
            let (sender, wake) = (self.sender.clone(), Arc::clone(&home.wake));
            home.runtime.spawn(async move {
                let edits = client.format_text(&uri, &text.to_string(), part, options).await;
                // Nobody listens any more when the app ends.
                let _ = sender.send(Arrived::Formatted { job, text, revision, edits });
                wake();
            });
        }
    }
}

fn show_marks(document: &TextDocument, version: Option<i64>, problems: &[Diagnostic]) {
    let (text, revision) = document.text();
    // One about an older text: the marks moved along with the text, and a new report comes.
    if version.is_some_and(|version| u64::try_from(version).ok() != Some(revision)) {
        return;
    }
    for kind in KINDS {
        let mark = |problem: &Diagnostic| Mark {
            range: visible(&text, range(&text, problem.range)),
            kind,
            message: in_words(problem),
        };
        let marks = problems.iter().filter(|problem| kind_of(problem) == kind).map(mark);
        // Refused when the text changed just now; then too a new report comes.
        let _ = document.set_marks(kind, revision, marks.collect());
    }
}

/// False when the text is no longer the one that the edits are for.
pub(crate) fn put_edits(
    document: &TextDocument,
    by: Actor,
    label: &'static str,
    text: &TextBuffer,
    revision: u64,
    edits: Vec<LspTextEdit>,
) -> bool {
    let mut edits: Vec<_> = edits.into_iter().map(|edit| (range(text, edit.range.to_lsp()), edit.new_text)).collect();
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    edits.is_empty() || document.change(by, label, revision, &edits).is_ok()
}
