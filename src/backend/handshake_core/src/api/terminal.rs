//! The terminal of a signed-in person (Master Spec 10.1, a `HUMAN_DEV` session).
//!
//! Only the account session of a person opens, reads, types into or closes one, and only for the
//! account session and workspace that opened it. Model sessions, jobs and tools have no way here.
//! How a person watches the terminal of a model and takes it over is in [`model`].
//! The shell runs outside the model jail, with the rights of the person's Windows user. Opening,
//! closing and the command lines entered at a PowerShell prompt go to the Flight Recorder; other
//! input and all output are not stored.
//! A terminal ends when the person closes it, when its login ends, or when its window has stopped
//! asking for output; on Windows every program started in it ends with it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{delete, get, post},
    Json, Router,
};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::storage::surreal::local_accounts::LocalSessionContext;
use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
use crate::terminal::{
    pty::{PtySession, PtySpawnConfig},
    runtime::{SessionBinding, TerminalRuntime},
    session::TerminalSessionType,
};
use crate::AppState;

mod launch;
mod model;

type Refusal = (StatusCode, Json<Value>);

/// Open terminals of one login.
const MAX_PER_SESSION: usize = 16;
/// Output bytes in one answer.
const MAX_CHUNK: usize = 256 * 1024;
const MAX_INPUT: usize = 1024 * 1024;
/// Longest wait of one output request for new bytes.
const MAX_WAIT: Duration = Duration::from_secs(15);
const CHECK_EVERY: Duration = Duration::from_secs(5);
/// A terminal whose window has not asked for output this long has no window any more.
const IDLE_LIMIT: Duration = Duration::from_secs(60);

/// The terminals of this backend: those of persons, and through `runtime` those of models.
#[derive(Clone)]
pub struct OpenTerminals {
    runtime: TerminalRuntime,
    /// Those of persons.
    open: Arc<Mutex<HashMap<String, Arc<Open>>>>,
}

#[derive(Clone)]
struct Terminals {
    state: AppState,
    live: OpenTerminals,
}

struct Open {
    account_id: String,
    session_id: String,
    workspace_id: String,
    pty: Arc<PtySession>,
    tree: Mutex<Option<tree::ProcessTree>>,
    last_seen: Mutex<Instant>,
    commands: Mutex<command_log::Scan>,
}

/// The terminals which models have in the runtime of `live` can be watched and taken over.
pub fn routes(state: AppState, live: OpenTerminals) -> Router {
    let models = model::routes(state.clone(), live.runtime.clone());
    end_lost_terminals(&live.runtime);
    let terminals = Terminals { state, live };
    Router::new()
        .route("/workspaces/:workspace_id/terminals", post(open))
        .route(
            "/workspaces/:workspace_id/terminals/:terminal_id",
            delete(close),
        )
        .route(
            "/workspaces/:workspace_id/terminals/:terminal_id/output",
            get(output),
        )
        .route(
            "/workspaces/:workspace_id/terminals/:terminal_id/input",
            post(input),
        )
        .route(
            "/workspaces/:workspace_id/terminals/:terminal_id/size",
            post(size),
        )
        .with_state(terminals)
        .merge(models)
}

/// Notes the end of the terminals of models that an earlier backend left open. None of this backend is older than now.
fn end_lost_terminals(runtime: &TerminalRuntime) {
    let (runtime, start) = (runtime.clone(), chrono::Utc::now());
    let ends = async move {
        match runtime.end_lost_terminals(start).await {
            Ok(0) => {}
            Ok(ended) => tracing::info!(target: "handshake_core::terminal", ended, "terminals of an earlier backend"),
            // They still have no end, so the next start tries again.
            Err(error) => tracing::warn!(target: "handshake_core::terminal", %error, "terminals of an earlier backend"),
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => drop(handle.spawn(ends)),
        Err(error) => tracing::warn!(target: "handshake_core::terminal", %error, "terminals of an earlier backend"),
    }
}

/// The login of a person. Every other principal gets the constant denial.
async fn person(state: &AppState, headers: &HeaderMap) -> Result<LocalSessionContext, Refusal> {
    let context = crate::api::authority::authenticated_session(state, headers).await?;
    if context.principal_kind != "human_account" || context.actor_kind != "operator" {
        return Err(crate::api::authority::constant_denial());
    }
    Ok(context)
}

/// Whether this login has ended. A fault of the store is not the end of a login.
async fn login_over(state: &AppState, headers: &HeaderMap, session_id: &str) -> bool {
    let account = crate::AccountBootstrapState::from(state);
    match crate::api::authority::check_local_session(&account, headers).await {
        Ok(session) => session.context.session_id != session_id,
        Err(None) => true,
        Err(Some(error)) => crate::api::authority::login_refused(&error),
    }
}

fn unknown() -> Refusal {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": "unknown_terminal"})),
    )
}

