use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io::Read,
    path::PathBuf,
    process::ExitStatus,
    sync::atomic::{AtomicU8, Ordering},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use async_trait::async_trait;

#[cfg(target_os = "windows")]
use super::{
    acl_transaction::{
        acl_grant_stage_detail, default_acl_recovery_stage_name, ensure_default_acl_recovery,
        AclGrantTarget, AclGrantTargetKind, AclLockWait, AppContainerAclTransaction,
    },
    job_object_wrap::{WindowsNativeJobGuard, WindowsNativeJobLimits},
    restricted_appcontainer::{
        launch_restricted_appcontainer_into, StartupCancellation, WindowsNativeLaunchOptions,
        WindowsNativeLaunchedIo,
    },
};
#[cfg(target_os = "windows")]
use crate::sandbox::adapter::{
    AttachedStartSettlement, BackgroundCleanup, OwnedAttachedSpawnError, RetryPace,
    SettledAttachedStart,
};
use super::{
    windows_native_jail_runtime_capabilities, windows_native_jail_target_capabilities,
    windows_native_jail_unavailable_capabilities,
};
use crate::sandbox::{
    AdapterCapabilities, AdapterId, AttachedEphemeralPathGuard, AttachedNetworkMode,
    AttachedProcessSpec, AttachedSandboxProcess, AttachedStdioMode, BindMode, BindSpec, Command,
    ExecResult, NetPolicy, ProcessHandle, ProcessSpec, ProcessStatus, ResourceLimits, RestartCleanupOutcome,
    SandboxAdapter, SandboxAdapterError, Signal, WINDOWS_NATIVE_JAIL_ADAPTER_ID,
    WINDOWS_NATIVE_JAIL_BACKEND_APPROVED,
};

#[cfg(target_os = "windows")]
pub(crate) fn capture_baseline_bindings(paths: &[PathBuf])
    -> Result<crate::sandbox::adapter::AttachedBaselineBindings, SandboxAdapterError>
{
    super::acl_transaction::capture_baseline_bindings(paths)
        .map_err(|reason| attached_spawn_failed(
            &AdapterId::new(crate::sandbox::HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID), reason))
}

#[cfg(target_os = "windows")]
pub(crate) fn baseline_file(
    bindings: &crate::sandbox::adapter::AttachedBaselineBindings, path: &std::path::Path,
) -> Result<std::fs::File, SandboxAdapterError> {
    super::acl_transaction::baseline_file(bindings, path)
        .map_err(|reason| attached_spawn_failed(
            &AdapterId::new(crate::sandbox::HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID), reason))
}

#[cfg(target_os = "windows")]
static ATTACHED_STARTUP: StartupGate = StartupGate::new();
#[cfg(target_os = "windows")]
const ATTACHED_TERMINATION_REAP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a start may take longer than its limit when its process was already resumed.
#[cfg(target_os = "windows")]
const POST_RESUME_CLEANUP_TIMEOUT: Duration = Duration::from_secs(7);
/// How long a stop waits for the end of the process tree.
#[cfg(target_os = "windows")]
const DETACHED_KILL_TIMEOUT: Duration = Duration::from_secs(5);
/// A detached start has no limit of its own. The changes of all folders wait for each other.
#[cfg(target_os = "windows")]
const DETACHED_START_LOCK_WAIT: AclLockWait = AclLockWait::Reported {
    limit: Duration::from_secs(600),
    report: report_detached_lock_wait,
};
const FILE_GENERIC_EXECUTE_MASK: u32 = 1_179_808;

const BACKEND_NOT_APPROVED_REASON: &str = concat!(
    "WindowsNativeJailAdapter unavailable: this build was not produced on a Windows host with the ",
    "`win-native-integration` cargo feature. MT-045 approved rappct 0.13.3 as the AppContainer ",
    "substrate and MT-046 composes the Restricted Token + Job Object bridge on top, but neither is ",
    "active in the current build. Rebuild on Windows with `--features win-native-integration` to ",
    "enable the runtime backend."
);

#[cfg(target_os = "windows")]
static APP_CONTAINER_PROFILE_API_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone)]
pub struct WindowsNativeJailAdapter {
    backend: WindowsNativeJailBackend,
}

#[derive(Debug, Clone)]
enum WindowsNativeJailBackend {
    Unavailable {
        reason: String,
    },
    #[cfg(target_os = "windows")]
    Native {
        lpac_supported: bool,
        processes: Arc<Mutex<BTreeMap<String, WindowsNativeProcess>>>,
    },
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone)]
struct WindowsNativeProcess {
    exit_code: Arc<Mutex<Option<i32>>>,
    killed_by: Arc<Mutex<Option<Signal>>>,
    job_guard: Arc<Mutex<Option<WindowsNativeJobGuard>>>,
    /// Why the file rights of the ended process are not withdrawn yet.
    open_withdrawal: Arc<Mutex<Option<String>>>,
}

#[cfg(target_os = "windows")]
impl WindowsNativeProcess {
    /// Whether no process of the tree runs any more.
    fn tree_ended(&self) -> Result<bool, SandboxAdapterError> {
        let guard = self
            .job_guard
            .lock()
            .map_err(|_| spawn_failed("WindowsNativeJailAdapter job guard poisoned"))?;
        match guard.as_ref() {
            Some(job) => job.active_processes().map(|count| count == 0).map_err(spawn_failed),
            // The waiter gives the job up only after it has proven the end.
            None if self.exit_code()?.is_some() => Ok(true),
            None => Err(spawn_failed(
                "detached process lost shared Job Object before terminal acknowledgement",
            )),
        }
    }

    /// Start the end of a tree that still runs.
    fn request_end(&self, signal: Signal) -> Result<(), SandboxAdapterError> {
        let guard = self
            .job_guard
            .lock()
            .map_err(|_| spawn_failed("WindowsNativeJailAdapter job guard poisoned"))?;
        if let Some(job) = guard.as_ref() {
            job.terminate(1).map_err(spawn_failed)?;
            *self
                .killed_by
                .lock()
                .map_err(|_| spawn_failed("WindowsNativeJailAdapter killed state poisoned"))? =
                Some(signal);
        }
        Ok(())
    }

    /// The exit code once the process tree ended. It does not wait for the withdrawal of rights.
    fn exit_code(&self) -> Result<Option<i32>, SandboxAdapterError> {
        self.exit_code
            .lock()
            .map(|code| *code)
            .map_err(|_| spawn_failed("WindowsNativeJailAdapter exit state poisoned"))
    }
}

impl WindowsNativeJailAdapter {
    pub fn unavailable_for_current_host() -> Self {
        Self::unavailable(BACKEND_NOT_APPROVED_REASON)
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            backend: WindowsNativeJailBackend::Unavailable {
                reason: reason.into(),
            },
        }
    }

    /// Planned MT-046 capability contract for a future approved backend.
    ///
    /// Runtime selection must use `SandboxAdapter::capabilities()` instead.
    pub fn target_capability_contract() -> AdapterCapabilities {
        windows_native_jail_target_capabilities()
    }

    pub fn unavailable_runtime_capabilities() -> AdapterCapabilities {
        windows_native_jail_unavailable_capabilities()
    }

    pub async fn try_new() -> Result<Self, SandboxAdapterError> {
        if !WINDOWS_NATIVE_JAIL_BACKEND_APPROVED {
            return Err(unavailable_error(BACKEND_NOT_APPROVED_REASON));
        }

        #[cfg(target_os = "windows")]
        {
            ensure_default_acl_recovery(AclLockWait::CLEANUP).map_err(|error| {
                unavailable_error(format!(
                    "AppContainer ACL recovery failed before native jail initialization: {error}"
                ))
            })?;
            probe_rappct_appcontainer()?;

            Ok(Self {
                backend: WindowsNativeJailBackend::Native {
                    lpac_supported: rappct::supports_lpac().is_ok(),
                    processes: Arc::new(Mutex::new(BTreeMap::new())),
                },
            })
        }

        #[cfg(not(target_os = "windows"))]
        {
            Err(unavailable_error(
                "WindowsNativeJailAdapter requires a Windows host",
            ))
        }
    }

    fn ensure_handle(&self, handle: &ProcessHandle) -> Result<(), SandboxAdapterError> {
        if handle.adapter_id != AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID) {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    fn backend_unavailable(&self) -> SandboxAdapterError {
        match &self.backend {
            WindowsNativeJailBackend::Unavailable { reason } => unavailable_error(reason),
            #[cfg(target_os = "windows")]
            WindowsNativeJailBackend::Native { .. } => unavailable_error(
                "WindowsNativeJailAdapter backend unexpectedly unavailable after initialization",
            ),
        }
    }

    #[cfg(target_os = "windows")]
    fn runtime_state(
        &self,
    ) -> Result<(bool, Arc<Mutex<BTreeMap<String, WindowsNativeProcess>>>), SandboxAdapterError>
    {
        match &self.backend {
            WindowsNativeJailBackend::Native {
                lpac_supported,
                processes,
            } => Ok((*lpac_supported, processes.clone())),
            WindowsNativeJailBackend::Unavailable { reason } => Err(unavailable_error(reason)),
        }
    }

    #[cfg(target_os = "windows")]
    fn process_for_handle(
        &self,
        handle: &ProcessHandle,
    ) -> Result<WindowsNativeProcess, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let (_, processes) = self.runtime_state()?;
        let process = processes
            .lock()
            .map_err(|_| spawn_failed("WindowsNativeJailAdapter process table poisoned"))?
            .get(&handle.sandbox_internal_id)
            .cloned()
            .ok_or(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            })?;
        Ok(process)
    }
}

#[cfg(target_os = "windows")]
fn ensure_appcontainer_profile(
    name: &str,
    display: &str,
    description: Option<&str>,
) -> Result<rappct::AppContainerProfile, String> {
    let _guard = APP_CONTAINER_PROFILE_API_LOCK
        .lock()
        .map_err(|_| "AppContainer profile API lock poisoned".to_string())?;
    rappct::AppContainerProfile::ensure(name, display, description)
        .map_err(|error| error.to_string())
}

#[cfg(target_os = "windows")]
fn delete_appcontainer_profile(profile: rappct::AppContainerProfile) -> Result<(), String> {
    let _guard = APP_CONTAINER_PROFILE_API_LOCK
        .lock()
        .map_err(|_| "AppContainer profile API lock poisoned".to_string())?;
    profile.delete().map_err(|error| error.to_string())
}

#[cfg(target_os = "windows")]
fn probe_rappct_appcontainer() -> Result<(), SandboxAdapterError> {
    let mut last_error = None;
    for attempt in 1..=3 {
        let probe_name = format!(
            "handshake.mt046.probe.{}.{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        );
        match ensure_appcontainer_profile(&probe_name, &probe_name, Some("Handshake MT-046 probe"))
        {
            Ok(profile) => {
                let _ = delete_appcontainer_profile(profile);
                return Ok(());
            }
            Err(error) => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(25 * attempt));
            }
        }
    }

    Err(unavailable_error(format!(
        "rappct AppContainer probe failed for MT-046 backend after retries: {}",
        last_error.unwrap_or_else(|| "unknown AppContainer profile error".to_string())
    )))
}

#[async_trait]
impl SandboxAdapter for WindowsNativeJailAdapter {
    async fn spawn(&self, spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError> {
        if spec.cmd.is_empty() {
            return Err(spawn_failed(
                "WindowsNativeJailAdapter requires ProcessSpec.cmd; empty command refused",
            ));
        }
        validate_supported_resource_limits(&spec.resource_limits)?;

        #[cfg(target_os = "windows")]
        {
            let (lpac_supported, processes) = self.runtime_state()?;
            // The start can wait for minutes for another change of access lists. It gets its own
            // thread, so that neither a runtime thread nor the end of the runtime waits for it.
            let (answer, started) = tokio::sync::oneshot::channel();
            thread::Builder::new()
                .name("handshake-jail-start".to_string())
                .spawn(move || {
                    let started = spawn_windows_native_process(spec, lpac_supported, processes.clone())
                        .map(|handle| UnclaimedProcess::new(handle, processes));
                    // Without a receiver the process is dropped here and ended.
                    drop(answer.send(started));
                })
                .map_err(|error| spawn_failed(format!("start detached start thread: {error}")))?;
            started
                .await
                .map_err(|_| spawn_failed("detached start thread ended without an answer"))?
                .map(UnclaimedProcess::claim)
        }

        #[cfg(not(target_os = "windows"))]
        {
            let _ = spec;
            Err(self.backend_unavailable())
        }
    }

    async fn exec(
        &self,
        handle: &ProcessHandle,
        _cmd: Command,
    ) -> Result<ExecResult, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        Err(spawn_failed(
            "WindowsNativeJailAdapter does not support exec; declare cmd in ProcessSpec",
        ))
    }

    async fn fs_bind(
        &self,
        handle: &ProcessHandle,
        _host_path: PathBuf,
        _guest_path: PathBuf,
        _mode: BindMode,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        Err(spawn_failed(
            "WindowsNativeJailAdapter post-spawn fs_bind unsupported; declare binds in ProcessSpec.binds",
        ))
    }

    async fn net_policy(
        &self,
        handle: &ProcessHandle,
        _policy: NetPolicy,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        Err(SandboxAdapterError::NetPolicyApplyFailed {
            adapter_id: AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
            reason: "WindowsNativeJailAdapter post-spawn net_policy unsupported; declare policy before spawn".to_string(),
        })
    }

    async fn kill(
        &self,
        handle: &ProcessHandle,
        signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        #[cfg(target_os = "windows")]
        {
            let process = self.process_for_handle(handle)?;
            process.request_end(signal)?;
            // TerminateJobObject only starts the end. The caller writes the ledger STOP after this
            // answer, so it is given only for a proven end.
            wait_until_ended(DETACHED_KILL_TIMEOUT, || process.tree_ended()).await
        }

        #[cfg(not(target_os = "windows"))]
        {
            self.ensure_handle(handle)?;
            Err(self.backend_unavailable())
        }
    }

    async fn cleanup_after_restart(
        &self,
        handle: &ProcessHandle,
    ) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        if !handle.sandbox_internal_id.starts_with("handshake.mt046.") {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        // Native-jail children are assigned to Job Objects configured with
        // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE (see `job_limits`). This handle is
        // from a prior backend boot, so Windows has closed the prior boot's last
        // job handle and terminated its child. No ephemeral process table is
        // consulted after restart.
        Ok(RestartCleanupOutcome::AlreadyAbsent)
    }

    async fn status(&self, handle: &ProcessHandle) -> Result<ProcessStatus, SandboxAdapterError> {
        #[cfg(target_os = "windows")]
        {
            let process = self.process_for_handle(handle)?;
            let exit_code = process.exit_code()?;
            let killed_by = *process
                .killed_by
                .lock()
                .map_err(|_| spawn_failed("WindowsNativeJailAdapter killed state poisoned"))?;
            Ok(match (exit_code, killed_by) {
                (Some(_), Some(signal)) => ProcessStatus::Killed { by_signal: signal },
                (Some(code), None) => ProcessStatus::Exited { code },
                (None, _) => ProcessStatus::Running,
            })
        }

        #[cfg(not(target_os = "windows"))]
        {
            self.ensure_handle(handle)?;
            Err(self.backend_unavailable())
        }
    }

    async fn exit_code(&self, handle: &ProcessHandle) -> Result<Option<i32>, SandboxAdapterError> {
        #[cfg(target_os = "windows")]
        {
            let process = self.process_for_handle(handle)?;
            process.exit_code()
        }

        #[cfg(not(target_os = "windows"))]
        {
            self.ensure_handle(handle)?;
            Err(self.backend_unavailable())
        }
    }

