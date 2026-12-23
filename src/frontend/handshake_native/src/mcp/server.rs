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
//! The server tasks run on the app's tokio runtime, concurrently with the egui UI thread, so the state
//! shared with the app is behind `Arc<Mutex<_>>`:
//!
//! - `snapshot: Arc<Mutex<UiTreeSnapshot>>` — the latest UI-tree snapshot the egui frame loop publishes
//!   each frame. `list_widgets` clones it; `click_widget`/`set_value` resolve their target against it.
//! - `channel: Arc<Mutex<ActionChannel>>` — the bounded action queue. The server ENQUEUES resolved
//!   actions; the egui frame loop DRAINS them via `drain_into_events` and feeds them to egui.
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
//!   with JSON-RPC `-32003` instead of saturating the egui frame loop.
//! - Bounded line length on reads — a malicious client cannot OOM the server with one huge line.
//! - Named-pipe bind failure is non-fatal — the server continues TCP-only and records that honestly.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::accessibility::UiTreeSnapshot;
use crate::mcp::action::ActionChannel;
use crate::mcp::attribution::ActionLog;
use crate::mcp::binding::{self, McpBinding};
use crate::mcp::leases::LeaseRegistry;
use crate::mcp::screenshot::{capture_handshake_window, ScreenshotError, ScreenshotResult};
use crate::mcp::session::{McpSession, SwarmSafetyState};
use crate::mcp::tools::{
    McpRequest, McpResponse, SessionToken, ERR_INVALID_PARAMS, ERR_RATE_LIMITED,
};

fn durability_binding_is_current(state: &ServerState, binding: &ArgusDurabilityBinding) -> bool {
    state.durability.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        .is_some_and(|current| current.generation == binding.generation && current.diagnostics_session_id == binding.diagnostics_session_id)
}

fn set_durability_error(value: &mut serde_json::Value, error: &str) {
    if let Some(object) = value.as_object_mut() {
        object.insert("durability_error".to_owned(), serde_json::Value::String(error.to_owned()));
    }
}

fn durability_authority_is_current(state: &ServerState, binding: &ArgusDurabilityBinding) -> bool {
    state.durability.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        .is_some_and(|current| current.diagnostics_session_id == binding.diagnostics_session_id
            && current.client.has_same_active_authority(&binding.client))
}

fn apply_durable_record(value: &mut serde_json::Value, record: &crate::backend_client::ArgusActionDurabilityRecord) {
    if let Some(object) = value.as_object_mut() {
        object.insert("evidence_ref".to_owned(), serde_json::Value::String(format!("eventledger://{}", record.event_ledger_event_id)));
        object.insert("durability_error".to_owned(), serde_json::Value::Null);
    }
}

fn workspace_activation_readback_requested(request: &McpRequest) -> Result<bool, &'static str> {
    let requested = match request.params.get("include_workspace_activation_readback") {
        None | Some(serde_json::Value::Bool(false)) => false,
        Some(serde_json::Value::Bool(true)) => true,
        _ => return Err("include_workspace_activation_readback must be a boolean"),
    };
    if requested && super::argus::ArgusMethod::from_wire_name(&request.method)
        != Some(super::argus::ArgusMethod::Inspect)
    { return Err("Workspace activation readback is available only through argus.inspect"); }
    Ok(requested)
}

#[derive(Clone)]
pub struct ArgusDurabilityBinding {
    pub generation: u64,
    pub diagnostics_session_id: uuid::Uuid,
    pub client: crate::backend_client::ArgusActionReceiptClient,
    pub signing_secret: Arc<dyn Fn() -> Option<zeroize::Zeroizing<[u8; 32]>> + Send + Sync>,
}

pub type SharedArgusDurabilityBinding = Arc<Mutex<Option<ArgusDurabilityBinding>>>;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct DiagnosticOwnerAttachment {
    session_id: String,
    ring_path: std::path::PathBuf,
    parent_pid: u32,
    parent_process_birth: binding::ProcessBirthIdentity,
    watcher_launch_pid: u32,
    watcher_launch_process_instance_id: uuid::Uuid,
    ring_version: u32,
    record_size: u32,
}

struct PendingDurableReceipt {
    envelope: crate::backend_client::ArgusActionReceiptEnvelope,
    binding: ArgusDurabilityBinding,
    receipt_value: serde_json::Value,
    reservation: Option<tokio::sync::OwnedSemaphorePermit>,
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
pub struct SwarmMcpServer {
    /// The resolved binding (tcp addr, pipe name, token) — also persisted to the discovery file.
    binding: McpBinding,
    /// Broadcast sender the accept loops select on; sending (or dropping) signals shutdown.
    shutdown_tx: watch::Sender<bool>,
    /// Whether the binding file has already been removed (so shutdown is idempotent).
    binding_removed: bool,
    /// MT-028: the shared swarm-safety state (lease registry + attribution log) every connection uses.
    /// Exposed so the live shell / diagnostics can read the attributed action log and the concurrent
    /// harness test can assert leasing + attribution after driving N clients over the wire.
    safety: SwarmSafetyState,
    diagnostic_owner: Arc<Mutex<Option<DiagnosticOwnerAttachment>>>,
}

/// The shared steering state the server's connection tasks read/write, cloned into each task. MT-028:
/// it now carries the [`SwarmSafetyState`] (lease registry + attribution log + token + shared snapshot/
/// channel) so every connection dispatches through a per-connection [`McpSession`] that applies leasing
/// and attribution consistently.
#[derive(Clone)]
struct ServerState {
    /// The shared swarm-safety state. Each connection derives its own [`McpSession`] from this; the
    /// lease registry + attribution log are SHARED across connections (so leasing/attribution are
    /// global), while `snapshot` + `channel` are the same `Arc<Mutex<_>>` the egui frame loop owns.
    safety: SwarmSafetyState,
    /// The screenshot capture used by the `screenshot` tool. Boxed so tests can inject an
    /// offscreen-render closure in place of the OS-window grab.
    capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
    connection_counter: Arc<std::sync::atomic::AtomicU64>,
    attribute_each_connection: bool,
    durability: SharedArgusDurabilityBinding,
    pending_receipts: Arc<Mutex<std::collections::HashMap<String, PendingDurableReceipt>>>,
    receipt_slots: Arc<tokio::sync::Semaphore>,
    diagnostic_owner: Arc<Mutex<Option<DiagnosticOwnerAttachment>>>,
}

impl SwarmMcpServer {
    pub async fn bind_with_windows(
        token: SessionToken,
        snapshot: Arc<Mutex<UiTreeSnapshot>>,
        channel: Arc<Mutex<ActionChannel>>,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
        windows: Arc<Mutex<super::argus::WindowSnapshotRegistry>>,
    ) -> std::io::Result<Self> {
        Self::bind_with_windows_and_durability(token, snapshot, channel, capture, windows, Arc::new(Mutex::new(None))).await
    }

