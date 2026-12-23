use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::Utc;
use uuid::Uuid;

use super::kernel_003_bridge::{
    docker_exec_args, docker_run_args, parse_docker_exit_code, parse_docker_status,
    run_docker_command, DockerCliOutput,
};
use crate::sandbox::{
    AdapterCapabilities, AdapterId, BindMode, Command, DetachedProcessIdentity, ExecResult,
    GpuPassthrough, IsolationStrength, IsolationTier, NetPolicy, ProcessHandle, ProcessSpec, ProcessStatus,
    RestartCleanupOutcome, SandboxAdapter, SandboxAdapterError, Signal, ThroughputClass,
    DOCKER_ADAPTER_ID,
};

const GPU_PROBE_CACHE_TTL: Duration = Duration::from_secs(60);
pub(super) const DOCKER_PROCESS_OWNER_LABEL: &str = "io.handshake.process-id";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerConfig {
    docker_exe: PathBuf,
    command_timeout_ms: u64,
}

impl DockerConfig {
    pub fn new(docker_exe: impl Into<PathBuf>) -> Self {
        Self {
            docker_exe: docker_exe.into(),
            command_timeout_ms: 30_000,
        }
    }

    pub fn docker_exe(&self) -> &Path {
        &self.docker_exe
    }

    pub fn command_timeout_ms(&self) -> u64 {
        self.command_timeout_ms
    }

    pub fn with_command_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.command_timeout_ms = timeout_ms;
        self
    }
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self::new("docker")
    }
}

#[derive(Debug, Clone)]
pub struct DockerAdapter {
    config: DockerConfig,
    gpu_cache: Arc<Mutex<DockerGpuProbeCache>>,
}

impl DockerAdapter {
    pub async fn try_new(config: DockerConfig) -> Result<Self, SandboxAdapterError> {
        verify_docker_available(&config).await?;
        let gpu_passthrough = probe_gpu_passthrough(&config).await;
        Ok(Self {
            config,
            gpu_cache: Arc::new(Mutex::new(DockerGpuProbeCache::new(gpu_passthrough))),
        })
    }

    pub fn with_config_and_gpu_for_tests(
        config: DockerConfig,
        gpu_passthrough: GpuPassthrough,
    ) -> Self {
        Self {
            config,
            gpu_cache: Arc::new(Mutex::new(DockerGpuProbeCache::new(gpu_passthrough))),
        }
    }

    pub fn config(&self) -> &DockerConfig {
        &self.config
    }

    pub fn kill_args(container_id: &str, signal: Signal) -> Vec<String> {
        match signal {
            Signal::Term => vec![
                "stop".to_string(),
                "--timeout".to_string(),
                "10".to_string(),
                container_id.to_string(),
            ],
            Signal::Kill => signal_kill_args(container_id, "KILL"),
            Signal::Int => signal_kill_args(container_id, "INT"),
        }
    }

    fn restart_cleanup_args(container_id: &str) -> Option<Vec<String>> {
        if !is_valid_durable_container_id(container_id) {
            return None;
        }
        Some(vec![
            "rm".to_string(),
            "--force".to_string(),
            container_id.to_string(),
        ])
    }

    fn restart_owner_inspect_args(container_id: &str) -> Vec<String> {
        vec![
            "inspect".to_string(),
            "--format".to_string(),
            format!("{{{{ index .Config.Labels \"{DOCKER_PROCESS_OWNER_LABEL}\" }}}}"),
            container_id.to_string(),
        ]
    }

