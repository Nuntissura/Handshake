//! One server for one project folder: start, documents, and its own questions.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use handshake_code_editor_helper_process::{
    FolderTrust, Limits, Program, RestartPolicy, StartError, Supervisor,
};
use handshake_code_editor_schemas::Store;
use lsp_types::{
    ApplyWorkspaceEditParams, DocumentDiagnosticReport, DocumentDiagnosticReportKind, PublishDiagnosticsParams,
    TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions, Url, WorkspaceEdit,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::capabilities::{of_this_editor, offered};
use crate::connection::{lock, Connection, FromServer, RequestError};
use crate::documents::{Document, Documents, EditProblem};
use crate::host::{EditProposal, EditorHost, MessageLevel, Progress, Refresh, ServerEvent, ServerName};
use crate::limits::time_limit;
use crate::reports::{Reports, Source};
use crate::text::{change_between, has_lone_carriage_return};
use crate::ServerSpec;

use crate::SHUTDOWN_TIMEOUT as GOODBYE;
/// The pause after a change before a server is asked for problems.
const CHECK_PAUSE: Duration = Duration::from_millis(250);

static NEXT_NUMBER: AtomicU64 = AtomicU64::new(1);

/// What all servers of a client share.
pub(crate) struct Shared {
    pub documents: Documents,
    pub reports: Reports,
    pub host: Arc<dyn EditorHost>,
    pub trust: Arc<dyn FolderTrust>,
    pub schemas: Store,
}

impl Shared {
    /// Before anybody sees it.
    pub(crate) fn check_edit(&self, edit: WorkspaceEdit) -> Result<(WorkspaceEdit, Vec<(String, i64)>), EditProblem> {
        self.documents.check_edit(edit, self.host.changes_files())
    }
}

pub(crate) struct Server {
    pub number: u64,
    pub name: ServerName,
    spec: ServerSpec,
    supervisor: Supervisor,
    shared: Arc<Shared>,
    /// Held during a start, so that only one runs.
    starting: tokio::sync::Mutex<()>,
    initializing: AtomicBool,
    attempted: AtomicBool,
    stopping: AtomicBool,
    session: Mutex<Option<Arc<Session>>>,
    problem: Mutex<Option<String>>,
}

/// One run of a server, from its greeting to its end.
pub(crate) struct Session {
    pub connection: Arc<Connection>,
    capabilities: Value,
    sync: SyncWay,
    /// What the server registered later: an id, the request and its options.
    registered: Mutex<HashMap<String, (String, Value)>>,
    sent: Mutex<HashMap<Arc<str>, Sent>>,
}

struct SyncWay {
    open_close: bool,
    change: TextDocumentSyncKind,
    /// Whether it wants to hear of a save, and then with the text.
    save: Option<bool>,
}

struct Sent {
    document: Document,
    /// The id of the last answer about its problems.
    checked: Option<String>,
}

/// How a server is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerState {
    /// No document has needed it yet.
    Idle,
    Starting,
    Running,
    /// The person has not trusted its folder.
    NotTrusted,
    /// It did not start or has ended; the text says why.
    Down(String),
}

impl Server {
    pub(crate) fn new(spec: ServerSpec, root: PathBuf, shared: Arc<Shared>) -> Arc<Self> {
        let mut program = Program::for_project(&spec.program, &root).args(spec.args_for(&root));
        for (name, value) in &spec.env {
            program = program.env(name, value);
        }
        let supervisor =
            Supervisor::new(program, Limits::default(), RestartPolicy::default(), Arc::clone(&shared.trust));
        Arc::new(Self {
            number: NEXT_NUMBER.fetch_add(1, Ordering::Relaxed),
            name: ServerName { name: spec.name.clone(), root },
            spec,
            supervisor,
            shared,
            starting: tokio::sync::Mutex::default(),
            initializing: AtomicBool::new(false),
            attempted: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            session: Mutex::default(),
            problem: Mutex::default(),
        })
    }