    async fn open_rights_withdrawal(
        &self,
        handle: &ProcessHandle,
    ) -> Result<Option<String>, SandboxAdapterError> {
        #[cfg(target_os = "windows")]
        {
            let process = self.process_for_handle(handle)?;
            let open = process.open_withdrawal.lock().unwrap_or_else(PoisonError::into_inner);
            Ok(open.clone())
        }

        #[cfg(not(target_os = "windows"))]
        {
            self.ensure_handle(handle)?;
            Err(self.backend_unavailable())
        }
    }

    fn capabilities(&self) -> AdapterCapabilities {
        match &self.backend {
            WindowsNativeJailBackend::Unavailable { .. } => {
                Self::unavailable_runtime_capabilities()
            }
            #[cfg(target_os = "windows")]
            WindowsNativeJailBackend::Native { .. } => windows_native_jail_runtime_capabilities(),
        }
    }
}

#[cfg(target_os = "windows")]
fn spawn_windows_native_process(
    spec: ProcessSpec,
    lpac_supported: bool,
    processes: Arc<Mutex<BTreeMap<String, WindowsNativeProcess>>>,
) -> Result<ProcessHandle, SandboxAdapterError> {
    spawn_windows_native_process_with(
        spec,
        lpac_supported,
        processes,
        |name, targets| AppContainerAclTransaction::begin(name, targets, DETACHED_START_LOCK_WAIT),
    )
}

/// A started process that its caller does not know yet. It is ended when the caller has gone.
#[cfg(target_os = "windows")]
struct UnclaimedProcess {
    handle: Option<ProcessHandle>,
    processes: Arc<Mutex<BTreeMap<String, WindowsNativeProcess>>>,
}

#[cfg(target_os = "windows")]
impl UnclaimedProcess {
    fn new(
        handle: ProcessHandle,
        processes: Arc<Mutex<BTreeMap<String, WindowsNativeProcess>>>,
    ) -> Self {
        Self { handle: Some(handle), processes }
    }

    fn claim(mut self) -> ProcessHandle {
        self.handle.take().expect("a started process is claimed once")
    }
}

#[cfg(target_os = "windows")]
impl Drop for UnclaimedProcess {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else { return };
        let process = self
            .processes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle.sandbox_internal_id)
            .cloned();
        if let Some(Err(error)) = process.map(|process| process.request_end(Signal::Kill)) {
            tracing::error!(%error, "a detached process without a caller was not ended");
        }
    }
}

