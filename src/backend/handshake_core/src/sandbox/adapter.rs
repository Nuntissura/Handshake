use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::process::ExitStatus;
use std::path::PathBuf;

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::model_runtime::WarmAgentTransport;

use super::types::{
    AdapterId, BindMode, Command, ExecResult, NetPolicy, ProcessHandle, ProcessSpec, ProcessStatus,
    RequiredCapability, SandboxAdapterError, Signal, SnapshotRef,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationStrength {
    Weak,
    Strong,
    VeryStrong,
}

/// Master Spec v02.187 §3.5.3 strong-isolation tier ladder.
///
/// Tiers are ordered by escape-resistance strength: a container namespace
/// jail (Tier 1) is weaker than a syscall-filtering substrate (Tier 2),
/// which is weaker than a hardware-virtualized microVM (Tier 3). Selection
/// uses [`IsolationTier::rank`] to compare a candidate adapter's tier
/// against the minimum tier a workload's [`TrustClass`] demands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationTier {
    /// OS-level container / namespace isolation (Docker, Podman, AppContainer).
    Tier1Container,
    /// Syscall-filtering / user-space kernel substrate (e.g. gVisor-class).
    Tier2Syscall,
    /// Hardware-virtualized microVM (e.g. Firecracker-class).
    Tier3Microvm,
}

impl IsolationTier {
    /// Comparable strength rank: 1 (weakest) .. 3 (strongest).
    pub fn rank(self) -> u8 {
        match self {
            Self::Tier1Container => 1,
            Self::Tier2Syscall => 2,
            Self::Tier3Microvm => 3,
        }
    }
}

/// Effective network posture enforced for an attached process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachedNetworkMode {
    /// AppContainer receives no network capability.
    DenyAll,
    /// AppContainer receives only the outbound `internetClient` capability.
    /// Loopback, listeners, and private-network access remain unavailable.
    OutboundInternetClient,
}

/// Exact standard-stream disposition requested for an attached process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachedStdioMode {
    Null,
    Pipe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedStdioContract {
    pub stdin: AttachedStdioMode,
    pub stdout: AttachedStdioMode,
    pub stderr: AttachedStdioMode,
}

impl AttachedStdioContract {
    pub const fn null_stdin_piped_output() -> Self {
        Self {
            stdin: AttachedStdioMode::Null,
            stdout: AttachedStdioMode::Pipe,
            stderr: AttachedStdioMode::Pipe,
        }
    }

    /// For a child that is spoken to over its standard input, such as a stdio protocol server. The
    /// caller takes the parent end with [`AttachedSandboxProcess::take_stdin_file`].
    pub const fn piped_stdin_and_output() -> Self {
        Self {
            stdin: AttachedStdioMode::Pipe,
            ..Self::null_stdin_piped_output()
        }
    }

    pub(crate) fn validate(self, adapter_id: AdapterId) -> Result<(), SandboxAdapterError> {
        if self == Self::null_stdin_piped_output() {
            Ok(())
        } else {
            Err(SandboxAdapterError::SpawnFailed {
                adapter_id,
                reason: "attached execution supports only null stdin and piped stdout/stderr"
                    .to_string(),
            })
        }
    }

    /// The check of an adapter that can also hand over a piped standard input.
    pub(crate) fn validate_stdin_optional(
        self,
        adapter_id: AdapterId,
    ) -> Result<(), SandboxAdapterError> {
        if self == Self::piped_stdin_and_output() {
            Ok(())
        } else {
            self.validate(adapter_id)
        }
    }
}

/// Captured OS object identity. This is not a serialized policy or path grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedObjectIdentity {
    pub(crate) volume_serial_number: u64,
    pub(crate) file_id: [u8; 16],
}

#[derive(Debug, Clone)]
pub(crate) struct AttachedAncestorLease {
    pub(crate) path: PathBuf,
    pub(crate) identity: AttachedObjectIdentity,
    pub(crate) file: Arc<std::fs::File>,
}

#[derive(Debug, Clone)]
pub(crate) struct AttachedObjectLease {
    pub(crate) identity: AttachedObjectIdentity,
    pub(crate) file: Arc<std::fs::File>,
    // File-only read lease excludes data writers for the binding lifetime.
    pub(crate) content_file: Option<Arc<std::fs::File>>,
    pub(crate) ancestors: Vec<AttachedAncestorLease>,
}

/// Immutable baseline handles retained by the configured native adapter Arc.
/// Capture and file reads perform filesystem IO and must occur outside the
/// Preferences gate. No serde or AttachedProcessSpec field carries this authority.
#[derive(Debug, Clone)]
pub struct AttachedBaselineBindings {
    pub(crate) objects: Arc<BTreeMap<PathBuf, AttachedObjectLease>>,
}

