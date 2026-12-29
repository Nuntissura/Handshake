//! The out-of-process MCP transport (WP-KERNEL-011 MT-027).
//!
//! [`SwarmMcpServer`] binds a localhost TCP listener (`127.0.0.1:0`, OS-picked ephemeral port) and, on
//! Windows, a named pipe (`\\.\pipe\handshake_swarm_<pid>`). Each accepted connection reads
//! newline-delimited JSON-RPC 2.0 requests and writes newline-delimited JSON responses, dispatching
//! every request through the transport-agnostic [`crate::mcp::tools::dispatch_request`] — the SAME
//! function the in-process unit tests prove — so the steering semantics are identical across transports.
//!
//! ## Shared state the server reads/writes (thread-safe)
//!
//! The server tasks run on the app's tokio runtime, concurrently with the UI thread, so the state
//! shared with the app is behind `Arc<Mutex<_>>`:
//!
//! - `snapshot: Arc<Mutex<UiTreeSnapshot>>` — the latest UI-tree snapshot the UI frame loop publishes
//!   each frame. `list_widgets` clones it; `click_widget`/`set_value` resolve their target against it.
//! - `channel: Arc<Mutex<ActionChannel>>` — the bounded action queue. The server ENQUEUES resolved
//!   actions; the UI frame loop DRAINS them via `drain_into_events` and feeds them to the host.
//! - `token: SessionToken` — the per-session HMAC secret; checked on EVERY request before any tool runs.
//!
//! The screenshot capture is the focus-safe OS-window grab ([`crate::mcp::screenshot::capture_handshake_window`]).
//! Over-the-wire tests inject a closure instead (the OS grab is undriveable headless — see that module).
//!
//! ## Lifecycle
//!
//! [`SwarmMcpServer::bind`] binds the listeners, writes the discovery [`McpBinding`] file (owner-only),
//! and spawns the accept loops as detached tokio tasks (HBR-QUIET: background, never blocks the UI).
//! [`SwarmMcpServer::shutdown`] signals the accept loops to stop and removes the binding file so an
//! agent does not connect to a closed port. Dropping the server also fires the shutdown signal.
//!
//! ## Red-team controls implemented here
//!
//! - Auth gate FIRST (constant-time HMAC) — an unauthorized caller cannot enumerate or steer.
//! - Per-connection rate limit (token bucket, [`MAX_REQUESTS_PER_SEC`]) — an action flood is rejected
//!   with JSON-RPC `-32003` instead of saturating the UI frame loop.
//! - Bounded line length on reads — a malicious client cannot OOM the server with one huge line.
//! - Named-pipe bind failure is non-fatal — the server continues TCP-only and records that honestly.

use std::sync::{Arc, Mutex};

use action_port::{ActionChannel, ActionReceiptStatus, ACTION_LEASE_TIMEOUT, DEFAULT_ACTION_CAPACITY};
use frame_capture::{ScreenshotError, ScreenshotResult};
use semantic_snapshot::UiTreeSnapshot;
use tokio::io::{AsyncBufReadExt, AsyncWrite, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::argus::{ArgusMethod, WindowSnapshotRegistry, MAIN_WINDOW_ID};
use crate::attribution::{ActionLog, ACTION_LOG_CAPACITY};
use crate::binding::{self, McpBinding};
use crate::host::{ExtensionDispatch, ExtensionReply, ReceiptFields, WireHost};
use crate::leases::LeaseRegistry;
use crate::session::{McpSession, SwarmSafetyState};
use crate::tools::{
    McpError, McpRequest, McpResponse, SessionToken, ERR_INVALID_PARAMS, ERR_RATE_LIMITED,
    ERR_TOOL_FAILED, ERR_UNAUTHORIZED,
};

fn durability_binding_is_current<H: WireHost>(state: &ServerState<H>, binding: &ArgusDurabilityBinding<H>) -> bool {
    state.durability.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        .is_some_and(|current| current.generation == binding.generation && current.diagnostics_session_id == binding.diagnostics_session_id)
}

fn set_durability_error(value: &mut serde_json::Value, error: &str) {
    if let Some(object) = value.as_object_mut() {
        object.insert("durability_error".to_owned(), serde_json::Value::String(error.to_owned()));
    }
}

fn durability_authority_is_current<H: WireHost>(state: &ServerState<H>, binding: &ArgusDurabilityBinding<H>) -> bool {
    state.durability.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        .is_some_and(|current| current.diagnostics_session_id == binding.diagnostics_session_id
            && H::same_receipt_authority(&current.client, &binding.client))
}

fn apply_durable_record(value: &mut serde_json::Value, event_ledger_event_id: &str) {
    if let Some(object) = value.as_object_mut() {
        object.insert("evidence_ref".to_owned(), serde_json::Value::String(format!("eventledger://{event_ledger_event_id}")));
        object.insert("durability_error".to_owned(), serde_json::Value::Null);
    }
}

#[doc(hidden)]
pub fn workspace_activation_readback_requested(request: &McpRequest) -> Result<bool, &'static str> {
    let requested = match request.params.get("include_workspace_activation_readback") {
        None | Some(serde_json::Value::Bool(false)) => false,
        Some(serde_json::Value::Bool(true)) => true,
        _ => return Err("include_workspace_activation_readback must be a boolean"),
    };
    if requested && ArgusMethod::from_wire_name(&request.method) != Some(ArgusMethod::Inspect)
    { return Err("Workspace activation readback is available only through argus.inspect"); }
    Ok(requested)
}

#[derive(Clone)]
pub struct ArgusDurabilityBinding<H: WireHost> {
    pub generation: u64,
    pub diagnostics_session_id: uuid::Uuid,
    pub client: H::ReceiptClient,
    pub signing_secret: Arc<dyn Fn() -> Option<zeroize::Zeroizing<[u8; 32]>> + Send + Sync>,
}

pub type SharedArgusDurabilityBinding<H> = Arc<Mutex<Option<ArgusDurabilityBinding<H>>>>;

#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DiagnosticOwnerAttachment {
    session_id: String,
    ring_path: std::path::PathBuf,
    parent_pid: u32,
    parent_process_birth: binding::ProcessBirthIdentity,
    watcher_launch_pid: u32,
    watcher_launch_process_instance_id: uuid::Uuid,
    ring_version: u32,
    record_size: u32,
}

