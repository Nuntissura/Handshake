//! All servers of one language, as one.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use handshake_code_editor_builtin_languages::{self as builtin_languages, Builtin, Severity};
use handshake_code_editor_helper_process::{FolderTrust, NoFolderTrusted};
use handshake_code_editor_panels_model::path_from_lsp_uri;
use handshake_code_editor_schemas::Store;
use handshake_lsp_wire::protocol::PublishedDiagnostics;
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range, Url};
use serde_json::{json, Value};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::{broadcast, oneshot};

use crate::connection::{lock, RequestError};
use crate::documents::{Document, Documents, EditProblem};
use crate::host::{EditorHost, NoHost, ServerName};
use crate::limits::time_limit;
use crate::reports::{Reports, Source};
use crate::server::{Server, ServerState, Session, Shared};
use crate::spec::project_root;
use crate::{schemas, LspServerConfig};

/// The number of Handshake itself among the sources of problems.
const OWN_CHECKS: u64 = 0;

/// Why a request has no usable answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspError {
    /// The address of the document is not valid.
    BadUri,
    /// The answer could not be read.
    Parse,
    /// The text changed since; an edit for the old one would damage the new one.
    Stale,
    TooLong,
    /// The server ended during the request.
    Ended,
    /// The server said no, and why.
    Refused(String),
    /// The edit would also create, rename or delete files.
    FileOperations,
}

impl std::fmt::Display for LspError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::BadUri => "the address of the document is not valid",
            Self::Parse => "the answer of the language server could not be read",
            Self::Stale => "the text has changed since",
            Self::TooLong => "the language server took too long",
            Self::Ended => "the language server has ended",
            Self::Refused(why) => why,
            Self::FileOperations => "it would also create, rename or delete files, which this editor does not do here",
        })
    }
}

impl std::error::Error for LspError {}

impl From<RequestError> for LspError {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Ended => Self::Ended,
            RequestError::TooLong => Self::TooLong,
            RequestError::Refused { message, .. } => Self::Refused(message),
        }
    }
}