    fn ensure_handle(&self, handle: &ProcessHandle) -> Result<(), SandboxAdapterError> {
        if handle.adapter_id != AdapterId::new(DOCKER_ADAPTER_ID) {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        Ok(())
    }

    async fn ensure_runtime_available(&self) -> Result<(), SandboxAdapterError> {
        verify_docker_available(&self.config).await
    }
}

#[async_trait]
impl SandboxAdapter for DockerAdapter {
    async fn spawn(&self, spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError> {
        self.ensure_runtime_available().await?;
        let process_id = Uuid::now_v7();
        let container_name = durable_container_owner(process_id);
        let args = docker_run_args(&spec, &container_name)?;
        let output = run_docker_command(
            &self.config,
            &args,
            None,
            Some(self.config.command_timeout_ms()),
        )
        .await?;
        if output.exit_code != 0 {
            return Err(spawn_failed(format!(
                "docker run failed: {}",
                output.stderr_text()
            )));
        }
        let container_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !is_valid_durable_container_id(&container_id) {
            return Err(spawn_failed(
                "docker run did not return a full lowercase container id",
            ));
        }
        Ok(ProcessHandle {
            id: process_id,
            adapter_id: AdapterId::new(DOCKER_ADAPTER_ID),
            pid: None,
            sandbox_internal_id: container_id,
            spawned_at_utc: Utc::now(),
        })
    }

    async fn exec(
        &self,
        handle: &ProcessHandle,
        cmd: Command,
    ) -> Result<ExecResult, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let args = docker_exec_args(&handle.sandbox_internal_id, &cmd)?;
        let output = run_docker_command(
            &self.config,
            &args,
            cmd.stdin.clone(),
            cmd.timeout_ms.or(Some(self.config.command_timeout_ms())),
        )
        .await?;
        Ok(ExecResult {
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
            duration_ms: output.duration_ms,
        })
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
            "post-spawn fs_bind unsupported on Docker; declare in ProcessSpec.binds",
        ))
    }

    async fn copy_in(
        &self,
        handle: &ProcessHandle,
        host_path: PathBuf,
        guest_path: PathBuf,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let args = vec![
            "cp".to_string(),
            host_path.to_string_lossy().to_string(),
            format!(
                "{}:{}",
                handle.sandbox_internal_id,
                guest_path.to_string_lossy()
            ),
        ];
        let output = run_docker_command(
            &self.config,
            &args,
            None,
            Some(self.config.command_timeout_ms()),
        )
        .await?;
        if output.exit_code != 0 {
            return Err(SandboxAdapterError::CopyFailed {
                adapter_id: AdapterId::new(DOCKER_ADAPTER_ID),
                reason: output.stderr_text(),
            });
        }
        Ok(())
    }

    async fn copy_out(
        &self,
        handle: &ProcessHandle,
        guest_path: PathBuf,
        host_path: PathBuf,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let args = vec![
            "cp".to_string(),
            format!(
                "{}:{}",
                handle.sandbox_internal_id,
                guest_path.to_string_lossy()
            ),
            host_path.to_string_lossy().to_string(),
        ];
        let output = run_docker_command(
            &self.config,
            &args,
            None,
            Some(self.config.command_timeout_ms()),
        )
        .await?;
        if output.exit_code != 0 {
            return Err(SandboxAdapterError::CopyFailed {
                adapter_id: AdapterId::new(DOCKER_ADAPTER_ID),
                reason: output.stderr_text(),
            });
        }
        Ok(())
    }

    async fn net_policy(
        &self,
        handle: &ProcessHandle,
        policy: NetPolicy,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        match policy {
            NetPolicy::DenyAll => {
                let args = vec![
                    "network".to_string(),
                    "disconnect".to_string(),
                    "--force".to_string(),
                    "bridge".to_string(),
                    handle.sandbox_internal_id.clone(),
                ];
                let output = run_docker_command(
                    &self.config,
                    &args,
                    None,
                    Some(self.config.command_timeout_ms()),
                )
                .await?;
                if output.exit_code == 0 {
                    Ok(())
                } else {
                    Err(net_policy_failed(output.stderr_text()))
                }
            }
            NetPolicy::LoopbackOnly | NetPolicy::Allowlist(_) | NetPolicy::HostInherited => Err(net_policy_failed(
                "post-spawn Docker net_policy changes are not supported yet; declare the network policy before spawn in ProcessSpec.net_policy",
            )),
        }
    }

    /// `Ok` proves the end. The accepted signal alone does not, but `rm --force` then ends a
    /// container that still runs, and fails when that is not possible (moby v28.0.0,
    /// daemon/delete.go, daemon/kill.go). It also follows a refused signal, because Docker
    /// refuses to signal a container that has already ended.
    async fn kill(
        &self,
        handle: &ProcessHandle,
        signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let args = Self::kill_args(&handle.sandbox_internal_id, signal);
        let output = run_docker_command(
            &self.config,
            &args,
            None,
            Some(self.config.command_timeout_ms()),
        )
        .await?;
        let rm_args = vec![
            "rm".to_string(),
            "--force".to_string(),
            handle.sandbox_internal_id.clone(),
        ];
        let cleanup = run_docker_command(
            &self.config,
            &rm_args,
            None,
            Some(self.config.command_timeout_ms()),
        )
        .await?;
        removal_proves_the_end(&handle.sandbox_internal_id, &output, &cleanup)
    }

    /// A container that is missing or dead has ended, so there is nothing to kill.
    async fn reclaim_detached(
        &self,
        identity: &DetachedProcessIdentity,
        signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        if self.status(&identity.handle).await? == ProcessStatus::Ended {
            return Ok(());
        }
        self.kill(&identity.handle, signal).await
    }

    async fn cleanup_after_restart(
        &self,
        handle: &ProcessHandle,
    ) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        if !is_valid_durable_container_id(&handle.sandbox_internal_id) {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        let inspect_args = Self::restart_owner_inspect_args(&handle.sandbox_internal_id);
        let inspection = run_docker_command(
            &self.config,
            &inspect_args,
            None,
            Some(self.config.command_timeout_ms()),
        )
        .await?;
        if inspection.exit_code != 0 {
            let detail = inspection.stderr_text();
            if restart_cleanup_target_absent(&detail) {
                return Ok(RestartCleanupOutcome::AlreadyAbsent);
            }
            return Err(spawn_failed(format!(
                "docker restart ownership inspection failed for durable container {}: {detail}",
                handle.sandbox_internal_id
            )));
        }
        if !restart_owner_matches(handle.id, &inspection.stdout) {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        let rm_args = Self::restart_cleanup_args(&handle.sandbox_internal_id).ok_or(
            SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            },
        )?;
        let cleanup = run_docker_command(
            &self.config,
            &rm_args,
            None,
            Some(self.config.command_timeout_ms()),
        )
        .await?;
        if cleanup.exit_code == 0 {
            return Ok(RestartCleanupOutcome::Terminated);
        }
        let detail = cleanup.stderr_text();
        if restart_cleanup_target_absent(&detail) {
            return Ok(RestartCleanupOutcome::AlreadyAbsent);
        }
        Err(spawn_failed(format!(
            "docker restart cleanup failed for durable container {}: {detail}",
            handle.sandbox_internal_id
        )))
    }

    async fn status(&self, handle: &ProcessHandle) -> Result<ProcessStatus, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let status_args = vec![
            "inspect".to_string(),
            "--format".to_string(),
            "{{.State.Status}}".to_string(),
            handle.sandbox_internal_id.clone(),
        ];
        let status = run_docker_command(
            &self.config,
            &status_args,
            None,
            Some(self.config.command_timeout_ms()),
        )
        .await?;
        if status.exit_code != 0 {
            return status_of_failed_inspect(&handle.sandbox_internal_id, &status.stderr_text());
        }
        let state = String::from_utf8_lossy(&status.stdout);
        if inspected_state_proves_the_end(&state) {
            return Ok(ProcessStatus::Ended);
        }
        let exit_code = self.exit_code(handle).await?;
        Ok(parse_docker_status(&state, exit_code))
    }

    async fn exit_code(&self, handle: &ProcessHandle) -> Result<Option<i32>, SandboxAdapterError> {
        self.ensure_handle(handle)?;
        let args = vec![
            "inspect".to_string(),
            "--format".to_string(),
            "{{.State.ExitCode}}".to_string(),
            handle.sandbox_internal_id.clone(),
        ];
        let output = run_docker_command(
            &self.config,
            &args,
            None,
            Some(self.config.command_timeout_ms()),
        )
        .await?;
        if output.exit_code != 0 {
            return Err(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            });
        }
        parse_docker_exit_code(&String::from_utf8_lossy(&output.stdout))
    }

    fn capabilities(&self) -> AdapterCapabilities {
        let gpu_passthrough = self
            .gpu_cache
            .lock()
            .map(|cache| {
                let _ = cache.is_fresh();
                cache.value()
            })
            .unwrap_or(GpuPassthrough::None);
        AdapterCapabilities {
            adapter_id: AdapterId::new(DOCKER_ADAPTER_ID),
            runtime_available: true,
            filesystem_isolation_strength: IsolationStrength::Strong,
            network_isolation_strength: IsolationStrength::Strong,
            gpu_passthrough,
            stdio_throughput_class: ThroughputClass::High,
            win32_native_fidelity: false,
            cross_machine_portable: true,
            isolation_tier: IsolationTier::Tier1Container,
            requires_nested_virt: false,
            supports_snapshot: false,
            supports_persistent_exec: false,
            supports_warm_agent: false,
            supports_live_token_stream: false,
        }
    }
}