#[doc(hidden)]
pub struct PendingDurableReceipt<H: WireHost> {
    pub envelope: H::ReceiptEnvelope,
    pub binding: ArgusDurabilityBinding<H>,
    pub receipt_value: serde_json::Value,
    pub reservation: Option<tokio::sync::OwnedSemaphorePermit>,
}

/// Max JSON-RPC requests one connection may issue per second before the server replies `-32003`
/// (`Rate limited`). 100/sec is generous for multi-step steering yet bounds an adversarial flood.
pub const MAX_REQUESTS_PER_SEC: u32 = 100;

/// Max bytes in a single newline-delimited request line. A request larger than this is rejected (the
/// connection is closed) so a malicious client cannot exhaust memory with one unbounded line.
pub const MAX_LINE_BYTES: usize = 1 << 20; // 1 MiB

/// A handle to the running MCP transport. Holds the bound endpoint info (for tests/discovery) and the
/// shutdown signal. Dropping it (or calling [`Self::shutdown`]) stops the accept loops + removes the
/// binding file.
pub struct SwarmMcpServer<H: WireHost> {
    /// The resolved binding (tcp addr, pipe name, token) — also persisted to the discovery file.
    binding: McpBinding,
    /// Broadcast sender the accept loops select on; sending (or dropping) signals shutdown.
    shutdown_tx: watch::Sender<bool>,
    /// Whether the binding file has already been removed (so shutdown is idempotent).
    binding_removed: bool,
    /// MT-028: the shared swarm-safety state (lease registry + attribution log) every connection uses.
    /// Exposed so the running host / diagnostics can read the attributed action log and the concurrent
    /// harness test can assert leasing + attribution after driving N clients over the wire.
    safety: SwarmSafetyState<H>,
    diagnostic_owner: Arc<Mutex<Option<DiagnosticOwnerAttachment>>>,
}

/// The shared steering state the server's connection tasks read/write, cloned into each task. MT-028:
/// it now carries the [`SwarmSafetyState`] (lease registry + attribution log + token + shared snapshot/
/// channel) so every connection dispatches through a per-connection [`McpSession`] that applies leasing
/// and attribution consistently.
#[doc(hidden)]
#[derive(Clone)]
pub struct ServerState<H: WireHost> {
    /// The shared swarm-safety state. Each connection derives its own [`McpSession`] from this; the
    /// lease registry + attribution log are SHARED across connections (so leasing/attribution are
    /// global), while `snapshot` + `channel` are the same `Arc<Mutex<_>>` the UI frame loop owns.
    pub safety: SwarmSafetyState<H>,
    /// The screenshot capture used by the `screenshot` tool. Boxed so tests can inject an
    /// offscreen-render closure in place of the OS-window grab.
    pub capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
    pub connection_counter: Arc<std::sync::atomic::AtomicU64>,
    pub attribute_each_connection: bool,
    pub durability: SharedArgusDurabilityBinding<H>,
    pub pending_receipts: Arc<Mutex<std::collections::HashMap<String, PendingDurableReceipt<H>>>>,
    pub receipt_slots: Arc<tokio::sync::Semaphore>,
    pub diagnostic_owner: Arc<Mutex<Option<DiagnosticOwnerAttachment>>>,
}

impl<H: WireHost> SwarmMcpServer<H> {
    pub async fn bind_with_windows(
        token: SessionToken,
        snapshot: Arc<Mutex<UiTreeSnapshot>>,
        channel: Arc<Mutex<ActionChannel<H>>>,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
        windows: Arc<Mutex<WindowSnapshotRegistry<H>>>,
    ) -> std::io::Result<Self> {
        Self::bind_with_windows_and_durability(token, snapshot, channel, capture, windows, Arc::new(Mutex::new(None))).await
    }

    pub async fn bind_with_windows_and_durability(
        token: SessionToken,
        snapshot: Arc<Mutex<UiTreeSnapshot>>,
        channel: Arc<Mutex<ActionChannel<H>>>,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
        windows: Arc<Mutex<WindowSnapshotRegistry<H>>>,
        durability: SharedArgusDurabilityBinding<H>,
    ) -> std::io::Result<Self> {
        let mut safety = SwarmSafetyState::new(token, snapshot, channel);
        safety.windows = Some(windows.lock().unwrap_or_else(|e| e.into_inner()).clone());
        Self::bind_with_safety_and_durability(safety, capture, true, durability).await
    }
    /// Bind the TCP listener (and, on Windows, the named pipe), write the owner-only discovery file, and
    /// spawn the accept loops on the CURRENT tokio runtime. Returns the server handle.
    ///
    /// `capture` is the screenshot source; production passes [`Self::os_window_capture`], tests pass an
    /// offscreen-render closure. Must be called from within a tokio runtime context (the live app calls
    /// it on its multi-thread runtime; the over-the-wire test uses `#[tokio::test]`).
    pub async fn bind(
        token: SessionToken,
        snapshot: Arc<Mutex<UiTreeSnapshot>>,
        channel: Arc<Mutex<ActionChannel<H>>>,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
    ) -> std::io::Result<Self> {
        // MT-028: build the per-server swarm-safety state (fresh lease registry + attribution log) over
        // the same token + shared snapshot/channel MT-027 used, then bind through the shared-safety path.
        let safety = SwarmSafetyState::new(token, snapshot, channel);
        Self::bind_with_safety_mode(safety, capture, true).await
    }

    /// Bind a server over an EXISTING [`SwarmSafetyState`] (MT-028). Use this when multiple per-token
    /// servers must SHARE one lease registry + attribution log (e.g. the concurrent harness binds N
    /// servers — one per agent token — that all contend on one registry and append to one log). The
    /// single-token live shell uses [`Self::bind`], which builds a per-server safety state.
    pub async fn bind_with_safety(
        safety: SwarmSafetyState<H>,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
    ) -> std::io::Result<Self> {
        Self::bind_with_safety_mode(safety, capture, false).await
    }

    async fn bind_with_safety_mode(
        safety: SwarmSafetyState<H>,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
        attribute_each_connection: bool,
    ) -> std::io::Result<Self> {
        Self::bind_with_safety_and_durability(safety, capture, attribute_each_connection, Arc::new(Mutex::new(None))).await
    }