    pub async fn bind_with_windows_and_durability(
        token: SessionToken,
        snapshot: Arc<Mutex<UiTreeSnapshot>>,
        channel: Arc<Mutex<ActionChannel>>,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
        windows: Arc<Mutex<super::argus::WindowSnapshotRegistry>>,
        durability: SharedArgusDurabilityBinding,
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
        channel: Arc<Mutex<ActionChannel>>,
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
        safety: SwarmSafetyState,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
    ) -> std::io::Result<Self> {
        Self::bind_with_safety_mode(safety, capture, false).await
    }

    async fn bind_with_safety_mode(
        safety: SwarmSafetyState,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
        attribute_each_connection: bool,
    ) -> std::io::Result<Self> {
        Self::bind_with_safety_and_durability(safety, capture, attribute_each_connection, Arc::new(Mutex::new(None))).await
    }

    async fn bind_with_safety_and_durability(
        safety: SwarmSafetyState,
        capture: Arc<dyn Fn() -> Result<ScreenshotResult, ScreenshotError> + Send + Sync>,
        attribute_each_connection: bool,
        durability: SharedArgusDurabilityBinding,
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
            receipt_slots: Arc::new(tokio::sync::Semaphore::new(super::action::DEFAULT_ACTION_CAPACITY)),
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
    pub fn bind_diagnostic_owner(
        &self,
        session: &crate::diagnostics::DiagSession,
        watcher: &crate::diagnostics::PalmistryHandle,
    ) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        if *self.shutdown_tx.borrow() {
            return Err(Error::new(ErrorKind::NotConnected, "MCP server is shutting down"));
        }
        let signed = watcher.signed_ready().ok_or_else(|| {
            Error::new(ErrorKind::NotConnected, "Owned watcher signed launch association is unavailable")
        })?;
        let session_id = uuid::Uuid::parse_str(&session.session_id)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "Diagnostic session identity is invalid"))?;
        if crate::diagnostics::process_session_id() != Some(session.session_id.as_str())
            || !crate::diagnostics::has_ring_writer()
            || signed.identity.session_id != session_id
            || signed.identity.parent_pid != self.binding.pid
            || signed.identity.watcher_pid != watcher.child_id()
        {
            return Err(Error::new(ErrorKind::InvalidInput, "Diagnostic owner association does not match this process"));
        }
        let parent_process_birth = binding::process_birth_identity(self.binding.pid)
            .map_err(|_| Error::new(ErrorKind::NotConnected, "MCP process identity is unavailable"))?;
        if parent_process_birth != self.binding.process_birth {
            return Err(Error::new(ErrorKind::InvalidInput, "MCP process birth identity changed"));
        }
        if let binding::ProcessBirthIdentity::Windows { creation_time_100ns } = &parent_process_birth {
            if signed.identity.parent_os_creation_time_100ns != *creation_time_100ns {
                return Err(Error::new(ErrorKind::InvalidInput, "Signed watcher parent birth does not match MCP owner"));
            }
        }
        let attachment = DiagnosticOwnerAttachment {
            session_id: session.session_id.clone(),
            ring_path: session.ring_path.clone(),
            parent_pid: self.binding.pid,
            parent_process_birth,
            watcher_launch_pid: signed.identity.watcher_pid,
            watcher_launch_process_instance_id: signed.identity.process_instance_id,
            ring_version: signed.identity.ring_version,
            record_size: signed.identity.record_size,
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
        Arc::new(capture_handshake_window)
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
        state: &ServerState,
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
    pub fn safety(&self) -> &SwarmSafetyState {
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

impl Drop for SwarmMcpServer {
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
async fn serve_connection<S>(
    stream: S,
    state: ServerState,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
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
    let mut divider_witness: Option<ConnectionDividerWitness> = None;
    loop {
        line.clear();
        let n = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            _ = wait_for_divider_deadline(divider_witness.as_ref().map(|w| w.capture.deadline())) => break,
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
            &mut divider_witness,
            &mut shutdown_rx,
        )
        .await?;
        let response_json = match response {
            ConnectionReply::Ordinary(_) if divider_witness.is_some() => break,
            ConnectionReply::Ordinary(value) => value,
            ConnectionReply::Divider(reply) => {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown_rx) => break,
                    result = write_divider_reply(&mut write_half, reply) => result?,
                }
                continue;
            }
        };
        let mut out = serde_json::to_string(&response_json).unwrap_or_else(|_| {
            "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"serialize failed\"}}".to_owned()
        });
        out.push('\n');
        write_half.write_all(out.as_bytes()).await?;
        write_half.flush().await?;
    }
    Ok(())
}

/// Parse + dispatch a single request line into a JSON-RPC response value. `async` because the dispatch
/// now AWAITS the per-widget lease (yielding the tokio worker instead of blocking it); the parse + rate
/// limit path stays synchronous. Rate-limit and envelope-parse failures map to well-formed JSON-RPC
/// errors. Tests `await` it on a current-thread runtime.
#[cfg(test)]
async fn handle_line(
    line: &str,
    state: &ServerState,
    session: &McpSession,
    limiter: &mut RateLimiter,
) -> serde_json::Value {
    let (_shutdown, mut shutdown_rx) = watch::channel(false);
    match handle_connection_line(line, state, session, limiter, &mut None, &mut shutdown_rx)
        .await
        .unwrap()
    {
        ConnectionReply::Ordinary(value) => value,
        ConnectionReply::Divider(_) => panic!("Divider witness requires a live authenticated writer"),
    }
}

enum ConnectionReply {
    Ordinary(serde_json::Value),
    Divider(DividerReply),
}

async fn wait_for_divider_deadline(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending::<()>().await,
    }
}