impl From<EditProblem> for LspError {
    fn from(problem: EditProblem) -> Self {
        match problem {
            EditProblem::Outdated => Self::Stale,
            EditProblem::FileOperations => Self::FileOperations,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    pub server: ServerName,
    pub state: ServerState,
}

/// The servers of one language. Each project folder gets its own, started when a document needs it. Cheap to make.
pub struct LspClient {
    config: LspServerConfig,
    pub(crate) shared: Arc<Shared>,
    /// By the place in `config.servers` and the project folder.
    servers: Mutex<HashMap<(usize, PathBuf), Arc<Server>>>,
    /// The servers of each open document, in the order of `config.servers`.
    routes: Mutex<HashMap<String, Vec<Arc<Server>>>>,
    /// The newest request of a kind for a document. A newer one drops, and so cancels, the one before it.
    newest: Mutex<HashMap<(&'static str, String), oneshot::Sender<()>>>,
    /// Which server offered a command, by the command with its arguments.
    pub(crate) commands: Mutex<HashMap<String, Arc<Server>>>,
    generation: AtomicU64,
    stopping: AtomicBool,
    runtime: Mutex<Option<Handle>>,
}

/// A server that has the newest text of a document.
pub(crate) struct Ready {
    pub server: Arc<Server>,
    pub session: Arc<Session>,
    pub document: Document,
}

impl Ready {
    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value, LspError> {
        self.session.connection.request(method, params, time_limit(method)).await.map_err(LspError::from)
    }
}

impl LspClient {
    /// Without a host: no folder counts as trusted, so only what Handshake does itself works. Use
    /// [`with_host`](Self::with_host).
    pub fn new(config: LspServerConfig) -> Self {
        Self::with_host(config, Arc::new(NoFolderTrusted), Arc::new(NoHost))
    }

    pub fn with_host(config: LspServerConfig, trust: Arc<dyn FolderTrust>, host: Arc<dyn EditorHost>) -> Self {
        let schemas = Store::new(config.schemas.clone());
        let shared = Shared { documents: Documents::default(), reports: Reports::default(), host, trust, schemas };
        Self {
            config,
            shared: Arc::new(shared),
            servers: Mutex::default(),
            routes: Mutex::default(),
            newest: Mutex::default(),
            commands: Mutex::default(),
            generation: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            runtime: Mutex::default(),
        }
    }

    /// Serves nothing.
    pub fn disabled() -> Self {
        Self::new(LspServerConfig::default())
    }

    pub fn is_configured(&self) -> bool {
        self.config.is_configured()
    }

    /// Whether anything can answer now.
    pub fn is_running(&self) -> bool {
        !self.stopping.load(Ordering::Acquire)
            && (self.config.builtin || lock(&self.servers).values().any(|server| server.session().is_some()))
    }

    pub fn start_attempted(&self) -> bool {
        lock(&self.servers).values().any(|server| server.attempted())
    }

    pub fn is_initializing(&self) -> bool {
        !self.is_running() && lock(&self.servers).values().any(|server| server.state() == ServerState::Starting)
    }

    /// How each server is doing, for the person.
    pub fn status(&self) -> Vec<ServerStatus> {
        let servers = lock(&self.servers);
        let status = |server: &Arc<Server>| ServerStatus { server: server.name.clone(), state: server.state() };
        let mut all: Vec<_> = servers.values().map(status).collect();
        all.sort_by(|a, b| (&a.server.name, &a.server.root).cmp(&(&b.server.name, &b.server.root)));
        all
    }

    /// A person asked to try again, after too many crashes or after trusting a folder.
    pub async fn try_again(&self) {
        let servers: Vec<_> = lock(&self.servers).values().cloned().collect();
        for server in servers {
            server.allow_again();
        }
        let uris: Vec<_> = lock(&self.routes).keys().cloned().collect();
        for uri in uris {
            // A schema may be read now.
            if let Some(document) = self.document(&uri) {
                if let Some(builtin) = self.builtin(&document.language_id, &uri) {
                    self.check_ourselves(builtin, document);
                }
            }
            self.sync_servers(&uri).await;
        }
    }

    // Documents.

    /// A number for [`sync_document_generation`](Self::sync_document_generation); take it at the time of the change.
    pub fn reserve_document_sync_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Does nothing. Every document reaches the servers through
    /// [`sync_document_generation`](Self::sync_document_generation); the host can stop calling this.
    pub fn seed_injected_document_sync(&self, _uri: &str) {}

    /// Gives the whole text of a document after it was opened or changed. The servers get only what changed. A call
    /// that arrives after one with a higher `generation` does nothing. `_force_open` has no use any more: a server that
    /// started again gets its documents by itself.
    pub async fn sync_document_generation(
        &self,
        generation: u64,
        uri: &str,
        language_id: &str,
        version: i64,
        text: &str,
        _force_open: bool,
    ) {
        let path = Url::parse(uri).ok().as_ref().and_then(path_from_lsp_uri);
        let document = Document {
            uri: uri.into(),
            language_id: protocol_language(language_id, uri).into(),
            version,
            text: text.into(),
            generation,
        };
        if self.stopping.load(Ordering::Acquire) || !self.shared.documents.put(document.clone()) {
            return;
        }
        *lock(&self.runtime) = Some(Handle::current());
        let path = path.filter(|path| path.is_absolute());
        if let Some(path) = &path {
            let mut routes = lock(&self.routes);
            if !routes.contains_key(uri) {
                let mut servers = lock(&self.servers);
                let route = self.config.servers.iter().enumerate().map(|(place, spec)| {
                    let root = project_root(path, spec.root);
                    let make = || Server::new(spec.clone(), root.clone(), Arc::clone(&self.shared));
                    Arc::clone(servers.entry((place, root.clone())).or_insert_with(make))
                });
                routes.insert(uri.to_owned(), route.collect());
            }
        }
        if let Some(builtin) = self.builtin(language_id, uri) {
            self.check_ourselves(builtin, document);
        }
        self.sync_servers(uri).await;
    }

    async fn sync_servers(&self, uri: &str) {
        let servers = lock(&self.routes).get(uri).cloned().unwrap_or_default();
        // Side by side: a slow start of one does not hold up the others.
        let mut all = tokio::task::JoinSet::new();
        for server in servers {
            let uri = uri.to_owned();
            all.spawn(async move { server.sync(&uri).await.is_some() });
        }
        while all.join_next().await.is_some() {}
    }

    pub async fn close_document_generation(&self, generation: u64, uri: &str) {
        if !self.shared.documents.close(uri, generation) {
            return;
        }
        for server in lock(&self.routes).remove(uri).unwrap_or_default() {
            if let Some(session) = server.session() {
                session.close_document(uri);
            }
        }
        if let (true, Ok(uri)) = (self.config.builtin, Url::parse(uri)) {
            self.shared.reports.replace(uri, Source { server: OWN_CHECKS, asked: false }, None, Vec::new());
        }
    }

    pub async fn close_document(&self, uri: &str) {
        self.close_document_generation(self.reserve_document_sync_generation(), uri).await;
    }

    /// Whether the last text given for this document had this version: then answers are about it.
    pub fn has_version(&self, uri: &str, version: i64) -> bool {
        self.document(uri).is_some_and(|document| document.version == version)
    }

    /// Tell this after a save: some servers, such as rust-analyzer, check the project only then.
    pub fn document_saved(&self, uri: &str) {
        let Some(document) = self.shared.documents.get(uri) else { return };
        for server in lock(&self.routes).get(uri).into_iter().flatten() {
            if let Some(session) = server.session() {
                session.notify_saved(&document);
            }
        }
    }

    /// Tell this when files changed outside the editor, or were created or deleted.
    pub fn files_changed(&self, changes: &[lsp_types::FileEvent]) {
        for server in lock(&self.servers).values() {
            if let Some(session) = server.session() {
                session.connection.notify("workspace/didChangeWatchedFiles", json!({ "changes": changes }));
            }
        }
    }

    // Problems.

    /// Every report holds all that is known about one document, from all servers.
    pub fn subscribe_diagnostics(&self) -> broadcast::Receiver<PublishedDiagnostics> {
        self.shared.reports.subscribe()
    }

    /// The full reports about one document, with their exact places.
    pub fn diagnostics(&self, uri: &str) -> Vec<Diagnostic> {
        Url::parse(uri).map(|uri| self.shared.reports.of_document(&uri)).unwrap_or_default()
    }

    /// Handshake itself, when it handles this document.
    pub(crate) fn builtin(&self, language_id: &str, uri: &str) -> Option<Builtin> {
        self.config.builtin.then(|| Builtin::for_document(language_id, uri)).flatten()
    }

    fn check_ourselves(&self, builtin: Builtin, document: Document) {
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let is_newest = |shared: &Shared| {
                shared.documents.get(&document.uri).is_some_and(|newest| newest.generation == document.generation)
            };
            if !is_newest(&shared) {
                return;
            }
            let Ok(uri) = Url::parse(&document.uri) else { return };
            let text = Arc::clone(&document.text);
            let path = path_from_lsp_uri(&uri).filter(|path| path.is_absolute());
            let problems = tokio::task::spawn_blocking(move || {
                builtin_languages::check(builtin, &text, path.as_deref())
            })
            .await;
            let (Ok(problems), true) = (problems, is_newest(&shared)) else { return };
            let problems = problems.into_iter().map(|problem| Diagnostic {
                range: Range::new(
                    Position::new(problem.start.line, problem.start.character),
                    Position::new(problem.end.line, problem.end.character),
                ),
                severity: Some(match problem.severity {
                    Severity::Error => DiagnosticSeverity::ERROR,
                    Severity::Warning => DiagnosticSeverity::WARNING,
                }),
                source: Some("Handshake".to_owned()),
                message: problem.message,
                ..Diagnostic::default()
            });
            let mut problems: Vec<_> = problems.collect();
            let report = |problems| {
                let source = Source { server: OWN_CHECKS, asked: false };
                shared.reports.replace(uri.clone(), source, Some(document.version), problems);
            };
            report(problems.clone());
            // Fetching a schema can take long.
            let by_schema = schemas::check(&shared, builtin, &document).await;
            if !by_schema.is_empty() && is_newest(&shared) {
                problems.extend(by_schema);
                report(problems);
            }
        });
    }

    // Requests.

    /// The running servers that have the newest text of a document and offer `method`.
    pub(crate) fn ready(&self, uri: &str, method: &str) -> Vec<Ready> {
        let Some(document) = self.shared.documents.get(uri) else { return Vec::new() };
        let routes = lock(&self.routes);
        let ready = routes.get(uri).into_iter().flatten().filter_map(|server| {
            let session = server.session()?;
            session.offers(method)?;
            // The task that brings the newest text may still wait for another server.
            server.bring_up(&session, &document);
            session.has(&document).then(|| Ready {
                server: Arc::clone(server),
                session,
                document: document.clone(),
            })
        });
        ready.collect()
    }

    /// Whether the document is still what it was for `ready`.
    pub(crate) fn is_current(&self, ready: &Ready) -> bool {
        let newest = self.shared.documents.get(&ready.document.uri);
        newest.is_some_and(|newest| newest.generation == ready.document.generation)
    }

    pub(crate) fn document(&self, uri: &str) -> Option<Document> {
        self.shared.documents.get(uri)
    }

    /// Runs `work`, until another request of this kind for the same document comes.
    pub(crate) async fn newest_only<T: Default>(
        &self,
        kind: &'static str,
        uri: &str,
        work: impl std::future::Future<Output = T>,
    ) -> T {
        let (sender, replaced) = oneshot::channel();
        lock(&self.newest).insert((kind, uri.to_owned()), sender);
        tokio::select! {
            result = work => result,
            _ = replaced => T::default(),
        }
    }

    /// The options of every running server for `method`.
    pub(crate) fn offers(&self, method: &str) -> Vec<Value> {
        let servers: BTreeSet<_> = lock(&self.servers).keys().cloned().collect();
        let all = lock(&self.servers);
        servers.iter().filter_map(|key| all.get(key)?.session()?.offers(method)).collect()
    }

    pub(crate) fn running(&self) -> Vec<(Arc<Server>, Arc<Session>)> {
        let servers = lock(&self.servers);
        servers.values().filter_map(|server| Some((Arc::clone(server), server.session()?))).collect()
    }

    pub(crate) fn by_schema(&self) -> bool {
        self.config.by_schema
    }

    pub(crate) fn formats_itself(&self) -> bool {
        self.config.builtin
    }

    // End.

    /// Ends all servers in an orderly way, and waits for that when called outside the runtime. Nothing starts again.
    pub fn shutdown_for_host(&self) {
        self.stopping.store(true, Ordering::Release);
        lock(&self.routes).clear();
        lock(&self.commands).clear();
        let servers: Vec<_> = lock(&self.servers).drain().map(|(_, server)| server).collect();
        let Some(runtime) = lock(&self.runtime).clone().filter(|_| !servers.is_empty()) else { return };
        let stop = async move {
            let mut all = tokio::task::JoinSet::new();
            for server in servers {
                all.spawn(async move { server.stop().await });
            }
            while all.join_next().await.is_some() {}
        };
        if Handle::try_current().is_ok() {
            runtime.spawn(stop);
        } else if runtime.runtime_flavor() == RuntimeFlavor::MultiThread {
            runtime.block_on(stop);
        }
        // Otherwise nobody drives the runtime now; dropping the servers ends their programs.
    }
}

impl Drop for LspClient {
    /// A task may still hold a server; its program ends here all the same.
    fn drop(&mut self) {
        for server in lock(&self.servers).values() {
            server.kill();
        }
    }
}

/// The protocol tells the script languages apart by their file, and has its own names for some.
fn protocol_language(language_id: &str, uri: &str) -> String {
    let file = uri.to_ascii_lowercase();
    match language_id {
        "javascript" if file.ends_with(".jsx") => "javascriptreact",
        "json" if file.ends_with(".jsonc") => "jsonc",
        "shell" => "shellscript",
        other => other,
    }
    .to_owned()
}