    pub(crate) fn session(&self) -> Option<Arc<Session>> {
        lock(&self.session).clone().filter(|session| session.connection.helper().is_running() && !session.connection.is_closed())
    }

    pub(crate) fn attempted(&self) -> bool {
        self.attempted.load(Ordering::Acquire)
    }

    pub(crate) fn state(&self) -> ServerState {
        if self.session().is_some() {
            return ServerState::Running;
        }
        if self.initializing.load(Ordering::Acquire) {
            return ServerState::Starting;
        }
        if !self.attempted() {
            return ServerState::Idle;
        }
        if !self.shared.trust.is_trusted(&self.name.root) {
            return ServerState::NotTrusted;
        }
        if let Err(error) = self.supervisor.may_start() {
            return ServerState::Down(error.to_string());
        }
        ServerState::Down(lock(&self.problem).clone().unwrap_or_else(|| "it has ended".to_owned()))
    }

    /// A person asked to try again.
    pub(crate) fn allow_again(&self) {
        self.supervisor.allow_again();
    }

    /// The running server, started when needed and allowed.
    pub(crate) async fn ensure(self: &Arc<Self>) -> Option<Arc<Session>> {
        if let Some(session) = self.session() {
            return Some(session);
        }
        let _starting = self.starting.lock().await;
        if let Some(session) = self.session() {
            return Some(session);
        }
        if self.stopping.load(Ordering::Acquire) {
            return None;
        }
        self.attempted.store(true, Ordering::Release);
        self.initializing.store(true, Ordering::Release);
        let _initializing = ResetOnDrop(&self.initializing);
        match self.start().await {
            Ok(session) => {
                {
                    let mut slot = lock(&self.session);
                    // `stop` sets the flag before it takes the slot, so nothing runs on after it.
                    if self.stopping.load(Ordering::Acquire) {
                        return None;
                    }
                    *slot = Some(Arc::clone(&session));
                }
                *lock(&self.problem) = None;
                self.shared.host.event(ServerEvent::Started(self.name.clone()));
                Some(session)
            }
            Err(problem) => {
                *lock(&self.problem) = Some(problem);
                None
            }
        }
    }

