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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::process_ledger::{
        LedgerBatcherConfig, LedgerEvent, NoopOverflowSink, ProcessLedgerError, ProcessLedgerStore,
    };

    use super::*;
    use crate::sandbox::{
        default_no_op_capabilities, AdapterId, ImageRef, IsolationStrength, IsolationTier,
        ResourceLimits, ThroughputClass, TrustClass,
    };

    #[derive(Default)]
    struct RecordingCopyAdapter {
        copied_in: Mutex<Vec<(Uuid, PathBuf, PathBuf)>>,
        copied_out: Mutex<Vec<(Uuid, PathBuf, PathBuf)>>,
        killed: Mutex<Vec<(Uuid, Signal)>>,
        refuses_kill: bool,
        cleaned: Mutex<Vec<ProcessHandle>>,
        /// `None` refuses the clean-up.
        cleanup: Option<RestartCleanupOutcome>,
    }

    impl RecordingCopyAdapter {
        fn unavailable(&self) -> SandboxAdapterError {
            SandboxAdapterError::AdapterUnavailable {
                adapter_id: AdapterId::new("copy-capable"),
                reason: "recording copy adapter only supports copy operations".to_string(),
            }
        }
    }

    #[async_trait]
    impl SandboxAdapter for RecordingCopyAdapter {
        async fn spawn(&self, _spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError> {
            Err(self.unavailable())
        }

        fn plan_start(&self, snapshot: Option<&SnapshotRef>) -> Option<PlannedStart> {
            Some(PlannedStart {
                handle: ProcessHandle::new(
                    AdapterId::new("copy-capable"),
                    None,
                    if snapshot.is_some() {
                        "restored"
                    } else {
                        "spawned"
                    },
                ),
                place: "here".to_string(),
            })
        }

        async fn spawn_planned(
            &self,
            _spec: ProcessSpec,
            planned: Option<&ProcessHandle>,
        ) -> Result<ProcessHandle, SandboxAdapterError> {
            planned.cloned().ok_or_else(|| self.unavailable())
        }

        async fn restore_planned(
            &self,
            _snapshot: &SnapshotRef,
            planned: Option<&ProcessHandle>,
        ) -> Result<ProcessHandle, SandboxAdapterError> {
            planned.cloned().ok_or_else(|| self.unavailable())
        }

        /// Unlike `kill`, these also end a process of an earlier backend.
        async fn reclaim_detached(
            &self,
            _identity: &DetachedProcessIdentity,
            _signal: Signal,
        ) -> Result<(), SandboxAdapterError> {
            Ok(())
        }

        async fn reclaim_planned(
            &self,
            _planned: &ProcessHandle,
        ) -> Result<(), SandboxAdapterError> {
            Ok(())
        }

        async fn prove_no_unowned_vm(&self) -> Result<(), SandboxAdapterError> {
            Ok(())
        }

        async fn cleanup_after_restart(
            &self,
            handle: &ProcessHandle,
        ) -> Result<RestartCleanupOutcome, SandboxAdapterError> {
            self.cleaned
                .lock()
                .expect("clean-up call ledger")
                .push(handle.clone());
            self.cleanup.ok_or_else(|| self.unavailable())
        }

        async fn exec(
            &self,
            _handle: &ProcessHandle,
            _cmd: Command,
        ) -> Result<ExecResult, SandboxAdapterError> {
            Err(self.unavailable())
        }

        async fn fs_bind(
            &self,
            _handle: &ProcessHandle,
            _host_path: PathBuf,
            _guest_path: PathBuf,
            _mode: BindMode,
        ) -> Result<(), SandboxAdapterError> {
            Err(self.unavailable())
        }

        async fn copy_in(
            &self,
            handle: &ProcessHandle,
            host_path: PathBuf,
            guest_path: PathBuf,
        ) -> Result<(), SandboxAdapterError> {
            self.copied_in
                .lock()
                .expect("copy_in call ledger")
                .push((handle.id, host_path, guest_path));
            Ok(())
        }

        async fn copy_out(
            &self,
            handle: &ProcessHandle,
            guest_path: PathBuf,
            host_path: PathBuf,
        ) -> Result<(), SandboxAdapterError> {
            self.copied_out
                .lock()
                .expect("copy_out call ledger")
                .push((handle.id, guest_path, host_path));
            Ok(())
        }

        async fn net_policy(
            &self,
            _handle: &ProcessHandle,
            _policy: NetPolicy,
        ) -> Result<(), SandboxAdapterError> {
            Err(self.unavailable())
        }

        async fn kill(
            &self,
            handle: &ProcessHandle,
            signal: Signal,
        ) -> Result<(), SandboxAdapterError> {
            self.killed
                .lock()
                .expect("kill call ledger")
                .push((handle.id, signal));
            if self.refuses_kill {
                return Err(self.unavailable());
            }
            Ok(())
        }

        async fn status(
            &self,
            _handle: &ProcessHandle,
        ) -> Result<ProcessStatus, SandboxAdapterError> {
            Err(self.unavailable())
        }

        /// Unlike `status`, this also knows a process of an earlier backend.
        async fn detached_status(
            &self,
            _identity: &DetachedProcessIdentity,
        ) -> Result<ProcessStatus, SandboxAdapterError> {
            Ok(ProcessStatus::Ended)
        }

        async fn exit_code(
            &self,
            _handle: &ProcessHandle,
        ) -> Result<Option<i32>, SandboxAdapterError> {
            Err(self.unavailable())
        }

        fn capabilities(&self) -> AdapterCapabilities {
            let mut capabilities = default_no_op_capabilities();
            capabilities.adapter_id = AdapterId::new("copy-capable");
            capabilities.runtime_available = true;
            capabilities.filesystem_isolation_strength = IsolationStrength::Strong;
            capabilities.network_isolation_strength = IsolationStrength::Strong;
            capabilities.stdio_throughput_class = ThroughputClass::Medium;
            capabilities.isolation_tier = IsolationTier::Tier1Container;
            capabilities
        }
    }

    fn test_ledger() -> LedgerBatcher {
        let (batcher, _drain) = LedgerBatcher::manual_for_tests(
            LedgerBatcherConfig::default(),
            Arc::new(NoopOverflowSink),
        )
        .expect("manual ledger batcher");
        batcher
    }

    #[tokio::test]
    async fn copy_in_and_copy_out_delegate_through_ledger_decorator() {
        let inner = Arc::new(RecordingCopyAdapter::default());
        let adapter = LedgerDecorator::new(inner.clone(), test_ledger());
        let handle = ProcessHandle::new(AdapterId::new("copy-capable"), None, "copy-handle");

        adapter
            .copy_in(
                &handle,
                PathBuf::from("fixtures/input.txt"),
                PathBuf::from("/guest/input.txt"),
            )
            .await
            .expect("copy_in delegates");
        adapter
            .copy_out(
                &handle,
                PathBuf::from("/guest/output.txt"),
                PathBuf::from("fixtures/output.txt"),
            )
            .await
            .expect("copy_out delegates");

        assert_eq!(
            *inner.copied_in.lock().expect("copy_in calls"),
            vec![(
                handle.id,
                PathBuf::from("fixtures/input.txt"),
                PathBuf::from("/guest/input.txt")
            )]
        );
        assert_eq!(
            *inner.copied_out.lock().expect("copy_out calls"),
            vec![(
                handle.id,
                PathBuf::from("/guest/output.txt"),
                PathBuf::from("fixtures/output.txt")
            )]
        );
    }

    fn idle_spec() -> ProcessSpec {
        ProcessSpec {
            id: AdapterId::new("copy-capable"),
            image_or_root: ImageRef::new("idle"),
            cmd: vec![],
            env: BTreeMap::new(),
            cwd: None,
            binds: vec![],
            net_policy: NetPolicy::DenyAll,
            resource_limits: ResourceLimits::default(),
            idle_timeout_ms: None,
            required_capabilities: Default::default(),
            trust_class: TrustClass::UntrustedAgent,
            metadata: BTreeMap::new(),
        }
    }

    /// A decorator whose ledger queue holds one row.
    fn one_row_decorator(
        inner: Arc<RecordingCopyAdapter>,
    ) -> (LedgerDecorator, crate::process_ledger::ProcessLedgerDrain) {
        let (batcher, drain) = LedgerBatcher::manual_for_tests(
            LedgerBatcherConfig {
                capacity: 1,
                batch_size: 1,
                ..LedgerBatcherConfig::default()
            },
            Arc::new(NoopOverflowSink),
        )
        .expect("manual ledger batcher");
        (LedgerDecorator::new(inner, batcher), drain)
    }

    /// The rows that wait in the queue, as kind and process.
    async fn drained(drain: &crate::process_ledger::ProcessLedgerDrain) -> Vec<(&'static str, Uuid)> {
        let store = Arc::new(StoredEvents::default());
        drain
            .drain_available_to(store.clone())
            .await
            .expect("drain the ledger");
        let events = store.0.lock().expect("stored events");
        events
            .iter()
            .map(|event| match event {
                LedgerEvent::Start(start) => ("start", start.process_uuid),
                LedgerEvent::Stop(stop) => ("stop", stop.process_uuid),
            })
            .collect()
    }

    /// Red when the decorator uses `record_start`: a full queue then counts as stored.
    #[tokio::test]
    async fn mt172_a_start_that_a_full_ledger_refuses_ends_only_its_own_process() {
        let inner = Arc::new(RecordingCopyAdapter::default());
        let (adapter, drain) = one_row_decorator(inner.clone());
        let snapshot = SnapshotRef::new(AdapterId::new("copy-capable"), "/snap");
        let planned = |snapshot| adapter.plan_start(snapshot).expect("a planned start").handle;
        let (recorded, spawned, restored) =
            (planned(None), planned(None), planned(Some(&snapshot)));

        adapter
            .spawn_planned(idle_spec(), Some(&recorded))
            .await
            .expect("the first START fills the queue");
        for error in [
            adapter
                .spawn_planned(idle_spec(), Some(&spawned))
                .await
                .expect_err("a refused START is no started process"),
            adapter
                .restore_planned(&snapshot, Some(&restored))
                .await
                .expect_err("a refused START is no restored process"),
        ] {
            let text = error.to_string();
            assert!(text.contains("START write failed"), "{text}");
            assert!(text.contains("the process was ended"), "{text}");
        }
        assert_eq!(
            *inner.killed.lock().expect("kill calls"),
            [(spawned.id, Signal::Kill), (restored.id, Signal::Kill)],
            "the recorded process goes on"
        );
        assert_eq!(drained(&drain).await, [("start", recorded.id)]);

        // The refused processes have no START, so nothing writes a STOP for them.
        for handle in [&spawned, &restored] {
            adapter
                .reclaim_planned(handle)
                .await
                .expect("the adapter ends what is left");
        }
        assert!(drained(&drain).await.is_empty());
    }

    #[tokio::test]
    async fn mt172_a_refused_start_names_a_process_that_could_not_be_ended() {
        let inner = Arc::new(RecordingCopyAdapter {
            refuses_kill: true,
            ..RecordingCopyAdapter::default()
        });
        let (adapter, drain) = one_row_decorator(inner.clone());
        // No writer takes any row.
        drop(drain);
        let planned = adapter.plan_start(None).expect("a planned start").handle;
        let text = adapter
            .spawn_planned(idle_spec(), Some(&planned))
            .await
            .expect_err("a closed ledger takes no START")
            .to_string();
        assert!(text.contains(&planned.sandbox_internal_id), "{text}");
        assert!(text.contains("it may still run"), "{text}");
        assert_eq!(
            *inner.killed.lock().expect("kill calls"),
            [(planned.id, Signal::Kill)]
        );
    }

    /// Red when the decorator uses `record_stop`: the STOP is lost and never written again.
    #[tokio::test]
    async fn mt172_a_stop_that_a_full_ledger_refuses_is_an_error_and_is_written_later() {
        let (adapter, drain) = one_row_decorator(Arc::new(RecordingCopyAdapter::default()));
        let handle = adapter.plan_start(None).expect("a planned start").handle;
        adapter
            .spawn_planned(idle_spec(), Some(&handle))
            .await
            .expect("the START fills the queue");

        let text = adapter
            .kill(&handle, Signal::Kill)
            .await
            .expect_err("a refused STOP is not recorded")
            .to_string();
        assert!(text.contains("STOP write failed"), "{text}");
        assert_eq!(drained(&drain).await, [("start", handle.id)]);

        for _ in 0..2 {
            adapter
                .kill(&handle, Signal::Kill)
                .await
                .expect("the queue has room again");
        }
        assert_eq!(drained(&drain).await, [("stop", handle.id)]);
    }

    /// Red without the forward: the default body of the trait refuses every clean-up. Red
    /// also when the decorator records a STOP, which the caller writes itself.
    #[tokio::test]
    async fn mt172_a_cleanup_after_restart_reaches_the_adapter_and_records_no_stop() {
        for cleanup in [
            Some(RestartCleanupOutcome::Terminated),
            Some(RestartCleanupOutcome::AlreadyAbsent),
            None,
        ] {
            let inner = Arc::new(RecordingCopyAdapter {
                cleanup,
                ..RecordingCopyAdapter::default()
            });
            let (adapter, drain) = one_row_decorator(inner.clone());
            let earlier = adapter.plan_start(None).expect("a planned start").handle;
            let own = adapter.plan_start(None).expect("a planned start").handle;
            adapter
                .spawn_planned(idle_spec(), Some(&own))
                .await
                .expect("the START fills the queue");
            assert_eq!(drained(&drain).await, [("start", own.id)]);

            for handle in [&earlier, &own] {
                match (adapter.cleanup_after_restart(handle).await, cleanup) {
                    (Ok(outcome), Some(expected)) => assert_eq!(outcome, expected),
                    (Err(error), None) => {
                        let text = error.to_string();
                        assert!(text.contains("recording copy adapter"), "{text}");
                    }
                    (answer, _) => panic!("expected {cleanup:?}, got {answer:?}"),
                }
            }
            assert_eq!(
                *inner.cleaned.lock().expect("clean-up calls"),
                [earlier, own]
            );
            assert!(drained(&drain).await.is_empty(), "no STOP from here");
        }
    }

    #[derive(Default)]
    struct StoredEvents(Mutex<Vec<LedgerEvent>>);

    #[async_trait]
    impl ProcessLedgerStore for StoredEvents {
        async fn write_batch(&self, events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
            self.0.lock().expect("stored events").extend(events);
            Ok(())
        }
    }

    #[tokio::test]
    async fn detached_status_asks_the_adapter_and_records_only_own_processes() {
        let (batcher, drain) = LedgerBatcher::manual_for_tests(
            LedgerBatcherConfig::default(),
            Arc::new(NoopOverflowSink),
        )
        .expect("manual ledger batcher");
        let adapter = LedgerDecorator::new(Arc::new(RecordingCopyAdapter::default()), batcher);
        let identity = |label: &str| {
            let handle = ProcessHandle::new(AdapterId::new("copy-capable"), None, label);
            DetachedProcessIdentity {
                process_uuid: handle.id,
                handle,
                executable_sha256: None,
                os_creation_time_100ns: None,
            }
        };
        let earlier = identity("earlier-backend");
        let own = identity("own-process");
        adapter.starts.lock().expect("starts").insert(
            own.handle.id,
            ProcessStart::new(ProcessEngineKind::SandboxContainer, "KERNEL_BUILDER", None)
                .with_process_uuid(own.handle.id),
        );

        for identity in [&earlier, &own, &own] {
            assert!(adapter.status(&identity.handle).await.is_err());
            assert_eq!(
                adapter
                    .detached_status(identity)
                    .await
                    .expect("the adapter answers"),
                ProcessStatus::Ended
            );
        }

        let store = Arc::new(StoredEvents::default());
        drain
            .drain_available_to(store.clone())
            .await
            .expect("drain the ledger");
        let events = store.0.lock().expect("stored events");
        assert!(
            matches!(events.as_slice(), [LedgerEvent::Stop(stop)]
                if stop.process_uuid == own.handle.id),
            "one STOP, for the own process: {events:?}"
        );
    }

    #[tokio::test]
    async fn planned_starts_reach_the_adapter_and_are_recorded_under_their_handle() {
        let (batcher, drain) = LedgerBatcher::manual_for_tests(
            LedgerBatcherConfig::default(),
            Arc::new(NoopOverflowSink),
        )
        .expect("manual ledger batcher");
        let adapter = LedgerDecorator::new(Arc::new(RecordingCopyAdapter::default()), batcher);
        let spec = idle_spec();
        let snapshot = SnapshotRef::new(AdapterId::new("copy-capable"), "/snap");

        let spawned = adapter.plan_start(None).expect("a planned start").handle;
        let restored = adapter
            .plan_start(Some(&snapshot))
            .expect("a planned restore")
            .handle;
        assert_eq!(spawned.sandbox_internal_id, "spawned");
        assert_eq!(restored.sandbox_internal_id, "restored");
        assert_eq!(
            adapter
                .spawn_planned(spec, Some(&spawned))
                .await
                .expect("the adapter starts under the planned handle"),
            spawned
        );
        assert_eq!(
            adapter
                .restore_planned(&snapshot, Some(&restored))
                .await
                .expect("the adapter restores under the planned handle"),
            restored
        );

        let earlier = adapter.plan_start(None).expect("a planned start").handle;
        for handle in [&earlier, &spawned] {
            adapter
                .reclaim_planned(handle)
                .await
                .expect("the adapter ends the planned VM");
        }
        for handle in [&earlier, &restored] {
            let identity = DetachedProcessIdentity {
                process_uuid: handle.id,
                handle: handle.clone(),
                executable_sha256: None,
                os_creation_time_100ns: None,
            };
            adapter
                .reclaim_detached(&identity, Signal::Term)
                .await
                .expect("the adapter ends the detached VM");
        }
        adapter
            .prove_no_unowned_vm()
            .await
            .expect("the adapter searches");

        let store = Arc::new(StoredEvents::default());
        drain
            .drain_available_to(store.clone())
            .await
            .expect("drain the ledger");
        let events = store.0.lock().expect("stored events");
        let recorded: Vec<(&str, Uuid)> = events
            .iter()
            .map(|event| match event {
                LedgerEvent::Start(start) => ("start", start.process_uuid),
                LedgerEvent::Stop(stop) => ("stop", stop.process_uuid),
            })
            .collect();
        assert_eq!(
            recorded,
            [
                ("start", spawned.id),
                ("start", restored.id),
                ("stop", spawned.id),
                ("stop", restored.id),
            ],
            "nothing is recorded for a process of an earlier backend"
        );
    }
}
