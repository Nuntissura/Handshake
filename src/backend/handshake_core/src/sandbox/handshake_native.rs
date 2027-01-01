use std::path::PathBuf;

#[cfg(target_os = "windows")]
use std::io;

use async_trait::async_trait;
#[cfg(target_os = "windows")]
use sha2::{Digest, Sha256};

#[cfg(target_os = "windows")]
use crate::sandbox::windows_native_jail_target_capabilities;
use crate::sandbox::{
    AdapterCapabilities, AdapterId, AttachedEphemeralPathGuard, AttachedNetworkMode,
    AttachedProcessSpec, AttachedSandboxProcess, AttachedStdioContract, AttachedStdioMode, BindMode, Command,
    DetachedProcessIdentity, ExecResult, IsolationTier, NetPolicy, ProcessHandle, ProcessSpec,
    ProcessStatus, SandboxAdapter, SandboxAdapterError, Signal, ThroughputClass,
};
#[cfg(not(target_os = "windows"))]
use crate::sandbox::{GpuPassthrough, IsolationStrength};

pub const HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID: &str = "handshake_native";

pub use handshake_runtime_instance::process_creation_time_100ns;

/// Default Handshake-managed Tier-1 process jail.
///
/// Windows is the first supported host: attached children are launched through
/// rappct AppContainer + Restricted Token + creation-time Job Object. Other
/// hosts fail closed until they have an equally real Tier-1 implementation.
#[derive(Debug, Clone, Default)]
pub struct HandshakeNativeSandboxAdapter {
    baseline_bindings: Option<crate::sandbox::adapter::AttachedBaselineBindings>,
}

impl HandshakeNativeSandboxAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Filesystem work: call outside the Preferences gate. Hash configured
    /// content through the returned lease before publishing this adapter.
    pub fn capture_baseline_bindings(paths: &[PathBuf])
        -> Result<crate::sandbox::adapter::AttachedBaselineBindings, SandboxAdapterError>
    {
        #[cfg(target_os = "windows")]
        {
            crate::sandbox::windows_native_jail::adapter::capture_baseline_bindings(paths)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = paths;
            Err(SandboxAdapterError::AttachedOperationUnsupported {
                operation: "capture_baseline_bindings requires Windows".into(),
            })
        }
    }

    pub fn with_baseline_bindings(bindings: crate::sandbox::adapter::AttachedBaselineBindings) -> Self {
        Self { baseline_bindings: Some(bindings) }
    }

    fn adapter_id() -> AdapterId {
        AdapterId::new(HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID)
    }

    fn unavailable(reason: impl Into<String>) -> SandboxAdapterError {
        SandboxAdapterError::AdapterUnavailable {
            adapter_id: Self::adapter_id(),
            reason: reason.into(),
        }
    }

    fn unsupported(operation: &str) -> SandboxAdapterError {
        SandboxAdapterError::SpawnFailed {
            adapter_id: Self::adapter_id(),
            reason: format!(
                "HandshakeNativeSandboxAdapter {operation} is unavailable through detached handles; use spawn_attached"
            ),
        }
    }

    async fn spawn_attached_owned(
        &self,
        spec: AttachedProcessSpec,
        stdin: AttachedStdioMode,
        ephemeral_cleanup: AttachedEphemeralPathGuard,
    ) -> Result<Box<dyn AttachedSandboxProcess>, SandboxAdapterError> {
        if spec.requested_isolation_tier != IsolationTier::Tier1Container {
            return Err(SandboxAdapterError::SpawnFailed {
                adapter_id: Self::adapter_id(),
                reason: format!(
                    "Handshake-native attached execution requires Tier1Container, requested {:?}",
                    spec.requested_isolation_tier
                ),
            });
        }
        if spec.trust_class.min_isolation_tier().rank() > IsolationTier::Tier1Container.rank() {
            return Err(SandboxAdapterError::SpawnFailed {
                adapter_id: Self::adapter_id(),
                reason: format!(
                    "trust class {:?} requires {:?}; Tier-1 execution is forbidden",
                    spec.trust_class,
                    spec.trust_class.min_isolation_tier()
                ),
            });
        }
        self.validate_attached_network_mode(spec.network_mode)?;

        #[cfg(target_os = "windows")]
        {
            crate::sandbox::windows_native_jail::adapter::spawn_handshake_native_attached(
                Self::adapter_id(),
                spec,
                stdin,
                self.capabilities(),
                ephemeral_cleanup,
                self.baseline_bindings.clone(),
            )
            .await
        }

        #[cfg(not(target_os = "windows"))]
        {
            let _ = (spec, stdin, ephemeral_cleanup);
            Err(Self::unavailable(
                "HandshakeNativeSandboxAdapter attached Tier-1 jail is currently implemented only on Windows",
            ))
        }
    }
}

