//! WP-1 MT-023: embedded-SurrealDB proof for durable worktree microVM ownership.
//!
//! The deterministic adapter isolates registry authority, recovery, exact scope,
//! generation fencing, and terminal state. The separate live target owns the
//! real Cloud Hypervisor/KVM/model boundary.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use handshake_core::{
    model_runtime::{
        registry::RuntimeBinding, CancellationToken, ModelId, WarmAgentFrameStream,
        WarmAgentGenerateRequest, WarmAgentGuestFrame, WarmAgentHostFrame, WarmAgentTransport,
        WarmVmTransportError, WARM_AGENT_PROTOCOL_ID, WARM_AGENT_PROTOCOL_VERSION,
    },
    process_ledger::{
        drain_and_join_ledger_writer, LedgerBatcher, LedgerBatcherConfig, LedgerDrainJoinOutcome,
        NoopOverflowSink,
    },
    sandbox::{
        AdapterCapabilities, AdapterId, BindMode, Command, ExecResult, GpuPassthrough,
        IsolationStrength, IsolationTier, NetPolicy, PlannedStart, ProcessHandle, ProcessSpec,
        ProcessStatus, SandboxAdapter, SandboxAdapterError, SandboxAdapterRegistry, Signal,
        SnapshotRef, ThroughputClass,
    },
    storage::surreal::{
        resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind},
        SurrealProcessLedgerStore, SurrealStorage,
    },
    swarm_orchestration::{
        build_production_swarm_coordinator_with_sandbox_registry,
        model_lane::DexterityLaunchContract,
        resource_scope::{
            AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId,
            ResourceAccessContext, ResourceScope, ScopeDenied, WorkspaceScopeRef,
        },
        worktree_vm_registry::{
            WorktreeVmBindingIdentity, WorktreeVmBindingState, WorktreeVmError, WorktreeVmRegistry,
        },
        CloudLaneFactoryConfig, ModelInstanceId, SpawnRequest,
    },
    test_harness::crdt_workspace::{
        AuthenticatedModelLaneFixture, AuthenticatedModelLaneTestOperation,
    },
};
#[cfg(windows)]
use handshake_core::sandbox::{
    CloudHypervisorAdapter, CloudHypervisorConfig, DetachedProcessIdentity,
};
use sha2::{Digest, Sha256};
use surrealdb::types::SurrealValue;
use uuid::Uuid;

#[allow(dead_code)]
mod large_stack_support;
mod surreal_test_store_support;

use surreal_test_store_support::IsolatedSurrealTestStore;

struct StoreHarness {
    scope: IsolatedSurrealTestStore,
    storage: SurrealStorage,
}

impl StoreHarness {
    async fn create(_slug: &str) -> Self {
        let mut scope = IsolatedSurrealTestStore::create()
            .await
            .expect("allocate exact embedded SurrealDB test scope");
        let storage = scope.storage().clone();
        Self { scope, storage }
    }

    async fn restart_storage(&mut self) -> SurrealStorage {
self.scope
            .reopen()
            .await
            .expect("reopen exact embedded SurrealDB test scope");
        self.storage = self.scope.storage().clone();
        self.storage.clone()
    }

    async fn close(self) {
        let Self { mut scope, storage } = self;
        drop(storage);
        let cleanup = scope
            .cleanup()
            .await
            .expect("clean exact embedded SurrealDB test scope");
        assert!(cleanup.database_absent);
        assert!(cleanup.namespace_absent_after_reopen);
    }
}

#[derive(Default)]
struct AdapterState {
    statuses: HashMap<Uuid, ProcessStatus>,
    handles: HashMap<Uuid, ProcessHandle>,
}

/// What a start leaves behind that is cut off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CutOff {
    BeforeTheVm,
    WithARunningVm,
}

#[derive(Default)]
struct DurableAdapter {
    /// The adapter has a guest agent, so a factory may start a warm lane on it.
    warm: AtomicBool,
    /// With a place the adapter plans its handles, like the Cloud Hypervisor adapter.
    place: Mutex<Option<String>>,
    /// The next start never returns, as if the backend ended during it.
    cut_off_next_start: Mutex<Option<CutOff>>,
    /// Why the adapter does not end a planned VM.
    reclaim_refusal: Mutex<Option<String>>,
    hold_reclaim: AtomicBool,
    checks_begun: AtomicUsize,
    reclaimed: Mutex<Vec<ProcessHandle>>,
    /// The answer of a search without a handle; `None`: the adapter has no such search.
    search: Mutex<Option<Result<(), String>>>,
    deleted_snapshots: AtomicUsize,
    fail_next_spawn: AtomicBool,
    next_spawn_handle: Mutex<Option<ProcessHandle>>,
    spawn_count: AtomicUsize,
    kill_count: AtomicUsize,
    snapshot_count: AtomicUsize,
    restore_count: AtomicUsize,
    ordinal: AtomicUsize,
    state: Mutex<AdapterState>,
}

impl DurableAdapter {
    fn fail_next_spawn(&self) {
        self.fail_next_spawn.store(true, Ordering::SeqCst);
    }

    /// `None` makes the adapter answer with an error for this handle.
    fn answer(&self, handle: &ProcessHandle, status: Option<ProcessStatus>) {
        let mut state = self.state.lock().expect("adapter state lock");
        match status {
            Some(status) => state.statuses.insert(handle.id, status),
            None => state.statuses.remove(&handle.id),
        };
    }

    fn create_running_handle(&self, label: &str) -> ProcessHandle {
        let ordinal = self.ordinal.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = ProcessHandle::new(
            AdapterId::new("cloud_hypervisor"),
            None,
            format!("hsk-surreal-{label}-{ordinal}"),
        );
        let mut state = self.state.lock().expect("adapter state lock");
        state.statuses.insert(handle.id, ProcessStatus::Running);
        state.handles.insert(handle.id, handle.clone());
        handle
    }

    fn work_in(&self, place: &str) {
        *self.place.lock().expect("place lock") = Some(place.to_owned());
    }

    fn refuse_reclaim(&self, reason: Option<&str>) {
        *self.reclaim_refusal.lock().expect("refusal lock") = reason.map(str::to_owned);
    }

    fn answer_search(&self, answer: Option<Result<(), &str>>) {
        *self.search.lock().expect("search lock") =
            answer.map(|answer| answer.map_err(str::to_owned));
    }

    fn reclaimed(&self) -> Vec<ProcessHandle> {
        self.reclaimed.lock().expect("reclaimed lock").clone()
    }

    /// Waits forever when this start is to be cut off.
    async fn maybe_cut_off(&self, planned: Option<&ProcessHandle>) {
        let cut_off = self.cut_off_next_start.lock().expect("cut-off lock").take();
        let Some(cut_off) = cut_off else { return };
        if let (CutOff::WithARunningVm, Some(planned)) = (cut_off, planned) {
            self.answer(planned, Some(ProcessStatus::Running));
        }
        std::future::pending::<()>().await;
    }

    fn unavailable(reason: String) -> SandboxAdapterError {
        SandboxAdapterError::AdapterUnavailable {
            adapter_id: AdapterId::new("cloud_hypervisor"),
            reason,
        }
    }
}

#[async_trait]
impl SandboxAdapter for DurableAdapter {
    fn plan_start(&self, snapshot: Option<&SnapshotRef>) -> Option<PlannedStart> {
        let place = self.place.lock().expect("place lock").clone()?;
        let kind = if snapshot.is_some() {
            "restored"
        } else {
            "persistent"
        };
        Some(PlannedStart {
            handle: ProcessHandle::new(
                AdapterId::new("cloud_hypervisor"),
                None,
                format!("hsk-ch-{kind}-{}", Uuid::now_v7().simple()),
            ),
            place,
        })
    }

    async fn spawn_planned(
        &self,
        spec: ProcessSpec,
        planned: Option<&ProcessHandle>,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        self.maybe_cut_off(planned).await;
        let spawned = self.spawn(spec).await?;
        let Some(planned) = planned else {
            return Ok(spawned);
        };
        self.answer(planned, Some(ProcessStatus::Running));
        Ok(planned.clone())
    }

    async fn restore_planned(
        &self,
        snapshot: &SnapshotRef,
        planned: Option<&ProcessHandle>,
    ) -> Result<ProcessHandle, SandboxAdapterError> {
        self.maybe_cut_off(planned).await;
        let restored = self.restore(snapshot).await?;
        let Some(planned) = planned else {
            return Ok(restored);
        };
        self.answer(planned, Some(ProcessStatus::Running));
        Ok(planned.clone())
    }

    async fn reclaim_planned(&self, planned: &ProcessHandle) -> Result<(), SandboxAdapterError> {
        self.checks_begun.fetch_add(1, Ordering::SeqCst);
        while self.hold_reclaim.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let refusal = self.reclaim_refusal.lock().expect("refusal lock").clone();
        if let Some(reason) = refusal {
            return Err(Self::unavailable(reason));
        }
        self.reclaimed
            .lock()
            .expect("reclaimed lock")
            .push(planned.clone());
        self.answer(planned, Some(ProcessStatus::Ended));
        Ok(())
    }

    async fn prove_no_unowned_vm(&self) -> Result<(), SandboxAdapterError> {
        let answer = self.search.lock().expect("search lock").clone();
        answer
            .unwrap_or_else(|| Err("no search without a handle".to_owned()))
            .map_err(Self::unavailable)
    }

    async fn spawn(&self, _spec: ProcessSpec) -> Result<ProcessHandle, SandboxAdapterError> {
        self.spawn_count.fetch_add(1, Ordering::SeqCst);
        if self.fail_next_spawn.swap(false, Ordering::SeqCst) {
            return Err(SandboxAdapterError::SpawnFailed {
                adapter_id: AdapterId::new("cloud_hypervisor"),
                reason: "MT-023 deterministic spawn failure".to_owned(),
            });
        }
        if let Some(handle) = self
            .next_spawn_handle
            .lock()
            .expect("spawn handle lock")
            .take()
        {
            return Ok(handle);
        }
        Ok(self.create_running_handle("spawn"))
    }

    async fn exec(
        &self,
        _handle: &ProcessHandle,
        _cmd: Command,
    ) -> Result<ExecResult, SandboxAdapterError> {
        Ok(ExecResult {
            exit_code: 0,
            stdout: bytes::Bytes::new(),
            stderr: bytes::Bytes::new(),
            duration_ms: 0,
        })
    }

    async fn fs_bind(
        &self,
        _handle: &ProcessHandle,
        _host_path: PathBuf,
        _guest_path: PathBuf,
        _mode: BindMode,
    ) -> Result<(), SandboxAdapterError> {
        Ok(())
    }

    async fn net_policy(
        &self,
        _handle: &ProcessHandle,
        _policy: NetPolicy,
    ) -> Result<(), SandboxAdapterError> {
        Ok(())
    }

    async fn kill(
        &self,
        handle: &ProcessHandle,
        signal: Signal,
    ) -> Result<(), SandboxAdapterError> {
        self.kill_count.fetch_add(1, Ordering::SeqCst);
        let mut state = self.state.lock().expect("adapter state lock");
        let status =
            state
                .statuses
                .get_mut(&handle.id)
                .ok_or(SandboxAdapterError::ProcessHandleStale {
                    process_id: handle.id,
                })?;
        *status = ProcessStatus::Killed { by_signal: signal };
        Ok(())
    }

    async fn status(&self, handle: &ProcessHandle) -> Result<ProcessStatus, SandboxAdapterError> {
        self.state
            .lock()
            .expect("adapter state lock")
            .statuses
            .get(&handle.id)
            .cloned()
            .ok_or(SandboxAdapterError::ProcessHandleStale {
                process_id: handle.id,
            })
    }

    async fn exit_code(&self, handle: &ProcessHandle) -> Result<Option<i32>, SandboxAdapterError> {
        Ok(match self.status(handle).await? {
            ProcessStatus::Exited { code } => Some(code),
            _ => None,
        })
    }

    async fn snapshot(&self, handle: &ProcessHandle) -> Result<SnapshotRef, SandboxAdapterError> {
        self.snapshot_count.fetch_add(1, Ordering::SeqCst);
        if !matches!(self.status(handle).await?, ProcessStatus::Running) {
            return Err(SandboxAdapterError::SnapshotFailed {
                adapter_id: handle.adapter_id.clone(),
                reason: "source handle is not running".to_owned(),
            });
        }
        Ok(SnapshotRef::new(
            handle.adapter_id.clone(),
            format!("/mt023-snapshots/{}", handle.id),
        ))
    }

    async fn restore(&self, _snapshot: &SnapshotRef) -> Result<ProcessHandle, SandboxAdapterError> {
        self.restore_count.fetch_add(1, Ordering::SeqCst);
        Ok(self.create_running_handle("restore"))
    }

    async fn delete_snapshot(&self, _snapshot: &SnapshotRef) -> Result<(), SandboxAdapterError> {
        self.deleted_snapshots.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn warm_agent_transport(
        &self,
        _handle: &ProcessHandle,
    ) -> Result<Arc<dyn WarmAgentTransport>, SandboxAdapterError> {
        if self.warm.load(Ordering::SeqCst) {
            Ok(Arc::new(ScriptedAgent))
        } else {
            Err(Self::unavailable("no guest agent".to_owned()))
        }
    }

    fn capabilities(&self) -> AdapterCapabilities {
        let warm = self.warm.load(Ordering::SeqCst);
        AdapterCapabilities {
            adapter_id: AdapterId::new("cloud_hypervisor"),
            runtime_available: true,
            filesystem_isolation_strength: IsolationStrength::VeryStrong,
            network_isolation_strength: IsolationStrength::VeryStrong,
            gpu_passthrough: GpuPassthrough::None,
            stdio_throughput_class: ThroughputClass::Low,
            win32_native_fidelity: false,
            cross_machine_portable: true,
            isolation_tier: IsolationTier::Tier3Microvm,
            requires_nested_virt: true,
            supports_snapshot: true,
            supports_persistent_exec: warm,
            supports_warm_agent: warm,
            supports_live_token_stream: warm,
        }
    }
}

fn exact_scope(workspace: &str) -> ResourceScope {
    ResourceScope::new(OwnerAccountId::mint(), ActorPrincipalId::mint())
        .with_session(AuthenticatedSessionRef::mint())
        .with_access_space(AccessSpaceRef::mint())
        .with_workspace(WorkspaceScopeRef::new(workspace).expect("valid workspace scope"))
}

fn ready_frame(model_hash: &str, model_guest_path: &str) -> WarmAgentGuestFrame {
    WarmAgentGuestFrame::Ready {
        protocol_id: WARM_AGENT_PROTOCOL_ID.to_owned(),
        protocol_version: WARM_AGENT_PROTOCOL_VERSION,
        agent_id: "mt023-surreal-warm-agent".to_owned(),
        ready_nonce: "mt023-surreal-ready".to_owned(),
        loaded_model_sha256: Some(model_hash.to_owned()),
        loaded_model_guest_path: Some(model_guest_path.to_owned()),
    }
}

#[derive(Debug, SurrealValue)]
struct ReceiptQueryBindings {
    worktree_id: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, SurrealValue)]
struct ReceiptProofRow {
    event_id: String,
    event_sequence: i64,
    event_version: String,
    kernel_task_run_id: String,
    session_run_id: String,
    aggregate_type: String,
    aggregate_id: String,
    idempotency_key: String,
    event_type: String,
    actor_kind: String,
    actor_id: String,
    causation_id: Option<String>,
    correlation_id: String,
    payload_hash: String,
    source_component: String,
    transition_event_type: String,
    record_id: String,
    payload_worktree_id: String,
    binding_id: String,
    binding_state: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

#[derive(Debug, SurrealValue)]
struct EventCountRow {
    count: i64,
}

#[derive(Debug, SurrealValue)]
struct ReceiptTamperBindings {
    event_id: String,
    replacement_event_id: String,
    foreign_owner_account_id: String,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

fn tamper_bindings(
    scope: &ResourceScope,
    event_id: String,
    replacement_event_id: String,
) -> ReceiptTamperBindings {
    let exact = receipt_bindings(scope, "unused");
    ReceiptTamperBindings {
        event_id,
        replacement_event_id,
        foreign_owner_account_id: OwnerAccountId::mint().as_uuid().to_string(),
        owner_account_id: exact.owner_account_id,
        actor_principal_id: exact.actor_principal_id,
        authenticated_session_id: exact.authenticated_session_id,
        access_space_id: exact.access_space_id,
        workspace_id: exact.workspace_id,
    }
}

fn receipt_bindings(scope: &ResourceScope, worktree_id: &str) -> ReceiptQueryBindings {
    ReceiptQueryBindings {
        worktree_id: worktree_id.to_owned(),
        owner_account_id: scope.owner_account_id.as_uuid().to_string(),
        actor_principal_id: scope.actor_principal_id.as_uuid().to_string(),
        authenticated_session_id: scope
            .authenticated_session
            .expect("exact test scope has session")
            .as_uuid()
            .to_string(),
        access_space_id: scope
            .access_space
            .expect("exact test scope has AccessSpace")
            .as_uuid()
            .to_string(),
        workspace_id: scope
            .workspace
            .as_ref()
            .expect("exact test scope has workspace")
            .as_str()
            .to_owned(),
    }
}

async fn receipt_history(
    storage: &SurrealStorage,
    scope: &ResourceScope,
    worktree_id: &str,
) -> Vec<ReceiptProofRow> {
    let bindings = receipt_bindings(scope, worktree_id);
    let rows = storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<ReceiptProofRow, _>(
                        r#"
                        SELECT event_id, event_sequence, event_version,
                               kernel_task_run_id, session_run_id,
                               aggregate_type, aggregate_id, idempotency_key,
                               event_type, actor_kind, actor_id, causation_id,
                               correlation_id, payload_hash, source_component,
                               payload.transition_event_type AS transition_event_type,
                               payload.record_id AS record_id,
                               payload.worktree_id AS payload_worktree_id,
                               payload.binding_id AS binding_id,
                               payload.binding_state AS binding_state,
                               owner_account_id, actor_principal_id,
                               authenticated_session_id, access_space_id,
                               workspace_id
                        FROM kernel_event_ledger
                        WHERE payload.worktree_id = $worktree_id
                          AND aggregate_type = 'worktree_vm_binding'
                          AND source_component = 'worktree_vm_registry'
                          AND owner_account_id = $owner_account_id
                          AND actor_principal_id = $actor_principal_id
                          AND authenticated_session_id = $authenticated_session_id
                          AND access_space_id = $access_space_id
                          AND workspace_id = $workspace_id
                        ORDER BY event_sequence ASC;
                        "#,
                        bindings,
                    )
                    .await
            })
        })
        .await
        .expect("read exact-scope canonical registry receipts");
    assert_receipt_attribution(&rows, scope, worktree_id);
    rows
}