async fn handle_connection_line(
    line: &str,
    state: &ServerState,
    session: &McpSession,
    limiter: &mut RateLimiter,
    owned: &mut Option<ConnectionDividerWitness>,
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
        .with_agent_label(agent_label);
    if request.method == DIVIDER_WITNESS_METHOD {
        let dispatched = tokio::select! {
            biased;
            _ = wait_for_shutdown(shutdown_rx) => {
                return Err(divider_connection_error("Server shut down during divider witness"));
            }
            response = dispatch_divider_witness(&request, &labeled_session, state, owned) => response,
        };
        let response = match dispatched {
            Ok(DividerDispatch::Rejected(error)) if owned.is_none() => {
                return Ok(ConnectionReply::Ordinary(error.to_json()));
            }
            Ok(DividerDispatch::Rejected(_)) => {
                return Err(divider_connection_error("An armed connection rejected a divider request"));
            }
            Ok(DividerDispatch::Reply(reply)) => ConnectionReply::Divider(reply),
            Err(error) => return Err(error),
        };
        return Ok(response);
    }
    if owned.is_some() {
        return Err(divider_connection_error("An armed connection accepts only the owning finish request"));
    }
    Ok(ConnectionReply::Ordinary(dispatch_with_session(&request, &labeled_session, state).await.to_json()))
}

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
async fn dispatch_with_session(
    request: &McpRequest,
    session: &McpSession,
    state: &ServerState,
) -> McpResponse {
    {
        let mut pending = state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner());
        if state.safety.windows.is_some() && state.safety.token.matches(&request.session_token) {
            if let Some(original) = request.params.get("action_id")
                .and_then(|value| value.as_str())
                .and_then(|action_id| pending.get(action_id))
            {
                if original.envelope.agent_label != session.agent_label() {
                    return McpResponse::error(
                        request.id.clone(),
                        super::tools::McpError::general(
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
        use super::argus::{ArgusMethod, MAIN_WINDOW_ID};
        use super::tools::{McpError, ERR_INVALID_PARAMS, ERR_UNAUTHORIZED};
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
                return McpResponse::error(request.id.clone(), McpError::general(super::tools::ERR_TOOL_FAILED, error));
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
                if envelope.window_id != window_id || envelope.agent_id != session.agent_id()
                    || envelope.action != request.method
                    || request.params.get("target").and_then(|v| v.as_str()) != Some(envelope.author_id.as_str())
                    || request.params.get("expected_revision").and_then(|v| v.as_u64()) != Some(envelope.before_revision)
                    || !durability_authority_is_current(state, &binding)
                {
                    return McpResponse::error(request.id.clone(), McpError::general(ERR_INVALID_PARAMS, "Original action/context does not match; no mutation dispatched"));
                }
                match binding.client.reconcile(&envelope).await {
                    Ok(Some(record)) if durability_authority_is_current(state, &binding) => {
                        apply_durable_record(&mut value, &record);
                        state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner()).remove(action_id);
                    }
                    Ok(_) => set_durability_error(&mut value, "Original action has no currently visible canonical durability receipt"),
                    Err(error) => set_durability_error(&mut value, &error.to_string()),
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
                if state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner()).len() >= super::attribution::ACTION_LOG_CAPACITY {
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
            let capture_window = window.clone();
            let result = scoped.dispatch_shared_async(request, &window.snapshot, &window.channel, move || {
                let ticket = worker_capture_ticket.as_ref()
                    .ok_or_else(|| ScreenshotError("Argus capture was not admitted".to_owned()))?;
                ticket.validate().map_err(ScreenshotError)?;
                let result = if target.window_id == MAIN_WINDOW_ID { capture() }
                else { super::screenshot::capture_registered_window(&capture_window) };
                ticket.validate().map_err(ScreenshotError)?;
                result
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
                    let deadline = std::time::Instant::now() + super::action::ACTION_LEASE_TIMEOUT;
                    loop {
                        let (receipt, receipt_revision) = {
                            let _snapshot = window.snapshot.lock().unwrap_or_else(|e| e.into_inner());
                            let mut channel = window.channel.lock().unwrap_or_else(|e| e.into_inner());
                            (channel.receipts().into_iter().find(|r| r.receipt_id == receipt_id), window.revision())
                        };
                        match receipt {
                            Some(receipt) if !matches!(receipt.status, super::action::ActionReceiptStatus::Queued | super::action::ActionReceiptStatus::Dispatched) => {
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
                                        let mut envelope = crate::backend_client::ArgusActionReceiptEnvelope {
                                            diagnostics_session_id: binding.diagnostics_session_id,
                                            action_id: receipt.action_id.clone(),
                                            action: request.method.clone(),
                                            connection_id: session.agent_id().to_owned(),
                                            agent_id: scoped.agent_id().to_owned(),
                                            agent_label: scoped.agent_label().to_owned(),
                                            window_id: window_id.to_owned(),
                                            author_id: receipt.target.clone(),
                                            before_revision: expected,
                                            after_revision: Some(receipt_revision),
                                            status: if receipt.status == super::action::ActionReceiptStatus::Applied { "applied" } else { "failed" }.to_owned(),
                                            proof: String::new(),
                                        };
                                        match envelope.sign(&secret) {
                                            Ok(()) => {
                                                state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner()).insert(receipt.action_id.clone(), PendingDurableReceipt {
                                                    envelope: envelope.clone(), binding: binding.clone(), receipt_value: value.clone(), reservation: Some(reservation),
                                                });
                                                match binding.client.persist(&envelope).await {
                                                    Ok(record) if durability_binding_is_current(state, binding) => {
                                                        apply_durable_record(&mut value, &record);
                                                        state.pending_receipts.lock().unwrap_or_else(|e| e.into_inner()).remove(&receipt.action_id);
                                                    }
                                                    Ok(_) => set_durability_error(&mut value, "Authenticated action context changed during persistence"),
                                                    Err(error) => set_durability_error(&mut value, &error.to_string()),
                                                }
                                            }
                                            Err(error) => set_durability_error(&mut value, &error.to_string()),
                                        }
                                    }
                                }
                                result = McpResponse::ok_value(request.id.clone(), value);
                                break;
                            }
                            None => { result = McpResponse::error(request.id.clone(), McpError::general(super::tools::ERR_TOOL_FAILED, "Argus receipt is unavailable")); break; }
                            _ if std::time::Instant::now() >= deadline => { result = McpResponse::error(request.id.clone(), McpError::general(super::tools::ERR_TOOL_FAILED, "Argus receipt observation timed out")); break; }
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
                        let owner = state.diagnostic_owner.lock().unwrap_or_else(|error| error.into_inner()).clone();
                        let observation = owner.map(|owner| serde_json::json!({
                            "owner_association": owner,
                            "last_events": crate::diagnostics::snapshot_last_n(64)
                                .into_iter()
                                .filter(handshake_diag_ring::DiagEvent::is_survivable_ordinary)
                                .collect::<Vec<_>>(),
                            "dropped_count": crate::diagnostics::dropped_count(),
                        }));
                        object.insert("internal_diagnostics".to_owned(), observation.unwrap_or(serde_json::Value::Null));
                    }
                }
            }
            return result;
        }
    }
    let capture = state.capture.clone();
    session
        .dispatch_shared_async(
            request,
            &state.safety.snapshot,
            &state.safety.channel,
            move || capture(),
        )
        .await
}

const DIVIDER_WITNESS_METHOD: &str = "argus.divider_witness";

struct ConnectionDividerWitness {
    id: uuid::Uuid,
    agent_id: String,
    agent_label: String,
    epoch: u64,
    revision: u64,
    privacy: super::argus::WindowCaptureTicket,
    capture: super::screenshot::divider_frame::DividerWitness,
}

#[derive(serde::Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
enum DividerWitnessParams {
    Arm {
        window_id: String,
        window_epoch: u64,
        expected_revision: u64,
        axis: String,
    },
    Finish {
        window_id: String,
        window_epoch: u64,
        expected_revision: u64,
        witness_id: uuid::Uuid,
    },
}

struct DividerReply {
    deadline: std::time::Instant,
    epoch: u64,
    privacy: super::argus::WindowCaptureTicket,
    id: serde_json::Value,
    result: serde_json::Value,
}

enum DividerDispatch {
    Rejected(McpResponse),
    Reply(DividerReply),
}

fn divider_expired() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "Divider witness deadline expired")
}

