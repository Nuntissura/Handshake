//! A stdio MCP server that Handshake starts itself. The sandbox adapter owns the process tree and
//! the process ownership ledger records it, so a server is replaced or reported as stopped only
//! after its end was observed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::framing::line_connection;
use super::{ConnectedTransport, McpTransport};
use crate::mcp::config::{McpNetworkAccess, McpServerConfig};
use crate::mcp::errors::{McpError, McpResult};
use crate::process_ledger::{
    ActiveProcessLifecycle, LedgerBatcher, ProcessEngineKind, ProcessStart, ReclaimResourceScope,
    ReservedProcessLifecycle, StopRecordOutcome,
};
use crate::sandbox::types::{BindMode, BindSpec, NetPolicy, RequiredCapability, ResourceLimits};
use crate::sandbox::{
    AttachedNetworkMode, AttachedProcessSpec, AttachedSandboxProcess, AttachedStdioContract,
    ExecutionPolicyRequest, IsolationTier, OwnedAttachedSpawnError, ResolvedExecutionPolicy,
    SandboxAdapter, TrustClass, HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID,
    MCP_SERVER_REQUESTED_EXECUTION_POLICY_REF,
};

const END_TIMEOUT: Duration = Duration::from_secs(5);
const RECORD_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_POLL: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpServerProcessState {
    #[default]
    NotStarted,
    Starting,
    Running,
    /// The process ended without being asked to; its tree is being ended.
    Exited,
    /// The end of the process tree was observed and recorded.
    Stopped,
    /// The start did not return in time; a process may exist.
    StartUnsettled,
    /// The end of the process tree could not be observed. No replacement is started.
    CleanupFailed,
    /// The process tree ended, but its stop is not recorded yet; reconciliation closes the row.
    StopUnrecorded,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct McpServerProcessStatus {
    pub state: McpServerProcessState,
    pub pid: Option<u32>,
    /// With the pid it names one process; a reader that opens the pid checks it.
    pub creation_time_100ns: Option<u64>,
    pub process_uuid: Option<Uuid>,
    /// The last process of this server that ended without being asked to, on its own or because its connection
    /// was lost. It stays after a restart, so that a reader that looks later still learns of it.
    pub ended_unexpectedly: Option<Uuid>,
    pub starts: u64,
    /// Output on standard error is counted and discarded, as it may hold secrets.
    pub stderr_bytes: u64,
    pub problem: Option<&'static str>,
}

type StatusListener = dyn Fn(McpServerProcessStatus) + Send + Sync;

/// What is known about one server's processes. It outlives the connection that made them.
pub struct McpServerObserver {
    status: Mutex<McpServerProcessStatus>,
    stderr_bytes: Arc<AtomicU64>,
    listener: Box<StatusListener>,
}

impl McpServerObserver {
    pub fn new(listener: Box<StatusListener>) -> Self {
        Self {
            status: Mutex::new(McpServerProcessStatus::default()),
            stderr_bytes: Arc::new(AtomicU64::new(0)),
            listener,
        }
    }

    pub fn status(&self) -> McpServerProcessStatus {
        let mut status = lock(&self.status).clone();
        status.stderr_bytes = self.stderr_bytes.load(Ordering::Relaxed);
        status
    }

    fn change(&self, edit: impl FnOnce(&mut McpServerProcessStatus)) {
        edit(&mut lock(&self.status));
        (self.listener)(self.status());
    }

    fn set(&self, state: McpServerProcessState, problem: Option<&'static str>) {
        self.change(|status| {
            status.state = state;
            status.problem = problem;
        });
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

type SharedProcess = Arc<Mutex<Box<dyn AttachedSandboxProcess>>>;

struct OwnedServer {
    process: SharedProcess,
    /// Absent only when the ledger refused the START.
    lifecycle: Option<ActiveProcessLifecycle>,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

pub struct ServerProcessTransport {
    server: McpServerConfig,
    adapter: Arc<dyn SandboxAdapter>,
    ledger: LedgerBatcher,
    scope: ReclaimResourceScope,
    max_message_bytes: usize,
    observer: Arc<McpServerObserver>,
    owned: Option<OwnedServer>,
    unsettled_start: Option<tokio::task::JoinHandle<()>>,
}

impl ServerProcessTransport {
    pub fn new(
        server: McpServerConfig,
        adapter: Arc<dyn SandboxAdapter>,
        ledger: LedgerBatcher,
        scope: ReclaimResourceScope,
        max_message_bytes: usize,
        observer: Arc<McpServerObserver>,
    ) -> Self {
        Self {
            server,
            adapter,
            ledger,
            scope,
            max_message_bytes,
            observer,
            owned: None,
            unsettled_start: None,
        }
    }

    fn refuse_start(&self, problem: &'static str) -> McpError {
        self.observer
            .set(McpServerProcessState::Stopped, Some(problem));
        McpError::Transport(problem.to_string())
    }

    /// Takes a new process into ownership and records its START. The process is kept in `owned`
    /// from the first moment, so every later failure ends it through [`McpTransport::retire`].
    async fn adopt(
        &mut self,
        process: Box<dyn AttachedSandboxProcess>,
        reservation: ReservedProcessLifecycle,
        program_sha256: String,
    ) -> Result<(), &'static str> {
        let pid = process.pid();
        let receipt = process.receipt();
        let process = Arc::new(Mutex::new(process));
        self.owned = Some(OwnedServer {
            process: Arc::clone(&process),
            lifecycle: None,
            watcher: None,
        });

        let creation = crate::sandbox::handshake_native::process_creation_time_100ns(pid)
            .map_err(|_| "the identity of the new process cannot be read")?;
        let mut start = ProcessStart::new(
            ProcessEngineKind::PluginProcess,
            "MCP_HOST",
            Some("WP-KERNEL-012".to_string()),
        )
        .with_os_pid(pid)
        .with_sandbox_adapter_id(HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID)
        .with_metadata_jsonb(json!({
            "mcp_server_id": self.server.id,
            "os_creation_time_100ns": creation,
            "executable_sha256": program_sha256,
            "effective_executable_sha256": program_sha256,
            "owner_account_id": self.scope.account_uuid.to_string(),
            "actor_principal_id": self.scope.actor_uuid.to_string(),
            "authenticated_session_id": self.scope.session_uuid.to_string(),
            "access_space_id": self.scope.access_space_uuid.to_string(),
            "workspace_id": self.scope.workspace_id,
        }));
        let process_uuid = start.process_uuid;
        // Restart reclaim finds rows of a dead runtime by their session.
        start = start.with_parent_session_id(format!("mcp-server://{process_uuid}"));
        if let Some(receipt) = receipt {
            start = start.with_sandbox_internal_id(receipt.sandbox_internal_id);
            if let Ok(snapshot) = serde_json::to_value(receipt.capabilities) {
                start = start.with_sandbox_capabilities_snapshot(snapshot);
            }
        }
        let (lifecycle, recorded) = reservation
            .begin_with_durable_ack(start)
            .map_err(|_| "the process record was refused")?;
        if let Some(owned) = self.owned.as_mut() {
            owned.lifecycle = Some(lifecycle);
        }
        self.observer.change(|status| {
            status.pid = Some(pid);
            status.creation_time_100ns = Some(creation);
            status.process_uuid = Some(process_uuid);
            status.starts += 1;
        });
        recorded
            .wait(RECORD_TIMEOUT)
            .await
            .map_err(|_| "the start of the process could not be recorded")
    }

    fn connect_owned(&mut self) -> Result<ConnectedTransport, &'static str> {
        let owned = self.owned.as_mut().ok_or("there is no process")?;
        let (stdin, stdout, stderr) = {
            let mut process = lock(&owned.process);
            (
                process.take_stdin_file(),
                process.take_stdout_file(),
                process.take_stderr_file(),
            )
        };
        let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
            return Err("the process has no standard streams");
        };
        discard_stderr(stderr, Arc::clone(&self.observer.stderr_bytes));
        owned.watcher = Some(watch_exit(
            Arc::clone(&owned.process),
            Arc::clone(&self.observer),
        ));
        Ok(line_connection(
            tokio::fs::File::from_std(stdout),
            tokio::fs::File::from_std(stdin),
            self.max_message_bytes,
        ))
    }
}

#[async_trait]
impl McpTransport for ServerProcessTransport {
    async fn connect(&mut self) -> McpResult<ConnectedTransport> {
        if self.owned.is_some()
            || self
                .unsettled_start
                .as_ref()
                .is_some_and(|start| !start.is_finished())
        {
            return Err(McpError::Transport(
                "the previous server is not shown to be gone".to_string(),
            ));
        }
        self.unsettled_start = None;
        self.observer.set(McpServerProcessState::Starting, None);

        // Without room in the ledger no process is started.
        let reservation = self
            .ledger
            .try_reserve_lifecycles(1)
            .ok()
            .and_then(|mut reservations| reservations.pop())
            .ok_or_else(|| self.refuse_start("the process record cannot be reserved"))?;
        let program = self.server.program.clone();
        let program_sha256 = tokio::task::spawn_blocking(move || file_sha256(&program))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| self.refuse_start("the server program cannot be read"))?;
        let spec = launch_spec(&self.server)
            .map_err(|_| self.refuse_start("the sandbox does not accept this configuration"))?;
        self.adapter
            .validate_attached_network_mode(spec.network_mode)
            .map_err(|_| self.refuse_start("the sandbox cannot enforce the network setting"))?;

        let deadline = Instant::now() + Duration::from_millis(self.server.startup_timeout_ms);
        let started = self
            .adapter
            .spawn_attached_owned_with_stdio(
                spec,
                AttachedStdioContract::piped_stdin_and_output(),
                crate::model_runtime::CancellationToken::new(),
                deadline,
            )
            .await;
        let (process, spawn_failed) = match started {
            Ok(process) => (process, false),
            Err(OwnedAttachedSpawnError::BeforeSpawn(error)) => {
                tracing::warn!(target: "handshake_core::mcp", server_id = %self.server.id, %error,
                    "MCP server was not started");
                return Err(self.refuse_start("the server program could not be started"));
            }
            Err(OwnedAttachedSpawnError::AfterSpawn { process, error }) => {
                tracing::warn!(target: "handshake_core::mcp", server_id = %self.server.id, %error,
                    "MCP server start failed with a process");
                (process, true)
            }
            Err(OwnedAttachedSpawnError::Unsettled { settlement, .. }) => {
                let problem = "the start of the server did not finish in time";
                self.observer
                    .set(McpServerProcessState::StartUnsettled, Some(problem));
                // The adapter ends a late child; a replacement waits for the proof of that.
                let observer = Arc::clone(&self.observer);
                self.unsettled_start = Some(tokio::spawn(async move {
                    if settlement.await.is_some() {
                        observer.set(McpServerProcessState::Stopped, Some(problem));
                    }
                }));
                return Err(McpError::Transport(problem.to_string()));
            }
        };

        let adopted = self.adopt(process, reservation, program_sha256).await;
        let connected = match adopted {
            Ok(()) if !spawn_failed => self.connect_owned(),
            Ok(()) => Err("the server program could not be started"),
            Err(problem) => Err(problem),
        };
        match connected {
            Ok(connected) => {
                self.observer.set(McpServerProcessState::Running, None);
                Ok(connected)
            }
            Err(problem) => {
                // A failed clean-up keeps the process owned and is reported by `retire`.
                if self.retire().await.is_ok() {
                    self.observer
                        .set(McpServerProcessState::Stopped, Some(problem));
                }
                Err(McpError::Transport(problem.to_string()))
            }
        }
    }

    fn note_unexpected_end(&mut self) {
        if self.owned.is_some() {
            self.observer
                .change(|status| status.ended_unexpectedly = status.process_uuid);
        }
    }

    async fn retire(&mut self) -> McpResult<()> {
        if let Some(start) = self.unsettled_start.as_ref() {
            if !start.is_finished() {
                return Err(McpError::Transport(
                    "the start of the previous server is not settled".to_string(),
                ));
            }
            self.unsettled_start = None;
            self.observer.set(McpServerProcessState::Stopped, None);
        }
        let Some(owned) = self.owned.as_mut() else {
            return Ok(());
        };
        if let Some(watcher) = owned.watcher.take() {
            watcher.abort();
        }
        let Some(exit_code) = end_tree(Arc::clone(&owned.process)).await else {
            let problem = "the end of the server process could not be observed";
            self.observer
                .set(McpServerProcessState::CleanupFailed, Some(problem));
            return Err(McpError::Transport(problem.to_string()));
        };
        let recorded = match self.owned.take().and_then(|owned| owned.lifecycle) {
            Some(lifecycle) => matches!(
                lifecycle
                    .stop_with_durable_ack(exit_code, "mcp-server-stopped", RECORD_TIMEOUT)
                    .await,
                Ok(StopRecordOutcome::Recorded | StopRecordOutcome::AlreadyStopped)
            ),
            None => true,
        };
        if recorded {
            self.observer.set(McpServerProcessState::Stopped, None);
        } else {
            self.observer.set(
                McpServerProcessState::StopUnrecorded,
                Some("the stop of the server process is not recorded"),
            );
        }
        Ok(())
    }
}