#[cfg(target_os = "windows")]
async fn wait_until_ended(
    limit: Duration,
    ended: impl Fn() -> Result<bool, SandboxAdapterError>,
) -> Result<(), SandboxAdapterError> {
    let started = Instant::now();
    while !ended()? {
        if started.elapsed() >= limit {
            return Err(spawn_failed(format!(
                "the end of the detached process tree is not proven within {limit:?} after its termination"
            )));
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn report_detached_lock_wait(waited: Duration) {
    tracing::warn!(
        waited_seconds = waited.as_secs(),
        "a detached sandbox start waits for another Handshake change of access lists"
    );
}

/// `begin_acl_transaction` recovers interrupted runs and opens the journal of this start.
#[cfg(target_os = "windows")]
fn spawn_windows_native_process_with(
    spec: ProcessSpec,
    lpac_supported: bool,
    processes: Arc<Mutex<BTreeMap<String, WindowsNativeProcess>>>,
    begin_acl_transaction: impl FnOnce(
        String,
        Vec<AclGrantTarget>,
    ) -> Result<AppContainerAclTransaction, String>,
) -> Result<ProcessHandle, SandboxAdapterError> {
    reject_unsupported_network_policy(&spec.net_policy)?;
    validate_bind_hosts(&spec.binds)?;

    let internal_id = format!("handshake.mt046.{}", uuid::Uuid::now_v7().simple());
    let mut acl_transaction =
        begin_acl_transaction(internal_id.clone(), acl_grant_targets(&spec.binds, None)?)
            .map_err(|error| {
                spawn_failed(format!("prepare AppContainer ACL transaction: {error}"))
            })?;
    let mut created = None;
    let launched = launch_detached_child(&mut acl_transaction, &spec, lpac_supported, &mut created);
    let remains = JailRemains {
        child: created,
        admission: None,
        acl_transaction: Some(acl_transaction),
        ephemeral_cleanup: AttachedEphemeralPathGuard::default(),
    };
    if let Err(error) = launched {
        let cleanup = remains.settle_in_background("failed detached start");
        return Err(match cleanup.wait(Some(ATTACHED_TERMINATION_REAP_TIMEOUT)) {
            Ok(()) => error,
            Err(cleanup_error) => spawn_failed(format!(
                "{error}; the file rights are not withdrawn and the recovery journal is \
                 kept: {cleanup_error}"
            )),
        });
    }

    let mut owner = DetachedJailOwner::new(remains);
    let child = owner.child_mut().map_err(spawn_failed)?;
    let pid = child.pid;
    drop(child.stdin.take());
    drain_pipe(child.stdout.take());
    drain_pipe(child.stderr.take());
    let job_guard = owner.job_guard.clone();

    let exit_code = Arc::new(Mutex::new(None));
    let killed_by = Arc::new(Mutex::new(None));
    let open_withdrawal = Arc::new(Mutex::new(None));
    let process = WindowsNativeProcess {
        exit_code: exit_code.clone(),
        killed_by: killed_by.clone(),
        job_guard: job_guard.clone(),
        open_withdrawal: open_withdrawal.clone(),
    };

    {
        // On either error the owner ends the process tree before it withdraws the rights.
        let mut table = processes
            .lock()
            .map_err(|_| spawn_failed("WindowsNativeJailAdapter process table poisoned"))?;
        spawn_waiter(owner, exit_code.clone(), open_withdrawal).map_err(|error| {
            spawn_failed(format!("start detached process waiter thread: {error}"))
        })?;
        table.insert(internal_id.clone(), process);
    }
    spawn_timeout_guard(
        spec.resource_limits.timeout_ms,
        exit_code,
        killed_by,
        job_guard,
    );

    Ok(ProcessHandle::new(
        AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
        Some(pid),
        internal_id,
    ))
}

#[cfg(target_os = "windows")]
fn launch_detached_child(
    acl_transaction: &mut AppContainerAclTransaction,
    spec: &ProcessSpec,
    lpac_supported: bool,
    created: &mut Option<WindowsNativeLaunchedIo>,
) -> Result<(), SandboxAdapterError> {
    acl_transaction
        .create_profile(
            "Handshake Windows Native Jail",
            Some("Handshake MT-046 WindowsNativeJailAdapter"),
        )
        .map_err(|error| {
            spawn_failed(format!(
                "rappct AppContainer profile creation failed: {error}"
            ))
        })?;
    acl_transaction
        .grant_all()
        .map_err(|error| spawn_failed(format!("AppContainer ACL transaction failed: {error}")))?;

    let mut builder = rappct::SecurityCapabilitiesBuilder::new(
        &acl_transaction.profile().map_err(spawn_failed)?.sid,
    );
    if lpac_supported {
        builder = builder.with_lpac_defaults().lpac(true);
    }
    match spec.net_policy {
        NetPolicy::DenyAll => {}
        NetPolicy::LoopbackOnly | NetPolicy::Allowlist(_) | NetPolicy::HostInherited => {
            unreachable!("unsupported network policy rejected before capability build")
        }
    }
    let security = builder.build().map_err(|error| {
        spawn_failed(format!("rappct security capability build failed: {error}"))
    })?;

    let exe = resolve_executable(spec)?;
    let args = spec.cmd.iter().skip(1).cloned().collect::<Vec<_>>();
    launch_restricted_appcontainer_into(
        &security,
        WindowsNativeLaunchOptions {
            exe,
            args,
            cwd: launch_cwd(spec),
            env: launch_env(&spec.env),
            job_limits: job_limits(&spec.resource_limits),
            startup_timeout: Some(Duration::from_secs(10)),
            startup_cancellation: None,
        },
        created,
    )
    .map_err(|error| {
        spawn_failed(format!(
            "Windows native AppContainer + Restricted Token launch failed: {error}"
        ))
    })
}

#[cfg(target_os = "windows")]
fn reject_unsupported_network_policy(policy: &NetPolicy) -> Result<(), SandboxAdapterError> {
    match policy {
        NetPolicy::DenyAll => Ok(()),
        NetPolicy::LoopbackOnly => Err(SandboxAdapterError::NetPolicyApplyFailed {
            adapter_id: AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
            reason: "Windows native AppContainer launch cannot honor LoopbackOnly without loopback exemption support; use DenyAll for MT-046".to_string(),
        }),
        NetPolicy::Allowlist(_) => Err(SandboxAdapterError::NetPolicyApplyFailed {
            adapter_id: AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
            reason: "Windows native AppContainer launch cannot enforce host allowlists without broad internetClient capability; use DenyAll for MT-046".to_string(),
        }),
        NetPolicy::HostInherited => Err(SandboxAdapterError::NetPolicyApplyFailed {
            adapter_id: AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
            reason: "Windows native AppContainer cannot enforce the attached HostInherited contract".to_string(),
        }),
    }
}

/// What remains of a jail until its process tree is proven ended and its rights, profile and
/// ephemeral paths are gone. Dropping it closes the job handle, and Windows then ends every
/// process in the job.
#[cfg(target_os = "windows")]
struct JailRemains {
    child: Option<WindowsNativeLaunchedIo>,
    /// The admission of the start, held until its process has ended or belongs to the caller.
    admission: Option<StartupAdmission>,
    acl_transaction: Option<AppContainerAclTransaction>,
    ephemeral_cleanup: AttachedEphemeralPathGuard,
}

#[cfg(target_os = "windows")]
impl JailRemains {
    /// Returns whether processes still ran.
    fn terminate_tree(&self) -> Result<bool, String> {
        let Some(child) = self.child.as_ref() else { return Ok(false) };
        let job = child
            .job_guard
            .as_ref()
            .ok_or_else(|| "terminate: creation-time Job Object missing".to_string())?;
        if job.active_processes().map_err(|reason| format!("tree observation: {reason}"))? == 0 {
            return Ok(false);
        }
        job.terminate(1).map_err(|reason| format!("TerminateJobObject: {reason}"))?;
        Ok(true)
    }

    /// One attempt after the process tree has ended; one failure does not keep back the rest. The
    /// handles of the process stay open until everything is done.
    fn clean_up(&mut self, lock_wait: AclLockWait) -> Result<(), String> {
        let mut failures = Vec::new();
        if let Some(transaction) = self.acl_transaction.as_mut() {
            transaction.set_lock_wait(lock_wait);
            if let Err(reason) = transaction.cleanup() {
                failures.push(format!("AppContainer ACL cleanup: {reason}"));
            }
        }
        if let Err(reason) = self.ephemeral_cleanup.cleanup() {
            failures.push(format!("ephemeral data-root cleanup: {reason}"));
        }
        if !failures.is_empty() {
            return Err(failures.join("; "));
        }
        self.acl_transaction.take();
        self.child.take();
        Ok(())
    }

    /// One owner ends the process tree and cleans up until both succeed. A clean-up that keeps
    /// failing does not hold the admission.
    fn settle_in_background(mut self, subject: &str) -> BackgroundCleanup {
        BackgroundCleanup::start(subject.to_string(), move || {
            self.terminate_tree()?;
            if let Some(child) = self.child.as_mut() {
                child.wait_borrowed(Some(ATTACHED_TERMINATION_REAP_TIMEOUT))?;
            }
            self.admission.take();
            self.clean_up(AclLockWait::CLEANUP)
        })
    }
}

#[cfg(target_os = "windows")]
struct WindowsAttachedProcess {
    adapter_id: AdapterId,
    pid: u32,
    /// Missing once everything is cleaned up or belongs to an owner in the background.
    remains: Option<JailRemains>,
    observed_exit: Option<ExitStatus>,
    receipt: crate::sandbox::adapter::AttachedSandboxReceipt,
    confirmed_killed: bool,
}

#[cfg(target_os = "windows")]
impl WindowsAttachedProcess {
    fn error(&self, operation: &str, reason: impl ToString) -> SandboxAdapterError {
        self.failure(format!("{operation}: {}", reason.to_string()))
    }

    fn failure(&self, reason: String) -> SandboxAdapterError {
        attached_spawn_failed(&self.adapter_id, format!("attached process {reason}"))
    }

    fn child(&mut self) -> Option<&mut WindowsNativeLaunchedIo> {
        self.remains.as_mut().and_then(|remains| remains.child.as_mut())
    }

    fn terminate_tree(&mut self) -> Result<(), SandboxAdapterError> {
        if let Some(remains) = self.remains.as_ref() {
            let killed = remains.terminate_tree().map_err(|reason| self.failure(reason))?;
            self.confirmed_killed |= killed;
        }
        Ok(())
    }

    /// Wait until the whole process tree has ended. No clean-up is made.
    fn wait_tree(&mut self, timeout: Option<Duration>) -> Result<ExitStatus, SandboxAdapterError> {
        let Some(child) = self.child() else {
            return self.observed_exit.ok_or_else(|| self.error("wait", "no reaped child"));
        };
        let status = child
            .wait_borrowed(timeout)
            .map(windows_exit_status)
            .map_err(|reason| self.error("wait", reason))?;
        self.observed_exit = Some(status);
        self.release_admission();
        Ok(status)
    }

    fn end_tree(&mut self, timeout: Duration) -> Result<ExitStatus, SandboxAdapterError> {
        self.terminate_tree()?;
        self.wait_tree(Some(timeout))
    }

    fn release_admission(&mut self) {
        if let Some(remains) = self.remains.as_mut() {
            remains.admission.take();
        }
    }

    /// One attempt within `timeout`. When it fails, an owner in the background goes on. The end of
    /// the process is proven by then, so the caller still gets its exit status.
    fn clean_up_or_hand_over(&mut self, timeout: Option<Duration>) {
        let Some(mut remains) = self.remains.take() else { return };
        let lock_wait = timeout.map_or(AclLockWait::CLEANUP, AclLockWait::Limit);
        if let Err(error) = remains.clean_up(lock_wait) {
            tracing::error!(
                %error, pid = self.pid,
                "attached process has ended; its clean-up goes on in the background"
            );
            drop(remains.settle_in_background("attached process"));
        }
    }
}

#[cfg(target_os = "windows")]
impl AttachedSandboxProcess for WindowsAttachedProcess {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn receipt(&self) -> Option<crate::sandbox::adapter::AttachedSandboxReceipt> {
        Some(self.receipt.clone())
    }

    fn take_stdin_file(&mut self) -> Option<std::fs::File> {
        self.child().and_then(|child| child.stdin.take())
    }

    fn take_stdout_file(&mut self) -> Option<std::fs::File> {
        self.child().and_then(|child| child.stdout.take())
    }

    fn take_stderr_file(&mut self) -> Option<std::fs::File> {
        self.child().and_then(|child| child.stderr.take())
    }

    fn terminate_tree_and_wait_with_timeout(
        &mut self, timeout: Duration,
    ) -> Result<crate::sandbox::adapter::AttachedTerminationOutcome, SandboxAdapterError> {
        let started = Instant::now();
        drop(self.take_stdin_file());
        self.terminate_tree()?;
        let status = self.wait_with_timeout(Some(timeout.saturating_sub(started.elapsed())))?;
        Ok(crate::sandbox::adapter::AttachedTerminationOutcome {
            status, killed: self.confirmed_killed,
        })
    }

    fn take_stdout(&mut self) -> Option<Box<dyn Read + Send>> {
        self.take_stdout_file().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>)
    }

    fn take_stderr(&mut self) -> Option<Box<dyn Read + Send>> {
        self.take_stderr_file().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>)
    }

    fn try_wait(&mut self) -> Result<Option<ExitStatus>, SandboxAdapterError> {
        if let Some(status) = self.observed_exit {
            return Ok(Some(status));
        }
        let Some(child) = self.child() else {
            return Err(self.failure("already reaped before try_wait".to_string()));
        };
        let code = child.try_wait().map_err(|reason| self.error("try_wait", reason))?;
        self.observed_exit = code.map(windows_exit_status);
        Ok(self.observed_exit)
    }

    fn wait(&mut self) -> Result<ExitStatus, SandboxAdapterError> {
        self.wait_with_timeout(None)
    }

    fn terminate_tree_and_wait(&mut self) -> Result<ExitStatus, SandboxAdapterError> {
        self.terminate_tree_and_wait_with_timeout(ATTACHED_TERMINATION_REAP_TIMEOUT)
            .map(|outcome| outcome.status)
    }
}

#[cfg(target_os = "windows")]
impl WindowsAttachedProcess {
    fn wait_with_timeout(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<ExitStatus, SandboxAdapterError> {
        let started = Instant::now();
        let status = self.wait_tree(timeout)?;
        self.clean_up_or_hand_over(timeout.map(|limit| limit.saturating_sub(started.elapsed())));
        Ok(status)
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsAttachedProcess {
    /// Waits only for the first attempt; the owner in the background goes on.
    fn drop(&mut self) {
        if let Some(remains) = self.remains.take() {
            let _ = remains
                .settle_in_background("dropped attached process")
                .wait(Some(ATTACHED_TERMINATION_REAP_TIMEOUT));
        }
    }
}

#[cfg(target_os = "windows")]
fn windows_exit_status(code: u32) -> ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    ExitStatus::from_raw(code)
}

/// Admits one attached start at a time and knows the step of the open one.
#[cfg(target_os = "windows")]
struct StartupGate {
    permits: tokio::sync::Semaphore,
    open: Mutex<Option<(Arc<AtomicU8>, Instant)>>,
}

#[cfg(target_os = "windows")]
impl StartupGate {
    const fn new() -> Self {
        Self { permits: tokio::sync::Semaphore::const_new(1), open: Mutex::new(None) }
    }

    fn open(&self) -> std::sync::MutexGuard<'_, Option<(Arc<AtomicU8>, Instant)>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn admit(
        &'static self,
        permit: tokio::sync::SemaphorePermit<'static>,
        stage: &Arc<AtomicU8>,
    ) -> StartupAdmission {
        *self.open() = Some((stage.clone(), Instant::now()));
        StartupAdmission { gate: self, _permit: permit }
    }

    /// Tells a start that waited in vain about the open one. That one may belong to somebody
    /// else, so its details go only to the log.
    fn describe_open(&self) -> String {
        self.open().as_ref().map_or_else(String::new, |(stage, since)| {
            let stage = stage.load(Ordering::Acquire);
            let open_for_s = since.elapsed().as_secs();
            tracing::warn!(
                target: "handshake_core::sandbox",
                step = %attached_startup_stage_text(stage),
                open_for_s,
                "a start waited in vain for an earlier start"
            );
            format!(
                "; an earlier start is open for {open_for_s} s, step: {}",
                attached_startup_stage_name(stage)
            )
        })
    }
}

#[cfg(target_os = "windows")]
struct StartupAdmission {
    gate: &'static StartupGate,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

#[cfg(target_os = "windows")]
impl Drop for StartupAdmission {
    fn drop(&mut self) {
        // The permit is released after this.
        self.gate.open().take();
    }
}

/// Handshake-native attached execution on Windows. This is not a host-native
/// `Command` path: it composes rappct AppContainer capabilities, a restricted
/// primary token, and creation-time Job Object assignment before resuming the
/// child. The async boundary is deadline-bounded; if Win32 creation outlives
/// the deadline, the start worker ends and reaps any late child in the background.
#[cfg(target_os = "windows")]
pub(crate) async fn spawn_handshake_native_attached(
    adapter_id: AdapterId, spec: AttachedProcessSpec, stdin: AttachedStdioMode,
    adapter_capabilities: AdapterCapabilities, ephemeral_cleanup: AttachedEphemeralPathGuard,
    baseline_bindings: Option<crate::sandbox::adapter::AttachedBaselineBindings>,
) -> Result<Box<dyn AttachedSandboxProcess>, SandboxAdapterError> {
    let startup_timeout = Duration::from_millis(spec.startup_timeout_ms);
    let deadline = Instant::now().checked_add(startup_timeout).unwrap_or_else(Instant::now);
    spawn_handshake_native_attached_owned(
        adapter_id, spec, stdin, adapter_capabilities, ephemeral_cleanup,
        crate::model_runtime::CancellationToken::new(), deadline, baseline_bindings,
    )
    .await
    // This status-only interface has no place for a child or an open start: dropping either one
    // leaves it to its owner in the background.
    .map_err(|error| match error {
        OwnedAttachedSpawnError::BeforeSpawn(error)
        | OwnedAttachedSpawnError::AfterSpawn { error, .. }
        | OwnedAttachedSpawnError::Unsettled { error, .. } => error,
    })
}

/// What a start has created so far.
#[cfg(target_os = "windows")]
struct AttachedStartupOwnership {
    child: Option<WindowsNativeLaunchedIo>,
    acl_transaction: Option<AppContainerAclTransaction>,
    internal_id: Option<String>,
    baseline_bindings: Option<crate::sandbox::adapter::AttachedBaselineBindings>,
}

/// Everything that can be refused before an ACL, profile, pipe, Job Object or process effect.
#[cfg(target_os = "windows")]
fn check_attached_request(
    adapter_id: &AdapterId, spec: AttachedProcessSpec,
    adapter_capabilities: &AdapterCapabilities, has_baseline: bool,
) -> Result<AuthorizedAttachedProcessSpec, SandboxAdapterError> {
    let refuse = |reason: &str| Err(attached_spawn_failed(adapter_id, reason));
    let authorized = authorize_attached_process_creation(adapter_id, spec, adapter_capabilities)?;
    let spec = &authorized.0;
    if !has_baseline && spec.resolved_execution_policy.as_ref().is_some_and(|policy|
        policy.requested_ref == crate::sandbox::LOCAL_REQUESTED_EXECUTION_POLICY_REF)
    {
        return refuse("local model requires captured adapter baseline handles");
    }
    // Validate native String representation and the exact environment.
    if spec.executable_path.to_str().is_none_or(|path| path.contains('\0'))
        || spec.cwd.as_ref().is_some_and(|cwd| cwd.to_str().is_none_or(|path| path.contains('\0')))
        || spec.args.iter().any(|arg| arg.contains('\0'))
        || spec.binds.iter().any(|bind| bind.host_path.to_str().is_none_or(|path| path.contains('\0')))
    {
        return refuse("unsupported native path or argument encoding");
    }
    exact_attached_env(adapter_id, &spec.env)?;
    if spec.startup_timeout_ms == 0 {
        return refuse("attached startup_timeout_ms must be greater than zero");
    }
    Ok(authorized)
}

/// The caller's limit counts from the start of the request, so it covers every wait.
#[cfg(target_os = "windows")]
pub(crate) async fn spawn_handshake_native_attached_owned(
    adapter_id: AdapterId, spec: AttachedProcessSpec, stdin: AttachedStdioMode,
    adapter_capabilities: AdapterCapabilities, ephemeral_cleanup: AttachedEphemeralPathGuard,
    cancel: crate::model_runtime::CancellationToken, deadline: Instant,
    baseline_bindings: Option<crate::sandbox::adapter::AttachedBaselineBindings>,
) -> Result<Box<dyn AttachedSandboxProcess>, OwnedAttachedSpawnError> {
    let entered = Instant::now();
    let limit = entered
        .checked_add(Duration::from_millis(spec.startup_timeout_ms))
        .map_or(deadline, |own_limit| own_limit.min(deadline));
    let has_baseline = baseline_bindings.is_some();
    let authorized = match check_attached_request(&adapter_id, spec, &adapter_capabilities, has_baseline) {
        Ok(authorized) => authorized,
        Err(error) => {
            ephemeral_cleanup.settle_before(limit).await;
            return Err(OwnedAttachedSpawnError::BeforeSpawn(error));
        }
    };
    let worker_id = adapter_id.clone();
    let request = AttachedStartRequest {
        adapter_id, adapter_capabilities, ephemeral_cleanup, baseline_bindings, cancel, entered, limit,
        post_resume_patience: POST_RESUME_CLEANUP_TIMEOUT,
    };
    run_attached_start(&ATTACHED_STARTUP, request, move |stage, cancellation, ownership| {
        spawn_windows_attached_process(worker_id, authorized, stdin, stage, cancellation, ownership)
    })
    .await
}

#[cfg(target_os = "windows")]
struct AttachedStartRequest {
    adapter_id: AdapterId,
    adapter_capabilities: AdapterCapabilities,
    ephemeral_cleanup: AttachedEphemeralPathGuard,
    baseline_bindings: Option<crate::sandbox::adapter::AttachedBaselineBindings>,
    cancel: crate::model_runtime::CancellationToken,
    entered: Instant,
    limit: Instant,
    post_resume_patience: Duration,
}

/// The end of a start. A process without an error runs and belongs to the receiver; a process
/// with an error has ended; without a process no child was created.
#[cfg(target_os = "windows")]
struct AttachedStartAnswer {
    process: Option<WindowsAttachedProcess>,
    error: Option<SandboxAdapterError>,
}

/// Runs `start` on its own thread, so neither the caller nor its runtime has to wait for it. That
/// thread owns everything until it answers: it ends a late child and cleans up, also when nobody
/// waits any more.
#[cfg(target_os = "windows")]
async fn run_attached_start(
    gate: &'static StartupGate,
    request: AttachedStartRequest,
    start: impl FnOnce(
            &AtomicU8,
            Arc<StartupCancellation>,
            &mut AttachedStartupOwnership,
        ) -> Result<(), SandboxAdapterError>
        + Send
        + 'static,
) -> Result<Box<dyn AttachedSandboxProcess>, OwnedAttachedSpawnError> {
    let AttachedStartRequest {
        adapter_id, adapter_capabilities, ephemeral_cleanup, baseline_bindings, cancel, entered,
        limit, post_resume_patience,
    } = request;
    let limit_ms = limit.saturating_duration_since(entered).as_millis();
    let limit_reached = || tokio::time::sleep_until(tokio::time::Instant::from_std(limit));
    let reject = |reason: String| attached_spawn_failed(&adapter_id, reason);

    let permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(
            "attached process startup was cancelled before its Handshake-native startup admission"
                .to_string(),
        ),
        _ = limit_reached() => Err(format!(
            "attached process startup exceeded its {limit_ms} ms deadline while waiting for \
             bounded Handshake-native startup admission{}",
            gate.describe_open()
        )),
        permit = gate.permits.acquire() => permit
            .map_err(|_| "Handshake-native attached startup admission is closed".to_string()),
    };
    let permit = match permit {
        Ok(permit) => permit,
        Err(reason) => {
            ephemeral_cleanup.settle_before(limit).await;
            return Err(OwnedAttachedSpawnError::BeforeSpawn(reject(reason)));
        }
    };

    let stage = Arc::new(AtomicU8::new(ATTACHED_STARTUP_STAGE_VALIDATION));
    let cancellation = Arc::new(StartupCancellation::with_deadline(limit));
    let (answer, mut answered) = tokio::sync::oneshot::channel();
    let worker = AttachedStartWorker {
        adapter_id: adapter_id.clone(),
        adapter_capabilities,
        ephemeral_cleanup,
        admission: gate.admit(permit, &stage),
        stage: stage.clone(),
        cancellation: cancellation.clone(),
    };
    let ownership = AttachedStartupOwnership {
        child: None, acl_transaction: None, internal_id: None, baseline_bindings,
    };
    if let Err(error) = thread::Builder::new()
        .name("handshake-jail-start".to_string())
        .spawn(move || worker.run(ownership, start, answer))
    {
        return Err(OwnedAttachedSpawnError::BeforeSpawn(reject(format!(
            "native startup worker was not started: {error}"
        ))));
    }

    let mut cancelled = false;
    let mut received = loop {
        tokio::select! {
            biased;
            received = &mut answered => break Some(received),
            _ = cancel.cancelled(), if !cancelled => {
                cancelled = true;
                cancellation.cancel_before_resume();
            }
            _ = limit_reached() => break None,
        }
    };
    let late = received.is_none();
    if late {
        cancellation.cancel_before_resume();
        if cancellation.resume_claimed() {
            // The process was resumed: give the worker a bounded time to end and reap it.
            received = tokio::time::timeout(post_resume_patience, &mut answered).await.ok();
        }
    }
    let exceeded = late || Instant::now() >= limit;
    let stage = stage.load(Ordering::Acquire);
    let step = attached_startup_stage_text(stage);
    match received {
        Some(Ok(AttachedStartAnswer { process: Some(mut process), error: None }))
            if !late && !cancelled =>
        {
            process.release_admission();
            Ok(Box::new(process))
        }
        Some(Ok(AttachedStartAnswer { process: Some(process), error })) => {
            let ended = error.is_some();
            let error = error.unwrap_or_else(|| {
                reject("startup completed after cancellation or original deadline".to_string())
            });
            let error = if exceeded && ended {
                reject(format!(
                    "attached process creation exceeded startup deadline of {limit_ms} ms; late \
                     child was deterministically terminated and reaped: {error}"
                ))
            } else {
                error
            };
            Err(OwnedAttachedSpawnError::AfterSpawn { process: Box::new(process), error })
        }
        Some(Ok(AttachedStartAnswer { process: None, error })) => {
            let error = error
                .unwrap_or_else(|| reject("native startup returned no child".to_string()));
            Err(OwnedAttachedSpawnError::BeforeSpawn(if exceeded {
                reject(format!(
                    "attached process creation exceeded startup deadline of {limit_ms} ms during \
                     {step}: {error}"
                ))
            } else {
                error
            }))
        }
        received => {
            let (reason, settlement): (String, AttachedStartSettlement) = match received {
                Some(_) => (
                    format!("attached process creation worker went away during {step}"),
                    Box::pin(std::future::ready(None::<SettledAttachedStart>)),
                ),
                None if cancellation.resume_claimed() => (
                    format!(
                        "attached process creation exceeded startup deadline of {limit_ms} ms \
                         after resume and deterministic cleanup did not complete within {} ms",
                        post_resume_patience.as_millis()
                    ),
                    Box::pin(settle_attached_start(answered)),
                ),
                None => (
                    format!(
                        "attached process creation exceeded startup deadline of {limit_ms} ms \
                         during {step}"
                    ),
                    Box::pin(settle_attached_start(answered)),
                ),
            };
            Err(OwnedAttachedSpawnError::Unsettled {
                error: reject(format!(
                    "{reason}; the start is not proven ended and is being ended in the background"
                )),
                step: attached_startup_stage_name(stage),
                settlement,
            })
        }
    }
}

/// When nobody waits any more, the process comes back and its drop ends it.
#[cfg(target_os = "windows")]
fn send_attached_answer(
    answer: tokio::sync::oneshot::Sender<AttachedStartAnswer>,
    end: AttachedStartAnswer,
) {
    if let Err(AttachedStartAnswer { process, error }) = answer.send(end) {
        let error = error.map_or_else(|| "none".to_string(), |error| error.to_string());
        tracing::warn!(%error, child = process.is_some(), "nobody waits for this attached start any more");
    }
}

/// The true end of an open start. A process that still runs is ended first.
#[cfg(target_os = "windows")]
async fn settle_attached_start(
    answered: tokio::sync::oneshot::Receiver<AttachedStartAnswer>,
) -> Option<SettledAttachedStart> {
    let AttachedStartAnswer { process, error } = answered.await.ok()?;
    let error = error.map_or_else(|| "none, it completed too late".to_string(), |error| error.to_string());
    tracing::warn!(%error, child = process.is_some(), "an open attached start has settled");
    let Some(mut process) = process else { return Some(SettledAttachedStart::NoChild) };
    let mut pace = RetryPace::default();
    while let Err(error) = process.end_tree(Duration::from_millis(100)) {
        let pause = pace.failed("end of a late attached child", &error);
        tokio::time::sleep(pause).await;
    }
    Some(SettledAttachedStart::Ended(Box::new(process)))
}

#[cfg(target_os = "windows")]
struct AttachedStartWorker {
    adapter_id: AdapterId,
    adapter_capabilities: AdapterCapabilities,
    ephemeral_cleanup: AttachedEphemeralPathGuard,
    admission: StartupAdmission,
    stage: Arc<AtomicU8>,
    cancellation: Arc<StartupCancellation>,
}

#[cfg(target_os = "windows")]
impl AttachedStartWorker {
    fn run(
        self,
        mut ownership: AttachedStartupOwnership,
        start: impl FnOnce(
            &AtomicU8,
            Arc<StartupCancellation>,
            &mut AttachedStartupOwnership,
        ) -> Result<(), SandboxAdapterError>,
        answer: tokio::sync::oneshot::Sender<AttachedStartAnswer>,
    ) {
        let Self { adapter_id, adapter_capabilities, ephemeral_cleanup, admission, stage, cancellation } =
            self;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            start(stage.as_ref(), cancellation.clone(), &mut ownership)
        }))
        .unwrap_or_else(|_| Err(attached_spawn_failed(&adapter_id, "native startup worker panicked")));
        let AttachedStartupOwnership { child, acl_transaction, internal_id, .. } = ownership;
        let pid = child.as_ref().map(|child| child.pid);
        let mut remains =
            JailRemains { child, admission: Some(admission), acl_transaction, ephemeral_cleanup };

        let Some(pid) = pid else {
            // Nothing runs, so the next start may begin although this clean-up can keep failing.
            remains.admission.take();
            let error = result.err().unwrap_or_else(|| {
                attached_spawn_failed(&adapter_id, "native startup returned no child")
            });
            let first_attempt = remains.clean_up(AclLockWait::Startup(cancellation));
            send_attached_answer(answer, AttachedStartAnswer { process: None, error: Some(error) });
            if first_attempt.is_err() {
                BackgroundCleanup::run_here("failed attached start", move || {
                    remains.clean_up(AclLockWait::CLEANUP)
                });
            }
            return;
        };

        let mut process = WindowsAttachedProcess {
            receipt: crate::sandbox::adapter::AttachedSandboxReceipt {
                adapter_id: adapter_id.clone(),
                capabilities: adapter_capabilities,
                sandbox_internal_id: internal_id.unwrap_or_default(),
            },
            adapter_id,
            pid,
            remains: Some(remains),
            observed_exit: None,
            confirmed_killed: false,
        };
        let error = result.err().or_else(|| {
            cancellation.is_cancelled().then(|| {
                process.failure("startup completed after cancellation or original deadline".to_string())
            })
        });
        if error.is_some() {
            stage.store(ATTACHED_STARTUP_STAGE_ENDING, Ordering::Release);
            let mut pace = RetryPace::default();
            while let Err(error) = process.end_tree(ATTACHED_TERMINATION_REAP_TIMEOUT) {
                thread::sleep(pace.failed("end of a late attached child", &error));
            }
        }
        send_attached_answer(answer, AttachedStartAnswer { process: Some(process), error });
    }
}