fn divider_connection_error(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, message.into())
}

fn validate_divider_delivery(
    privacy: &super::argus::WindowCaptureTicket,
    epoch: u64,
    deadline: std::time::Instant,
) -> std::io::Result<()> {
    if std::time::Instant::now() >= deadline {
        return Err(divider_expired());
    }
    privacy.validate_main_window_epoch(epoch).map_err(divider_connection_error)?;
    if std::time::Instant::now() >= deadline {
        return Err(divider_expired());
    }
    Ok(())
}

async fn dispatch_divider_witness(
    request: &McpRequest,
    session: &McpSession,
    state: &ServerState,
    owned: &mut Option<ConnectionDividerWitness>,
) -> std::io::Result<DividerDispatch> {
    use super::argus::MAIN_WINDOW_ID;
    use super::screenshot::divider_frame::DividerAxis;
    use super::tools::{McpError, ERR_UNAUTHORIZED};

    let reject = |code, message: String| Ok(DividerDispatch::Rejected(McpResponse::error(
        request.id.clone(), McpError::general(code, message),
    )));
    if !state.safety.token.matches(&request.session_token) {
        return reject(ERR_UNAUTHORIZED, "Unauthorized".to_owned());
    }
    let Some(windows) = &state.safety.windows else {
        return reject(ERR_INVALID_PARAMS, "Divider witness requires a registered live window".to_owned());
    };
    let params = match serde::Deserialize::deserialize(&request.params) {
        Ok(params) => params,
        Err(error) => return reject(ERR_INVALID_PARAMS, format!("Invalid divider witness selectors: {error}")),
    };
    match params {
        DividerWitnessParams::Arm { window_id, window_epoch, expected_revision, axis } => {
            if owned.is_some() {
                return Err(divider_connection_error("This connection already owns a divider witness"));
            }
            if window_id != MAIN_WINDOW_ID {
                return reject(ERR_INVALID_PARAMS, "Divider witness requires the explicit main window".to_owned());
            }
            let axis = match axis.as_str() {
                "horizontal" => DividerAxis::Horizontal,
                "vertical" => DividerAxis::Vertical,
                _ => return reject(ERR_INVALID_PARAMS, "Divider axis must be horizontal or vertical".to_owned()),
            };
            let window = match windows.get(MAIN_WINDOW_ID) {
                Ok(window) => window,
                Err(error) => return reject(ERR_INVALID_PARAMS, error),
            };
            let privacy = match windows.admit_capture(&window, expected_revision) {
                Ok(ticket) => ticket,
                Err(error) => return reject(ERR_INVALID_PARAMS, error),
            };
            if let Err(error) = privacy.validate_main_window_epoch(window_epoch) {
                return reject(ERR_INVALID_PARAMS, error);
            }
            let ctx = match super::screenshot::divider_live_root_context(&window) {
                Ok(ctx) => ctx,
                Err(error) => return reject(ERR_INVALID_PARAMS, error),
            };
            let mut capture = match windows.divider_witness.arm(privacy.clone(), window_epoch, axis) {
                Ok(capture) => capture,
                Err(error) => return reject(ERR_INVALID_PARAMS, error),
            };
            let deadline = capture.deadline();
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            capture.ready().await.map_err(divider_connection_error)?;
            validate_divider_delivery(&privacy, window_epoch, deadline)?;
            let id = uuid::Uuid::new_v4();
            let result = serde_json::json!({
                "status": "ready", "window_id": MAIN_WINDOW_ID, "window_epoch": window_epoch,
                "admitted_revision": expected_revision, "witness_id": id,
            });
            *owned = Some(ConnectionDividerWitness {
                id, agent_id: session.agent_id().to_owned(), agent_label: session.agent_label().to_owned(),
                epoch: window_epoch, revision: expected_revision, privacy: privacy.clone(), capture,
            });
            Ok(DividerDispatch::Reply(DividerReply { deadline, epoch: window_epoch, privacy, id: request.id.clone(), result }))
        }
        DividerWitnessParams::Finish { window_id, window_epoch, expected_revision, witness_id } => {
            let Some(witness) = owned.take() else {
                return reject(ERR_INVALID_PARAMS, "This connection has no armed divider witness".to_owned());
            };
            if window_id != MAIN_WINDOW_ID || witness.epoch != window_epoch
                || witness.revision != expected_revision || witness.id != witness_id
                || witness.agent_id != session.agent_id() || witness.agent_label != session.agent_label()
            {
                return Err(divider_connection_error("Divider witness owner or selectors changed"));
            }
            let deadline = witness.capture.deadline();
            validate_divider_delivery(&witness.privacy, window_epoch, deadline)?;
            let result = witness.capture.finish().await.map_err(divider_connection_error)?;
            let (returned_deadline, value) = result.into_response().map_err(divider_connection_error)?;
            if returned_deadline != deadline {
                return Err(divider_connection_error("Divider witness deadline changed"));
            }
            Ok(DividerDispatch::Reply(DividerReply {
                deadline, epoch: window_epoch, privacy: witness.privacy, id: request.id.clone(), result: value,
            }))
        }
    }
}