    async fn bind_with_safety_and_durability(
        safety: SwarmSafetyState<H>,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
        attribute_each_connection: bool,
        durability: SharedArgusDurabilityBinding<H>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let tcp_addr = listener.local_addr()?.to_string();
        let (shutdown_tx, _) = watch::channel(false);

        let state = ServerState {
            safety: safety.clone(),
            capture,
            connection_counter: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            attribute_each_connection,
            durability,
            pending_receipts: Arc::new(Mutex::new(std::collections::HashMap::new())),
            receipt_slots: Arc::new(tokio::sync::Semaphore::new(DEFAULT_ACTION_CAPACITY)),
            diagnostic_owner: Arc::new(Mutex::new(None)),
        };

        // Reserve every advertised endpoint before publication, but do not spawn any detached accept
        // task until the owner-restricted binding is safely durable. A publication failure therefore
        // drops the listeners here and cannot leave an undiscoverable live server behind.
        #[cfg(target_os = "windows")]
        let prepared_pipe = Self::prepare_named_pipe();
        #[cfg(target_os = "windows")]
        let pipe_name = prepared_pipe.as_ref().map(|(name, _)| name.clone());
        #[cfg(not(target_os = "windows"))]
        let pipe_name = None;

        let binding = McpBinding::for_current_process(
            tcp_addr,
            pipe_name,
            state.safety.token.as_hex().to_owned(),
        )
        .map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("MCP process identity could not be verified: {error}"),
            )
        })?;
        let path = binding::write_binding(&binding).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("MCP discovery binding was not safely published: {error}"),
            )
        })?;
        tracing::info!(path = %path.display(), tcp = %binding.tcp_addr, "mcp binding written");

        // Spawn the TCP accept loop (detached background task — HBR-QUIET).
        {
            let state = state.clone();
            let mut shutdown_rx = shutdown_tx.subscribe();
            let connection_shutdown_tx = shutdown_tx.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = wait_for_shutdown(&mut shutdown_rx) => break,
                        accepted = listener.accept() => match accepted {
                            Ok((stream, _peer)) => {
                                let state = state.clone();
                                let shutdown_rx = connection_shutdown_tx.subscribe();
                                tokio::spawn(async move {
                                    if let Err(e) = serve_connection(stream, state, shutdown_rx).await {
                                        tracing::debug!(error = %e, "mcp tcp connection closed with error");
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "mcp tcp accept failed");
                            }
                        }
                    }
                }
                tracing::debug!("mcp tcp accept loop stopped");
            });
        }

        #[cfg(target_os = "windows")]
        if let Some((pipe_name, first)) = prepared_pipe {
            Self::spawn_named_pipe(&state, &shutdown_tx, pipe_name, first);
        }

        Ok(Self {
            binding,
            shutdown_tx,
            binding_removed: false,
            diagnostic_owner: state.diagnostic_owner.clone(),
            safety,
        })
    }

    /// Attach owned launch facts only. Success is not watcher health, adoption, persistence or shutdown proof.
    pub fn bind_diagnostic_owner(&self, session: &H::DiagSession, watcher: &H::Watcher) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        if *self.shutdown_tx.borrow() {
            return Err(Error::new(ErrorKind::NotConnected, "MCP server is shutting down"));
        }
        let facts = H::owner_facts(session, watcher)?;
        let session_id = uuid::Uuid::parse_str(&facts.session_id)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "Diagnostic session identity is invalid"))?;
        if !facts.session_is_current
            || facts.signed_session_id != session_id
            || facts.signed_parent_pid != self.binding.pid
            || facts.signed_watcher_pid != facts.watcher_child_pid
        {
            return Err(Error::new(ErrorKind::InvalidInput, "Diagnostic owner association does not match this process"));
        }
        let parent_process_birth = binding::process_birth_identity(self.binding.pid)
            .map_err(|_| Error::new(ErrorKind::NotConnected, "MCP process identity is unavailable"))?;
        if parent_process_birth != self.binding.process_birth {
            return Err(Error::new(ErrorKind::InvalidInput, "MCP process birth identity changed"));
        }
        if let binding::ProcessBirthIdentity::Windows { creation_time_100ns } = &parent_process_birth {
            if facts.signed_parent_creation_time_100ns != *creation_time_100ns {
                return Err(Error::new(ErrorKind::InvalidInput, "Signed watcher parent birth does not match MCP owner"));
            }
        }
        let attachment = DiagnosticOwnerAttachment {
            session_id: facts.session_id.clone(),
            ring_path: facts.ring_path.clone(),
            parent_pid: self.binding.pid,
            parent_process_birth,
            watcher_launch_pid: facts.signed_watcher_pid,
            watcher_launch_process_instance_id: facts.signed_process_instance_id,
            ring_version: facts.signed_ring_version,
            record_size: facts.signed_record_size,
        };
        let mut owner = self.diagnostic_owner.lock().unwrap_or_else(|error| error.into_inner());
        if *self.shutdown_tx.borrow() {
            return Err(Error::new(ErrorKind::NotConnected, "MCP server is shutting down"));
        }
        match owner.as_ref() {
            Some(current) if current == &attachment => Ok(()),
            Some(_) => Err(Error::new(ErrorKind::AlreadyExists, "A different diagnostic owner is already attached")),
            None => {
                *owner = Some(attachment);
                Ok(())
            }
        }
    }

    /// The production OS-window screenshot capture (focus-safe). Pass to [`Self::bind`] in the live app.
    pub fn os_window_capture(
    ) -> Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync> {
        Arc::new(H::capture_main_window)
    }

    /// Reserve the first Windows named-pipe instance without spawning a task. This lets binding
    /// publication fail cleanly before any accept loop exists.
    #[cfg(target_os = "windows")]
    fn prepare_named_pipe() -> Option<(String, tokio::net::windows::named_pipe::NamedPipeServer)> {
        use tokio::net::windows::named_pipe::ServerOptions;

        let pipe_name = format!(r"\\.\pipe\handshake_swarm_{}", std::process::id());
        match ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
        {
            Ok(server) => Some((pipe_name, server)),
            Err(error) => {
                tracing::warn!(error = %error, pipe = %pipe_name, "named pipe bind failed; running TCP-only");
                None
            }
        }
    }

    /// Spawn the Windows named-pipe accept loop only after the discovery binding is durable.
    #[cfg(target_os = "windows")]
    fn spawn_named_pipe(
        state: &ServerState<H>,
        shutdown_tx: &watch::Sender<bool>,
        pipe_name: String,
        first: tokio::net::windows::named_pipe::NamedPipeServer,
    ) {
        use tokio::net::windows::named_pipe::ServerOptions;

        let state = state.clone();
        let name = pipe_name.clone();
        let mut shutdown_rx = shutdown_tx.subscribe();
        let connection_shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            let mut server = first;
            loop {
                tokio::select! {
                    _ = wait_for_shutdown(&mut shutdown_rx) => break,
                    connected = server.connect() => {
                        match connected {
                            Ok(()) => {
                                // Hand the connected instance to a task; create the next instance to keep
                                // listening (the standard tokio named-pipe accept pattern).
                                let this = std::mem::replace(
                                    &mut server,
                                    match ServerOptions::new().create(&name) {
                                        Ok(s) => s,
                                        Err(e) => {
                                            tracing::warn!(error = %e, "named pipe re-create failed; stopping pipe loop");
                                            break;
                                        }
                                    },
                                );
                                let state = state.clone();
                                let connection_shutdown = connection_shutdown_tx.subscribe();
                                tokio::spawn(async move {
                                    if let Err(e) = serve_connection(this, state, connection_shutdown).await {
                                        tracing::debug!(error = %e, "mcp pipe connection closed with error");
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "named pipe connect failed");
                            }
                        }
                    }
                }
            }
            tracing::debug!("mcp named-pipe accept loop stopped");
        });
    }

    /// The bound localhost TCP address (e.g. `127.0.0.1:54321`).
    pub fn tcp_addr(&self) -> &str {
        &self.binding.tcp_addr
    }

    /// The Windows named-pipe path, if a pipe was bound.
    pub fn pipe_name(&self) -> Option<&str> {
        self.binding.pipe_name.as_deref()
    }

    /// The discovery binding (tcp/pipe/token/PID/process-birth identity).
    pub fn binding(&self) -> &McpBinding {
        &self.binding
    }

    /// MT-028: the shared attributed-action audit log every connection appends to. The live shell /
    /// diagnostics drain this for a post-hoc trace of which agent steered which widget; the concurrent
    /// harness test asserts the entry count + per-agent attribution after driving N clients.
    pub fn action_log(&self) -> &ActionLog {
        self.safety.log()
    }

    /// MT-028: the shared lease registry every connection contends on (for diagnostics / tests).
    pub fn leases(&self) -> &LeaseRegistry {
        self.safety.leases()
    }

    /// MT-028: the full shared swarm-safety state (lease registry + attribution log + token + shared
    /// snapshot/channel). Exposed so a diagnostic surface or test can reach all of it from one handle.
    pub fn safety(&self) -> &SwarmSafetyState<H> {
        &self.safety
    }

    pub fn binding_removed(&self) -> bool {
        self.binding_removed
    }

    /// Stop the accept loops and remove the discovery file. Idempotent.
    pub fn shutdown(&mut self) {
        if let Some(windows) = &self.safety.windows { windows.cancel_all(); }
        // Retain the shutdown state even if every accept loop has already stopped.
        self.shutdown_tx.send_replace(true);
        self.diagnostic_owner.lock().unwrap_or_else(|error| error.into_inner()).take();
        if !self.binding_removed {
            match binding::remove_binding(&self.binding) {
                Ok(()) => self.binding_removed = true,
                Err(e) => {
                    tracing::warn!(error = %e, "mcp binding file removal failed on shutdown");
                }
            }
        }
    }
}