fn assert_receipt_attribution(
    receipts: &[ReceiptProofRow],
    scope: &ResourceScope,
    worktree_id: &str,
) {
    let exact = receipt_bindings(scope, worktree_id);
    assert!(
        !receipts.is_empty(),
        "accepted transitions must emit receipts"
    );
    for (index, receipt) in receipts.iter().enumerate() {
        assert!(
            receipt.event_sequence > 0,
            "canonical sequence must be positive"
        );
        if let Some(previous) = index.checked_sub(1).map(|value| &receipts[value]) {
            assert!(
                receipt.event_sequence > previous.event_sequence,
                "canonical receipt sequence must increase"
            );
            assert_eq!(
                receipt.causation_id.as_deref(),
                Some(previous.event_id.as_str())
            );
        } else {
            assert_eq!(receipt.causation_id, None);
        }
        assert_eq!(receipt.event_version, "kernel_event_v1");
        assert_eq!(receipt.kernel_task_run_id, exact.workspace_id);
        assert_eq!(receipt.session_run_id, exact.authenticated_session_id);
        assert_eq!(receipt.aggregate_type, "worktree_vm_binding");
        assert_eq!(receipt.aggregate_id, receipt.record_id);
        assert_eq!(receipt.idempotency_key, receipt.event_id);
        assert_eq!(receipt.transition_event_type, receipt.event_type);
        assert_eq!(receipt.actor_kind, "operator");
        assert_eq!(receipt.actor_id, exact.actor_principal_id);
        assert_eq!(receipt.correlation_id, receipt.record_id);
        assert_eq!(receipt.source_component, "worktree_vm_registry");
        assert_eq!(receipt.payload_worktree_id, worktree_id);
        assert_eq!(receipt.owner_account_id, exact.owner_account_id);
        assert_eq!(receipt.actor_principal_id, exact.actor_principal_id);
        assert_eq!(
            receipt.authenticated_session_id,
            exact.authenticated_session_id
        );
        assert_eq!(receipt.access_space_id, exact.access_space_id);
        assert_eq!(receipt.workspace_id, exact.workspace_id);

        let payload = BTreeMap::from([
            ("binding_id", receipt.binding_id.as_str()),
            ("binding_state", receipt.binding_state.as_str()),
            ("record_id", receipt.record_id.as_str()),
            (
                "transition_event_type",
                receipt.transition_event_type.as_str(),
            ),
            ("worktree_id", receipt.payload_worktree_id.as_str()),
        ]);
        let payload_bytes = serde_json::to_vec(&payload).expect("canonical flat receipt payload");
        assert_eq!(
            receipt.payload_hash,
            hex::encode(Sha256::digest(payload_bytes))
        );
    }
}

async fn unscoped_event_count(storage: &SurrealStorage, worktree_id: &str) -> i64 {
    #[derive(Debug, SurrealValue)]
    struct WorktreeBinding {
        worktree_id: String,
    }

    let bindings = WorktreeBinding {
        worktree_id: worktree_id.to_owned(),
    };
    storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<EventCountRow, _>(
                        "SELECT count() AS count FROM kernel_event_ledger WHERE payload.worktree_id = $worktree_id GROUP ALL;",
                        bindings,
                    )
                    .await.map(|rows| rows.into_iter().next())
            })
        })
        .await
        .expect("count raw canonical registry receipts")
        .map_or(0, |row| row.count)
}

fn registry_record_id(worktree_id: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"handshake.worktree-vm-binding.v1\0");
    digest.update(format!("worktree-vm:{worktree_id}").as_bytes());
    hex::encode(digest.finalize())
}

#[tokio::test]
async fn durable_binding_survives_registry_restart_and_terminalizes() {
    let mut harness = StoreHarness::create("restart").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-restart");
    let worktree_id = format!("wt-mt023-restart-{}", Uuid::now_v7());

    let owner = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    );
    let handle = owner
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create durable SurrealDB binding");
    let before_restart = receipt_history(&harness.storage, &scope, &worktree_id).await;
    assert_eq!(
        before_restart
            .iter()
            .map(|receipt| receipt.event_type.as_str())
            .collect::<Vec<_>>(),
        ["TASK_INTENT_RECORDED", "SESSION_STARTED"]
    );
    let started_receipt = before_restart[1].event_id.clone();
    drop(owner);

    let restarted_storage = harness.restart_storage().await;

    let restarted = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        restarted_storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    );
    assert_eq!(
        restarted
            .resolve_worktree_vm(&worktree_id)
            .await
            .expect("adopt durable binding after registry restart"),
        handle
    );
    let after_restart = receipt_history(&restarted_storage, &scope, &worktree_id).await;
    assert_eq!(after_restart, before_restart);
    assert_eq!(after_restart[1].event_id, started_receipt);
    assert_eq!(after_restart[1].binding_state, "active");
    assert_eq!(
        restarted
            .durable_binding(&worktree_id)
            .await
            .expect("verify receipt-linked generation after restart")
            .expect("active binding after restart")
            .generation,
        1
    );
    restarted
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("terminalize durable binding");
    let binding = restarted
        .durable_binding(&worktree_id)
        .await
        .expect("read terminal binding")
        .expect("terminal binding remains auditable");
    assert_eq!(binding.binding_state, WorktreeVmBindingState::Terminated);
    let after_teardown = receipt_history(&restarted_storage, &scope, &worktree_id).await;
    assert_eq!(
        after_teardown
            .iter()
            .map(|receipt| receipt.event_type.as_str())
            .collect::<Vec<_>>(),
        [
            "TASK_INTENT_RECORDED",
            "SESSION_STARTED",
            "SESSION_COMPLETED"
        ]
    );
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 1);
    restarted
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("terminal retry is idempotent");
    assert_eq!(
        receipt_history(&restarted_storage, &scope, &worktree_id).await,
        after_teardown,
        "terminal retry must not append a duplicate receipt"
    );
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 1);
    drop(restarted);
    drop(restarted_storage);
    harness.close().await;
}

#[tokio::test]
async fn snapshot_restore_receipts_are_atomic_and_restart_stable() {
    let mut harness = StoreHarness::create("restore-receipts").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-restore-receipts");
    let worktree_id = format!("wt-mt023-restore-receipts-{}", Uuid::now_v7());
    let registry = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    );
    registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create warm source VM");
    let manifest = registry
        .snapshot_warm_model(
            &worktree_id,
            "mt023-model-sha256",
            "/models/mt023.gguf",
            &ready_frame("mt023-model-sha256", "/models/mt023.gguf"),
        )
        .await
        .expect("snapshot with canonical receipt");
    registry
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("terminalize source generation");
    registry
        .restore_warm_model(&manifest, "mt023-model-sha256", "/models/mt023.gguf")
        .await
        .expect("restore with canonical receipt");

    let receipts = receipt_history(&harness.storage, &scope, &worktree_id).await;
    assert_eq!(
        receipts
            .iter()
            .map(|receipt| receipt.event_type.as_str())
            .collect::<Vec<_>>(),
        [
            "TASK_INTENT_RECORDED",
            "SESSION_STARTED",
            "ARTIFACT_STORED",
            "SESSION_COMPLETED",
            "TASK_INTENT_RECORDED",
            "TRACE_REPLAYED"
        ]
    );
    let restored_receipt = receipts.last().expect("restore receipt").event_id.clone();
    assert_eq!(
        registry
            .durable_binding(&worktree_id)
            .await
            .expect("verify restored receipt-linked generation")
            .expect("restored generation exists")
            .generation,
        2
    );
    drop(registry);

    let restarted_storage = harness.restart_storage().await;
    let restarted = WorktreeVmRegistry::new_durable(
        adapter,
        restarted_storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    );
    let restored = restarted
        .durable_binding(&worktree_id)
        .await
        .expect("verify restored receipt after storage restart")
        .expect("restored binding remains durable");
    assert_eq!(restored.binding_state, WorktreeVmBindingState::Snapshotted);
    let after_restart = receipt_history(&restarted_storage, &scope, &worktree_id).await;
    assert_eq!(
        after_restart.last().expect("restart receipt").event_id,
        restored_receipt
    );
    restarted
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("clean restored generation");
    let terminal_history = receipt_history(&restarted_storage, &scope, &worktree_id).await;
    assert_eq!(terminal_history.len(), 7);
    restarted
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("restored terminal retry is idempotent");
    assert_eq!(
        receipt_history(&restarted_storage, &scope, &worktree_id).await,
        terminal_history
    );
    drop(restarted);
    drop(restarted_storage);
    harness.close().await;
}

#[tokio::test]
async fn failed_spawn_compensation_is_receipted_and_retry_advances_generation() {
    let harness = StoreHarness::create("compensation").await;
    let adapter = Arc::new(DurableAdapter::default());
    adapter.fail_next_spawn();
    let scope = exact_scope("mt023-compensation");
    let worktree_id = format!("wt-mt023-compensation-{}", Uuid::now_v7());
    let registry = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    );
    assert!(matches!(
        registry.ensure_worktree_vm(&worktree_id).await,
        Err(WorktreeVmError::Sandbox(
            SandboxAdapterError::SpawnFailed { .. }
        ))
    ));
    assert_eq!(
        registry
            .durable_binding(&worktree_id)
            .await
            .expect("compensated row is verified before non-live filtering"),
        None
    );
    let failed_receipts = receipt_history(&harness.storage, &scope, &worktree_id).await;
    assert_eq!(
        failed_receipts
            .iter()
            .map(|receipt| receipt.event_type.as_str())
            .collect::<Vec<_>>(),
        ["TASK_INTENT_RECORDED", "SESSION_FAILED"]
    );

    registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("retry creates a new receipted generation");
    let active = registry
        .durable_binding(&worktree_id)
        .await
        .expect("read retry generation")
        .expect("retry generation exists");
    assert_eq!(active.generation, 2);
    assert_eq!(active.binding_state, WorktreeVmBindingState::Active);
    let before_idempotent_retry = receipt_history(&harness.storage, &scope, &worktree_id).await;
    assert_eq!(before_idempotent_retry.len(), 4);
    registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("active ensure retry is idempotent");
    assert_eq!(
        receipt_history(&harness.storage, &scope, &worktree_id).await,
        before_idempotent_retry,
        "accepted idempotent retry must not duplicate a canonical event"
    );
    registry
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("clean retry generation");
    harness.close().await;
}

#[tokio::test]
async fn missing_or_foreign_event_receipt_fails_closed_without_vm_mutation() {
    let harness = StoreHarness::create("receipt-denial").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-receipt-denial");

    for foreign_scope in [false, true] {
        let worktree_id = format!("wt-mt023-receipt-denial-{}", Uuid::now_v7());
        let registry = WorktreeVmRegistry::new_durable(
            adapter.clone(),
            harness.storage.clone(),
            ResourceAccessContext::for_account(scope.clone()),
        );
        let handle = registry
            .ensure_worktree_vm(&worktree_id)
            .await
            .expect("create receipt-linked binding");
        let receipts = receipt_history(&harness.storage, &scope, &worktree_id).await;
        let event_id = receipts.last().expect("start receipt").event_id.clone();
        let bindings = tamper_bindings(&scope, event_id, String::new());
        let mutation = harness
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    if foreign_scope {
                        database
                            .query_values::<surrealdb::types::Value, _>(
                                r#"
                                UPDATE type::record('kernel_event_ledger', $event_id)
                                SET owner_account_id = $foreign_owner_account_id
                                WHERE owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND authenticated_session_id = $authenticated_session_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                RETURN AFTER;
                                "#,
                                bindings,
                            )
                            .await
                            .map(|rows| rows.len())
                    } else {
                        database
                            .query_values::<surrealdb::types::Value, _>(
                                r#"
                                DELETE type::record('kernel_event_ledger', $event_id)
                                WHERE owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND authenticated_session_id = $authenticated_session_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                RETURN BEFORE;
                                "#,
                                bindings,
                            )
                            .await
                            .map(|rows| rows.len())
                    }
                })
            })
            .await;
        if !foreign_scope {
            assert!(
                mutation.is_err(),
                "typed receipt reference must reject orphan creation"
            );
            assert!(registry
                .durable_binding(&worktree_id)
                .await
                .expect("rejected orphan mutation preserves readable binding")
                .is_some());
            continue;
        }
        assert_eq!(
            mutation.expect("apply exact-scope foreign-receipt counterfactual"),
            1
        );
        assert!(matches!(
            registry.durable_binding(&worktree_id).await,
            Err(WorktreeVmError::EventLedgerReceiptMissing)
                | Err(WorktreeVmError::EventLedgerReceiptMismatch)
        ));
        assert!(matches!(
            registry.ensure_worktree_vm(&worktree_id).await,
            Err(WorktreeVmError::EventLedgerReceiptMissing)
                | Err(WorktreeVmError::EventLedgerReceiptMismatch)
                | Err(WorktreeVmError::Storage(_))
        ));
        assert_eq!(
            adapter
                .status(&handle)
                .await
                .expect("original VM remains live"),
            ProcessStatus::Running
        );
    }
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 2);
    harness.close().await;
}

#[tokio::test]
async fn tampered_or_wrong_receipt_linkage_fails_closed_after_restart() {
    let mut harness = StoreHarness::create("receipt-tamper").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-receipt-tamper");

    for wrong_link in [false, true] {
        let worktree_id = format!("wt-mt023-receipt-tamper-{}", Uuid::now_v7());
        let registry = WorktreeVmRegistry::new_durable(
            adapter.clone(),
            harness.storage.clone(),
            ResourceAccessContext::for_account(scope.clone()),
        );
        let handle = registry
            .ensure_worktree_vm(&worktree_id)
            .await
            .expect("create receipt-linked binding");
        let receipts = receipt_history(&harness.storage, &scope, &worktree_id).await;
        let reserve_id = receipts[0].event_id.clone();
        let start_id = receipts[1].event_id.clone();
        let bindings = tamper_bindings(&scope, start_id, reserve_id);
        let affected = harness
            .storage
            .with_data_operation(|database| {
                Box::pin(async move {
                    if wrong_link {
                        database
                            .query_values::<surrealdb::types::Value, _>(
                                r#"
                                UPDATE worktree_vm_bindings
                                SET event_ledger_event_id = type::record('kernel_event_ledger', $replacement_event_id)
                                WHERE event_ledger_event_id = type::record('kernel_event_ledger', $event_id)
                                  AND owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND authenticated_session_id = $authenticated_session_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                RETURN AFTER;
                                "#,
                                bindings,
                            )
                            .await
                            .map(|rows| rows.len())
                    } else {
                        database
                            .query_values::<surrealdb::types::Value, _>(
                                r#"
                                UPDATE type::record('kernel_event_ledger', $event_id)
                                SET payload.binding_state = 'terminated'
                                WHERE owner_account_id = $owner_account_id
                                  AND actor_principal_id = $actor_principal_id
                                  AND authenticated_session_id = $authenticated_session_id
                                  AND access_space_id = $access_space_id
                                  AND workspace_id = $workspace_id
                                RETURN AFTER;
                                "#,
                                bindings,
                            )
                            .await
                            .map(|rows| rows.len())
                    }
                })
            })
            .await
            .expect("apply exact-scope receipt-link counterfactual");
        assert_eq!(affected, 1);
        assert!(matches!(
            registry.resolve_worktree_vm(&worktree_id).await,
            Err(WorktreeVmError::EventLedgerReceiptMissing)
                | Err(WorktreeVmError::EventLedgerReceiptMismatch)
        ));
        assert_eq!(
            adapter
                .status(&handle)
                .await
                .expect("receipt denial must not mutate the live VM"),
            ProcessStatus::Running
        );
        drop(registry);

        let restarted_storage = harness.restart_storage().await;
        let restarted = WorktreeVmRegistry::new_durable(
            adapter.clone(),
            restarted_storage,
            ResourceAccessContext::for_account(scope.clone()),
        );
        assert!(matches!(
            restarted.durable_binding(&worktree_id).await,
            Err(WorktreeVmError::EventLedgerReceiptMissing)
                | Err(WorktreeVmError::EventLedgerReceiptMismatch)
        ));
    }
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 2);
    harness.close().await;
}

#[tokio::test]
async fn duplicate_receipt_identity_is_rejected_without_linkage_mutation() {
    let harness = StoreHarness::create("receipt-duplicate").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-receipt-duplicate");
    let worktree_id = format!("wt-mt023-receipt-duplicate-{}", Uuid::now_v7());
    let registry = WorktreeVmRegistry::new_durable(
        adapter,
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    );
    registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create receipt-linked binding");
    let receipts = receipt_history(&harness.storage, &scope, &worktree_id).await;
    let bindings = tamper_bindings(
        &scope,
        receipts[1].event_id.clone(),
        receipts[0].event_id.clone(),
    );
    let duplicate = harness
        .storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<surrealdb::types::Value, _>(
                        r#"
                        UPDATE type::record('kernel_event_ledger', $event_id)
                        SET idempotency_key = $replacement_event_id
                        WHERE owner_account_id = $owner_account_id
                          AND actor_principal_id = $actor_principal_id
                          AND authenticated_session_id = $authenticated_session_id
                          AND access_space_id = $access_space_id
                          AND workspace_id = $workspace_id
                        RETURN AFTER;
                        "#,
                        bindings,
                    )
                    .await
                    .map(|rows| rows.len())
            })
        })
        .await;
    assert!(
        duplicate.is_err(),
        "duplicate receipt identity must fail closed"
    );
    assert!(registry
        .durable_binding(&worktree_id)
        .await
        .expect("rejected duplicate preserves canonical linkage")
        .is_some());
    assert_eq!(
        receipt_history(&harness.storage, &scope, &worktree_id)
            .await
            .len(),
        2
    );
    registry
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("clean duplicate counterfactual binding");
    harness.close().await;
}