    async fn start(self: &Arc<Self>) -> Result<Arc<Session>, String> {
        let (helper, messages) = self.supervisor.start().map_err(|error: StartError| error.to_string())?;
        let (server, ended) = (Arc::downgrade(self), Arc::downgrade(self));
        let connection = Connection::new(
            helper,
            messages,
            move |connection, message| {
                if let Some(server) = server.upgrade() {
                    server.take_in(connection, message);
                }
            },
            move || {
                if let Some(server) = ended.upgrade() {
                    server.ended();
                }
            },
        );
        let root = Url::from_directory_path(&self.name.root).map_err(|()| "its folder has no address".to_owned())?;
        let greeting = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "Handshake", "version": env!("CARGO_PKG_VERSION") },
            "rootUri": root,
            "rootPath": self.name.root,
            "workspaceFolders": [folder(&root, &self.name.root)],
            "capabilities": of_this_editor(self.shared.host.changes_files()),
            "initializationOptions": self.spec.initialization_options,
        });
        let answer = connection.request("initialize", greeting, time_limit("initialize")).await;
        let mut answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                if error == RequestError::TooLong {
                    connection.helper().end_stuck();
                }
                let stderr = connection.helper().stderr();
                return Err(format!("it did not answer the greeting. {}", stderr.trim()).trim_end().to_owned());
            }
        };
        let capabilities = answer["capabilities"].take();
        if capabilities["positionEncoding"].as_str().is_some_and(|encoding| encoding != "utf-16") {
            return Err("it counts columns in another way than this editor".to_owned());
        }
        connection.notify("initialized", json!({}));
        if !self.spec.settings.is_null() {
            connection.notify("workspace/didChangeConfiguration", json!({ "settings": self.spec.settings }));
        }
        Ok(Arc::new(Session {
            connection,
            sync: SyncWay::of(&capabilities),
            capabilities,
            registered: Mutex::default(),
            sent: Mutex::default(),
        }))
    }

    fn ended(&self) {
        // A later run may already be there.
        let gone = {
            let mut slot = lock(&self.session);
            slot.take_if(|session| !session.connection.helper().is_running() || session.connection.is_closed())
        };
        if gone.is_some() && !self.stopping.load(Ordering::Acquire) {
            self.shared.reports.forget(self.number);
            self.shared.host.event(ServerEvent::Ended(self.name.clone()));
        }
    }

    /// Says goodbye and ends it. It does not start again.
    pub(crate) async fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        let session = lock(&self.session).take();
        if let Some(session) = session {
            let _ = session.connection.request("shutdown", Value::Null, GOODBYE).await;
            session.connection.notify("exit", Value::Null);
            session.connection.helper().stop(GOODBYE).await;
        }
        self.shared.reports.forget(self.number);
    }

    /// Ends it at once.
    pub(crate) fn kill(&self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(session) = lock(&self.session).take() {
            session.connection.helper().kill();
        }
    }

    /// Brings the server up to the newest text of a document that is open.
    pub(crate) async fn sync(self: &Arc<Self>, uri: &str) -> Option<Arc<Session>> {
        let session = self.ensure().await?;
        if let Some(document) = self.shared.documents.get(uri) {
            self.bring_up(&session, &document);
        }
        Some(session)
    }

    pub(crate) fn bring_up(self: &Arc<Self>, session: &Arc<Session>, document: &Document) {
        if session.send_document(document) {
            self.check_later(session, Arc::clone(&document.uri));
        }
    }

    /// Asks for the problems of a document, when the server wants to be asked and no newer text has come.
    fn check_later(self: &Arc<Self>, session: &Arc<Session>, uri: Arc<str>) {
        let Some(options) = session.offers("textDocument/diagnostic") else { return };
        let (server, session) = (Arc::downgrade(self), Arc::downgrade(session));
        tokio::spawn(async move {
            tokio::time::sleep(CHECK_PAUSE).await;
            for _ in 0..3 {
                let done = check(&server, &session, &uri, &options).await;
                if done {
                    return;
                }
                tokio::time::sleep(CHECK_PAUSE * 4).await;
            }
        });
    }

    fn take_in(self: &Arc<Self>, connection: &Arc<Connection>, message: FromServer) {
        match message {
            FromServer::Notification { method, params } => self.hear(&method, params),
            FromServer::Request { id, method, params } => self.answer(connection, id, &method, params),
        }
    }

    fn hear(&self, method: &str, params: Value) {
        match method {
            "textDocument/publishDiagnostics" => {
                if let Ok(report) = serde_json::from_value::<PublishDiagnosticsParams>(params) {
                    let uri = self.shared.documents.spelling(&report.uri);
                    let source = Source { server: self.number, asked: false };
                    self.shared.reports.replace(uri, source, report.version.map(i64::from), report.diagnostics);
                }
            }
            "$/progress" => {
                let value = &params["value"];
                let Some(kind) = value["kind"].as_str() else { return };
                let text = |name: &str| value[name].as_str().map(str::to_owned);
                self.shared.host.event(ServerEvent::Progress(Progress {
                    server: self.name.clone(),
                    token: params["token"].as_str().map_or_else(|| params["token"].to_string(), str::to_owned),
                    title: text("title"),
                    message: text("message"),
                    percentage: value["percentage"].as_u64().map(|percent| percent.min(100) as u32),
                    done: kind == "end",
                }));
            }
            "window/showMessage" => self.pass_on(&params, false),
            "window/logMessage" => self.pass_on(&params, true),
            _ => {}
        }
    }

    fn pass_on(&self, params: &Value, log: bool) {
        let level = match params["type"].as_i64() {
            _ if log => MessageLevel::Log,
            Some(1) => MessageLevel::Error,
            Some(2) => MessageLevel::Warning,
            Some(3) => MessageLevel::Info,
            _ => MessageLevel::Log,
        };
        let text = params["message"].as_str().unwrap_or_default().to_owned();
        self.shared.host.event(ServerEvent::Message { server: self.name.clone(), level, text });
    }

    /// Every question gets an answer: a server may wait for it.
    fn answer(self: &Arc<Self>, connection: &Arc<Connection>, id: Value, method: &str, params: Value) {
        let result = match method {
            "workspace/configuration" => {
                let items = params["items"].as_array().map_or(&[][..], Vec::as_slice);
                let wanted = items.iter().map(|item| setting(&self.spec.settings, item["section"].as_str()));
                Ok(wanted.collect())
            }
            "workspace/workspaceFolders" => {
                let root = Url::from_directory_path(&self.name.root);
                Ok(root.map_or(Value::Null, |root| json!([folder(&root, &self.name.root)])))
            }
            "client/registerCapability" => {
                self.register(connection, &params);
                Ok(Value::Null)
            }
            "client/unregisterCapability" => {
                if let Some(session) = self.session() {
                    // The protocol itself spells it this way.
                    for gone in params["unregisterations"].as_array().into_iter().flatten() {
                        lock(&session.registered).remove(gone["id"].as_str().unwrap_or_default());
                    }
                }
                Ok(Value::Null)
            }
            "workspace/applyEdit" => return self.propose(connection, id, params),
            "window/workDoneProgress/create" => Ok(Value::Null),
            "window/showMessageRequest" => {
                self.pass_on(&params, false);
                Ok(Value::Null) // No choice was made.
            }
            "window/showDocument" => Ok(json!({ "success": false })),
            "workspace/diagnostic/refresh" => {
                if let Some(session) = self.session() {
                    for uri in session.sent_documents() {
                        self.check_later(&session, uri);
                    }
                }
                Ok(Value::Null)
            }
            "workspace/semanticTokens/refresh" => {
                self.shared.host.event(ServerEvent::Refresh(Refresh::SemanticTokens));
                Ok(Value::Null)
            }
            "workspace/codeLens/refresh" => {
                self.shared.host.event(ServerEvent::Refresh(Refresh::CodeCounts));
                Ok(Value::Null)
            }
            "workspace/inlayHint/refresh" => {
                self.shared.host.event(ServerEvent::Refresh(Refresh::InlayHints));
                Ok(Value::Null)
            }
            _ => Err((-32601, "this editor does not know this request")),
        };
        connection.answer(id, result);
    }

    /// A registration can come before the session is in its place, directly after the greeting.
    fn register(self: &Arc<Self>, connection: &Arc<Connection>, params: &Value) {
        let registrations: Vec<(String, (String, Value))> = params["registrations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|registration| {
                let method = registration["method"].as_str()?.to_owned();
                Some((registration["id"].as_str()?.to_owned(), (method, registration["registerOptions"].clone())))
            })
            .collect();
        let (server, connection) = (Arc::downgrade(self), Arc::downgrade(connection));
        tokio::spawn(async move {
            let Some(server) = server.upgrade() else { return };
            let started = server.starting.lock().await;
            let Some(session) = server.session() else { return };
            if Weak::as_ptr(&connection) == Arc::as_ptr(&session.connection) {
                lock(&session.registered).extend(registrations);
                drop(started);
                for uri in session.sent_documents() {
                    server.check_later(&session, uri);
                }
            }
        });
    }

    fn propose(self: &Arc<Self>, connection: &Arc<Connection>, id: Value, params: Value) {
        let refuse = |why: &str| connection.answer(id.clone(), Ok(json!({ "applied": false, "failureReason": why })));
        let Ok(params) = serde_json::from_value::<ApplyWorkspaceEditParams>(params) else {
            return refuse("the edit could not be read");
        };
        let (edit, versions) = match self.shared.check_edit(params.edit) {
            Ok(checked) => checked,
            Err(EditProblem::Outdated) => return refuse("the text has changed since"),
            Err(EditProblem::FileOperations) => return refuse("this editor does not create, rename or delete files"),
        };
        // Many servers leave the version out. What they have not seen yet, the edit cannot fit.
        let seen = self.session().is_some_and(|session| {
            versions.iter().all(|(uri, _)| self.shared.documents.get(uri).is_some_and(|document| session.has(&document)))
        });
        if !seen {
            return refuse("the text has changed since");
        }
        let (answer, decision) = oneshot::channel();
        let proposal = EditProposal { server: self.name.clone(), label: params.label, edit, versions, answer };
        self.shared.host.event(ServerEvent::EditProposed(proposal));
        // A person may look at it for as long as they like.
        let connection = Arc::downgrade(connection);
        tokio::spawn(async move {
            let decision = decision.await.unwrap_or_else(|_| Err("it was not accepted".to_owned()));
            if let Some(connection) = connection.upgrade() {
                let applied = decision.is_ok();
                connection.answer(id, Ok(json!({ "applied": applied, "failureReason": decision.err() })));
            }
        });
    }
}