impl<H: WireHost> Drop for SwarmMcpServer<H> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
}

/// Serve one connection: read newline-delimited JSON-RPC requests, dispatch, write newline-delimited
/// responses, until EOF or a fatal framing/IO error. Each connection has its own rate-limit bucket.
#[doc(hidden)]
pub async fn serve_connection<H, S>(
    stream: S,
    state: ServerState<H>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()>
where
    H: WireHost,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut limiter = RateLimiter::new(MAX_REQUESTS_PER_SEC);

    // One base McpSession per connection. A valid request client_session_id replaces its connection
    // qualification with a stable participant qualification, preserving attribution across reconnects.
    let connection_id = state
        .connection_counter
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let session = if state.attribute_each_connection {
        state.safety.session_for_connection(connection_id)
    } else {
        state.safety.session()
    };

    let mut line = String::new();
    let mut extension = H::ExtensionState::default();
    loop {
        line.clear();
        let n = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            _ = wait_for_extension_deadline(H::extension_deadline(&extension)) => break,
            result = read_line_bounded(&mut reader, &mut line, MAX_LINE_BYTES) => result?,
        };
        if n == 0 {
            break; // EOF
        }
        if *shutdown_rx.borrow() {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = handle_connection_line(
            trimmed,
            &state,
            &session,
            &mut limiter,
            &mut extension,
            &mut shutdown_rx,
        )
        .await?;
        let response_json = match response {
            ConnectionReply::Ordinary(_) if H::extension_armed(&extension) => break,
            ConnectionReply::Ordinary(value) => value,
            ConnectionReply::Extension(reply) => {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => break,
                    result = reply.write(&mut write_half) => result?,
                }
                continue;
            }
        };
        let mut out = serde_json::to_string(&response_json).unwrap_or_else(|_| {
            "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"serialize failed\"}}".to_owned()
        });
        out.push('\n');
        // A slow reader may resume after sign-out, even part way through a large capture.
        let denied = response_json.get("error").is_some_and(|error| error["code"] == ERR_UNAUTHORIZED);
        let validate = || {
            if !denied && retired(&state) {
                Err(extension_connection_error("Argus window context was retired"))
            } else {
                Ok(())
            }
        };
        let mut rest = out.as_bytes();
        while !rest.is_empty() {
            let written = std::future::poll_fn(|cx| {
                validate()?;
                std::pin::Pin::new(&mut write_half).poll_write(cx, rest)
            }).await?;
            if written == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            rest = &rest[written..];
        }
        std::future::poll_fn(|cx| {
            validate()?;
            std::pin::Pin::new(&mut write_half).poll_flush(cx)
        }).await?;
    }
    Ok(())
}