#[tokio::test]
async fn incomplete_scope_fails_before_storage_or_spawn() {
    let harness = StoreHarness::create("required-scope").await;
    let adapter = Arc::new(DurableAdapter::default());

    let missing_session = ResourceScope::new(OwnerAccountId::mint(), ActorPrincipalId::mint())
        .with_access_space(AccessSpaceRef::mint())
        .with_workspace(WorkspaceScopeRef::new("mt023-missing-session").unwrap());
    let registry = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(missing_session),
    );
    let missing_session_worktree = "wt-missing-session";
    assert!(matches!(
        registry.ensure_worktree_vm(missing_session_worktree).await,
        Err(WorktreeVmError::AuthenticatedSessionScopeRequired)
    ));
    assert_eq!(
        unscoped_event_count(&harness.storage, missing_session_worktree).await,
        0
    );

    let missing_access_space = ResourceScope::new(OwnerAccountId::mint(), ActorPrincipalId::mint())
        .with_session(AuthenticatedSessionRef::mint())
        .with_workspace(WorkspaceScopeRef::new("mt023-missing-space").unwrap());
    let registry = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(missing_access_space),
    );
    let missing_space_worktree = "wt-missing-space";
    assert!(matches!(
        registry.ensure_worktree_vm(missing_space_worktree).await,
        Err(WorktreeVmError::AccessSpaceScopeRequired)
    ));
    assert_eq!(
        unscoped_event_count(&harness.storage, missing_space_worktree).await,
        0
    );

    let missing_workspace = ResourceScope::new(OwnerAccountId::mint(), ActorPrincipalId::mint())
        .with_session(AuthenticatedSessionRef::mint())
        .with_access_space(AccessSpaceRef::mint());
    let registry = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(missing_workspace),
    );
    let missing_workspace_worktree = "wt-missing-workspace";
    assert!(matches!(
        registry
            .ensure_worktree_vm(missing_workspace_worktree)
            .await,
        Err(WorktreeVmError::WorkspaceScopeRequired)
    ));
    assert_eq!(
        unscoped_event_count(&harness.storage, missing_workspace_worktree).await,
        0
    );
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 0);

    harness.close().await;
}

#[tokio::test]
async fn exact_scope_mismatch_fails_before_a_second_spawn() {
    let harness = StoreHarness::create("scope").await;
    let adapter = Arc::new(DurableAdapter::default());
    let owner_scope = exact_scope("mt023-scope");
    let worktree_id = format!("wt-mt023-scope-{}", Uuid::now_v7());
    let owner = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(owner_scope.clone()),
    );
    owner
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create owner binding");
    let original = owner
        .durable_binding(&worktree_id)
        .await
        .expect("read owner binding")
        .expect("owner binding exists");

    let owner_session = owner_scope.authenticated_session.expect("owner session");
    let owner_space = owner_scope.access_space.expect("owner AccessSpace");
    let owner_workspace = owner_scope.workspace.clone().expect("owner workspace");
    let denied_scopes = [
        ResourceScope::new(OwnerAccountId::mint(), owner_scope.actor_principal_id)
            .with_session(owner_session)
            .with_access_space(owner_space)
            .with_workspace(owner_workspace.clone()),
        ResourceScope::new(owner_scope.owner_account_id, ActorPrincipalId::mint())
            .with_session(owner_session)
            .with_access_space(owner_space)
            .with_workspace(owner_workspace.clone()),
        ResourceScope::new(owner_scope.owner_account_id, owner_scope.actor_principal_id)
            .with_session(owner_session)
            .with_access_space(AccessSpaceRef::mint())
            .with_workspace(owner_workspace.clone()),
        ResourceScope::new(owner_scope.owner_account_id, owner_scope.actor_principal_id)
            .with_session(owner_session)
            .with_access_space(owner_space)
            .with_workspace(
                WorkspaceScopeRef::new("mt023-other-workspace")
                    .expect("valid counterfactual workspace"),
            ),
    ];
    for denied_scope in denied_scopes {
        let event_count_before = unscoped_event_count(&harness.storage, &worktree_id).await;
        let denied = WorktreeVmRegistry::new_durable(
            adapter.clone(),
            harness.storage.clone(),
            ResourceAccessContext::for_account(denied_scope),
        );
        let denial = denied.ensure_worktree_vm(&worktree_id).await;
        assert!(matches!(
            denial,
            Err(WorktreeVmError::ScopeDenied(
                ScopeDenied::ExactAttributionMismatch
            ))
        ));
        assert_constant_scope_denial(&denial, &worktree_id);
        assert_eq!(
            denied
                .durable_binding(&worktree_id)
                .await
                .expect("denied scope read is non-disclosing"),
            None
        );
        assert!(matches!(
            denied.snapshot(&worktree_id).await,
            Err(WorktreeVmError::NotBound { .. })
        ));
        denied
            .teardown_worktree_vm(&worktree_id)
            .await
            .expect("denied teardown is non-disclosing and side-effect free");
        assert_eq!(adapter.snapshot_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            unscoped_event_count(&harness.storage, &worktree_id).await,
            event_count_before,
            "one-field scope mismatch must emit no canonical event"
        );
        assert_eq!(
            adapter
                .status(&original.process_handle)
                .await
                .expect("owner handle remains observable after denied teardown"),
            ProcessStatus::Running
        );
        assert_eq!(
            owner
                .durable_binding(&worktree_id)
                .await
                .expect("read owner binding after denied attempt")
                .expect("owner binding remains present"),
            original
        );
    }
    // Another login of the same person: no access to the running VM and no second one.
    let event_count_before = unscoped_event_count(&harness.storage, &worktree_id).await;
    let later = registry_for(&adapter, &harness, &next_login(&owner_scope));
    assert_end_not_proven(&later.ensure_worktree_vm(&worktree_id).await);
    assert_eq!(
        later
            .durable_binding(&worktree_id)
            .await
            .expect("read of another login is non-disclosing"),
        None
    );
    assert!(matches!(
        later.snapshot(&worktree_id).await,
        Err(WorktreeVmError::NotBound { .. })
    ));
    assert_still_open(&later.teardown_worktree_vm(&worktree_id).await, "active");
    assert_eq!(adapter.snapshot_count.load(Ordering::SeqCst), 0);
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        unscoped_event_count(&harness.storage, &worktree_id).await,
        event_count_before
    );
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 1);
    // DX-172-VM-SCOPE-SENTINEL-01 owner positive control: the exact owner's repeat ensure still
    // resolves its own durable binding without a second spawn or a new reservation.
    owner
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("owner repeat ensure resolves its own binding");
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        owner
            .durable_binding(&worktree_id)
            .await
            .expect("read owner binding after repeat ensure")
            .expect("owner binding remains present"),
        original
    );

    owner
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("clean owner binding");
    drop(owner);
    harness.close().await;
}

#[tokio::test]
async fn durable_raw_snapshot_restore_fails_before_adapter_restore() {
    let harness = StoreHarness::create("raw-restore").await;
    let adapter = Arc::new(DurableAdapter::default());
    let registry = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(exact_scope("mt023-raw-restore")),
    );
    let worktree_id = format!("wt-mt023-raw-restore-{}", Uuid::now_v7());
    let snapshot = SnapshotRef::new(
        AdapterId::new("cloud_hypervisor"),
        "/mt023-snapshots/unattributed",
    );

    assert!(matches!(
        registry.restore(&worktree_id, &snapshot).await,
        Err(WorktreeVmError::SnapshotSourceMissing)
    ));
    assert_eq!(adapter.restore_count.load(Ordering::SeqCst), 0);
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        registry
            .durable_binding(&worktree_id)
            .await
            .expect("query exact durable scope after denied restore"),
        None
    );
    assert_eq!(
        unscoped_event_count(&harness.storage, &worktree_id).await,
        0
    );

    drop(registry);
    harness.close().await;
}

#[test]
fn every_durable_surreal_query_block_predicates_all_five_scope_fields() {
    // Normalized: a Windows checkout (core.autocrlf) has CRLF; the multi-line anchor below is LF.
    let source = include_str!("../src/swarm_orchestration/worktree_vm_registry.rs").replace("\r\n", "\n");
    let source = source.as_str();
    let query_anchors = [
        "LET $existing = (SELECT binding_id",
        "worktree VM compensation EventLedger receipt",
        "worktree VM bind EventLedger receipt",
        "worktree VM snapshot EventLedger receipt",
        "worktree VM teardown EventLedger receipt",
        "SELECT event_id, event_sequence\n                            FROM kernel_event_ledger",
        "FROM type::record('worktree_vm_bindings', $record_id)",
    ];
    let predicates = [
        "owner_account_id = $owner_account_id",
        "actor_principal_id = $actor_principal_id",
        "authenticated_session_id = $authenticated_session_id",
        "access_space_id = $access_space_id",
        "workspace_id = $workspace_id",
    ];

    for anchor in query_anchors {
        let start = source
            .find(anchor)
            .unwrap_or_else(|| panic!("missing durable query anchor: {anchor}"));
        let tail = &source[start..];
        let end = tail
            .find("\"#,")
            .unwrap_or_else(|| panic!("unterminated durable query block: {anchor}"));
        let query = &tail[..end];
        for predicate in predicates {
            assert!(
                query.contains(predicate),
                "durable query `{anchor}` omits `{predicate}`"
            );
        }
    }

    // The reservation is one LET-bound IF: CREATE for a new binding, UPDATE for the scoped
    // existing one (worktree_vm_registry.rs reservation query). Both branches must stamp all
    // five scope fields.
    let (reservation_create, reservation_update) = {
        let start = source
            .find("LET $stored = IF array::len($existing) = 0 {")
            .expect("reservation create block");
        let tail = &source[start..];
        let split = tail.find("} ELSE {").expect("reservation update branch");
        let end = tail.find("};").expect("reservation create terminator");
        assert!(tail[..split].contains("CREATE $record CONTENT"), "reservation creates the record");
        assert!(tail[split..end].contains("UPDATE $record CONTENT"), "reservation updates the record");
        (&tail[..split], &tail[split..end])
    };
    for field in [
        "owner_account_id: $owner_account_id",
        "actor_principal_id: $actor_principal_id",
        "authenticated_session_id: $authenticated_session_id",
        "access_space_id: $access_space_id",
        "workspace_id: $workspace_id",
        "adapter_id: $planned_adapter_id",
        "process_handle_json: $planned_process_handle_json",
    ] {
        assert!(
            reservation_create.contains(field),
            "durable reservation omits `{field}`"
        );
        assert!(
            reservation_update.contains(field),
            "durable reservation update omits `{field}`"
        );
    }

    // A new VM may replace a binding of an earlier login. The query for it names the person and
    // the place, its receipt must belong to the login of the row, and the replacement names the
    // row exactly as it was read.
    let own_row = {
        let start = source
            .find("async fn select_own_row(")
            .expect("own row query");
        let tail = &source[start..];
        &tail[..tail.find("\"#,").expect("own row query end")]
    };
    for predicate in predicates
        .iter()
        .filter(|predicate| !predicate.contains("session"))
    {
        assert!(
            own_row.contains(predicate),
            "own row query omits `{predicate}`"
        );
    }
    let reservation = {
        let start = source
            .find("LET $existing = (SELECT binding_id")
            .expect("reservation query");
        let tail = &source[start..];
        &tail[..tail.find("\"#,").expect("reservation query end")]
    };
    assert!(reservation
        .contains("event_ledger_event_id.authenticated_session_id = authenticated_session_id"));
    for fence in [
        "binding_id = $prior_binding_id",
        "binding_state = $prior_binding_state",
        "generation = $prior_generation",
        "process_handle_json = $prior_process_handle_json",
        "authenticated_session_id = $prior_authenticated_session_id",
        "owner_account_id = $owner_account_id",
        "actor_principal_id = $actor_principal_id",
        "access_space_id = $access_space_id",
        "workspace_id = $workspace_id",
    ] {
        assert!(
            reservation_update.contains(fence),
            "reservation update omits `{fence}`"
        );
    }
    assert_eq!(
        source.matches("FROM worktree_vm_bindings").count(),
        0,
        "every read names the record of its worktree"
    );

    // The binding's typed EventLedger reference is declared in the canonical schema, not in the
    // registry source.
    assert!(
        include_str!("../src/storage/surreal/schema.surql").contains(
            "DEFINE FIELD OVERWRITE event_ledger_event_id ON TABLE worktree_vm_bindings TYPE record<kernel_event_ledger> ASSERT record::exists($value)"
        ),
        "worktree VM binding omits its typed EventLedger reference"
    );
    for required in [
        "CREATE type::record('kernel_event_ledger', $event_id)",
        "event_ledger_event_id = type::record('kernel_event_ledger', $event_id)",
        "IF array::len($prior) != 0",
        "LIMIT 2",
        "EventLedgerReceiptMissing",
        "EventLedgerReceiptAmbiguous",
        "EventLedgerReceiptMismatch",
        "event_sequence > 0",
    ] {
        assert!(
            source.contains(required),
            "registry omits canonical receipt guard `{required}`"
        );
    }
}

#[test]
fn mt023_owned_sources_have_no_forbidden_database_backend_tokens() {
    let registry = include_str!("../src/swarm_orchestration/worktree_vm_registry.rs");
    let test = include_str!("worktree_vm_registry_surreal_tests.rs");
    let owned_sources = format!("{registry}\n{test}").to_ascii_lowercase();
    for (prefix, suffix) in [
        ("post", "gres"),
        ("sql", "ite"),
        ("sql", "x"),
        ("pg", "pool"),
    ] {
        let forbidden = format!("{prefix}{suffix}");
        assert!(
            !owned_sources.contains(&forbidden),
            "MT-023 owned source contains forbidden backend token `{forbidden}`"
        );
    }
}

#[tokio::test]
async fn concurrent_registries_share_one_durable_spawn() {
    let harness = StoreHarness::create("concurrent").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-concurrent");
    let worktree_id = format!("wt-mt023-concurrent-{}", Uuid::now_v7());
    let first = Arc::new(WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    ));
    let second = Arc::new(WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    ));
    let (first_result, second_result) = tokio::join!(
        first.ensure_worktree_vm(&worktree_id),
        second.ensure_worktree_vm(&worktree_id)
    );
    assert_eq!(
        first_result.expect("first ensure"),
        second_result.expect("second ensure")
    );
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        receipt_history(&harness.storage, &scope, &worktree_id)
            .await
            .len(),
        2
    );

    first
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("clean concurrent binding");
    drop(first);
    drop(second);
    harness.close().await;
}

#[tokio::test]
async fn snapshot_and_teardown_are_generation_fenced() {
    let harness = StoreHarness::create("snapshot").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-snapshot");
    let worktree_id = format!("wt-mt023-snapshot-{}", Uuid::now_v7());
    let registry = WorktreeVmRegistry::new_durable(
        adapter,
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope),
    );
    registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create snapshot source binding");
    let snapshot = registry
        .snapshot(&worktree_id)
        .await
        .expect("record snapshot");
    let snapshotted = registry
        .durable_binding(&worktree_id)
        .await
        .expect("read snapshotted binding")
        .expect("snapshotted binding exists");
    assert_eq!(
        snapshotted.binding_state,
        WorktreeVmBindingState::Snapshotted
    );
    assert_eq!(snapshotted.latest_snapshot.as_ref(), Some(&snapshot));

    registry
        .teardown_worktree_vm_if_current(
            &worktree_id,
            &handshake_core::swarm_orchestration::worktree_vm_registry::WorktreeVmBindingIdentity {
                binding_id: snapshotted.binding_id,
                generation: snapshotted.generation,
                process_handle: snapshotted.process_handle,
            },
        )
        .await
        .expect("generation-fenced teardown");
    drop(registry);
    harness.close().await;
}

#[tokio::test]
async fn stale_generation_cannot_teardown_successor() {
    let harness = StoreHarness::create("stale-generation").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-stale-generation");
    let worktree_id = format!("wt-mt023-stale-generation-{}", Uuid::now_v7());
    let registry = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    );

    registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create first generation");
    let first = registry
        .durable_binding(&worktree_id)
        .await
        .expect("read first generation")
        .expect("first generation exists");
    let stale_identity =
        handshake_core::swarm_orchestration::worktree_vm_registry::WorktreeVmBindingIdentity {
            binding_id: first.binding_id,
            generation: first.generation,
            process_handle: first.process_handle,
        };
    registry
        .teardown_worktree_vm_if_current(&worktree_id, &stale_identity)
        .await
        .expect("terminalize first generation");

    let successor_handle = registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create successor generation");
    let successor = registry
        .durable_binding(&worktree_id)
        .await
        .expect("read successor generation")
        .expect("successor exists");
    assert!(successor.generation > stale_identity.generation);
    let receipts_before_stale_retry = receipt_history(&harness.storage, &scope, &worktree_id).await;
    assert!(matches!(
        registry
            .teardown_worktree_vm_if_current(&worktree_id, &stale_identity)
            .await,
        Err(WorktreeVmError::StaleBinding {
            operation: "owned teardown",
            ..
        })
    ));
    assert_eq!(
        adapter.status(&successor_handle).await.unwrap(),
        ProcessStatus::Running
    );
    assert_eq!(
        receipt_history(&harness.storage, &scope, &worktree_id).await,
        receipts_before_stale_retry,
        "stale generation must not append a canonical event"
    );

    registry
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("clean successor generation");
    harness.close().await;
}