impl Drop for ServerProcessTransport {
    fn drop(&mut self) {
        let Some(owned) = self.owned.take() else {
            return;
        };
        if let Some(watcher) = owned.watcher {
            watcher.abort();
        }
        // Its end is not observed here, so the row stays open for reconciliation. Dropping the
        // process ends the tree.
        if let Some(lifecycle) = &owned.lifecycle {
            lifecycle.leave_open_for_reconciliation();
        }
    }
}

/// Ends the whole tree and returns the exit code only once that is observed.
async fn end_tree(process: SharedProcess) -> Option<Option<i32>> {
    tokio::task::spawn_blocking(move || {
        lock(&process)
            .terminate_tree_and_wait_with_timeout(END_TIMEOUT)
            .ok()
            .map(|outcome| outcome.status.code())
    })
    .await
    .ok()
    .flatten()
}

/// A process that exits can leave descendants that hold its pipes. Ending the tree closes them, so
/// the connection notices and retires the server.
fn watch_exit(
    process: SharedProcess,
    observer: Arc<McpServerObserver>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(EXIT_POLL).await;
            if matches!(lock(&process).try_wait(), Ok(Some(_))) {
                break;
            }
        }
        observer.change(|status| {
            status.state = McpServerProcessState::Exited;
            status.problem = Some("the server process ended on its own");
            status.ended_unexpectedly = status.process_uuid;
        });
        let _ = end_tree(process).await;
    })
}