async fn verify_docker_available(config: &DockerConfig) -> Result<(), SandboxAdapterError> {
    let args = vec![
        "version".to_string(),
        "--format".to_string(),
        "{{.Server.Version}}".to_string(),
    ];
    let output = run_docker_command(config, &args, None, Some(config.command_timeout_ms())).await?;
    if output.exit_code != 0 {
        return Err(SandboxAdapterError::AdapterUnavailable {
            adapter_id: AdapterId::new(DOCKER_ADAPTER_ID),
            reason: format!(
                "docker unavailable or Docker daemon unreachable: {}",
                output.stderr_text()
            ),
        });
    }
    Ok(())
}

async fn probe_gpu_passthrough(config: &DockerConfig) -> GpuPassthrough {
    let args = vec![
        "info".to_string(),
        "--format".to_string(),
        "{{json .Runtimes}}".to_string(),
    ];
    match run_docker_command(config, &args, None, Some(config.command_timeout_ms())).await {
        Ok(output) if output.exit_code == 0 => {
            parse_docker_runtimes_for_gpu(&String::from_utf8_lossy(&output.stdout))
        }
        _ => GpuPassthrough::None,
    }
}

fn parse_docker_runtimes_for_gpu(text: &str) -> GpuPassthrough {
    if text.to_ascii_lowercase().contains("nvidia") {
        GpuPassthrough::NvidiaCuda
    } else {
        GpuPassthrough::None
    }
}