#[tokio::test]
async fn stale_process_identity_cannot_terminate_current_generation() {
    let harness = StoreHarness::create("stale-process").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-stale-process");
    let worktree_id = format!("wt-mt023-stale-process-{}", Uuid::now_v7());
    let registry = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    );
    let current_handle = registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create current generation");
    let current = registry
        .durable_binding(&worktree_id)
        .await
        .expect("read current generation")
        .expect("current generation exists");
    let stale_process =
        handshake_core::swarm_orchestration::worktree_vm_registry::WorktreeVmBindingIdentity {
            binding_id: current.binding_id,
            generation: current.generation,
            process_handle: ProcessHandle::new(
                AdapterId::new("cloud_hypervisor"),
                None,
                "mt023-forged-stale-process",
            ),
        };
    let receipts_before = receipt_history(&harness.storage, &scope, &worktree_id).await;

    assert!(matches!(
        registry
            .teardown_worktree_vm_if_current(&worktree_id, &stale_process)
            .await,
        Err(WorktreeVmError::StaleBinding {
            operation: "owned teardown",
            ..
        })
    ));
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        adapter.status(&current_handle).await.unwrap(),
        ProcessStatus::Running
    );
    assert_eq!(
        registry
            .durable_binding(&worktree_id)
            .await
            .expect("stale process denial preserves current row")
            .expect("current row remains"),
        current
    );
    assert_eq!(
        receipt_history(&harness.storage, &scope, &worktree_id).await,
        receipts_before
    );

    registry
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("clean current generation");
    harness.close().await;
}

#[tokio::test]
async fn raw_and_manifest_cross_scope_restore_emit_no_event_or_adapter_side_effect() {
    let harness = StoreHarness::create("cross-scope-restore").await;
    let adapter = Arc::new(DurableAdapter::default());
    let owner_scope = exact_scope("mt023-cross-scope-restore");
    let worktree_id = format!("wt-mt023-cross-scope-restore-{}", Uuid::now_v7());
    let owner = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(owner_scope.clone()),
    );
    owner
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create snapshot source");
    let manifest = owner
        .snapshot_warm_model(
            &worktree_id,
            "mt023-cross-scope-model",
            "/models/mt023-cross-scope.gguf",
            &ready_frame("mt023-cross-scope-model", "/models/mt023-cross-scope.gguf"),
        )
        .await
        .expect("capture exact-scope manifest");
    owner
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("terminalize snapshot source");
    let event_count_before = unscoped_event_count(&harness.storage, &worktree_id).await;
    let foreign_scope = ResourceScope::new(OwnerAccountId::mint(), owner_scope.actor_principal_id)
        .with_session(owner_scope.authenticated_session.expect("owner session"))
        .with_access_space(owner_scope.access_space.expect("owner AccessSpace"))
        .with_workspace(owner_scope.workspace.clone().expect("owner workspace"));
    let denied = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(foreign_scope),
    );

    assert!(matches!(
        denied.restore(&worktree_id, &manifest.snapshot).await,
        Err(WorktreeVmError::SnapshotSourceMissing)
    ));
    assert!(matches!(
        denied
            .restore_warm_model(
                &manifest,
                "mt023-cross-scope-model",
                "/models/mt023-cross-scope.gguf",
            )
            .await,
        Err(WorktreeVmError::SnapshotScopeMismatch {
            dimension: "owner_account_id"
        })
    ));
    assert_eq!(adapter.restore_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        unscoped_event_count(&harness.storage, &worktree_id).await,
        event_count_before
    );
    assert_eq!(
        denied
            .durable_binding(&worktree_id)
            .await
            .expect("cross-scope read is non-disclosing"),
        None
    );

    drop(denied);
    drop(owner);
    harness.close().await;
}

#[tokio::test]
async fn incomplete_legacy_row_denies_without_mutation_event_or_identifier_disclosure() {
    #[derive(Debug, SurrealValue)]
    struct LegacyBindings {
        record_id: String,
        binding_id: String,
        worktree_id: String,
        owner_account_id: String,
        actor_principal_id: String,
        authenticated_session_id: String,
        access_space_id: String,
    }

    #[derive(Debug, SurrealValue)]
    struct LegacyProofRow {
        binding_id: String,
        binding_state: String,
    }

    #[derive(Debug, SurrealValue)]
    struct RecordLookupBindings {
        record_id: String,
    }

    let harness = StoreHarness::create("legacy-incomplete").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-legacy-incomplete");
    let worktree_id = format!("wt-mt023-legacy-incomplete-{}", Uuid::now_v7());
    let exact = receipt_bindings(&scope, &worktree_id);
    let record_id = registry_record_id(&worktree_id);
    let legacy_binding_id = Uuid::now_v7().to_string();
    let bindings = LegacyBindings {
        record_id: record_id.clone(),
        binding_id: legacy_binding_id.clone(),
        worktree_id: worktree_id.clone(),
        owner_account_id: exact.owner_account_id,
        actor_principal_id: exact.actor_principal_id,
        authenticated_session_id: exact.authenticated_session_id,
        access_space_id: exact.access_space_id,
    };
    harness
        .storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<surrealdb::types::Value, _>(
                        r#"
                        OPTION IMPORT;
                        CREATE type::record('worktree_vm_bindings', $record_id) CONTENT {
                            binding_id: $binding_id,
                            worktree_id: $worktree_id,
                            adapter_id: 'cloud_hypervisor',
                            process_handle_json: '{}',
                            latest_snapshot_json: NONE,
                            binding_state: 'active',
                            generation: 1,
                            failure_reason: NONE,
                            reservation_id: NONE,
                            owner_account_id: $owner_account_id,
                            actor_principal_id: $actor_principal_id,
                            authenticated_session_id: $authenticated_session_id,
                            access_space_id: $access_space_id,
                            updated_at_unix_ms: 0
                        } RETURN binding_id, binding_state;
                        "#,
                        bindings,
                    )
                    .await
            })
        })
        .await
        .expect("seed incomplete legacy row");
    let registry = WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope),
    );

    let outcome = registry.ensure_worktree_vm(&worktree_id).await;
    assert!(
        matches!(
            &outcome,
            Err(WorktreeVmError::ScopeDenied(
                ScopeDenied::ExactAttributionMismatch
            ))
        ),
        "incomplete legacy binding must be denied: {outcome:?}"
    );
    assert_constant_scope_denial(&outcome, &worktree_id);
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        unscoped_event_count(&harness.storage, &worktree_id).await,
        0
    );
    assert_eq!(
        registry
            .durable_binding(&worktree_id)
            .await
            .expect("legacy row is non-disclosing"),
        None
    );
    let proof = harness
        .storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<LegacyProofRow, _>(
                        "SELECT binding_id, binding_state FROM type::record('worktree_vm_bindings', $record_id);",
                        RecordLookupBindings { record_id },
                    )
                    .await.map(|rows| rows.into_iter().next())
            })
        })
        .await
        .expect("read raw legacy row")
        .expect("legacy row remains present");
    assert_eq!(proof.binding_id, legacy_binding_id);
    assert_eq!(proof.binding_state, "active");

    drop(registry);
    harness.close().await;
}

#[tokio::test]
async fn deterministic_failure_between_event_and_state_writes_rolls_back_both() {
    #[derive(Debug, SurrealValue)]
    struct AtomicFailureBindings {
        event_id: String,
        record_id: String,
        worktree_id: String,
        binding_id: String,
        owner_account_id: String,
        actor_principal_id: String,
        authenticated_session_id: String,
        access_space_id: String,
        workspace_id: String,
    }

    let harness = StoreHarness::create("atomic-rollback").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt023-atomic-rollback");
    let worktree_id = format!("wt-mt023-atomic-rollback-{}", Uuid::now_v7());
    let registry = WorktreeVmRegistry::new_durable(
        adapter,
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    );
    registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("create rollback probe binding");
    let binding_before = registry
        .durable_binding(&worktree_id)
        .await
        .expect("read rollback probe binding")
        .expect("rollback probe binding exists");
    let receipts_before = receipt_history(&harness.storage, &scope, &worktree_id).await;
    let exact = receipt_bindings(&scope, &worktree_id);
    let bindings = AtomicFailureBindings {
        event_id: format!("wvm-atomic-rollback-{}", Uuid::now_v7()),
        record_id: receipts_before[0].record_id.clone(),
        worktree_id: worktree_id.clone(),
        binding_id: binding_before.binding_id.to_string(),
        owner_account_id: exact.owner_account_id,
        actor_principal_id: exact.actor_principal_id,
        authenticated_session_id: exact.authenticated_session_id,
        access_space_id: exact.access_space_id,
        workspace_id: exact.workspace_id,
    };
    let failed = harness
        .storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<ReceiptProofRow, _>(
                        r#"
                        BEGIN TRANSACTION;
                        LET $current = (SELECT binding_id FROM type::record('worktree_vm_bindings', $record_id)
                            WHERE binding_id = $binding_id
                              AND owner_account_id = $owner_account_id
                              AND actor_principal_id = $actor_principal_id
                              AND authenticated_session_id = $authenticated_session_id
                              AND access_space_id = $access_space_id
                              AND workspace_id = $workspace_id LIMIT 1);
                        IF array::len($current) != 1 { THROW 'MT-023 atomic probe scope/fence missing'; };
                        CREATE type::record('kernel_event_ledger', $event_id) CONTENT {
                            event_id: $event_id, event_version: 'kernel_event_v1',
                            kernel_task_run_id: $workspace_id,
                            session_run_id: $authenticated_session_id,
                            aggregate_type: 'worktree_vm_binding', aggregate_id: $record_id,
                            idempotency_key: $event_id, event_type: 'SESSION_FAILED',
                            actor_kind: 'operator', actor_id: $actor_principal_id,
                            causation_id: NONE, correlation_id: $record_id,
                            payload_hash: 'deterministic-rollback-probe',
                            source_component: 'worktree_vm_registry',
                            payload: { transition_event_type: 'SESSION_FAILED',
                                record_id: $record_id, worktree_id: $worktree_id,
                                binding_id: $binding_id, binding_state: 'failed' },
                            wsids: [$workspace_id],
                            owner_account_id: $owner_account_id,
                            actor_principal_id: $actor_principal_id,
                            authenticated_session_id: $authenticated_session_id,
                            access_space_id: $access_space_id,
                            workspace_id: $workspace_id,
                            created_at: time::now()
                        };
                        THROW 'MT-023 deterministic failure after event write';
                        UPDATE type::record('worktree_vm_bindings', $record_id)
                            SET binding_state = 'failed'
                            WHERE binding_id = $binding_id
                              AND owner_account_id = $owner_account_id
                              AND actor_principal_id = $actor_principal_id
                              AND authenticated_session_id = $authenticated_session_id
                              AND access_space_id = $access_space_id
                              AND workspace_id = $workspace_id;
                        COMMIT TRANSACTION;
                        "#,
                        bindings,
                    )
                    .await
            })
        })
        .await;
    // The event write must be accepted by the schema so that the rollback is caused by the
    // deterministic THROW after it; a schema rejection of the event fails earlier and proves nothing.
    let failed = failed.expect_err("deterministic transaction probe must fail");
    assert!(
        matches!(&failed, handshake_core::storage::surreal::SurrealStorageError::Database(error)
            if error.is_thrown() && error.message().contains("MT-023 deterministic failure after event write")),
        "probe must fail at its THROW after the event write, not earlier: {failed}"
    );
    assert_eq!(
        registry
            .durable_binding(&worktree_id)
            .await
            .expect("read binding after rollback")
            .expect("binding survives rollback"),
        binding_before
    );
    assert_eq!(
        receipt_history(&harness.storage, &scope, &worktree_id).await,
        receipts_before,
        "event creation must roll back with the rejected state mutation"
    );

    registry
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("clean rollback probe binding");
    harness.close().await;
}

/// DX-172-VM-SCOPE-SENTINEL-01: a scope denial is byte-identical to the constant
/// ExactAttributionMismatch denial (2.3.13.12.3 #7) and names no identifier.
fn assert_constant_scope_denial<T: std::fmt::Debug>(denial: &Result<T, WorktreeVmError>, worktree_id: &str) {
    let constant = WorktreeVmError::ScopeDenied(ScopeDenied::ExactAttributionMismatch);
    let error = denial.as_ref().err().expect("scope denial");
    assert_eq!(format!("{error:?}"), format!("{constant:?}"));
    assert_eq!(error.to_string(), constant.to_string());
    for text in [format!("{error:?}"), error.to_string()] {
        assert!(!text.contains(worktree_id), "denial names the worktree: {text}");
        assert!(!text.contains("worktree_vm_bindings"), "denial names the record table: {text}");
        assert!(!text.contains("HSK-WORKTREE-VM-SCOPE-DENIED"), "denial leaks the internal sentinel: {text}");
    }
}

/// The same person in the same place after a new login.
fn next_login(scope: &ResourceScope) -> ResourceScope {
    scope.clone().with_session(AuthenticatedSessionRef::mint())
}

fn registry_for(
    adapter: &Arc<DurableAdapter>,
    harness: &StoreHarness,
    scope: &ResourceScope,
) -> WorktreeVmRegistry {
    WorktreeVmRegistry::new_durable(
        adapter.clone(),
        harness.storage.clone(),
        ResourceAccessContext::for_account(scope.clone()),
    )
}

fn assert_end_not_proven<T: std::fmt::Debug>(outcome: &Result<T, WorktreeVmError>) {
    assert!(
        matches!(outcome, Err(WorktreeVmError::DurableHandleUnavailable { reason, .. })
            if reason.contains("is not proven")),
        "expected a refusal without a proven end: {outcome:?}"
    );
}

#[derive(Debug, Clone, SurrealValue)]
struct ProcessStartSeed {
    process_uuid: Uuid,
    adapter_id: String,
    sandbox_internal_id: String,
    handle_id: String,
    stop_reason: Option<String>,
    owner_account_id: String,
    actor_principal_id: String,
    authenticated_session_id: String,
    access_space_id: String,
    workspace_id: String,
}

fn start_of(handle: &ProcessHandle, scope: &ResourceScope) -> ProcessStartSeed {
    let exact = receipt_bindings(scope, "unused");
    ProcessStartSeed {
        process_uuid: Uuid::now_v7(),
        adapter_id: handle.adapter_id.to_string(),
        sandbox_internal_id: handle.sandbox_internal_id.clone(),
        handle_id: handle.id.to_string(),
        stop_reason: None,
        owner_account_id: exact.owner_account_id,
        actor_principal_id: exact.actor_principal_id,
        authenticated_session_id: exact.authenticated_session_id,
        access_space_id: exact.access_space_id,
        workspace_id: exact.workspace_id,
    }
}

async fn seed_process_start(storage: &SurrealStorage, seed: ProcessStartSeed) {
    storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<surrealdb::types::Value, _>(
                        r#"
                        CREATE type::record('kernel_process_lifecycle', <string>$process_uuid) CONTENT {
                            process_uuid: $process_uuid,
                            sandbox_adapter_id: $adapter_id,
                            sandbox_internal_id: $sandbox_internal_id,
                            engine_kind: 'llama_cpp',
                            started_at: time::now(),
                            stopped_at: IF $stop_reason = NONE { NONE } ELSE { time::now() },
                            stop_reason: $stop_reason,
                            owner_role: 'mt172-test',
                            metadata: { sandbox_handle_id: $handle_id },
                            owner_account_id: $owner_account_id,
                            actor_principal_id: $actor_principal_id,
                            authenticated_session_id: $authenticated_session_id,
                            access_space_id: $access_space_id,
                            workspace_id: $workspace_id
                        } RETURN VALUE process_uuid;
                        "#,
                        seed,
                    )
                    .await
            })
        })
        .await
        .expect("seed a START row");
}

#[tokio::test]
async fn a_new_login_replaces_only_a_vm_that_has_ended() {
    #[derive(Debug, SurrealValue)]
    struct ChainRow {
        event_id: String,
        event_sequence: i64,
        causation_id: Option<String>,
    }
    #[derive(Debug, SurrealValue)]
    struct ChainBindings {
        worktree_id: String,
    }

    let harness = StoreHarness::create("new-login").await;
    let adapter = Arc::new(DurableAdapter::default());
    let mut scope = exact_scope("mt172-new-login");
    let worktree_id = format!("wt-mt172-new-login-{}", Uuid::now_v7());
    let mut handle = registry_for(&adapter, &harness, &scope)
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("first login starts a VM");
    // A STOP in the process ledger is no proof: a dropped holder writes one as well.
    seed_process_start(
        &harness.storage,
        ProcessStartSeed {
            stop_reason: Some("reserved-lifecycle-holder-dropped".to_owned()),
            ..start_of(&handle, &scope)
        },
    )
    .await;

    let events = unscoped_event_count(&harness.storage, &worktree_id).await;
    for answer in [
        Some(ProcessStatus::Running),
        Some(ProcessStatus::Orphaned),
        None,
    ] {
        adapter.answer(&handle, answer);
        let later = registry_for(&adapter, &harness, &next_login(&scope));
        assert_end_not_proven(&later.ensure_worktree_vm(&worktree_id).await);
    }
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        unscoped_event_count(&harness.storage, &worktree_id).await,
        events
    );

    // Another person gets the constant refusal, also when the VM has ended.
    adapter.answer(&handle, Some(ProcessStatus::Ended));
    let mut foreign = next_login(&scope);
    foreign.actor_principal_id = ActorPrincipalId::mint();
    let denial = registry_for(&adapter, &harness, &foreign)
        .ensure_worktree_vm(&worktree_id)
        .await;
    assert_constant_scope_denial(&denial, &worktree_id);
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 1);

    let mut generation = 1;
    for answer in [
        ProcessStatus::Ended,
        ProcessStatus::Exited { code: 0 },
        ProcessStatus::Killed {
            by_signal: Signal::Kill,
        },
    ] {
        adapter.answer(&handle, Some(answer));
        scope = next_login(&scope);
        let later = registry_for(&adapter, &harness, &scope);
        let started = later
            .ensure_worktree_vm(&worktree_id)
            .await
            .expect("a later login replaces an ended VM");
        assert_ne!(started, handle);
        generation += 1;
        let binding = later
            .durable_binding(&worktree_id)
            .await
            .expect("read the new binding")
            .expect("the new login owns the binding");
        assert_eq!(binding.generation, generation);
        assert_eq!(binding.process_handle, started);
        handle = started;
    }
    // The same login after a crash of its VM.
    adapter.answer(&handle, Some(ProcessStatus::Ended));
    registry_for(&adapter, &harness, &scope)
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("the same login replaces its ended VM");

    let bindings = ChainBindings {
        worktree_id: worktree_id.clone(),
    };
    let chain = harness
        .storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<ChainRow, _>(
                        "SELECT event_id, event_sequence, causation_id FROM kernel_event_ledger WHERE payload.worktree_id = $worktree_id ORDER BY event_sequence ASC;",
                        bindings,
                    )
                    .await
            })
        })
        .await
        .expect("read the receipts of every login");
    assert_eq!(
        chain.len(),
        10,
        "a reservation and a start for each of five VMs"
    );
    for pair in chain.windows(2) {
        assert!(pair[0].event_sequence < pair[1].event_sequence);
        assert_eq!(
            pair[1].causation_id.as_deref(),
            Some(pair[0].event_id.as_str())
        );
    }
    harness.close().await;
}