fn failed(error: impl std::fmt::Display) -> Refusal {
    tracing::warn!(target: "handshake_core::terminal", %error, "terminal request failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "terminal_failed", "detail": error.to_string()})),
    )
}

impl Terminals {
    /// The terminal, if this login and workspace opened it.
    async fn find(
        &self,
        headers: &HeaderMap,
        workspace_id: &str,
        terminal_id: &str,
    ) -> Result<Arc<Open>, Refusal> {
        let context = person(&self.state, headers).await?;
        let found = self.live.lock().get(terminal_id).cloned();
        found
            .filter(|open| {
                open.account_id == context.identity.account_id
                    && open.session_id == context.session_id
                    && open.workspace_id == workspace_id
            })
            .ok_or_else(unknown)
    }

    /// Ends the terminal when its login is over or nobody reads it any more.
    fn watch(&self, terminal_id: String, open: Arc<Open>, headers: HeaderMap) {
        let terminals = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CHECK_EVERY).await;
                if !terminals.live.lock().contains_key(&terminal_id) {
                    return;
                }
                terminals.live.record_commands(&terminal_id, &open).await;
                let idle = open
                    .last_seen
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .elapsed()
                    > IDLE_LIMIT;
                if idle || login_over(&terminals.state, &headers, &open.session_id).await {
                    terminals.live.end(&terminal_id).await;
                    return;
                }
            }
        });
    }
}

impl OpenTerminals {
    pub fn on(runtime: TerminalRuntime) -> Self {
        Self { runtime, open: Arc::default() }
    }