fn signal_kill_args(container_id: &str, signal: &str) -> Vec<String> {
    vec![
        "kill".to_string(),
        "--signal".to_string(),
        signal.to_string(),
        container_id.to_string(),
    ]
}

fn restart_cleanup_target_absent(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    detail.contains("no such container") || detail.contains("no such object")
}

/// Judges a kill by the answers to the signal and to `rm --force`. A refused signal is no
/// failure when the container is removed anyway: it may have ended before. `rm --force` also
/// succeeds for an unknown name, so after a refused signal only a real container id counts.
fn removal_proves_the_end(
    container_id: &str,
    signal: &DockerCliOutput,
    removal: &DockerCliOutput,
) -> Result<(), SandboxAdapterError> {
    let real_id = is_valid_durable_container_id(container_id);
    let removed = removal.exit_code == 0 && (signal.exit_code == 0 || real_id);
    let absent = real_id
        && removal.exit_code != 0
        && restart_cleanup_target_absent(&removal.stderr_text());
    if removed || absent {
        return Ok(());
    }
    let mut detail = format!(
        "docker cleanup failed after kill/stop: {}",
        removal.stderr_text()
    );
    if signal.exit_code != 0 {
        detail = format!("docker kill/stop failed: {}; {detail}", signal.stderr_text());
    }
    Err(spawn_failed(detail))
}