#[tokio::test]
async fn one_of_two_new_logins_replaces_a_terminated_vm() {
    let harness = StoreHarness::create("two-logins").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt172-two-logins");
    let worktree_id = format!("wt-mt172-two-logins-{}", Uuid::now_v7());
    let first = registry_for(&adapter, &harness, &scope);
    first
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("first login starts a VM");
    first
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("first login ends its VM");

    let left = registry_for(&adapter, &harness, &next_login(&scope));
    let right = registry_for(&adapter, &harness, &next_login(&scope));
    let (left, right) = tokio::join!(
        left.ensure_worktree_vm(&worktree_id),
        right.ensure_worktree_vm(&worktree_id)
    );
    let refused = match (left, right) {
        (Ok(_), refused @ Err(_)) | (refused @ Err(_), Ok(_)) => refused,
        both => panic!("exactly one login must win: {both:?}"),
    };
    assert!(matches!(
        refused,
        Err(WorktreeVmError::DurableHandleUnavailable { .. })
    ));
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 2);
    harness.close().await;
}

#[tokio::test]
async fn a_start_that_does_not_fit_the_binding_blocks_its_replacement() {
    let harness = StoreHarness::create("other-start").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt172-other-start");
    let changes: [fn(&mut ProcessStartSeed); 7] = [
        |start| start.adapter_id = "gvisor".to_owned(),
        |start| start.sandbox_internal_id = "hsk-other-vm".to_owned(),
        |start| start.handle_id = Uuid::now_v7().to_string(),
        |start| start.owner_account_id = Uuid::now_v7().to_string(),
        |start| start.actor_principal_id = Uuid::now_v7().to_string(),
        |start| start.access_space_id = Uuid::now_v7().to_string(),
        |start| start.workspace_id = "mt172-elsewhere".to_owned(),
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let worktree_id = format!("wt-mt172-other-start-{index}-{}", Uuid::now_v7());
        let handle = registry_for(&adapter, &harness, &scope)
            .ensure_worktree_vm(&worktree_id)
            .await
            .expect("first login starts a VM");
        adapter.answer(&handle, Some(ProcessStatus::Ended));
        let mut start = start_of(&handle, &scope);
        change(&mut start);
        seed_process_start(&harness.storage, start_of(&handle, &scope)).await;
        seed_process_start(&harness.storage, start).await;
        let events = unscoped_event_count(&harness.storage, &worktree_id).await;
        let later = registry_for(&adapter, &harness, &next_login(&scope));
        assert_end_not_proven(&later.ensure_worktree_vm(&worktree_id).await);
        assert_eq!(
            unscoped_event_count(&harness.storage, &worktree_id).await,
            events
        );
    }
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 7);
    harness.close().await;
}

#[tokio::test]
async fn a_new_login_replaces_a_released_reservation_only_after_a_confirmed_kill() {
    let harness = StoreHarness::create("released").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt172-released");
    let new_worktree = |label: &str| format!("wt-mt172-released-{label}-{}", Uuid::now_v7());

    // An adapter that refuses a start does not say that nothing runs.
    let refused_start = new_worktree("start");
    adapter.fail_next_spawn();
    registry_for(&adapter, &harness, &scope)
        .ensure_worktree_vm(&refused_start)
        .await
        .expect_err("the adapter refuses the start");
    let later = registry_for(&adapter, &harness, &next_login(&scope));
    assert_end_not_proven(&later.ensure_worktree_vm(&refused_start).await);
    registry_for(&adapter, &harness, &scope)
        .ensure_worktree_vm(&refused_start)
        .await
        .expect("the same login may try again");

    // The binding id is unique, so a handle that is already bound cannot be bound again.
    let bound = registry_for(&adapter, &harness, &scope)
        .ensure_worktree_vm(&new_worktree("bound"))
        .await
        .expect("start the VM whose handle is used again");
    for (label, status, replaced) in [
        ("killed", Some(ProcessStatus::Running), true),
        ("kill-failed", None, false),
    ] {
        let worktree_id = new_worktree(label);
        adapter.answer(&bound, status);
        *adapter.next_spawn_handle.lock().expect("spawn handle lock") = Some(bound.clone());
        registry_for(&adapter, &harness, &scope)
            .ensure_worktree_vm(&worktree_id)
            .await
            .expect_err("the handle is already bound");
        let later = registry_for(&adapter, &harness, &next_login(&scope));
        let outcome = later.ensure_worktree_vm(&worktree_id).await;
        if replaced {
            outcome.expect("the kill was confirmed");
        } else {
            assert_end_not_proven(&outcome);
        }
    }
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 2);
    harness.close().await;
}

#[tokio::test]
async fn a_new_login_restores_only_its_own_snapshot() {
    const MODEL: &str = "mt172-snapshot-model";
    const GUEST_PATH: &str = "/models/mt172-snapshot.gguf";

    let harness = StoreHarness::create("own-snapshot").await;
    let adapter = Arc::new(DurableAdapter::default());
    let first_scope = exact_scope("mt172-own-snapshot");
    let worktree_id = format!("wt-mt172-own-snapshot-{}", Uuid::now_v7());
    let first = registry_for(&adapter, &harness, &first_scope);
    first
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("first login starts a VM");
    let manifest = first
        .snapshot_warm_model(
            &worktree_id,
            MODEL,
            GUEST_PATH,
            &ready_frame(MODEL, GUEST_PATH),
        )
        .await
        .expect("first login takes a snapshot");
    let later_scope = next_login(&first_scope);

    // The VM of the snapshot still runs.
    let later = registry_for(&adapter, &harness, &later_scope);
    assert_end_not_proven(&later.restore_warm_model(&manifest, MODEL, GUEST_PATH).await);
    first
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("first login ends its VM");

    // A manifest that names another login than the one that took the snapshot.
    let mut forged = manifest.clone();
    forged
        .resource_scope
        .as_mut()
        .expect("manifest scope")
        .authenticated_session_id = later_scope
        .authenticated_session
        .map(|session| session.as_uuid());
    assert!(matches!(
        later.restore_warm_model(&forged, MODEL, GUEST_PATH).await,
        Err(WorktreeVmError::SnapshotScopeMismatch {
            dimension: "authenticated_session_id"
        })
    ));
    // Another person who writes himself into the manifest.
    let mut foreign_scope = later_scope.clone();
    foreign_scope.owner_account_id = OwnerAccountId::mint();
    let foreign = registry_for(&adapter, &harness, &foreign_scope);
    let mut taken = manifest.clone();
    taken
        .resource_scope
        .as_mut()
        .expect("manifest scope")
        .owner_account_id = foreign_scope.owner_account_id.as_uuid();
    assert!(matches!(
        foreign.restore_warm_model(&taken, MODEL, GUEST_PATH).await,
        Err(WorktreeVmError::SnapshotSourceMismatch)
    ));
    assert_eq!(adapter.restore_count.load(Ordering::SeqCst), 0);

    later
        .restore_warm_model(&manifest, MODEL, GUEST_PATH)
        .await
        .expect("a later login restores the snapshot of the same person");
    later
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("end the restored VM");

    // A fresh VM takes the binding over and keeps the reference to the snapshot.
    let fresh_scope = next_login(&first_scope);
    let fresh = registry_for(&adapter, &harness, &fresh_scope);
    fresh
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("start a fresh VM");
    let binding = fresh
        .durable_binding(&worktree_id)
        .await
        .expect("read the fresh binding")
        .expect("the fresh binding exists");
    assert_eq!(binding.binding_state, WorktreeVmBindingState::Active);
    assert_eq!(binding.latest_snapshot.as_ref(), Some(&manifest.snapshot));
    fresh
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("end the fresh VM");

    let last = registry_for(&adapter, &harness, &next_login(&first_scope));
    assert!(matches!(
        last.restore_warm_model(&forged, MODEL, GUEST_PATH).await,
        Err(WorktreeVmError::SnapshotSourceMismatch)
    ));
    assert_eq!(adapter.restore_count.load(Ordering::SeqCst), 1);
    last.restore_warm_model(&manifest, MODEL, GUEST_PATH)
        .await
        .expect("the snapshot is still usable after the replacement");
    assert_eq!(adapter.restore_count.load(Ordering::SeqCst), 2);
    harness.close().await;
}

#[derive(Debug, Clone, PartialEq, Eq, SurrealValue)]
struct StoredStart {
    binding_state: String,
    generation: i64,
    failure_reason: Option<String>,
    adapter_id: String,
    process_handle_json: String,
    latest_snapshot_json: Option<String>,
}

impl StoredStart {
    fn handle(&self) -> ProcessHandle {
        serde_json::from_str(&self.process_handle_json)
            .expect("a reader that knows no place accepts the field")
    }

    fn place(&self) -> Option<String> {
        let stored: serde_json::Value =
            serde_json::from_str(&self.process_handle_json).expect("stored handle");
        stored["place"].as_str().map(str::to_owned)
    }
}

async fn stored_start(harness: &StoreHarness, worktree_id: &str) -> StoredStart {
    #[derive(Debug, SurrealValue)]
    struct RecordBindings {
        record_id: String,
    }
    let bindings = RecordBindings {
        record_id: registry_record_id(worktree_id),
    };
    harness
        .storage
        .with_data_operation(|database| {
            Box::pin(async move {
                database
                    .query_values::<StoredStart, _>(
                        r#"
                        SELECT binding_state, generation, failure_reason, adapter_id,
                               process_handle_json, latest_snapshot_json
                        FROM type::record('worktree_vm_bindings', $record_id);
                        "#,
                        bindings,
                    )
                    .await
            })
        })
        .await
        .expect("read the stored row")
        .into_iter()
        .next()
        .expect("the row exists")
}

/// Runs a start until the adapter hangs in it, then drops it like an ended backend.
async fn cut_off<T: std::fmt::Debug>(
    adapter: &DurableAdapter,
    how: CutOff,
    start: impl std::future::Future<Output = T>,
) {
    let waits = || {
        adapter
            .cut_off_next_start
            .lock()
            .expect("cut-off lock")
            .is_some()
    };
    *adapter.cut_off_next_start.lock().expect("cut-off lock") = Some(how);
    let reached = async {
        while waits() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        outcome = start => panic!("the start must not return: {outcome:?}"),
        () = reached => {}
    }
}

fn assert_refused_with<T: std::fmt::Debug>(outcome: &Result<T, WorktreeVmError>, detail: &str) {
    assert_end_not_proven(outcome);
    let text = outcome.as_ref().err().expect("refusal").to_string();
    assert!(text.contains(detail), "{text}");
    assert!(text.contains("A later request checks it again"), "{text}");
}

#[tokio::test]
async fn a_start_that_was_cut_off_is_checked_at_the_next_request() {
    let harness = StoreHarness::create("cut-off").await;
    let adapter = Arc::new(DurableAdapter::default());
    adapter.work_in("Ubuntu:/w");
    let scope = exact_scope("mt172-cut-off");
    for (index, (how, new_login)) in [
        (CutOff::BeforeTheVm, false),
        (CutOff::BeforeTheVm, true),
        (CutOff::WithARunningVm, false),
        (CutOff::WithARunningVm, true),
    ]
    .into_iter()
    .enumerate()
    {
        let worktree_id = format!("wt-mt172-cut-off-{index}-{}", Uuid::now_v7());
        let first = registry_for(&adapter, &harness, &scope);
        cut_off(&adapter, how, first.ensure_worktree_vm(&worktree_id)).await;
        drop(first);
        let cut = stored_start(&harness, &worktree_id).await;
        assert_eq!(cut.binding_state, "reserved");
        assert_eq!(cut.adapter_id, "cloud_hypervisor");
        assert_eq!(cut.place().as_deref(), Some("Ubuntu:/w"));
        let planned = cut.handle();

        let login = if new_login {
            next_login(&scope)
        } else {
            scope.clone()
        };
        let reclaimed = adapter.reclaimed().len();
        let spawned = adapter.spawn_count.load(Ordering::SeqCst);
        for reason in [
            "VM root `/w/persistent-1` belongs to the live process 7",
            "`/w/persistent-1` exists without a record of its owner",
            "WSL is not reachable",
        ] {
            adapter.refuse_reclaim(Some(reason));
            let refused = registry_for(&adapter, &harness, &login)
                .ensure_worktree_vm(&worktree_id)
                .await;
            assert_refused_with(&refused, reason);
            assert_eq!(stored_start(&harness, &worktree_id).await, cut);
        }
        adapter.refuse_reclaim(None);

        // Another person learns nothing and ends nothing.
        let mut foreign = next_login(&scope);
        foreign.actor_principal_id = ActorPrincipalId::mint();
        let denial = registry_for(&adapter, &harness, &foreign)
            .ensure_worktree_vm(&worktree_id)
            .await;
        assert_constant_scope_denial(&denial, &worktree_id);
        assert_eq!(adapter.reclaimed().len(), reclaimed);
        assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), spawned);

        // No waiting time: the check alone decides.
        let started = registry_for(&adapter, &harness, &login)
            .ensure_worktree_vm(&worktree_id)
            .await
            .expect("the check proves the end of the earlier start");
        assert_eq!(adapter.reclaimed()[reclaimed..], [planned.clone()]);
        assert_ne!(started, planned);
        let bound = stored_start(&harness, &worktree_id).await;
        assert_eq!(bound.binding_state, "active");
        assert_eq!(bound.generation, 2);
        assert_eq!(bound.handle(), started);
        assert_eq!(bound.place().as_deref(), Some("Ubuntu:/w"));
    }
    harness.close().await;
}

#[tokio::test]
async fn a_refused_start_is_ended_at_once_or_checked_later() {
    async fn refuse_start(registry: &WorktreeVmRegistry, adapter: &DurableAdapter) -> String {
        let worktree_id = format!("wt-mt172-refused-{}", Uuid::now_v7());
        adapter.fail_next_spawn();
        assert!(matches!(
            registry.ensure_worktree_vm(&worktree_id).await,
            Err(WorktreeVmError::Sandbox(
                SandboxAdapterError::SpawnFailed { .. }
            ))
        ));
        assert_eq!(
            registry
                .durable_binding(&worktree_id)
                .await
                .expect("read the failed row"),
            None,
            "a planned handle is no binding"
        );
        worktree_id
    }

    let harness = StoreHarness::create("refused").await;
    let adapter = Arc::new(DurableAdapter::default());
    adapter.work_in("Ubuntu:/w");
    let scope = exact_scope("mt172-refused");
    let first = registry_for(&adapter, &harness, &scope);

    let proven = refuse_start(&first, &adapter).await;
    let row = stored_start(&harness, &proven).await;
    assert_eq!(row.binding_state, "failed");
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("reservation_released_vm_ended")
    );
    assert_eq!(adapter.reclaimed(), [row.handle()]);
    registry_for(&adapter, &harness, &next_login(&scope))
        .ensure_worktree_vm(&proven)
        .await
        .expect("the end is on record");
    assert_eq!(adapter.reclaimed().len(), 1, "nothing is checked twice");

    let running = "the rollback of the failed start still runs";
    for login in [scope.clone(), next_login(&scope)] {
        adapter.refuse_reclaim(Some(running));
        let unknown = refuse_start(&first, &adapter).await;
        let row = stored_start(&harness, &unknown).await;
        assert_eq!(row.failure_reason.as_deref(), Some("reservation_released"));
        let registry = registry_for(&adapter, &harness, &login);
        assert_refused_with(&registry.ensure_worktree_vm(&unknown).await, running);
        assert_eq!(stored_start(&harness, &unknown).await, row);
        adapter.refuse_reclaim(None);
        registry
            .ensure_worktree_vm(&unknown)
            .await
            .expect("a later check proves the end");
        assert_eq!(adapter.reclaimed().last(), Some(&row.handle()));
    }
    drop(first);
    harness.close().await;
}