/// True when there is nothing more to do for this text.
async fn check(server: &Weak<Server>, session: &Weak<Session>, uri: &Arc<str>, options: &Value) -> bool {
    let (Some(session), Some(server)) = (session.upgrade(), server.upgrade()) else { return true };
    let Some((generation, previous)) = lock(&session.sent).get(uri).map(|sent| {
        (sent.document.generation, sent.checked.clone())
    }) else {
        return true;
    };
    let Some(document) = server.shared.documents.get(uri) else { return true };
    if document.generation != generation {
        return true; // The newer text brings its own check.
    }
    // Some servers refuse a null, so what there is not is left out.
    let mut params = json!({ "textDocument": { "uri": **uri } });
    if options["identifier"].is_string() {
        params["identifier"] = options["identifier"].clone();
    }
    if let Some(previous) = previous {
        params["previousResultId"] = json!(previous);
    }
    let method = "textDocument/diagnostic";
    let report = match session.connection.request(method, params, time_limit(method)).await {
        Ok(report) => report,
        // The server is not ready yet, or the text changed.
        Err(RequestError::Refused { code: -32802 | -32801 | -32800, .. }) => return false,
        Err(_) => return true,
    };
    let Ok(report) = serde_json::from_value::<DocumentDiagnosticReport>(report) else { return true };
    let source = Source { server: server.number, asked: true };
    let related = match &report {
        DocumentDiagnosticReport::Full(report) => &report.related_documents,
        DocumentDiagnosticReport::Unchanged(report) => &report.related_documents,
    };
    for (uri, report) in related.iter().flatten() {
        if let DocumentDiagnosticReportKind::Full(report) = report {
            let uri = server.shared.documents.spelling(uri);
            server.shared.reports.replace(uri, source, None, report.items.clone());
        }
    }
    if let DocumentDiagnosticReport::Full(report) = report {
        let report = report.full_document_diagnostic_report;
        {
            let mut sent = lock(&session.sent);
            let Some(sent) = sent.get_mut(uri).filter(|sent| sent.document.generation == generation) else {
                return true;
            };
            sent.checked = report.result_id;
        }
        if let Ok(uri) = Url::parse(uri) {
            server.shared.reports.replace(uri, source, Some(document.version), report.items);
        }
    }
    true
}