impl AttachedBaselineBindings {
    /// Duplicate the captured object handle, never reopen the supplied pathname.
    /// The caller can hash this handle before publishing its configured binding.
    pub fn try_clone_file(&self, path: &std::path::Path)
        -> Result<std::fs::File, SandboxAdapterError>
    {
        #[cfg(target_os = "windows")]
        {
            crate::sandbox::windows_native_jail::adapter::baseline_file(self, path)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = path;
            Err(SandboxAdapterError::AttachedOperationUnsupported {
                operation: "baseline_file requires Windows object identity".into(),
            })
        }
    }
}

/// Exact launch input for a process whose stdio and lifecycle remain attached
/// to the caller. `env` replaces the child environment in full.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedProcessSpec {
    pub executable_path: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    /// Explicit host paths granted to the AppContainer. No ambient host path
    /// access is inferred from environment variables.
    pub binds: Vec<super::types::BindSpec>,
    pub network_mode: AttachedNetworkMode,
    /// Explicit canonical trust decision. Trusted and reviewed workloads may
    /// run at Tier 1; untrusted-agent workloads require a stronger tier.
    pub trust_class: TrustClass,
    /// Canonical capability requirements attached to the launch decision.
    pub required_capabilities: BTreeSet<RequiredCapability>,
    /// Independently requested minimum isolation tier. This is checked before
    /// adapter spawn and carried into the concrete attached invocation.
    pub requested_isolation_tier: IsolationTier,
    /// Original network policy whose effective attached representation is
    /// `network_mode`; adapters must not silently reinterpret it.
    pub requested_net_policy: NetPolicy,
    /// Resource limits enforced by the creation-time Job Object.
    pub resource_limits: super::types::ResourceLimits,
    /// Maximum time allowed for adapter process creation. Zero is invalid.
    pub startup_timeout_ms: u64,
    /// Backend-owned ephemeral roots whose lifetime is transferred to the
    /// attached startup supervisor and, after launch, to the child lifecycle.
    /// They are removed only after ACL rollback and terminal process cleanup.
    #[serde(default)]
    pub ephemeral_cleanup_paths: Vec<PathBuf>,
    /// Execution-policy authority selected for this concrete invocation.
    pub execution_policy_ref: String,
    /// Typed, versioned policy resolution. Production callers that resolve an
    /// execution policy carry it to this final process boundary so the adapter
    /// can reject drift from the pre-side-effect posture decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_execution_policy: Option<super::execution_policy::ResolvedExecutionPolicy>,
    /// Parallel-agent/workspace attribution carried to the adapter boundary.
    pub swarm_id: Option<String>,
    pub worktree_id: Option<String>,
    /// Fenced checkout ownership carried to the concrete process boundary.
    #[serde(default)]
    pub checkout_lease_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub checkout_lease_owner_generation: Option<u64>,
    #[serde(default)]
    pub checkout_lease_canonical_working_dir: Option<String>,
}

/// Owns backend-created ephemeral paths from the first attached-spawn boundary
/// until either startup fails or the returned child reaches terminal cleanup.
/// Taking the paths out of [`AttachedProcessSpec`] prevents any validation or
/// admission return from orphaning caller-owned startup state.
#[derive(Debug, Default)]
pub(crate) struct AttachedEphemeralPathGuard {
    paths: Vec<PathBuf>,
    completed: bool,
}

impl AttachedEphemeralPathGuard {
    pub(crate) fn take_from(spec: &mut AttachedProcessSpec) -> Self {
        Self {
            paths: std::mem::take(&mut spec.ephemeral_cleanup_paths),
            completed: false,
        }
    }

    pub(crate) fn cleanup(&mut self) -> Result<(), String> {
        if self.completed {
            return Ok(());
        }

        let mut errors = Vec::new();
        for path in self.paths.iter().rev() {
            let result = match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_dir() => std::fs::remove_dir_all(path),
                Ok(_) => std::fs::remove_file(path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                errors.push(format!("{}: {error}", path.display()));
            }
        }

        if errors.is_empty() {
            self.completed = true;
            Ok(())
        } else {
            Err(format!(
                "failed to remove {} attached ephemeral path(s): {}",
                errors.len(),
                errors.join(" | ")
            ))
        }
    }

    /// Clean up and wait for the first attempt until `limit`, but at least half a second. A
    /// clean-up that fails or takes longer goes on in the background.
    pub(crate) async fn settle_before(mut self, limit: Instant) {
        if self.paths.is_empty() {
            return;
        }
        let limit = limit.max(Instant::now() + Duration::from_millis(500));
        let cleanup = BackgroundCleanup::start("attached ephemeral paths".to_string(), move || {
            self.cleanup()
        });
        while cleanup.is_open() && Instant::now() < limit {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn return_to(mut self, spec: &mut AttachedProcessSpec) {
        debug_assert!(spec.ephemeral_cleanup_paths.is_empty());
        spec.ephemeral_cleanup_paths = std::mem::take(&mut self.paths);
        self.completed = true;
    }
}

impl Drop for AttachedEphemeralPathGuard {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            tracing::error!(error = %error, "attached ephemeral path cleanup incomplete");
        }
    }
}