#[tokio::test]
async fn a_hanging_check_holds_up_no_other_worktree_and_ends_with_the_shutdown() {
    const MODEL: &str = "mt172-hanging-model";
    const GUEST_PATH: &str = "/models/mt172-hanging.gguf";

    let harness = StoreHarness::create("hanging-check").await;
    let scope = exact_scope("mt172-hanging-check");
    // First the check of the start that was cut off, then the one after a refused start.
    for refused in [false, true] {
        let adapter = Arc::new(DurableAdapter::default());
        adapter.work_in("Ubuntu:/w");
        let shutdown = CancellationToken::new();
        let registry = registry_for(&adapter, &harness, &scope).with_shutdown(shutdown.clone());
        let checked = format!("wt-mt172-checked-{refused}-{}", Uuid::now_v7());
        let earlier = format!("wt-mt172-earlier-{refused}-{}", Uuid::now_v7());
        let new = format!("wt-mt172-new-{refused}-{}", Uuid::now_v7());
        registry
            .ensure_worktree_vm(&earlier)
            .await
            .expect("start a VM before the check");
        registry
            .ensure_worktree_vm(&checked)
            .await
            .expect("start the VM that leaves a snapshot");
        let manifest = registry
            .snapshot_warm_model(&checked, MODEL, GUEST_PATH, &ready_frame(MODEL, GUEST_PATH))
            .await
            .expect("take a snapshot");
        registry
            .teardown_worktree_vm(&checked)
            .await
            .expect("end the VM of the snapshot");
        if refused {
            adapter.fail_next_spawn();
        } else {
            cut_off(
                &adapter,
                CutOff::WithARunningVm,
                registry.ensure_worktree_vm(&checked),
            )
            .await;
        }

        adapter.hold_reclaim.store(true, Ordering::SeqCst);
        let others = async {
            while adapter.checks_begun.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // By now a second start, a restore, a teardown and a snapshot wait for the checked
            // worktree. They must not hold up these calls.
            tokio::time::sleep(Duration::from_millis(200)).await;
            registry
                .ensure_worktree_vm(&new)
                .await
                .expect("start a VM in another worktree");
            for other in [&new, &earlier] {
                registry
                    .teardown_worktree_vm(other)
                    .await
                    .expect("end the VM of another worktree");
            }
            assert_eq!(adapter.checks_begun.load(Ordering::SeqCst), 1);
            shutdown.cancel();
        };
        let waiting = async {
            while adapter.checks_begun.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::join!(
                registry.ensure_worktree_vm(&checked),
                registry.restore_warm_model(&manifest, MODEL, GUEST_PATH),
                registry.teardown_worktree_vm(&checked),
                registry.snapshot(&checked),
            )
        };
        let (outcome, (second, restored, _, snapshot), ()) =
            tokio::time::timeout(Duration::from_secs(35), async {
                tokio::join!(registry.ensure_worktree_vm(&checked), waiting, others)
            })
            .await
            .expect("the shutdown stays inside its limit");
        if refused {
            assert!(matches!(
                outcome,
                Err(WorktreeVmError::Sandbox(
                    SandboxAdapterError::SpawnFailed { .. }
                ))
            ));
        } else {
            assert_refused_with(&outcome, "Handshake is shutting down");
        }
        assert_refused_with(&second, "Handshake is shutting down");
        assert_refused_with(&restored, "Handshake is shutting down");
        snapshot.expect_err("no VM is bound");

        let row = stored_start(&harness, &checked).await;
        if refused {
            assert_eq!(row.binding_state, "failed");
            assert_eq!(row.failure_reason.as_deref(), Some("reservation_released"));
        } else {
            assert_eq!(row.binding_state, "reserved");
        }
        assert!(adapter.reclaimed().is_empty());

        // The next start of Handshake.
        adapter.hold_reclaim.store(false, Ordering::SeqCst);
        registry_for(&adapter, &harness, &next_login(&scope))
            .ensure_worktree_vm(&checked)
            .await
            .expect("the next start checks again");
        assert_eq!(adapter.reclaimed(), [row.handle()]);
    }
    harness.close().await;
}

#[tokio::test]
async fn a_vm_of_another_place_is_neither_ended_nor_replaced() {
    let harness = StoreHarness::create("place").await;
    let adapter = Arc::new(DurableAdapter::default());
    adapter.work_in("Ubuntu:/w");
    let scope = exact_scope("mt172-place");
    let cut = format!("wt-mt172-place-cut-{}", Uuid::now_v7());
    let bound = format!("wt-mt172-place-bound-{}", Uuid::now_v7());
    let first = registry_for(&adapter, &harness, &scope);
    cut_off(
        &adapter,
        CutOff::WithARunningVm,
        first.ensure_worktree_vm(&cut),
    )
    .await;
    let handle = first
        .ensure_worktree_vm(&bound)
        .await
        .expect("start a VM that is bound");
    // The adapter would look for it in the wrong place and find nothing.
    adapter.answer(&handle, Some(ProcessStatus::Ended));

    for place in ["Debian:/w", "Ubuntu:/elsewhere"] {
        adapter.work_in(place);
        for worktree_id in [&cut, &bound] {
            let refused = registry_for(&adapter, &harness, &next_login(&scope))
                .ensure_worktree_vm(worktree_id)
                .await;
            assert_refused_with(&refused, "`Ubuntu:/w`");
            assert_refused_with(&refused, place);
        }
    }
    assert!(adapter.reclaimed().is_empty());

    adapter.work_in("Ubuntu:/w");
    for worktree_id in [&cut, &bound] {
        registry_for(&adapter, &harness, &next_login(&scope))
            .ensure_worktree_vm(worktree_id)
            .await
            .expect("the earlier place answers");
    }
    assert_eq!(adapter.reclaimed().len(), 1, "a bound VM is never ended");
    drop(first);
    harness.close().await;
}

#[tokio::test]
async fn a_row_without_a_planned_handle_needs_a_complete_search() {
    const WORKSPACE: &str = "mt172-no-handle-workspace";

    let harness = StoreHarness::create("no-handle").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope(WORKSPACE);
    // An earlier build stored no handle before the start.
    let reserved = format!("wt-mt172-reserved-{}", Uuid::now_v7());
    let failed = format!("wt-mt172-failed-{}", Uuid::now_v7());
    let first = registry_for(&adapter, &harness, &scope);
    cut_off(
        &adapter,
        CutOff::BeforeTheVm,
        first.ensure_worktree_vm(&reserved),
    )
    .await;
    adapter.fail_next_spawn();
    first
        .ensure_worktree_vm(&failed)
        .await
        .expect_err("the adapter refuses the start");

    adapter.work_in("Ubuntu:/w");
    for worktree_id in [&reserved, &failed] {
        let row = stored_start(&harness, worktree_id).await;
        assert_eq!(row.process_handle_json, "");
        let later = registry_for(&adapter, &harness, &next_login(&scope));
        adapter.answer_search(None);
        assert_end_not_proven(&later.ensure_worktree_vm(worktree_id).await);
        for reason in [
            "VM roots of an ended or unknown Handshake are left: /w/persistent-1",
            "the search for running VMs is incomplete",
        ] {
            adapter.answer_search(Some(Err(reason)));
            let refused = later.ensure_worktree_vm(worktree_id).await;
            assert_refused_with(&refused, reason);
            assert!(!format!("{refused:?}").contains(WORKSPACE));
        }
        assert_eq!(stored_start(&harness, worktree_id).await, row);
        adapter.answer_search(Some(Ok(())));
        later
            .ensure_worktree_vm(worktree_id)
            .await
            .expect("a complete search finds no VM");
    }
    assert!(adapter.reclaimed().is_empty(), "no handle, no target");
    drop(first);
    harness.close().await;
}

#[tokio::test]
async fn the_check_ends_no_bound_vm_and_keeps_the_snapshot() {
    const MODEL: &str = "mt172-kept-model";
    const GUEST_PATH: &str = "/models/mt172-kept.gguf";

    let harness = StoreHarness::create("kept-snapshot").await;
    let adapter = Arc::new(DurableAdapter::default());
    adapter.work_in("Ubuntu:/w");
    let scope = exact_scope("mt172-kept-snapshot");
    let worktree_id = format!("wt-mt172-kept-snapshot-{}", Uuid::now_v7());
    let first = registry_for(&adapter, &harness, &scope);
    let bound = first
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("first login starts a VM");
    let later = registry_for(&adapter, &harness, &next_login(&scope));
    assert_end_not_proven(&later.ensure_worktree_vm(&worktree_id).await);
    let manifest = first
        .snapshot_warm_model(
            &worktree_id,
            MODEL,
            GUEST_PATH,
            &ready_frame(MODEL, GUEST_PATH),
        )
        .await
        .expect("first login takes a snapshot");
    assert_end_not_proven(&later.ensure_worktree_vm(&worktree_id).await);
    assert_end_not_proven(&later.restore_warm_model(&manifest, MODEL, GUEST_PATH).await);
    assert!(
        adapter.reclaimed().is_empty(),
        "neither an active nor a snapshotted VM"
    );
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        adapter.status(&bound).await.expect("the VM is known"),
        ProcessStatus::Running
    );
    first
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("first login ends its VM");
    let snapshot = stored_start(&harness, &worktree_id)
        .await
        .latest_snapshot_json;
    assert!(snapshot.is_some());

    // One restore is cut off, and then the next one as well.
    for how in [CutOff::BeforeTheVm, CutOff::WithARunningVm] {
        let registry = registry_for(&adapter, &harness, &next_login(&scope));
        cut_off(
            &adapter,
            how,
            registry.restore_warm_model(&manifest, MODEL, GUEST_PATH),
        )
        .await;
        let row = stored_start(&harness, &worktree_id).await;
        assert_eq!(row.binding_state, "reserved");
        assert!(row
            .handle()
            .sandbox_internal_id
            .starts_with("hsk-ch-restored-"));
        assert_eq!(row.latest_snapshot_json, snapshot);
    }
    let planned = stored_start(&harness, &worktree_id).await.handle();
    let last = registry_for(&adapter, &harness, &next_login(&scope));
    let restored = last
        .restore_warm_model(&manifest, MODEL, GUEST_PATH)
        .await
        .expect("the snapshot, its manifest and its source are still there");
    let row = stored_start(&harness, &worktree_id).await;
    assert_eq!(row.binding_state, "snapshotted");
    assert_eq!(row.handle(), restored);
    assert_eq!(row.latest_snapshot_json, snapshot);
    let reclaimed = adapter.reclaimed();
    assert_eq!(reclaimed.len(), 2, "only the two starts that were cut off");
    assert_eq!(reclaimed.last(), Some(&planned));
    assert!(!reclaimed.contains(&bound));
    assert_eq!(adapter.deleted_snapshots.load(Ordering::SeqCst), 0);
    drop((first, later, last));
    harness.close().await;
}

/// Runs one program in the distribution of the adapter, without a window. The path is one argument.
#[cfg(windows)]
fn in_wsl(config: &CloudHypervisorConfig, program: &[&str], path: &str) -> std::process::Output {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new(config.wsl_exe())
        .args(["-d", config.distro(), "-e"])
        .args(program)
        .arg(path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .expect("run a program in WSL")
}

/// The registry with real VMs: a second login asks the adapter for the VM of the first one and is refused while it
/// runs; after its end the same login starts a new one. The second adapter never held the first VM, as after a
/// restart. Red when the adapter calls a running VM ended or an ended one running.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires WSL, KVM and Cloud Hypervisor; run with HANDSHAKE_CH_LIVE=1 -- --ignored, and alone"]
async fn live_a_new_login_replaces_a_real_vm_only_after_its_end() {
    assert_eq!(
        std::env::var("HANDSHAKE_CH_LIVE").as_deref(),
        Ok("1"),
        "set HANDSHAKE_CH_LIVE=1 to start real VMs"
    );
    // Only this test reads the variable in this file. A folder of its own keeps every other VM out of its sweeps.
    let work_dir = format!("/tmp/hsk-live-registry-{}", Uuid::now_v7().simple());
    let given = std::env::var_os("HANDSHAKE_CH_WORK_DIR");
    std::env::set_var("HANDSHAKE_CH_WORK_DIR", &work_dir);
    let config = CloudHypervisorConfig::default();
    match given {
        Some(given) => std::env::set_var("HANDSHAKE_CH_WORK_DIR", given),
        None => std::env::remove_var("HANDSHAKE_CH_WORK_DIR"),
    }
    assert_eq!(config.work_dir(), work_dir);
    let mut adapters = Vec::new();
    for _ in 0..2 {
        adapters.push(Arc::new(
            CloudHypervisorAdapter::try_new(config.clone())
                .await
                .unwrap_or_else(|error| {
                    panic!("this test needs KVM and Cloud Hypervisor: {error}")
                }),
        ));
    }
    let (first, second) = (adapters[0].clone(), adapters[1].clone());
    let identity = |handle: &ProcessHandle| DetachedProcessIdentity {
        process_uuid: handle.id,
        handle: handle.clone(),
        executable_sha256: None,
        os_creation_time_100ns: None,
    };

    let harness = StoreHarness::create("live-new-login").await;
    let scope = exact_scope("mt172-live-new-login");
    let later_scope = next_login(&scope);
    let worktree_id = format!("wt-mt172-live-{}", Uuid::now_v7());
    let registry = |adapter: &Arc<CloudHypervisorAdapter>, scope: &ResourceScope| {
        WorktreeVmRegistry::new_durable(
            adapter.clone(),
            harness.storage.clone(),
            ResourceAccessContext::for_account(scope.clone()),
        )
    };
    let old = registry(&first, &scope)
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("the first login starts a VM");

    // From here on nothing panics before every VM got its kill.
    let mut failures = Vec::new();
    let later = registry(&second, &later_scope);
    let running = second.detached_status(&identity(&old)).await;
    if !matches!(running, Ok(ProcessStatus::Running)) {
        failures.push(format!("the first VM before its end: {running:?}"));
    }
    let refused = later.ensure_worktree_vm(&worktree_id).await;
    if !matches!(&refused, Err(WorktreeVmError::DurableHandleUnavailable { reason, .. })
        if reason.contains("is not proven"))
    {
        failures.push(format!(
            "a login during the life of the first VM: {refused:?}"
        ));
    }
    if let Err(error) = first.kill(&old, Signal::Kill).await {
        failures.push(format!("end of the first VM: {error}"));
    }
    let ended = second.detached_status(&identity(&old)).await;
    if !matches!(ended, Ok(ProcessStatus::Ended)) {
        failures.push(format!("the first VM after its end: {ended:?}"));
    }
    let replaced = later.ensure_worktree_vm(&worktree_id).await;
    let binding = later.durable_binding(&worktree_id).await;
    match &replaced {
        Ok(new) => {
            if *new == old {
                failures.push("the ended VM was given out again".to_owned());
            }
            let running = first.detached_status(&identity(new)).await;
            if !matches!(running, Ok(ProcessStatus::Running)) {
                failures.push(format!("the new VM: {running:?}"));
            }
            if !matches!(&binding, Ok(Some(binding)) if binding.generation == 2 && binding.process_handle == *new)
            {
                failures.push(format!("the binding of the new VM: {binding:?}"));
            }
        }
        Err(error) => failures.push(format!("a login after the end of the first VM: {error}")),
    }

    if let Err(error) = later.teardown_worktree_vm(&worktree_id).await {
        failures.push(format!("teardown of the new VM: {error}"));
    }
    // Repeats the end of each VM that this test started, also when the registry refused it.
    for handle in [Some(&old), refused.as_ref().ok(), replaced.as_ref().ok()]
        .into_iter()
        .flatten()
    {
        if let Err(error) = second
            .reclaim_detached(&identity(handle), Signal::Kill)
            .await
        {
            failures.push(format!("end of {}: {error}", handle.sandbox_internal_id));
        }
        let ended = first.detached_status(&identity(handle)).await;
        if !matches!(
            ended,
            Ok(ProcessStatus::Ended | ProcessStatus::Killed { .. })
        ) {
            failures.push(format!(
                "{} after the test: {ended:?}",
                handle.sandbox_internal_id
            ));
        }
    }
    // Every VM root was removed with its VM, so an empty folder is all that is left.
    let removed = in_wsl(&config, &["rmdir", "--"], &work_dir);
    if !removed.status.success() {
        let left = in_wsl(&config, &["ls", "-A", "--"], &work_dir);
        failures.push(format!("{work_dir} is kept: {removed:?}, {left:?}"));
    }
    drop((later, first, second, adapters));
    harness.close().await;
    assert!(failures.is_empty(), "{failures:#?}");
}

// ---- Signed-in callers. The product signs a request in; its statements then run as that user. ----

/// Runs `work` in an open operation of a signed-in person, as a request does.
async fn signed_in<T>(
    person: &AuthenticatedModelLaneFixture,
    operation: &AuthenticatedModelLaneTestOperation,
    work: impl std::future::Future<Output = T>,
) -> T {
    operation
        .run_with_configured_registry(person.capabilities.clone(), async { Ok(work.await) })
        .await
        .expect("open the operation of the signed-in person")
}

/// Runs `work` as `signed_in`, but takes the right away once `reached` is true. `reached` is asked
/// before `work` starts and then again and again.
async fn signed_in_until<T>(
    person: &AuthenticatedModelLaneFixture,
    operation: &AuthenticatedModelLaneTestOperation,
    reached: impl Fn() -> bool,
    after_the_revocation: impl FnOnce(),
    work: impl std::future::Future<Output = T>,
) -> T {
    let grant = person
        .storage
        .authorize_protected_resource(AuthorizationRequest {
            session_token: person.identity.session_token.clone(),
            channel_binding_hash: Some(person.identity.channel_binding_hash.clone()),
            capability_id: "fs.write".to_owned(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: person.identity.workspace_id.clone(),
            action: ResourceAction::Create,
        })
        .await
        .expect("the person has the right at first")
        .grant_id;
    let revoke = async {
        while !reached() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        person
            .storage
            .revoke_grant(&grant)
            .await
            .expect("revoke the right to the workspace");
        after_the_revocation();
    };
    let both = async { tokio::join!(signed_in(person, operation, work), revoke).0 };
    tokio::time::timeout(Duration::from_secs(120), both)
        .await
        .expect("the work and the revocation both end")
}

/// Runs `work` in an operation that was opened with a right that is gone when `work` starts.
async fn signed_in_after_revocation<T>(
    person: &AuthenticatedModelLaneFixture,
    operation: &AuthenticatedModelLaneTestOperation,
    work: impl std::future::Future<Output = T>,
) -> T {
    let opened = AtomicBool::new(false);
    let revoked = AtomicBool::new(false);
    signed_in_until(
        person,
        operation,
        || opened.load(Ordering::SeqCst),
        || revoked.store(true, Ordering::SeqCst),
        async {
            opened.store(true, Ordering::SeqCst);
            while !revoked.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            work.await
        },
    )
    .await
}

fn assert_not_authorized<T: std::fmt::Debug>(outcome: &Result<T, WorktreeVmError>) {
    assert!(
        matches!(outcome, Err(WorktreeVmError::CallerNotAuthorized { .. })),
        "expected a refusal without a right: {outcome:?}"
    );
}

#[derive(Debug, SurrealValue)]
struct RowBindings {
    record_id: String,
}

/// What `statement` on the binding of this worktree returns, as whoever calls this.
async fn on_the_row(
    storage: &SurrealStorage,
    worktree_id: &str,
    statement: &'static str,
) -> Result<usize, String> {
    let bindings = RowBindings {
        record_id: registry_record_id(worktree_id),
    };
    storage
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .query_values::<surrealdb::types::Value, _>(statement, bindings)
                    .await
            })
        })
        .await
        .map(|rows| rows.len())
        .map_err(|error| error.to_string())
}