#[cfg(target_os = "windows")]
#[derive(Debug)]
struct AuthorizedAttachedProcessSpec(AttachedProcessSpec);

#[cfg(target_os = "windows")]
fn authorize_attached_process_creation(
    adapter_id: &AdapterId,
    spec: AttachedProcessSpec,
    adapter_capabilities: &AdapterCapabilities,
) -> Result<AuthorizedAttachedProcessSpec, SandboxAdapterError> {
    let policy = spec.resolved_execution_policy.as_ref().ok_or_else(|| {
        attached_spawn_failed(
            adapter_id,
            "attached process creation requires typed resolved_execution_policy authority",
        )
    })?;
    let request = crate::sandbox::ExecutionPolicyRequest {
            requested_ref: policy.requested_ref.clone(),
            trust_class: policy.trust_class,
            isolation_tier: policy.isolation_tier,
            required_capabilities: policy.required_capabilities.clone(),
            requested_net_policy: policy.requested_net_policy.clone(),
            effective_attached_network_mode: policy.effective_attached_network_mode,
            resource_limits: policy.resource_limits.clone(),
            startup_timeout_ms: policy.startup_timeout_ms,
        };
    let canonical = match policy.requested_ref.as_str() {
        crate::sandbox::LOCAL_REQUESTED_EXECUTION_POLICY_REF =>
            crate::sandbox::ResolvedExecutionPolicy::resolve_local(request, adapter_capabilities),
        crate::sandbox::CLI_BRIDGE_REQUESTED_EXECUTION_POLICY_REF =>
            crate::sandbox::ResolvedExecutionPolicy::resolve_official_cli(request),
        crate::sandbox::MCP_SERVER_REQUESTED_EXECUTION_POLICY_REF =>
            crate::sandbox::ResolvedExecutionPolicy::resolve_mcp_server(request),
        _ => Err(crate::sandbox::ExecutionPolicyError::UnknownReference(policy.requested_ref.clone())),
    }.map_err(|error| {
        attached_spawn_failed(
            adapter_id,
            format!("attached execution-policy boundary rejected launch: {error}"),
        )
    })?;
    if canonical != *policy {
        return Err(attached_spawn_failed(
            adapter_id,
            "attached execution-policy boundary rejected noncanonical typed authority",
        ));
    }
    policy
        .validate_attached_spec(&spec)
        .and_then(|_| policy.validate_adapter_capabilities(adapter_capabilities))
        .map_err(|error| {
            attached_spawn_failed(
                adapter_id,
                format!("attached execution-policy boundary rejected launch: {error}"),
            )
        })?;
    Ok(AuthorizedAttachedProcessSpec(spec))
}

#[cfg(target_os = "windows")]
const ATTACHED_STARTUP_STAGE_VALIDATION: u8 = 0;
#[cfg(target_os = "windows")]
const ATTACHED_STARTUP_STAGE_ACL_RECOVERY: u8 = 1;
#[cfg(target_os = "windows")]
const ATTACHED_STARTUP_STAGE_ACL_PREPARE: u8 = 3;
#[cfg(target_os = "windows")]
const ATTACHED_STARTUP_STAGE_PROFILE_CREATE: u8 = 4;
#[cfg(target_os = "windows")]
const ATTACHED_STARTUP_STAGE_ACL_GRANTS: u8 = 5;
#[cfg(target_os = "windows")]
const ATTACHED_STARTUP_STAGE_SECURITY_CAPABILITIES: u8 = 6;
#[cfg(target_os = "windows")]
const ATTACHED_STARTUP_STAGE_ENVIRONMENT: u8 = 7;
#[cfg(target_os = "windows")]
const ATTACHED_STARTUP_STAGE_PROCESS_LAUNCH: u8 = 8;
#[cfg(target_os = "windows")]
const ATTACHED_STARTUP_STAGE_ENDING: u8 = 9;

#[cfg(target_os = "windows")]
fn attached_startup_stage_name(stage: u8) -> &'static str {
    match stage {
        ATTACHED_STARTUP_STAGE_ACL_RECOVERY => "ACL recovery",
        ATTACHED_STARTUP_STAGE_ACL_PREPARE => "ACL transaction preparation",
        ATTACHED_STARTUP_STAGE_PROFILE_CREATE => "AppContainer profile creation",
        ATTACHED_STARTUP_STAGE_ACL_GRANTS => "ACL grant application",
        ATTACHED_STARTUP_STAGE_SECURITY_CAPABILITIES => "security capability construction",
        ATTACHED_STARTUP_STAGE_ENVIRONMENT => "environment construction",
        ATTACHED_STARTUP_STAGE_PROCESS_LAUNCH => "restricted AppContainer process launch",
        ATTACHED_STARTUP_STAGE_ENDING => "the ending of a late child",
        _ => "request validation",
    }
}

/// The step with its details: the part of the recovery, or the ACL operation and its path.
#[cfg(target_os = "windows")]
fn attached_startup_stage_text(stage: u8) -> String {
    let name = attached_startup_stage_name(stage);
    match stage {
        ATTACHED_STARTUP_STAGE_ACL_RECOVERY => {
            format!("{name} ({})", default_acl_recovery_stage_name())
        }
        ATTACHED_STARTUP_STAGE_ACL_GRANTS => format!("{name} ({})", acl_grant_stage_detail()),
        _ => name.to_string(),
    }
}

#[cfg(target_os = "windows")]
fn ensure_attached_startup_active(
    adapter_id: &AdapterId,
    cancellation: &StartupCancellation,
    boundary: &str,
) -> Result<(), SandboxAdapterError> {
    if cancellation.is_cancelled() {
        Err(attached_spawn_failed(
            adapter_id,
            format!("attached startup cancelled at {boundary}"),
        ))
    } else {
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn spawn_windows_attached_process(
    adapter_id: AdapterId,
    authorized_spec: AuthorizedAttachedProcessSpec,
    stdin: AttachedStdioMode,
    startup_stage: &AtomicU8,
    cancellation: Arc<StartupCancellation>,
    ownership: &mut AttachedStartupOwnership,
) -> Result<(), SandboxAdapterError> {
    let spec = authorized_spec.0;
    if spec.executable_path.as_os_str().is_empty() || !spec.executable_path.is_absolute() {
        return Err(attached_spawn_failed(
            &adapter_id,
            "attached executable path must be non-empty and absolute",
        ));
    }
    if !spec.executable_path.is_file() {
        return Err(attached_spawn_failed(
            &adapter_id,
            format!(
                "attached executable does not exist: {}",
                spec.executable_path.display()
            ),
        ));
    }
    if spec.execution_policy_ref.trim().is_empty() {
        return Err(attached_spawn_failed(
            &adapter_id,
            "attached execution_policy_ref must be non-empty",
        ));
    }
    if spec.requested_isolation_tier != crate::sandbox::IsolationTier::Tier1Container {
        return Err(attached_spawn_failed(
            &adapter_id,
            format!(
                "Handshake-native attached execution enforces Tier1Container, requested {:?}",
                spec.requested_isolation_tier
            ),
        ));
    }
    if spec.trust_class.min_isolation_tier().rank()
        > crate::sandbox::IsolationTier::Tier1Container.rank()
    {
        return Err(attached_spawn_failed(
            &adapter_id,
            format!(
                "trust class {:?} requires {:?}, stronger than the Windows Tier-1 process jail",
                spec.trust_class,
                spec.trust_class.min_isolation_tier()
            ),
        ));
    }
    validate_attached_network_contract(&adapter_id, spec.network_mode, &spec.requested_net_policy)?;
    validate_supported_resource_limits(&spec.resource_limits)
        .map_err(|error| attached_spawn_failed(&adapter_id, error))?;
    validate_bind_hosts(&spec.binds).map_err(|error| attached_spawn_failed(&adapter_id, error))?;
    validate_attached_required_capabilities(&spec.required_capabilities)?;
    if spec
        .binds
        .iter()
        .any(|bind| bind.host_path == spec.executable_path && matches!(bind.mode, BindMode::NoExec))
    {
        return Err(attached_spawn_failed(
            &adapter_id,
            "attached executable cannot also carry a NoExec bind grant",
        ));
    }
    if let Some(cwd) = spec.cwd.as_ref() {
        let cwd_is_granted = spec.binds.iter().any(|bind| bind.host_path == *cwd);
        if !cwd_is_granted {
            return Err(attached_spawn_failed(
                &adapter_id,
                format!(
                    "attached cwd requires an explicit bind grant: {}",
                    cwd.display()
                ),
            ));
        }
    }

    if let Some(bindings) = ownership.baseline_bindings.as_ref() {
        for path in spec.binds.iter().map(|bind| bind.host_path.as_path())
            .chain(std::iter::once(spec.executable_path.as_path()))
            .chain(spec.cwd.as_deref())
        {
            super::acl_transaction::validate_baseline_path(bindings, path)
                .map_err(|reason| attached_spawn_failed(&adapter_id, reason))?;
        }
    }

    startup_stage.store(ATTACHED_STARTUP_STAGE_ACL_RECOVERY, Ordering::Release);
    let lock_wait = AclLockWait::Startup(cancellation.clone());
    ensure_default_acl_recovery(lock_wait.clone()).map_err(|error| {
        attached_spawn_failed(
            &adapter_id,
            format!("AppContainer ACL recovery failed before attached launch: {error}"),
        )
    })?;
    ensure_attached_startup_active(&adapter_id, &cancellation, "after ACL recovery")?;
    let internal_id = format!(
        "handshake.native.attached.{}",
        uuid::Uuid::now_v7().simple()
    );
    startup_stage.store(ATTACHED_STARTUP_STAGE_ACL_PREPARE, Ordering::Release);
    ownership.acl_transaction = Some(AppContainerAclTransaction::begin(
        internal_id.clone(),
        acl_grant_targets(&spec.binds, Some(&spec.executable_path))
            .map_err(|reason| attached_spawn_failed(&adapter_id, reason))?,
        lock_wait,
    )
    .map_err(|reason| attached_spawn_failed(&adapter_id, reason))?);
    ownership.internal_id = Some(internal_id);
    let acl_transaction = ownership.acl_transaction.as_mut().expect("ACL transaction just installed");
    acl_transaction.bind_baseline(ownership.baseline_bindings.clone())
        .map_err(|reason| attached_spawn_failed(&adapter_id, reason))?;
    ensure_attached_startup_active(
        &adapter_id,
        &cancellation,
        "before AppContainer profile creation",
    )?;
    startup_stage.store(ATTACHED_STARTUP_STAGE_PROFILE_CREATE, Ordering::Release);
    acl_transaction
        .create_profile(
            "Handshake Native Attached Process",
            Some("Handshake Tier-1 attached process jail"),
        )
        .map_err(|reason| attached_spawn_failed(&adapter_id, reason))?;
    ensure_attached_startup_active(
        &adapter_id,
        &cancellation,
        "after AppContainer profile creation",
    )?;
    startup_stage.store(ATTACHED_STARTUP_STAGE_ACL_GRANTS, Ordering::Release);
    acl_transaction
        .grant_all_cancellable(cancellation.as_ref())
        .map_err(|reason| attached_spawn_failed(&adapter_id, reason))?;

    ensure_attached_startup_active(&adapter_id, &cancellation, "after ACL grants")?;

    startup_stage.store(
        ATTACHED_STARTUP_STAGE_SECURITY_CAPABILITIES,
        Ordering::Release,
    );
    let mut builder = rappct::SecurityCapabilitiesBuilder::new(
        &acl_transaction
            .profile()
            .map_err(|reason| attached_spawn_failed(&adapter_id, reason))?
            .sid,
    );
    if rappct::supports_lpac().is_ok() {
        builder = builder.with_lpac_defaults().lpac(true);
    }
    if spec.network_mode == AttachedNetworkMode::OutboundInternetClient {
        builder = builder.with_known(&[rappct::KnownCapability::InternetClient]);
    }
    let security = builder
        .build()
        .map_err(|reason| attached_spawn_failed(&adapter_id, reason))?;
    ensure_attached_startup_active(
        &adapter_id,
        &cancellation,
        "after security capability construction",
    )?;
    startup_stage.store(ATTACHED_STARTUP_STAGE_ENVIRONMENT, Ordering::Release);
    let env = Some(exact_attached_env(&adapter_id, &spec.env)?);
    ensure_attached_startup_active(
        &adapter_id,
        &cancellation,
        "before restricted AppContainer process creation",
    )?;
    startup_stage.store(ATTACHED_STARTUP_STAGE_PROCESS_LAUNCH, Ordering::Release);
    let result = launch_restricted_appcontainer_into(
        &security,
        WindowsNativeLaunchOptions {
            exe: spec.executable_path,
            args: spec.args,
            cwd: spec.cwd,
            env,
            job_limits: job_limits(&spec.resource_limits),
            startup_timeout: Some(Duration::from_millis(spec.startup_timeout_ms)),
            startup_cancellation: Some(cancellation),
        },
        &mut ownership.child,
    );
    // A null stdin closes the parent end at once, so the child reads end-of-file.
    if stdin == AttachedStdioMode::Null {
        if let Some(child) = ownership.child.as_mut() { child.stdin.take(); }
    }
    result.map_err(|reason| attached_spawn_failed(&adapter_id, reason))
}

#[cfg(target_os = "windows")]
fn exact_attached_env(
    adapter_id: &AdapterId,
    env: &BTreeMap<String, String>,
) -> Result<Vec<(OsString, OsString)>, SandboxAdapterError> {
    let mut normalized_names = BTreeSet::new();
    let mut exact = Vec::with_capacity(env.len());
    for (key, value) in env {
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            return Err(attached_spawn_failed(
                adapter_id,
                format!("invalid attached environment entry {key:?}"),
            ));
        }
        let normalized = key.to_ascii_lowercase();
        if !normalized_names.insert(normalized) {
            return Err(attached_spawn_failed(
                adapter_id,
                format!("duplicate case-insensitive attached environment key {key:?}"),
            ));
        }
        exact.push((OsString::from(key), OsString::from(value)));
    }
    for key in ["SystemDrive", "SystemRoot", "TEMP", "TMP", "LOCALAPPDATA"] {
        if normalized_names.contains(&key.to_ascii_lowercase()) {
            continue;
        }
        let value = std::env::var_os(key).ok_or_else(|| {
            attached_spawn_failed(
                adapter_id,
                format!(
                    "host {key} is unavailable for the required Windows process bootstrap environment"
                ),
            )
        })?;
        exact.push((OsString::from(key), value));
    }
    exact.sort_by(|left, right| {
        left.0
            .to_string_lossy()
            .to_ascii_lowercase()
            .cmp(&right.0.to_string_lossy().to_ascii_lowercase())
    });
    Ok(exact)
}

#[cfg(target_os = "windows")]
fn validate_attached_network_contract(
    adapter_id: &AdapterId,
    mode: AttachedNetworkMode,
    requested: &NetPolicy,
) -> Result<(), SandboxAdapterError> {
    match (mode, requested) {
        (AttachedNetworkMode::DenyAll, NetPolicy::DenyAll)
        | (AttachedNetworkMode::OutboundInternetClient, NetPolicy::HostInherited) => Ok(()),
        _ => Err(SandboxAdapterError::NetPolicyApplyFailed {
            adapter_id: adapter_id.clone(),
            reason: format!(
                "attached network mode {mode:?} cannot truthfully satisfy requested policy {requested:?}"
            ),
        }),
    }
}

#[cfg(target_os = "windows")]
fn validate_attached_required_capabilities(
    required: &BTreeSet<crate::sandbox::RequiredCapability>,
) -> Result<(), SandboxAdapterError> {
    use crate::sandbox::RequiredCapability;

    let capabilities = windows_native_jail_target_capabilities();
    let mut available = BTreeSet::new();
    // The attached launcher owns piped stdout/stderr and drains them on
    // dedicated readers. This is stronger than the detached jail's generic
    // medium-throughput handle contract.
    available.insert(RequiredCapability::HighStdioThroughput);
    if capabilities.win32_native_fidelity {
        available.insert(RequiredCapability::Win32NativeFidelity);
    }
    if capabilities.cross_machine_portable {
        available.insert(RequiredCapability::CrossMachinePortable);
    }
    if capabilities.filesystem_isolation_strength == crate::sandbox::IsolationStrength::VeryStrong {
        available.insert(RequiredCapability::VeryStrongFilesystemIsolation);
    }
    if capabilities.network_isolation_strength == crate::sandbox::IsolationStrength::VeryStrong {
        available.insert(RequiredCapability::VeryStrongNetworkIsolation);
    }
    match capabilities.gpu_passthrough {
        crate::sandbox::GpuPassthrough::NvidiaCuda => {
            available.insert(RequiredCapability::NvidiaCudaPassthrough);
        }
        crate::sandbox::GpuPassthrough::VendorAgnostic => {
            available.insert(RequiredCapability::VendorAgnosticGpu);
        }
        crate::sandbox::GpuPassthrough::None => {}
    }

    let missing = required
        .difference(&available)
        .copied()
        .collect::<BTreeSet<_>>();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(SandboxAdapterError::CapabilityUnsatisfied {
            required: missing,
            available,
        })
    }
}