/// Parse + dispatch a single request line into a JSON-RPC response value. `async` because the dispatch
/// now AWAITS the per-widget lease (yielding the tokio worker instead of blocking it); the parse + rate
/// limit path stays synchronous. Rate-limit and envelope-parse failures map to well-formed JSON-RPC
/// errors. Tests `await` it on a current-thread runtime.
#[doc(hidden)]
pub async fn handle_line<H: WireHost>(
    line: &str,
    state: &ServerState<H>,
    session: &McpSession<H>,
    limiter: &mut RateLimiter,
) -> serde_json::Value {
    let (_shutdown, mut shutdown_rx) = watch::channel(false);
    let mut extension = H::ExtensionState::default();
    match handle_connection_line(line, state, session, limiter, &mut extension, &mut shutdown_rx)
        .await
        .unwrap()
    {
        ConnectionReply::Ordinary(value) => value,
        ConnectionReply::Extension(_) => panic!("an extension reply requires a live authenticated writer"),
    }
}

enum ConnectionReply {
    Ordinary(serde_json::Value),
    Extension(Box<dyn ExtensionReply>),
}

fn retired<H: WireHost>(state: &ServerState<H>) -> bool {
    state.safety.windows.as_ref().is_some_and(|windows| windows.lifetime.is_retired())
}

async fn wait_for_extension_deadline(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending::<()>().await,
    }
}

async fn handle_connection_line<H: WireHost>(
    line: &str,
    state: &ServerState<H>,
    session: &McpSession<H>,
    limiter: &mut RateLimiter,
    owned: &mut H::ExtensionState,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> std::io::Result<ConnectionReply> {
    // Rate limit BEFORE parsing/dispatch so a flood cannot even reach the auth/tool path.
    if !limiter.allow() {
        return Ok(ConnectionReply::Ordinary(serde_json::json!({
            "jsonrpc": "2.0",
            "id": serde_json::Value::Null,
            "error": { "code": ERR_RATE_LIMITED, "message": "Rate limited" },
        })));
    }

    let value: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Ok(ConnectionReply::Ordinary(serde_json::json!({
                "jsonrpc": "2.0",
                "id": serde_json::Value::Null,
                "error": { "code": ERR_INVALID_PARAMS, "message": format!("invalid JSON: {e}") },
            })));
        }
    };
    let request = match McpRequest::from_json(&value) {
        Ok(r) => r,
        Err(e) => {
            // Preserve the request id if present so the client can correlate the error.
            let id = value.get("id").cloned().unwrap_or(serde_json::Value::Null);
            return Ok(ConnectionReply::Ordinary(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": e.code, "message": e.message },
            })));
        }
    };

    let denied = || McpResponse::error(request.id.clone(), McpError::general(ERR_UNAUTHORIZED, "Unauthorized"));
    if retired(state) {
        return Ok(ConnectionReply::Ordinary(denied().to_json()));
    }
    let attributed_session = match value.get("client_session_id") {
        None => None,
        Some(serde_json::Value::String(id))
            if !id.is_empty()
                && id.len() <= 64
                && id.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                }) =>
        {
            Some(state.safety.session_for_client(id))
        }
        Some(_) => {
            return Ok(ConnectionReply::Ordinary(serde_json::json!({
                "jsonrpc": "2.0",
                "id": request.id,
                "error": { "code": ERR_INVALID_PARAMS, "message": "client_session_id must be 1..=64 ASCII letters, digits, '-', '_' or '.'" },
            })));
        }
    };

    let agent_label = match value.get("agent_label") {
        Some(serde_json::Value::String(label))
            if !label.is_empty()
                && label.len() <= 96
                && label.bytes().all(|byte| byte.is_ascii_graphic()) => label.clone(),
        None if state.safety.windows.is_none() => String::new(),
        _ => {
            return Ok(ConnectionReply::Ordinary(serde_json::json!({
                "jsonrpc": "2.0",
                "id": request.id,
                "error": { "code": ERR_INVALID_PARAMS, "message": "agent_label must be 1..=96 ASCII graphic characters" },
            })));
        }
    };
    let labeled_session = attributed_session
        .as_ref()
        .unwrap_or(session)
        .clone()
        .with_agent_label(agent_label)
        .with_registry_scope(state.safety.windows.as_ref());
    if H::EXTENSION_METHOD == Some(request.method.as_str()) {
        let dispatched = tokio::select! {
            biased;
            _ = wait_for_shutdown(shutdown_rx) => {
                return Err(extension_connection_error("Server shut down during divider witness"));
            }
            response = H::dispatch_extension(&request, &labeled_session, &state.safety, owned) => response,
        };
        let response = match dispatched {
            Ok(ExtensionDispatch::Rejected(error)) if !H::extension_armed(owned) => {
                return Ok(ConnectionReply::Ordinary(error.to_json()));
            }
            Ok(ExtensionDispatch::Rejected(_)) => {
                return Err(extension_connection_error("An armed connection rejected a divider request"));
            }
            Ok(ExtensionDispatch::Reply(reply)) => ConnectionReply::Extension(reply),
            Err(error) => return Err(error),
        };
        return Ok(response);
    }
    if H::extension_armed(owned) {
        return Err(extension_connection_error("An armed connection accepts only the owning finish request"));
    }
    let response = dispatch_with_session(&request, &labeled_session, state).await;
    Ok(ConnectionReply::Ordinary(if retired(state) { denied() } else { response }.to_json()))
}

/// The longest a capture request may take from admission to answer.
const CAPTURE_REQUEST_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Dispatch one request through `session` so MT-028 leasing + attribution are applied, taking each
/// shared lock for the MINIMUM span:
///
/// - [`McpSession::dispatch_shared_async`] takes the snapshot lock only to clone a complete current-frame
///   snapshot, and repeats that cheap clone before a mutation retry so the request never resolves against
///   the pre-wait tree;
/// - the channel lock is NOT taken here — [`McpSession::dispatch_shared_async`] takes it ONLY for the
///   brief resolve+enqueue, AFTER acquiring the per-widget lease, and never across the lease wait. This
///   is the MAJOR fix: the global channel lock no longer serializes all dispatch, so the per-widget
///   lease is the real contention point (same widget serializes; different widgets proceed concurrently;
///   reads interleave).
///
/// `async` because the lease wait is now `tokio::time::sleep`-based, yielding the worker thread.
///
/// The per-connection session is the fallback identity. A valid top-level `client_session_id` selects
/// a token-scoped stable participant session for this request, so reconnects do not fragment receipts.
async fn dispatch_with_session<H: WireHost>(
    request: &McpRequest,
    session: &McpSession<H>,
    state: &ServerState<H>,
) -> McpResponse {
    let response = if ArgusMethod::from_wire_name(&request.method) == Some(ArgusMethod::Screenshot) {
        // Every step of a capture has its own limit; this one covers the whole request, so that a caller is
        // refused and never left waiting.
        tokio::time::timeout(CAPTURE_REQUEST_LIMIT, dispatch_admitted(request, session, state))
            .await
            .unwrap_or_else(|_| McpResponse::error(
                request.id.clone(),
                McpError::general(ERR_TOOL_FAILED, "Argus capture request exceeded its time limit"),
            ))
    } else {
        dispatch_admitted(request, session, state).await
    };
    // AC215-10: every Argus outcome reaches the host's diagnostics as closed codes, never as text.
    if let Some((operation, outcome)) = crate::diagnostics::classify(&request.method, &response) {
        H::observed(state.safety.windows.as_ref().map(|windows| windows.divider_witness.as_ref()), operation, outcome);
    }
    response
}

