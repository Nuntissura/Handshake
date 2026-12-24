use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::process::Command as TokioCommand;
use tokio::sync::watch;
use uuid::Uuid;

use crate::sandbox::wsl2_podman::wsl_detection::default_wsl_exe;
use crate::sandbox::{
    AdapterCapabilities, AdapterId, BindMode, Command, DetachedProcessIdentity, ExecResult,
    GpuPassthrough, IsolationStrength, IsolationTier, NetPolicy, ProcessHandle, ProcessSpec,
    ProcessStatus, ResourceLimits, RestartCleanupOutcome, SandboxAdapter, SandboxAdapterError,
    Signal, ThroughputClass,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub const GVISOR_ADAPTER_ID: &str = "gvisor";

/// Proven-working defaults for the host WSL2 gVisor layout. Every field is
/// overridable via a `HANDSHAKE_GVISOR_*` environment variable so the adapter
/// stays disk-agnostic per [GLOBAL-PORTABILITY] (no hardcoded absolute path is
/// baked into a build the operator cannot redirect after a project move).
const DEFAULT_DISTRO: &str = "Ubuntu";
/// gVisor's `runsc` needs cgroup + userns privileges that the default WSL user
/// does not have (cgroup `subtree_control` is root-owned and `newuidmap` is not
/// installed for rootless mode). Empirically, running `runsc` as `root` inside
/// WSL2 is the invocation that actually starts a sandbox, so the proven default
/// user is `root`; override with `HANDSHAKE_GVISOR_USER`.
const DEFAULT_USER: &str = "root";
const DEFAULT_RUNSC_BIN: &str = "/home/ilja_smets/handshake-sandbox/bin/runsc";
/// `systrap` is the platform that needs no `/dev/kvm` (it traps syscalls via
/// `ptrace`-style signal delivery), which is the most broadly available option
/// in WSL2. Override with `HANDSHAKE_GVISOR_PLATFORM` (e.g. `kvm`, `ptrace`).
const DEFAULT_PLATFORM: &str = "systrap";
const DEFAULT_WORK_DIR: &str = "/home/ilja_smets/handshake-sandbox";
const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 60_000;
/// Probe commands are quick; keep them well under the exec timeout.
const PROBE_TIMEOUT_MS: u64 = 20_000;
/// How long a kill waits for the execs that it told to stop.
const EXEC_STOP_LIMIT: Duration = Duration::from_secs(5);

/// Configuration for [`GvisorAdapter`].
///
/// All sandbox paths are WSL-side (Linux) paths because `runsc` and its work
/// directory live inside the WSL2 filesystem. Each field defaults to the proven
/// host value and is overridable via the matching `HANDSHAKE_GVISOR_*`
/// environment variable:
///
/// | field                | env var                       |
/// |----------------------|-------------------------------|
/// | `distro`             | `HANDSHAKE_GVISOR_DISTRO`     |
/// | `user`               | `HANDSHAKE_GVISOR_USER`       |
/// | `runsc_bin`          | `HANDSHAKE_GVISOR_RUNSC`      |
/// | `platform`           | `HANDSHAKE_GVISOR_PLATFORM`   |
/// | `work_dir`           | `HANDSHAKE_GVISOR_WORK_DIR`   |
/// | `command_timeout_ms` | `HANDSHAKE_GVISOR_TIMEOUT_MS` |
/// | `ignore_cgroups`     | `HANDSHAKE_GVISOR_IGNORE_CGROUPS` |
///
/// The host-side `wsl.exe` launcher resolves via `PATH`
/// (`HANDSHAKE_GVISOR_WSL_EXE` overrides it) so the Windows side stays portable
/// too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GvisorConfig {
    distro: String,
    user: String,
    wsl_exe: PathBuf,
    runsc_bin: String,
    platform: String,
    work_dir: String,
    command_timeout_ms: u64,
    ignore_cgroups: bool,
}

impl GvisorConfig {
    pub fn distro(&self) -> &str {
        &self.distro
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn wsl_exe(&self) -> &Path {
        &self.wsl_exe
    }

    pub fn runsc_bin(&self) -> &str {
        &self.runsc_bin
    }

    pub fn platform(&self) -> &str {
        &self.platform
    }

    pub fn work_dir(&self) -> &str {
        &self.work_dir
    }

    pub fn command_timeout_ms(&self) -> u64 {
        self.command_timeout_ms
    }

    pub fn ignore_cgroups(&self) -> bool {
        self.ignore_cgroups
    }

    pub fn with_command_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.command_timeout_ms = timeout_ms;
        self
    }
}

impl Default for GvisorConfig {
    fn default() -> Self {
        Self {
            distro: env_string("HANDSHAKE_GVISOR_DISTRO", DEFAULT_DISTRO),
            user: env_string("HANDSHAKE_GVISOR_USER", DEFAULT_USER),
            wsl_exe: std::env::var("HANDSHAKE_GVISOR_WSL_EXE")
                .map(PathBuf::from)
                .unwrap_or_else(|_| default_wsl_exe()),
            runsc_bin: env_string("HANDSHAKE_GVISOR_RUNSC", DEFAULT_RUNSC_BIN),
            platform: env_string("HANDSHAKE_GVISOR_PLATFORM", DEFAULT_PLATFORM),
            work_dir: env_string("HANDSHAKE_GVISOR_WORK_DIR", DEFAULT_WORK_DIR),
            command_timeout_ms: env_u64("HANDSHAKE_GVISOR_TIMEOUT_MS", DEFAULT_COMMAND_TIMEOUT_MS),
            ignore_cgroups: env_bool("HANDSHAKE_GVISOR_IGNORE_CGROUPS", false),
        }
    }
}

fn env_string(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn env_bool(key: &str, default: bool) -> bool {
    std::env::var(key)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "y" | "on"
            )
        })
        .unwrap_or(default)
}

/// Per-handle bookkeeping for the ephemeral-sandbox model. Each `exec` runs a
/// brand-new `runsc do` sandbox, so we only need to remember the last status,
/// the last exit code, the execs that run now, and whether a kill was asked for.
#[derive(Debug)]
struct HandleState {
    status: ProcessStatus,
    exit_code: Option<i32>,
    /// A kill was asked for. `status` says `Killed` only once the end is proven.
    killed: bool,
    running_execs: usize,
    /// Tells the running execs to return.
    stop_execs: watch::Sender<bool>,
}

impl HandleState {
    /// The status of a handle that has no program in `/proc`.
    fn without_program(&self) -> ProcessStatus {
        match &self.status {
            // The program of this exec only starts, or its end is not reported yet.
            _ if self.running_execs > 0 => ProcessStatus::Running,
            ProcessStatus::Killed { .. } => self.status.clone(),
            _ if self.killed => ProcessStatus::Ended,
            status => status.clone(),
        }
    }
}

/// Counts one exec for as long as its future lives.
struct RunningExec {
    handles: Arc<Mutex<HashMap<Uuid, HandleState>>>,
    handle_id: Uuid,
}

impl Drop for RunningExec {
    fn drop(&mut self) {
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = handles.get_mut(&self.handle_id) {
            state.running_execs -= 1;
        }
    }
}