const READ_ROW: &str = "SELECT * FROM type::record('worktree_vm_bindings', $record_id);";
const CHANGE_ROW: &str =
    "UPDATE type::record('worktree_vm_bindings', $record_id) SET generation = 99 RETURN AFTER;";
const DELETE_ROW: &str = "DELETE type::record('worktree_vm_bindings', $record_id) RETURN BEFORE;";

/// Red when one statement of the registry runs as the user: the user sees no row and stores none.
#[test]
fn a_signed_in_person_starts_saves_restores_and_ends_a_vm() {
    large_stack_support::run_on_large_stack(
        "a_signed_in_person_starts_saves_restores_and_ends_a_vm",
        large_stack_support::Flavor::CurrentThread,
        a_signed_in_person_starts_saves_restores_and_ends_a_vm_body,
    );
}

async fn a_signed_in_person_starts_saves_restores_and_ends_a_vm_body() {
    const MODEL: &str = "mt172-signed-in-model";
    const GUEST_PATH: &str = "/models/mt172-signed-in.gguf";

    let harness = StoreHarness::create("signed-in").await;
    let adapter = Arc::new(DurableAdapter::default());
    let owner = AuthenticatedModelLaneFixture::create(&harness.storage, "vm-signed-in", &[])
        .await
        .expect("sign in the owner");
    let create = owner.workspace_create().await.expect("open the operation");
    let scope = owner.identity.scope.clone();
    let worktree_id = format!("wt-mt172-signed-in-{}", Uuid::now_v7());
    let registry = registry_for(&adapter, &harness, &scope);

    let handle = signed_in(&owner, &create, registry.ensure_worktree_vm(&worktree_id))
        .await
        .expect("a signed-in person starts a VM");
    // Another registry of the same request path, so that only the stored row can answer.
    let second = registry_for(&adapter, &harness, &scope);
    assert_eq!(
        signed_in(&owner, &create, second.ensure_worktree_vm(&worktree_id))
            .await
            .expect("the second request finds the VM"),
        handle
    );
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 1);

    // The table itself stays closed to the person who owns the VM.
    let before = stored_start(&harness, &worktree_id).await;
    for statement in [READ_ROW, CHANGE_ROW, DELETE_ROW] {
        let answer = signed_in(
            &owner,
            &create,
            on_the_row(&harness.storage, &worktree_id, statement),
        )
        .await;
        assert!(
            !matches!(answer, Ok(rows) if rows > 0),
            "a user reached the table with `{statement}`: {answer:?}"
        );
    }
    assert_eq!(stored_start(&harness, &worktree_id).await, before);
    assert_eq!(
        on_the_row(&harness.storage, &worktree_id, READ_ROW).await,
        Ok(1),
        "the same statement finds the row as the system"
    );

    let manifest = signed_in(
        &owner,
        &create,
        registry.snapshot_warm_model(
            &worktree_id,
            MODEL,
            GUEST_PATH,
            &ready_frame(MODEL, GUEST_PATH),
        ),
    )
    .await
    .expect("save the VM");
    signed_in(&owner, &create, registry.teardown_worktree_vm(&worktree_id))
        .await
        .expect("end the VM");
    signed_in(
        &owner,
        &create,
        registry.restore_warm_model(&manifest, MODEL, GUEST_PATH),
    )
    .await
    .expect("restore the VM");
    signed_in(&owner, &create, registry.teardown_worktree_vm(&worktree_id))
        .await
        .expect("end the restored VM");

    // `receipt_history` checks that every receipt names this person and this login.
    assert_eq!(
        receipt_history(&harness.storage, &scope, &worktree_id)
            .await
            .iter()
            .map(|receipt| receipt.event_type.as_str())
            .collect::<Vec<_>>(),
        [
            "TASK_INTENT_RECORDED",
            "SESSION_STARTED",
            "ARTIFACT_STORED",
            "SESSION_COMPLETED",
            "TASK_INTENT_RECORDED",
            "TRACE_REPLAYED",
            "SESSION_COMPLETED"
        ]
    );
    assert_eq!(
        stored_start(&harness, &worktree_id).await.binding_state,
        "terminated"
    );
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 2);

    // A start that the adapter refuses gives its reservation back.
    let refused_id = format!("wt-mt172-signed-in-refused-{}", Uuid::now_v7());
    adapter.fail_next_spawn();
    assert!(matches!(
        signed_in(&owner, &create, registry.ensure_worktree_vm(&refused_id)).await,
        Err(WorktreeVmError::Sandbox(
            SandboxAdapterError::SpawnFailed { .. }
        ))
    ));
    assert_eq!(
        stored_start(&harness, &refused_id).await.binding_state,
        "failed"
    );
    signed_in(&owner, &create, registry.ensure_worktree_vm(&refused_id))
        .await
        .expect("the next request starts the VM");
    assert_eq!(stored_start(&harness, &refused_id).await.generation, 2);

    // An Update of a login that may also create starts a VM, as a recovery does.
    let update = owner
        .operation(
            ResourceKind::Workspace,
            &owner.identity.workspace_id,
            ResourceAction::Update,
            "fs.write",
        )
        .await
        .expect("open an Update");
    let updated_id = format!("wt-mt172-signed-in-update-{}", Uuid::now_v7());
    signed_in(&owner, &update, registry.ensure_worktree_vm(&updated_id))
        .await
        .expect("an Update with a right to create starts a VM");

    drop((registry, second, create, update, owner));
    harness.close().await;
}

/// Red when `kernel_process_lifecycle` is read as the user: the START that does not fit is then invisible.
#[test]
fn after_a_restart_a_signed_in_new_login_replaces_only_an_ended_vm() {
    large_stack_support::run_on_large_stack(
        "after_a_restart_a_signed_in_new_login_replaces_only_an_ended_vm",
        large_stack_support::Flavor::CurrentThread,
        after_a_restart_a_signed_in_new_login_replaces_only_an_ended_vm_body,
    );
}

async fn after_a_restart_a_signed_in_new_login_replaces_only_an_ended_vm_body() {
    let mut harness = StoreHarness::create("signed-in-restart").await;
    let adapter = Arc::new(DurableAdapter::default());
    let first = AuthenticatedModelLaneFixture::create(&harness.storage, "vm-restart", &[])
        .await
        .expect("sign in the first login");
    let create = first.workspace_create().await.expect("open the operation");
    let first_scope = first.identity.scope.clone();
    let fitting_id = format!("wt-mt172-restart-{}", Uuid::now_v7());
    let foreign_id = format!("wt-mt172-restart-other-start-{}", Uuid::now_v7());
    let mut handles = Vec::new();
    for worktree_id in [&fitting_id, &foreign_id] {
        let registry = registry_for(&adapter, &harness, &first_scope);
        handles.push(
            signed_in(&first, &create, registry.ensure_worktree_vm(worktree_id))
                .await
                .expect("the first login starts a VM"),
        );
    }
    let identity = first.identity.clone();
    drop((create, first));
    let storage = harness.restart_storage().await;

    for handle in &handles {
        seed_process_start(&storage, start_of(handle, &first_scope)).await;
    }
    // A second START names the same handle, but another VM.
    let mut other = start_of(&handles[1], &first_scope);
    other.sandbox_internal_id = "hsk-other-vm".to_owned();
    seed_process_start(&storage, other).await;

    let later = AuthenticatedModelLaneFixture::attach(identity, &storage)
        .await
        .expect("attach the person after the restart")
        .log_in_again()
        .await
        .expect("log in again");
    let create = later.workspace_create().await.expect("open the operation");
    assert_ne!(
        later.identity.scope.authenticated_session, first_scope.authenticated_session,
        "the login is new"
    );
    let registry = registry_for(&adapter, &harness, &later.identity.scope);

    let events = unscoped_event_count(&storage, &fitting_id).await;
    assert_end_not_proven(
        &signed_in(&later, &create, registry.ensure_worktree_vm(&fitting_id)).await,
    );
    assert_eq!(unscoped_event_count(&storage, &fitting_id).await, events);
    for handle in &handles {
        adapter.answer(handle, Some(ProcessStatus::Ended));
    }
    signed_in(&later, &create, registry.ensure_worktree_vm(&fitting_id))
        .await
        .expect("the new login replaces the ended VM");
    assert_eq!(stored_start(&harness, &fitting_id).await.generation, 2);

    let blocked = stored_start(&harness, &foreign_id).await;
    assert_end_not_proven(
        &signed_in(&later, &create, registry.ensure_worktree_vm(&foreign_id)).await,
    );
    assert_eq!(stored_start(&harness, &foreign_id).await, blocked);
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 3);

    drop((registry, create, later, storage));
    harness.close().await;
}

#[test]
fn a_person_without_a_current_right_starts_saves_and_restores_nothing() {
    large_stack_support::run_on_large_stack(
        "a_person_without_a_current_right_starts_saves_and_restores_nothing",
        large_stack_support::Flavor::CurrentThread,
        a_person_without_a_current_right_starts_saves_and_restores_nothing_body,
    );
}

async fn a_person_without_a_current_right_starts_saves_and_restores_nothing_body() {
    const MODEL: &str = "mt172-no-right-model";
    const GUEST_PATH: &str = "/models/mt172-no-right.gguf";

    let harness = StoreHarness::create("no-right").await;
    let adapter = Arc::new(DurableAdapter::default());
    let owner = AuthenticatedModelLaneFixture::create(&harness.storage, "vm-no-right", &[])
        .await
        .expect("sign in the owner");
    let create = owner.workspace_create().await.expect("open the operation");
    let read = owner.workspace_read().await.expect("open a Read");
    let scope = owner.identity.scope.clone();
    let registry = registry_for(&adapter, &harness, &scope);

    // The owner has a VM and a snapshot of it. A Read may neither save nor restore.
    let saved_id = format!("wt-mt172-no-right-saved-{}", Uuid::now_v7());
    signed_in(&owner, &create, registry.ensure_worktree_vm(&saved_id))
        .await
        .expect("the owner starts a VM");
    let ready = ready_frame(MODEL, GUEST_PATH);
    let save = || registry.snapshot_warm_model(&saved_id, MODEL, GUEST_PATH, &ready);
    assert_not_authorized(&signed_in(&owner, &read, save()).await);
    assert_eq!(adapter.snapshot_count.load(Ordering::SeqCst), 0);
    let manifest = signed_in(&owner, &create, save())
        .await
        .expect("the owner saves the VM");
    signed_in(&owner, &create, registry.teardown_worktree_vm(&saved_id))
        .await
        .expect("the owner ends the VM");
    let ended = stored_start(&harness, &saved_id).await;
    let events = unscoped_event_count(&harness.storage, &saved_id).await;
    assert_not_authorized(
        &signed_in(
            &owner,
            &read,
            registry.restore_warm_model(&manifest, MODEL, GUEST_PATH),
        )
        .await,
    );
    assert_eq!(stored_start(&harness, &saved_id).await, ended);
    assert_eq!(
        unscoped_event_count(&harness.storage, &saved_id).await,
        events
    );
    assert_eq!(adapter.restore_count.load(Ordering::SeqCst), 0);

    // A colleague who may change the workspace, but not create in it.
    let colleague = owner.colleague("vm-update-only").await.expect("colleague");
    owner
        .grant_to(
            &colleague,
            ResourceKind::Workspace,
            &owner.identity.workspace_id,
            &[ResourceAction::Read, ResourceAction::Update],
        )
        .await
        .expect("let the colleague change the workspace");
    let update = colleague
        .operation(
            ResourceKind::Workspace,
            &owner.identity.workspace_id,
            ResourceAction::Update,
            "fs.write",
        )
        .await
        .expect("open the Update of the colleague");
    // The registry of another login than the one that opened the operation.
    let other_login = owner.another_login().await.expect("another login");

    let spawned = adapter.spawn_count.load(Ordering::SeqCst);
    let worktree_id = format!("wt-mt172-no-right-{}", Uuid::now_v7());
    let of_colleague = registry_for(&adapter, &harness, &colleague.identity.scope);
    let of_other_login = registry_for(&adapter, &harness, &other_login.identity.scope);
    let refusals = [
        signed_in(&owner, &read, registry.ensure_worktree_vm(&worktree_id)).await,
        signed_in(
            &colleague,
            &update,
            of_colleague.ensure_worktree_vm(&worktree_id),
        )
        .await,
        signed_in(
            &owner,
            &create,
            of_other_login.ensure_worktree_vm(&worktree_id),
        )
        .await,
        signed_in_after_revocation(&owner, &create, registry.ensure_worktree_vm(&worktree_id))
            .await,
    ];
    for refusal in &refusals {
        assert_not_authorized(refusal);
    }
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), spawned);
    assert_eq!(
        on_the_row(&harness.storage, &worktree_id, READ_ROW).await,
        Ok(0)
    );
    assert_eq!(
        unscoped_event_count(&harness.storage, &worktree_id).await,
        0
    );

    drop((registry, of_colleague, of_other_login));
    drop((create, read, update, owner, colleague, other_login));
    harness.close().await;
}

/// The right goes away after the first question, while the adapter checks an earlier start. Red without
/// the second question directly before the VM starts.
#[test]
fn a_right_that_ends_during_the_check_of_an_earlier_start_stops_the_new_one() {
    large_stack_support::run_on_large_stack(
        "a_right_that_ends_during_the_check_of_an_earlier_start_stops_the_new_one",
        large_stack_support::Flavor::CurrentThread,
        a_right_that_ends_during_the_check_of_an_earlier_start_stops_the_new_one_body,
    );
}

async fn a_right_that_ends_during_the_check_of_an_earlier_start_stops_the_new_one_body() {
    let harness = StoreHarness::create("right-ends").await;
    let adapter = Arc::new(DurableAdapter::default());
    adapter.work_in("Ubuntu:/w");
    let owner = AuthenticatedModelLaneFixture::create(&harness.storage, "vm-right-ends", &[])
        .await
        .expect("sign in the owner");
    let create = owner.workspace_create().await.expect("open the operation");
    let scope = owner.identity.scope.clone();
    let worktree_id = format!("wt-mt172-right-ends-{}", Uuid::now_v7());
    let registry = registry_for(&adapter, &harness, &scope);
    cut_off(
        &adapter,
        CutOff::BeforeTheVm,
        signed_in(&owner, &create, registry.ensure_worktree_vm(&worktree_id)),
    )
    .await;
    assert_eq!(
        stored_start(&harness, &worktree_id).await.binding_state,
        "reserved"
    );

    adapter.hold_reclaim.store(true, Ordering::SeqCst);
    let refused = signed_in_until(
        &owner,
        &create,
        || adapter.checks_begun.load(Ordering::SeqCst) > 0,
        || adapter.hold_reclaim.store(false, Ordering::SeqCst),
        registry.ensure_worktree_vm(&worktree_id),
    )
    .await;
    assert_not_authorized(&refused);
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 0);
    let released = stored_start(&harness, &worktree_id).await;
    assert_eq!(released.binding_state, "failed");
    assert_eq!(released.generation, 2);
    assert_eq!(
        released.failure_reason.as_deref(),
        Some("reservation_released_vm_ended"),
        "nothing was started, so the next start needs no check"
    );

    drop((registry, create, owner));
    harness.close().await;
}

#[test]
fn a_vm_is_ended_and_recorded_after_its_right_was_revoked() {
    large_stack_support::run_on_large_stack(
        "a_vm_is_ended_and_recorded_after_its_right_was_revoked",
        large_stack_support::Flavor::CurrentThread,
        a_vm_is_ended_and_recorded_after_its_right_was_revoked_body,
    );
}

async fn a_vm_is_ended_and_recorded_after_its_right_was_revoked_body() {
    let harness = StoreHarness::create("end-after-revocation").await;
    let adapter = Arc::new(DurableAdapter::default());
    let owner = AuthenticatedModelLaneFixture::create(&harness.storage, "vm-end-revoked", &[])
        .await
        .expect("sign in the owner");
    let create = owner.workspace_create().await.expect("open the operation");
    let worktree_id = format!("wt-mt172-end-revoked-{}", Uuid::now_v7());
    let registry = registry_for(&adapter, &harness, &owner.identity.scope);
    let handle = signed_in(&owner, &create, registry.ensure_worktree_vm(&worktree_id))
        .await
        .expect("the owner starts a VM");
    let identity = identity_of(&registry, &worktree_id).await;

    signed_in_after_revocation(
        &owner,
        &create,
        registry.teardown_worktree_vm_if_current(&worktree_id, &identity),
    )
    .await
    .expect("the end of a VM needs no right");
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 1);
    assert!(matches!(
        adapter.status(&handle).await,
        Ok(ProcessStatus::Killed { .. })
    ));
    assert_eq!(
        stored_start(&harness, &worktree_id).await.binding_state,
        "terminated"
    );

    drop((registry, create, owner));
    harness.close().await;
}