    /// Ends all of them, for a backend that stops. Each gets its normal end in the Flight Recorder; one without an end
    /// was left by a backend that did not stop like this.
    pub async fn end_all(&self) {
        let persons: Vec<String> = self.lock().keys().cloned().collect();
        futures::future::join_all(persons.iter().map(|terminal_id| self.end(terminal_id))).await;
        self.runtime.close_all().await;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Open>>> {
        self.open.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Records the command lines the shell has reported since the last call.
    async fn record_commands(&self, terminal_id: &str, open: &Open) {
        let lines = open
            .commands
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .read(&open.pty);
        for line in lines {
            self.runtime.record_typed_command(terminal_id, &line).await;
        }
    }

    async fn end(&self, terminal_id: &str) {
        let Some(open) = self.lock().remove(terminal_id) else {
            return;
        };
        self.record_commands(terminal_id, &open).await;
        // The programs first, so none outlives its shell.
        drop(open.tree.lock().unwrap_or_else(|p| p.into_inner()).take());
        if let Err(error) = self.runtime.close_session(terminal_id).await {
            tracing::warn!(target: "handshake_core::terminal", %error, "terminal close");
        }
    }
}

#[derive(Deserialize)]
struct OpenRequest {
    cwd: String,
    rows: u16,
    cols: u16,
    #[serde(default)]
    shell: Option<launch::Shell>,
}

fn bounded(rows: u16, cols: u16) -> (u16, u16) {
    (rows.clamp(2, 500), cols.clamp(10, 1000))
}

async fn open(
    State(terminals): State<Terminals>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<OpenRequest>,
) -> Result<(StatusCode, Json<Value>), Refusal> {
    let context = person(&terminals.state, &headers).await?;
    let authority = crate::api::authority::authorize_request(
        &terminals.state,
        &headers,
        "fs.write",
        ResourceKind::Workspace,
        &workspace_id,
        ResourceAction::Create,
    )
    .await?;
    let opened_for = serde_json::from_value(json!({
        "owner_account_id": authority.account_id,
        "actor_principal_id": authority.principal_id,
        "authenticated_session_id": authority.session_id,
        "access_space_id": authority.access_space_id,
        "workspace_id": workspace_id,
    }))
    .map_err(failed)?;
    // Never another folder than the one asked for.
    let cwd = std::path::PathBuf::from(&request.cwd);
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "start_folder_missing"})),
        ));
    }
    let held = terminals
        .live
        .lock()
        .values()
        .filter(|open| open.session_id == context.session_id)
        .count();
    if held >= MAX_PER_SESSION {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "too_many_terminals"})),
        ));
    }
    let (rows, cols) = bounded(request.rows, request.cols);
    let start = match request.shell.map(launch::Shell::start) {
        None => launch::default(),
        Some(Ok(start)) => start,
        Some(Err(reason)) => {
            tracing::warn!(target: "handshake_core::terminal", reason, "shell refused");
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "shell_not_allowed"})),
            ));
        }
    };
    let program = start.program.clone();
    let info = terminals
        .live
        .runtime
        .create_session(
            TerminalSessionType::HumanDev,
            SessionBinding {
                worktree_id: Some(workspace_id.clone()),
                opened_for: Some(opened_for),
                ..SessionBinding::default()
            },
            Vec::new(),
            PtySpawnConfig {
                shell: start.program,
                args: start.args,
                env: start.env,
                cwd: Some(cwd),
                rows,
                cols,
                ..PtySpawnConfig::default()
            },
            None,
        )
        .await
        .map_err(failed)?;
    let pty = terminals.live.runtime.pty(&info.session_id).map_err(failed)?;
    let tree = match pty.child_pid().map(tree::ProcessTree::hold) {
        Some(Ok(tree)) => tree,
        other => {
            let _ = terminals.live.runtime.close_session(&info.session_id).await;
            return Err(failed(match other {
                Some(Err(error)) => error.to_string(),
                _ => "the shell reported no process id".to_owned(),
            }));
        }
    };
    let commands = Mutex::new(command_log::Scan::new(&pty));
    let entry = Arc::new(Open {
        account_id: context.identity.account_id,
        session_id: context.session_id,
        workspace_id,
        pty,
        tree: Mutex::new(Some(tree)),
        last_seen: Mutex::new(Instant::now()),
        commands,
    });
    terminals
        .live
        .lock()
        .insert(info.session_id.clone(), entry.clone());
    terminals.watch(info.session_id.clone(), entry, headers);
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "terminal_id": info.session_id,
            "session_type": info.session_type.as_str(),
            "program": program,
        })),
    ))
}

#[derive(Deserialize)]
struct OutputQuery {
    #[serde(default)]
    since: u64,
    #[serde(default)]
    wait_ms: u64,
}

/// A piece of output and where the next one starts.
struct Read {
    bytes: Vec<u8>,
    next: u64,
    /// Older output than asked for was already dropped.
    skipped: bool,
    exit_code: Option<i32>,
}

/// The output from `since` on. Waits for some if there is none yet.
async fn read(pty: &PtySession, since: u64, wait: Duration) -> Read {
    let mut live = pty.subscribe();
    let (mut bytes, mut next, mut skipped) = pty.output_since(since, MAX_CHUNK);
    if bytes.is_empty() && pty.exit_code().is_none() && !wait.is_zero() {
        let _ = tokio::time::timeout(wait, live.recv()).await;
        // One answer for a burst of small writes.
        tokio::time::sleep(Duration::from_millis(15)).await;
        (bytes, next, skipped) = pty.output_since(since, MAX_CHUNK);
    }
    // The exit is told with the answer that holds the last byte.
    let exit_code = pty.exit_code().filter(|_| pty.output_since(next, 1).0.is_empty());
    Read { bytes, next, skipped, exit_code }
}