/// The pauses and log lines of a step that is repeated until it succeeds: the pauses grow, the
/// first failures are logged, later ones about once a minute.
#[derive(Debug, Default)]
pub(crate) struct RetryPace {
    failures: u32,
    reported: Option<Instant>,
}

impl RetryPace {
    const REPORTED_AT_ONCE: u32 = 3;
    const REPORT_EVERY: Duration = Duration::from_secs(60);
    const LONGEST_PAUSE: Duration = Duration::from_secs(5);

    /// Note a failure at `now`. Returns the pause before the next attempt and whether to log it.
    fn note(&mut self, now: Instant) -> (Duration, bool) {
        self.failures = self.failures.saturating_add(1);
        let pause = Duration::from_millis(25 << (self.failures - 1).min(8)).min(Self::LONGEST_PAUSE);
        let report = self.failures <= Self::REPORTED_AT_ONCE
            || self
                .reported
                .is_none_or(|last| now.saturating_duration_since(last) >= Self::REPORT_EVERY);
        if report {
            self.reported = Some(now);
        }
        (pause, report)
    }

    /// Log the failure when it is due and return the pause before the next attempt.
    pub(crate) fn failed(&mut self, step: &str, error: &dyn std::fmt::Display) -> Duration {
        let (pause, report) = self.note(Instant::now());
        if report {
            tracing::error!(
                step, %error, failures = self.failures,
                "sandbox step failed; ownership retained, the step is repeated"
            );
        }
        pause
    }
}

type CleanupStep = Box<dyn FnMut() -> Result<(), String> + Send>;

#[derive(Default)]
struct CleanupState {
    failures: u32,
    error: Option<String>,
    done: bool,
    retry_now: bool,
    /// The step when no thread could be started for it; the next wait makes one attempt.
    unstarted: Option<CleanupStep>,
}

#[derive(Default)]
struct CleanupProgress {
    state: Mutex<CleanupState>,
    changed: Condvar,
}

impl CleanupProgress {
    fn lock(&self) -> MutexGuard<'_, CleanupState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note(&self, result: &Result<(), String>) {
        let mut state = self.lock();
        match result {
            Ok(()) => state.done = true,
            Err(error) => {
                state.failures = state.failures.saturating_add(1);
                state.error = Some(error.clone());
            }
        }
        self.changed.notify_all();
    }

    /// Repeat `step` until it succeeds. What it owns is released before the end is reported.
    fn run(&self, subject: &str, mut step: CleanupStep) {
        let mut pace = RetryPace::default();
        loop {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut step))
                .unwrap_or_else(|_| Err("the step panicked".to_string()));
            let Err(error) = &result else {
                drop(step);
                self.note(&result);
                return;
            };
            let pause = pace.failed(subject, error);
            self.note(&result);
            let mut state = self
                .changed
                .wait_timeout_while(self.lock(), pause, |state| !state.retry_now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            state.retry_now = false;
        }
    }
}