impl Session {
    /// The options of the server for a request, when it offers it.
    pub(crate) fn offers(&self, method: &str) -> Option<Value> {
        if let Some(options) = offered(&self.capabilities, method) {
            return Some(options.clone());
        }
        let registered = lock(&self.registered);
        registered.values().find(|(registered, _)| registered == method).map(|(_, options)| options.clone())
    }

    fn sent_documents(&self) -> Vec<Arc<str>> {
        lock(&self.sent).keys().cloned().collect()
    }

    /// Sends what the server does not have yet. Everything happens under one lock, so that the order on the stream is
    /// the order of the versions. True when something was sent.
    fn send_document(&self, document: &Document) -> bool {
        let mut all = lock(&self.sent);
        let uri = &document.uri;
        if let Some(sent) = all.get_mut(uri) {
            if sent.document.generation >= document.generation {
                return false;
            }
            let same_language = sent.document.language_id == document.language_id;
            if sent.document.text == document.text && same_language && sent.document.version == document.version {
                sent.document = document.clone();
                return false;
            }
            if same_language && document.version > sent.document.version {
                let changes = self.changes(&sent.document.text, &document.text);
                let delivered = changes.is_none_or(|changes| {
                    let text_document = json!({ "uri": **uri, "version": document.version });
                    let params = json!({ "textDocument": text_document, "contentChanges": changes });
                    self.connection.notify("textDocument/didChange", params)
                });
                if delivered {
                    sent.document = document.clone();
                }
                return delivered;
            }
            // Versions may only grow while a document is open.
            self.notify_closed(uri);
        }
        all.remove(uri);
        let opened = !self.sync.open_close
            || self.connection.notify(
                "textDocument/didOpen",
                json!({ "textDocument": {
                    "uri": **uri,
                    "languageId": &*document.language_id,
                    "version": document.version,
                    "text": &*document.text,
                }}),
            );
        if opened {
            all.insert(Arc::clone(uri), Sent { document: document.clone(), checked: None });
        }
        opened
    }

