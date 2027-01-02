use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use handshake_code_editor_language_server::{
    EditorHost, FolderTrust, LspClient, LspServerConfig, MessageLevel, Places, Progress, ServerEvent, ServerState,
};
use handshake_code_editor_panels_model::{path_from_lsp_uri, same_lsp_document_uri};
use handshake_code_editor_workspace_edit::{Applied, Failure, Plan};
use lsp_types::{FileEvent, Url, WorkspaceEdit};
use tokio::runtime::Handle;

use crate::edits::{Edits, Shown, Wanted};
use crate::servers::{Effect, Servers};
use crate::{By, Document, Health, TrustedFolders, Wake};

/// The code documents in the tabs of the app.
pub trait Editor {
    fn documents(&self) -> Vec<Document>;
    /// The `file:` address of its file.
    fn uri(&self, id: &str) -> Option<String>;
    fn text(&self, id: &str) -> String;
    fn is_unsaved(&self, id: &str) -> bool;
    /// As one step of its undo. False, and nothing changes, when the text is no longer `before`.
    fn put_text(&mut self, id: &str, before: &str, after: &str, label: &str) -> bool;
    /// The file of a tab without unsaved changes is at another place now, or in the Recycle Bin.
    fn moved(&mut self, from: &Path, to: Option<&Path>);
}

pub(crate) enum Answer {
    Found(String, LspServerConfig),
    Event(ServerEvent),
    /// A server did something that shows in its state.
    Changed,
    Planned(Result<Plan, String>),
    Applied(Result<Applied, Failure>),
    Undone(Result<(), Failure>),
}

/// Work away from the thread of the window.
#[derive(Clone)]
pub(crate) struct Tasks {
    runtime: Handle,
    answers: mpsc::Sender<Answer>,
    wake: Wake,
}

impl Tasks {
    fn say(&self, answer: Answer) {
        // Nobody listens any more when the app ends.
        let _ = self.answers.send(answer);
        (self.wake)();
    }

    pub(crate) fn blocking(&self, work: impl FnOnce() -> Answer + Send + 'static) {
        let tasks = self.clone();
        self.runtime.spawn_blocking(move || tasks.say(work()));
    }
}

/// What the servers say comes in here.
struct Ear(Mutex<Tasks>);

impl EditorHost for Ear {
    fn event(&self, event: ServerEvent) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).say(Answer::Event(event));
    }

    fn changes_files(&self) -> bool {
        true
    }
}

struct Served {
    client: Arc<LspClient>,
    command: String,
}

pub struct LanguageHost {
    trust: Arc<TrustedFolders>,
    tasks: Tasks,
    answers: mpsc::Receiver<Answer>,
    ear: Arc<Ear>,
    servers: Servers,
    served: BTreeMap<String, Served>,
    /// What is missing for a language that nothing serves.
    missing: BTreeMap<String, String>,
    /// The addresses under which the servers know the documents.
    uris: BTreeMap<String, String>,
    /// The folders that are open in the app.
    opened: Vec<PathBuf>,
    /// The folder to ask about, and those that the person did not want to answer for now.
    question: Option<PathBuf>,
    later: Vec<PathBuf>,
    edits: Edits,
    work: BTreeMap<String, Progress>,
    told: Vec<String>,
    refreshes: u64,
    ending: Vec<JoinHandle<()>>,
}

impl LanguageHost {
    pub fn new(trust: Arc<TrustedFolders>, runtime: Handle, wake: Wake) -> Self {
        let (sender, answers) = mpsc::channel();
        let tasks = Tasks { runtime, answers: sender, wake };
        Self {
            trust,
            ear: Arc::new(Ear(Mutex::new(tasks.clone()))),
            tasks,
            answers,
            servers: Servers::default(),
            served: BTreeMap::new(),
            missing: BTreeMap::new(),
            uris: BTreeMap::new(),
            opened: Vec::new(),
            question: None,
            later: Vec::new(),
            edits: Edits::default(),
            work: BTreeMap::new(),
            told: Vec::new(),
            refreshes: 0,
            ending: Vec::new(),
        }
    }

    /// For the other parts that start programs for a project: tasks, tests, debuggers.
    pub fn trust(&self) -> Arc<TrustedFolders> {
        Arc::clone(&self.trust)
    }