#[cfg(target_os = "windows")]
fn attached_spawn_failed(adapter_id: &AdapterId, reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::SpawnFailed {
        adapter_id: adapter_id.clone(),
        reason: reason.to_string(),
    }
}

#[cfg(target_os = "windows")]
fn acl_grant_targets(
    binds: &[BindSpec],
    executable: Option<&std::path::Path>,
) -> Result<Vec<AclGrantTarget>, SandboxAdapterError> {
    let mut targets = BTreeMap::<PathBuf, (AclGrantTargetKind, u32)>::new();
    for bind in binds {
        let canonical_path = std::fs::canonicalize(&bind.host_path).map_err(|error| {
            spawn_failed(format!(
                "canonicalize AppContainer ACL target {}: {error}",
                bind.host_path.display()
            ))
        })?;
        let canonical_path = windows_named_security_path(canonical_path);
        if appcontainer_path_is_ambient(&canonical_path) {
            continue;
        }
        let kind = if canonical_path.is_dir() {
            AclGrantTargetKind::Directory
        } else {
            AclGrantTargetKind::File
        };
        let access_mask = match bind.mode {
            BindMode::NoExec => rappct::acl::AccessMask::FILE_GENERIC_READ.0,
            BindMode::ReadOnly => {
                rappct::acl::AccessMask::FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE_MASK
            }
            BindMode::ReadWrite => {
                rappct::acl::AccessMask::FILE_GENERIC_READ.0
                    | rappct::acl::AccessMask::FILE_GENERIC_WRITE.0
                    | FILE_GENERIC_EXECUTE_MASK
            }
        };
        targets
            .entry(canonical_path)
            .and_modify(|(_, existing)| *existing |= access_mask)
            .or_insert((kind, access_mask));
    }
    if let Some(executable) = executable {
        let canonical_path = std::fs::canonicalize(executable).map_err(|error| {
            spawn_failed(format!(
                "canonicalize attached executable ACL target {}: {error}",
                executable.display()
            ))
        })?;
        let canonical_path = windows_named_security_path(canonical_path);
        if !appcontainer_path_is_ambient(&canonical_path) {
            let access_mask =
                rappct::acl::AccessMask::FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE_MASK;
            targets
                .entry(canonical_path)
                .and_modify(|(_, existing)| *existing |= access_mask)
                .or_insert((AclGrantTargetKind::File, access_mask));
        }
    }
    Ok(targets
        .into_iter()
        .map(|(path, (kind, access_mask))| match kind {
            AclGrantTargetKind::File => AclGrantTarget::file(path, access_mask),
            AclGrantTargetKind::Directory => AclGrantTarget::directory(path, access_mask),
        })
        .collect())
}

#[cfg(target_os = "windows")]
pub(super) fn windows_named_security_path(path: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path;
    };
    let mut normalized = match prefix.kind() {
        Prefix::VerbatimDisk(letter) => PathBuf::from(format!("{}:\\", letter as char)),
        Prefix::VerbatimUNC(server, share) => {
            let mut root = PathBuf::from(r"\\");
            root.push(server);
            root.push(share);
            root
        }
        _ => return path,
    };
    for component in components {
        if !matches!(component, Component::RootDir) {
            normalized.push(component.as_os_str());
        }
    }
    normalized
}

#[cfg(target_os = "windows")]
fn appcontainer_path_is_ambient(path: &std::path::Path) -> bool {
    ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .map(windows_named_security_path)
        .any(|root| path.starts_with(root))
}

fn validate_supported_resource_limits(limits: &ResourceLimits) -> Result<(), SandboxAdapterError> {
    if limits.disk_read_bytes_per_sec.is_some()
        || limits.disk_write_bytes_per_sec.is_some()
        || limits.net_bandwidth_bytes_per_sec.is_some()
    {
        return Err(spawn_failed(
            "WindowsNativeJailAdapter ResourceLimits disk/net bytes-per-second token-bucket limits \
             are not enforceable by this adapter path yet; refusing to silently ignore requested \
             per-device rate limits",
        ));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn validate_bind_hosts(binds: &[BindSpec]) -> Result<(), SandboxAdapterError> {
    for bind in binds {
        if !bind.host_path.exists() {
            return Err(SandboxAdapterError::BindHostPathMissing {
                host_path: bind.host_path.clone(),
            });
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn resolve_executable(spec: &ProcessSpec) -> Result<PathBuf, SandboxAdapterError> {
    let exe_arg = spec
        .cmd
        .first()
        .ok_or_else(|| spawn_failed("WindowsNativeJailAdapter requires ProcessSpec.cmd"))?;
    let requested = PathBuf::from(exe_arg);
    if requested.is_absolute() {
        return Ok(requested);
    }

    let root = PathBuf::from(spec.image_or_root.as_str());
    if root.is_dir() {
        let joined = root.join(&requested);
        if joined.exists() {
            return Ok(joined);
        }
    }

    which::which(exe_arg)
        .or_else(|_| which::which(format!("{exe_arg}.exe")))
        .map_err(|_| {
            spawn_failed(format!(
                "WindowsNativeJailAdapter executable not found: {exe_arg}"
            ))
        })
}

#[cfg(target_os = "windows")]
fn launch_cwd(spec: &ProcessSpec) -> Option<PathBuf> {
    spec.cwd
        .clone()
        .or_else(|| {
            let root = PathBuf::from(spec.image_or_root.as_str());
            root.is_dir().then_some(root)
        })
        .or_else(|| Some(PathBuf::from("C:/Windows/System32")))
}

#[cfg(target_os = "windows")]
fn launch_env(env: &BTreeMap<String, String>) -> Option<Vec<(OsString, OsString)>> {
    if env.is_empty() {
        return None;
    }
    let mut merged = rappct::launch::merge_parent_env(
        env.iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect(),
    );
    merged.sort_by(|left, right| {
        left.0
            .to_string_lossy()
            .to_ascii_lowercase()
            .cmp(&right.0.to_string_lossy().to_ascii_lowercase())
    });
    Some(merged)
}

#[cfg(target_os = "windows")]
fn job_limits(limits: &ResourceLimits) -> WindowsNativeJobLimits {
    WindowsNativeJobLimits {
        memory_bytes: limits
            .memory_bytes
            .and_then(|bytes| usize::try_from(bytes).ok()),
        cpu_rate_percent: limits.cpu_cores.and_then(cpu_cores_to_rate_percent),
        kill_on_job_close: true,
    }
}

#[cfg(target_os = "windows")]
fn cpu_cores_to_rate_percent(cpu_cores: u16) -> Option<u32> {
    let available = thread::available_parallelism().ok()?.get() as u32;
    let requested = u32::from(cpu_cores).max(1);
    Some(((requested * 100) / available).clamp(1, 100))
}

#[cfg(target_os = "windows")]
fn drain_pipe(pipe: Option<std::fs::File>) {
    if let Some(mut pipe) = pipe {
        thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = pipe.read_to_end(&mut sink);
        });
    }
}

/// Owns a launched detached process together with the file rights it uses. The rights are
/// withdrawn only after the whole process tree is proven ended, also when a start fails after
/// the launch and this owner is dropped.
#[cfg(target_os = "windows")]
struct DetachedJailOwner {
    /// Missing once the rights are withdrawn.
    remains: Option<JailRemains>,
    job_guard: Arc<Mutex<Option<WindowsNativeJobGuard>>>,
}

#[cfg(target_os = "windows")]
impl DetachedJailOwner {
    fn new(mut remains: JailRemains) -> Self {
        let job_guard = remains.child.as_mut().and_then(|child| child.job_guard.take());
        Self { remains: Some(remains), job_guard: Arc::new(Mutex::new(job_guard)) }
    }

    fn child_mut(&mut self) -> Result<&mut WindowsNativeLaunchedIo, String> {
        self.remains
            .as_mut()
            .and_then(|remains| remains.child.as_mut())
            .ok_or_else(|| "detached launch returned no child".to_string())
    }

    /// Withdraw the rights and delete the profile. The caller has proven the tree ended.
    fn withdraw(&mut self) -> Result<(), String> {
        if let Some(remains) = self.remains.as_mut() {
            remains.clean_up(AclLockWait::CLEANUP)?;
        }
        self.remains.take();
        Ok(())
    }
}

#[cfg(target_os = "windows")]
impl Drop for DetachedJailOwner {
    fn drop(&mut self) {
        let Some(mut remains) = self.remains.take() else { return };
        if let Some(child) = remains.child.as_mut() {
            child.job_guard = self.job_guard.lock().unwrap_or_else(PoisonError::into_inner).take();
        }
        let _ = remains
            .settle_in_background("dropped detached process")
            .wait(Some(ATTACHED_TERMINATION_REAP_TIMEOUT));
    }
}

/// Publishes the exit code as soon as the whole process tree is proven ended, and then withdraws
/// the rights for as long as that takes. A failing withdrawal hides neither the end nor the code.
#[cfg(target_os = "windows")]
fn spawn_waiter(
    mut owner: DetachedJailOwner,
    exit_code: Arc<Mutex<Option<i32>>>,
    open_withdrawal: Arc<Mutex<Option<String>>>,
) -> std::io::Result<()> {
    let job_guard = owner.job_guard.clone();
    thread::Builder::new().spawn(move || {
        let mut pace = RetryPace::default();
        let observed_exit = loop {
            let observed = owner
                .child_mut()
                .and_then(|child| child.wait_root_within(Some(ATTACHED_TERMINATION_REAP_TIMEOUT)));
            match observed {
                Ok(Some(code)) => break code as i32,
                Ok(None) => {} // a long run is no failure
                Err(error) => thread::sleep(pace.failed("detached process observation", &error)),
            }
        };
        loop {
            let error = {
                let mut guard = job_guard.lock().unwrap_or_else(PoisonError::into_inner);
                match guard.as_ref().map(WindowsNativeJobGuard::active_processes) {
                    Some(Ok(0)) => {
                        // Kill and timeout use the same job lock: after this they find an ended
                        // process and never wait for the withdrawal.
                        *open_withdrawal.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some("the withdrawal has begun".to_string());
                        *exit_code.lock().unwrap_or_else(PoisonError::into_inner) = Some(observed_exit);
                        guard.take();
                        break;
                    }
                    Some(Ok(_)) => None,
                    Some(Err(error)) => Some(error),
                    None => Some("shared Job Object missing before the end is proven".to_string()),
                }
            };
            thread::sleep(match error {
                None => Duration::from_millis(25),
                Some(error) => pace.failed("detached process tree observation", &error),
            });
        }
        let state = open_withdrawal.clone();
        BackgroundCleanup::run_here("withdrawal of detached file rights", move || {
            owner.withdraw().map_err(|error| {
                *state.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.clone());
                error
            })
        });
        open_withdrawal.lock().unwrap_or_else(PoisonError::into_inner).take();
    })?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn spawn_timeout_guard(
    timeout_ms: Option<u64>,
    exit_code: Arc<Mutex<Option<i32>>>,
    killed_by: Arc<Mutex<Option<Signal>>>,
    job_guard: Arc<Mutex<Option<WindowsNativeJobGuard>>>,
) {
    if let Some(timeout_ms) = timeout_ms {
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(timeout_ms));
            let exited = exit_code.lock().map(|slot| slot.is_some()).unwrap_or(true);
            if exited {
                return;
            }
            if let Ok(guard) = job_guard.lock() {
                if let Some(job) = guard.as_ref() {
                    match job.terminate(1) {
                        Ok(()) => {
                            if let Ok(mut signal) = killed_by.lock() {
                                *signal = Some(Signal::Kill);
                            }
                        }
                        Err(error) => tracing::error!(%error, "detached timeout termination unconfirmed; shared job retained"),
                    }
                }
            }
        });
    }
}