/// One owner in the background that repeats a clean-up until it succeeds. The step owns
/// everything it still needs. Dropping this handle does not end the clean-up; the end of the
/// Handshake process does, and then Windows closes the job objects and the next recovery reads
/// the journals.
pub(crate) struct BackgroundCleanup {
    progress: Arc<CleanupProgress>,
    unstarted_thread: bool,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl BackgroundCleanup {
    pub(crate) fn start(
        subject: String,
        step: impl FnMut() -> Result<(), String> + Send + 'static,
    ) -> Self {
        let progress = Arc::new(CleanupProgress::default());
        progress.lock().unstarted = Some(Box::new(step));
        let owner = progress.clone();
        let started = std::thread::Builder::new()
            .name("handshake-jail-cleanup".to_string())
            .spawn(move || {
                let step = owner.lock().unstarted.take();
                if let Some(step) = step {
                    owner.run(&subject, step);
                }
            });
        let unstarted_thread = started.is_err();
        if let Err(error) = started {
            tracing::error!(%error, "no thread for a sandbox clean-up; the next wait attempts it");
        }
        Self { progress, unstarted_thread }
    }

    /// Repeat `step` on the calling thread until it succeeds.
    pub(crate) fn run_here(subject: &str, step: impl FnMut() -> Result<(), String> + Send + 'static) {
        CleanupProgress::default().run(subject, Box::new(step));
    }

    /// No attempt has succeeded or failed yet.
    fn is_open(&self) -> bool {
        let state = self.progress.lock();
        !self.unstarted_thread && !state.done && state.failures == 0
    }

    /// Wait for the end or for the next failure, at most `timeout`. An error leaves the clean-up
    /// with its owner.
    pub(crate) fn wait(&self, timeout: Option<Duration>) -> Result<(), String> {
        let mut state = self.progress.lock();
        if self.unstarted_thread {
            if let Some(mut step) = state.unstarted.take() {
                drop(state);
                let result = step();
                if result.is_err() {
                    self.progress.lock().unstarted = Some(step);
                }
                self.progress.note(&result);
                return result;
            }
        }
        let seen = state.failures;
        if !state.done && seen > 0 {
            state.retry_now = true;
            self.progress.changed.notify_all();
        }
        let limit = timeout.unwrap_or(Duration::MAX);
        let started = Instant::now();
        loop {
            if state.done {
                return Ok(());
            }
            if state.failures != seen {
                return Err(state.error.clone().unwrap_or_default());
            }
            let left = limit.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(match &state.error {
                    Some(error) => format!("clean-up goes on in the background after: {error}"),
                    None => "clean-up goes on in the background".to_string(),
                });
            }
            state = self
                .progress
                .changed
                .wait_timeout(state, left.min(Duration::from_secs(60)))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// Owning live-process contract. Implementations retain the process-tree
/// authority until `wait`, `terminate_tree_and_wait`, or Drop reaps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedSandboxReceipt {
    pub adapter_id: AdapterId,
    pub capabilities: AdapterCapabilities,
    pub sandbox_internal_id: String,
}

#[derive(Debug, Clone, Copy)]
pub struct AttachedTerminationOutcome {
    pub status: ExitStatus,
    /// Sticky acknowledgement of an actual successful tree-termination call.
    pub killed: bool,
}

/// The true end of a start that was still open when its caller got an answer.
pub enum SettledAttachedStart {
    /// The start has returned and created no child.
    NoChild,
    /// A real child was created. Its process tree is proven ended; its handles are still open.
    Ended(Box<dyn AttachedSandboxProcess>),
}

/// Resolves when the background owner of an open start has finished. `None` means that the owner
/// went away without an answer: then the start is never proven ended.
pub type AttachedStartSettlement =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<SettledAttachedStart>> + Send>>;

pub enum OwnedAttachedSpawnError {
    /// No child was created and startup has returned. A clean-up of paths, access lists or the
    /// profile that failed goes on in the background.
    BeforeSpawn(SandboxAdapterError),
    /// A real child was created, including a suspended or already-exited child.
    AfterSpawn {
        process: Box<dyn AttachedSandboxProcess>,
        error: SandboxAdapterError,
    },
    /// Startup has not returned within its limits, so nobody can say whether a child exists.
    /// Never treat this as "no child". A background owner ends a late child and cleans up, also
    /// when `settlement` is dropped.
    Unsettled {
        error: SandboxAdapterError,
        /// The bare name of the step at the limit. Unlike `error` it never holds details of the
        /// start, so other callers may see it.
        step: &'static str,
        settlement: AttachedStartSettlement,
    },
}

pub trait AttachedSandboxProcess: Send {
    fn pid(&self) -> u32;
    fn receipt(&self) -> Option<AttachedSandboxReceipt> { None }
    /// The parent's write end of a piped standard input. `None` when stdin is null, which is the
    /// case for every start without [`AttachedStdioContract::piped_stdin_and_output`]. The caller
    /// owns the end it takes and closes it; an end nobody takes is closed when the tree is ended.
    fn take_stdin_file(&mut self) -> Option<std::fs::File> { None }
    fn take_stdout_file(&mut self) -> Option<std::fs::File> { None }
    fn take_stderr_file(&mut self) -> Option<std::fs::File> { None }
    /// Success acknowledges root reap and an empty owned tree. A clean-up that fails or does not
    /// fit into the timeout goes on in the background.
    /// Errors must retain the same process/tree/cleanup ownership for retry.
    fn terminate_tree_and_wait_with_timeout(
        &mut self, _timeout: std::time::Duration,
    ) -> Result<AttachedTerminationOutcome, SandboxAdapterError> {
        Err(SandboxAdapterError::AttachedOperationUnsupported {
            operation: "terminate_tree_and_wait_with_timeout".to_string(),
        })
    }
    fn take_stdout(&mut self) -> Option<Box<dyn Read + Send>>;
    fn take_stderr(&mut self) -> Option<Box<dyn Read + Send>>;
    fn try_wait(&mut self) -> Result<Option<ExitStatus>, SandboxAdapterError>;
    fn wait(&mut self) -> Result<ExitStatus, SandboxAdapterError>;
    fn terminate_tree_and_wait(&mut self) -> Result<ExitStatus, SandboxAdapterError>;
}

/// Master Spec v02.187 §3.5.4 trust classification for a workload.
///
/// The trust class determines the minimum isolation tier a workload may run
/// under (see [`TrustClass::min_isolation_tier`]). The default is the most
/// conservative class, [`TrustClass::UntrustedAgent`], so that any spec built
/// without an explicit trust decision is treated as hostile until proven
/// otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustClass {
    /// First-party, operator-trusted workloads.
    Trusted,
    /// Workloads that passed human/automated review.
    Reviewed,
    /// Untrusted agent-authored or external workloads (safe default).
    UntrustedAgent,
}

impl Default for TrustClass {
    fn default() -> Self {
        Self::UntrustedAgent
    }
}

impl TrustClass {
    /// Minimum isolation tier this trust class is permitted to run under,
    /// per Master Spec v02.187 §3.5.4.
    pub fn min_isolation_tier(self) -> IsolationTier {
        match self {
            Self::Trusted | Self::Reviewed => IsolationTier::Tier1Container,
            Self::UntrustedAgent => IsolationTier::Tier3Microvm,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuPassthrough {
    None,
    NvidiaCuda,
    VendorAgnostic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThroughputClass {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    pub adapter_id: AdapterId,
    #[serde(default)]
    pub runtime_available: bool,
    pub filesystem_isolation_strength: IsolationStrength,
    pub network_isolation_strength: IsolationStrength,
    pub gpu_passthrough: GpuPassthrough,
    pub stdio_throughput_class: ThroughputClass,
    pub win32_native_fidelity: bool,
    pub cross_machine_portable: bool,
    pub isolation_tier: IsolationTier,
    #[serde(default)]
    pub requires_nested_virt: bool,
    #[serde(default)]
    pub supports_snapshot: bool,
    #[serde(default)]
    pub supports_persistent_exec: bool,
    #[serde(default)]
    pub supports_warm_agent: bool,
    #[serde(default)]
    pub supports_live_token_stream: bool,
}

impl AdapterCapabilities {
    pub fn default_no_op_capabilities() -> Self {
        default_no_op_capabilities()
    }
}

pub fn default_no_op_capabilities() -> AdapterCapabilities {
    AdapterCapabilities {
        adapter_id: AdapterId::new("noop"),
        runtime_available: false,
        filesystem_isolation_strength: IsolationStrength::Weak,
        network_isolation_strength: IsolationStrength::Weak,
        gpu_passthrough: GpuPassthrough::None,
        stdio_throughput_class: ThroughputClass::Low,
        win32_native_fidelity: false,
        cross_machine_portable: false,
        isolation_tier: IsolationTier::Tier1Container,
        requires_nested_virt: false,
        supports_snapshot: false,
        supports_persistent_exec: false,
        supports_warm_agent: false,
        supports_live_token_stream: false,
    }
}

/// Result of reconciling a sandbox identity recorded by a prior Handshake
/// process boot. Unlike [`SandboxAdapter::kill`], restart cleanup must not rely
/// on the current adapter instance's in-memory handle registry and must be safe
/// to repeat after a kill succeeded but the ledger STOP did not commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartCleanupOutcome {
    Terminated,
    AlreadyAbsent,
}

/// Durable identity used by the adapter that originally owned a process when
/// normal attached ownership was lost across a crash or failed reap. The
/// process ledger supplies the immutable launch evidence; the selected
/// adapter remains the only authority allowed to inspect or terminate it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedProcessIdentity {
    pub process_uuid: uuid::Uuid,
    pub handle: ProcessHandle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_creation_time_100ns: Option<u64>,
}

/// A VM start that the caller records before it happens. After a crash a later backend
/// finds exactly this VM through it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedStart {
    pub handle: ProcessHandle,
    /// Where the adapter works. The handle names its VM in this place alone.
    pub place: String,
}

fn planned_start_unsupported(adapter_id: AdapterId) -> SandboxAdapterError {
    SandboxAdapterError::AdapterUnavailable {
        adapter_id,
        reason: "adapter does not start under a planned handle".to_string(),
    }
}

#[async_trait]
pub trait SandboxAdapter: Send + Sync {
    async fn spawn(&self, spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError>;

    /// Names the persistent VM of the next [`SandboxAdapter::spawn_planned`], or of the next
    /// [`SandboxAdapter::restore_planned`] of `snapshot`. Starts nothing. `None`: this
    /// adapter chooses its handles only during the start.
    fn plan_start(&self, snapshot: Option<&SnapshotRef>) -> Option<PlannedStart> {
        let _ = snapshot;
        None
    }

    /// [`SandboxAdapter::spawn`] under exactly the planned handle.
    async fn spawn_planned(
        &self,
        spec: ProcessSpec,
        planned: Option<&ProcessHandle>,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        match planned {
            None => self.spawn(spec).await,
            Some(_) => Err(planned_start_unsupported(self.capabilities().adapter_id)),
        }
    }

    /// Ends what a start under this planned handle left behind, and nothing else. The caller
    /// makes sure that no such start still runs, that its VM was never bound, and that the
    /// adapter works in the place of the plan. Refuses a VM whose recorded owner is alive or
    /// unknown, and never removes a snapshot. What a removal that was cut off left is removed.
    async fn reclaim_planned(&self, planned: &ProcessHandle) -> Result<(), SandboxAdapterError> {
        let _ = planned;
        Err(planned_start_unsupported(self.capabilities().adapter_id))
    }

    /// For a start whose handle nobody recorded: succeeds only when a complete search finds no
    /// VM of an ended or unknown owner any more. It may end the VMs that
    /// [`SandboxAdapter::cleanup_after_restart`] ends, no others. The error names what is left.
    async fn prove_no_unowned_vm(&self) -> Result<(), SandboxAdapterError> {
        Err(SandboxAdapterError::AdapterUnavailable {
            adapter_id: self.capabilities().adapter_id,
            reason: "adapter cannot search for a VM without its handle".to_string(),
        })
    }

    /// Spawn a live process whose stdout, stderr, tree-termination authority,
    /// and reap obligation are returned as one owning object. Adapters that do
    /// not implement attached execution fail closed by default.
    async fn spawn_attached(
        &self,
        mut spec: AttachedProcessSpec,
    ) -> Result<Box<dyn AttachedSandboxProcess>, SandboxAdapterError> {
        let _ephemeral_cleanup = AttachedEphemeralPathGuard::take_from(&mut spec);
        Err(SandboxAdapterError::SpawnFailed {
            adapter_id: self.capabilities().adapter_id,
            reason: "sandbox adapter does not expose attached live-process ownership".to_string(),
        })
    }

    async fn spawn_attached_with_stdio(
        &self,
        mut spec: AttachedProcessSpec,
        stdio: AttachedStdioContract,
    ) -> Result<Box<dyn AttachedSandboxProcess>, SandboxAdapterError> {
        let ephemeral_cleanup = AttachedEphemeralPathGuard::take_from(&mut spec);
        stdio.validate(self.capabilities().adapter_id)?;
        ephemeral_cleanup.return_to(&mut spec);
        self.spawn_attached(spec).await
    }

    /// Returns at the latest a few seconds after `deadline`. A start that is still open then
    /// passes to a background owner, see [`OwnedAttachedSpawnError::Unsettled`]; the same happens
    /// when the caller drops this future.
    async fn spawn_attached_owned_with_stdio(
        &self,
        mut spec: AttachedProcessSpec,
        _stdio: AttachedStdioContract,
        _cancel: crate::model_runtime::CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<Box<dyn AttachedSandboxProcess>, OwnedAttachedSpawnError> {
        AttachedEphemeralPathGuard::take_from(&mut spec).settle_before(deadline).await;
        Err(OwnedAttachedSpawnError::BeforeSpawn(SandboxAdapterError::SpawnFailed {
            adapter_id: self.capabilities().adapter_id,
            reason: "sandbox adapter does not implement owning attached startup".into(),
        }))
    }

    /// Proves that the adapter can enforce an attached child's network
    /// contract. Detached-process policy support is not sufficient evidence.
    fn validate_attached_network_mode(
        &self,
        mode: AttachedNetworkMode,
    ) -> Result<(), SandboxAdapterError> {
        Err(SandboxAdapterError::SpawnFailed {
            adapter_id: self.capabilities().adapter_id,
            reason: format!(
                "sandbox adapter cannot enforce attached network mode {:?}",
                mode
            ),
        })
    }

    async fn exec(
        &self,
        handle: &ProcessHandle,
        cmd: Command,
    ) -> Result<ExecResult, SandboxAdapterError>;

    async fn fs_bind(
        &self,
        handle: &ProcessHandle,
        host_path: PathBuf,
        guest_path: PathBuf,
        mode: BindMode,
    ) -> Result<(), SandboxAdapterError>;

    async fn net_policy(
        &self,
        handle: &ProcessHandle,
        policy: NetPolicy,
    ) -> Result<(), SandboxAdapterError>;

    async fn kill(&self, handle: &ProcessHandle, signal: Signal)
        -> Result<(), SandboxAdapterError>;

    /// Reclaim a crash-detached process through its owning adapter. Container
    /// and VM adapters can reconstruct their durable handle and use their
    /// normal kill path; host-attached adapters override this to verify exact
    /// OS generation and executable identity before termination.
    async fn reclaim_detached(
        &self,
        identity: &DetachedProcessIdentity,
        signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        self.kill(&identity.handle, signal).await
    }

    /// Reconcile a handle persisted by a previous backend boot.
    ///
    /// The default fails closed because ordinary `kill` implementations may
    /// authorize handles through process-local maps. Production adapters that
    /// can prove restart-safe cleanup override this method with an idempotent
    /// external-identity or containment-backed implementation.
    async fn cleanup_after_restart(
        &self,
        handle: &ProcessHandle,
    ) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
        Err(SandboxAdapterError::AdapterUnavailable {
            adapter_id: handle.adapter_id.clone(),
            reason: "adapter has no restart-safe cleanup implementation".to_string(),
        })
    }

    async fn status(&self, handle: &ProcessHandle) -> Result<ProcessStatus, SandboxAdapterError>;

    /// Query the owning adapter's authoritative state for a crash-detached
    /// process. This mirrors [`SandboxAdapter::reclaim_detached`] and defaults
    /// to the adapter's normal durable-handle status path.
    async fn detached_status(
        &self,
        identity: &DetachedProcessIdentity,
    ) -> Result<ProcessStatus, SandboxAdapterError> {
        self.status(&identity.handle).await
    }

    async fn exit_code(&self, handle: &ProcessHandle) -> Result<Option<i32>, SandboxAdapterError>;

    /// Why the host rights that an ended process had are not withdrawn yet; `None` when nothing
    /// is open. `status` and `exit_code` report the end without waiting for this.
    async fn open_rights_withdrawal(
        &self,
        handle: &ProcessHandle,
    ) -> Result<Option<String>, SandboxAdapterError> {
        let _ = handle;
        Ok(None)
    }

    /// Capture the full live state of a running sandbox into a restorable
    /// snapshot (Master Spec v02.187 §3.5.7 #7 — the validate-then-promote
    /// flow). Adapters that cannot pause-and-checkpoint a live instance — every
    /// adapter except the hardware-virtualized microVM tier today — keep the
    /// default, which returns a typed
    /// [`SandboxAdapterError::SnapshotUnsupported`]. Only adapters whose
    /// [`AdapterCapabilities::supports_snapshot`] is `true` override this.
    async fn snapshot(&self, handle: &ProcessHandle) -> Result<SnapshotRef, SandboxAdapterError> {
        let _ = handle;
        Err(SandboxAdapterError::SnapshotUnsupported {
            adapter_id: self.capabilities().adapter_id,
        })
    }

    /// Restore a previously captured snapshot into a fresh sandbox instance that
    /// resumes from the captured live state (no reboot). Mirrors [`snapshot`];
    /// the default returns [`SandboxAdapterError::SnapshotUnsupported`].
    ///
    /// [`snapshot`]: SandboxAdapter::snapshot
    async fn restore(&self, snapshot: &SnapshotRef) -> Result<ProcessHandle, SandboxAdapterError> {
        let _ = snapshot;
        Err(SandboxAdapterError::SnapshotUnsupported {
            adapter_id: self.capabilities().adapter_id,
        })
    }

    /// [`SandboxAdapter::restore`] under exactly the planned handle.
    async fn restore_planned(
        &self,
        snapshot: &SnapshotRef,
        planned: Option<&ProcessHandle>,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        match planned {
            None => self.restore(snapshot).await,
            Some(_) => Err(planned_start_unsupported(self.capabilities().adapter_id)),
        }
    }

    /// Delete a previously captured snapshot. Adapters that persist snapshots
    /// outside the process lifetime override this so callers can clean up a
    /// successful capture if a later promotion/ledger step fails.
    async fn delete_snapshot(&self, snapshot: &SnapshotRef) -> Result<(), SandboxAdapterError> {
        let _ = snapshot;
        Err(SandboxAdapterError::SnapshotUnsupported {
            adapter_id: self.capabilities().adapter_id,
        })
    }

    /// Copy a file/directory from the host into the running sandbox at
    /// `guest_path` (Master Spec v02.187 §3.5.7 #4 — first-class filesystem
    /// namespace; callers must never shell out to `cp`/`cat` themselves).
    /// Adapters with a live, host-reachable guest filesystem (e.g. a persistent
    /// container) override this; the default is a typed
    /// [`SandboxAdapterError::CopyUnsupported`] for adapters whose isolation
    /// model has no live per-file channel (use `fs_bind` there instead).
    async fn copy_in(
        &self,
        handle: &ProcessHandle,
        host_path: PathBuf,
        guest_path: PathBuf,
    ) -> Result<(), SandboxAdapterError> {
        let _ = (handle, host_path, guest_path);
        Err(SandboxAdapterError::CopyUnsupported {
            adapter_id: self.capabilities().adapter_id,
        })
    }

    /// Copy a file/directory out of the running sandbox at `guest_path` to the
    /// host `host_path` (§3.5.7 #4). Mirrors [`copy_in`]; the default returns
    /// [`SandboxAdapterError::CopyUnsupported`].
    ///
    /// [`copy_in`]: SandboxAdapter::copy_in
    async fn copy_out(
        &self,
        handle: &ProcessHandle,
        guest_path: PathBuf,
        host_path: PathBuf,
    ) -> Result<(), SandboxAdapterError> {
        let _ = (handle, guest_path, host_path);
        Err(SandboxAdapterError::CopyUnsupported {
            adapter_id: self.capabilities().adapter_id,
        })
    }

    /// Return a live warm-agent transport for an already spawned/restored
    /// persistent VM handle. The default is fail-closed: generic sandbox command
    /// execution is not enough to claim warm model streaming.
    async fn warm_agent_transport(
        &self,
        handle: &ProcessHandle,
    ) -> Result<Arc<dyn WarmAgentTransport>, SandboxAdapterError> {
        let _ = handle;
        Err(SandboxAdapterError::SpawnFailed {
            adapter_id: self.capabilities().adapter_id,
            reason: "sandbox adapter does not expose a resident warm-model guest agent transport"
                .to_string(),
        })
    }

    fn capabilities(&self) -> AdapterCapabilities;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_owning(ephemeral_root: PathBuf) -> AttachedProcessSpec {
        AttachedProcessSpec {
            executable_path: PathBuf::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            binds: Vec::new(),
            network_mode: AttachedNetworkMode::DenyAll,
            trust_class: TrustClass::Reviewed,
            required_capabilities: BTreeSet::new(),
            requested_isolation_tier: IsolationTier::Tier1Container,
            requested_net_policy: NetPolicy::DenyAll,
            resource_limits: crate::sandbox::ResourceLimits::default(),
            startup_timeout_ms: 1_000,
            ephemeral_cleanup_paths: vec![ephemeral_root],
            execution_policy_ref: "execution-policy://test/default-attached-cleanup".to_string(),
            resolved_execution_policy: None,
            swarm_id: None,
            worktree_id: None,
            checkout_lease_id: None,
            checkout_lease_owner_generation: None,
            checkout_lease_canonical_working_dir: None,
        }
    }

    #[test]
    fn retry_pauses_grow_and_later_failures_are_reported_about_once_a_minute() {
        let start = Instant::now();
        let mut pace = RetryPace::default();
        let mut pauses = Vec::new();
        let reported = (0..180u64)
            .filter(|second| {
                let (pause, report) = pace.note(start + Duration::from_secs(*second));
                pauses.push(pause);
                report
            })
            .collect::<Vec<_>>();
        assert_eq!(reported, [0, 1, 2, 62, 122]);
        assert!(pauses.windows(2).all(|pair| pair[0] <= pair[1]), "{pauses:?}");
        assert_eq!(pauses[0], Duration::from_millis(25));
        assert_eq!(pauses[179], Duration::from_secs(5));
    }

    #[test]
    fn background_cleanup_reports_failures_and_goes_on_until_it_succeeds() {
        let blocked = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let owned = Arc::new(());
        let released = Arc::downgrade(&owned);
        let step_blocked = blocked.clone();
        let cleanup = BackgroundCleanup::start("test clean-up".to_string(), move || {
            let _owned = &owned;
            if step_blocked.load(std::sync::atomic::Ordering::Acquire) {
                return Err("still blocked".to_string());
            }
            Ok(())
        });
        let limit = Some(Duration::from_secs(20));
        for _ in 0..3 {
            let error = cleanup.wait(limit).expect_err("the step fails");
            assert!(error.contains("still blocked"), "{error}");
        }
        let error = cleanup.wait(Some(Duration::ZERO)).expect_err("no time to wait");
        assert!(error.contains("goes on in the background"), "{error}");
        assert!(released.upgrade().is_some(), "the owner keeps what it needs");

        blocked.store(false, std::sync::atomic::Ordering::Release);
        let end = Instant::now() + Duration::from_secs(20);
        while cleanup.wait(limit).is_err() {
            assert!(Instant::now() < end, "the clean-up ends");
        }
        assert!(released.upgrade().is_none(), "everything is released before the end is reported");
    }

    /// This adapter keeps the trait's default attached methods. No process is started.
    #[tokio::test]
    async fn default_attached_methods_reclaim_ephemeral_path_on_unsupported_spawn() {
        let adapter = crate::sandbox::WindowsNativeJailAdapter::unavailable_for_current_host();
        let directory = tempfile::tempdir().expect("create test directory");
        let owned_root = |name: &str| {
            let root = directory.path().join(name);
            std::fs::create_dir(&root).expect("create owned root");
            std::fs::write(root.join("owned.txt"), b"owned").expect("populate owned root");
            root
        };

        let root = owned_root("direct");
        assert!(adapter.spawn_attached(spec_owning(root.clone())).await.is_err());
        assert!(!root.exists(), "an unsupported spawn must remove the owned root");

        let root = owned_root("valid-stdio");
        assert!(adapter
            .spawn_attached_with_stdio(
                spec_owning(root.clone()),
                AttachedStdioContract::null_stdin_piped_output(),
            )
            .await
            .is_err());
        assert!(!root.exists(), "valid stdio before an unsupported spawn must remove the owned root");

        let root = owned_root("refused-stdio");
        assert!(adapter
            .spawn_attached_with_stdio(
                spec_owning(root.clone()),
                AttachedStdioContract {
                    stdin: AttachedStdioMode::Pipe,
                    ..AttachedStdioContract::null_stdin_piped_output()
                },
            )
            .await
            .is_err());
        assert!(!root.exists(), "a refused stdio contract must remove the owned root");
    }
}