    /// Gives the documents to their servers and takes in what came meanwhile. Without news it costs next to nothing.
    pub fn update(&mut self, editor: &mut dyn Editor, opened: &[PathBuf]) {
        if self.opened != opened {
            self.opened = opened.to_vec();
        }
        let mut news = false;
        while let Ok(answer) = self.answers.try_recv() {
            news = true;
            self.take(answer, editor);
        }
        for effect in self.servers.update(&editor.documents()) {
            news = true;
            self.carry_out(effect, editor);
        }
        self.edits.go_on(editor, &self.trust, &self.tasks);
        // One that was put stays until the answer.
        if news && (self.question.is_none() || self.served.is_empty()) {
            self.question = self.find_question();
        }
    }

    fn take(&mut self, answer: Answer, editor: &mut dyn Editor) {
        match answer {
            Answer::Found(language, config) => {
                if !self.servers.found(&language, config.is_configured()) {
                    return;
                }
                if config.is_configured() {
                    let command = config.command.clone();
                    let trust: Arc<dyn FolderTrust> = Arc::clone(&self.trust) as _;
                    let client = Arc::new(LspClient::with_host(config, trust, Arc::clone(&self.ear) as _));
                    self.served.insert(language, Served { client, command });
                } else {
                    self.missing.insert(language, config.command);
                }
            }
            Answer::Event(ServerEvent::EditProposed(proposal)) => {
                let is_now = |(uri, version): &(String, i64)| {
                    let mut known = self.uris.iter().filter(|(_, known)| same_lsp_document_uri(uri, known));
                    known.any(|(id, _)| {
                        let sent = self.servers.sent(id).map(|sent| sent.version);
                        let now = editor.documents().into_iter().find(|document| document.id == *id);
                        sent.is_some() && sent == now.map(|now| now.version) && sent.map(number) == Some(*version)
                    })
                };
                if !proposal.versions.iter().all(is_now) {
                    self.told.push(format!("{}: the text changed meanwhile, so nothing was done.", proposal.server.name));
                    proposal.refused("The text changed meanwhile.");
                    return;
                }
                let label = proposal.label.clone().unwrap_or_else(|| format!("Change by {}", proposal.server.name));
                let (edit, root) = (proposal.edit.clone(), proposal.server.root.clone());
                let folder = self.trusted_above(&root).unwrap_or(root);
                self.edits.want(Wanted { label, edit, folder, proposal: Some(proposal) });
            }
            Answer::Event(ServerEvent::Progress(progress)) => {
                let key = format!("{} {} {}", progress.server.name, progress.server.root.display(), progress.token);
                match self.work.get_mut(&key) {
                    _ if progress.done => drop(self.work.remove(&key)),
                    Some(known) => {
                        known.message = progress.message.or(known.message.take());
                        known.percentage = progress.percentage.or(known.percentage);
                    }
                    None => drop(self.work.insert(key, progress)),
                }
            }
            Answer::Event(ServerEvent::Ended(server)) => self.work.retain(|_, work| work.server != server),
            Answer::Event(ServerEvent::Message { server, level: MessageLevel::Error | MessageLevel::Warning, text }) => {
                self.told.push(format!("{}: {text}", server.name));
            }
            Answer::Event(ServerEvent::Refresh(_)) => self.refreshes += 1,
            Answer::Event(_) | Answer::Changed => {}
            Answer::Planned(plan) => self.told.extend(self.edits.planned(plan, editor)),
            Answer::Applied(applied) => {
                let (told, changes) = self.edits.applied(applied, editor, &self.tasks);
                self.told.push(told);
                self.files_changed(&changes);
            }
            Answer::Undone(outcome) => {
                let (told, changes) = self.edits.undone(outcome, editor);
                self.told.extend(told);
                self.files_changed(&changes);
            }
        }
    }

    fn carry_out(&mut self, effect: Effect, editor: &dyn Editor) {
        match effect {
            Effect::Find(language) => {
                self.missing.remove(&language);
                let places = Places::of_this_computer(self.opened.clone());
                self.tasks.blocking(move || {
                    let config = LspServerConfig::for_language(&language, &places);
                    Answer::Found(language, config)
                });
            }
            Effect::End(language) => self.end(&language),
            Effect::Send(document) => {
                let (Some(served), Some(uri)) = (self.served.get(&document.language), editor.uri(&document.id)) else {
                    return;
                };
                self.uris.insert(document.id.clone(), uri.clone());
                let (client, tasks, text) = (Arc::clone(&served.client), self.tasks.clone(), editor.text(&document.id));
                let generation = client.reserve_document_sync_generation();
                self.tasks.runtime.spawn(async move {
                    let version = number(document.version);
                    client.sync_document_generation(generation, &uri, &document.language, version, &text, false).await;
                    tasks.say(Answer::Changed);
                });
            }
            Effect::Close { id, language } => {
                if let (Some(served), Some(uri)) = (self.served.get(&language), self.uris.remove(&id)) {
                    let client = Arc::clone(&served.client);
                    let generation = client.reserve_document_sync_generation();
                    self.tasks.runtime.spawn(async move { client.close_document_generation(generation, &uri).await });
                }
            }
        }
    }