async fn output(
    State(terminals): State<Terminals>,
    Path((workspace_id, terminal_id)): Path<(String, String)>,
    Query(query): Query<OutputQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, Refusal> {
    let open = terminals
        .find(&headers, &workspace_id, &terminal_id)
        .await?;
    let seen = || *open.last_seen.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
    seen();
    let wait = Duration::from_millis(query.wait_ms).min(MAX_WAIT);
    let read = read(&open.pty, query.since, wait).await;
    seen();
    let busy = read.exit_code.is_none()
        && open
            .tree
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|tree| tree.processes() > 1);
    Ok(Json(json!({
        "data": base64::engine::general_purpose::STANDARD.encode(&read.bytes),
        "next": read.next,
        "skipped": read.skipped,
        "exit_code": read.exit_code,
        "busy": busy,
    })))
}

#[derive(Deserialize)]
struct InputRequest {
    text: String,
}

async fn input(
    State(terminals): State<Terminals>,
    Path((workspace_id, terminal_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<InputRequest>,
) -> Result<StatusCode, Refusal> {
    let open = terminals
        .find(&headers, &workspace_id, &terminal_id)
        .await?;
    if request.text.len() > MAX_INPUT {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": "input_too_large"})),
        ));
    }
    let pty = open.pty.clone();
    // The write blocks while the program does not read.
    tokio::task::spawn_blocking(move || pty.write_stdin(request.text.as_bytes()))
        .await
        .map_err(failed)?
        .map_err(failed)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct SizeRequest {
    rows: u16,
    cols: u16,
}

async fn size(
    State(terminals): State<Terminals>,
    Path((workspace_id, terminal_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<SizeRequest>,
) -> Result<StatusCode, Refusal> {
    let open = terminals
        .find(&headers, &workspace_id, &terminal_id)
        .await?;
    let (rows, cols) = bounded(request.rows, request.cols);
    open.pty.resize(rows, cols).map_err(failed)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn close(
    State(terminals): State<Terminals>,
    Path((workspace_id, terminal_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, Refusal> {
    terminals
        .find(&headers, &workspace_id, &terminal_id)
        .await?;
    terminals.live.end(&terminal_id).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Command lines, as PowerShell itself reports them: what is typed at a password or other input
/// prompt never reaches its history handler, and a line that handler keeps out of the history is
/// not reported either. `cmd.exe` reports nothing.
///
/// Any program can write such a report into the output, so only one that carries the secret of this terminal counts. The
/// shell takes the secret out of its environment before the first prompt. Code that runs inside the shell itself can
/// still find it, and any program in the terminal can type a line, so a recorded line is no proof of who typed it.
mod command_log {
    use base64::Engine as _;

    use crate::terminal::pty::PtySession;

    const START: &[u8] = b"\x1b]633;E;";
    const LONGEST: usize = 64 * 1024;
    /// The history handler only remembers which lines it keeps, because an older PSReadLine (the one
    /// of Windows PowerShell) also calls it for every line of the saved history and of other
    /// terminals. Reported is the line that the read at the prompt returns: the entered one.
    /// No double quote may appear here: the script is one quoted argument.
    pub const REPORT: &str = "try { & { $mark = $env:HANDSHAKE_TERMINAL_MARK; \
        Remove-Item Env:HANDSHAKE_TERMINAL_MARK -ErrorAction SilentlyContinue; $read = $function:PSConsoleHostReadLine; if ($read) { \
        $kept = New-Object 'System.Collections.Generic.Dictionary[string,bool]'; \
        $o = (Get-PSReadLineOption).AddToHistoryHandler; \
        Set-PSReadLineOption -AddToHistoryHandler ({ param($line) \
        $keep = if ($o) { $o.Invoke($line) } else { $true }; \
        $kept[$line] = ('' + $keep) -notin 'False','SkipAdding','MemoryOnly'; \
        $keep }.GetNewClosure()); \
        $function:global:PSConsoleHostReadLine = { $line = & $read; \
        if ($line -is [string] -and $kept.ContainsKey($line) -and $kept[$line]) { \
        [Console]::Write([string][char]27 + ']633;E;' + \
        [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($line)) + ';' + $mark + [char]7) }; \
        $kept.Clear(); $line }.GetNewClosure() } } } catch {}";

    /// How far the output has been searched.
    pub struct Scan {
        offset: u64,
        held: Vec<u8>,
        /// Without one the shell of this terminal reports nothing.
        mark: Option<String>,
    }

    impl Scan {
        pub fn new(pty: &PtySession) -> Self {
            Self { offset: 0, held: Vec::new(), mark: pty.mark().map(str::to_owned) }
        }

        /// Leaves out what the terminal has shown until now.
        pub fn from_now(pty: &PtySession) -> Self {
            Self { offset: pty.output_since(u64::MAX, 0).1, ..Self::new(pty) }
        }

        pub fn read(&mut self, pty: &PtySession) -> Vec<String> {
            let mut lines = Vec::new();
            loop {
                let (bytes, next, skipped) = pty.output_since(self.offset, LONGEST);
                if skipped {
                    self.held.clear();
                }
                self.offset = next;
                if bytes.is_empty() {
                    return lines;
                }
                self.held.extend_from_slice(&bytes);
                self.take(&mut lines);
            }
        }

        fn take(&mut self, lines: &mut Vec<String>) {
            loop {
                let Some(start) = self.held.windows(START.len()).position(|w| w == START) else {
                    // The start of a report may be cut in two.
                    let keep = self.held.len().saturating_sub(START.len() - 1);
                    self.held.drain(..keep);
                    return;
                };
                let from = start + START.len();
                let Some(length) = self.held[from..]
                    .iter()
                    .position(|&byte| byte == 0x07 || byte == 0x1b)
                else {
                    self.held.drain(..start);
                    if self.held.len() > LONGEST {
                        self.held.clear();
                    }
                    return;
                };
                let report = std::str::from_utf8(&self.held[from..from + length]).ok().and_then(|text| text.split_once(';'));
                let line = report
                    .filter(|(_, mark)| Some(*mark) == self.mark.as_deref())
                    .and_then(|(line, _)| base64::engine::general_purpose::STANDARD.decode(line).ok())
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                lines.extend(line.filter(|line| !line.trim().is_empty()));
                self.held.drain(..from + length);
            }
        }
    }
}

/// Every program a shell starts, held so that they end with the terminal.
#[cfg(windows)]
mod tree {
    use std::io;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// A job that kills its processes when the handle closes, also when this process dies.
    pub struct ProcessTree(HANDLE);

    // SAFETY: a job handle may be used and closed from any thread.
    unsafe impl Send for ProcessTree {}

    impl ProcessTree {
        pub fn hold(pid: u32) -> io::Result<Self> {
            // SAFETY: plain Win32 calls on handles owned here; every structure is zeroed
            // plain data and passed with its own size.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let tree = Self(job);
                let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of_val(&limits) as u32,
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if process.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let assigned = AssignProcessToJobObject(job, process);
                let error = io::Error::last_os_error();
                CloseHandle(process);
                if assigned == 0 {
                    return Err(error);
                }
                Ok(tree)
            }
        }

        /// Processes now running in the terminal, the shell included.
        pub fn processes(&self) -> u32 {
            // SAFETY: as above.
            unsafe {
                let mut counted: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let ok = QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut counted).cast(),
                    size_of_val(&counted) as u32,
                    std::ptr::null_mut(),
                );
                if ok == 0 {
                    0
                } else {
                    counted.ActiveProcesses
                }
            }
        }
    }

    impl Drop for ProcessTree {
        fn drop(&mut self) {
            // SAFETY: the handle is owned by this value and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Elsewhere closing the terminal hangs up its process group.
#[cfg(not(windows))]
mod tree {
    pub struct ProcessTree;

    impl ProcessTree {
        pub fn hold(_pid: u32) -> std::io::Result<Self> {
            Ok(Self)
        }

        pub fn processes(&self) -> u32 {
            0
        }
    }
}