fn discard_stderr(mut stderr: File, bytes: Arc<AtomicU64>) {
    let spawned = std::thread::Builder::new()
        .name("handshake-mcp-stderr".to_string())
        .spawn(move || {
            let mut buffer = [0_u8; 4096];
            while let Ok(read @ 1..) = stderr.read(&mut buffer) {
                bytes.fetch_add(read as u64, Ordering::Relaxed);
            }
        });
    // Without the thread the pipe is closed, and the server cannot block on it.
    drop(spawned);
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

fn launch_spec(server: &McpServerConfig) -> Result<AttachedProcessSpec, McpError> {
    // A later entry wins, so a write path stays writable.
    let mut grants = BTreeMap::new();
    grants.insert(server.program.clone(), BindMode::ReadOnly);
    if let Some(folder) = &server.working_dir {
        grants.insert(folder.clone(), BindMode::ReadOnly);
    }
    for path in &server.read_paths {
        grants.insert(path.clone(), BindMode::ReadOnly);
    }
    for path in &server.write_paths {
        grants.insert(path.clone(), BindMode::ReadWrite);
    }
    let binds = grants
        .into_iter()
        .map(|(path, mode)| BindSpec {
            host_path: path.clone(),
            guest_path: path,
            mode,
        })
        .collect();

    let (network_mode, net_policy) = match server.network {
        McpNetworkAccess::None => (AttachedNetworkMode::DenyAll, NetPolicy::DenyAll),
        McpNetworkAccess::Outbound => (
            AttachedNetworkMode::OutboundInternetClient,
            NetPolicy::HostInherited,
        ),
    };
    let resource_limits = ResourceLimits {
        memory_bytes: Some(server.memory_limit_mb.saturating_mul(1024 * 1024)),
        ..ResourceLimits::default()
    };
    let required_capabilities = BTreeSet::from([RequiredCapability::HighStdioThroughput]);
    let policy = ResolvedExecutionPolicy::resolve_mcp_server(ExecutionPolicyRequest {
        requested_ref: MCP_SERVER_REQUESTED_EXECUTION_POLICY_REF.to_string(),
        trust_class: TrustClass::Reviewed,
        isolation_tier: IsolationTier::Tier1Container,
        required_capabilities: required_capabilities.clone(),
        requested_net_policy: net_policy.clone(),
        effective_attached_network_mode: network_mode,
        resource_limits: resource_limits.clone(),
        startup_timeout_ms: server.startup_timeout_ms,
    })
    .map_err(|error| McpError::Transport(error.to_string()))?;

    Ok(AttachedProcessSpec {
        executable_path: server.program.clone(),
        args: server.args.clone(),
        env: server.env.clone(),
        cwd: server.working_dir.clone(),
        binds,
        network_mode,
        trust_class: TrustClass::Reviewed,
        required_capabilities,
        requested_isolation_tier: IsolationTier::Tier1Container,
        requested_net_policy: net_policy,
        resource_limits,
        startup_timeout_ms: server.startup_timeout_ms,
        ephemeral_cleanup_paths: Vec::new(),
        execution_policy_ref: policy.effective_ref.clone(),
        resolved_execution_policy: Some(policy),
        swarm_id: None,
        worktree_id: None,
        checkout_lease_id: None,
        checkout_lease_owner_generation: None,
        checkout_lease_canonical_working_dir: None,
    })
}

#[cfg(all(test, target_os = "windows"))]
pub(crate) mod tests {
    use std::io::{BufRead, Write};

    use super::*;
    use crate::mcp::jsonrpc::{JsonRpcMessage, JsonRpcNotification};
    use crate::process_ledger::{
        LedgerBatcherConfig, LedgerEvent, NoopOverflowSink, ProcessLedgerError, ProcessLedgerStore,
    };
    use crate::sandbox::HandshakeNativeSandboxAdapter;

    pub(crate) const PROBE_ENV: &str = "HANDSHAKE_MCP_PROBE";
    pub(crate) const PROBE_TEST: &str = "mcp::transport::server_process::tests::echo_server_probe";

    #[derive(Default)]
    pub(crate) struct RecordingStore(Mutex<Vec<LedgerEvent>>);

    #[async_trait]
    impl ProcessLedgerStore for RecordingStore {
        async fn write_batch(&self, events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
            lock(&self.0).extend(events);
            Ok(())
        }
    }

    impl RecordingStore {
        pub(crate) fn starts_and_stops(&self) -> (usize, usize) {
            let events = lock(&self.0);
            let starts = events
                .iter()
                .filter(|event| matches!(event, LedgerEvent::Start(_)))
                .count();
            (starts, events.len() - starts)
        }
    }

    /// Stands in for a server: repeats every line, speaks a little MCP, sleeps as a child of one,
    /// or ends at once.
    #[test]
    #[ignore]
    fn echo_server_probe() {
        let Ok(mode) = std::env::var(PROBE_ENV) else {
            return;
        };
        // The test runner writes its own text without a line end in front of ours.
        println!();
        if mode == "echo" {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                println!("{line}");
                std::io::stdout().flush().expect("flush");
            }
        }
        match mode.as_str() {
            "mcp" => speak_mcp(),
            "sleep" => std::thread::sleep(Duration::from_secs(600)),
            _ => {}
        }
    }

    /// The tool call says what the server does with it: `ignore` never answers, `child` starts a
    /// process of its own and names it.
    fn speak_mcp() {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            let Some(id) = message.get("id") else {
                continue;
            };
            let result = match message["method"].as_str() {
                Some("initialize") => json!({
                    "protocolVersion": message["params"]["protocolVersion"],
                    "capabilities": {},
                }),
                Some("tools/call") => match message["params"]["arguments"]["act"].as_str() {
                    Some("ignore") => continue,
                    Some("child") => json!({ "childPid": start_sleeping_child() }),
                    _ => json!({ "content": [] }),
                },
                _ => json!({}),
            };
            println!("{}", json!({ "jsonrpc": "2.0", "id": id, "result": result }));
            std::io::stdout().flush().expect("flush");
        }
    }

    #[allow(clippy::zombie_processes)] // The sandbox ends it with its parent.
    fn start_sleeping_child() -> u32 {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--ignored", "--exact", PROBE_TEST])
            .env(PROBE_ENV, "sleep")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("start a child")
            .id()
    }

    fn probe_transport(mode: &str) -> (ServerProcessTransport, Arc<RecordingStore>) {
        let store = Arc::new(RecordingStore::default());
        let (ledger, _writer) = LedgerBatcher::spawn(
            store.clone(),
            Arc::new(NoopOverflowSink),
            LedgerBatcherConfig::default(),
        );
        let program = std::env::current_exe().expect("test executable");
        let server: McpServerConfig = serde_json::from_value(json!({
            "id": "probe",
            "program": program,
            "args": ["--ignored", "--exact", PROBE_TEST, "--nocapture"],
            "env": { PROBE_ENV: mode },
            "startup_timeout_ms": 60_000,
        }))
        .expect("probe configuration");
        let scope = ReclaimResourceScope {
            account_uuid: Uuid::now_v7(),
            actor_uuid: Uuid::now_v7(),
            session_uuid: Uuid::now_v7(),
            workspace_id: "mcp-probe".to_string(),
            access_space_uuid: Uuid::now_v7(),
        };
        let transport = ServerProcessTransport::new(
            server,
            Arc::new(HandshakeNativeSandboxAdapter::new()),
            ledger,
            scope,
            64 * 1024,
            Arc::new(McpServerObserver::new(Box::new(|_| {}))),
        );
        (transport, store)
    }

    /// True while the process of this id and creation time runs.
    pub(crate) fn is_running(pid: u32, created: u64) -> bool {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        };
        // Another process may have taken the id.
        if !crate::sandbox::handshake_native::process_creation_time_100ns(pid)
            .is_ok_and(|now| now == created)
        {
            return false;
        }
        // A handle that is still held keeps an ended process queryable.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return false;
        }
        let mut exit_code = 0;
        let read = unsafe { GetExitCodeProcess(process, &mut exit_code) };
        unsafe { CloseHandle(process) };
        const STILL_ACTIVE: u32 = 259;
        read == 0 || exit_code == STILL_ACTIVE
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn owned_server_stop_is_recorded_only_after_its_end() {
        let (mut transport, store) = probe_transport("echo");
        let mut connected = transport.connect().await.expect("start the probe server");
        connected
            .io
            .outgoing
            .send(JsonRpcMessage::Notification(JsonRpcNotification::new(
                "ping", None,
            )))
            .await
            .expect("send");
        let echoed = tokio::time::timeout(Duration::from_secs(30), connected.io.incoming.recv())
            .await
            .expect("an echo in time");
        assert!(matches!(echoed, Some(JsonRpcMessage::Notification(n)) if n.method == "ping"));

        let status = transport.observer.status();
        assert_eq!(status.state, McpServerProcessState::Running);
        let pid = status.pid.expect("pid");
        let created = crate::sandbox::handshake_native::process_creation_time_100ns(pid)
            .expect("creation time");
        assert_eq!(store.starts_and_stops(), (1, 0));
        // A second process is not started beside the owned one.
        assert!(transport.connect().await.is_err());

        drop(connected);
        transport.retire().await.expect("retire");
        assert!(!is_running(pid, created));
        assert_eq!(transport.observer.status().state, McpServerProcessState::Stopped);
        assert_eq!(store.starts_and_stops(), (1, 1));
        transport.retire().await.expect("a second retire changes nothing");
        assert_eq!(store.starts_and_stops(), (1, 1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn server_that_ends_on_its_own_closes_the_connection_and_is_retired() {
        let (mut transport, store) = probe_transport("exit");
        let mut connected = transport.connect().await.expect("start the probe server");
        let closed = tokio::time::timeout(Duration::from_secs(30), async {
            while connected.io.incoming.recv().await.is_some() {}
        })
        .await;
        assert!(closed.is_ok(), "the connection ends with the process");
        transport.retire().await.expect("retire");
        assert_eq!(transport.observer.status().state, McpServerProcessState::Stopped);
        assert_eq!(store.starts_and_stops(), (1, 1));
    }
}