/// A failed inspect proves an end only when the runtime answers that exactly this
/// container is missing. Every other failure is an error with its text.
fn status_of_failed_inspect(
    container_id: &str,
    detail: &str,
) -> Result<ProcessStatus, SandboxAdapterError> {
    if is_valid_durable_container_id(container_id) && restart_cleanup_target_absent(detail) {
        return Ok(ProcessStatus::Ended);
    }
    Err(spawn_failed(format!(
        "docker status inspection failed for container {container_id}: {detail}"
    )))
}

/// Docker answers "dead" only when the container is not running, and marks it so only after
/// its kill succeeded (moby v28.0.0, container/state.go and daemon/delete.go). The state can
/// last, so it counts as an end. "removing" is short and proves nothing here: the next
/// query finds the container missing or dead.
fn inspected_state_proves_the_end(state: &str) -> bool {
    state.trim() == "dead"
}

fn durable_container_owner(process_id: Uuid) -> String {
    format!("hsk-{}", process_id.simple())
}

fn restart_owner_matches(process_id: Uuid, stdout: &[u8]) -> bool {
    std::str::from_utf8(stdout).ok().is_some_and(|value| {
        value.trim_end_matches(['\r', '\n']) == durable_container_owner(process_id)
    })
}

fn is_valid_durable_container_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn spawn_failed(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::SpawnFailed {
        adapter_id: AdapterId::new(DOCKER_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

fn net_policy_failed(reason: impl ToString) -> SandboxAdapterError {
    SandboxAdapterError::NetPolicyApplyFailed {
        adapter_id: AdapterId::new(DOCKER_ADAPTER_ID),
        reason: reason.to_string(),
    }
}

#[derive(Debug, Clone)]
struct DockerGpuProbeCache {
    value: GpuPassthrough,
    probed_at: Instant,
}

impl DockerGpuProbeCache {
    fn new(value: GpuPassthrough) -> Self {
        Self {
            value,
            probed_at: Instant::now(),
        }
    }

    fn value(&self) -> GpuPassthrough {
        self.value
    }

    fn is_fresh(&self) -> bool {
        self.probed_at.elapsed() <= GPU_PROBE_CACHE_TTL
    }
}

#[cfg(test)]
mod restart_cleanup_tests {
    use super::*;

    #[test]
    fn restart_cleanup_is_force_remove_by_durable_id_and_absence_is_idempotent() {
        let durable_id = "a".repeat(64);
        assert_eq!(
            DockerAdapter::restart_cleanup_args(&durable_id).expect("valid durable id"),
            vec!["rm", "--force", durable_id.as_str()]
        );
        assert!(restart_cleanup_target_absent(
            "Error response from daemon: No such container: hsk-container-1"
        ));
        assert!(!restart_cleanup_target_absent(
            "Cannot connect to the Docker daemon"
        ));
    }

    /// Only the judgement of the answers. That the runtime really gives these answers, and
    /// that no process is left after them, needs a real runtime.
    #[test]
    fn mt172_a_refused_signal_is_judged_by_the_removal() {
        let answer = |exit_code: i32, stderr: &str| DockerCliOutput {
            exit_code,
            stdout: Default::default(),
            stderr: stderr.as_bytes().to_vec().into(),
            duration_ms: 1,
        };
        let id = "a".repeat(64);
        let accepted = answer(0, "");
        let refused = answer(1, "cannot kill container: x: container x is not running");
        let removed = answer(0, "");
        let missing = answer(1, "Error response from daemon: No such container: x");
        for signal in [&accepted, &refused, &missing] {
            for removal in [&removed, &missing] {
                removal_proves_the_end(&id, signal, removal).expect("the container is gone");
            }
        }

        let failed = answer(1, "removal denied");
        let error = removal_proves_the_end(&id, &answer(1, "signal denied"), &failed)
            .expect_err("the container is still there")
            .to_string();
        assert!(error.contains("signal denied") && error.contains("removal denied"), "{error}");
        assert!(removal_proves_the_end(&id, &accepted, &failed).is_err());

        // `rm --force` succeeds for a name that no container has.
        assert!(removal_proves_the_end("not-a-container-id", &refused, &removed).is_err());
        assert!(removal_proves_the_end("not-a-container-id", &accepted, &removed).is_ok());
    }

    #[test]
    fn mt172_failed_inspect_is_an_end_only_when_this_container_is_missing() {
        let durable_id = "a".repeat(64);
        for missing in [
            "Error response from daemon: No such container: hsk-container-1",
            "Error: No such object: hsk-container-1",
        ] {
            assert_eq!(
                status_of_failed_inspect(&durable_id, missing).expect("the container is gone"),
                ProcessStatus::Ended
            );
            // A ledger row without a container id names no container that could be missing.
            assert!(status_of_failed_inspect("not-a-container-id", missing).is_err());
        }
        for failure in [
            "Cannot connect to the Docker daemon",
            "permission denied while trying to connect to the Docker daemon socket",
            "",
        ] {
            let error = status_of_failed_inspect(&durable_id, failure)
                .expect_err("any other failure proves nothing")
                .to_string();
            assert!(error.contains(failure), "{error}");
        }
    }

    #[test]
    fn mt172_of_the_inspected_states_only_dead_proves_the_end() {
        assert!(inspected_state_proves_the_end("dead\n"));
        for state in ["removing\n", "mt172-unknown\n", "not dead\n", "running\n", ""] {
            assert!(!inspected_state_proves_the_end(state), "{state:?}");
            assert_ne!(parse_docker_status(state, None), ProcessStatus::Ended, "{state:?}");
        }
    }

    #[test]
    fn restart_cleanup_rejects_malformed_or_option_like_container_ids() {
        for candidate in [
            "hsk-container-1".to_string(),
            "--all".to_string(),
            "A".repeat(64),
            format!("{}g", "a".repeat(63)),
            "a".repeat(63),
            "a".repeat(65),
            format!("{}\n", "a".repeat(64)),
            format!("{}\0", "a".repeat(63)),
        ] {
            assert!(DockerAdapter::restart_cleanup_args(&candidate).is_none());
        }
    }

    #[test]
    fn restart_cleanup_ownership_probe_is_bound_to_process_uuid() {
        let process_id = Uuid::now_v7();
        let durable_id = "b".repeat(64);
        assert_eq!(
            durable_container_owner(process_id),
            format!("hsk-{}", process_id.simple())
        );
        assert_eq!(
            DockerAdapter::restart_owner_inspect_args(&durable_id),
            vec![
                "inspect",
                "--format",
                "{{ index .Config.Labels \"io.handshake.process-id\" }}",
                durable_id.as_str(),
            ]
        );
        let owner = durable_container_owner(process_id);
        assert!(restart_owner_matches(
            process_id,
            format!("{owner}\r\n").as_bytes()
        ));
        let other_owner = durable_container_owner(Uuid::now_v7());
        for untrusted in [
            "",
            "<no value>",
            " hsk-unrelated",
            "hsk-unrelated ",
            other_owner.as_str(),
        ] {
            assert!(!restart_owner_matches(process_id, untrusted.as_bytes()));
        }
    }
}
