use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use serde_json::json;
use uuid::Uuid;

use crate::model_runtime::WarmAgentTransport;
use crate::process_ledger::{
    cap_metadata_jsonb, LedgerBatcher, ProcessEngineKind, ProcessStart, ProcessStop,
};

use super::{
    AdapterCapabilities, AttachedNetworkMode, AttachedProcessSpec, AttachedSandboxProcess,
    AttachedStdioContract, BindMode, Command, DetachedProcessIdentity, ExecResult, NetPolicy,
    OwnedAttachedSpawnError, PlannedStart, ProcessHandle, ProcessSpec, ProcessStatus,
    RestartCleanupOutcome, SandboxAdapter, SandboxAdapterError, Signal, SnapshotRef,
};

#[derive(Clone)]
pub struct LedgerDecorator {
    inner: Arc<dyn SandboxAdapter>,
    ledger: LedgerBatcher,
    starts: Arc<Mutex<HashMap<Uuid, ProcessStart>>>,
    stopped: Arc<Mutex<HashSet<Uuid>>>,
}

impl LedgerDecorator {
    pub fn new(inner: Arc<dyn SandboxAdapter>, ledger: LedgerBatcher) -> Self {
        Self {
            inner,
            ledger,
            starts: Arc::new(Mutex::new(HashMap::new())),
            stopped: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn start_event(&self, spec: &ProcessSpec, handle: &ProcessHandle) -> ProcessStart {
        let metadata = cap_metadata_jsonb(&spec.metadata);
        let role_id = spec
            .metadata
            .get("role_id")
            .cloned()
            .unwrap_or_else(|| "KERNEL_BUILDER".to_string());
        let wp_id = spec.metadata.get("wp_id").cloned();
        let engine_kind = spec
            .metadata
            .get("engine_kind")
            .and_then(|value| ProcessEngineKind::try_from(value.as_str()).ok())
            .unwrap_or(ProcessEngineKind::SandboxContainer);

        let mut event = ProcessStart::new(engine_kind, role_id.clone(), wp_id.clone())
            .with_process_uuid(handle.id)
            .with_sandbox_adapter_id(handle.adapter_id.as_str().to_string())
            .with_sandbox_internal_id(handle.sandbox_internal_id.clone())
            .with_role_id(role_id)
            .with_sandbox_capabilities_snapshot(capabilities_snapshot(&self.inner.capabilities()))
            .with_metadata_jsonb(metadata.value);

        if let Some(pid) = handle.pid {
            event = event.with_os_pid(pid);
        }
        if let Some(parent_session_id) = spec.metadata.get("parent_session_id") {
            event = event.with_parent_session_id(parent_session_id.clone());
        }
        if let Some(parent_process_id) = spec
            .metadata
            .get("parent_process_id")
            .and_then(|value| Uuid::parse_str(value).ok())
        {
            event = event.with_parent_process_id(parent_process_id);
        }
        if let Some(wp_id) = wp_id {
            event = event.with_wp_id(wp_id);
        }
        if let Some(mt_id) = spec.metadata.get("mt_id") {
            event = event.with_mt_id(mt_id.clone());
        }
        if let Some(work_profile_id) = spec
            .metadata
            .get("work_profile_id")
            .or_else(|| spec.metadata.get("work_profile_override"))
        {
            event = event.with_work_profile_id(work_profile_id.clone());
        }
        if let Some(model_artifact_sha256) = spec.metadata.get("model_artifact_sha256") {
            event = event.with_model_artifact_sha256(model_artifact_sha256.clone());
        }

        event
    }

    /// Records the START of a process that the adapter just started. When the ledger does not
    /// take it, exactly this process is ended: without its START nobody could end it later.
    async fn record_started(
        &self,
        handle: ProcessHandle,
        start: ProcessStart,
        during: &str,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        let refused = match self.ledger.record_start_lossless(start.clone()) {
            Ok(()) => {
                self.starts
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(handle.id, start);
                return Ok(handle);
            }
            Err(error) => error,
        };
        let end = match self.inner.kill(&handle, Signal::Kill).await {
            Ok(()) => "the process was ended".to_string(),
            Err(error) => format!("ending the process failed, it may still run: {error}"),
        };
        tracing::error!(
            target: "handshake_core::process_ledger",
            process_uuid = %handle.id,
            sandbox_internal_id = %handle.sandbox_internal_id,
            os_pid = handle.pid,
            error = %refused,
            %end,
            "the process ledger did not take the START of a sandbox process"
        );
        Err(SandboxAdapterError::SpawnFailed {
            adapter_id: handle.adapter_id.clone(),
            reason: format!(
                "process ledger START write failed{during} for {}: {refused}; {end}",
                handle.sandbox_internal_id
            ),
        })
    }

    /// A STOP that the ledger does not take is an error and does not count as recorded: the
    /// next call for this process writes it.
    fn record_stop_once(
        &self,
        handle: &ProcessHandle,
        exit_code: Option<i32>,
        stop_reason: impl Into<String>,
    ) -> Result<(), SandboxAdapterError> {
        // Held until the ledger has answered, so that no other call takes a refused STOP for a
        // recorded one.
        let mut stopped =
            self.stopped
                .lock()
                .map_err(|error| SandboxAdapterError::AdapterUnavailable {
                    adapter_id: handle.adapter_id.clone(),
                    reason: format!("ledger decorator state poisoned: {error}"),
                })?;
        if stopped.contains(&handle.id) {
            return Ok(());
        }

        let start = self
            .starts
            .lock()
            .map_err(|error| SandboxAdapterError::AdapterUnavailable {
                adapter_id: handle.adapter_id.clone(),
                reason: format!("ledger decorator state poisoned: {error}"),
            })?
            .get(&handle.id)
            .cloned()
            .unwrap_or_else(|| {
                ProcessStart::new(ProcessEngineKind::SandboxContainer, "KERNEL_BUILDER", None)
                    .with_process_uuid(handle.id)
                    .with_sandbox_adapter_id(handle.adapter_id.as_str().to_string())
                    .with_sandbox_internal_id(handle.sandbox_internal_id.clone())
                    .with_sandbox_capabilities_snapshot(capabilities_snapshot(
                        &self.inner.capabilities(),
                    ))
            });
        let stop = ProcessStop::from_start(&start, exit_code).with_stop_reason(stop_reason.into());
        self.ledger
            .record_stop_lossless(stop)
            .map_err(|error| SandboxAdapterError::AdapterUnavailable {
                adapter_id: handle.adapter_id.clone(),
                reason: format!("process ledger STOP write failed: {error}"),
            })?;
        stopped.insert(handle.id);
        Ok(())
    }

    /// Records the STOP of a process that the adapter reports as ended.
    fn record_end(
        &self,
        handle: &ProcessHandle,
        status: &ProcessStatus,
    ) -> Result<(), SandboxAdapterError> {
        match status {
            ProcessStatus::Exited { code } => {
                self.record_stop_once(handle, Some(*code), "status:exited")?;
            }
            ProcessStatus::Killed { by_signal } => {
                self.record_stop_once(
                    handle,
                    None,
                    format!("status:killed:{}", signal_name(*by_signal)),
                )?;
            }
            ProcessStatus::Ended => {
                self.record_stop_once(handle, None, "status:ended")?;
            }
            ProcessStatus::Running
            | ProcessStatus::Orphaned
            | ProcessStatus::FailedToStart { .. } => {}
        }
        Ok(())
    }

    /// Whether this decorator saw the START of the process.
    fn started_here(&self, handle: &ProcessHandle) -> Result<bool, SandboxAdapterError> {
        Ok(self
            .starts
            .lock()
            .map_err(|error| SandboxAdapterError::AdapterUnavailable {
                adapter_id: handle.adapter_id.clone(),
                reason: format!("ledger decorator state poisoned: {error}"),
            })?
            .contains_key(&handle.id))
    }
}

#[async_trait]
impl SandboxAdapter for LedgerDecorator {
    async fn spawn(&self, spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError> {
        self.spawn_planned(spec, None).await
    }

    fn plan_start(&self, snapshot: Option<&SnapshotRef>) -> Option<PlannedStart> {
        self.inner.plan_start(snapshot)
    }

    async fn spawn_planned(
        &self,
        spec: ProcessSpec,
        planned: Option<&ProcessHandle>,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        let handle = self.inner.spawn_planned(spec.clone(), planned).await?;
        let start = self.start_event(&spec, &handle);
        self.record_started(handle, start, "").await
    }

    async fn spawn_attached(
        &self,
        spec: AttachedProcessSpec,
    ) -> Result<Box<dyn AttachedSandboxProcess>, SandboxAdapterError> {
        self.inner.spawn_attached(spec).await
    }

    async fn spawn_attached_with_stdio(
        &self,
        spec: AttachedProcessSpec,
        stdio: AttachedStdioContract,
    ) -> Result<Box<dyn AttachedSandboxProcess>, SandboxAdapterError> {
        self.inner.spawn_attached_with_stdio(spec, stdio).await
    }

    async fn spawn_attached_owned_with_stdio(
        &self,
        spec: AttachedProcessSpec,
        stdio: AttachedStdioContract,
        cancel: crate::model_runtime::CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<Box<dyn AttachedSandboxProcess>, OwnedAttachedSpawnError> {
        self.inner.spawn_attached_owned_with_stdio(spec, stdio, cancel, deadline).await
    }

    fn validate_attached_network_mode(
        &self,
        mode: AttachedNetworkMode,
    ) -> Result<(), SandboxAdapterError> {
        self.inner.validate_attached_network_mode(mode)
    }

    async fn exec(
        &self,
        handle: &ProcessHandle,
        cmd: Command,
    ) -> Result<ExecResult, SandboxAdapterError> {
        self.inner.exec(handle, cmd).await
    }

    async fn fs_bind(
        &self,
        handle: &ProcessHandle,
        host_path: PathBuf,
        guest_path: PathBuf,
        mode: BindMode,
    ) -> Result<(), SandboxAdapterError> {
        self.inner
            .fs_bind(handle, host_path, guest_path, mode)
            .await
    }

    async fn copy_in(
        &self,
        handle: &ProcessHandle,
        host_path: PathBuf,
        guest_path: PathBuf,
    ) -> Result<(), SandboxAdapterError> {
        self.inner.copy_in(handle, host_path, guest_path).await
    }

    async fn copy_out(
        &self,
        handle: &ProcessHandle,
        guest_path: PathBuf,
        host_path: PathBuf,
    ) -> Result<(), SandboxAdapterError> {
        self.inner.copy_out(handle, guest_path, host_path).await
    }

    async fn net_policy(
        &self,
        handle: &ProcessHandle,
        policy: NetPolicy,
    ) -> Result<(), SandboxAdapterError> {
        self.inner.net_policy(handle, policy).await
    }

    async fn kill(
        &self,
        handle: &ProcessHandle,
        signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        self.inner.kill(handle, signal).await?;
        self.record_stop_once(handle, None, format!("kill:{}", signal_name(signal)))
    }

    async fn reclaim_detached(
        &self,
        identity: &DetachedProcessIdentity,
        signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        self.inner.reclaim_detached(identity, signal).await?;
        if self.started_here(&identity.handle)? {
            self.record_stop_once(
                &identity.handle,
                None,
                format!("kill:{}", signal_name(signal)),
            )?;
        }
        Ok(())
    }

    async fn reclaim_planned(&self, planned: &ProcessHandle) -> Result<(), SandboxAdapterError> {
        self.inner.reclaim_planned(planned).await?;
        if self.started_here(planned)? {
            self.record_stop_once(planned, None, "kill:kill")?;
        }
        Ok(())
    }

    async fn prove_no_unowned_vm(&self) -> Result<(), SandboxAdapterError> {
        self.inner.prove_no_unowned_vm().await
    }

    /// Records no STOP. The caller (`process_ledger::restart_resume`) first stores a
    /// durable marker of the clean-up and then writes the STOP itself. A STOP from here
    /// would be a second one.
    async fn cleanup_after_restart(
        &self,
        handle: &ProcessHandle,
    ) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
        self.inner.cleanup_after_restart(handle).await
    }

    async fn status(&self, handle: &ProcessHandle) -> Result<ProcessStatus, SandboxAdapterError> {
        let status = self.inner.status(handle).await?;
        self.record_end(handle, &status)?;
        Ok(status)
    }

    /// Only the wrapped adapter can answer for a process of an earlier backend. This
    /// decorator records the end of its own processes alone: a STOP for a process
    /// whose START it never saw would be a row without an owner.
    async fn detached_status(
        &self,
        identity: &DetachedProcessIdentity,
    ) -> Result<ProcessStatus, SandboxAdapterError> {
        let status = self.inner.detached_status(identity).await?;
        if self.started_here(&identity.handle)? {
            self.record_end(&identity.handle, &status)?;
        }
        Ok(status)
    }

    async fn exit_code(&self, handle: &ProcessHandle) -> Result<Option<i32>, SandboxAdapterError> {
        self.inner.exit_code(handle).await
    }

    async fn open_rights_withdrawal(
        &self,
        handle: &ProcessHandle,
    ) -> Result<Option<String>, SandboxAdapterError> {
        self.inner.open_rights_withdrawal(handle).await
    }

    async fn snapshot(&self, handle: &ProcessHandle) -> Result<SnapshotRef, SandboxAdapterError> {
        // Delegate to the wrapped adapter so snapshot capability is preserved
        // through the ledger decorator (e.g. a wrapped CloudHypervisorAdapter).
        self.inner.snapshot(handle).await
    }

    async fn restore(&self, snapshot: &SnapshotRef) -> Result<ProcessHandle, SandboxAdapterError> {
        self.restore_planned(snapshot, None).await
    }

    async fn restore_planned(
        &self,
        snapshot: &SnapshotRef,
        planned: Option<&ProcessHandle>,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        let handle = self.inner.restore_planned(snapshot, planned).await?;
        // A restored instance is a freshly-running sandbox; record a START so
        // the process ledger keeps a STOP partner for it on kill/status.
        let start = ProcessStart::new(ProcessEngineKind::SandboxContainer, "KERNEL_BUILDER", None)
            .with_process_uuid(handle.id)
            .with_sandbox_adapter_id(handle.adapter_id.as_str().to_string())
            .with_sandbox_internal_id(handle.sandbox_internal_id.clone())
            .with_sandbox_capabilities_snapshot(capabilities_snapshot(&self.inner.capabilities()));
        self.record_started(handle, start, " (restore)").await
    }

    async fn delete_snapshot(&self, snapshot: &SnapshotRef) -> Result<(), SandboxAdapterError> {
        self.inner.delete_snapshot(snapshot).await
    }

    async fn warm_agent_transport(
        &self,
        handle: &ProcessHandle,
    ) -> Result<Arc<dyn WarmAgentTransport>, SandboxAdapterError> {
        self.inner.warm_agent_transport(handle).await
    }

    fn capabilities(&self) -> AdapterCapabilities {
        self.inner.capabilities()
    }
}

fn signal_name(signal: Signal) -> &'static str {
    match signal {
        Signal::Term => "term",
        Signal::Kill => "kill",
        Signal::Int => "int",
    }
}

fn capabilities_snapshot(capabilities: &AdapterCapabilities) -> serde_json::Value {
    serde_json::to_value(capabilities).unwrap_or_else(|_| {
        let mut fallback = BTreeMap::new();
        fallback.insert("adapter_id", capabilities.adapter_id.as_str().to_string());
        json!(fallback)
    })
}