async fn dispatch_admitted<H: WireHost>(
    request: &McpRequest,
    session: &McpSession<H>,
    state: &ServerState<H>,
) -> McpResponse {
    {
        let mut pending = state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner());
        if state.safety.windows.is_some() && state.safety.token.matches(&request.session_token) {
            if let Some(original) = request.params.get("action_id")
                .and_then(|value| value.as_str())
                .and_then(|action_id| pending.get(action_id))
            {
                if H::receipt_fields(&original.envelope).agent_label != session.agent_label() {
                    return McpResponse::error(
                        request.id.clone(),
                        McpError::general(
                            ERR_INVALID_PARAMS,
                            "agent_label does not match the original pending action; no reconciliation dispatched",
                        ),
                    );
                }
            }
        }
        for receipt in pending.values_mut() {
            if !durability_binding_is_current(state, &receipt.binding) {
                receipt.reservation.take();
            }
        }
    }
    if let Some(windows) = &state.safety.windows {
        if !state.safety.token.matches(&request.session_token) {
            return McpResponse::error(request.id.clone(), McpError::general(ERR_UNAUTHORIZED, "Unauthorized"));
        }
        let include_workspace_activation_readback = match workspace_activation_readback_requested(request) {
            Ok(requested) => requested,
            Err(error) => return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, error)),
        };
        if include_workspace_activation_readback && (
            request.params.get("window_id").and_then(|value| value.as_str()) != Some(MAIN_WINDOW_ID)
                || request.params.get("window_epoch").and_then(|value| value.as_u64()).is_none()
                || request.params.get("action_id").is_some()
        ) {
            return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS,
                "Workspace activation readback requires the main window epoch and no action reconciliation selector"));
        }
        // The app draws the tree only when it is asked for: ask, and wait for one newer than this request.
        if request.params.get("action_id").is_none()
            && request.params.get("window_id").is_none_or(|id| id.as_str() == Some(MAIN_WINDOW_ID))
        {
            let fresh = windows.fresh_root_snapshot().await;
            if let (Err(error), false) = (fresh, ArgusMethod::from_wire_name(&request.method) == Some(ArgusMethod::ListWindows)) {
                return McpResponse::error(request.id.clone(), McpError::general(ERR_TOOL_FAILED, error));
            }
        }
        // Preserve selectorless screenshot requests on registered production servers without
        // bypassing main-window/account/workspace lifetime admission.
        let implicit_capture = if ArgusMethod::from_wire_name(&request.method) == Some(ArgusMethod::Screenshot)
            && request.params.get("window_id").is_none()
        {
            let main = match windows.get(MAIN_WINDOW_ID) {
                Ok(window) => window,
                Err(error) => return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, error)),
            };
            let admission = match request.params.get("expected_revision") {
                Some(value) => match value.as_u64() {
                    Some(revision) => windows.admit_capture(&main, revision).map(|ticket| (revision, ticket)),
                    None => Err("expected_revision must be an unsigned integer".to_owned()),
                },
                None => windows.admit_current_capture(&main),
            };
            let (revision, ticket) = match admission {
                Ok(admission) => admission,
                Err(error) => return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, error)),
            };
            let mut routed = request.clone();
            let mut params = routed.params.as_object().cloned().unwrap_or_default();
            params.insert("window_id".to_owned(), serde_json::Value::String(MAIN_WINDOW_ID.to_owned()));
            params.insert("expected_revision".to_owned(), serde_json::Value::from(revision));
            routed.params = serde_json::Value::Object(params);
            Some((routed, ticket))
        } else { None };
        let request = implicit_capture.as_ref().map(|(request, _)| request).unwrap_or(request);
        if ArgusMethod::from_wire_name(&request.method) == Some(ArgusMethod::ListWindows) {
            return McpResponse::ok_value(request.id.clone(), serde_json::json!({"windows": windows.list()}));
        }
        if let Some(selector) = request.params.get("window_id") {
            let Some(window_id) = selector.as_str().filter(|id| !id.is_empty()) else {
                return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, "window_id must be a nonempty string"));
            };
            if let Some(action_id) = request.params.get("action_id") {
                let Some(action_id) = action_id.as_str() else {
                    return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, "action_id must reference an original pending action"));
                };
                let pending = state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner())
                    .get(action_id).map(|pending| (pending.envelope.clone(), pending.binding.clone(), pending.receipt_value.clone()));
                let Some((envelope, binding, mut value)) = pending else {
                    return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, "Original pending action is unavailable; no mutation dispatched"));
                };
                let original = H::receipt_fields(&envelope);
                if original.window_id != window_id || original.agent_id != session.agent_id()
                    || original.action != request.method
                    || request.params.get("target").and_then(|v| v.as_str()) != Some(original.author_id)
                    || request.params.get("expected_revision").and_then(|v| v.as_u64()) != Some(original.before_revision)
                    || !durability_authority_is_current(state, &binding)
                {
                    return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, "Original action/context does not match; no mutation dispatched"));
                }
                match H::reconcile_receipt(binding.client.clone(), envelope.clone()).await {
                    Ok(Some(event_id)) if durability_authority_is_current(state, &binding) => {
                        apply_durable_record(&mut value, &event_id);
                        state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner()).remove(action_id);
                    }
                    Ok(_) => set_durability_error(&mut value, "Original action has no currently visible canonical durability receipt"),
                    Err(error) => set_durability_error(&mut value, &error),
                }
                return McpResponse::ok_value(request.id.clone(), value);
            }
            let window = match windows.get(window_id) {
                Ok(window) => window,
                Err(error) => return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, error)),
            };
            let scoped = session.for_window(window.clone());
            let Some(expected) = request.params.get("expected_revision").and_then(|v| v.as_u64()) else {
                return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, "expected_revision is required"));
            };
            let validity = match implicit_capture.as_ref() {
                Some((_, ticket)) => ticket.validate().map(|_| ()),
                None => window.validate(expected),
            };
            if let Err(error) = validity {
                return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, error));
            }
            if let Some(epoch) = request.params.get("window_epoch") {
                if epoch.as_u64() != Some(window.epoch) {
                    return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, "Argus window epoch is stale"));
                }
            }
            let capture_ticket = if ArgusMethod::from_wire_name(&request.method) == Some(ArgusMethod::Screenshot) {
                match implicit_capture.as_ref() {
                    Some((_, ticket)) => Some(ticket.clone()),
                    None => match windows.admit_capture(&window, expected) {
                        Ok(ticket) => Some(ticket),
                        Err(error) => return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, error)),
                    },
                }
            } else { None };
            let activation_readback_ticket = if include_workspace_activation_readback {
                match windows.admit_workspace_activation_readback(&window, expected) {
                    Ok(ticket) => Some(ticket),
                    Err(error) => return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, error)),
                }
            } else { None };
            let mut reservation = if ArgusMethod::from_wire_name(&request.method).is_some_and(|m| m.is_mutating()) {
                if state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner()).len() >= ACTION_LOG_CAPACITY {
                    return McpResponse::error(request.id.clone(), McpError::general(ERR_RATE_LIMITED, "Unresolved original receipt retention is full; reconcile original actions"));
                }
                match state.receipt_slots.clone().try_acquire_owned() {
                    Ok(reservation) => Some(reservation),
                    Err(_) => return McpResponse::error(request.id.clone(), McpError::general(ERR_RATE_LIMITED, "Original durable receipt capacity is occupied")),
                }
            } else { None };
            let original_binding = state.durability.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let capture = state.capture.clone();
            let target = window.descriptor.clone();
            let worker_capture_ticket = capture_ticket.clone();
            let attribution = capture_ticket.as_ref().map(|_| {
                use sha2::{Digest, Sha256};
                frame_capture::CaptureAttribution {
                    agent_label: scoped.agent_label().to_owned(),
                    session: scoped.agent_id().to_owned(),
                    correlation: format!("{:x}", Sha256::digest(request.id.to_string().as_bytes())),
                    window_epoch: window.epoch,
                    admitted_revision: expected,
                }
            });
            let capture_window = window.clone();
            let window_state = windows.divider_witness.clone();
            let result = scoped.dispatch_shared_async(request, &window.snapshot, &window.channel, move || {
                let ticket = worker_capture_ticket.as_ref()
                    .ok_or_else(|| ScreenshotError("Argus capture was not admitted".to_owned()))?;
                ticket.validate().map_err(ScreenshotError)?;
                let context = attribution.ok_or_else(|| ScreenshotError("Argus capture was not attributed".to_owned()))?;
                let result = H::capture_admitted(&capture_window, &window_state, capture.as_ref(), context);
                ticket.validate().map_err(ScreenshotError)?;
                // The reply names the window it shows and the process that drew it.
                result.map(|mut shot| {
                    shot.viewport_id.get_or_insert_with(|| format!("{:?}", target.viewport_id));
                    shot.title.get_or_insert_with(|| target.title.clone());
                    shot.pid.get_or_insert_with(std::process::id);
                    shot
                })
            }).await;
            let mut result = result;
            let mut published_revision = expected;
            if let Some(ticket) = capture_ticket.as_ref() {
                // The existing revision field is a UI-publication CAS value, not an atomic image/tree association.
                published_revision = match ticket.validate() {
                    Ok(revision) => revision,
                    Err(error) => return McpResponse::error(request.id.clone(), ScreenshotError(error).into()),
                };
            }
            if ArgusMethod::from_wire_name(&request.method).is_some_and(|m| m.is_mutating()) {
                let receipt_id = result.result_ref().ok().and_then(|v| v.get("receipt_id")).and_then(|v| v.as_u64());
                if let Some(receipt_id) = receipt_id {
                    H::action_queued(&windows.divider_witness, window_id);
                    let deadline = std::time::Instant::now() + ACTION_LEASE_TIMEOUT;
                    loop {
                        let (receipt, receipt_revision) = {
                            let _snapshot = window.snapshot.lock().unwrap_or_else(|e| e.into_inner());
                            let mut channel = window.channel.lock().unwrap_or_else(|e| e.into_inner());
                            (channel.receipts().into_iter().find(|r| r.receipt_id == receipt_id), window.revision())
                        };
                        match receipt {
                            Some(receipt) if !matches!(receipt.status, ActionReceiptStatus::Queued | ActionReceiptStatus::Dispatched) => {
                                published_revision = receipt_revision;
                                let mut value = serde_json::to_value(&receipt).unwrap_or(serde_json::Value::Null);
                                if let Some(object) = value.as_object_mut() {
                                    object.insert("before_revision".to_owned(), serde_json::Value::from(expected));
                                    object.insert("after_revision".to_owned(), serde_json::Value::from(receipt_revision));
                                    object.insert("agent_id".to_owned(), serde_json::Value::String(scoped.agent_id().to_owned()));
                                    object.insert("agent_label".to_owned(), serde_json::Value::String(scoped.agent_label().to_owned()));
                                    object.insert("durability_error".to_owned(), serde_json::Value::String("Authenticated durable Argus receipt persistence is not bound".to_owned()));
                                }
                                if let Some(binding) = original_binding.as_ref().filter(|binding| durability_binding_is_current(state, binding)) {
                                    if let (Some(secret), Some(reservation)) = ((binding.signing_secret)(), reservation.take()) {
                                        let fields = ReceiptFields {
                                            diagnostics_session_id: binding.diagnostics_session_id,
                                            action_id: &receipt.action_id,
                                            action: &request.method,
                                            connection_id: session.agent_id(),
                                            agent_id: scoped.agent_id(),
                                            agent_label: scoped.agent_label(),
                                            window_id,
                                            author_id: &receipt.target,
                                            before_revision: expected,
                                            after_revision: Some(receipt_revision),
                                            status: if receipt.status == ActionReceiptStatus::Applied { "applied" } else { "failed" },
                                        };
                                        match H::seal_receipt(fields, &secret) {
                                            Ok(envelope) => {
                                                state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner()).insert(receipt.action_id.clone(), PendingDurableReceipt {
                                                    envelope: envelope.clone(), binding: binding.clone(), receipt_value: value.clone(), reservation: Some(reservation),
                                                });
                                                match H::persist_receipt(binding.client.clone(), envelope).await {
                                                    Ok(event_id) if durability_binding_is_current(state, binding) => {
                                                        apply_durable_record(&mut value, &event_id);
                                                        state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner()).remove(&receipt.action_id);
                                                    }
                                                    Ok(_) => set_durability_error(&mut value, "Authenticated action context changed during persistence"),
                                                    Err(error) => set_durability_error(&mut value, &error),
                                                }
                                            }
                                            Err(error) => set_durability_error(&mut value, &error),
                                        }
                                    }
                                }
                                result = McpResponse::ok_value(request.id.clone(), value);
                                break;
                            }
                            None => { result = McpResponse::error(request.id.clone(), McpError::general(ERR_TOOL_FAILED, "Argus receipt is unavailable")); break; }
                            _ if std::time::Instant::now() >= deadline => { result = McpResponse::error(request.id.clone(), McpError::general(ERR_TOOL_FAILED, "Argus receipt observation timed out")); break; }
                            _ => tokio::time::sleep(std::time::Duration::from_millis(2)).await,
                        }
                    }
                }
            } else if ArgusMethod::from_wire_name(&request.method) == Some(ArgusMethod::Inspect) {
                if let Ok(value) = &mut result.payload { *value = serde_json::json!({"snapshot": value.clone()}); }
            }
            if let Some(ticket) = activation_readback_ticket.as_ref().filter(|_| result.payload.is_ok()) {
                let readback = ticket.fetch().await;
                if readback["status"] == "stale" {
                    // Do not return the pre-await tree after a privacy/window retirement.
                    result = McpResponse::ok_value(request.id.clone(), serde_json::json!({
                        "snapshot":null,"workspace_activation_readback":readback,
                    }));
                } else if let Ok(serde_json::Value::Object(value)) = &mut result.payload {
                    value.insert("workspace_activation_readback".to_owned(), readback);
                }
            }
            if let Ok(value) = &mut result.payload {
                if let Some(object) = value.as_object_mut() {
                    object.insert("window_id".to_owned(), serde_json::Value::String(window_id.to_owned()));
                    object.insert("window_epoch".to_owned(), serde_json::Value::from(window.epoch));
                    object.insert("revision".to_owned(), serde_json::Value::from(published_revision));
                    if capture_ticket.is_some() {
                        object.insert("admitted_revision".to_owned(), serde_json::Value::from(expected));
                        object.insert("publication_revision".to_owned(), serde_json::Value::from(published_revision));
                        // ScreenshotResult supplies image/time/viewport correlation but no exact UI revision.
                        object.insert("captured_revision".to_owned(), serde_json::Value::Null);
                    }
                    if ArgusMethod::from_wire_name(&request.method) == Some(ArgusMethod::Inspect) {
                        // AC215-3: a host that owns its windows states physical size and scale beside the logical
                        // viewport. Left out when the tree being answered was laid out for another size.
                        if let Some(geometry) = H::window_geometry(&windows.divider_witness, window_id) {
                            let (width, height) = geometry.logical_size();
                            let same_frame = object.get("snapshot").is_some_and(|tree| {
                                tree["viewport"]["w"].as_f64().is_some_and(|w| w as f32 == width)
                                    && tree["viewport"]["h"].as_f64().is_some_and(|h| h as f32 == height)
                            });
                            if same_frame {
                                object.insert("window_geometry".to_owned(), serde_json::json!({
                                    "physical_width": geometry.physical_width,
                                    "physical_height": geometry.physical_height,
                                    "scale": geometry.scale,
                                }));
                            }
                        }
                        let owner = state.diagnostic_owner.lock().unwrap_or_else(|error| error.into_inner()).clone();
                        let observation = owner.map(|owner| {
                            let (last_events, dropped_count) = H::diagnostics_observation();
                            serde_json::json!({
                                "owner_association": owner,
                                "last_events": last_events,
                                "dropped_count": dropped_count,
                            })
                        });
                        object.insert("internal_diagnostics".to_owned(), observation.unwrap_or(serde_json::Value::Null));
                    }
                }
            }
            return result;
        }
    }
    let capture = state.capture.clone();
    let response = session
        .dispatch_shared_async(
            request,
            &state.safety.snapshot,
            &state.safety.channel,
            move || capture(),
        )
        .await;
    if let Some(windows) = &state.safety.windows {
        if response.result_ref().is_ok_and(|value| value["queued"] == true) {
            H::action_queued(&windows.divider_witness, MAIN_WINDOW_ID);
        }
    }
    response
}