fn unavailable_error(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::AdapterUnavailable {
        adapter_id: AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

fn spawn_failed(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::SpawnFailed {
        adapter_id: AdapterId::new(WINDOWS_NATIVE_JAIL_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    fn canonical_attached_spec() -> AttachedProcessSpec {
        let resource_limits = ResourceLimits {
            timeout_ms: Some(1_000),
            ..ResourceLimits::default()
        };
        let policy = crate::sandbox::ResolvedExecutionPolicy::resolve_official_cli(
            crate::sandbox::ExecutionPolicyRequest {
                requested_ref: crate::sandbox::CLI_BRIDGE_REQUESTED_EXECUTION_POLICY_REF
                    .to_string(),
                trust_class: crate::sandbox::TrustClass::Trusted,
                isolation_tier: crate::sandbox::IsolationTier::Tier1Container,
                required_capabilities: BTreeSet::from([
                    crate::sandbox::RequiredCapability::HighStdioThroughput,
                ]),
                requested_net_policy: NetPolicy::HostInherited,
                effective_attached_network_mode: AttachedNetworkMode::OutboundInternetClient,
                resource_limits: resource_limits.clone(),
                startup_timeout_ms: 1_000,
            },
        )
        .expect("canonical Official-CLI policy");
        AttachedProcessSpec {
            executable_path: PathBuf::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            binds: Vec::new(),
            network_mode: policy.effective_attached_network_mode,
            trust_class: policy.trust_class,
            required_capabilities: policy.required_capabilities.clone(),
            requested_isolation_tier: policy.isolation_tier,
            requested_net_policy: policy.requested_net_policy.clone(),
            resource_limits,
            startup_timeout_ms: policy.startup_timeout_ms,
            ephemeral_cleanup_paths: Vec::new(),
            execution_policy_ref: policy.effective_ref.clone(),
            resolved_execution_policy: Some(policy),
            swarm_id: None,
            worktree_id: None,
            checkout_lease_id: None,
            checkout_lease_owner_generation: None,
            checkout_lease_canonical_working_dir: None,
        }
    }

    fn native_adapter() -> (AdapterId, AdapterCapabilities) {
        (
            AdapterId::new(crate::sandbox::HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID),
            crate::sandbox::HandshakeNativeSandboxAdapter::new().capabilities(),
        )
    }

    #[test]
    fn forged_or_absent_policy_cannot_reach_process_creation_type_boundary() {
        let (adapter_id, capabilities) = native_adapter();
        authorize_attached_process_creation(&adapter_id, canonical_attached_spec(), &capabilities)
            .expect("the canonical policy is authorized");

        let mut absent = canonical_attached_spec();
        absent.resolved_execution_policy = None;
        let error = authorize_attached_process_creation(&adapter_id, absent, &capabilities)
            .expect_err("untyped authority must fail before an authorized spawn input exists");
        assert!(error.to_string().contains("requires typed"), "{error}");

        let mut drifted = canonical_attached_spec();
        drifted.execution_policy_ref = "execution-policy://forged/noncanonical".to_string();
        let error = authorize_attached_process_creation(&adapter_id, drifted, &capabilities)
            .expect_err("free-form reference drift must fail before process creation");
        assert!(error.to_string().contains("effective_ref"), "{error}");

        let mut forged = canonical_attached_spec();
        forged
            .resolved_execution_policy
            .as_mut()
            .expect("typed policy")
            .policy_revision += 1;
        let error = authorize_attached_process_creation(&adapter_id, forged, &capabilities)
            .expect_err("a typed policy that no resolver issues must fail");
        assert!(error.to_string().contains("noncanonical typed authority"), "{error}");
    }

    #[test]
    fn mismatched_adapter_capabilities_cannot_reach_process_creation_type_boundary() {
        let (adapter_id, mut capabilities) = native_adapter();
        let spec = canonical_attached_spec();
        assert!(spec
            .required_capabilities
            .contains(&crate::sandbox::RequiredCapability::HighStdioThroughput));
        capabilities.stdio_throughput_class = crate::sandbox::ThroughputClass::Medium;
        let error = authorize_attached_process_creation(&adapter_id, spec, &capabilities)
            .expect_err("capability mismatch must fail before an authorized spawn input exists");
        assert!(error.to_string().contains("stdio_throughput_class"), "{error}");
    }

    #[test]
    fn attached_network_contract_rejects_false_host_inheritance() {
        let adapter_id = AdapterId::new("test");
        for (mode, requested) in [
            (AttachedNetworkMode::DenyAll, NetPolicy::HostInherited),
            (AttachedNetworkMode::DenyAll, NetPolicy::LoopbackOnly),
            (AttachedNetworkMode::DenyAll, NetPolicy::Allowlist(Vec::new())),
            (AttachedNetworkMode::OutboundInternetClient, NetPolicy::DenyAll),
            (AttachedNetworkMode::OutboundInternetClient, NetPolicy::LoopbackOnly),
            (AttachedNetworkMode::OutboundInternetClient, NetPolicy::Allowlist(Vec::new())),
        ] {
            let error = validate_attached_network_contract(&adapter_id, mode, &requested)
                .expect_err("an effective mode must not be reported as another requested policy");
            assert!(
                matches!(error, SandboxAdapterError::NetPolicyApplyFailed { .. }),
                "{error}"
            );
        }
        for (mode, requested) in [
            (AttachedNetworkMode::DenyAll, NetPolicy::DenyAll),
            (AttachedNetworkMode::OutboundInternetClient, NetPolicy::HostInherited),
        ] {
            validate_attached_network_contract(&adapter_id, mode, &requested)
                .expect("a truthful network contract is accepted");
        }
    }

    #[test]
    fn exact_environment_rejects_case_insensitive_duplicates() {
        let env = BTreeMap::from([
            ("PATH".to_string(), "one".to_string()),
            ("Path".to_string(), "two".to_string()),
        ]);
        let error = exact_attached_env(&AdapterId::new("test"), &env)
            .expect_err("Windows environment keys are case-insensitive");
        assert!(error.to_string().contains("duplicate case-insensitive"), "{error}");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn exact_environment_adds_only_required_windows_bootstrap() {
        let adapter_id = AdapterId::new("test");
        let exact = exact_attached_env(
            &adapter_id,
            &BTreeMap::from([("ONLY".to_string(), "value".to_string())]),
        )
        .expect("construct exact Windows environment");

        for required in ["SystemDrive", "SystemRoot", "TEMP", "TMP", "LOCALAPPDATA"] {
            assert!(exact
                .iter()
                .any(|(key, value)| { key.eq_ignore_ascii_case(required) && !value.is_empty() }));
        }
        assert!(exact
            .iter()
            .any(|(key, value)| key == "ONLY" && value == "value"));
        assert!(!exact
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("PATH")));
        assert_eq!(exact.len(), 6, "no other ambient entries may leak");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn exact_environment_preserves_explicit_system_root() {
        let adapter_id = AdapterId::new("test");
        let exact = exact_attached_env(
            &adapter_id,
            &BTreeMap::from([("systemroot".to_string(), "X:\\Windows".to_string())]),
        )
        .expect("construct exact Windows environment");
        let explicit = exact
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("SystemRoot"))
            .collect::<Vec<_>>();
        assert_eq!(explicit.len(), 1);
        assert_eq!(explicit[0].1, OsString::from("X:\\Windows"));
        assert_eq!(exact.len(), 5, "only the other bootstrap entries are added");
    }

    #[test]
    fn named_security_paths_remove_only_windows_verbatim_prefixes() {
        for (path, named) in [
            (r"\\?\C:\handshake\runtime", r"C:\handshake\runtime"),
            (r"\\?\UNC\server\share\runtime", r"\\server\share\runtime"),
            (r"C:\handshake\runtime", r"C:\handshake\runtime"),
            (r"\\server\share\runtime", r"\\server\share\runtime"),
        ] {
            assert_eq!(windows_named_security_path(PathBuf::from(path)), PathBuf::from(named));
        }
    }

    #[test]
    fn canonical_system_root_descendants_are_ambient_after_prefix_normalization() {
        let system_root = std::env::var_os("SystemRoot").expect("Windows defines SystemRoot");
        let canonical_root = std::fs::canonicalize(system_root).expect("canonicalize SystemRoot");
        let descendant = canonical_root.join("System32").join("cmd.exe");
        assert!(
            appcontainer_path_is_ambient(&windows_named_security_path(descendant)),
            "protected SystemRoot descendants must not receive AppContainer DACL rewrites"
        );

        let mut look_alike = canonical_root.file_name().expect("SystemRoot name").to_owned();
        look_alike.push("-look-alike");
        let look_alike = canonical_root.with_file_name(look_alike).join("cmd.exe");
        assert!(
            !appcontainer_path_is_ambient(&windows_named_security_path(look_alike)),
            "a directory that only shares the name prefix is not a system directory"
        );
    }

    use super::super::acl_transaction::access_entries;

    type ProcessTable = Arc<Mutex<BTreeMap<String, WindowsNativeProcess>>>;

    /// Temporary folders and an adapter whose journals never touch the user's journal folder.
    struct DetachedFixture {
        journal_root: tempfile::TempDir,
        files: tempfile::TempDir,
        processes: ProcessTable,
        adapter: WindowsNativeJailAdapter,
    }

    impl DetachedFixture {
        fn new() -> Self {
            let files = tempfile::tempdir().expect("create bound files root");
            std::fs::create_dir(files.path().join("work")).expect("create bound folder");
            std::fs::write(files.path().join("work").join("inside.txt"), b"inside")
                .expect("write file in bound folder");
            std::fs::write(files.path().join("input.txt"), b"input").expect("write bound file");
            let processes = ProcessTable::default();
            Self {
                journal_root: tempfile::tempdir().expect("create journal root"),
                files,
                processes: processes.clone(),
                adapter: WindowsNativeJailAdapter {
                    backend: WindowsNativeJailBackend::Native {
                        lpac_supported: rappct::supports_lpac().is_ok(),
                        processes,
                    },
                },
            }
        }

        fn folder(&self) -> PathBuf {
            self.files.path().join("work")
        }

        /// The access lists of the bound folder, a file in it and the bound file.
        fn entries(&self) -> Vec<Vec<String>> {
            [
                self.folder(),
                self.folder().join("inside.txt"),
                self.files.path().join("input.txt"),
            ]
            .iter()
            .map(|path| access_entries(path))
            .collect()
        }

        fn journals(&self) -> usize {
            std::fs::read_dir(self.journal_root.path())
                .expect("read journal root")
                .filter(|entry| {
                    entry.as_ref().expect("journal entry").path().extension()
                        == Some(std::ffi::OsStr::new("json"))
                })
                .count()
        }

        fn begin(
            &self,
        ) -> impl FnOnce(String, Vec<AclGrantTarget>) -> Result<AppContainerAclTransaction, String>
        {
            let root = self.journal_root.path().to_path_buf();
            move |name, targets| {
                AppContainerAclTransaction::begin_at(root, name, targets, AclLockWait::CLEANUP)
            }
        }

        fn spawn(&self, cmd: &[&str]) -> Result<ProcessHandle, SandboxAdapterError> {
            spawn_windows_native_process_with(
                self.spec(cmd),
                rappct::supports_lpac().is_ok(),
                self.processes.clone(),
                self.begin(),
            )
        }

        fn spec(&self, cmd: &[&str]) -> ProcessSpec {
            ProcessSpec {
                id: AdapterId::new("win-native-detached-rights-test"),
                image_or_root: crate::sandbox::ImageRef::new("C:/Windows/System32"),
                cmd: cmd.iter().map(|part| part.to_string()).collect(),
                env: BTreeMap::new(),
                cwd: None,
                binds: vec![
                    BindSpec {
                        host_path: self.folder(),
                        guest_path: PathBuf::from("C:/handshake/work"),
                        mode: BindMode::ReadWrite,
                    },
                    BindSpec {
                        host_path: self.files.path().join("input.txt"),
                        guest_path: PathBuf::from("C:/handshake/input.txt"),
                        mode: BindMode::ReadOnly,
                    },
                ],
                net_policy: NetPolicy::DenyAll,
                // Bounds a process that a failed assertion leaves running.
                resource_limits: ResourceLimits {
                    timeout_ms: Some(120_000),
                    ..ResourceLimits::default()
                },
                idle_timeout_ms: None,
                required_capabilities: BTreeSet::new(),
                trust_class: crate::sandbox::TrustClass::default(),
                metadata: BTreeMap::new(),
            }
        }

        /// Starts one command as `spawn` does and tells how it ended, what it wrote and how many
        /// processes its job has held. The words come through the pipes and need no folder.
        fn observe(&self, cmd: &[&str]) -> String {
            use windows_sys::Win32::System::JobObjects::{
                JobObjectBasicAccountingInformation, QueryInformationJobObject,
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            };
            let spec = self.spec(cmd);
            let targets = acl_grant_targets(&spec.binds, None).expect("name the grants");
            let name = format!("handshake.mt046.{}", uuid::Uuid::now_v7().simple());
            let mut transaction = self.begin()(name, targets).expect("begin");
            let mut created = None;
            let lpac = rappct::supports_lpac().is_ok();
            let launched = launch_detached_child(&mut transaction, &spec, lpac, &mut created);
            let mut report = format!("launch {launched:?}");
            let mut outputs = Vec::new();
            if let Some(child) = created.as_mut() {
                drop(child.stdin.take());
                for (name, pipe) in [("stdout", child.stdout.take()), ("stderr", child.stderr.take())] {
                    let (send, receive) = std::sync::mpsc::channel();
                    thread::spawn(move || {
                        let mut bytes = Vec::new();
                        let read = pipe.map(|mut pipe| pipe.read_to_end(&mut bytes));
                        let _ = send.send((format!("{read:?}"), bytes));
                    });
                    outputs.push((name, receive));
                }
                let root = child.wait_root_within(Some(Duration::from_secs(5)));
                report += &format!("; exit code of the first process {root:?}");
                if let Some(job) = child.job_guard.as_ref() {
                    let mut seen = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
                    let answered = unsafe {
                        QueryInformationJobObject(
                            job.raw(),
                            JobObjectBasicAccountingInformation,
                            (&mut seen as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                            std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                            std::ptr::null_mut(),
                        )
                    };
                    report += &format!(
                        "; processes ever {}, still running {} (query {answered})",
                        seen.TotalProcesses, seen.ActiveProcesses
                    );
                }
            }
            let remains = JailRemains {
                child: created,
                admission: None,
                acl_transaction: Some(transaction),
                ephemeral_cleanup: AttachedEphemeralPathGuard::default(),
            };
            let cleanup = remains.settle_in_background("observed detached start");
            if let Err(error) = cleanup.wait(Some(ATTACHED_TERMINATION_REAP_TIMEOUT)) {
                report += &format!("; clean-up {error}");
            }
            for (name, output) in outputs {
                match output.recv_timeout(Duration::from_secs(5)) {
                    Ok((read, bytes)) => {
                        let words = String::from_utf8_lossy(&bytes);
                        report += &format!("; {name} {words:?} (read {read})");
                    }
                    Err(error) => report += &format!("; {name} still open: {error}"),
                }
            }
            report
        }

        async fn wait_for_exit(&self, handle: &ProcessHandle) -> i32 {
            for _ in 0..600 {
                if let Some(code) = self.adapter.exit_code(handle).await.expect("query exit code") {
                    return code;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("detached process did not end");
        }

        /// The process has ended and its rights are withdrawn.
        async fn wait_for_end(&self, handle: &ProcessHandle) -> i32 {
            let code = self.wait_for_exit(handle).await;
            for _ in 0..600 {
                let open = self.adapter.open_rights_withdrawal(handle).await;
                if open.expect("query open withdrawal").is_none() {
                    return code;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("detached process did not settle");
        }

        async fn stop(&self, handle: &ProcessHandle) {
            self.adapter.kill(handle, Signal::Kill).await.expect("stop detached process");
            self.wait_for_end(handle).await;
        }
    }

    fn system_cmd() -> String {
        let root = std::env::var("SystemRoot").expect("Windows defines SystemRoot");
        format!("{root}\\System32\\cmd.exe")
    }

    /// Runs until it is stopped, without input, network or window.
    const ENDLESS: &str = "for /L %i in (1,0,2) do @rem";

    fn names_sid(entries: &[String], sid: &str) -> bool {
        entries.iter().any(|entry| entry.ends_with(&format!(";{sid}")))
    }

    fn package_sid(handle: &ProcessHandle) -> String {
        rappct::derive_sid_from_name(&handle.sandbox_internal_id)
            .expect("derive package SID")
            .as_string()
            .to_string()
    }

    #[tokio::test]
    async fn detached_end_withdraws_the_file_rights() {
        let fixture = DetachedFixture::new();
        let before = fixture.entries();
        let handle = fixture.spawn(&[&system_cmd(), "/D", "/C", "exit 7"]).expect("start");
        assert_eq!(fixture.wait_for_end(&handle).await, 7);
        assert_eq!(fixture.entries(), before);
        assert_eq!(fixture.journals(), 0);
    }

    #[tokio::test]
    async fn detached_failed_start_withdraws_the_file_rights() {
        let fixture = DetachedFixture::new();
        let before = fixture.entries();
        let missing = fixture.files.path().join("missing.exe");
        let error = fixture
            .spawn(&[missing.to_str().expect("temporary path is text")])
            .expect_err("a missing executable cannot start");
        // Proves that the start failed after the rights were given.
        assert!(error.to_string().contains("CreateProcessAsUserW"), "{error}");
        assert_eq!(fixture.entries(), before);
        assert_eq!(fixture.journals(), 0);
    }

    #[tokio::test]
    async fn detached_start_that_fails_after_the_launch_ends_the_process_and_withdraws() {
        let fixture = DetachedFixture::new();
        let before = fixture.entries();
        let processes = fixture.processes.clone();
        let _ = thread::spawn(move || {
            let _table = processes.lock().expect("process table");
            panic!("poison the process table for this test");
        })
        .join();
        let error = fixture
            .spawn(&[&system_cmd(), "/D", "/C", ENDLESS])
            .expect_err("a poisoned process table refuses the start");
        assert!(error.to_string().contains("process table poisoned"), "{error}");
        assert_eq!(fixture.entries(), before);
        assert_eq!(fixture.journals(), 0);
    }

    #[tokio::test]
    async fn detached_stop_by_the_caller_withdraws_only_after_the_end() {
        let fixture = DetachedFixture::new();
        let before = fixture.entries();
        let handle = fixture.spawn(&[&system_cmd(), "/D", "/C", ENDLESS]).expect("start");
        let sid = package_sid(&handle);
        assert_eq!(
            fixture.adapter.status(&handle).await.expect("query status"),
            ProcessStatus::Running
        );
        let running = fixture.entries();
        assert!(running.iter().all(|entries| names_sid(entries, &sid)), "{running:?}");
        assert_eq!(fixture.journals(), 1);

        fixture.stop(&handle).await;
        assert_eq!(
            fixture.adapter.status(&handle).await.expect("query status"),
            ProcessStatus::Killed { by_signal: Signal::Kill }
        );
        assert_eq!(fixture.entries(), before);
        assert_eq!(fixture.journals(), 0);
    }

    #[tokio::test]
    async fn next_detached_start_recovers_an_interrupted_run() {
        let fixture = DetachedFixture::new();
        let before = fixture.entries();
        let interrupted_id = format!("handshake.mt046.{}", uuid::Uuid::now_v7().simple());
        let targets = acl_grant_targets(&fixture.spec(&[]).binds, None).expect("grant targets");
        let mut interrupted =
            (fixture.begin())(interrupted_id, targets).expect("begin interrupted run");
        interrupted
            .create_profile("Handshake interrupted run test", None)
            .expect("create profile");
        interrupted.grant_all().expect("grant interrupted run");
        let sid = interrupted.profile().expect("profile").sid.as_string().to_string();
        interrupted.abandon_as_after_crash();
        assert!(fixture.entries().iter().all(|entries| names_sid(entries, &sid)));

        let handle = fixture.spawn(&[&system_cmd(), "/D", "/C", ENDLESS]).expect("start");
        assert!(
            !fixture.entries().iter().any(|entries| names_sid(entries, &sid)),
            "the start recovers the interrupted run"
        );
        fixture.stop(&handle).await;
        assert_eq!(fixture.entries(), before);
        assert_eq!(fixture.journals(), 0);
    }

    #[tokio::test]
    async fn two_detached_processes_on_one_folder_keep_their_rights_until_their_own_end() {
        let logon = super::super::restricted_appcontainer::current_logon_sid_sddl()
            .expect("read logon SID")
            .expect("the test session has a logon SID");
        for first_ends_first in [true, false] {
            let fixture = DetachedFixture::new();
            let before = fixture.entries();
            let first = fixture.spawn(&[&system_cmd(), "/D", "/C", ENDLESS]).expect("first start");
            let second = fixture.spawn(&[&system_cmd(), "/D", "/C", ENDLESS]).expect("second start");
            let (ending, staying) =
                if first_ends_first { (&first, &second) } else { (&second, &first) };

            fixture.stop(ending).await;
            assert_eq!(
                fixture.adapter.status(staying).await.expect("query status"),
                ProcessStatus::Running
            );
            let running = fixture.entries();
            assert!(!running.iter().any(|entries| names_sid(entries, &package_sid(ending))));
            assert!(running.iter().all(|entries| names_sid(entries, &package_sid(staying))));
            assert!(
                names_sid(&running[0], &logon),
                "the running process keeps the shared logon entry: {running:?}"
            );

            fixture.stop(staying).await;
            assert_eq!(fixture.entries(), before, "first_ends_first={first_ends_first}");
            assert_eq!(fixture.journals(), 0);
        }
    }

    /// Keeps the only journal in `root` from being replaced or deleted while it is open.
    fn block_only_journal(root: &std::path::Path) -> std::fs::File {
        let journal = std::fs::read_dir(root)
            .expect("read journal root")
            .map(|entry| entry.expect("journal entry").path())
            .find(|path| path.extension() == Some(std::ffi::OsStr::new("json")))
            .expect("one journal");
        open_without_delete_sharing(&journal)
    }

    fn open_without_delete_sharing(path: &std::path::Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const READ_AND_WRITE_SHARING: u32 = 3;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(READ_AND_WRITE_SHARING)
            .open(path)
            .expect("open file without delete sharing")
    }

    #[derive(Default)]
    struct StoredEvents(Mutex<Vec<crate::process_ledger::LedgerEvent>>);

    #[async_trait]
    impl crate::process_ledger::ProcessLedgerStore for StoredEvents {
        async fn write_batch(
            &self,
            events: Vec<crate::process_ledger::LedgerEvent>,
        ) -> Result<(), crate::process_ledger::ProcessLedgerError> {
            self.0.lock().expect("stored events").extend(events);
            Ok(())
        }
    }

    #[tokio::test]
    async fn failing_withdrawal_hides_neither_the_exit_code_nor_the_ledger_stop() {
        use crate::process_ledger::{LedgerBatcher, LedgerBatcherConfig, LedgerEvent, NoopOverflowSink};
        let fixture = DetachedFixture::new();
        let before = fixture.entries();
        let (ledger, drain) =
            LedgerBatcher::manual_for_tests(LedgerBatcherConfig::default(), Arc::new(NoopOverflowSink))
                .expect("manual ledger");
        let adapter =
            crate::sandbox::LedgerDecorator::new(Arc::new(fixture.adapter.clone()), ledger);
        // Ends with code 7 as soon as the file `go` stands in the bound folder.
        let mut spec = fixture.spec(&[
            &system_cmd(), "/D", "/C", "for /L %i in (1,0,2) do @if exist go exit 7",
        ]);
        spec.cwd = Some(fixture.folder());
        let handle = spawn_windows_native_process_with(
            spec,
            rappct::supports_lpac().is_ok(),
            fixture.processes.clone(),
            fixture.begin(),
        )
        .expect("start");
        assert_eq!(adapter.open_rights_withdrawal(&handle).await.expect("query"), None);
        let blocked = block_only_journal(fixture.journal_root.path());
        std::fs::write(fixture.folder().join("go"), b"").expect("let the process end");

        assert_eq!(fixture.wait_for_exit(&handle).await, 7);
        for _ in 0..2 {
            assert_eq!(
                adapter.status(&handle).await.expect("query status"),
                ProcessStatus::Exited { code: 7 }
            );
        }
        // The first failure is visible, not only a later one.
        let mut open = None;
        for _ in 0..200 {
            open = adapter.open_rights_withdrawal(&handle).await.expect("query open withdrawal");
            if open.as_ref().is_some_and(|reason| reason.contains("ACL cleanup")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(open.as_ref().is_some_and(|reason| reason.contains("ACL cleanup")), "{open:?}");
        assert_eq!(fixture.journals(), 1);

        // A stop does not wait for the withdrawal and does not change how the process ended.
        let stopped = Instant::now();
        fixture.adapter.kill(&handle, Signal::Kill).await.expect("the process has ended");
        assert!(stopped.elapsed() < Duration::from_secs(2), "{:?}", stopped.elapsed());
        assert_eq!(
            adapter.status(&handle).await.expect("query status"),
            ProcessStatus::Exited { code: 7 }
        );
        let stored = Arc::new(StoredEvents::default());
        drain.drain_available_to(stored.clone()).await.expect("store ledger rows");
        let stops = stored
            .0
            .lock()
            .expect("stored events")
            .iter()
            .filter_map(|event| match event {
                LedgerEvent::Stop(stop) => Some(stop.exit_code),
                LedgerEvent::Start(_) => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(stops, [Some(7)], "one STOP with the real exit code");

        drop(blocked);
        assert_eq!(fixture.wait_for_end(&handle).await, 7);
        std::fs::remove_file(fixture.folder().join("go")).expect("remove end file");
        assert_eq!(fixture.entries(), before);
        assert_eq!(fixture.journals(), 0);
    }

    #[tokio::test]
    async fn folders_bound_through_a_junction_keep_the_object_of_their_grant() {
        use super::super::acl_transaction::make_junction;
        for below_the_link in [false, true] {
            let fixture = DetachedFixture::new();
            let root = fixture.files.path();
            let real_parent = root.join("real");
            let real = real_parent.join("work");
            let other_parent = root.join("other");
            let other = other_parent.join("work");
            for folder in [&real, &other] {
                std::fs::create_dir_all(folder).expect("create folder");
            }
            let link = root.join("link");
            let point_link_to = |parent: &std::path::Path| {
                let _ = std::fs::remove_dir(&link);
                make_junction(&link, &if below_the_link { parent.to_path_buf() } else { parent.join("work") });
            };
            let bound = if below_the_link { link.join("work") } else { link.clone() };
            let before = (access_entries(&real), access_entries(&other));
            let spec = |cmd: &[&str]| {
                let mut spec = fixture.spec(cmd);
                spec.binds = vec![BindSpec {
                    host_path: bound.clone(),
                    guest_path: PathBuf::from("C:/handshake/work"),
                    mode: BindMode::ReadWrite,
                }];
                spec
            };
            let start = || {
                spawn_windows_native_process_with(
                    spec(&[&system_cmd(), "/D", "/C", ENDLESS]),
                    rappct::supports_lpac().is_ok(),
                    fixture.processes.clone(),
                    fixture.begin(),
                )
                .expect("a folder behind a junction can be bound")
            };

            // The end of the process withdraws from the folder of the grant.
            point_link_to(&real_parent);
            let handle = start();
            assert!(names_sid(&access_entries(&real), &package_sid(&handle)));
            point_link_to(&other_parent);
            fixture.stop(&handle).await;
            assert_eq!((access_entries(&real), access_entries(&other)), before);

            // So does the recovery of an interrupted run.
            point_link_to(&real_parent);
            let id = format!("handshake.mt046.{}", uuid::Uuid::now_v7().simple());
            let targets = acl_grant_targets(&spec(&[]).binds, None).expect("grant targets");
            let mut interrupted = (fixture.begin())(id, targets).expect("begin interrupted run");
            interrupted.create_profile("Handshake interrupted run test", None).expect("profile");
            interrupted.grant_all().expect("grant interrupted run");
            interrupted.abandon_as_after_crash();
            assert_ne!(access_entries(&real), before.0);
            point_link_to(&other_parent);
            let handle = start();
            assert_eq!(access_entries(&real), before.0, "recovered at the object of the grant");
            fixture.stop(&handle).await;
            assert_eq!((access_entries(&real), access_entries(&other)), before);
            assert_eq!(fixture.journals(), 0);
        }
    }

    /// An attached start with its own gate and journal folder.
    struct AttachedFixture {
        journal_root: tempfile::TempDir,
        files: tempfile::TempDir,
        gate: &'static StartupGate,
    }

    type Started = Result<Box<dyn AttachedSandboxProcess>, OwnedAttachedSpawnError>;

    impl AttachedFixture {
        fn new() -> Self {
            Self {
                journal_root: tempfile::tempdir().expect("create journal root"),
                files: tempfile::tempdir().expect("create files root"),
                gate: Box::leak(Box::new(StartupGate::new())),
            }
        }

        fn journals(&self) -> usize {
            std::fs::read_dir(self.journal_root.path())
                .expect("read journal root")
                .map(|entry| entry.expect("journal entry").path())
                .filter(|path| path.extension() == Some(std::ffi::OsStr::new("json")))
                .count()
        }

        async fn start(
            &self,
            limit: Duration,
            ephemeral_root: Option<PathBuf>,
            start: impl FnOnce(
                    &AtomicU8,
                    Arc<StartupCancellation>,
                    &mut AttachedStartupOwnership,
                ) -> Result<(), SandboxAdapterError>
                + Send
                + 'static,
        ) -> Started {
            let (adapter_id, adapter_capabilities) = native_adapter();
            let mut spec = canonical_attached_spec();
            spec.ephemeral_cleanup_paths = ephemeral_root.into_iter().collect();
            let entered = Instant::now();
            let request = AttachedStartRequest {
                adapter_id,
                adapter_capabilities,
                ephemeral_cleanup: AttachedEphemeralPathGuard::take_from(&mut spec),
                baseline_bindings: None,
                cancel: crate::model_runtime::CancellationToken::new(),
                entered,
                limit: entered + limit,
                post_resume_patience: Duration::from_millis(200),
            };
            run_attached_start(self.gate, request, start).await
        }

        /// A start that creates nothing; it proves that the gate admits the next start.
        async fn assert_next_start_is_admitted(&self) {
            let error = before_spawn(
                self.start(Duration::from_secs(20), None, |_, _, _| Err(spawn_failed("was admitted")))
                    .await,
            );
            assert!(error.contains("was admitted"), "{error}");
        }

        async fn assert_everything_ends(&self) {
            for _ in 0..400 {
                if self.journals() == 0 {
                    return self.assert_next_start_is_admitted().await;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("the jail was not cleaned up");
        }
    }

    fn before_spawn(started: Started) -> String {
        match started {
            Err(OwnedAttachedSpawnError::BeforeSpawn(error)) => error.to_string(),
            Err(OwnedAttachedSpawnError::AfterSpawn { error, .. }) => panic!("a child: {error}"),
            Err(OwnedAttachedSpawnError::Unsettled { error, .. }) => panic!("open: {error}"),
            Ok(_) => panic!("the start succeeded"),
        }
    }

    fn unsettled(started: Started) -> (String, AttachedStartSettlement) {
        match started {
            Err(OwnedAttachedSpawnError::Unsettled { error, settlement, .. }) => {
                (error.to_string(), settlement)
            }
            Err(OwnedAttachedSpawnError::BeforeSpawn(error)) => panic!("no child: {error}"),
            Err(OwnedAttachedSpawnError::AfterSpawn { error, .. }) => panic!("a child: {error}"),
            Ok(_) => panic!("the start succeeded"),
        }
    }

    /// A real jailed `cmd.exe` without bound folders.
    fn launch_in_jail(
        journal_root: PathBuf,
        command: &str,
        cancellation: Arc<StartupCancellation>,
        ownership: &mut AttachedStartupOwnership,
    ) -> Result<(), SandboxAdapterError> {
        let id = format!("handshake.native.attached.{}", uuid::Uuid::now_v7().simple());
        let transaction = AppContainerAclTransaction::begin_at(
            journal_root,
            id.clone(),
            Vec::new(),
            AclLockWait::CLEANUP,
        )
        .map_err(spawn_failed)?;
        ownership.internal_id = Some(id);
        let transaction = ownership.acl_transaction.insert(transaction);
        transaction.create_profile("Handshake attached start test", Some("Handshake attached start test")).map_err(spawn_failed)?;
        let mut builder = rappct::SecurityCapabilitiesBuilder::new(
            &transaction.profile().map_err(spawn_failed)?.sid,
        );
        if rappct::supports_lpac().is_ok() {
            builder = builder.with_lpac_defaults().lpac(true);
        }
        launch_restricted_appcontainer_into(
            &builder.build().map_err(spawn_failed)?,
            WindowsNativeLaunchOptions {
                exe: PathBuf::from(system_cmd()),
                args: vec!["/D".to_string(), "/C".to_string(), command.to_string()],
                cwd: PathBuf::from(system_cmd()).parent().map(PathBuf::from),
                env: None,
                job_limits: job_limits(&ResourceLimits::default()),
                startup_timeout: None,
                startup_cancellation: Some(cancellation),
            },
            &mut ownership.child,
        )
        .map_err(spawn_failed)
    }

    #[tokio::test]
    async fn hanging_attached_start_answers_at_its_limit_and_names_itself_to_the_next_start() {
        let fixture = AttachedFixture::new();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let begun = Instant::now();
        let folder = fixture.files.path().to_path_buf();
        let started = fixture
            .start(Duration::from_millis(300), None, move |stage, _, _| {
                super::super::acl_transaction::set_acl_grant_stage_detail("test grant", &folder);
                stage.store(ATTACHED_STARTUP_STAGE_ACL_GRANTS, Ordering::Release);
                let _ = released.recv();
                Err(spawn_failed("late failure"))
            })
            .await;
        assert!(matches!(
            &started,
            Err(OwnedAttachedSpawnError::Unsettled { step: "ACL grant application", .. })
        ));
        let (error, settlement) = unsettled(started);
        assert!(begun.elapsed() < Duration::from_secs(5), "{:?}", begun.elapsed());
        assert!(
            error.contains("exceeded startup deadline of 300 ms during ACL grant application ("),
            "{error}"
        );
        assert!(error.contains("not proven ended"), "{error}");

        let error = before_spawn(
            fixture
                .start(Duration::from_millis(200), None, |_, _, _| Err(spawn_failed("was admitted")))
                .await,
        );
        assert!(error.contains("200 ms deadline while waiting for bounded"), "{error}");
        // The open start may belong to somebody else: its bare step, and no folder.
        let (_, open) = error.split_once("; an earlier start is open for ").expect("the open start");
        assert!(open.ends_with(" s, step: ACL grant application"), "{error}");
        assert!(!error.contains(&*fixture.files.path().to_string_lossy()), "{error}");

        release.send(()).expect("end the hanging start");
        assert!(matches!(settlement.await, Some(SettledAttachedStart::NoChild)));
        fixture.assert_next_start_is_admitted().await;
    }

    #[tokio::test]
    async fn late_attached_child_is_ended_before_the_next_start() {
        for waits_for_the_end in [true, false] {
            let fixture = AttachedFixture::new();
            let journal_root = fixture.journal_root.path().to_path_buf();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let limit = Duration::from_secs(5);
            let (error, settlement) = unsettled(
                fixture
                    .start(limit, None, move |_, cancellation, ownership| {
                        launch_in_jail(journal_root, ENDLESS, cancellation, ownership)?;
                        let _ = released.recv();
                        Ok(())
                    })
                    .await,
            );
            assert!(error.contains("5000 ms after resume"), "{error}");
            assert_eq!(fixture.gate.permits.available_permits(), 0, "the child may still run");

            if !waits_for_the_end {
                drop(settlement);
                release.send(()).expect("end the hanging start");
                fixture.assert_everything_ends().await;
                continue;
            }
            release.send(()).expect("end the hanging start");
            let Some(SettledAttachedStart::Ended(mut process)) = settlement.await else {
                panic!("a child was created");
            };
            fixture.assert_next_start_is_admitted().await;
            // The handles are still open, so the ended process can still be identified.
            assert!(
                crate::sandbox::handshake_native::process_creation_time_100ns(process.pid())
                    .expect("read creation time of the ended child")
                    > 0
            );
            let outcome = process
                .terminate_tree_and_wait_with_timeout(Duration::from_secs(20))
                .expect("clean up the ended child");
            assert!(outcome.killed);
            assert_eq!(fixture.journals(), 0);
        }
    }

    #[tokio::test]
    async fn lost_start_worker_is_never_reported_as_no_child() {
        let (answer, answered) = tokio::sync::oneshot::channel();
        drop(answer);
        assert!(settle_attached_start(answered).await.is_none());
    }

    #[tokio::test]
    async fn failing_attached_cleanup_goes_on_in_the_background_and_blocks_no_start() {
        for dropped in [false, true] {
            let fixture = AttachedFixture::new();
            let journal_root = fixture.journal_root.path().to_path_buf();
            let ephemeral_root = fixture.files.path().join("ephemeral");
            std::fs::create_dir(&ephemeral_root).expect("create ephemeral folder");
            std::fs::write(ephemeral_root.join("used.txt"), b"used").expect("write file");
            let blocked = open_without_delete_sharing(&ephemeral_root.join("used.txt"));
            let mut process = fixture
                .start(
                    Duration::from_secs(20),
                    Some(ephemeral_root.clone()),
                    move |_, cancellation, ownership| {
                        launch_in_jail(journal_root, ENDLESS, cancellation, ownership)
                    },
                )
                .await
                .unwrap_or_else(|_| panic!("start a jailed process"));
            fixture.assert_next_start_is_admitted().await;

            let begun = Instant::now();
            if !dropped {
                for limit in [Duration::from_secs(5), Duration::ZERO] {
                    let outcome = process
                        .terminate_tree_and_wait_with_timeout(limit)
                        .expect("the end does not depend on the clean-up");
                    assert!(outcome.killed);
                }
            }
            drop(process);
            assert!(begun.elapsed() < Duration::from_secs(15), "{:?}", begun.elapsed());
            assert!(ephemeral_root.exists());
            fixture.assert_next_start_is_admitted().await;

            drop(blocked);
            for _ in 0..400 {
                if !ephemeral_root.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(!ephemeral_root.exists(), "the background owner goes on");
            fixture.assert_everything_ends().await;
        }
    }

    #[tokio::test]
    async fn finished_attached_run_answers_while_another_change_holds_the_lock() {
        let fixture = AttachedFixture::new();
        let journal_root = fixture.journal_root.path().to_path_buf();
        let ephemeral_root = fixture.files.path().join("ephemeral");
        std::fs::create_dir(&ephemeral_root).expect("create ephemeral folder");
        let mut process = fixture
            .start(
                Duration::from_secs(20),
                Some(ephemeral_root.clone()),
                move |_, cancellation, ownership| {
                    launch_in_jail(journal_root, "exit 7", cancellation, ownership)
                },
            )
            .await
            .unwrap_or_else(|_| panic!("start a jailed process"));
        while process.try_wait().expect("observe the run").is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The call of the CLI bridge, whose own limit is five seconds; the lock is held longer.
        super::super::acl_transaction::while_acl_changes_are_locked(fixture.journal_root.path(), || {
            let status = process.terminate_tree_and_wait().expect("the run has ended");
            assert_eq!(status.code(), Some(7));
            assert_eq!(fixture.journals(), 1, "the rights are still open");
            assert!(!ephemeral_root.exists(), "the folder does not wait for the rights");
        });
        fixture.assert_everything_ends().await;
    }

    #[test]
    fn clean_up_names_every_failure() {
        let files = tempfile::tempdir().expect("create files root");
        let journals = tempfile::tempdir().expect("create journal root");
        let ephemeral_root = files.path().join("ephemeral");
        std::fs::create_dir(&ephemeral_root).expect("create ephemeral folder");
        std::fs::write(ephemeral_root.join("used.txt"), b"used").expect("write file");
        let used = open_without_delete_sharing(&ephemeral_root.join("used.txt"));
        let mut spec = canonical_attached_spec();
        spec.ephemeral_cleanup_paths = vec![ephemeral_root.clone()];
        let transaction = AppContainerAclTransaction::begin_at(
            journals.path().to_path_buf(),
            format!("handshake.mt046.{}", uuid::Uuid::now_v7().simple()),
            Vec::new(),
            AclLockWait::CLEANUP,
        )
        .expect("begin");
        let mut remains = JailRemains {
            child: None,
            admission: None,
            acl_transaction: Some(transaction),
            ephemeral_cleanup: AttachedEphemeralPathGuard::take_from(&mut spec),
        };
        let journal = block_only_journal(journals.path());
        let error = remains.clean_up(AclLockWait::CLEANUP).expect_err("both are in use");
        assert!(error.contains("ACL cleanup") && error.contains("ephemeral data-root"), "{error}");
        drop((used, journal));
        remains.clean_up(AclLockWait::CLEANUP).expect("clean up");
        assert!(!ephemeral_root.exists());
    }

    #[tokio::test]
    async fn detached_start_without_its_caller_leaves_no_process() {
        let fixture = DetachedFixture::new();
        let before = fixture.entries();
        for received in [false, true] {
            let handle = fixture.spawn(&[&system_cmd(), "/D", "/C", ENDLESS]).expect("start");
            let started = UnclaimedProcess::new(handle.clone(), fixture.processes.clone());
            if received {
                started.claim();
                tokio::time::sleep(Duration::from_millis(200)).await;
                let status = fixture.adapter.status(&handle).await.expect("query status");
                assert_eq!(status, ProcessStatus::Running);
                fixture.stop(&handle).await;
            } else {
                drop(started);
                fixture.wait_for_end(&handle).await;
            }
        }
        assert_eq!(fixture.entries(), before);
    }

    #[tokio::test]
    async fn stop_is_acknowledged_only_after_the_whole_tree_has_ended() {
        let fixture = DetachedFixture::new();
        // Inside an AppContainer cmd.exe refuses a program that it calls directly, with "Access
        // is denied."; the same program starts through `start`, which /wait keeps in the tree.
        let next = format!("start /b /wait {} /D /C", system_cmd());
        let nested = format!("{next} {next} {ENDLESS}");
        for _ in 0..5 {
            let handle = fixture.spawn(&[&system_cmd(), "/D", "/C", &nested]).expect("start");
            tokio::time::sleep(Duration::from_millis(200)).await;
            let process = fixture.adapter.process_for_handle(&handle).expect("known process");
            if process.tree_ended().expect("observe the running tree") {
                let code = fixture.wait_for_end(&handle).await;
                // One run tells which start of the tree fails, and with which words.
                let cmd = system_cmd();
                let mut report = fixture.observe(&[&cmd, "/D", "/C", &nested]);
                for command in [
                    "echo first".to_string(),
                    format!("{next} echo second"),
                    format!("{next} {next} echo third"),
                    format!("{cmd} /D /C echo called directly"),
                ] {
                    let with_code = format!("{command} & echo errorlevel=!errorlevel!");
                    let seen = fixture.observe(&[&cmd, "/V:ON", "/D", "/C", &with_code]);
                    report += &format!("\n{command}: {seen}");
                }
                panic!("the tree ended before the stop, exit code {code}\n{nested}: {report}");
            }
            fixture.adapter.kill(&handle, Signal::Kill).await.expect("stop the tree");
            assert!(process.tree_ended().expect("observe the stopped tree"));
            fixture.wait_for_end(&handle).await;
        }
    }

    #[tokio::test]
    async fn unproven_end_is_an_error_and_not_an_acknowledgement() {
        let begun = Instant::now();
        let error = wait_until_ended(Duration::from_millis(50), || Ok(false))
            .await
            .expect_err("the tree still runs")
            .to_string();
        assert!(error.contains("not proven"), "{error}");
        assert!(begun.elapsed() < Duration::from_secs(5));

        let looks = std::cell::Cell::new(0);
        wait_until_ended(Duration::from_secs(20), || {
            looks.set(looks.get() + 1);
            Ok(looks.get() == 3)
        })
        .await
        .expect("the tree has ended");
        assert_eq!(looks.get(), 3);
    }

    #[tokio::test]
    async fn long_healthy_run_is_no_failure_of_the_observation() {
        let fixture = AttachedFixture::new();
        let journal_root = fixture.journal_root.path().to_path_buf();
        let (observed, observation) = std::sync::mpsc::channel();
        let started = fixture
            .start(Duration::from_secs(20), None, move |_, cancellation, ownership| {
                launch_in_jail(journal_root, ENDLESS, cancellation, ownership)?;
                let child = ownership.child.as_mut().expect("created child");
                let _ = observed.send(child.wait_root_within(Some(Duration::from_millis(50))));
                Ok(())
            })
            .await;
        drop(started.unwrap_or_else(|_| panic!("start a jailed process")));
        assert_eq!(observation.recv().expect("one observation"), Ok(None));
        fixture.assert_everything_ends().await;
    }
}