#[async_trait]
impl SandboxAdapter for HandshakeNativeSandboxAdapter {
    async fn spawn(&self, _spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError> {
        Err(Self::unsupported("spawn"))
    }

    async fn spawn_attached(
        &self,
        mut spec: AttachedProcessSpec,
    ) -> Result<Box<dyn AttachedSandboxProcess>, SandboxAdapterError> {
        let ephemeral_cleanup = AttachedEphemeralPathGuard::take_from(&mut spec);
        self.spawn_attached_owned(spec, AttachedStdioMode::Null, ephemeral_cleanup).await
    }

    async fn spawn_attached_with_stdio(
        &self,
        mut spec: AttachedProcessSpec,
        stdio: AttachedStdioContract,
    ) -> Result<Box<dyn AttachedSandboxProcess>, SandboxAdapterError> {
        let ephemeral_cleanup = AttachedEphemeralPathGuard::take_from(&mut spec);
        stdio.validate_stdin_optional(Self::adapter_id())?;
        self.spawn_attached_owned(spec, stdio.stdin, ephemeral_cleanup).await
    }

    async fn spawn_attached_owned_with_stdio(
        &self, mut spec: AttachedProcessSpec, stdio: AttachedStdioContract,
        cancel: crate::model_runtime::CancellationToken, deadline: std::time::Instant,
    ) -> Result<Box<dyn AttachedSandboxProcess>, crate::sandbox::adapter::OwnedAttachedSpawnError> {
        let cleanup = AttachedEphemeralPathGuard::take_from(&mut spec);
        if let Err(error) = stdio.validate_stdin_optional(Self::adapter_id()) {
            cleanup.settle_before(deadline).await;
            return Err(crate::sandbox::adapter::OwnedAttachedSpawnError::BeforeSpawn(error));
        }
        #[cfg(target_os = "windows")]
        {
            crate::sandbox::windows_native_jail::adapter::spawn_handshake_native_attached_owned(
                Self::adapter_id(), spec, stdio.stdin, self.capabilities(), cleanup, cancel, deadline,
                self.baseline_bindings.clone(),
            ).await
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (spec, cancel);
            cleanup.settle_before(deadline).await;
            Err(crate::sandbox::adapter::OwnedAttachedSpawnError::BeforeSpawn(
                Self::unavailable("owning attached native execution requires Windows"),
            ))
        }
    }

    fn validate_attached_network_mode(
        &self,
        mode: AttachedNetworkMode,
    ) -> Result<(), SandboxAdapterError> {
        #[cfg(target_os = "windows")]
        {
            match mode {
                AttachedNetworkMode::DenyAll | AttachedNetworkMode::OutboundInternetClient => {
                    Ok(())
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = mode;
            Err(Self::unavailable(
                "no supported Tier-1 attached network boundary exists on this host",
            ))
        }
    }

    async fn exec(
        &self,
        _handle: &ProcessHandle,
        _cmd: Command,
    ) -> Result<ExecResult, SandboxAdapterError> {
        Err(Self::unsupported("exec"))
    }

    async fn fs_bind(
        &self,
        _handle: &ProcessHandle,
        _host_path: PathBuf,
        _guest_path: PathBuf,
        _mode: BindMode,
    ) -> Result<(), SandboxAdapterError> {
        Err(Self::unsupported("fs_bind"))
    }

    async fn net_policy(
        &self,
        _handle: &ProcessHandle,
        _policy: NetPolicy,
    ) -> Result<(), SandboxAdapterError> {
        Err(SandboxAdapterError::NetPolicyApplyFailed {
            adapter_id: Self::adapter_id(),
            reason: "attached network policy is immutable after AppContainer creation".to_string(),
        })
    }

    async fn kill(
        &self,
        _handle: &ProcessHandle,
        _signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        Err(Self::unsupported("kill"))
    }

    async fn reclaim_detached(
        &self,
        identity: &DetachedProcessIdentity,
        _signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        #[cfg(target_os = "windows")]
        {
            reclaim_verified_detached_process(identity, HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID).await
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = identity;
            Err(Self::unavailable(
                "crash-detached Handshake-native reclaim is implemented only on Windows",
            ))
        }
    }

    async fn status(&self, _handle: &ProcessHandle) -> Result<ProcessStatus, SandboxAdapterError> {
        Err(Self::unsupported("status"))
    }

    async fn detached_status(
        &self,
        identity: &DetachedProcessIdentity,
    ) -> Result<ProcessStatus, SandboxAdapterError> {
        #[cfg(target_os = "windows")]
        {
            verified_detached_process_status(identity, HANDSHAKE_NATIVE_SANDBOX_ADAPTER_ID).await
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = identity;
            Err(Self::unavailable(
                "crash-detached Handshake-native status is implemented only on Windows",
            ))
        }
    }

    async fn exit_code(&self, _handle: &ProcessHandle) -> Result<Option<i32>, SandboxAdapterError> {
        Err(Self::unsupported("exit_code"))
    }

    fn capabilities(&self) -> AdapterCapabilities {
        #[cfg(target_os = "windows")]
        {
            let target = windows_native_jail_target_capabilities();
            AdapterCapabilities {
                adapter_id: Self::adapter_id(),
                runtime_available: true,
                stdio_throughput_class: ThroughputClass::High,
                supports_live_token_stream: true,
                ..target
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            AdapterCapabilities {
                adapter_id: Self::adapter_id(),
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
    }
}

#[cfg(target_os = "windows")]
struct VerifiedDetachedProcessHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(target_os = "windows")]
impl Drop for VerifiedDetachedProcessHandle {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(target_os = "windows")]
fn detached_identity_error(
    identity: &DetachedProcessIdentity,
    reason: impl Into<String>,
) -> SandboxAdapterError {
    SandboxAdapterError::SpawnFailed {
        adapter_id: identity.handle.adapter_id.clone(),
        reason: format!(
            "detached process {}: {}",
            identity.process_uuid,
            reason.into()
        ),
    }
}

#[cfg(target_os = "windows")]
fn open_verified_detached_process(
    identity: &DetachedProcessIdentity,
    expected_adapter_id: &str,
) -> Result<Option<VerifiedDetachedProcessHandle>, SandboxAdapterError> {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{
            GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        },
    };

    if identity.handle.adapter_id.as_str() != expected_adapter_id {
        return Err(detached_identity_error(
            identity,
            format!("owning adapter identity does not match {expected_adapter_id}"),
        ));
    }
    let pid = identity.handle.pid.ok_or_else(|| {
        detached_identity_error(identity, "missing OS PID; PID-only reclaim is forbidden")
    })?;
    let expected_creation_time = identity.os_creation_time_100ns.ok_or_else(|| {
        detached_identity_error(
            identity,
            "missing exact OS creation-generation identity; reclaim is forbidden",
        )
    })?;
    let expected_hash = identity.executable_sha256.as_deref().ok_or_else(|| {
        detached_identity_error(
            identity,
            "missing immutable executable hash; reclaim is forbidden",
        )
    })?;

    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(87) => Ok(None),
            _ => Err(detached_identity_error(
                identity,
                format!("cannot open pid {pid}: {error}"),
            )),
        };
    }
    let process = VerifiedDetachedProcessHandle(handle);
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(process.0, &mut creation, &mut exit, &mut kernel, &mut user) } == 0
    {
        return Err(detached_identity_error(
            identity,
            format!(
                "cannot read creation identity: {}",
                io::Error::last_os_error()
            ),
        ));
    }
    let creation_time = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
    if creation_time != expected_creation_time {
        return Err(detached_identity_error(
            identity,
            "PID creation generation does not match durable launch identity",
        ));
    }

    let mut path = vec![0u16; 32_768];
    let mut path_len = path.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process.0, 0, path.as_mut_ptr(), &mut path_len) } == 0 {
        return Err(detached_identity_error(
            identity,
            format!(
                "cannot read executable identity: {}",
                io::Error::last_os_error()
            ),
        ));
    }
    path.truncate(path_len as usize);
    let executable = PathBuf::from(String::from_utf16(&path).map_err(|error| {
        detached_identity_error(identity, format!("invalid executable path: {error}"))
    })?);
    let actual_hash = Sha256::digest(std::fs::read(&executable).map_err(|error| {
        detached_identity_error(
            identity,
            format!("cannot hash executable {}: {error}", executable.display()),
        )
    })?);
    if !hex::encode(actual_hash).eq_ignore_ascii_case(expected_hash) {
        return Err(detached_identity_error(
            identity,
            "executable hash does not match durable launch identity",
        ));
    }
    Ok(Some(process))
}