fn extension_connection_error(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, message.into())
}

/// Read one `\n`-terminated line into `buf`, but error out (rather than buffer unboundedly) once the
/// pending line exceeds `max_bytes` (red-team: unbounded-line OOM). Returns bytes read (0 on EOF).
async fn read_line_bounded<R>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: usize,
) -> std::io::Result<usize>
where
    R: AsyncBufReadExt + Unpin,
{
    let mut bytes = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            break; // EOF
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            bytes.extend_from_slice(&available[..=pos]);
            reader.consume(pos + 1);
            break;
        } else {
            bytes.extend_from_slice(available);
            let consumed = available.len();
            reader.consume(consumed);
            if bytes.len() > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "request line exceeds max length",
                ));
            }
        }
    }
    let n = bytes.len();
    match String::from_utf8(bytes) {
        Ok(s) => {
            buf.push_str(&s);
            Ok(n)
        }
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "request line is not valid UTF-8",
        )),
    }
}

/// A simple per-connection token-bucket rate limiter: refills `rate` tokens per second, one token per
/// request. Used to reject an action flood with `-32003` before it reaches the UI frame loop.
#[doc(hidden)]
pub struct RateLimiter {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last: std::time::Instant,
}

impl RateLimiter {
    pub fn new(rate_per_sec: u32) -> Self {
        let cap = rate_per_sec.max(1) as f64;
        Self {
            capacity: cap,
            tokens: cap,
            refill_per_sec: cap,
            last: std::time::Instant::now(),
        }
    }

    /// Try to consume one token; returns true if allowed. Refills based on elapsed wall time.
    pub fn allow(&mut self) -> bool {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}