impl Default for HandleState {
    fn default() -> Self {
        Self {
            // Handles start out as "running" (no exec has completed yet); the
            // ephemeral model flips this to Exited after a finished exec.
            status: ProcessStatus::Running,
            exit_code: None,
            killed: false,
            running_execs: 0,
            stop_execs: watch::channel(false).0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GvisorAdapter {
    config: GvisorConfig,
    handles: Arc<Mutex<HashMap<Uuid, HandleState>>>,
}

impl GvisorAdapter {
    /// REAL availability probe. Verifies, in order:
    /// 1. `wsl.exe` resolves and the configured distro is registered.
    /// 2. the `runsc` binary exists and is executable inside WSL.
    /// 3. a real smoke `runsc ... do echo <marker>` actually starts a gVisor
    ///    sandbox and prints the marker.
    ///
    /// Any failure returns [`SandboxAdapterError::AdapterUnavailable`] so the
    /// bootstrap registry gracefully skips this adapter on non-WSL / hosts where
    /// runsc cannot start a sandbox instead of failing the whole sandbox
    /// bring-up.
    pub async fn try_new(config: GvisorConfig) -> Result<Self, SandboxAdapterError> {
        verify_available(&config).await?;
        Ok(Self {
            config,
            handles: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn config(&self) -> &GvisorConfig {
        &self.config
    }

    fn ensure_handle(&self, handle: &ProcessHandle) -> Result<(), SandboxAdapterError> {
        if handle.adapter_id != AdapterId::new(GVISOR_ADAPTER_ID) {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        if !self
            .handles
            .lock()
            .map(|map| map.contains_key(&handle.id))
            .unwrap_or(false)
        {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        Ok(())
    }

    fn with_state<T>(
        &self,
        handle: &ProcessHandle,
        action: impl FnOnce(&mut HandleState) -> T,
    ) -> Result<T, SandboxAdapterError> {
        self.handles
            .lock()
            .map_err(|error| unavailable(format!("handle registry poisoned: {error}")))?
            .get_mut(&handle.id)
            .map(action)
            .ok_or(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            })
    }

    /// Runs one exec. Once a kill was asked for it returns an error, never an
    /// ordinary exit, and it does not wait for a host command that hangs.
    async fn run_exec(
        &self,
        handle: &ProcessHandle,
        command: impl Future<Output = Result<CliOutput, SandboxAdapterError>> + Send,
    ) -> Result<CliOutput, SandboxAdapterError> {
        let stop = self.with_state(handle, |state| {
            if state.killed {
                return None;
            }
            state.running_execs += 1;
            Some(state.stop_execs.subscribe())
        })?;
        let Some(mut stop) = stop else {
            return Err(spawn_failed(
                "handle was killed; spawn a fresh handle before exec",
            ));
        };
        let _running = RunningExec {
            handles: Arc::clone(&self.handles),
            handle_id: handle.id,
        };
        let stopped = async {
            let _ = stop.wait_for(|stop| *stop).await;
        };
        let result = tokio::select! {
            result = command => result,
            () = stopped => Err(exec_killed()),
        };
        let exit_code = result.as_ref().ok().map(|output| output.exit_code);
        let killed = self.with_state(handle, |state| {
            if let (false, Some(code)) = (state.killed, exit_code) {
                state.status = ProcessStatus::Exited { code };
                state.exit_code = Some(code);
            }
            state.killed
        })?;
        if killed {
            Err(exec_killed())
        } else {
            result
        }
    }

    /// Kills one handle of this adapter. `end_programs` ends the programs of the
    /// sandbox and returns `Ok` only when none is left.
    async fn kill_with<E>(
        &self,
        handle: &ProcessHandle,
        signal: Signal,
        end_programs: impl FnOnce() -> E + Send,
    ) -> Result<(), SandboxAdapterError>
    where
        E: Future<Output = Result<RestartCleanupOutcome, SandboxAdapterError>> + Send,
    {
        // From here on no exec starts. The running ones drop their host command
        // first, so that none of them asks for a program behind the search. Linux
        // may still start one that was asked for just before.
        self.with_state(handle, |state| {
            state.killed = true;
            state.stop_execs.send_replace(true);
        })?;
        let limit = Instant::now() + EXEC_STOP_LIMIT;
        while self.with_state(handle, |state| state.running_execs)? > 0 {
            if Instant::now() >= limit {
                return Err(spawn_failed(format!(
                    "an exec of {} did not stop after the kill",
                    handle.sandbox_internal_id
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        end_programs().await?;
        self.with_state(handle, |state| {
            state.status = ProcessStatus::Killed { by_signal: signal };
        })
    }

    /// Ends every program of one sandbox and proves that none is left.
    async fn end_sandbox_programs(
        &self,
        handle: &ProcessHandle,
    ) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
        if handle.adapter_id != AdapterId::new(GVISOR_ADAPTER_ID)
            || !is_valid_durable_sandbox_id(&handle.sandbox_internal_id)
        {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        let output = self
            .run_script(
                restart_cleanup_script(&handle.sandbox_internal_id),
                handle.id,
            )
            .await?;
        if output.exit_code != 0 {
            return Err(spawn_failed(format!(
                "gVisor cleanup could not prove process absence for {}: {}",
                handle.sandbox_internal_id,
                output.stderr_text()
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.contains("HSK_RESTART_TERMINATED") {
            Ok(RestartCleanupOutcome::Terminated)
        } else if stdout.contains("HSK_RESTART_ABSENT") {
            Ok(RestartCleanupOutcome::AlreadyAbsent)
        } else {
            Err(spawn_failed(format!(
                "gVisor cleanup returned no verified outcome for {}",
                handle.sandbox_internal_id
            )))
        }
    }

    /// Run a shell script in the distro, as the user that runs `runsc`.
    async fn run_script(
        &self,
        script: String,
        handle_id: Uuid,
    ) -> Result<CliOutput, SandboxAdapterError> {
        run_host_command(
            self.config.wsl_exe(),
            &[
                "-d".to_string(),
                self.config.distro().to_string(),
                "-u".to_string(),
                self.config.user().to_string(),
                "-e".to_string(),
                "sh".to_string(),
                "-c".to_string(),
                script,
            ],
            None,
            Some(PROBE_TIMEOUT_MS),
            handle_id,
        )
        .await
    }

    /// Build the proven `wsl.exe ... runsc ... do sh -c "<cmd>"` argv for one
    /// ephemeral sandbox. `command_line` is the joined guest shell command line
    /// (with any env-overlay exports prefixed).
    fn exec_args(&self, sandbox_internal_id: &str, command_line: &str) -> Vec<String> {
        let mut args = vec![
            "-d".to_string(),
            self.config.distro.clone(),
            "-u".to_string(),
            self.config.user.clone(),
            "-e".to_string(),
            self.config.runsc_bin.clone(),
            // Deny-all network: `--network=none` gives the sandbox no network
            // device at all (see `net_policy`).
            "--network=none".to_string(),
            format!("--platform={}", self.config.platform),
        ];
        if self.config.ignore_cgroups {
            args.push("--ignore-cgroups".to_string());
        }
        args.push("do".to_string());
        args.push("sh".to_string());
        args.push("-c".to_string());
        args.push(format!(
            "HSK_SANDBOX_ID={}; export HSK_SANDBOX_ID; {command_line}",
            shell_quote(sandbox_internal_id)
        ));
        args
    }
}

#[async_trait]
impl SandboxAdapter for GvisorAdapter {
    async fn spawn(&self, spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError> {
        validate_supported_resource_limits(&spec.resource_limits)?;
        // Re-probe so a handle is never minted against a runtime that has gone
        // away (mirrors the cloud_hypervisor / docker pattern). The sandbox
        // itself is not started here: the ephemeral model starts a fresh
        // `runsc do` sandbox per exec.
        verify_available(&self.config).await?;
        let handle = ProcessHandle::new(
            AdapterId::new(GVISOR_ADAPTER_ID),
            None,
            format!("hsk-gvisor-{}", Uuid::now_v7().simple()),
        );
        self.handles
            .lock()
            .map_err(|error| spawn_failed(format!("handle registry poisoned: {error}")))?
            .insert(handle.id, HandleState::default());
        Ok(handle)
    }

    async fn exec(
        &self,
        handle: &ProcessHandle,
        cmd: Command,
    ) -> Result<ExecResult, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        if cmd.argv.is_empty() {
            return Err(spawn_failed("Command.argv must not be empty"));
        }

        // Join argv into a single shell command line. env overlay entries are
        // prefixed as POSIX `export KEY=VALUE` so they reach the sandboxed
        // command's environment inside the `sh -c` shell.
        let command_line = build_command_line(&cmd);
        let timeout_ms = cmd.timeout_ms.unwrap_or(self.config.command_timeout_ms);
        let exec_args = self.exec_args(&handle.sandbox_internal_id, &command_line);

        let start = Instant::now();
        let command = run_host_command(
            self.config.wsl_exe(),
            &exec_args,
            cmd.stdin.clone(),
            Some(timeout_ms),
            handle.id,
        );
        let output = self.run_exec(handle, command).await?;
        let duration_ms = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        Ok(ExecResult {
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
            duration_ms,
        })
    }

    async fn fs_bind(
        &self,
        handle: &ProcessHandle,
        host_path: PathBuf,
        guest_path: PathBuf,
        _mode: BindMode,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        // TODO(gvisor): real host->sandbox binds require building an OCI bundle
        // with a `mounts` entry and switching from `runsc do` to
        // `runsc run`/`runsc exec`. `runsc do` runs in the host filesystem
        // namespace with no configurable bind points, so honoring a bind here
        // would silently expose the whole host fs (unsafe) or silently drop the
        // bind (a lie). Fail closed with a typed error until the bundle path is
        // implemented, rather than faking it.
        Err(SandboxAdapterError::BindGuestPathInvalid {
            guest_path,
            reason: format!(
                "gvisor adapter does not yet support host binds (host_path={}); \
                 `runsc do` has no configurable mount points. A future change will \
                 build an OCI bundle and switch to `runsc run`/`exec`.",
                host_path.display()
            ),
        })
    }

    async fn net_policy(
        &self,
        handle: &ProcessHandle,
        policy: NetPolicy,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        // Every exec passes `--network=none`, so the sandbox has no network
        // device at all: deny-all and loopback-only are both satisfied by the
        // absence of guest networking. An external allowlist cannot be honored
        // without a `--network=host`/netns bridge, so it fails closed.
        match policy {
            NetPolicy::DenyAll | NetPolicy::LoopbackOnly => Ok(()),
            NetPolicy::Allowlist(entries) if entries.is_empty() => Ok(()),
            NetPolicy::Allowlist(_) => Err(net_policy_failed(
                "gvisor sandboxes run with `--network=none` (no network device); external allowlist entries require a future netns bridge and fail closed",
            )),
            NetPolicy::HostInherited => Err(net_policy_failed(
                "gvisor cannot enforce attached host-inherited networking and fails closed",
            )),
        }
    }

    async fn kill(
        &self,
        handle: &ProcessHandle,
        signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        // `signal` is only recorded: the programs always get SIGKILL. An error
        // means that the end is not proven, so no STOP may follow from it.
        let result = self
            .kill_with(handle, signal, || self.end_sandbox_programs(handle))
            .await;
        if let Err(error) = &result {
            // Callers may ignore the error, and a repeat still has to end it.
            tracing::warn!(
                sandbox = %handle.sandbox_internal_id,
                %error,
                "a kill did not prove the end of a gVisor sandbox"
            );
        }
        result
    }

    async fn cleanup_after_restart(
        &self,
        handle: &ProcessHandle,
    ) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
        self.end_sandbox_programs(handle).await
    }

    /// Asks `/proc`, also for a handle of this adapter: its memory cannot prove
    /// that a program has ended whose exec was dropped or whose kill failed.
    async fn detached_status(
        &self,
        identity: &DetachedProcessIdentity,
    ) -> Result<ProcessStatus, SandboxAdapterError> {
        let handle = &identity.handle;
        if handle.adapter_id != AdapterId::new(GVISOR_ADAPTER_ID)
            || !is_valid_durable_sandbox_id(&handle.sandbox_internal_id)
        {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        let output = self
            .run_script(
                detached_status_script(&handle.sandbox_internal_id),
                handle.id,
            )
            .await?;
        let held = self
            .handles
            .lock()
            .map_err(|error| unavailable(format!("handle registry poisoned: {error}")))?
            .get(&handle.id)
            .map(HandleState::without_program);
        detached_status_from_probe(&handle.sandbox_internal_id, &output, held)
    }

    async fn status(&self, handle: &ProcessHandle) -> Result<ProcessStatus, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let status = self
            .handles
            .lock()
            .ok()
            .and_then(|map| map.get(&handle.id).map(|state| state.status.clone()))
            .unwrap_or(ProcessStatus::Orphaned);
        Ok(status)
    }

    async fn exit_code(&self, handle: &ProcessHandle) -> Result<Option<i32>, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        Ok(self
            .handles
            .lock()
            .ok()
            .and_then(|map| map.get(&handle.id).and_then(|state| state.exit_code)))
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            adapter_id: AdapterId::new(GVISOR_ADAPTER_ID),
            runtime_available: true,
            // gVisor's user-space sentry kernel gives the sandbox its own
            // filesystem view and (with `--network=none`) no network device at
            // all; both are strongly isolated from the host without the full
            // hardware-virtualization boundary of a Tier-3 microVM.
            filesystem_isolation_strength: IsolationStrength::Strong,
            network_isolation_strength: IsolationStrength::Strong,
            gpu_passthrough: GpuPassthrough::None,
            stdio_throughput_class: ThroughputClass::Medium,
            win32_native_fidelity: false,
            cross_machine_portable: true,
            isolation_tier: IsolationTier::Tier2Syscall,
            // gVisor's `systrap`/`ptrace` platform does not need nested virt.
            requires_nested_virt: false,
            supports_snapshot: false,
            supports_persistent_exec: false,
            supports_warm_agent: false,
            supports_live_token_stream: false,
        }
    }
}

/// Joined command line + env-overlay exports for one sandboxed command.
fn build_command_line(cmd: &Command) -> String {
    let mut prefix = String::new();
    for (key, value) in &cmd.env_overlay {
        // POSIX export so the value reaches the command's environment inside the
        // sandboxed `sh -c` shell.
        prefix.push_str(&format!("export {key}={}; ", shell_quote(value)));
    }
    let joined = cmd
        .argv
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    format!("{prefix}{joined}")
}

/// Minimal POSIX single-quote escaping so argv tokens survive the guest shell.
fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | ','))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn is_valid_durable_sandbox_id(value: &str) -> bool {
    value.strip_prefix("hsk-gvisor-").is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// Ends the programs of one sandbox, for a kill and after a restart. They are
/// found through `/proc`, so the host needs no `pgrep` or `pkill`.
///
/// A program is ours only when its arguments hold `do sh -c` followed by the
/// marker that [`GvisorAdapter::exec_args`] writes for exactly this id; that is
/// checked again directly before the signal. Any other program that names the id
/// is left alone, but the sandbox is then not reported as gone (exit 78).
///
/// The script holds the id only in two pieces, so it never finds itself or a
/// second clean-up of the same sandbox.
///
/// It finds only the program `runsc do`. That the sandbox itself ends together
/// with it is an assumption about the attached mode of gVisor; no live test has
/// shown it yet.
fn restart_cleanup_script(sandbox_id: &str) -> String {
    sandbox_script(
        sandbox_id,
        "search; found=$ours; \
         for pid in $ours; do \
           if is_ours \"$pid\"; then kill -KILL \"$pid\" 2>/dev/null || true; fi; \
         done; \
         left=20; \
         while [ \"$left\" -gt 0 ]; do \
           alive=0; for pid in $ours $others; do if names_id \"$pid\"; then alive=1; fi; done; \
           [ \"$alive\" -eq 1 ] || break; \
           left=$((left-1)); sleep 0.1; \
         done; \
         search; \
         if [ -n \"$ours\" ]; then echo \"still running:$ours\" >&2; exit 73; fi; \
         all_read; \
         if [ -n \"$others\" ]; then \
           echo \"not started by this adapter, but naming the sandbox:$others\" >&2; exit 78; \
         fi; \
         if [ -n \"$found\" ]; then echo HSK_RESTART_TERMINATED; else echo HSK_RESTART_ABSENT; fi",
    )
}

/// Whether a program of this sandbox still runs, by the same search and the same
/// proof as [`restart_cleanup_script`]. It signals nothing.
fn detached_status_script(sandbox_id: &str) -> String {
    sandbox_script(
        sandbox_id,
        "search; \
         if [ -n \"$ours\" ]; then echo HSK_SANDBOX_RUNNING; exit 0; fi; \
         all_read; \
         if [ -n \"$others\" ]; then \
           echo \"not started by this adapter, but naming the sandbox:$others\" >&2; exit 78; \
         fi; \
         echo HSK_SANDBOX_ENDED",
    )
}

fn sandbox_script(sandbox_id: &str, action: &str) -> String {
    debug_assert!(is_valid_durable_sandbox_id(sandbox_id));
    let (head, tail) = sandbox_id.split_at(sandbox_id.len().min(4));
    format!("id={head}''{tail}; {SANDBOX_SEARCH}{action}")
}

/// `held` is what this adapter remembers of the handle, if it is one of its own.
/// Between two execs such a handle has no program and is still in use.
fn detached_status_from_probe(
    sandbox_id: &str,
    output: &CliOutput,
    held: Option<ProcessStatus>,
) -> Result<ProcessStatus, SandboxAdapterError> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    match (output.exit_code, stdout.trim()) {
        (0, "HSK_SANDBOX_RUNNING") => Ok(ProcessStatus::Running),
        (0, "HSK_SANDBOX_ENDED") => Ok(held.unwrap_or(ProcessStatus::Ended)),
        (exit_code, _) => Err(spawn_failed(format!(
            "gVisor status of {sandbox_id} is unknown (exit {exit_code}): {}",
            output.stderr_text()
        ))),
    }
}

/// Shell functions of [`sandbox_script`]; they expect `id`. `args` holds
/// one argument per line. The script first has to find itself: without a usable
/// `/proc` or `tr` every program would look absent. A process that exists but
/// cannot be read is unknown, never absent: `search` notes it, and `all_read`
/// refuses to call anything absent after it (exit 76). It keeps no program that
/// was found from its signal. A list without the script itself is incomplete.
const SANDBOX_SEARCH: &str = "\
    nl=$(printf '\\nx'); nl=${nl%x}; \
    read_args() { args=$(tr '\\n\\000' ' \\n' 2>/dev/null <\"/proc/$1/cmdline\"); }; \
    names_id() { \
      if ! read_args \"$1\" && ! read_args \"$1\"; then \
        [ ! -e \"/proc/$1\" ] || unread=\"$unread $1\"; \
        return 1; \
      fi; \
      case \"$args\" in *\"$id\"*) return 0;; esac; \
      return 1; \
    }; \
    is_ours() { \
      names_id \"$1\" || return 1; \
      case \"$nl$args\" in \
        *\"${nl}do${nl}sh${nl}-c${nl}HSK_SANDBOX_ID=$id; export HSK_SANDBOX_ID;\"*) return 0;; \
      esac; \
      return 1; \
    }; \
    search() { \
      ours=''; others=''; unread=''; self=''; \
      for proc in /proc/[0-9]*; do \
        pid=${proc#/proc/}; if [ \"$pid\" = \"$$\" ]; then self=1; fi; \
        names_id \"$pid\" || continue; \
        if is_ours \"$pid\"; then ours=\"$ours $pid\"; else others=\"$others $pid\"; fi; \
      done; \
      [ -n \"$self\" ] || unread=\"$unread $$\"; \
    }; \
    all_read() { \
      [ -n \"$unread\" ] || return 0; \
      echo \"processes that cannot be read:$unread\" >&2; exit 76; \
    }; \
    read_args \"$$\"; \
    case \"$args\" in *HSK_RESTART_ABSENT*) ;; \
      *) echo 'the running programs cannot be read from /proc' >&2; exit 74;; \
    esac; ";

async fn verify_available(config: &GvisorConfig) -> Result<(), SandboxAdapterError> {
    // 1. wsl.exe + distro registered.
    let distros = run_host_command(
        config.wsl_exe(),
        &["-l".to_string(), "-q".to_string()],
        None,
        Some(PROBE_TIMEOUT_MS),
        Uuid::nil(),
    )
    .await
    .map_err(|error| unavailable(format!("wsl.exe unavailable: {error}")))?;
    if distros.exit_code != 0 {
        return Err(unavailable(format!(
            "`wsl -l -q` failed: {}",
            distros.stderr_text()
        )));
    }
    let distro_text = decode_wsl_output(&distros.stdout);
    let distro_present = distro_text
        .lines()
        .map(|line| line.trim().trim_matches('\0').trim())
        .any(|line| line.eq_ignore_ascii_case(config.distro()));
    if !distro_present {
        return Err(unavailable(format!(
            "WSL distro `{}` is not registered (found: {})",
            config.distro(),
            distro_text.replace(['\r', '\n', '\0'], " ").trim()
        )));
    }

    // 2. runsc binary exists and is executable inside WSL.
    let bin_probe = run_host_command(
        config.wsl_exe(),
        &[
            "-d".to_string(),
            config.distro().to_string(),
            "-u".to_string(),
            config.user().to_string(),
            "-e".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            format!("test -x '{}' && echo RUNSC_PRESENT", config.runsc_bin()),
        ],
        None,
        Some(PROBE_TIMEOUT_MS),
        Uuid::nil(),
    )
    .await
    .map_err(|error| unavailable(format!("wsl runsc binary probe failed: {error}")))?;
    if bin_probe.exit_code != 0
        || !String::from_utf8_lossy(&bin_probe.stdout).contains("RUNSC_PRESENT")
    {
        return Err(unavailable(format!(
            "runsc unavailable in WSL distro `{}` (runsc path `{}`): {}",
            config.distro(),
            config.runsc_bin(),
            bin_probe.stderr_text()
        )));
    }

    // 3. Real smoke: actually start a gVisor sandbox and confirm it runs a
    //    command. This is the load-bearing probe — a present binary that cannot
    //    start a sandbox in this WSL2 must surface as Unavailable, not be
    //    treated as a working adapter.
    const SMOKE_MARKER: &str = "gvisor-smoke-ok";
    let mut smoke_args = vec![
        "-d".to_string(),
        config.distro().to_string(),
        "-u".to_string(),
        config.user().to_string(),
        "-e".to_string(),
        config.runsc_bin().to_string(),
        "--network=none".to_string(),
        format!("--platform={}", config.platform()),
    ];
    if config.ignore_cgroups() {
        smoke_args.push("--ignore-cgroups".to_string());
    }
    smoke_args.push("do".to_string());
    smoke_args.push("echo".to_string());
    smoke_args.push(SMOKE_MARKER.to_string());

    let smoke = run_host_command(
        config.wsl_exe(),
        &smoke_args,
        None,
        Some(PROBE_TIMEOUT_MS),
        Uuid::nil(),
    )
    .await
    .map_err(|error| unavailable(format!("runsc smoke sandbox failed to run: {error}")))?;

    if smoke.exit_code != 0 || !String::from_utf8_lossy(&smoke.stdout).contains(SMOKE_MARKER) {
        return Err(unavailable(format!(
            "runsc could not start a gVisor sandbox in WSL distro `{}` (platform={}, user={}, exit {}): stdout={:?} stderr={}",
            config.distro(),
            config.platform(),
            config.user(),
            smoke.exit_code,
            String::from_utf8_lossy(&smoke.stdout).trim(),
            smoke.stderr_text()
        )));
    }

    Ok(())
}

/// Host-process runner mirroring the cloud_hypervisor/Docker/Podman bridge
/// style: hides the console window on Windows, enforces a timeout, and maps
/// spawn/wait failures to typed adapter errors.
async fn run_host_command(
    executable: &Path,
    args: &[String],
    stdin: Option<Bytes>,
    timeout_ms: Option<u64>,
    handle_id: Uuid,
) -> Result<CliOutput, SandboxAdapterError> {
    use tokio::io::AsyncWriteExt;

    let start = Instant::now();
    let mut command = TokioCommand::new(executable);
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_command_window(&mut command);

    let mut child = command
        .spawn()
        .map_err(|error| SandboxAdapterError::AdapterUnavailable {
            adapter_id: AdapterId::new(GVISOR_ADAPTER_ID),
            reason: format!(
                "failed to spawn `{}`: {error}",
                executable.to_string_lossy()
            ),
        })?;

    if let Some(input) = stdin {
        if let Some(mut child_stdin) = child.stdin.take() {
            tokio::spawn(async move {
                let _ = child_stdin.write_all(&input).await;
            });
        }
    }

    let wait = child.wait_with_output();
    let output = if let Some(timeout_ms) = timeout_ms {
        tokio::time::timeout(Duration::from_millis(timeout_ms), wait)
            .await
            .map_err(|_| timed_out(handle_id, timeout_ms))?
    } else {
        wait.await
    }
    .map_err(|error| spawn_failed(format!("command wait failed: {error}")))?;

    Ok(CliOutput {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: Bytes::from(output.stdout),
        stderr: Bytes::from(output.stderr),
        duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOutput {
    exit_code: i32,
    stdout: Bytes,
    stderr: Bytes,
    #[allow(dead_code)]
    duration_ms: u64,
}

impl CliOutput {
    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_string()
    }
}

/// WSL CLI commands like `wsl -l -q` emit UTF-16LE; runtime `-e` of a command's
/// stdout emits raw UTF-8. Detect heavy NUL density to decode UTF-16, else
/// UTF-8.
fn decode_wsl_output(bytes: &[u8]) -> String {
    let nul_count = bytes.iter().filter(|byte| **byte == 0).count();
    if nul_count > bytes.len().saturating_div(4) {
        let mut units = Vec::with_capacity(bytes.len() / 2);
        for chunk in bytes.chunks(2) {
            if chunk.len() == 2 {
                units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
            }
        }
        String::from_utf16_lossy(&units)
            .trim_start_matches('\u{feff}')
            .to_string()
    } else {
        String::from_utf8_lossy(bytes).to_string()
    }
}

fn hide_command_window(command: &mut TokioCommand) {
    #[cfg(windows)]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

fn spawn_failed(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::SpawnFailed {
        adapter_id: AdapterId::new(GVISOR_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

fn exec_killed() -> SandboxAdapterError {
    spawn_failed("the exec was ended by a kill of its sandbox")
}

fn net_policy_failed(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::NetPolicyApplyFailed {
        adapter_id: AdapterId::new(GVISOR_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

fn validate_supported_resource_limits(limits: &ResourceLimits) -> Result<(), SandboxAdapterError> {
    if limits.disk_read_bytes_per_sec.is_some()
        || limits.disk_write_bytes_per_sec.is_some()
        || limits.net_bandwidth_bytes_per_sec.is_some()
    {
        return Err(spawn_failed(
            "gVisor ResourceLimits disk/net bytes-per-second token-bucket limits are not \
             enforceable by this adapter path yet; refusing to silently ignore requested \
             per-device rate limits",
        ));
    }
    Ok(())
}

fn unavailable(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::AdapterUnavailable {
        adapter_id: AdapterId::new(GVISOR_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

fn timed_out(handle_id: Uuid, timeout_ms: u64) -> SandboxAdapterError {
    let _ = handle_id;
    SandboxAdapterError::SpawnFailed {
        adapter_id: AdapterId::new(GVISOR_ADAPTER_ID),
        reason: format!("gvisor sandbox exec timed out after {timeout_ms}ms"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn build_command_line_joins_argv() {
        let cmd = Command {
            argv: vec!["echo".to_string(), "hello world".to_string()],
            env_overlay: BTreeMap::new(),
            stdin: None,
            timeout_ms: None,
        };
        assert_eq!(build_command_line(&cmd), "echo 'hello world'");
    }

    #[test]
    fn build_command_line_prefixes_env_overlay_exports() {
        let mut env_overlay = BTreeMap::new();
        env_overlay.insert("FOO".to_string(), "bar baz".to_string());
        let cmd = Command {
            argv: vec!["printenv".to_string(), "FOO".to_string()],
            env_overlay,
            stdin: None,
            timeout_ms: None,
        };
        assert_eq!(
            build_command_line(&cmd),
            "export FOO='bar baz'; printenv FOO"
        );
    }

    #[test]
    fn exec_args_carry_network_none_and_platform() {
        let config = GvisorConfig {
            distro: "Ubuntu".to_string(),
            user: "root".to_string(),
            wsl_exe: PathBuf::from("wsl.exe"),
            runsc_bin: "/opt/runsc".to_string(),
            platform: "systrap".to_string(),
            work_dir: "/work".to_string(),
            command_timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
            ignore_cgroups: false,
        };
        let adapter = GvisorAdapter {
            config,
            handles: Arc::new(Mutex::new(HashMap::new())),
        };
        let sandbox_id = "hsk-gvisor-0123456789abcdef0123456789abcdef";
        let args = adapter.exec_args(sandbox_id, "echo hi");
        assert!(args.contains(&"--network=none".to_string()));
        assert!(args.contains(&"--platform=systrap".to_string()));
        assert!(args.contains(&"do".to_string()));
        assert!(!args.contains(&"--ignore-cgroups".to_string()));
        // `-u <user>` must be present so runsc runs as the privileged user.
        let u_idx = args.iter().position(|a| a == "-u").expect("`-u` present");
        assert_eq!(args[u_idx + 1], "root");
        // The durable sandbox identity is present in the host command line so a
        // fresh adapter can find an in-flight prior-boot `runsc do` process.
        assert_eq!(
            args.last().unwrap(),
            "HSK_SANDBOX_ID=hsk-gvisor-0123456789abcdef0123456789abcdef; export HSK_SANDBOX_ID; echo hi"
        );
        // The clean-up looks for exactly the arguments that are written here.
        let tail = args[args.len() - 4..].join("${nl}");
        let marker = tail.replace(sandbox_id, "$id").replace(" echo hi", "");
        assert!(restart_cleanup_script(sandbox_id).contains(&format!("*\"${{nl}}{marker}\"*)")));
    }

    #[test]
    fn restart_cleanup_signals_only_a_program_whose_arguments_it_just_checked() {
        let sandbox_id = "hsk-gvisor-0123456789abcdef0123456789abcdef";
        let script = restart_cleanup_script(sandbox_id);
        assert!(!script.contains('\n'), "the script is one argv element");
        // The id is whole for the shell, but not in the arguments of the script itself.
        assert!(script.starts_with("id=hsk-''gvisor-0123456789abcdef0123456789abcdef; "));
        assert!(
            !script.contains(sandbox_id),
            "the clean-up would find itself"
        );
        for tool in ["pgrep", "pkill", "killall", "pidof"] {
            assert!(
                !script.contains(tool),
                "never search or signal by pattern: {tool}"
            );
        }
        assert_eq!(script.matches("kill ").count(), 1);
        assert!(script.contains("if is_ours \"$pid\"; then kill -KILL \"$pid\""));

        let at = |text: &str| {
            script
                .rfind(text)
                .unwrap_or_else(|| panic!("missing {text}"))
        };
        // Without a readable /proc nothing is searched, signalled or reported as gone.
        assert!(at("read_args \"$$\"") < at("exit 74"));
        assert!(at("exit 74") < script.find("search; found=").expect("first search"));
        // Only a process that is gone may be skipped; an unreadable one is noted, and so
        // is a list without this script. Neither keeps a found program from its signal.
        assert!(script.contains("[ ! -e \"/proc/$1\" ] || unread=\"$unread $1\"; "));
        assert!(script.contains("[ -n \"$self\" ] || unread=\"$unread $$\"; "));
        assert!(!script.contains("[ -r "));
        assert_eq!(script.matches("all_read; ").count(), 1);
        assert!(at("exit 73") < at("all_read; "));
        assert!(at("all_read; ") < at("exit 78"));
        // The end is read anew after the signal, and an unknown program is no absence.
        assert!(at("kill -KILL") < at("search; if [ -n \"$ours\" ]"));
        assert!(at("search; if [ -n \"$ours\" ]") < at("exit 73"));
        assert!(at("exit 73") < at("exit 78"));
        assert!(at("exit 78") < at("echo HSK_RESTART_TERMINATED"));
    }

    #[test]
    fn detached_status_is_an_end_only_when_the_search_found_no_program() {
        let sandbox_id = "hsk-gvisor-0123456789abcdef0123456789abcdef";
        let script = detached_status_script(sandbox_id);
        let cleanup = restart_cleanup_script(sandbox_id);
        let search = cleanup
            .find("search; found=")
            .expect("the search ends here");
        assert!(
            script.starts_with(&cleanup[..search]),
            "same proof as the clean-up"
        );
        assert!(!script.contains("kill"), "a query signals nothing");
        let at = |text: &str| {
            script
                .find(text)
                .unwrap_or_else(|| panic!("missing {text}"))
        };
        assert!(at("echo HSK_SANDBOX_RUNNING") < at("all_read; "));
        assert!(at("all_read; ") < at("echo HSK_SANDBOX_ENDED"));

        let probe = |exit_code: i32, stdout: &str, held: Option<ProcessStatus>| {
            let output = CliOutput {
                exit_code,
                stdout: Bytes::from(stdout.to_string()),
                stderr: Bytes::from_static(b"reason"),
                duration_ms: 0,
            };
            detached_status_from_probe(sandbox_id, &output, held).ok()
        };
        let killed = ProcessStatus::Killed {
            by_signal: Signal::Kill,
        };
        let (running, ended) = ("HSK_SANDBOX_RUNNING\n", "HSK_SANDBOX_ENDED\n");
        assert_eq!(probe(0, running, None), Some(ProcessStatus::Running));
        assert_eq!(probe(0, ended, None), Some(ProcessStatus::Ended));
        // What the adapter remembers does not end a running program.
        assert_eq!(
            probe(0, running, Some(killed.clone())),
            Some(ProcessStatus::Running)
        );
        assert_eq!(probe(0, ended, Some(killed.clone())), Some(killed));
        assert_eq!(
            probe(0, ended, Some(ProcessStatus::Running)),
            Some(ProcessStatus::Running),
            "an own handle between two execs is still in use"
        );
        for (exit_code, stdout) in [(74, ""), (76, ""), (78, ""), (1, ended), (0, "")] {
            assert_eq!(probe(exit_code, stdout, None), None, "unknown is an error");
        }
    }

    fn held_adapter() -> (GvisorAdapter, ProcessHandle) {
        let handle = ProcessHandle::new(
            AdapterId::new(GVISOR_ADAPTER_ID),
            None,
            "hsk-gvisor-0123456789abcdef0123456789abcdef".to_string(),
        );
        let state = HandleState::default();
        let adapter = GvisorAdapter {
            config: GvisorConfig::default(),
            handles: Arc::new(Mutex::new(HashMap::from([(handle.id, state)]))),
        };
        (adapter, handle)
    }

    fn exited(exit_code: i32) -> Result<CliOutput, SandboxAdapterError> {
        Ok(CliOutput {
            exit_code,
            stdout: Bytes::new(),
            stderr: Bytes::new(),
            duration_ms: 0,
        })
    }

    #[tokio::test]
    async fn kill_succeeds_only_when_no_program_is_left_and_stops_the_exec() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let killed = ProcessStatus::Killed {
            by_signal: Signal::Term,
        };
        let searches = AtomicUsize::new(0);
        let search = |left: bool| {
            searches.fetch_add(1, SeqCst);
            async move {
                if left {
                    Err(spawn_failed("still running"))
                } else {
                    Ok(RestartCleanupOutcome::AlreadyAbsent)
                }
            }
        };

        // A host command that never returns by itself, and a program that stays.
        let (adapter, handle) = held_adapter();
        let exec = adapter.run_exec(&handle, std::future::pending());
        let kill = adapter.kill_with(&handle, Signal::Term, || {
            let running = adapter.with_state(&handle, |state| state.running_execs);
            assert_eq!(running.expect("held"), 0, "the search comes last");
            search(true)
        });
        let (exec, kill) = tokio::join!(exec, kill);
        let error = exec.expect_err("a killed exec is no exit").to_string();
        assert!(error.contains("ended by a kill"), "{error}");
        // A failed proof is an error: the handle is not reported as killed.
        assert!(kill.is_err(), "a program is left");
        let status = adapter.status(&handle).await.expect("held");
        assert_eq!(status, ProcessStatus::Running);
        let status = adapter.with_state(&handle, |state| state.without_program());
        assert_eq!(status.expect("held"), ProcessStatus::Ended);
        let refused = adapter.run_exec(&handle, async { exited(0) }).await;
        assert!(refused.is_err(), "a failed kill also stops new execs");
        // An aborted attempt proves nothing. The next one searches again.
        let aborted = adapter.kill_with(&handle, Signal::Term, std::future::pending);
        let aborted = tokio::time::timeout(Duration::from_millis(10), aborted).await;
        assert!(aborted.is_err());
        let status = adapter.status(&handle).await.expect("held");
        assert_eq!(status, ProcessStatus::Running);
        adapter
            .kill_with(&handle, Signal::Term, || search(false))
            .await
            .expect("no program is left");
        assert_eq!(searches.swap(0, SeqCst), 2);
        assert_eq!(adapter.status(&handle).await.expect("held"), killed);
        assert_eq!(adapter.exit_code(&handle).await.expect("held"), None);
        let refused = adapter.run_exec(&handle, async { exited(0) }).await;
        assert!(refused.is_err(), "a killed handle runs nothing more");

        // Without a running exec it is one search.
        let (adapter, handle) = held_adapter();
        let exec = adapter.run_exec(&handle, async { exited(3) }).await;
        assert_eq!(exec.expect("ordinary exit").exit_code, 3);
        let status = adapter.status(&handle).await.expect("held");
        assert_eq!(status, ProcessStatus::Exited { code: 3 });
        adapter
            .kill_with(&handle, Signal::Term, || search(false))
            .await
            .expect("nothing runs");
        assert_eq!(searches.swap(0, SeqCst), 1);
        assert_eq!(adapter.status(&handle).await.expect("held"), killed);

        // A host command that returns only after the kill was asked for.
        let (adapter, handle) = held_adapter();
        let exec = adapter.run_exec(&handle, async {
            adapter
                .with_state(&handle, |state| state.killed = true)
                .expect("held");
            exited(137)
        });
        assert!(
            exec.await.is_err(),
            "the end of a killed program is no exit"
        );
        assert_eq!(adapter.exit_code(&handle).await.expect("held"), None);

        // After a restart the handle is not held: refused, and nothing is ended.
        searches.store(0, SeqCst);
        let stranger = ProcessHandle::new(
            AdapterId::new(GVISOR_ADAPTER_ID),
            None,
            handle.sandbox_internal_id.clone(),
        );
        let refused = adapter
            .kill_with(&stranger, Signal::Kill, || search(false))
            .await;
        assert!(matches!(
            refused,
            Err(SandboxAdapterError::ProcessHandleStale { .. })
        ));
        assert_eq!(searches.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn two_kills_at_once_prove_the_end_each() {
        for second_proves in [true, false] {
            let (adapter, handle) = held_adapter();
            let both_search = tokio::sync::Barrier::new(2);
            let kill = |proven: bool| {
                let both_search = &both_search;
                adapter.kill_with(&handle, Signal::Kill, move || async move {
                    both_search.wait().await;
                    if proven {
                        Ok(RestartCleanupOutcome::Terminated)
                    } else {
                        Err(spawn_failed("still running"))
                    }
                })
            };
            let exec = adapter.run_exec(&handle, std::future::pending());
            let (exec, first, second) = tokio::join!(exec, kill(true), kill(second_proves));
            assert!(exec.is_err(), "a killed exec is no exit");
            first.expect("proven by itself");
            assert_eq!(second.is_ok(), second_proves, "no kill borrows a proof");
        }
    }

    #[tokio::test]
    async fn a_dropped_exec_no_longer_counts_as_running() {
        let (adapter, handle) = held_adapter();
        let exec = adapter.run_exec(&handle, std::future::pending());
        let dropped = tokio::time::timeout(Duration::from_millis(10), exec).await;
        assert!(dropped.is_err(), "the command never returns");
        let running = adapter.with_state(&handle, |state| state.running_execs);
        assert_eq!(running.expect("held"), 0);
    }

    #[test]
    fn restart_cleanup_accepts_only_exact_generated_durable_id_grammar() {
        let valid = "hsk-gvisor-0123456789abcdef0123456789abcdef";
        assert!(is_valid_durable_sandbox_id(valid));

        for invalid in [
            "hsk-gvisor-.*",
            "hsk-gvisor-[a-f]",
            "hsk-gvisor-0123456789abcdef0123456789abcde ",
            "hsk-gvisor-0123456789abcdef0123456789abcde\n",
            "hsk-gvisor-0123456789abcdef0123456789abcdef0",
            "hsk-gvisor-0123456789ABCDEF0123456789ABCDEF",
        ] {
            assert!(
                !is_valid_durable_sandbox_id(invalid),
                "invalid durable id must be rejected before any search: {invalid:?}"
            );
        }
    }

    #[test]
    fn exec_args_include_ignore_cgroups_when_enabled() {
        let config = GvisorConfig {
            distro: "Ubuntu".to_string(),
            user: "root".to_string(),
            wsl_exe: PathBuf::from("wsl.exe"),
            runsc_bin: "/opt/runsc".to_string(),
            platform: "systrap".to_string(),
            work_dir: "/work".to_string(),
            command_timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
            ignore_cgroups: true,
        };
        let adapter = GvisorAdapter {
            config,
            handles: Arc::new(Mutex::new(HashMap::new())),
        };
        let args = adapter.exec_args("hsk-gvisor-test", "true");
        assert!(args.contains(&"--ignore-cgroups".to_string()));
    }

    #[tokio::test]
    async fn spawn_fails_closed_for_unenforced_rate_limits_before_runtime_probe() {
        let config = GvisorConfig {
            distro: "Ubuntu".to_string(),
            user: "root".to_string(),
            wsl_exe: PathBuf::from("wsl.exe"),
            runsc_bin: "/opt/runsc".to_string(),
            platform: "systrap".to_string(),
            work_dir: "/work".to_string(),
            command_timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
            ignore_cgroups: false,
        };
        let adapter = GvisorAdapter {
            config,
            handles: Arc::new(Mutex::new(HashMap::new())),
        };

        for limits in [
            ResourceLimits {
                disk_read_bytes_per_sec: Some(1_000_000),
                ..Default::default()
            },
            ResourceLimits {
                disk_write_bytes_per_sec: Some(1_000_000),
                ..Default::default()
            },
            ResourceLimits {
                net_bandwidth_bytes_per_sec: Some(1_000_000),
                ..Default::default()
            },
        ] {
            let spec = ProcessSpec {
                id: AdapterId::new("gvisor-rate-limit-test"),
                image_or_root: crate::sandbox::ImageRef::new("runsc-do"),
                cmd: vec!["true".to_string()],
                env: BTreeMap::new(),
                cwd: None,
                binds: Vec::new(),
                net_policy: NetPolicy::DenyAll,
                resource_limits: limits,
                idle_timeout_ms: None,
                required_capabilities: Default::default(),
                trust_class: crate::sandbox::TrustClass::UntrustedAgent,
                metadata: BTreeMap::new(),
            };
            let err = adapter
                .spawn(spec)
                .await
                .expect_err("gVisor must fail closed for unenforced rate limits");
            match err {
                SandboxAdapterError::SpawnFailed { adapter_id, reason } => {
                    assert_eq!(adapter_id, AdapterId::new(GVISOR_ADAPTER_ID));
                    assert!(reason.contains("not enforceable"), "{reason}");
                    assert!(reason.contains("per-device rate limits"), "{reason}");
                }
                other => panic!("expected SpawnFailed, got {other:?}"),
            }
        }
    }

    #[test]
    fn default_config_uses_proven_values_when_env_unset() {
        // Note: this asserts the compiled-in defaults, not env overrides.
        let config = GvisorConfig {
            distro: DEFAULT_DISTRO.to_string(),
            user: DEFAULT_USER.to_string(),
            wsl_exe: PathBuf::from("wsl.exe"),
            runsc_bin: DEFAULT_RUNSC_BIN.to_string(),
            platform: DEFAULT_PLATFORM.to_string(),
            work_dir: DEFAULT_WORK_DIR.to_string(),
            command_timeout_ms: DEFAULT_COMMAND_TIMEOUT_MS,
            ignore_cgroups: false,
        };
        assert_eq!(config.distro(), "Ubuntu");
        assert_eq!(config.user(), "root");
        assert_eq!(config.platform(), "systrap");
        assert_eq!(config.command_timeout_ms(), 60_000);
        assert!(!config.ignore_cgroups());
    }

    /// One process as Linux names it: a process id alone may be given away again.
    type LinuxProcess = (u32, u64);

    /// The processes of the distribution, read without any id of a sandbox.
    struct ProcessList {
        /// The parent of every running process.
        parents: HashMap<LinuxProcess, u32>,
        /// The processes whose program or first argument is `runsc`.
        runsc: Vec<LinuxProcess>,
        /// The `runsc` processes whose arguments hold the mark of the searched sandbox.
        marked: Vec<LinuxProcess>,
    }

    impl ProcessList {
        /// Everything that the marked programs started and that did not get another parent.
        fn tree(&self) -> Vec<LinuxProcess> {
            let mut tree = self.marked.clone();
            let mut next = 0;
            while let Some(&(pid, _)) = tree.get(next) {
                for (&child, &parent) in &self.parents {
                    if parent == pid && !tree.contains(&child) {
                        tree.push(child);
                    }
                }
                next += 1;
            }
            tree.sort_unstable();
            tree
        }
    }

    /// Reads every process once and signals none. An ended process that only waits for its
    /// parent is left out. The mark stands in two pieces in the script, so the script does not
    /// find itself.
    fn list_processes_script(mark: &str) -> String {
        let (head, tail) = mark.split_at(mark.len() / 2);
        format!(
            "m={head}''{tail}; self=''; \
             for p in /proc/[0-9]*; do \
               pid=${{p#/proc/}}; if [ \"$pid\" = \"$$\" ]; then self=1; fi; \
               if ! stat=$(cat \"$p/stat\" 2>/dev/null) \
                 || ! args=$(tr '\\n\\000' ' \\n' 2>/dev/null <\"$p/cmdline\"); then \
                 [ ! -e \"$p\" ] || echo \"UNREAD $pid\"; continue; \
               fi; \
               set -f; set -- ${{stat##*) }}; set +f; \
               kind=-; name=$(readlink \"$p/exe\" 2>/dev/null); first=${{args%%[[:space:]]*}}; \
               case \"${{name##*/}} ${{first##*/}}\" in \
                 *runsc*) kind=R; case \"$args\" in *\"$m\"*) kind=M;; esac;; \
               esac; \
               echo \"P $pid $2 ${{20}} $1 $kind\"; \
             done; \
             [ -n \"$self\" ] && echo END"
        )
    }

    async fn list_processes(adapter: &GvisorAdapter, mark: &str) -> Result<ProcessList, String> {
        let output = adapter
            .run_script(list_processes_script(mark), Uuid::nil())
            .await
            .map_err(|error| error.to_string())?;
        let text = String::from_utf8_lossy(&output.stdout);
        if output.exit_code != 0 || text.lines().last() != Some("END") {
            return Err(format!("incomplete list: {output:?}"));
        }
        let mut list = ProcessList {
            parents: HashMap::new(),
            runsc: Vec::new(),
            marked: Vec::new(),
        };
        for line in text.lines().filter(|line| *line != "END") {
            let words: Vec<&str> = line.split(' ').collect();
            let ["P", pid, parent, started, state, kind] = words[..] else {
                return Err(format!("process that cannot be read: {line:?}"));
            };
            if matches!(state, "Z" | "X") {
                continue;
            }
            let (Ok(pid), Ok(parent), Ok(started)) = (
                pid.parse::<u32>(),
                parent.parse::<u32>(),
                started.parse::<u64>(),
            ) else {
                return Err(format!("unexpected line: {line:?}"));
            };
            let process = (pid, started);
            list.parents.insert(process, parent);
            if kind != "-" {
                list.runsc.push(process);
            }
            if kind == "M" {
                list.marked.push(process);
            }
        }
        Ok(list)
    }

    /// Waits until the sandbox has started: `runsc do` has processes below it, and they stay
    /// the same for one second.
    async fn started_tree(
        adapter: &GvisorAdapter,
        mark: &str,
    ) -> Result<Vec<LinuxProcess>, String> {
        let limit = Instant::now() + Duration::from_secs(45);
        let mut before = Vec::new();
        loop {
            let tree = list_processes(adapter, mark).await?.tree();
            if tree.len() > 1 && tree == before {
                return Ok(tree);
            }
            if Instant::now() >= limit {
                return Err(format!("no steady process tree below `runsc do`: {tree:?}"));
            }
            before = tree;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn searched_status(
        adapter: &GvisorAdapter,
        handle: &ProcessHandle,
    ) -> Result<ProcessStatus, SandboxAdapterError> {
        let identity = DetachedProcessIdentity {
            process_uuid: handle.id,
            handle: handle.clone(),
            executable_sha256: None,
            os_creation_time_100ns: None,
        };
        adapter.detached_status(&identity).await
    }

    /// Two real sandboxes; a kill ends exactly the first with every process of it, and the
    /// second one lives on. The processes are found by a mark in the command and by their
    /// parents, never by the id that the adapter searches. This also decides whether a sandbox
    /// ends together with its `runsc do`, as [`restart_cleanup_script`] assumes.
    ///
    /// The test itself signals nothing. A `runsc` process that is new and belongs to neither
    /// tree fails it: it may be a left part of ours or belong to somebody else, so nothing else
    /// may start gVisor meanwhile.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "starts real gVisor sandboxes in WSL, without KVM; run with -- --ignored"]
    async fn live_a_kill_ends_every_process_of_exactly_its_sandbox() {
        let adapter = GvisorAdapter::try_new(GvisorConfig::default())
            .await
            .unwrap_or_else(|error| panic!("this test needs WSL and a runsc that starts: {error}"));
        let mut sandboxes = Vec::new();
        for _ in 0..2 {
            let spec = ProcessSpec {
                id: AdapterId::new("gvisor-live-kill"),
                image_or_root: crate::sandbox::ImageRef::new("runsc-do"),
                cmd: vec!["true".to_string()],
                env: BTreeMap::new(),
                cwd: None,
                binds: Vec::new(),
                net_policy: NetPolicy::DenyAll,
                resource_limits: ResourceLimits::default(),
                idle_timeout_ms: None,
                required_capabilities: Default::default(),
                trust_class: crate::sandbox::TrustClass::UntrustedAgent,
                metadata: BTreeMap::new(),
            };
            let handle = adapter.spawn(spec).await.expect("a handle, no program yet");
            let mark = format!("hsk-live-mark-{}", Uuid::now_v7().simple());
            sandboxes.push((handle, mark));
        }
        let before = list_processes(&adapter, &sandboxes[0].1)
            .await
            .expect("list the processes before the start");
        // The commands end by themselves after two minutes, also when this test breaks off.
        let mut execs: Vec<_> = sandboxes
            .iter()
            .map(|(handle, mark)| {
                let (adapter, handle) = (adapter.clone(), handle.clone());
                let command = Command {
                    argv: vec![
                        "sh".to_string(),
                        "-c".to_string(),
                        format!("sleep 120; : {mark}"),
                    ],
                    env_overlay: BTreeMap::new(),
                    stdin: None,
                    timeout_ms: Some(150_000),
                };
                tokio::spawn(async move { adapter.exec(&handle, command).await })
            })
            .collect();

        // From here on nothing panics before both sandboxes got their kill.
        let mut failures = Vec::new();
        let mut trees = Vec::new();
        for (handle, mark) in &sandboxes {
            trees.push(started_tree(&adapter, mark).await.unwrap_or_else(|error| {
                failures.push(format!("{mark}: {error}"));
                Vec::new()
            }));
            let answer = searched_status(&adapter, handle).await;
            if !matches!(answer, Ok(ProcessStatus::Running)) {
                failures.push(format!("{mark}: status before the kill {answer:?}"));
            }
        }
        for (index, (handle, mark)) in sandboxes.iter().enumerate() {
            // The second kill finds nothing any more.
            for round in 1..=2 {
                if let Err(error) = adapter.kill(handle, Signal::Kill).await {
                    failures.push(format!("{mark}, kill {round}: {error}"));
                }
            }
            let others: &[LinuxProcess] = if index == 0 { &trees[1] } else { &[] };
            // The kill has succeeded, so everything must be gone now, not later.
            match list_processes(&adapter, mark).await {
                Ok(list) => {
                    let left: Vec<_> = trees[index]
                        .iter()
                        .filter(|&process| list.parents.contains_key(process))
                        .collect();
                    if !left.is_empty() || !list.marked.is_empty() {
                        failures.push(format!("{mark}: left {left:?}, marked {:?}", list.marked));
                    }
                    let unknown: Vec<_> = list
                        .runsc
                        .iter()
                        .filter(|&process| {
                            !before.parents.contains_key(process) && !others.contains(process)
                        })
                        .collect();
                    if !unknown.is_empty() {
                        failures.push(format!("{mark}: `runsc` of unknown origin {unknown:?}"));
                    }
                    if !others
                        .iter()
                        .all(|process| list.parents.contains_key(process))
                    {
                        failures.push(format!("the kill of {mark} hit the other: {others:?}"));
                    }
                }
                Err(error) => failures.push(format!("{mark}: after the kill: {error}")),
            }
            let answer = searched_status(&adapter, handle).await;
            if !matches!(answer, Ok(ProcessStatus::Killed { .. })) {
                failures.push(format!("{mark}: status after the kill {answer:?}"));
            }
            if index == 0 {
                let answer = searched_status(&adapter, &sandboxes[1].0).await;
                if !matches!(answer, Ok(ProcessStatus::Running)) || execs[1].is_finished() {
                    failures.push(format!("the other sandbox after the kill: {answer:?}"));
                }
            }
            match tokio::time::timeout(Duration::from_secs(10), &mut execs[index]).await {
                Ok(Ok(Err(error))) if error.to_string() == exec_killed().to_string() => {}
                other => failures.push(format!("{mark}: its exec reported {other:?}")),
            }
        }
        // An adapter that never held the handles, as after a restart, finds the same end.
        let restarted = GvisorAdapter {
            config: adapter.config.clone(),
            handles: Arc::new(Mutex::new(HashMap::new())),
        };
        for (handle, mark) in &sandboxes {
            let answer = restarted.cleanup_after_restart(handle).await;
            if !matches!(answer, Ok(RestartCleanupOutcome::AlreadyAbsent)) {
                failures.push(format!("{mark}: search after a restart {answer:?}"));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