    /// Away from the window, because a server gets some time to end.
    fn end(&mut self, language: &str) {
        self.ending.retain(|thread| !thread.is_finished());
        let Some(served) = self.served.remove(language) else { return };
        let thread = std::thread::Builder::new().name("language-server-end".to_owned());
        let client = Arc::clone(&served.client);
        match thread.spawn(move || client.shutdown_for_host()) {
            Ok(thread) => self.ending.push(thread),
            Err(_) => served.client.shutdown_for_host(),
        }
    }

    /// Ends all servers and waits for that. Call it while the runtime still runs.
    pub fn shutdown(&mut self) {
        for language in self.served.keys().cloned().collect::<Vec<_>>() {
            self.end(&language);
        }
        for thread in std::mem::take(&mut self.ending) {
            let _ = thread.join();
        }
    }

    // For the tabs and the status bar.

    /// What serves a language, for the editor of a document.
    pub fn client(&self, language: &str) -> Option<Arc<LspClient>> {
        self.served.get(language).map(|served| Arc::clone(&served.client))
    }

    pub fn clients(&self) -> Vec<Arc<LspClient>> {
        self.served.values().map(|served| Arc::clone(&served.client)).collect()
    }

    pub fn health(&self, language: &str) -> Health {
        if let Some(served) = self.served.get(language) {
            let servers = served.client.status();
            let mut work = self.work.values().filter(|work| servers.iter().any(|known| known.server == work.server));
            return Health::of(&served.client, &served.command, work.next_back().map(in_words));
        }
        self.missing.get(language).map_or(Health::Looking, |wanted| Health::Nothing(wanted.clone()))
    }

    /// What the person should read, once.
    pub fn take_told(&mut self) -> Vec<String> {
        std::mem::take(&mut self.told)
    }

    /// Goes up when a server says that its colours, hints or use counts may be outdated.
    pub fn refreshes(&self) -> u64 {
        self.refreshes
    }

    /// After every save: some servers check a project only then.
    pub fn saved(&self, id: &str) {
        if let (Some(uri), Some(sent)) = (self.uris.get(id), self.servers.sent(id)) {
            if let Some(served) = self.served.get(&sent.language) {
                served.client.document_saved(uri);
            }
        }
    }

    pub fn files_changed(&self, changes: &[FileEvent]) {
        if !changes.is_empty() {
            self.served.values().for_each(|served| served.client.files_changed(changes));
        }
    }

    /// Programs were installed or removed. What is served already goes on as it is.
    pub fn look_again(&mut self) {
        self.servers.look_again(|language| !self.served.contains_key(language));
        (self.tasks.wake)();
    }

    /// The person wants a server that ended too often to start again.
    pub fn try_again(&self, language: &str) {
        if let Some(client) = self.client(language) {
            let tasks = self.tasks.clone();
            self.tasks.runtime.spawn(async move {
                client.try_again().await;
                tasks.say(Answer::Changed);
            });
        }
    }

    // Trust.

    /// "Do you trust the files in this folder?" Ask only a person. Until the answer no program starts for it.
    pub fn question(&self) -> Option<&Path> {
        self.question.as_deref()
    }