#[cfg(target_os = "windows")]
fn terminate_verified_detached_process(
    identity: &DetachedProcessIdentity,
    expected_adapter_id: &str,
) -> Result<(), SandboxAdapterError> {
    use windows_sys::Win32::{
        Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{TerminateProcess, WaitForSingleObject},
    };

    let Some(process) = open_verified_detached_process(identity, expected_adapter_id)? else {
        return Ok(());
    };
    if unsafe { TerminateProcess(process.0, 1) } == 0 {
        return Err(detached_identity_error(
            identity,
            format!("TerminateProcess failed: {}", io::Error::last_os_error()),
        ));
    }
    match unsafe { WaitForSingleObject(process.0, 5_000) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(detached_identity_error(
            identity,
            "process did not terminate within 5000ms",
        )),
        result => Err(detached_identity_error(
            identity,
            format!(
                "process wait failed with result {result}: {}",
                io::Error::last_os_error()
            ),
        )),
    }
}

/// Execute exact-generation host-process reclaim on a blocking worker while
/// preserving the adapter id as part of the durable ownership decision.
#[cfg(target_os = "windows")]
pub(crate) async fn reclaim_verified_detached_process(
    identity: &DetachedProcessIdentity,
    expected_adapter_id: &'static str,
) -> Result<(), SandboxAdapterError> {
    let identity = identity.clone();
    tokio::task::spawn_blocking(move || {
        terminate_verified_detached_process(&identity, expected_adapter_id)
    })
    .await
    .map_err(|error| SandboxAdapterError::SpawnFailed {
        adapter_id: identity_adapter_id(expected_adapter_id),
        reason: format!("detached reclaim worker failed to join: {error}"),
    })?
}

#[cfg(target_os = "windows")]
pub(crate) async fn verified_detached_process_status(
    identity: &DetachedProcessIdentity,
    expected_adapter_id: &'static str,
) -> Result<ProcessStatus, SandboxAdapterError> {
    let identity = identity.clone();
    let running = tokio::task::spawn_blocking(move || {
        open_verified_detached_process(&identity, expected_adapter_id)
            .map(|process| process.is_some())
    })
    .await
    .map_err(|error| SandboxAdapterError::SpawnFailed {
        adapter_id: identity_adapter_id(expected_adapter_id),
        reason: format!("detached status worker failed to join: {error}"),
    })??;
    match running {
        true => Ok(ProcessStatus::Running),
        false => Ok(ProcessStatus::Exited { code: 0 }),
    }
}

#[cfg(target_os = "windows")]
fn identity_adapter_id(value: &str) -> AdapterId {
    AdapterId::new(value)
}