fn assert_still_open(outcome: &Result<(), WorktreeVmError>, expected: &str) {
    assert!(
        matches!(outcome, Err(WorktreeVmError::BindingStillOpen { state, .. }) if state == expected),
        "expected a row in state {expected}: {outcome:?}"
    );
}

/// The second question for the right gets no answer. Red without a limit of its own: the start then keeps the lock
/// that every worktree of the registry needs.
#[test]
fn a_check_of_the_right_that_hangs_releases_the_reservation_and_the_lock() {
    large_stack_support::run_on_large_stack(
        "a_check_of_the_right_that_hangs_releases_the_reservation_and_the_lock",
        large_stack_support::Flavor::CurrentThread,
        a_check_of_the_right_that_hangs_releases_the_reservation_and_the_lock_body,
    );
}

async fn a_check_of_the_right_that_hangs_releases_the_reservation_and_the_lock_body() {
    let harness = StoreHarness::create("hanging-right").await;
    let adapter = Arc::new(DurableAdapter::default());
    let owner = AuthenticatedModelLaneFixture::create(&harness.storage, "vm-hanging", &[])
        .await
        .expect("sign in the owner");
    let create = owner.workspace_create().await.expect("open the operation");
    let registry = registry_for(&adapter, &harness, &owner.identity.scope);
    let other_id = format!("wt-mt172-hanging-other-{}", Uuid::now_v7());
    let worktree_id = format!("wt-mt172-hanging-{}", Uuid::now_v7());
    let other = signed_in(&owner, &create, registry.ensure_worktree_vm(&other_id))
        .await
        .expect("start the VM of another worktree");

    registry.stall_caller_checks_for_test(1);
    let hanging = signed_in(&owner, &create, registry.ensure_worktree_vm(&worktree_id));
    let waiting = async {
        // The row is there, so the start holds the lock and asks for the second time.
        while on_the_row(&harness.storage, &worktree_id, READ_ROW).await != Ok(1) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        registry.resolve_worktree_vm(&other_id).await
    };
    let (refused, resolved) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(hanging, waiting)
    })
    .await
    .expect("the question ends by itself and frees the lock");
    assert_not_authorized(&refused);
    assert_eq!(resolved.expect("the other worktree is served"), other);
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 1);
    let released = stored_start(&harness, &worktree_id).await;
    assert_eq!(released.binding_state, "failed");
    assert_eq!(
        released.failure_reason.as_deref(),
        Some("reservation_released_vm_ended")
    );

    // The first question hangs as well: nothing is reserved.
    let events = unscoped_event_count(&harness.storage, &worktree_id).await;
    registry.stall_caller_checks_for_test(0);
    assert_not_authorized(
        &signed_in(&owner, &create, registry.ensure_worktree_vm(&worktree_id)).await,
    );
    assert_eq!(stored_start(&harness, &worktree_id).await, released);
    assert_eq!(
        unscoped_event_count(&harness.storage, &worktree_id).await,
        events
    );
    registry.stall_caller_checks_for_test(usize::MAX);
    signed_in(&owner, &create, registry.ensure_worktree_vm(&worktree_id))
        .await
        .expect("the next request starts the VM");

    drop((registry, create, owner));
    harness.close().await;
}

/// Another login of the same person, without an identity, never hears "ended" about a VM that may still run.
#[tokio::test]
async fn a_teardown_without_an_identity_is_an_error_while_the_row_of_another_login_is_open() {
    const MODEL: &str = "mt172-open-row-model";
    const GUEST_PATH: &str = "/models/mt172-open-row.gguf";

    let harness = StoreHarness::create("open-row").await;
    let adapter = Arc::new(DurableAdapter::default());
    adapter.work_in("Ubuntu:/w");
    let scope = exact_scope("mt172-open-row");
    let first = registry_for(&adapter, &harness, &scope);
    let later = registry_for(&adapter, &harness, &next_login(&scope));
    let worktree_id = format!("wt-mt172-open-row-{}", Uuid::now_v7());

    // This registry holds no VM: the row alone decides.
    cut_off(
        &adapter,
        CutOff::WithARunningVm,
        first.ensure_worktree_vm(&worktree_id),
    )
    .await;
    assert_still_open(&later.teardown_worktree_vm(&worktree_id).await, "reserved");
    first
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("start the VM");
    assert_still_open(&later.teardown_worktree_vm(&worktree_id).await, "active");
    first
        .snapshot_warm_model(
            &worktree_id,
            MODEL,
            GUEST_PATH,
            &ready_frame(MODEL, GUEST_PATH),
        )
        .await
        .expect("save the VM");
    let stored = stored_start(&harness, &worktree_id).await;
    assert_still_open(
        &later.teardown_worktree_vm(&worktree_id).await,
        "snapshotted",
    );
    assert_eq!(stored_start(&harness, &worktree_id).await, stored);
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 0);
    first
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("end the VM");
    later
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("the end is recorded");

    // A refused start whose VM may still run, and one whose VM has ended.
    for (refusal, settled) in [(Some("the rollback still runs"), false), (None, true)] {
        let refused_id = format!("wt-mt172-open-row-refused-{}", Uuid::now_v7());
        adapter.refuse_reclaim(refusal);
        adapter.fail_next_spawn();
        first
            .ensure_worktree_vm(&refused_id)
            .await
            .expect_err("the adapter refuses the start");
        let outcome = later.teardown_worktree_vm(&refused_id).await;
        if settled {
            outcome.expect("nothing runs any more");
        } else {
            assert_still_open(&outcome, "failed");
        }
    }
    drop((first, later));
    harness.close().await;
}

/// The registry holds a VM, and a later login has the row. Only a row that still names the VM that was just ended is
/// an error.
#[tokio::test]
async fn a_teardown_of_a_held_vm_looks_whether_the_row_of_a_later_login_names_it() {
    let harness = StoreHarness::create("held-vm").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt172-held-vm");
    for names_the_same_vm in [false, true] {
        let worktree_id = format!("wt-mt172-held-vm-{}", Uuid::now_v7());
        let first = registry_for(&adapter, &harness, &scope);
        let held = first
            .ensure_worktree_vm(&worktree_id)
            .await
            .expect("the first login starts a VM");
        adapter.answer(&held, Some(ProcessStatus::Ended));
        if names_the_same_vm {
            *adapter.next_spawn_handle.lock().expect("spawn handle lock") = Some(held.clone());
        }
        let later = registry_for(&adapter, &harness, &next_login(&scope));
        let bound = later
            .ensure_worktree_vm(&worktree_id)
            .await
            .expect("a later login starts a VM");
        assert_eq!(bound == held, names_the_same_vm);
        let stored = stored_start(&harness, &worktree_id).await;
        let kills = adapter.kill_count.load(Ordering::SeqCst);

        let outcome = first.teardown_worktree_vm(&worktree_id).await;
        assert_eq!(adapter.kill_count.load(Ordering::SeqCst), kills + 1);
        assert_eq!(stored_start(&harness, &worktree_id).await, stored);
        if names_the_same_vm {
            assert_still_open(&outcome, "active");
            // Tried again, now without a VM in this registry.
            assert_still_open(&first.teardown_worktree_vm(&worktree_id).await, "active");
        } else {
            outcome.expect("the row tells about another VM");
            assert_eq!(
                adapter.status(&bound).await.expect("status of the VM"),
                ProcessStatus::Running
            );
        }
    }
    harness.close().await;
}

async fn identity_of(
    registry: &WorktreeVmRegistry,
    worktree_id: &str,
) -> WorktreeVmBindingIdentity {
    let binding = registry
        .durable_binding(worktree_id)
        .await
        .expect("read the binding")
        .expect("the binding exists");
    WorktreeVmBindingIdentity {
        binding_id: binding.binding_id,
        generation: binding.generation,
        process_handle: binding.process_handle,
    }
}

/// Red when a teardown reports success although nothing records the end of the VM.
#[tokio::test]
async fn a_teardown_without_a_row_is_an_error_for_a_caller_who_had_a_vm() {
    let harness = StoreHarness::create("missing-row").await;
    let adapter = Arc::new(DurableAdapter::default());
    let scope = exact_scope("mt172-missing-row");

    // With the identity of the VM, also when it is tried again after the local VM was ended.
    let worktree_id = format!("wt-mt172-missing-row-{}", Uuid::now_v7());
    let registry = registry_for(&adapter, &harness, &scope);
    registry
        .ensure_worktree_vm(&worktree_id)
        .await
        .expect("start a VM");
    let identity = identity_of(&registry, &worktree_id).await;
    assert_eq!(
        on_the_row(&harness.storage, &worktree_id, DELETE_ROW).await,
        Ok(1)
    );
    for _ in 0..2 {
        assert!(matches!(
            registry
                .teardown_worktree_vm_if_current(&worktree_id, &identity)
                .await,
            Err(WorktreeVmError::BindingMissing { .. })
        ));
        assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 1);
    }
    // Without an identity and without a VM there is nothing to report.
    registry
        .teardown_worktree_vm(&worktree_id)
        .await
        .expect("nothing was there");

    // Without an identity, but with a VM that this registry holds.
    let held_id = format!("wt-mt172-missing-row-held-{}", Uuid::now_v7());
    registry
        .ensure_worktree_vm(&held_id)
        .await
        .expect("start a VM");
    assert_eq!(
        on_the_row(&harness.storage, &held_id, DELETE_ROW).await,
        Ok(1)
    );
    assert!(matches!(
        registry.teardown_worktree_vm(&held_id).await,
        Err(WorktreeVmError::BindingMissing { .. })
    ));
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 2);

    // The VM of a later login took the row over, so the end of the earlier one is settled.
    let replaced_id = format!("wt-mt172-missing-row-replaced-{}", Uuid::now_v7());
    let earlier = registry
        .ensure_worktree_vm(&replaced_id)
        .await
        .expect("start a VM");
    let identity = identity_of(&registry, &replaced_id).await;
    adapter.answer(&earlier, Some(ProcessStatus::Ended));
    let later = registry_for(&adapter, &harness, &next_login(&scope));
    let successor = later
        .ensure_worktree_vm(&replaced_id)
        .await
        .expect("a later login replaces the ended VM");
    let after_a_restart = registry_for(&adapter, &harness, &scope);
    after_a_restart
        .teardown_worktree_vm_if_current(&replaced_id, &identity)
        .await
        .expect("a newer generation replaced the row");
    assert_eq!(adapter.kill_count.load(Ordering::SeqCst), 2);
    assert_eq!(
        adapter.status(&successor).await.expect("successor status"),
        ProcessStatus::Running
    );
    harness.close().await;
}

#[test]
fn only_the_registry_works_as_the_system() {
    const NAME: &str = "with_worktree_vm_system_operation";

    fn sources_with(folder: &std::path::Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(folder).expect("read a source folder") {
            let path = entry.expect("read a source entry").path();
            if path.is_dir() {
                sources_with(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && std::fs::read_to_string(&path)
                    .expect("read a source file")
                    .contains(NAME)
            {
                let name = path.file_name().expect("file name");
                found.push(name.to_string_lossy().into_owned());
            }
        }
    }
    let mut found = Vec::new();
    sources_with(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    found.sort();
    assert_eq!(found, ["surreal.rs", "worktree_vm_registry.rs"]);

    let storage = include_str!("../src/storage/surreal.rs");
    assert_eq!(
        storage.matches(&format!("fn {NAME}")).count(),
        1,
        "one definition"
    );
    assert!(
        storage.contains(&format!("pub(crate) async fn {NAME}")),
        "no code outside this crate can call it"
    );

    let registry =
        include_str!("../src/swarm_orchestration/worktree_vm_registry.rs").replace("\r\n", "\n");
    let product = registry
        .split_once("#[cfg(test)]\nmod tests {")
        .expect("the tests of the registry")
        .0;
    let callers: Vec<&str> = product
        .match_indices(&format!(".{NAME}("))
        .map(|(at, _)| {
            let before = &product[..at];
            let name = &before[before.rfind("async fn ").expect("calling function") + 9..];
            &name[..name.find(['(', '<']).expect("function name")]
        })
        .collect();
    assert_eq!(
        callers,
        [
            "verify_receipt",
            "reserve",
            "release_reservation",
            "persist_reserved_handle",
            "record_snapshot",
            "mark_terminated",
            "select_scoped_row",
            "select_own_row"
        ]
    );
    assert!(
        !product.contains(".with_data_operation("),
        "a statement of the registry would run as the user"
    );
}

/// A guest agent that loads every model at once.
struct ScriptedAgent;

#[async_trait]
impl WarmAgentTransport for ScriptedAgent {
    async fn load_model(
        &self,
        frame: WarmAgentHostFrame,
    ) -> Result<WarmAgentGuestFrame, WarmVmTransportError> {
        match frame {
            WarmAgentHostFrame::Load {
                model_guest_path,
                model_artifact_sha256,
                ..
            } => Ok(ready_frame(&model_artifact_sha256, &model_guest_path)),
            other => Err(WarmVmTransportError::Transport(format!(
                "expected a load, got {other:?}"
            ))),
        }
    }

    fn generate(&self, _request: WarmAgentGenerateRequest) -> WarmAgentFrameStream {
        Box::pin(futures::stream::empty())
    }

    async fn cancel(&self, _request_id: &str) -> Result<(), WarmVmTransportError> {
        Ok(())
    }
}

/// The whole way of a warm lane from the coordinator to the stored binding, with a scripted VM. The live
/// target runs the same way with a real one.
#[test]
fn the_coordinator_starts_and_ends_a_warm_lane_of_a_signed_in_person() {
    large_stack_support::run_on_large_stack(
        "the_coordinator_starts_and_ends_a_warm_lane_of_a_signed_in_person",
        large_stack_support::Flavor::CurrentThread,
        the_coordinator_starts_and_ends_a_warm_lane_of_a_signed_in_person_body,
    );
}

async fn the_coordinator_starts_and_ends_a_warm_lane_of_a_signed_in_person_body() {
    const RUNNER: &str = "HANDSHAKE_SANDBOX_LLAMA_CLI_HOST_PATH";
    const AGENT: &str = "HANDSHAKE_CH_WARM_AGENT_HOST_PATH";

    let harness = StoreHarness::create("coordinator").await;
    let owner = AuthenticatedModelLaneFixture::create(&harness.storage, "vm-coordinator", &[])
        .await
        .expect("sign in the owner");
    let create = owner.workspace_create().await.expect("open the operation");
    let scope = owner.identity.scope.clone();
    let adapter = Arc::new(DurableAdapter::default());
    adapter.warm.store(true, Ordering::SeqCst);
    let mut sandboxes = SandboxAdapterRegistry::new(AdapterId::new("cloud_hypervisor"));
    sandboxes.register(adapter.clone());
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        Arc::new(SurrealProcessLedgerStore::new(harness.storage.clone())),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let ledger_close = ledger.clone();
    let coordinator = build_production_swarm_coordinator_with_sandbox_registry(
        ledger,
        CloudLaneFactoryConfig::unconfigured(),
        owner.store(),
        Some(Arc::new(sandboxes)),
        None,
        Some(1),
        Uuid::now_v7(),
        |_event| Ok(()),
    );

    let files = std::env::temp_dir().join(format!("hsk-warm-lane-{}", Uuid::now_v7().simple()));
    let checkout = files.join("checkout");
    std::fs::create_dir_all(checkout.join(".git")).expect("create a checkout");
    let model = files.join("model.gguf");
    std::fs::write(&model, b"GGUF-FAKE").expect("write a model file");
    let runner = files.join("llama-cli");
    std::fs::write(&runner, b"#!/bin/sh\n").expect("write a runner file");
    let worktree_id = format!("wt-mt172-coordinator-{}", Uuid::now_v7());
    let instance = ModelInstanceId::new(ModelId::new_v7(), 0);
    let request = SpawnRequest::new(
        instance,
        RuntimeBinding::LlamaCpp,
        "mt172-test",
        format!("mt172-warm-lane-{}", Uuid::now_v7()),
    )
    .with_local_artifact(model.display().to_string(), "ab".repeat(32))
    .with_worktree(worktree_id.clone())
    .with_working_dir(checkout.display().to_string())
    .with_isolation_tier(IsolationTier::Tier3Microvm)
    .with_warm_vm_execution();
    let request =
        DexterityLaunchContract::attach_to_spawn_request(request, "WP-KERNEL-012", "MT-172")
            .expect("launch contract");

    // Only this test of the file reads the two variables.
    let given = [RUNNER, AGENT].map(|name| (name, std::env::var_os(name)));
    std::env::set_var(RUNNER, &runner);
    std::env::remove_var(AGENT);
    let started = signed_in(&owner, &create, coordinator.spawn_session(request)).await;
    for (name, value) in given {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    assert_eq!(started.expect("start the warm lane"), instance);
    assert_eq!(adapter.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        stored_start(&harness, &worktree_id).await.binding_state,
        "snapshotted"
    );

    signed_in(
        &owner,
        &create,
        coordinator.cancel_session(instance, "end of the test"),
    )
    .await
    .expect("end the warm lane");
    assert_eq!(
        stored_start(&harness, &worktree_id).await.binding_state,
        "terminated"
    );
    assert_eq!(
        receipt_history(&harness.storage, &scope, &worktree_id)
            .await
            .iter()
            .map(|receipt| receipt.event_type.as_str())
            .collect::<Vec<_>>(),
        [
            "TASK_INTENT_RECORDED",
            "SESSION_STARTED",
            "ARTIFACT_STORED",
            "SESSION_COMPLETED"
        ]
    );

    let drained =
        drain_and_join_ledger_writer(&ledger_close, ledger_writer, Duration::from_secs(15)).await;
    assert!(matches!(drained, LedgerDrainJoinOutcome::Flushed));
    drop((coordinator, create, owner));
    harness.close().await;
    let _ = std::fs::remove_dir_all(files);
}