    /// The answer, or a later change of mind about any folder. `None`: not now, it is asked again in the next run or
    /// with [`ask_again`](Self::ask_again).
    pub fn decide(&mut self, folder: &Path, decision: Option<bool>, by: By) -> Result<(), String> {
        if by == By::Model {
            return Err("Only a person can say which folders are trusted.".to_owned());
        }
        if self.question.as_deref() == Some(folder) {
            self.question = None;
        }
        let was = self.trust.is_trusted(folder);
        match decision {
            None if self.trust.decision(folder).is_none() => {
                self.later.push(folder.to_owned());
                return Ok(());
            }
            decision => {
                let kept = self.trust.decide(folder, decision);
                if let Err(error) = kept {
                    let folder = folder.display();
                    self.told.push(format!("The answer about {folder} counts until Handshake closes: {error}"));
                }
            }
        }
        match (was, self.trust.is_trusted(folder)) {
            (false, true) => self.served.keys().for_each(|language| self.try_again(language)),
            // What runs for it must stop.
            (true, false) => {
                for language in self.served.keys().cloned().collect::<Vec<_>>() {
                    self.end(&language);
                }
                self.uris.clear();
                self.servers.look_again(|_| true);
                (self.tasks.wake)();
            }
            _ => {}
        }
        Ok(())
    }

    /// The person wants to answer for the folder of this language after all.
    pub fn ask_again(&mut self, language: &str) {
        if let Health::NotTrusted { folder, .. } = self.health(language) {
            self.question = Some(self.folder_to_ask(&folder));
        }
    }

    fn find_question(&self) -> Option<PathBuf> {
        let servers = self.served.values().flat_map(|served| served.client.status());
        let roots = servers.filter(|server| server.state == ServerState::NotTrusted).map(|server| server.server.root);
        let mut folders = roots.map(|root| self.folder_to_ask(&root));
        folders.find(|folder| !self.later.contains(folder) && self.trust.decision(folder).is_none())
    }

    /// The opened folder when it holds the project, because that is the one that the person knows.
    fn folder_to_ask(&self, project: &Path) -> PathBuf {
        let holds = |opened: &&PathBuf| handshake_code_editor_files::is_inside(opened, project);
        self.opened.iter().find(holds).cloned().unwrap_or_else(|| project.to_owned())
    }

    fn trusted_above(&self, place: &Path) -> Option<PathBuf> {
        self.trust.decision(place).filter(|(_, yes)| *yes).map(|(folder, _)| folder)
    }

    // Edits over several files.

    /// An edit that the person started, such as a rename. It is shown first. `id` is the document it began in.
    pub fn want_edit(&mut self, id: &str, label: String, edit: WorkspaceEdit) {
        let uri = self.uris.get(id).and_then(|uri| Url::parse(uri).ok());
        let file = uri.as_ref().and_then(path_from_lsp_uri);
        let Some(folder) = file.as_deref().and_then(Path::parent).and_then(|folder| self.trusted_above(folder)) else {
            self.told.push(format!("{label}: this folder is not trusted, so nothing in it is changed."));
            return;
        };
        self.edits.want(Wanted { label, edit, folder, proposal: None });
        (self.tasks.wake)();
    }

    /// The same for an edit that did not begin in an open document, such as after a file moved in `folder`.
    pub fn want_edit_for(&mut self, folder: &Path, label: String, edit: WorkspaceEdit) {
        let Some(folder) = self.trusted_above(folder) else {
            self.told.push(format!("{label}: this folder is not trusted, so nothing in it is changed."));
            return;
        };
        self.edits.want(Wanted { label, edit, folder, proposal: None });
        (self.tasks.wake)();
    }

    /// The edit that waits for a yes.
    pub fn shown(&self) -> Option<&Shown> {
        self.edits.shown()
    }

    pub fn answer(&mut self, yes: bool, by: By, editor: &dyn Editor) -> Result<(), String> {
        self.edits.answer(yes, &[], by, editor, &self.trust, &self.tasks)
    }

    /// A yes, but these places of [`shown`](Self::shown) stay as they are: the number of the step and of the place in it.
    pub fn answer_without(&mut self, without: &[(usize, usize)], by: By, editor: &dyn Editor) -> Result<(), String> {
        self.edits.answer(true, without, by, editor, &self.trust, &self.tasks)
    }

    /// The name of the edit that [`undo`](Self::undo) takes back.
    pub fn can_undo(&self) -> Option<&str> {
        self.edits.can_undo()
    }

    /// Takes back the last edit in all its files as one action.
    pub fn undo(&mut self, editor: &dyn Editor) -> Result<(), String> {
        self.edits.undo(editor, &self.tasks)
    }
}

/// The number of a version in the protocol.
fn number(version: u64) -> i64 {
    i64::try_from(version).unwrap_or(i64::MAX)
}

fn in_words(work: &Progress) -> String {
    let parts = [work.title.clone(), work.message.clone(), work.percentage.map(|done| format!("{done}%"))];
    parts.into_iter().flatten().collect::<Vec<_>>().join(" ")
}