    /// `None` when the server wants no changes.
    fn changes(&self, old: &str, new: &str) -> Option<Value> {
        if self.sync.change == TextDocumentSyncKind::NONE {
            return None;
        }
        let whole = self.sync.change == TextDocumentSyncKind::FULL
            || has_lone_carriage_return(old)
            || has_lone_carriage_return(new);
        Some(match change_between(old, new) {
            _ if whole => json!([{ "text": new }]),
            Some(change) => json!([{ "range": change.range, "text": change.text }]),
            None => json!([]),
        })
    }

    pub(crate) fn close_document(&self, uri: &str) {
        if lock(&self.sent).remove(uri).is_some() {
            self.notify_closed(uri);
        }
    }

    fn notify_closed(&self, uri: &str) {
        if self.sync.open_close {
            self.connection.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri } }));
        }
    }

    pub(crate) fn notify_saved(&self, document: &Document) {
        if let Some(with_text) = self.sync.save {
            let mut params = json!({ "textDocument": { "uri": *document.uri } });
            if with_text {
                params["text"] = json!(&*document.text);
            }
            self.connection.notify("textDocument/didSave", params);
        }
    }

    /// Whether the server has exactly this text.
    pub(crate) fn has(&self, document: &Document) -> bool {
        let sent = lock(&self.sent);
        sent.get(&document.uri).is_some_and(|sent| sent.document.generation >= document.generation)
    }
}

impl SyncWay {
    fn of(capabilities: &Value) -> Self {
        let way = serde_json::from_value(capabilities["textDocumentSync"].clone()).ok();
        match way {
            Some(TextDocumentSyncCapability::Options(options)) => {
                let TextDocumentSyncOptions { open_close, change, .. } = options;
                let save = &capabilities["textDocumentSync"]["save"];
                Self {
                    open_close: open_close.unwrap_or(false),
                    change: change.unwrap_or(TextDocumentSyncKind::NONE),
                    save: match save {
                        Value::Null | Value::Bool(false) => None,
                        options => Some(options["includeText"].as_bool().unwrap_or(false)),
                    },
                }
            }
            Some(TextDocumentSyncCapability::Kind(change)) => Self { open_close: true, change, save: Some(false) },
            None => Self { open_close: true, change: TextDocumentSyncKind::FULL, save: Some(false) },
        }
    }
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.name.fmt(f)
    }
}

struct ResetOnDrop<'a>(&'a AtomicBool);

impl Drop for ResetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn folder(root: &Url, path: &std::path::Path) -> Value {
    let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
    json!({ "uri": root, "name": name })
}

/// The settings of a section such as `python.analysis`.
fn setting(settings: &Value, section: Option<&str>) -> Value {
    let Some(section) = section.filter(|section| !section.is_empty()) else {
        return settings.clone();
    };
    if let Some(whole) = settings.get(section) {
        return whole.clone();
    }
    section.split('.').try_fold(settings, |settings, part| settings.get(part)).cloned().unwrap_or_default()
}