async fn write_divider_reply<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    reply: DividerReply,
) -> std::io::Result<()> {
    use std::{future::poll_fn, pin::Pin, task::Poll};

    let DividerReply { deadline, epoch, privacy, id, result } = reply;
    validate_divider_delivery(&privacy, epoch, deadline)?;
    let mut encoding = tokio::task::spawn_blocking(move || {
        #[derive(serde::Serialize)]
        struct Envelope { jsonrpc: &'static str, id: serde_json::Value, result: serde_json::Value }
        let mut bytes = serde_json::to_vec(&Envelope { jsonrpc: "2.0", id, result })
            .map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        Ok::<_, std::io::Error>(bytes)
    });
    let bytes = match tokio::time::timeout_at(deadline.into(), &mut encoding).await {
        Ok(result) => result.map_err(std::io::Error::other)??,
        Err(_) => {
            encoding.abort();
            return Err(divider_expired());
        }
    };
    tokio::time::timeout_at(deadline.into(), async {
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let count = poll_fn(|cx| {
                if let Err(error) = validate_divider_delivery(&privacy, epoch, deadline) {
                    return Poll::Ready(Err(error));
                }
                Pin::new(&mut *writer).poll_write(cx, rest)
            }).await?;
            if count == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            rest = &rest[count..];
        }
        poll_fn(|cx| {
            if let Err(error) = validate_divider_delivery(&privacy, epoch, deadline) {
                return Poll::Ready(Err(error));
            }
            Pin::new(&mut *writer).poll_flush(cx)
        }).await?;
        validate_divider_delivery(&privacy, epoch, deadline)
    }).await.map_err(|_| divider_expired())?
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
/// request. Used to reject an action flood with `-32003` before it reaches the egui frame loop.
struct RateLimiter {
    capacity: f64,
    tokens: f64,
    refill_per_sec: f64,
    last: std::time::Instant,
}

impl RateLimiter {
    fn new(rate_per_sec: u32) -> Self {
        let cap = rate_per_sec.max(1) as f64;
        Self {
            capacity: cap,
            tokens: cap,
            refill_per_sec: cap,
            last: std::time::Instant::now(),
        }
    }

    /// Try to consume one token; returns true if allowed. Refills based on elapsed wall time.
    fn allow(&mut self) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_activation_readback_is_explicit_read_only_and_alias_consistent() {
        let mut request = McpRequest { id: serde_json::json!(1), method:"argus.inspect".into(),
            params:serde_json::json!({}),session_token:String::new() };
        assert_eq!(workspace_activation_readback_requested(&request), Ok(false));
        request.params = serde_json::json!({"include_workspace_activation_readback":false});
        assert_eq!(workspace_activation_readback_requested(&request), Ok(false));
        for method in ["argus.inspect", "list_widgets"] {
            request.method = method.into();
            request.params = serde_json::json!({"include_workspace_activation_readback":true});
            assert_eq!(workspace_activation_readback_requested(&request), Ok(true));
        }
        for method in ["argus.click", "click_widget", "argus.set_value", "set_value", "argus.screenshot", "unknown"] {
            request.method = method.into();
            assert!(workspace_activation_readback_requested(&request).is_err());
        }
        request.method = "argus.inspect".into();
        for invalid in [serde_json::Value::Null, serde_json::json!(1), serde_json::json!("true"), serde_json::json!({})] {
            request.params = serde_json::json!({"include_workspace_activation_readback":invalid});
            assert!(workspace_activation_readback_requested(&request).is_err());
        }
    }
    use crate::accessibility::{UiTreeNode, UiTreeSnapshot};

    fn snap() -> UiTreeSnapshot {
        let button = UiTreeNode {
            id: "btn".to_owned(),
            author_id: Some("btn".to_owned()),
            node_id: 10,
            role: "Button".to_owned(),
            label: Some("Go".to_owned()),
            value: None,
            disabled: false,
            actions: vec!["Click".to_owned(), "Focus".to_owned()],
            bounds: None,
            children: Vec::new(),
        };
        let root = UiTreeNode {
            id: "node:1".to_owned(),
            author_id: None,
            node_id: 1,
            role: "Window".to_owned(),
            label: None,
            value: None,
            disabled: false,
            actions: Vec::new(),
            bounds: None,
            children: vec![button],
        };
        UiTreeSnapshot {
            root,
            captured_at_utc: "0Z".to_owned(),
            viewport: None,
            widget_count: 2,
        }
    }

    fn test_state(token: &str) -> ServerState {
        let safety = SwarmSafetyState::new(
            SessionToken::from_hex(token),
            Arc::new(Mutex::new(snap())),
            Arc::new(Mutex::new(ActionChannel::new())),
        );
        ServerState {
            safety,
            capture: Arc::new(|| Ok(crate::mcp::screenshot::screenshot_from_png(b"foobar", 4, 3))),
            connection_counter: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            attribute_each_connection: true,
            durability: Arc::new(Mutex::new(None)),
            pending_receipts: Arc::new(Mutex::new(std::collections::HashMap::new())),
            receipt_slots: Arc::new(tokio::sync::Semaphore::new(crate::mcp::action::DEFAULT_ACTION_CAPACITY)),
            diagnostic_owner: Arc::new(Mutex::new(None)),
        }
    }

    #[tokio::test]
    async fn handle_line_dispatches_authed_list_widgets() {
        let state = test_state("secret-token-1234567890");
        let session = state.safety.session();
        let mut limiter = RateLimiter::new(MAX_REQUESTS_PER_SEC);
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"argus.inspect","params":{},"session_token":"secret-token-1234567890"}"#;
        let resp = handle_line(line, &state, &session, &mut limiter).await;
        assert_eq!(resp["result"]["widget_count"], 2);
        assert_eq!(resp["result"]["root"]["role"], "Window");
    }

    #[tokio::test]
    async fn handle_line_rejects_bad_token_over_wire_shape() {
        let state = test_state("secret-token-1234567890");
        let session = state.safety.session();
        let mut limiter = RateLimiter::new(MAX_REQUESTS_PER_SEC);
        let line = r#"{"jsonrpc":"2.0","id":2,"method":"list_widgets","params":{},"session_token":"WRONG"}"#;
        let resp = handle_line(line, &state, &session, &mut limiter).await;
        assert_eq!(resp["error"]["code"], -32001);
        assert_eq!(resp["error"]["message"], "Unauthorized");
        assert!(resp.get("result").is_none());
    }

    #[tokio::test]
    async fn handle_line_click_enqueues_into_shared_channel_and_attributes() {
        let state = test_state("secret-token-1234567890");
        let session = state.safety.session();
        let mut limiter = RateLimiter::new(MAX_REQUESTS_PER_SEC);
        let line = r#"{"jsonrpc":"2.0","id":3,"method":"argus.click","params":{"target":"btn"},"session_token":"secret-token-1234567890","agent_label":"caller-display-label"}"#;
        let resp = handle_line(line, &state, &session, &mut limiter).await;
        assert_eq!(resp["result"]["queued"], true);
        // MAJOR #2 / AC#2: the success result carries the acting agent_id over the wire shape.
        assert_eq!(
            resp["result"]["agent_id"],
            session.agent_id(),
            "the click result is stamped with the acting agent_id"
        );
        assert_eq!(
            state.safety.channel.lock().unwrap().pending(),
            1,
            "action landed in the shared channel"
        );
        // MT-028: the click is attributed in the shared log with this connection's agent_id.
        let entries = state.safety.log().drain_log();
        assert_eq!(
            entries.len(),
            1,
            "the click is recorded in the attribution log"
        );
        assert_eq!(entries[0].agent_id, session.agent_id());
        assert_eq!(entries[0].target_key, "btn");
        assert_eq!(entries[0].agent_label, "caller-display-label");
        assert_eq!(resp["result"]["agent_label"], "caller-display-label");
        for invalid in [
            serde_json::Value::Null,
            serde_json::json!(1),
            serde_json::json!(""),
            serde_json::json!("contains space"),
            serde_json::json!("nonascii-\u{e9}"),
            serde_json::json!("a".repeat(97)),
        ] {
            let mut request: serde_json::Value = serde_json::from_str(line).unwrap();
            request["agent_label"] = invalid;
            let rejected = handle_line(&request.to_string(), &state, &session, &mut limiter).await;
            assert_eq!(rejected["error"]["code"], ERR_INVALID_PARAMS);
            assert!(rejected["error"]["message"].as_str().unwrap().contains("agent_label"));
            assert_eq!(state.safety.channel.lock().unwrap().pending(), 1);
            let retained = state.safety.log().drain_log();
            assert_eq!(retained.len(), entries.len());
            assert_eq!(retained[0].agent_id, entries[0].agent_id);
            assert_eq!(retained[0].agent_label, entries[0].agent_label);
            assert_eq!(retained[0].target_key, entries[0].target_key);
        }
    }

    #[tokio::test]
    async fn changed_label_retry_preserves_original_pending_receipt_before_cleanup() {
        let token = "secret-token-1234567890";
        let mut state = test_state(token);
        state.safety.windows = Some(super::super::argus::WindowSnapshotRegistry::new(
            state.safety.snapshot.clone(),
            state.safety.channel.clone(),
        ));
        let session = state.safety.session_for_client("component-client");
        let action_id = format!("argus-action-{}", uuid::Uuid::now_v7());
        // This local fixture has no account, grant, signing key, transport or authentic durable proof.
        let binding = ArgusDurabilityBinding {
            generation: 1,
            diagnostics_session_id: uuid::Uuid::now_v7(),
            client: crate::backend_client::ArgusActionReceiptClient::new("http://component-only.invalid"),
            signing_secret: Arc::new(|| None),
        };
        let envelope = crate::backend_client::ArgusActionReceiptEnvelope {
            diagnostics_session_id: binding.diagnostics_session_id,
            action_id: action_id.clone(),
            action: "argus.click".to_owned(),
            connection_id: session.agent_id().to_owned(),
            agent_id: session.agent_id().to_owned(),
            agent_label: "original-display-label".to_owned(),
            window_id: "main".to_owned(),
            author_id: "btn".to_owned(),
            before_revision: 0,
            after_revision: Some(1),
            status: "applied".to_owned(),
            proof: "component-only-opaque-proof-not-a-signature".to_owned(),
        };
        let original_envelope = serde_json::to_value(&envelope).unwrap();
        let original_value = serde_json::json!({
            "action_id": action_id,
            "agent_label": "original-display-label",
            "durability_error": "component-only pending receipt",
        });
        let reservation = state.receipt_slots.clone().try_acquire_owned().unwrap();
        let available_permits = state.receipt_slots.available_permits();
        state.pending_receipts.lock().unwrap().insert(action_id.clone(), PendingDurableReceipt {
            envelope,
            binding,
            receipt_value: original_value.clone(),
            reservation: Some(reservation),
        });
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 18, "method": "argus.click",
            "session_token": token, "client_session_id": "component-client",
            "agent_label": "replacement-display-label",
            "params": { "window_id": "main", "action_id": action_id, "target": "btn", "expected_revision": 0 },
        });
        let response = handle_line(
            &request.to_string(), &state, &session, &mut RateLimiter::new(MAX_REQUESTS_PER_SEC),
        ).await;
        assert_eq!(response["id"], 18);
        assert_eq!(response["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(response["error"]["message"], "agent_label does not match the original pending action; no reconciliation dispatched");
        assert!(response.get("result").is_none());
        let pending = state.pending_receipts.lock().unwrap();
        assert_eq!(pending.len(), 1);
        let original = pending.get(&action_id).unwrap();
        assert_eq!(serde_json::to_value(&original.envelope).unwrap(), original_envelope);
        assert_eq!(original.receipt_value, original_value);
        assert!(original.reservation.is_some());
        assert_eq!(state.receipt_slots.available_permits(), available_permits);
        assert_eq!(state.safety.channel.lock().unwrap().pending(), 0);
        assert!(state.safety.log().drain_log().is_empty());
    }

    #[tokio::test]
    async fn stable_client_session_id_survives_connection_replacement() {
        let state = test_state("secret-token-1234567890");
        let line = r#"{"jsonrpc":"2.0","id":1,"method":"argus.click","params":{"target":"btn"},"session_token":"secret-token-1234567890","client_session_id":"agent-alpha"}"#;

        let first_connection = state.safety.session_for_connection(1);
        let first = handle_line(
            line,
            &state,
            &first_connection,
            &mut RateLimiter::new(MAX_REQUESTS_PER_SEC),
        )
        .await;
        let stable_id = first["result"]["agent_id"]
            .as_str()
            .expect("first response carries stable agent id")
            .to_owned();
        assert!(stable_id.ends_with(":client:agent-alpha"));
        state.safety.channel.lock().unwrap().drain_into_events();

        let second_connection = state.safety.session_for_connection(2);
        let second = handle_line(
            line,
            &state,
            &second_connection,
            &mut RateLimiter::new(MAX_REQUESTS_PER_SEC),
        )
        .await;
        assert_eq!(second["result"]["agent_id"], stable_id);
        let entries = state.safety.log().drain_log();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.agent_id == stable_id));
    }

    #[tokio::test]
    async fn buffered_request_is_not_dispatched_after_shutdown_is_durable() {
        use tokio::io::AsyncWriteExt as _;

        let state = test_state("secret-token-1234567890");
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"argus.click\",\"params\":{\"target\":\"btn\"},\"session_token\":\"secret-token-1234567890\"}\n",
            )
            .await
            .expect("buffer complete request before shutdown");

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        shutdown_tx
            .send(true)
            .expect("publish durable shutdown while request is buffered");
        serve_connection(server, state.clone(), shutdown_rx)
            .await
            .expect("connection exits cleanly");

        assert_eq!(
            state.safety.channel.lock().unwrap().pending(),
            0,
            "a request buffered before durable shutdown must never dispatch"
        );
    }

    #[tokio::test]
    async fn handle_line_invalid_json_is_minus_32602() {
        let state = test_state("secret-token-1234567890");
        let session = state.safety.session();
        let mut limiter = RateLimiter::new(MAX_REQUESTS_PER_SEC);
        let resp = handle_line("not json at all", &state, &session, &mut limiter).await;
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn rate_limiter_rejects_burst_beyond_capacity() {
        let mut rl = RateLimiter::new(5);
        let mut allowed = 0;
        for _ in 0..20 {
            if rl.allow() {
                allowed += 1;
            }
        }
        // The bucket starts full at capacity (5) and barely refills within a tight loop, so far fewer
        // than 20 are allowed.
        assert!(allowed <= 6, "burst was rate-limited; allowed {allowed}");
        assert!(
            allowed >= 5,
            "the initial full bucket is honored; allowed {allowed}"
        );
    }

    fn fixture_capture_result() -> ScreenshotResult {
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[0; 4 * 3 * 4], 4, 3, image::ExtendedColorType::Rgba8).unwrap();
        crate::mcp::screenshot::screenshot_from_png(&png, 4, 3)
    }

    fn registered_capture_state() -> (ServerState, crate::mcp::argus::WindowSnapshotRegistry, u64) {
        let mut state = test_state("secret-token-1234567890");
        let windows = crate::mcp::argus::WindowSnapshotRegistry::new(
            state.safety.snapshot.clone(), state.safety.channel.clone());
        windows.note_root_publication_locked(None);
        let revision = windows.list()[0].revision;
        state.safety.windows = Some(windows.clone());
        (state, windows, revision)
    }

    async fn registered_screenshot(state: &ServerState, revision: u64) -> serde_json::Value {
        let session = state.safety.session();
        let line = serde_json::json!({
            "jsonrpc": "2.0", "id": 71, "method": "argus.screenshot",
            "params": {"window_id": "main", "expected_revision": revision},
            "session_token": "secret-token-1234567890",
            "client_session_id": "capture-regression", "agent_label": "capture-regression",
        }).to_string();
        handle_line(&line, state, &session, &mut RateLimiter::new(MAX_REQUESTS_PER_SEC)).await
    }

    #[tokio::test]
    async fn screenshot_next_publication_succeeds_with_truthful_revision_association() {
        let (mut state, windows, before) = registered_capture_state();
        state.capture = Arc::new(move || {
            windows.note_root_publication_locked(None);
            Ok(fixture_capture_result())
        });
        let response = registered_screenshot(&state, before).await;
        assert!(response.get("error").is_none(), "{response}");
        let value = &response["result"];
        assert_eq!(value["admitted_revision"], before);
        assert_eq!(value["publication_revision"], before + 1);
        assert_eq!(value["revision"], before + 1, "legacy revision remains a UI-publication CAS value");
        assert!(value["captured_revision"].is_null(), "the capture API provides no exact UI-image revision");
        assert_eq!(value["width"], 4);
        assert_eq!(value["height"], 3);
    }

    #[tokio::test]
    async fn screenshot_initial_stale_revision_does_not_start_capture() {
        let (mut state, windows, before) = registered_capture_state();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        state.capture = Arc::new(move || {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(fixture_capture_result())
        });
        windows.note_root_publication_locked(None);
        let response = registered_screenshot(&state, before).await;
        assert_eq!(response["error"]["code"], ERR_INVALID_PARAMS);
        assert!(response["error"]["message"].as_str().unwrap().contains("revision is stale"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn screenshot_privacy_retirement_and_republish_rejects_in_flight_capture() {
        let (mut state, windows, before) = registered_capture_state();
        assert!(state.durability.lock().unwrap().is_none(), "privacy fencing must work without a durable account binding");
        state.capture = Arc::new(move || {
            windows.retire_capture_context();
            windows.note_root_publication_locked(None);
            Ok(fixture_capture_result())
        });
        let response = registered_screenshot(&state, before).await;
        assert_eq!(response["error"]["code"], crate::mcp::tools::ERR_TOOL_FAILED);
        assert!(response.get("result").is_none(), "no image escapes the retired privacy context");
    }

    #[tokio::test]
    async fn screenshot_window_close_during_capture_rejects_image() {
        let (mut state, windows, before) = registered_capture_state();
        state.capture = Arc::new(move || {
            windows.begin_close(crate::mcp::argus::MAIN_WINDOW_ID);
            Ok(fixture_capture_result())
        });
        let response = registered_screenshot(&state, before).await;
        assert_eq!(response["error"]["code"], crate::mcp::tools::ERR_TOOL_FAILED);
        assert!(response.get("result").is_none());
    }


    #[tokio::test]
    async fn screenshot_account_revocation_without_reset_rejects_in_flight_image() {
        let (mut state, windows, _) = registered_capture_state();
        let account = crate::local_account::mock_account_context("http://127.0.0.1:9911");
        windows.bind_capture_owner(Some(account.clone()), "workspace");
        windows.note_root_publication_locked(None);
        let before = windows.list()[0].revision;
        state.capture = Arc::new(move || {
            // The blocking capture worker sees the same revocation guard as the real authority client.
            // No UI reset or registry retirement occurs before this ordinary publication.
            account.invalidate();
            windows.note_root_publication_locked(None);
            Ok(fixture_capture_result())
        });
        let response = registered_screenshot(&state, before).await;
        assert_eq!(response["error"]["code"], crate::mcp::tools::ERR_TOOL_FAILED);
        assert!(response.get("result").is_none());
    }


    async fn selectorless_screenshot(state: &ServerState, method: &str) -> serde_json::Value {
        let session = state.safety.session();
        let line = serde_json::json!({
            "jsonrpc": "2.0", "id": 72, "method": method, "params": {},
            "session_token": "secret-token-1234567890",
            "client_session_id": "capture-regression", "agent_label": "capture-regression",
        }).to_string();
        handle_line(&line, state, &session, &mut RateLimiter::new(MAX_REQUESTS_PER_SEC)).await
    }

    #[tokio::test]
    async fn selectorless_screenshot_aliases_admit_current_main_without_new_wire_requirements() {
        for method in [crate::mcp::argus::ARGUS_SCREENSHOT_METHOD, crate::mcp::argus::LEGACY_SCREENSHOT_METHOD] {
            let (mut state, windows, _) = registered_capture_state();
            state.capture = Arc::new(move || {
                windows.note_root_publication_locked(None);
                Ok(fixture_capture_result())
            });
            let response = selectorless_screenshot(&state, method).await;
            assert!(response.get("error").is_none(), "{response}");
            assert_eq!(response["result"]["window_id"], crate::mcp::argus::MAIN_WINDOW_ID);
            assert_eq!(response["result"]["width"], 4);
            assert_eq!(response["result"]["height"], 3);
            assert!(response["result"]["captured_revision"].is_null());
            assert!(response["result"]["publication_revision"].as_u64().unwrap()
                > response["result"]["admitted_revision"].as_u64().unwrap());
        }
    }

    #[tokio::test]
    async fn selectorless_screenshot_aliases_cannot_bypass_retirement_and_republication() {
        for method in [crate::mcp::argus::ARGUS_SCREENSHOT_METHOD, crate::mcp::argus::LEGACY_SCREENSHOT_METHOD] {
            let (mut state, windows, _) = registered_capture_state();
            state.capture = Arc::new(move || {
                windows.retire_capture_context();
                windows.note_root_publication_locked(None);
                Ok(fixture_capture_result())
            });
            let response = selectorless_screenshot(&state, method).await;
            assert_eq!(response["error"]["code"], crate::mcp::tools::ERR_TOOL_FAILED);
            assert!(response.get("result").is_none(), "a missing selector cannot bypass the production privacy ticket");
        }
    }

}
