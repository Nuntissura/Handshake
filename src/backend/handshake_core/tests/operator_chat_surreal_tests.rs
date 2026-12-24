//! MT-012 embedded-Surreal operator-chat launch, denial, and recovery proof.

mod account_session_support;
mod surreal_test_store_support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures::{stream, StreamExt};
use serde_json::{json, Value};
use uuid::Uuid;

use handshake_core::api::operator_chat::resolve_operator_chat_lineage;
use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError,
};
use handshake_core::model_runtime::activity::{RuntimeActivityKind, RuntimeActivityTracker};
use handshake_core::model_runtime::catalog::ModelCatalog;
use handshake_core::model_runtime::cloud::{
    ByokProvider, CliBridgeAuthStatus, CliBridgeAuthStatusProbe, CliBridgeProvider, CliKind,
    InMemoryAccessRegistry,
};
use handshake_core::model_runtime::registry::RuntimeBinding as RuntimeAdapterBinding;
use handshake_core::model_runtime::{
    BaseModelTag, CancellationToken, Embedding, EngineProfileMutationRequestV1,
    EngineProfileMutationV1, EngineProfileSnapshotV1, FinishReason, GenPrompt, GenerateRequest,
    GeneratedToken, KvCacheHandle, LoraStackHandle, ModelCapabilities, ModelId, ModelRegistration,
    ModelRegistry, ModelRuntime, ModelRuntimeError, OperatorId, ProviderKind, SamplingParams,
    Score, SteeringHookHandle, TokenStream,
};
use handshake_core::process_ledger::{
    KillError, LedgerBatcher, LedgerBatcherConfig, LedgerDrainJoinOutcome, LedgerEventKind,
    NoopOverflowSink, ProcessEngineKind, ProcessLedgerError, ProcessOwnershipRecordId,
    ProcessStart, ProcessStop, ReclaimKillOperationStatus, ReclaimResourceScope, ScopedKillOutcome,
    ScopedReclaim, ScopedReclaimStopReservation, ScopedReclaimStopWriter, ScopedReclaimTrigger,
    ScopedSandboxKill,
};
use handshake_core::storage::surreal::resource_authority::{
    AuthorizationRequest, ResourceAction, ResourceAuthorityError, ResourceKind,
};
use handshake_core::storage::surreal::{RowFilter, ScalarValue, SurrealStorage, SurrealProcessLedgerStore};
use handshake_core::storage::surreal::SurrealDatabase;
use handshake_core::storage::{
    AccessMode, Database, EngineProfileSessionDeclarationV1, EntityRef, JobKind, JobMetrics,
    ModelSession, ModelSessionState, NewAiJob, NewModelSession, SafetyMode,
};
use handshake_core::swarm_orchestration::coordinator::LaneSaveFaultForTest;
use handshake_core::swarm_orchestration::model_lane::{
    dexterity_spawn_model_session_id, CloudExportDelegation, LaunchAuthority,
    ModelLaneCleanupReceiptInspection, ModelLaneCloudConsentReceiptStatus,
    ModelLaneCloudConsentScope, ModelLaneCloudExportPosture, ModelLaneCloudProjectionPlanStatus,
    ModelLaneCloudRetentionPolicy, ModelLaneError, ModelLaneKind, ModelLaneProviderKind,
    ModelLaneRecord, ModelLaneRecoveryStatus, ModelLaneReplay, ModelLaneRunRecord, ModelLaneStatus,
    ModelLaneStore, NewModelLaneCloudConsentReceipt, NewModelLaneCloudProjectionPlan,
    NewModelLaneRecoveryCheckpoint, NewModelLaneSelectionAudit, RuntimeBinding,
};
use handshake_core::swarm_orchestration::operator_chat::{
    ModelLaneCaptureRecorder, OperatorChatError, OperatorChatLaneKind, OperatorChatLaunchService, OperatorChatLaunched,
    OperatorChatSelection,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, AccountBoundAuthority, ActorPrincipalId, AuthenticatedSessionRef,
    ExactResourceScopeAttribution, OwnerAccountId, ResourceAccessContext,
    ResourceAccessLifecycleRegistry, ResourceAccessLifecycleTransitionError, ResourceScope,
    ScopeDenied, WorkspaceScopeRef,
};
use handshake_core::swarm_orchestration::routing_execution::ModelLaneRoutingStageLaunch;
use handshake_core::swarm_orchestration::{
    BreakerConfig, LiveSession, ModelInstanceId, ModelSessionFactory,
    ModelSessionState as SwarmSessionState, RecordingSwarmSink, RunBudget, SessionTeardown, SpawnRequest, SwarmConfig, SwarmCoordinator, SwarmError,
    SwarmEvent,
};
use handshake_core::test_harness::crdt_workspace::{
    AuthenticatedModelLaneFixture, AuthenticatedModelLaneIdentity, AuthenticatedModelLaneTestOperation,
};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use surreal_test_store_support::IsolatedSurrealTestStore;

const WP_ID: &str = "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1";
const MT_ID: &str = "MT-012";
const LOCAL_ARTIFACT_SHA256: [u8; 32] = [42; 32];

#[derive(Default)]
struct CapturingRecorder {
    events: Mutex<Vec<FlightRecorderEvent>>,
    /// While set, recording an activity of the model does not finish.
    hold_model_activity: AtomicBool,
    model_activity_held: AtomicBool,
    /// While set, recording an activity of the model panics.
    model_activity_panics: AtomicBool,
}

#[async_trait]
impl FlightRecorder for CapturingRecorder {
    async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
        // The prompt of the operator has index 0.
        let of_the_model = event.payload["type"] == json!("agent_activity")
            && event.payload["ordered_index"].as_u64() > Some(0);
        self.events.lock().expect("recorder lock").push(event);
        if of_the_model {
            assert!(
                !self.model_activity_panics.load(Ordering::SeqCst),
                "deterministic recorder panic"
            );
            while self.hold_model_activity.load(Ordering::SeqCst) {
                self.model_activity_held.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        Ok(())
    }

    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        Ok(0)
    }

    async fn list_events(
        &self,
        _filter: EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Ok(self.events.lock().expect("recorder lock").clone())
    }
}

#[derive(Clone, Copy)]
enum RuntimeMode {
    Complete,
    FailAfterPrefix,
    WaitForCancellation,
}

const FACTORY_FAILURE: &str = "deterministic factory failure";
const TEARDOWN_FAILURE: &str = "deterministic teardown failure";
/// A finished tool call that a provider still sends after its cancellation.
const LATE_BLOCK: &str = r#"{"type":"item.completed","item":{"id":"late","type":"command_execution","command":"late-tool","status":"completed"}}"#;

#[derive(Default)]
struct LaunchProbe {
    instance_id: Mutex<Option<ModelInstanceId>>,
    process_uuid: Mutex<Option<Uuid>>,
    run_id: Mutex<Option<String>>,
    lane_id: Mutex<Option<String>>,
    factory_calls: AtomicUsize,
    /// While set, no teardown finishes.
    teardown_blocked: Arc<AtomicBool>,
    /// How many of the next teardowns fail.
    teardown_failures: Arc<AtomicUsize>,
    teardown_calls: Arc<AtomicUsize>,
    /// While set, the factory starts nothing and fails.
    create_fails: AtomicBool,
    /// While set, a sandbox adapter owns every started process, so the reclaimer may take it.
    sandboxed: AtomicBool,
    /// While set, a generation that waits for its cancellation first emits its prefix, and answers the
    /// cancellation with [`LATE_BLOCK`] before it ends.
    late_block: AtomicBool,
    /// While set, a generation that waits for its cancellation never ends.
    ignores_cancellation: AtomicBool,
    /// While set, the factory is still loading.
    load_held: AtomicBool,
    /// While set, a generation that completes has not begun to answer yet.
    answer_held: AtomicBool,
    /// While set, a generation answers with this text, as a cloud model does, instead of the block of a tool.
    plain_answer: Mutex<Option<&'static str>>,
    /// The last prompt that a generation got.
    prompt: Mutex<Option<handshake_core::model_runtime::GenPrompt>>,
    /// While set, the prefix has no line end, so the launch stores it only after the generation ended.
    open_prefix: AtomicBool,
    /// Set once the caller asks for more after the prefix, so it has finished with the prefix.
    prefix_consumed: AtomicBool,
    /// Set once the caller asks for more after the late block.
    late_block_consumed: AtomicBool,
}

impl LaunchProbe {
    fn record(&self, request: &SpawnRequest) {
        self.factory_calls.fetch_add(1, Ordering::SeqCst);
        *self.instance_id.lock().expect("instance probe") = Some(request.instance_id);
        if let Some(contract) = &request.dexterity_launch {
            *self.run_id.lock().expect("run probe") = Some(contract.run_id.clone());
            *self.lane_id.lock().expect("lane probe") = Some(contract.lane_id.clone());
        }
    }

    fn instance_id(&self) -> Option<ModelInstanceId> {
        *self.instance_id.lock().expect("instance probe")
    }

    fn process_uuid(&self) -> Option<Uuid> {
        *self.process_uuid.lock().expect("process probe")
    }

    fn run_id(&self) -> Option<String> {
        self.run_id.lock().expect("run probe").clone()
    }

    fn lane_id(&self) -> Option<String> {
        self.lane_id.lock().expect("lane probe").clone()
    }
}

struct ProofFactory {
    ledger: LedgerBatcher,
    process_scope: ReclaimResourceScope,
    access: ResourceAccessContext,
    mode: RuntimeMode,
    probe: Arc<LaunchProbe>,
}

#[async_trait]
impl ModelSessionFactory for ProofFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        self.access
            .require_lifecycle_active()
            .map_err(|denied| {
                SwarmError::FactoryFailed(format!(
                    "{}: authenticated resource context is not active",
                    denied.reason_code()
                ))
            })?;
        self.probe.record(request);
        if self.probe.create_fails.load(Ordering::SeqCst) {
            return Err(SwarmError::FactoryFailed(FACTORY_FAILURE.to_owned()));
        }
        while self.probe.load_held.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let process_id = ProcessOwnershipRecordId::new_v7();
        *self.probe.process_uuid.lock().expect("process probe") = Some(process_id.as_uuid());
        let os_pid = 61_000 + request.instance_id.instance;
        let engine = match request.provider {
            Some(ProviderKind::OfficialCli) => ProcessEngineKind::OfficialCliBridge,
            Some(ProviderKind::ByokCloud) => ProcessEngineKind::HelperSubprocess,
            Some(ProviderKind::ExternalCompat) => ProcessEngineKind::ExternalCompat,
            Some(ProviderKind::Local) | None => request.runtime_binding.process_engine_kind(),
        };
        let (owner_role, owner_wp) = (request.owner_role.clone(), request.owner_wp.clone());
        let mut start = ProcessStart::new(engine, owner_role, owner_wp)
            .with_process_uuid(process_id.as_uuid())
            .with_os_pid(os_pid)
            .with_parent_session_id(request.parent_session_id.clone())
            .with_wp_id(request.wp_id.clone().unwrap_or_else(|| WP_ID.to_owned()))
            .with_mt_id(request.mt_id.clone().unwrap_or_else(|| MT_ID.to_owned()))
            .with_metadata_jsonb(process_scope_metadata(&self.process_scope));
        if self.probe.sandboxed.load(Ordering::SeqCst) {
            start = start
                .with_sandbox_adapter_id("operator-chat-proof-adapter")
                .with_sandbox_internal_id(process_id.as_uuid().to_string());
        }
        self.ledger
            .record_start(start)
            .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;

        let model_id = ModelId::new_v7();
        let runtime = Arc::new(ProofRuntime::new(self.mode, self.probe.clone()));
        let teardown_blocked = self.probe.teardown_blocked.clone();
        let teardown_failures = self.probe.teardown_failures.clone();
        let teardown_calls = self.probe.teardown_calls.clone();
        let teardown: SessionTeardown = Arc::new(move || {
            let teardown_blocked = teardown_blocked.clone();
            let teardown_failures = teardown_failures.clone();
            teardown_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                while teardown_blocked.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let fails = teardown_failures
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
                    .is_ok();
                if fails {
                    return Err(SwarmError::LedgerFailed(TEARDOWN_FAILURE.to_owned()));
                }
                Ok(())
            })
        });
        let mut live = LiveSession::new(
            runtime,
            model_id,
            CancellationToken::new(),
            teardown,
            process_id,
            os_pid,
        );
        // As the production factory does: the end of a session compares this kind with its START.
        live.ledger_engine_kind_override = Some(engine);
        Ok(live)
    }
}

struct ProofRuntime {
    mode: RuntimeMode,
    probe: Arc<LaunchProbe>,
    capabilities: ModelCapabilities,
    activity: RuntimeActivityTracker,
    kv: KvCacheHandle,
    lora: LoraStackHandle,
    steering: SteeringHookHandle,
}

impl ProofRuntime {
    fn new(mode: RuntimeMode, probe: Arc<LaunchProbe>) -> Self {
        Self {
            mode,
            probe,
            capabilities: ModelCapabilities::default(),
            activity: RuntimeActivityTracker::new(),
            kv: KvCacheHandle::new("operator-chat-surreal-kv"),
            lora: LoraStackHandle::new("operator-chat-surreal-lora"),
            steering: SteeringHookHandle::new("operator-chat-surreal-steering"),
        }
    }
}

#[async_trait]
impl ModelRuntime for ProofRuntime {
    async fn load(
        &mut self,
        _spec: handshake_core::model_runtime::LoadSpec,
    ) -> Result<ModelId, ModelRuntimeError> {
        Ok(ModelId::new_v7())
    }

    async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> {
        Ok(())
    }

    fn generate(&self, request: GenerateRequest) -> TokenStream {
        *self.probe.prompt.lock().expect("prompt probe") = Some(request.prompt.clone());
        // Registered as the shipped runtimes do; a profile turn accepts output only when the
        // generation it owns has settled.
        let activity = self
            .activity
            .try_register(
                request.id,
                RuntimeActivityKind::Generate,
                Some(request.cancel.clone()),
            )
            .expect("the proof runtime admits generation");
        let line_end = if self.probe.open_prefix.load(Ordering::SeqCst) { "" } else { "\n" };
        let answer = match *self.probe.plain_answer.lock().expect("plain answer") {
            Some(answer) => answer.to_owned(),
            None => json!({
                "type": "item.completed",
                "item": {
                    "id": "operator-chat-proof-output",
                    "type": "agent_message",
                    "text": request.prompt.as_str()
                }
            })
            .to_string(),
        };
        let prefix = GeneratedToken {
            token_id: 1,
            text: format!("{answer}{line_end}"),
            logprob: None,
            finish_reason: None,
        };
        let tokens: TokenStream = match self.mode {
            RuntimeMode::Complete => {
                let probe = self.probe.clone();
                Box::pin(stream::once(async move {
                    while probe.answer_held.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(prefix)
                }))
            }
            RuntimeMode::FailAfterPrefix => Box::pin(stream::iter(vec![
                Ok(prefix),
                Err(ModelRuntimeError::GenerateError(
                    "deterministic operator-chat stream failure".to_owned(),
                )),
            ])),
            RuntimeMode::WaitForCancellation if self.probe.late_block.load(Ordering::SeqCst) => {
                let cancel = request.cancel;
                let (after_prefix, after_late) = (self.probe.clone(), self.probe.clone());
                Box::pin(
                    stream::iter(vec![Ok(prefix)])
                        .chain(stream::once(async move {
                            after_prefix.prefix_consumed.store(true, Ordering::SeqCst);
                            cancel.cancelled().await;
                            Ok(GeneratedToken {
                                token_id: 2,
                                text: format!("{LATE_BLOCK}\n"),
                                logprob: None,
                                finish_reason: None,
                            })
                        }))
                        .chain(stream::once(async move {
                            after_late.late_block_consumed.store(true, Ordering::SeqCst);
                            Ok(GeneratedToken {
                                token_id: 3,
                                text: String::new(),
                                logprob: None,
                                finish_reason: Some(FinishReason::Cancelled),
                            })
                        })),
                )
            }
            RuntimeMode::WaitForCancellation
                if self.probe.ignores_cancellation.load(Ordering::SeqCst) =>
            {
                Box::pin(stream::pending())
            }
            RuntimeMode::WaitForCancellation => {
                let cancel = request.cancel;
                Box::pin(stream::once(async move {
                    cancel.cancelled().await;
                    Ok(GeneratedToken {
                        token_id: 2,
                        text: String::new(),
                        logprob: None,
                        finish_reason: Some(FinishReason::Cancelled),
                    })
                }))
            }
        };
        Box::pin(tokens.map(move |token| {
            let _held_until_the_stream_ends = &activity;
            token
        }))
    }

    async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        Ok(Score {
            token_logprobs: Vec::new(),
            mean_logprob: 0.0,
        })
    }

    async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
        Ok(Embedding { vector: Vec::new() })
    }

    fn capabilities(&self, _id: ModelId) -> Result<&ModelCapabilities, ModelRuntimeError> {
        Ok(&self.capabilities)
    }

    fn kv_cache(&self, _id: ModelId) -> Result<KvCacheHandle, ModelRuntimeError> {
        Ok(self.kv.clone())
    }

    fn lora_stack(&self, _id: ModelId) -> Result<LoraStackHandle, ModelRuntimeError> {
        Ok(self.lora.clone())
    }

    fn steering_hooks(&self, _id: ModelId) -> Result<SteeringHookHandle, ModelRuntimeError> {
        Ok(self.steering.clone())
    }

    fn cancel(&self, token: CancellationToken) {
        token.cancel();
    }
}

/// Service over a spawned (durably acknowledging) ProcessLedger writer (MT-172 batch-13).
/// Current contract: session teardown persists its STOP row with a durable store acknowledgement
/// (swarm_orchestration/coordinator.rs persist_session_stop -> stop_with_durable_ack;
/// process_ledger/writer.rs ProcessLedgerDurabilityAck: "Queue acceptance alone is not
/// durability"), which a manually drained ledger can never provide while the launch is in
/// flight. The writer is the production one on the same injected SurrealProcessLedgerStore.
struct DurableServiceHarness {
    service: Arc<OperatorChatLaunchService>,
    coordinator: Arc<SwarmCoordinator>,
    probe: Arc<LaunchProbe>,
    sink: Arc<RecordingSwarmSink>,
    recorder: Arc<CapturingRecorder>,
    ledger: LedgerBatcher,
    writer_join: Option<tokio::task::JoinHandle<Result<(), handshake_core::process_ledger::ProcessLedgerError>>>,
}

fn build_service_durable(
    store: ModelLaneStore,
    process_scope: ReclaimResourceScope,
    mode: RuntimeMode,
    catalog: Arc<ModelCatalog>,
    process_store: Arc<SurrealProcessLedgerStore>,
) -> DurableServiceHarness {
    build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)),
        store,
        process_scope,
        mode,
        catalog,
        process_store,
    )
}

fn build_service_durable_configured(
    config: SwarmConfig,
    store: ModelLaneStore,
    process_scope: ReclaimResourceScope,
    mode: RuntimeMode,
    catalog: Arc<ModelCatalog>,
    process_store: Arc<SurrealProcessLedgerStore>,
) -> DurableServiceHarness {
    let (ledger, writer_join) = LedgerBatcher::spawn(
        process_store,
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let probe = Arc::new(LaunchProbe::default());
    let sink = Arc::new(RecordingSwarmSink::new());
    let access = store.access().clone();
    let coordinator = Arc::new(SwarmCoordinator::new_with_model_lane_store(
        config,
        Arc::new(ProofFactory {
            ledger: ledger.clone(),
            process_scope,
            access,
            mode,
            probe: probe.clone(),
        }),
        sink.clone(),
        ledger.clone(),
        store,
    ));
    let recorder = Arc::new(CapturingRecorder::default());
    let service = Arc::new(OperatorChatLaunchService::new(
        coordinator.clone(),
        catalog,
        recorder.clone(),
    ));
    DurableServiceHarness {
        service,
        coordinator,
        probe,
        sink,
        recorder,
        ledger,
        writer_join: Some(writer_join),
    }
}

/// A store on its own fresh in-memory lifecycle registry with `scope` registered ACTIVE there.
/// The registry is process memory, not the database session: a mismatched scope registered here is
/// still refused by the stored five-field row predicate.
fn active_store(
    storage: SurrealStorage,
    scope: ResourceScope,
) -> (ModelLaneStore, ResourceAccessLifecycleRegistry) {
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
        .expect("active store requires an exact scope");
    let lifecycle = ResourceAccessLifecycleRegistry::new();
    lifecycle
        .register_active(exact)
        .expect("register active resource context");
    (
        ModelLaneStore::new_scoped_with_lifecycle(storage, scope, lifecycle.clone()),
        lifecycle,
    )
}

fn process_scope(scope: &ResourceScope) -> ReclaimResourceScope {
    ReclaimResourceScope {
        account_uuid: scope.owner_account_id.as_uuid(),
        actor_uuid: scope.actor_principal_id.as_uuid(),
        session_uuid: scope
            .authenticated_session
            .expect("exact scope session")
            .as_uuid(),
        workspace_id: scope
            .workspace
            .as_ref()
            .expect("exact scope workspace")
            .as_str()
            .to_owned(),
        access_space_uuid: scope
            .access_space
            .expect("exact scope access space")
            .as_uuid(),
    }
}

fn process_scope_metadata(scope: &ReclaimResourceScope) -> Value {
    json!({
        "owner_account_id": scope.account_uuid.to_string(),
        "actor_principal_id": scope.actor_uuid.to_string(),
        "authenticated_session_id": scope.session_uuid.to_string(),
        "access_space_id": scope.access_space_uuid.to_string(),
        "workspace_id": scope.workspace_id,
    })
}

fn selection(
    lane_kind: OperatorChatLaneKind,
    model_id: impl Into<String>,
    owner: &str,
) -> OperatorChatSelection {
    let (cloud_provider, cli_provider) = match lane_kind {
        OperatorChatLaneKind::Cloud => (Some("anthropic".to_owned()), None),
        OperatorChatLaneKind::Cli => (None, Some("codex".to_owned())),
        OperatorChatLaneKind::Local | OperatorChatLaneKind::Subagent => (None, None),
    };
    OperatorChatSelection {
        engine_profile: None,
        engine_profile_session: None,
        lane_kind,
        model_id: model_id.into(),
        cloud_provider,
        cli_provider,
        working_dir: env!("CARGO_MANIFEST_DIR").to_owned(),
        worktree_id: Some("wt-operator-chat-surreal".to_owned()),
        prompt: format!("operator-chat proof prompt for {owner}"),
        owner_session: owner.to_owned(),
        parent_session_id: "operator-chat-parent".to_owned(),
        work_packet_id: Some(WP_ID.to_owned()),
        micro_task_id: Some(MT_ID.to_owned()),
    }
}

fn selection_audit_for_run(
    run: &ModelLaneRunRecord,
    selected_model_id: &str,
    suffix: &str,
) -> NewModelLaneSelectionAudit {
    NewModelLaneSelectionAudit {
        audit_id: format!("selection-audit-{suffix}"),
        run_id: run.run_id.clone(),
        selected_model_id: selected_model_id.to_owned(),
        actor_ref: "principal://operator-chat-proof".to_owned(),
        reason: "operator_chat_lifecycle_proof".to_owned(),
        selection_context: json!({"source": "operator_chat_surreal_tests"}),
        event_ledger_stream_id: run.event_ledger_stream_id.clone(),
        work_packet_id: run.work_packet_id.clone().expect("run WP Locus"),
        micro_task_id: run.micro_task_id.clone().expect("run MT Locus"),
        task_board_id: run.task_board_id.clone().expect("run task-board Locus"),
        owner_session: run.owner_session.clone(),
        idempotency_key: format!("idem-selection-audit-{suffix}"),
        created_at_utc: Utc::now().to_rfc3339(),
    }
}

fn registered_local_catalog() -> (Arc<ModelCatalog>, String) {
    registered_local_catalog_for(RuntimeAdapterBinding::Candle)
}

fn registered_local_catalog_for(
    runtime_binding: RuntimeAdapterBinding,
) -> (Arc<ModelCatalog>, String) {
    let model_id = ModelId::new_v7();
    let mut registry = ModelRegistry::default();
    registry
        .register(ModelRegistration {
            model_id,
            artifact_path: "operator-chat-surreal-proof.gguf".into(),
            sha256: LOCAL_ARTIFACT_SHA256,
            runtime_binding,
            declared_capabilities: ModelCapabilities::default(),
            base_model_tag: BaseModelTag::new("Operator Chat Surreal Proof"),
            registered_at_utc: Utc::now(),
            registered_by: OperatorId::new("operator-chat-surreal-test"),
            provider: ProviderKind::Local,
        })
        .expect("register local proof model");
    registry
        .mark_loaded(model_id)
        .expect("mark local model ready");
    (
        ModelCatalog::from_registry(Arc::new(registry)),
        model_id.to_string(),
    )
}

async fn table_count(storage: &SurrealStorage, table_name: &str) -> u64 {
    let inspector = storage.test_inspector();
    let table = inspector
        .table_selector(table_name)
        .await
        .unwrap_or_else(|error| panic!("select {table_name}: {error}"));
    inspector
        .row_count(&table, RowFilter::All)
        .await
        .unwrap_or_else(|error| panic!("count {table_name}: {error}"))
}

/// Durable run, lane, message and selection-audit rows. Cleanup receipts and process lifecycle events
/// are left out: a refused launch may still record the teardown of its own process.
async fn launch_authority_counts(storage: &SurrealStorage) -> [u64; 4] {
    let inspector = storage.test_inspector();
    let table = inspector
        .table_selector("model_lane_authority")
        .await
        .expect("select ModelLane authority");
    let mut counts = [0; 4];
    for (count, kind) in counts
        .iter_mut()
        .zip(["run", "lane", "message", "selection_audit"])
    {
        *count = inspector
            .row_count(
                &table,
                RowFilter::FieldEquals {
                    field: table.field("record_kind").expect("record_kind field"),
                    value: ScalarValue::from(kind),
                },
            )
            .await
            .unwrap_or_else(|error| panic!("count {kind}: {error}"));
    }
    counts
}

async fn event_exists(storage: &SurrealStorage, event_id: &str) -> bool {
    let inspector = storage.test_inspector();
    let table = inspector
        .table_selector("kernel_event_ledger")
        .await
        .expect("select canonical EventLedger");
    let field = table.field("event_id").expect("EventLedger event_id field");
    inspector
        .exists(
            &table,
            RowFilter::FieldEquals {
                field,
                value: ScalarValue::from(event_id),
            },
        )
        .await
        .expect("inspect canonical EventLedger event")
}

async fn cleanup_scope(mut isolated: IsolatedSurrealTestStore, storage: SurrealStorage) {
    drop(storage);
    isolated
        .close_for_reopen()
        .await
        .expect("shutdown isolated storage");
    let diagnostics = isolated.cleanup().await.expect("clean isolated scope");
    assert!(diagnostics.database_absent);
    assert!(diagnostics.namespace_absent_after_reopen);
    assert!(diagnostics.error.is_none());
}

/// Authenticated route scope (MT-172 batch-13, CX-VERIFY-004). Current contract: Dexterity
/// launch persistence writes the ModelLane run/lane pair through `ModelLaneStore`
/// (swarm_orchestration/coordinator.rs record_prepared_launch), which requires the module schemas
/// (`IsolatedSurrealTestStore::create` bootstraps only the base schema, so `model_lane_authority`
/// is absent) and the original authenticated Workspace Create record-user operation
/// (model_lane.rs record_run: "ModelLane source creation requires its original authenticated
/// Create operation"). Authority comes from the canonical shared fixture
/// `test_harness::crdt_workspace::AuthenticatedModelLaneFixture` (real Owner session, real
/// workspace producer, module schemas, active lifecycle).
async fn open_authenticated_scope(
    label: &str,
) -> (
    IsolatedSurrealTestStore,
    SurrealStorage,
    ReclaimResourceScope,
    Arc<SurrealProcessLedgerStore>,
    handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture,
) {
    open_authenticated_scope_bound(label, None).await
}

/// As [`open_authenticated_scope`], with the session bound to the SHA-256 of a live native channel
/// token, so that the same login also passes the mounted HTTP routes.
async fn open_authenticated_scope_bound(
    label: &str,
    channel_binding_hash: Option<&str>,
) -> (
    IsolatedSurrealTestStore,
    SurrealStorage,
    ReclaimResourceScope,
    Arc<SurrealProcessLedgerStore>,
    handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture,
) {
    let isolated = IsolatedSurrealTestStore::create()
        .await
        .expect("allocate isolated embedded Surreal scope");
    let storage = isolated.storage().clone();
    let fixture = AuthenticatedModelLaneFixture::create_with_channel_binding(
        &storage,
        &format!("operator-chat-{label}"),
        &[],
        channel_binding_hash,
    )
    .await
    .expect("canonical authenticated ModelLane fixture");
    let process_scope = process_scope(&fixture.identity.scope);
    let process_store = Arc::new(
        SurrealProcessLedgerStore::open(storage.clone())
            .await
            .expect("open ProcessLedger on the same injected storage"),
    );
    (isolated, storage, process_scope, process_store, fixture)
}

/// Launch under the original authenticated Workspace Create operation, which every ModelLane source
/// write requires. A failure to authenticate that operation is a fixture fault, never a launch result.
async fn launch_authenticated(
    fixture: &AuthenticatedModelLaneFixture,
    create: &AuthenticatedModelLaneTestOperation,
    service: &OperatorChatLaunchService,
    selection: &OperatorChatSelection,
) -> Result<OperatorChatLaunched, OperatorChatError> {
    create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(service.launch(selection).await)
        })
        .await
        .expect("authenticate Workspace Create")
}

/// Close the spawned ProcessLedger writer and require that everything queued reached the store.
async fn flush_durable(harness: &mut DurableServiceHarness, what: &str) {
    assert!(
        matches!(
            handshake_core::process_ledger::drain_and_join_ledger_writer(
                &harness.ledger,
                harness.writer_join.take().expect("spawned ledger writer"),
                Duration::from_secs(5),
            )
            .await,
            handshake_core::process_ledger::LedgerDrainJoinOutcome::Flushed
        ),
        "flush {what}"
    );
}

#[tokio::test]
async fn operator_chat_surreal_launch_capture_scope_restart_and_eventledger() {
    let (mut isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("launch-restart").await;
    let namespace = isolated.namespace().to_owned();
    let database = isolated.database().to_owned();
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let mut harness = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let launched = launch_authenticated(
        &fixture,
        &create,
        &harness.service,
        &selection(
            OperatorChatLaneKind::Cli,
            "gpt-5-codex",
            "owner-launch-restart",
        ),
    )
    .await
    .expect("launch and capture through the Surreal-backed service");
    assert_eq!(launched.captured_message_count, 1);
    let replay = read
        .run(store.replay_run(&launched.run_id))
        .await
        .expect("replay launched run in exact scope");
    assert_eq!(
        replay.messages.len(),
        2,
        "operator prompt plus model output"
    );
    // Both activity events name the workspace of the login that launched, which gives them their owner.
    let activity_workspaces = harness
        .recorder
        .events
        .lock()
        .expect("recorder lock")
        .iter()
        .filter(|event| event.payload["type"] == json!("agent_activity"))
        .map(|event| event.wsids.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        activity_workspaces,
        vec![vec![fixture.identity.workspace_id.clone()]; 2]
    );
    for record in replay
        .messages
        .iter()
        .map(|message| (&message.event_ledger_event_id, message.event_ledger_seq))
        .chain(std::iter::once((
            &replay.run.event_ledger_event_id,
            replay.run.event_ledger_seq,
        )))
    {
        assert!(!record.0.is_empty());
        assert!(record.1 > 0);
        assert!(event_exists(&storage, record.0).await);
    }
    let process_uuid = replay
        .lanes
        .iter()
        .find_map(|lane| lane.process_ownership_ref.as_deref())
        .and_then(|reference| reference.strip_prefix("process-ledger://"))
        .and_then(|value| Uuid::parse_str(value).ok())
        .expect("process-backed lane carries a ProcessLedger UUID");
    flush_durable(
        &mut harness,
        "ProcessLedger START/STOP to the same SurrealStorage",
    )
    .await;
    let ownership = process_store
        .inspect_ownership_by_process_uuid(&process_scope, process_uuid)
        .await
        .expect("inspect exact-scope process authority")
        .expect("process lifecycle exists");
    assert!(ownership.stopped_at.is_some());
    assert_eq!(ownership.resource_scope, process_scope);
    assert!(table_count(&storage, "kernel_event_ledger").await > 0);

    // Every handle on the storage goes before the reopen; only the persisted identity survives it.
    let identity = fixture.identity.clone();
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    drop(storage);
    isolated
        .reopen()
        .await
        .expect("reopen original embedded scope");
    assert_eq!(isolated.namespace(), namespace);
    assert_eq!(isolated.database(), database);
    let restarted_storage = isolated.storage().clone();
    // The lifecycle registry is in memory, so the reopened storage starts without the tuple:
    // `attach` registers the same authenticated tuple again, and the new Read operation re-reads
    // the persisted session and grants.
    let restarted_fixture = AuthenticatedModelLaneFixture::attach(identity, &restarted_storage)
        .await
        .expect("re-attach the authenticated tuple to the reopened storage");
    let restarted_read = restarted_fixture
        .workspace_read()
        .await
        .expect("reauthorize canonical workspace Read after restart");
    let restarted_store = restarted_fixture.store();
    let restarted = restarted_read
        .run(restarted_store.replay_run(&launched.run_id))
        .await
        .expect("replay survives restart on the same storage identity");
    assert_eq!(restarted.messages, replay.messages);
    drop(restarted_store);
    drop(restarted_read);
    drop(restarted_fixture);
    cleanup_scope(isolated, restarted_storage).await;
}

/// Start a chat launch in its own task under its own authenticated Workspace Create operation.
fn spawn_launch(
    fixture: &AuthenticatedModelLaneFixture,
    create: &AuthenticatedModelLaneTestOperation,
    service: &Arc<OperatorChatLaunchService>,
    owner: &str,
) -> tokio::task::JoinHandle<Result<OperatorChatLaunched, OperatorChatError>> {
    let service = service.clone();
    let create = create.clone();
    let capabilities = fixture.capabilities.clone();
    let selection = selection(OperatorChatLaneKind::Cli, "gpt-5-codex", owner);
    tokio::spawn(async move {
        create
            .run_with_configured_registry(capabilities, async {
                Ok(service.launch(&selection).await)
            })
            .await
            .expect("authenticate Workspace Create")
    })
}

/// Waits up to 30 seconds for `condition`.
macro_rules! wait_for {
    ($what:literal, $condition:expr) => {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !$condition {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect($what)
    };
}

/// The one cleanup receipt of `instance_id`.
async fn cleanup_receipt(
    store: &ModelLaneStore,
    instance_id: ModelInstanceId,
) -> ModelLaneCleanupReceiptInspection {
    let mut receipts = store
        .test_cleanup_receipts_bounded(64)
        .await
        .expect("bounded cleanup receipts")
        .into_iter()
        .filter(|receipt| receipt.instance_id == instance_id.to_string())
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 1, "one cleanup receipt per session");
    receipts.remove(0)
}

/// The process behind a cleanup receipt has its durable STOP.
async fn assert_stop_written(
    process_store: &SurrealProcessLedgerStore,
    process_scope: &ReclaimResourceScope,
    receipt: &ModelLaneCleanupReceiptInspection,
) {
    let process = process_store
        .inspect_ownership_by_process_uuid(process_scope, receipt.process_uuid)
        .await
        .expect("inspect the ended process")
        .expect("the ended process has a ledger row");
    assert!(process.stopped_at.is_some(), "{process:?}");
}

/// The recorded status of one lane, read under the caller's own Workspace Read.
async fn lane_status(
    read: &AuthenticatedModelLaneTestOperation,
    store: &ModelLaneStore,
    run_id: &str,
    lane_id: &str,
) -> ModelLaneStatus {
    read.run(store.replay_run(run_id))
        .await
        .expect("replay the run")
        .lanes
        .into_iter()
        .find(|lane| lane.lane_id == lane_id)
        .expect("lane is replayed")
        .status
        .clone()
}

/// The status, restart generation and process that one lane records.
async fn lane_process(
    read: &AuthenticatedModelLaneTestOperation,
    store: &ModelLaneStore,
    run_id: &str,
    lane_id: &str,
) -> (ModelLaneStatus, i64, Option<String>) {
    let lane = read
        .run(store.replay_run(run_id))
        .await
        .expect("replay the run")
        .lanes
        .into_iter()
        .find(|lane| lane.lane_id == lane_id)
        .expect("lane is replayed");
    (
        lane.status.clone(),
        lane.restart_generation,
        lane.process_ownership_ref.clone(),
    )
}

/// The database refused to sign the login in, before any grant or row was looked at.
fn is_refused_signin(error: &ModelLaneError) -> bool {
    matches!(
        error,
        ModelLaneError::Surreal(
            handshake_core::storage::surreal::SurrealStorageError::Database(error)
        ) if matches!(error.details(), surrealdb::types::ErrorDetails::NotFound(None))
            && error.message() == "No record was returned"
    )
}

/// A launch whose lane save fails must stop its process and free its slot. Its receipts name a lane
/// only when the store holds one, and a lane that was saved behind a timeout is closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_failed_lane_save_stops_and_releases_session() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("lane-save-failure").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    for (fault, applied) in [
        (LaneSaveFaultForTest::NotApplied, false),
        (LaneSaveFaultForTest::AppliedButTimedOut, true),
    ] {
        let mut harness = build_service_durable(
            store.clone(),
            process_scope.clone(),
            RuntimeMode::Complete,
            ModelCatalog::empty(),
            process_store.clone(),
        );
        let before = launch_authority_counts(&storage).await;
        harness.coordinator.set_lane_save_fault_for_test(fault);
        let failed = launch_authenticated(
            &fixture,
            &create,
            &harness.service,
            &selection(OperatorChatLaneKind::Cli, "gpt-5-codex", "owner-lane-save"),
        )
        .await
        .expect_err("a launch whose lane save fails cannot succeed")
        .to_string();
        assert!(
            failed.contains("Dexterity launch record failed"),
            "{failed}"
        );
        assert_eq!(harness.coordinator.live_session_count(), 0);

        let receipt = cleanup_receipt(
            &store,
            harness.probe.instance_id().expect("failed instance id"),
        )
        .await;
        assert_eq!(receipt.status, "completed");
        assert_eq!(receipt.terminal_state, "Cancelled");
        assert_eq!(receipt.reason, "dexterity_model_lane_record_failed");
        assert_stop_written(&process_store, &process_scope, &receipt).await;
        let run_id = harness.probe.run_id().expect("failed run id captured");
        let lane_id = harness.probe.lane_id().expect("failed lane id captured");
        if applied {
            assert_eq!(receipt.lane_id.as_deref(), Some(lane_id.as_str()));
            assert_eq!(
                lane_status(&read, &store, &run_id, &lane_id).await,
                ModelLaneStatus::Cancelled
            );
        } else {
            assert_eq!(receipt.lane_id, None);
            assert_eq!(launch_authority_counts(&storage).await, before);
        }
        flush_durable(&mut harness, "failed lane save process lifecycle").await;
    }
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A cancel that arrives while the lane is still being saved waits for the save, so the saved lane is
/// closed and not left open without a session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_cancel_during_lane_save_closes_the_lane() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("lane-save-cancel").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    // The save is held on purpose, so a slow disk must not use up the bounded wait for it.
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(60)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let (arrived, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    harness
        .coordinator
        .set_lane_save_fault_for_test(LaneSaveFaultForTest::Pause {
            arrived: arrived.clone(),
            release: release.clone(),
        });
    let launch_task = spawn_launch(&fixture, &create, &harness.service, "owner-save-cancel");
    tokio::time::timeout(Duration::from_secs(30), arrived.notified())
        .await
        .expect("launch reaches the lane save");
    let instance_id = harness.probe.instance_id().expect("loading instance id");
    let cancel_task = {
        let coordinator = harness.coordinator.clone();
        let create = create.clone();
        tokio::spawn(async move {
            create
                .run(async {
                    Ok(coordinator
                        .cancel_session(instance_id, "operator-cancel-during-save")
                        .await)
                })
                .await
                .expect("authenticate Workspace Create")
        })
    };
    // The cancel owns the cleanup before the save goes on; the cleanup itself waits for the save.
    tokio::time::timeout(Duration::from_secs(30), async {
        while harness.coordinator.session_state(instance_id)
            != Some(handshake_core::swarm_orchestration::ModelSessionState::Cancelling)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cancel claims the loading session");
    assert!(!cancel_task.is_finished());
    release.notify_one();
    cancel_task
        .await
        .expect("cancel task joins")
        .expect("cancel finishes after the save");
    launch_task
        .await
        .expect("launch task joins")
        .expect_err("a cancelled launch cannot succeed");
    assert_eq!(harness.coordinator.live_session_count(), 0);
    let run_id = harness.probe.run_id().expect("cancelled run id captured");
    let lane_id = harness.probe.lane_id().expect("cancelled lane id captured");
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Cancelled
    );
    let receipt = cleanup_receipt(&store, instance_id).await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.reason, "operator-cancel-during-save");
    assert_eq!(receipt.lane_id.as_deref(), Some(lane_id.as_str()));
    assert_stop_written(&process_store, &process_scope, &receipt).await;
    flush_durable(&mut harness, "cancelled lane save process lifecycle").await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The database stores no failed launch for the restart of a lane that had started. The failure still
/// counts: it reaches the breaker and the event with its own class, and the lane keeps its ending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_failed_restart_counts_in_the_breaker() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("failed-restart").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_breaker(BreakerConfig {
            failure_threshold: 2,
            cooldown: Duration::from_secs(600),
        }),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let first = harness
        .service
        .build_spawn_request(&selection(
            OperatorChatLaneKind::Cli,
            "gpt-5-codex",
            "owner-failed-restart",
        ))
        .expect("build the launch request");
    let mut restart = first.clone();
    restart.instance_id.instance += 1;
    restart
        .dexterity_launch
        .as_mut()
        .expect("the request has a launch contract")
        .restart_generation = 1;
    let instance_id = restart.instance_id;
    let spawn = |request: SpawnRequest| {
        let (coordinator, create, capabilities) = (
            harness.coordinator.clone(),
            create.clone(),
            fixture.capabilities.clone(),
        );
        async move {
            create
                .run_with_configured_registry(capabilities, async {
                    Ok(coordinator.spawn_session(request).await)
                })
                .await
                .expect("authenticate Workspace Create")
        }
    };
    let started = spawn(first).await.expect("spawn the first generation");
    create
        .run(async {
            Ok(harness
                .coordinator
                .cancel_session(started, "first-generation-cancel")
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("end the first generation");
    let run_id = harness.probe.run_id().expect("run id captured");
    let lane_id = harness.probe.lane_id().expect("lane id captured");
    let ended = lane_process(&read, &store, &run_id, &lane_id).await;
    assert_eq!((&ended.0, ended.1), (&ModelLaneStatus::Cancelled, 0));

    harness.probe.create_fails.store(true, Ordering::SeqCst);
    let failure = spawn(restart.clone())
        .await
        .expect_err("the factory of the restart fails");
    let SwarmError::FactoryFailed(detail) = &failure else {
        panic!("the factory failure keeps its class: {failure}");
    };
    assert!(detail.starts_with(FACTORY_FAILURE), "{detail}");
    assert!(
        detail.contains("its failed lane was not recorded"),
        "{detail}"
    );
    let tripped = spawn(restart.clone())
        .await
        .expect_err("the second failure opens the breaker");
    assert!(
        matches!(tripped, SwarmError::BreakerOpen { .. }),
        "{tripped}"
    );
    assert!(
        tripped.to_string().contains("its failed lane was not recorded"),
        "{tripped}"
    );
    let calls = harness.probe.factory_calls.load(Ordering::SeqCst);
    let suppressed = spawn(restart)
        .await
        .expect_err("the open breaker refuses the next restart");
    assert!(
        matches!(suppressed, SwarmError::BreakerOpen { .. }),
        "{suppressed}"
    );
    assert!(
        !suppressed.to_string().contains("its failed lane was not recorded"),
        "a refused start has no lane: {suppressed}"
    );
    assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), calls);

    let original = SwarmError::FactoryFailed(FACTORY_FAILURE.to_owned()).to_string();
    let events = harness.sink.events();
    let failed: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            SwarmEvent::SessionFailed {
                instance_id, error, ..
            } => Some((*instance_id, error.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        failed,
        [(instance_id, original.clone()), (instance_id, original)]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        SwarmEvent::BreakerTripped {
            consecutive_failures: 2,
            ..
        }
    )));
    assert_eq!(harness.coordinator.live_session_count(), 0);
    assert_eq!(lane_process(&read, &store, &run_id, &lane_id).await, ended);
    flush_durable(&mut harness, "failed restart process lifecycle").await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A restarted lane keeps its lane id, so an older row exists while the new save is undecided. Nothing
/// may be written under that lane id then: the process stops, the session waits, and once the save is
/// known not to have happened the first receipt names no lane.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_restarted_lane_with_undecided_save_writes_no_receipt() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("lane-save-restart").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let mut harness = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let first = harness
        .service
        .build_spawn_request(&selection(
            OperatorChatLaneKind::Cli,
            "gpt-5-codex",
            "owner-save-restart",
        ))
        .expect("build the launch request");
    let mut restart = first.clone();
    restart.instance_id.instance += 1;
    restart
        .dexterity_launch
        .as_mut()
        .expect("the request has a launch contract")
        .restart_generation = 1;
    create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            let instance_id = harness
                .coordinator
                .spawn_session(first)
                .await
                .expect("spawn the first generation");
            harness
                .coordinator
                .cancel_session(instance_id, "first-generation-cancel")
                .await
                .expect("end the first generation");
            Ok(())
        })
        .await
        .expect("authenticate Workspace Create");
    let run_id = harness.probe.run_id().expect("run id captured");
    let lane_id = harness.probe.lane_id().expect("lane id captured");
    let older = lane_process(&read, &store, &run_id, &lane_id).await;

    let (arrived, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    harness
        .coordinator
        .set_lane_save_fault_for_test(LaneSaveFaultForTest::Pause {
            arrived: arrived.clone(),
            release,
        });
    let instance_id = restart.instance_id;
    let launch_task = {
        let (coordinator, create, capabilities) = (
            harness.coordinator.clone(),
            create.clone(),
            fixture.capabilities.clone(),
        );
        tokio::spawn(async move {
            create
                .run_with_configured_registry(capabilities, async {
                    Ok(coordinator.spawn_session(restart).await)
                })
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(30), arrived.notified())
        .await
        .expect("the restart reaches the lane save");
    assert_eq!(harness.probe.lane_id().as_deref(), Some(lane_id.as_str()));
    let undecided = create
        .run(async {
            Ok(harness
                .coordinator
                .cancel_session(instance_id, "restart-cancel")
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("the lane save is still running")
        .to_string();
    assert!(
        undecided.contains("lane save is still running"),
        "{undecided}"
    );
    assert_eq!(harness.coordinator.live_session_count(), 1);
    let receipts = store
        .test_cleanup_receipts_bounded(64)
        .await
        .expect("bounded cleanup receipts");
    assert!(
        receipts
            .iter()
            .all(|receipt| receipt.instance_id != instance_id.to_string()),
        "no receipt may exist while the lane save is undecided"
    );
    let process_uuid = harness.probe.process_uuid().expect("restart process uuid");
    let process = process_store
        .inspect_ownership_by_process_uuid(&process_scope, process_uuid)
        .await
        .expect("inspect the restarted process")
        .expect("the restarted process has a ledger row");
    assert!(process.stopped_at.is_some(), "{process:?}");

    // The launch goes away without saving; only the older generation is stored.
    launch_task.abort();
    assert!(launch_task
        .await
        .expect_err("the launch was aborted")
        .is_cancelled());
    create
        .run(async {
            Ok(harness
                .coordinator
                .cancel_session(instance_id, "restart-cancel-again")
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("the retry finds no lane of this session and finishes");
    assert_eq!(harness.coordinator.live_session_count(), 0);
    let receipt = cleanup_receipt(&store, instance_id).await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.reason, "restart-cancel");
    assert_eq!(receipt.lane_id, None);
    assert_eq!(receipt.process_uuid, process_uuid);
    assert_eq!(
        lane_process(&read, &store, &run_id, &lane_id).await,
        older,
        "the older generation is untouched"
    );
    flush_durable(&mut harness, "restarted lane process lifecycle").await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The lease reaper ends a session without an operation, so nobody may close its lane yet. Only a
/// Workspace Create of the session's own login supplies that authority later. A Read operation and
/// another login of the same user are refused and do not take its place, and the reaper's intent stays.
/// The same holds when an Update without a configured capability registry ends the session first: the
/// login's Create cannot be derived then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_reaped_session_is_finished_by_its_own_login() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("reaped-session").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let identity = &fixture.identity;
    let other_login = storage
        .issue_authenticated_session(
            &identity.account_id,
            &identity.principal_id,
            &identity.access_space_id,
            Some(&identity.channel_binding_hash),
            Duration::from_secs(3600),
        )
        .await
        .expect("second login of the same user");
    assert_ne!(other_login.session_id, identity.session_id);
    let mut other_exact = identity.exact.clone();
    other_exact.authenticated_session_id = AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&other_login.session_id).expect("second session id"),
    );
    let other_create = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        AuthorizationRequest {
            session_token: other_login.token.clone(),
            channel_binding_hash: Some(identity.channel_binding_hash.clone()),
            capability_id: "fs.write".to_owned(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: identity.workspace_id.clone(),
            action: ResourceAction::Create,
        },
        other_exact,
    )
    .await
    .expect("the second login may create in the same workspace");

    // The lease is over at once, but the reaper only starts after the launch and scans once.
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8))
            .with_lease_ttl(Duration::from_millis(1))
            .with_reaper_scan_interval(Duration::from_secs(3600)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    // A session without a running turn: no launch task is left that could end it itself.
    let request = harness
        .service
        .build_spawn_request(&selection(
            OperatorChatLaneKind::Cli,
            "gpt-5-codex",
            "owner-reaped",
        ))
        .expect("build the launch request");
    let instance_id = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness.coordinator.spawn_session(request).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("spawn the session");
    let run_id = harness.probe.run_id().expect("run id captured");
    let lane_id = harness.probe.lane_id().expect("lane id captured");
    tokio::time::sleep(Duration::from_millis(20)).await;
    harness.coordinator.start_reaper();
    tokio::time::timeout(Duration::from_secs(30), async {
        while harness.coordinator.session_state(instance_id)
            != Some(handshake_core::swarm_orchestration::ModelSessionState::Cancelling)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the reaper ends the expired session");

    // A retry skips a session that the reaper's cleanup still owns, so wait for its own verdict.
    let unauthorized = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Err(error) = harness.coordinator.retry_pending_session_cleanups().await {
                break error.to_string();
            }
            assert_eq!(harness.coordinator.live_session_count(), 1);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a retry without any operation reports its refusal");
    harness.coordinator.stop_reaper();
    let read_only = read
        .run(async {
            Ok(harness
                .coordinator
                .cancel_session(instance_id, "read-only-cancel")
                .await)
        })
        .await
        .expect("authenticate Workspace Read")
        .expect_err("a Read operation cannot finish the session")
        .to_string();
    let other_session = other_create
        .run(async {
            Ok(harness
                .coordinator
                .cancel_session(instance_id, "other-login-cancel")
                .await)
        })
        .await
        .expect("authenticate the second login")
        .expect_err("another login cannot finish the session")
        .to_string();
    for refusal in [&unauthorized, &read_only, &other_session] {
        assert!(
            refusal.contains("Dexterity terminal lane state record failed"),
            "{refusal}"
        );
        assert!(!refusal.contains(&identity.session_token));
        assert!(!refusal.contains(&other_login.token));
    }
    assert_eq!(harness.coordinator.live_session_count(), 1);
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Ready
    );
    let pending = cleanup_receipt(&store, instance_id).await;
    assert_ne!(pending.status, "completed");
    assert_eq!(pending.reason, "lease_expired_reclaim");
    assert_stop_written(&process_store, &process_scope, &pending).await;

    create
        .run(async {
            Ok(harness
                .coordinator
                .cancel_session(instance_id, "operator-late-cancel")
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("the session's own login finishes it");
    assert_eq!(harness.coordinator.live_session_count(), 0);
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Cancelled
    );
    let finished = cleanup_receipt(&store, instance_id).await;
    assert_eq!(finished.status, "completed");
    assert_eq!(finished.terminal_state, "Cancelled");
    assert_eq!(finished.reason, "lease_expired_reclaim");
    assert_eq!(finished.terminal_event_id, pending.terminal_event_id);

    let request = harness
        .service
        .build_spawn_request(&selection(
            OperatorChatLaneKind::Cli,
            "gpt-5-codex",
            "owner-update-first",
        ))
        .expect("build the second launch request");
    let instance_id = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness.coordinator.spawn_session(request).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("spawn the second session");
    let run_id = harness.probe.run_id().expect("second run id captured");
    let lane_id = harness.probe.lane_id().expect("second lane id captured");
    let update_first = fixture
        .operation(
            ResourceKind::Workspace,
            &identity.workspace_id,
            ResourceAction::Update,
            "fs.write",
        )
        .await
        .expect("authorize canonical workspace Update")
        .run(async {
            Ok(harness
                .coordinator
                .cancel_session(instance_id, "update-first-cancel")
                .await)
        })
        .await
        .expect("authenticate Workspace Update")
        .expect_err("an Update without a configured registry cannot close the lane")
        .to_string();
    assert!(
        update_first.contains("Dexterity terminal lane state record failed"),
        "{update_first}"
    );
    assert_eq!(harness.coordinator.live_session_count(), 1);
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Ready
    );
    create
        .run(async {
            Ok(harness
                .coordinator
                .cancel_session(instance_id, "create-after-update")
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("a later Create of the same login finishes it");
    assert_eq!(harness.coordinator.live_session_count(), 0);
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Cancelled
    );
    let finished = cleanup_receipt(&store, instance_id).await;
    assert_eq!(finished.status, "completed");
    assert_eq!(finished.reason, "update-first-cancel");
    assert_stop_written(&process_store, &process_scope, &finished).await;
    flush_durable(&mut harness, "reaped session process lifecycle").await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(other_create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// Starts a CLI session that has no turn yet, in the folder of its `owner`: a command-line program keeps its folder
/// to itself. Gives its instance, run and lane.
async fn spawn_idle(
    fixture: &AuthenticatedModelLaneFixture,
    create: &AuthenticatedModelLaneTestOperation,
    harness: &DurableServiceHarness,
    owner: &str,
) -> (ModelInstanceId, String, String) {
    let folder = std::env::temp_dir().join(format!("{owner}-{}", std::process::id()));
    std::fs::create_dir_all(folder.join(".git")).expect("create the folder of the session");
    let mut choice = selection(OperatorChatLaneKind::Cli, "gpt-5-codex", owner);
    choice.working_dir = folder.display().to_string();
    choice.worktree_id = Some(format!("wt-{owner}"));
    let request = harness
        .service
        .build_spawn_request(&choice)
        .expect("build the launch request");
    let contract = request
        .dexterity_launch
        .as_ref()
        .expect("a launch has a Dexterity contract");
    let (run_id, lane_id) = (contract.run_id.clone(), contract.lane_id.clone());
    let instance_id = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness.coordinator.spawn_session(request).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("spawn the session");
    (instance_id, run_id, lane_id)
}

/// Cancels a session under `operation`, with the configured capability registry as in production.
async fn cancel_under(
    fixture: &AuthenticatedModelLaneFixture,
    operation: &AuthenticatedModelLaneTestOperation,
    coordinator: &SwarmCoordinator,
    instance_id: ModelInstanceId,
    reason: &str,
) -> Result<(), SwarmError> {
    operation
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(coordinator.cancel_session(instance_id, reason).await)
        })
        .await
        .expect("authenticate the cancelling operation")
}

/// An Update, as routing recovery and cancel hold, ends sessions with the Create of its own login: two
/// at the same time, a cloud session, and through a retry that has no caller. Another login's Update
/// cannot do it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_update_ends_sessions_with_its_logins_own_create() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("update-ending").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let identity = &fixture.identity;
    let update = fixture
        .operation(
            ResourceKind::Workspace,
            &identity.workspace_id,
            ResourceAction::Update,
            "fs.write",
        )
        .await
        .expect("authorize canonical workspace Update");
    let mut harness = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let coordinator = harness.coordinator.clone();

    let (first, first_run, first_lane) =
        spawn_idle(&fixture, &create, &harness, "owner-update-one").await;
    let (second, second_run, second_lane) =
        spawn_idle(&fixture, &create, &harness, "owner-update-two").await;
    let cloud = spawn_cloud(
        &fixture,
        &create,
        &harness,
        &store,
        "owner-update-cloud",
        Utc::now() + chrono::Duration::hours(1),
    )
    .await;
    let (first_end, second_end) = update
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(tokio::join!(
                coordinator.complete_session(first),
                coordinator.complete_session(second),
            ))
        })
        .await
        .expect("authenticate Workspace Update");
    first_end.expect("the first of two simultaneous endings succeeds");
    second_end.expect("the second of two simultaneous endings succeeds");
    update
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(coordinator.complete_session(cloud.instance_id).await)
        })
        .await
        .expect("authenticate Workspace Update")
        .expect("a cloud session ends under an Update as well");
    assert_eq!(coordinator.live_session_count(), 0);
    for (run_id, lane_id) in [
        (&first_run, &first_lane),
        (&second_run, &second_lane),
        (&cloud.run_id, &cloud.lane_id),
    ] {
        assert_eq!(
            lane_status(&read, &store, run_id, lane_id).await,
            ModelLaneStatus::Completed
        );
    }

    // The Create stays with the cleanup, so a retry without any caller can finish it.
    let (retried, run_id, lane_id) =
        spawn_idle(&fixture, &create, &harness, "owner-update-retry").await;
    store.test_terminal_commit_control().fail_next();
    cancel_under(&fixture, &update, &coordinator, retried, "update-cancel")
        .await
        .expect_err("the injected refusal is reported");
    assert_eq!(coordinator.live_session_count(), 1);
    coordinator
        .retry_pending_session_cleanups()
        .await
        .expect("the retry finishes the session");
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Cancelled
    );
    let receipt = cleanup_receipt(&store, retried).await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.reason, "update-cancel");

    let other_login = storage
        .issue_authenticated_session(
            &identity.account_id,
            &identity.principal_id,
            &identity.access_space_id,
            Some(&identity.channel_binding_hash),
            Duration::from_secs(3600),
        )
        .await
        .expect("second login of the same user");
    let mut other_exact = identity.exact.clone();
    other_exact.authenticated_session_id = AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&other_login.session_id).expect("second session id"),
    );
    let other_update = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        AuthorizationRequest {
            session_token: other_login.token.clone(),
            channel_binding_hash: Some(identity.channel_binding_hash.clone()),
            capability_id: "fs.write".to_owned(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: identity.workspace_id.clone(),
            action: ResourceAction::Update,
        },
        other_exact,
    )
    .await
    .expect("the second login may update the same workspace");
    let (owned, run_id, lane_id) =
        spawn_idle(&fixture, &create, &harness, "owner-update-other").await;
    let refused = cancel_under(&fixture, &other_update, &coordinator, owned, "other-login")
        .await
        .expect_err("another login cannot finish the session")
        .to_string();
    assert!(
        refused.contains("Dexterity terminal lane state record failed"),
        "{refused}"
    );
    assert!(!refused.contains(&identity.session_token));
    assert!(!refused.contains(&other_login.token));
    assert_eq!(coordinator.live_session_count(), 1);
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Ready
    );
    cancel_under(&fixture, &update, &coordinator, owned, "own-login")
        .await
        .expect("the session's own login finishes it");
    assert_eq!(coordinator.live_session_count(), 0);

    flush_durable(&mut harness, "update-ended process lifecycles").await;
    drop(coordinator);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(update);
    drop(other_update);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The refusal of an ending that has no Create of the session's launch says what is needed.
const LAUNCH_CREATE_HINT: &str =
    "only a cancel under the workspace Create of this session's launch";

/// The Create grant that an authorization of the fixture's login finds now.
async fn found_create_grant(
    fixture: &AuthenticatedModelLaneFixture,
    storage: &SurrealStorage,
) -> Result<String, ResourceAuthorityError> {
    let identity = &fixture.identity;
    storage
        .authorize_protected_resource(AuthorizationRequest {
            session_token: identity.session_token.clone(),
            channel_binding_hash: Some(identity.channel_binding_hash.clone()),
            capability_id: "fs.write".to_owned(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: identity.workspace_id.clone(),
            action: ResourceAction::Create,
        })
        .await
        .map(|decision| decision.grant_id)
}

/// Runs `work` under the login's other Create: `hidden` cannot be found while the operation is
/// authorized, and is live again before `work` starts.
async fn under_other_create<T>(
    fixture: &AuthenticatedModelLaneFixture,
    storage: &SurrealStorage,
    create: &AuthenticatedModelLaneTestOperation,
    hidden: &str,
    work: impl std::future::Future<Output = T>,
) -> T {
    storage
        .test_set_grant_expiry(hidden, Some(Utc::now() - chrono::Duration::hours(1)))
        .await
        .expect("hide one Create");
    create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            // In a task of its own, so it runs outside the operation's scope.
            let (storage, hidden) = (storage.clone(), hidden.to_owned());
            tokio::spawn(async move { storage.test_set_grant_expiry(&hidden, None).await })
                .await
                .expect("the restore joins")
                .expect("show the Create again");
            Ok(work.await)
        })
        .await
        .expect("authenticate the other Create")
}

/// One login with two live Creates. Only the one of its launch ends a session: the other is refused
/// and not retained, and an Update obtains the right one for each session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_only_the_launch_create_ends_a_session() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("two-creates").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let update = fixture
        .operation(
            ResourceKind::Workspace,
            &fixture.identity.workspace_id,
            ResourceAction::Update,
            "fs.write",
        )
        .await
        .expect("authorize canonical workspace Update");
    // One launch is held during its lane save, so a slow disk must not use up the wait for it.
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(60)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let coordinator = harness.coordinator.clone();
    let launch_grant = found_create_grant(&fixture, &storage)
        .await
        .expect("the creator holds a Create");
    let (session, run_id, lane_id) =
        spawn_idle(&fixture, &create, &harness, "owner-launch-create").await;
    let (by_first, first_run, first_lane) =
        spawn_idle(&fixture, &create, &harness, "owner-first-create").await;

    // While a lane is still being saved its launch grant is not known, so any Create is retained.
    let (arrived, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    coordinator.set_lane_save_fault_for_test(LaneSaveFaultForTest::Pause {
        arrived: arrived.clone(),
        release: release.clone(),
    });
    let launch_task = spawn_launch(&fixture, &create, &harness.service, "owner-save-other");
    tokio::time::timeout(Duration::from_secs(30), arrived.notified())
        .await
        .expect("launch reaches the lane save");
    let saving = harness.probe.instance_id().expect("loading instance id");
    fixture
        .grant_workspace(ResourceAction::Create, "fs.write")
        .await
        .expect("grant a second Create");
    let cancelling = under_other_create(&fixture, &storage, &create, &launch_grant, async {
        tokio::join!(
            coordinator.cancel_session(saving, "other-create-during-save"),
            async {
                wait_for!(
                    "the cancel claims the loading session",
                    coordinator.session_state(saving)
                        == Some(handshake_core::swarm_orchestration::ModelSessionState::Cancelling)
                );
                release.notify_one();
            }
        )
        .0
    })
    .await;
    launch_task
        .await
        .expect("launch task joins")
        .expect_err("a cancelled launch cannot succeed");
    // Once the lane is saved, the launch itself can supply its Create. When it came after the refusal
    // of the other one, a cancel under that Create does it. The other one never blocks it.
    if coordinator.live_session_count() > 2 {
        let refused = cancelling
            .expect_err("the other Create did not end the session")
            .to_string();
        assert!(refused.contains(LAUNCH_CREATE_HINT), "{refused}");
        under_other_create(
            &fixture,
            &storage,
            &create,
            &other_create_grant(&fixture, &storage, &launch_grant).await,
            coordinator.cancel_session(saving, "launch-create-after-save"),
        )
        .await
        .expect("the Create of the launch ends the session");
    }
    assert_eq!(coordinator.live_session_count(), 2);
    let receipt = cleanup_receipt(&store, saving).await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.reason, "other-create-during-save");
    let saved_run = harness.probe.run_id().expect("saved run id captured");
    let saved_lane = harness.probe.lane_id().expect("saved lane id captured");
    assert_eq!(
        lane_status(&read, &store, &saved_run, &saved_lane).await,
        ModelLaneStatus::Cancelled
    );

    // The wrong Create first. It is refused, and a retry shows that it was not retained.
    let other_grant = other_create_grant(&fixture, &storage, &launch_grant).await;
    let refused = under_other_create(
        &fixture,
        &storage,
        &create,
        &launch_grant,
        coordinator.cancel_session(session, "other-create"),
    )
    .await
    .expect_err("another Create of the same login cannot end the session")
    .to_string();
    let retried = coordinator
        .retry_pending_session_cleanups()
        .await
        .expect_err("the retry has no Create of the launch")
        .to_string();
    let pending = cleanup_receipt(&store, session).await;
    let stored = pending.last_error.clone().unwrap_or_default();
    for refusal in [&refused, &retried, &stored] {
        assert!(
            refusal.contains("Dexterity terminal lane state record failed")
                && refusal.contains(LAUNCH_CREATE_HINT),
            "{refusal}"
        );
        assert!(!refusal.contains(&fixture.identity.session_token));
        assert!(!refusal.contains(&launch_grant) && !refusal.contains(&other_grant));
    }
    assert_ne!(pending.status, "completed");
    assert_eq!(coordinator.live_session_count(), 2);
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Ready
    );
    under_other_create(
        &fixture,
        &storage,
        &create,
        &other_grant,
        coordinator.cancel_session(session, "launch-create"),
    )
    .await
    .expect("the Create of the launch ends the session");
    assert_eq!(coordinator.live_session_count(), 1);
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Cancelled
    );
    let receipt = cleanup_receipt(&store, session).await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.reason, "other-create");
    assert_stop_written(&process_store, &process_scope, &receipt).await;

    // Whichever Create the lookup finds, it is the wrong one for one of these two sessions.
    let (by_second, second_run, second_lane) = {
        let request = harness
            .service
            .build_spawn_request(&selection(
                OperatorChatLaneKind::Cli,
                "gpt-5-codex",
                "owner-second-create",
            ))
            .expect("build the launch request");
        let contract = request
            .dexterity_launch
            .as_ref()
            .expect("a launch has a Dexterity contract");
        let (run_id, lane_id) = (contract.run_id.clone(), contract.lane_id.clone());
        let instance_id = under_other_create(
            &fixture,
            &storage,
            &create,
            &launch_grant,
            coordinator.spawn_session(request),
        )
        .await
        .expect("spawn under the second Create");
        (instance_id, run_id, lane_id)
    };
    for (instance_id, run_id, lane_id) in [
        (by_first, &first_run, &first_lane),
        (by_second, &second_run, &second_lane),
    ] {
        cancel_under(&fixture, &update, &coordinator, instance_id, "update-two")
            .await
            .expect("the Update obtains the Create of the launch");
        assert_eq!(
            lane_status(&read, &store, run_id, lane_id).await,
            ModelLaneStatus::Cancelled
        );
    }
    assert_eq!(coordinator.live_session_count(), 0);

    flush_durable(&mut harness, "two-create process lifecycles").await;
    drop(coordinator);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(update);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The login's Create grant besides `known`.
async fn other_create_grant(
    fixture: &AuthenticatedModelLaneFixture,
    storage: &SurrealStorage,
    known: &str,
) -> String {
    storage
        .test_set_grant_expiry(known, Some(Utc::now() - chrono::Duration::hours(1)))
        .await
        .expect("hide the known Create");
    let other = found_create_grant(fixture, storage)
        .await
        .expect("the login holds a second Create");
    storage
        .test_set_grant_expiry(known, None)
        .await
        .expect("show the known Create again");
    assert_ne!(other, known);
    other
}

/// An Update whose login holds no Create stops the process but cannot close the lane. A Create granted
/// later cannot close it either, because the lane stays bound to the Create of its launch. A Create that
/// a pending cleanup retains does not delay its own revocation, and the retry is refused afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_update_ending_respects_the_create_grant() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("update-grants").await;
    let store = fixture.store();
    let identity = &fixture.identity;
    let create_grant = || found_create_grant(&fixture, &storage);
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let mut harness = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let coordinator = harness.coordinator.clone();
    let (without, without_run, without_lane) =
        spawn_idle(&fixture, &create, &harness, "owner-no-create").await;
    let (revoked, revoked_run, revoked_lane) =
        spawn_idle(&fixture, &create, &harness, "owner-revoked-create").await;

    // The ending under the Update obtains the Create of the launch and keeps it after the injected
    // refusal. It is the only pending cleanup until its retry was refused.
    let update = fixture
        .operation(
            ResourceKind::Workspace,
            &identity.workspace_id,
            ResourceAction::Update,
            "fs.write",
        )
        .await
        .expect("authorize canonical workspace Update");
    store.test_terminal_commit_control().fail_next();
    cancel_under(&fixture, &update, &coordinator, revoked, "update-retained")
        .await
        .expect_err("the injected refusal is reported");

    // The workspace creator's one grant covers every action, so split it before it is withdrawn.
    let creator_grant = create_grant().await.expect("the creator holds a Create");
    fixture
        .grant_workspace(ResourceAction::Read, "fs.read")
        .await
        .expect("grant a Read of its own");
    fixture
        .grant_workspace(ResourceAction::Update, "fs.write")
        .await
        .expect("grant an Update of its own");
    tokio::time::timeout(Duration::from_secs(5), storage.revoke_grant(&creator_grant))
        .await
        .expect("a pending cleanup does not hold a revocation up")
        .expect("withdraw the creator's grant");
    create_grant()
        .await
        .expect_err("the login holds no Create any more");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize the remaining Read");
    let refused = coordinator
        .retry_pending_session_cleanups()
        .await
        .expect_err("a withdrawn Create is refused")
        .to_string();
    // Without a retained Create the refusal would ask for one.
    assert!(
        refused.contains("Dexterity terminal lane state record failed")
            && !refused.contains(LAUNCH_CREATE_HINT),
        "{refused}"
    );
    assert_eq!(coordinator.live_session_count(), 2);
    assert_eq!(
        lane_status(&read, &store, &revoked_run, &revoked_lane).await,
        ModelLaneStatus::Ready
    );
    let pending = cleanup_receipt(&store, revoked).await;
    assert_ne!(pending.status, "completed");
    assert_stop_written(&process_store, &process_scope, &pending).await;

    let refused = cancel_under(&fixture, &update, &coordinator, without, "update-only")
        .await
        .expect_err("an Update without a Create cannot close the lane")
        .to_string();
    assert!(
        refused.contains("Dexterity terminal lane state record failed")
            && refused.contains(LAUNCH_CREATE_HINT),
        "{refused}"
    );
    assert!(!refused.contains(&identity.session_token));
    assert_eq!(coordinator.live_session_count(), 2);
    assert_eq!(
        lane_status(&read, &store, &without_run, &without_lane).await,
        ModelLaneStatus::Ready
    );
    let pending = cleanup_receipt(&store, without).await;
    assert_ne!(pending.status, "completed");
    assert_stop_written(&process_store, &process_scope, &pending).await;

    fixture
        .grant_workspace(ResourceAction::Create, "fs.write")
        .await
        .expect("grant a Create again");
    let later_create = fixture
        .workspace_create()
        .await
        .expect("authorize the new Create");
    let new_grant = create_grant()
        .await
        .expect("the login holds a Create again");
    assert_ne!(new_grant, creator_grant);
    let refused = cancel_under(&fixture, &later_create, &coordinator, without, "later")
        .await
        .expect_err("only the Create of the launch can end the lane")
        .to_string();
    assert!(
        refused.contains("Dexterity terminal lane state record failed")
            && refused.contains(LAUNCH_CREATE_HINT),
        "{refused}"
    );
    assert!(!refused.contains(&identity.session_token));
    assert_eq!(coordinator.live_session_count(), 2);
    assert_eq!(
        coordinator.session_state(without),
        Some(handshake_core::swarm_orchestration::ModelSessionState::Cancelling)
    );
    assert_eq!(
        lane_status(&read, &store, &without_run, &without_lane).await,
        ModelLaneStatus::Ready
    );
    let pending = cleanup_receipt(&store, without).await;
    assert_ne!(pending.status, "completed");
    assert_eq!(pending.reason, "update-only");
    assert!(
        pending
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("Dexterity terminal lane state record failed")),
        "{pending:?}"
    );

    flush_durable(&mut harness, "update-grant process lifecycles").await;
    drop(coordinator);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(later_create);
    drop(read);
    drop(update);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A session that cannot be stopped holds up its own routing execution, and a launch that would reuse
/// its instance, but no other execution.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_stuck_session_blocks_only_its_own_routing() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("stuck-routing").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(5)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let coordinator = harness.coordinator.clone();
    let (stuck, _, _) = spawn_idle(&fixture, &create, &harness, "owner-stuck").await;
    let own = "routing-execution://mt012/stuck";
    let other = "routing-execution://mt012/other";
    coordinator.set_session_routing_execution_for_test(stuck, own);
    let teardown_blocked = harness.probe.teardown_blocked.clone();
    teardown_blocked.store(true, Ordering::SeqCst);
    cancel_under(&fixture, &create, &coordinator, stuck, "stuck")
        .await
        .expect_err("the session cannot be stopped");
    assert_eq!(coordinator.live_session_count(), 1);

    // Neither execution exists, so going past the cleanups ends at the recovery scan.
    let recover = |execution_id: &'static str, launches: Vec<ModelLaneRoutingStageLaunch>| {
        let (create, coordinator) = (&create, &coordinator);
        let capabilities = fixture.capabilities.clone();
        async move {
            create
                .run_with_configured_registry(capabilities, async {
                    Ok(coordinator
                        .recover_routing_execution(execution_id, launches)
                        .await)
                })
                .await
                .expect("authenticate Workspace Create")
                .expect_err("the execution does not exist")
                .to_string()
        }
    };
    let held_up = "session cleanup retry batch left failures";
    let went_on = "routing recovery scan failed";
    let error = recover(own, vec![]).await;
    assert!(error.contains(held_up), "{error}");
    let mut request = harness
        .service
        .build_spawn_request(&selection(
            OperatorChatLaneKind::Cli,
            "gpt-5-codex",
            "owner-reuse",
        ))
        .expect("build the launch request");
    request.instance_id = stuck;
    let reuse = ModelLaneRoutingStageLaunch {
        stage_id: "stage".to_owned(),
        request: Some(request),
        generate_request: None,
        authority_lane_id: None,
        expected_run_id: String::new(),
        expected_lane_id: String::new(),
        expected_model_id: String::new(),
        expected_provider: None,
    };
    let error = recover(other, vec![reuse]).await;
    assert!(error.contains(held_up), "{error}");
    let error = recover(other, vec![]).await;
    assert!(error.contains(went_on), "{error}");
    assert_eq!(coordinator.live_session_count(), 1);

    // The attempt that the other execution left behind may still be running, so ask until it is over.
    teardown_blocked.store(false, Ordering::SeqCst);
    wait_for!("the session ends once it can be stopped", {
        let error = recover(own, vec![]).await;
        error.contains(went_on) && coordinator.live_session_count() == 0
    });

    flush_durable(&mut harness, "stuck process lifecycle").await;
    drop(coordinator);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A transient fault in the terminal lane commit must heal through the coordinator's own retry, which
/// runs in a detached task and therefore needs the first claimant's retained operation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_terminal_commit_failure_retry_releases_session() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("terminal-failure").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let mut failing = build_service_durable(
        store.clone(),
        process_scope,
        RuntimeMode::FailAfterPrefix,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    store.test_terminal_commit_control().fail_next();
    let failed = launch_authenticated(
        &fixture,
        &create,
        &failing.service,
        &selection(OperatorChatLaneKind::Cli, "gpt-5-codex", "owner-failure"),
    )
    .await
    .expect_err("stream failure must fail the launch");
    assert!(
        failed.to_string().contains("stream failed")
            || failed.to_string().contains("terminal commit failure")
    );
    // The injected fault is one-shot, so the coordinator's own retry of the retained cleanup intent
    // must finish the session and free its slot (user_manual/seed.rs, "Failure and recovery").
    assert_eq!(failing.coordinator.live_session_count(), 0);
    let failed_run_id = failing.probe.run_id().expect("failed run id captured");
    let failed_lane_id = failing.probe.lane_id().expect("failed lane id captured");
    let failed_replay = read
        .run(store.replay_run(&failed_run_id))
        .await
        .expect("failed run remains replayable");
    assert_eq!(failed_replay.messages.len(), 2);
    let failed_lane = failed_replay
        .lanes
        .iter()
        .find(|lane| lane.lane_id == failed_lane_id)
        .expect("failed lane is replayed");
    assert_eq!(failed_lane.status, ModelLaneStatus::Failed);
    let receipt = cleanup_receipt(
        &store,
        failing.probe.instance_id().expect("failed instance id"),
    )
    .await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.terminal_state, "Failed");
    // The first terminal intent wins (coordinator.rs claim_cleanup), and a provider stream error is
    // Failed (finish_failure). The same status is accepted again without a second terminal commit.
    let repeated = create
        .run(store.record_lane_terminal_status(
            &failed_lane_id,
            ModelLaneStatus::Failed,
            "retry after injected fail-once",
        ))
        .await
        .expect("the terminal commit stays idempotently retryable");
    assert_eq!(
        repeated.event_ledger_event_id, failed_lane.event_ledger_event_id,
        "exactly one terminal commit"
    );
    flush_durable(&mut failing, "failed-launch process lifecycle").await;
    drop(failing);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The retained operation is not standing authority: when the login is revoked before a retry, the
/// live database check refuses it, nothing terminal is written and the cleanup stays pending with its
/// reason. The lifecycle registry entry stays active throughout, so only the database refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_terminal_retry_after_login_revocation_is_refused() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("terminal-revoked").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let session_id = fixture.identity.session_id.clone();
    let session_expiry = storage
        .test_session_expiry(&session_id)
        .await
        .expect("stored session expiry");
    // The commit is held on purpose, so a slow disk must not use up its bounded wait.
    let mut failing = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(60)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::FailAfterPrefix,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    // The first terminal commit fails; the coordinator's automatic retry then stops just before its
    // own commit, which holds the session pending while the login is revoked.
    let terminal_control = store.test_terminal_commit_control();
    terminal_control.fail_next();
    terminal_control.pause_next();
    let launch_task = spawn_launch(&fixture, &create, &failing.service, "owner-revoked-retry");
    tokio::time::timeout(
        Duration::from_secs(30),
        terminal_control.wait_until_paused(),
    )
    .await
    .expect("automatic retry reaches the terminal commit");
    storage
        .test_set_session_liveness(&session_id, &session_expiry, true)
        .await
        .expect("revoke the login");
    terminal_control.release_paused();
    launch_task
        .await
        .expect("failed launch task joins")
        .expect_err("a launch whose cleanup is refused cannot succeed");
    assert!(store.access().require_lifecycle_active().is_ok());

    // An explicit retry, started after the revocation, is refused as well. The retry skips a session
    // that another cleanup owner still holds, so wait for its own verdict.
    let refused = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Err(error) = failing.coordinator.retry_pending_session_cleanups().await {
                break error.to_string();
            }
            assert_eq!(failing.coordinator.live_session_count(), 1);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retry reports its refusal");
    assert!(
        refused.contains("Dexterity terminal lane state record failed"),
        "{refused}"
    );
    assert!(!refused.contains(&fixture.identity.session_token));
    let instance_id = failing.probe.instance_id().expect("failed instance id");
    assert_eq!(failing.coordinator.live_session_count(), 1);
    assert_eq!(
        failing.coordinator.session_state(instance_id),
        Some(handshake_core::swarm_orchestration::ModelSessionState::Cancelling)
    );
    let pending = cleanup_receipt(&store, instance_id).await;
    assert_ne!(pending.status, "completed");
    assert_eq!(pending.terminal_state, "Failed");
    // Only the terminal lane status is missing: the process has its STOP, and the slot stays held.
    assert_stop_written(&process_store, &process_scope, &pending).await;
    assert!(
        pending
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains("Dexterity terminal lane state record failed")),
        "{pending:?}"
    );

    // Reading the lane needs a live login again. No terminal status was written while it was revoked.
    storage
        .test_set_session_liveness(&session_id, &session_expiry, false)
        .await
        .expect("restore the login");
    let run_id = failing.probe.run_id().expect("failed run id captured");
    let lane_id = failing.probe.lane_id().expect("failed lane id captured");
    let lane_status = |replay: &ModelLaneReplay| {
        replay
            .lanes
            .iter()
            .find(|lane| lane.lane_id == lane_id)
            .expect("lane is replayed")
            .status
            .clone()
    };
    let before = read
        .run(store.replay_run(&run_id))
        .await
        .expect("replay the pending run");
    assert_eq!(lane_status(&before), ModelLaneStatus::Ready);
    // This task holds no authority of its own: the retained operation alone finishes the original
    // intent once the database accepts its login again.
    failing
        .coordinator
        .retry_pending_session_cleanups()
        .await
        .expect("retry succeeds once the login is live again");
    assert_eq!(failing.coordinator.live_session_count(), 0);
    let after = read
        .run(store.replay_run(&run_id))
        .await
        .expect("replay the finished run");
    assert_eq!(lane_status(&after), ModelLaneStatus::Failed);
    assert_eq!(
        cleanup_receipt(&store, instance_id).await.status,
        "completed"
    );
    flush_durable(&mut failing, "revoked-retry process lifecycle").await;
    drop(failing);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A login revoked in the database while an authorized operation is already running: replay, selection
/// audit and launch are refused by the database although the in-memory lifecycle entry stays active.
/// Revoking before the operation starts would only prove that the fixture's own wrapper refuses.
#[tokio::test]
async fn operator_chat_surreal_revoked_login_denies_replay_audit_and_launch() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("revoked-login").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let session_id = fixture.identity.session_id.clone();
    let session_expiry = storage
        .test_session_expiry(&session_id)
        .await
        .expect("stored session expiry");
    let set_revoked = |revoked: bool| {
        let (storage, session_id, session_expiry) =
            (storage.clone(), session_id.clone(), session_expiry.clone());
        async move {
            storage
                .test_set_session_liveness(&session_id, &session_expiry, revoked)
                .await
                .expect("store the login liveness");
        }
    };
    let mut harness = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let launched = launch_authenticated(
        &fixture,
        &create,
        &harness.service,
        &selection(OperatorChatLaneKind::Cli, "gpt-5-codex", "owner-login-seed"),
    )
    .await
    .expect("seed operator-chat run");
    let seeded = read
        .run(store.replay_run(&launched.run_id))
        .await
        .expect("seed run is readable while the login is live");
    let authority_before = launch_authority_counts(&storage).await;

    let replay = read
        .run(async {
            set_revoked(true).await;
            Ok(store.replay_run(&launched.run_id).await)
        })
        .await
        .expect("the operation was authorized before the revocation")
        .expect_err("a revoked login must not replay");
    assert!(is_refused_signin(&replay), "{replay}");
    assert!(store.access().require_lifecycle_active().is_ok());
    set_revoked(false).await;

    let audit = create
        .run(async {
            set_revoked(true).await;
            Ok(store
                .record_selection_audit_atomic(selection_audit_for_run(
                    &seeded.run,
                    "gpt-5-codex",
                    "revoked-login",
                ))
                .await)
        })
        .await
        .expect("the operation was authorized before the revocation")
        .expect_err("a revoked login must not record a selection audit");
    assert!(is_refused_signin(&audit), "{audit}");
    set_revoked(false).await;

    let denied_launch = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            set_revoked(true).await;
            Ok(harness
                .service
                .launch(&selection(
                    OperatorChatLaneKind::Cli,
                    "gpt-5-codex",
                    "owner-login-revoked",
                ))
                .await)
        })
        .await
        .expect("the operation was authorized before the revocation")
        .expect_err("a revoked login must not launch");
    // The launch reports its refused lane save as text only.
    let launch_refusal = denied_launch.to_string();
    assert!(
        launch_refusal.contains("Dexterity launch record failed")
            && launch_refusal.contains("No record was returned"),
        "{launch_refusal}"
    );
    assert!(store.access().require_lifecycle_active().is_ok());
    for detail in [replay.to_string(), audit.to_string(), launch_refusal] {
        assert!(!detail.contains(&fixture.identity.session_token));
    }
    // The factory runs before the lane is persisted, so the refusal is proven by the durable state.
    assert_eq!(launch_authority_counts(&storage).await, authority_before);
    // Its lane was never saved, so there is no terminal status to refuse: the process has its STOP
    // and the slot is free while the login is still revoked.
    assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), 2);
    assert_eq!(harness.coordinator.live_session_count(), 0);
    let receipt = cleanup_receipt(
        &store,
        harness.probe.instance_id().expect("refused instance id"),
    )
    .await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.lane_id, None);
    assert_stop_written(&process_store, &process_scope, &receipt).await;
    set_revoked(false).await;
    assert_eq!(
        read.run(store.replay_run(&launched.run_id))
            .await
            .expect("the seed run is unchanged")
            .messages,
        seeded.messages
    );
    flush_durable(&mut harness, "revoked-login process lifecycle").await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_cancellation_failure_retry_and_cleanup_recovery() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("terminal").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");

    let terminal_control = store.test_terminal_commit_control();
    // The commit is held on purpose, so a slow disk must not use up its bounded wait.
    let mut cancelling = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(60)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::WaitForCancellation,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let cancel_selection = selection(
        OperatorChatLaneKind::Cli,
        "gpt-5-codex",
        "owner-cancellation",
    );
    // Authority is task-local, so each spawned task enters its own authenticated operation.
    let launch_task = {
        let service = cancelling.service.clone();
        let create = create.clone();
        let capabilities = fixture.capabilities.clone();
        tokio::spawn(async move {
            create
                .run_with_configured_registry(capabilities, async {
                    Ok(service.launch(&cancel_selection).await)
                })
                .await
                .expect("authenticate Workspace Create")
        })
    };
    let instance_id = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(instance_id) = cancelling.probe.instance_id() {
                break instance_id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("launch reaches coordinator before cancellation");
    // The factory runs before the lane is persisted. Cancelling in that window only cancels the
    // pending spawn and never reaches a terminal lane commit, so wait for the running generation.
    tokio::time::timeout(Duration::from_secs(30), async {
        while cancelling.coordinator.session_state(instance_id)
            != Some(handshake_core::swarm_orchestration::ModelSessionState::Generating)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("launch generates before cancellation");
    let receipts_before_pause = store
        .test_cleanup_receipts_bounded(64)
        .await
        .expect("bounded cleanup receipt baseline");
    terminal_control.pause_next();
    let cancel_task = {
        let coordinator = cancelling.coordinator.clone();
        let create = create.clone();
        let capabilities = fixture.capabilities.clone();
        tokio::spawn(async move {
            create
                .run_with_configured_registry(capabilities, async {
                    Ok(coordinator
                        .cancel_session(instance_id, "operator-requested-cancellation")
                        .await)
                })
                .await
                .expect("authenticate Workspace Create")
        })
    };
    tokio::time::timeout(Duration::from_secs(30), terminal_control.wait_until_paused())
        .await
        .expect("terminal commit reaches deterministic pause");
    // The durable `cleanup_pending` intent is written before the terminal lane commit
    // (coordinator.rs terminate_claimed), so the pause sees exactly that one new receipt, not yet
    // advanced, and every earlier receipt unchanged.
    let receipts_at_pause = store
        .test_cleanup_receipts_bounded(64)
        .await
        .expect("cleanup receipts at the terminal commit pause");
    assert!(receipts_before_pause
        .iter()
        .all(|receipt| receipts_at_pause.contains(receipt)));
    let pending = receipts_at_pause
        .iter()
        .filter(|receipt| !receipts_before_pause.contains(receipt))
        .collect::<Vec<_>>();
    assert_eq!(receipts_at_pause.len(), receipts_before_pause.len() + 1);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].instance_id, instance_id.to_string());
    assert_eq!(pending[0].lane_id, cancelling.probe.lane_id());
    assert_eq!(pending[0].status, "cleanup_pending");
    assert_eq!(pending[0].terminal_state, "Cancelled");
    assert_eq!(pending[0].reason, "operator-requested-cancellation");
    assert_eq!(pending[0].last_error, None);
    terminal_control.release_paused();
    cancel_task
        .await
        .expect("paused cancellation task joins")
        .expect("coordinator commits cancellation after release");
    let cancel_error = launch_task
        .await
        .expect("cancelled launch task joins")
        .expect_err("cancelled launch cannot report success");
    assert!(
        cancel_error.to_string().contains("cancelled")
            || cancel_error.to_string().contains("terminal")
    );
    assert_eq!(cancelling.coordinator.live_session_count(), 0);
    let cancelled_run_id = cancelling
        .probe
        .run_id()
        .expect("cancelled run id captured");
    let cancelled_lane_id = cancelling
        .probe
        .lane_id()
        .expect("cancelled lane id captured");
    let cancelled_replay = read
        .run(store.replay_run(&cancelled_run_id))
        .await
        .expect("cancelled run remains replayable");
    assert!(
        cancelled_replay
            .lanes
            .iter()
            .any(|lane| lane.lane_id == cancelled_lane_id
                && lane.status == ModelLaneStatus::Cancelled)
    );
    let cancelled_lane = cancelled_replay
        .lanes
        .iter()
        .find(|lane| lane.lane_id == cancelled_lane_id)
        .expect("the cancelled lane");
    assert_eq!(
        cancelled_lane.reason_ref,
        Some(format!("terminal-reason://dexterity/{cancelled_lane_id}/cancelled")),
        "the stored lane says that it was cancelled"
    );
    let endings = endings_of(&cancelling, instance_id);
    assert!(
        matches!(endings.as_slice(), [SwarmEvent::SessionCancelled { reason, .. }]
            if reason == "operator-requested-cancellation"),
        "exactly one event ends the session: {endings:?}"
    );
    flush_durable(&mut cancelling, "cancelled process lifecycle").await;

    let mut retry = build_service_durable(
        store.clone(),
        process_scope,
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let retried = launch_authenticated(
        &fixture,
        &create,
        &retry.service,
        &selection(
            OperatorChatLaneKind::Cli,
            "gpt-5-codex",
            "owner-cancellation",
        ),
    )
    .await
    .expect("fresh retry after terminal cleanup succeeds");
    assert_eq!(retried.captured_message_count, 1);
    flush_durable(&mut retry, "retry process lifecycle").await;
    assert!(
        table_count(&storage, "model_lane_authority").await >= 1,
        "terminal paths leave durable cleanup and replay authority"
    );
    let bounded_cleanup = store
        .test_cleanup_receipts_bounded(64)
        .await
        .expect("cleanup receipts remain bounded and inspectable");
    assert!(bounded_cleanup.len() <= 64);
    for receipt in &bounded_cleanup {
        assert_ne!(receipt.terminal_event_id, Uuid::nil());
        assert_ne!(receipt.resource_evicted_event_id, Uuid::nil());
    }
    let scoped_receipts = read
        .run(store.test_scoped_authority_receipts(&retried.run_id, 64))
        .await
        .expect("terminal retry retains scoped canonical authority receipts");
    assert!(!scoped_receipts.is_empty());
    assert!(scoped_receipts.len() <= 64);
    drop(cancelling);
    drop(retry);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// Every stored chat message and payload artifact, and the EventLedger ids of both.
async fn captured_rows(storage: &SurrealStorage) -> [Vec<String>; 4] {
    let mut rows = [
        authority_rows(storage, "message").await,
        authority_rows(storage, "context_artifact").await,
    ]
    .map(|rows| {
        rows.iter()
            .map(|row| text(row, "record_json").to_owned())
            .collect::<Vec<_>>()
    })
    .to_vec();
    let inspector = storage.test_inspector();
    let table = inspector
        .table_selector("kernel_event_ledger")
        .await
        .expect("select canonical EventLedger");
    for kind in ["message", "context_artifact"] {
        let events = inspector
            .project(
                &table,
                &[table.field("event_id").expect("EventLedger event_id field")],
                RowFilter::FieldEquals {
                    field: table.field("aggregate_type").expect("EventLedger aggregate_type field"),
                    value: ScalarValue::from(kind),
                },
            )
            .await
            .unwrap_or_else(|error| panic!("project {kind} events: {error}"));
        rows.push(events.iter().map(|row| text(row, "event_id").to_owned()).collect());
    }
    rows.iter_mut().for_each(|rows| rows.sort_unstable());
    rows.try_into().expect("four kinds of rows")
}

/// Cancelling a running chat keeps the output that was already stored and drops what the provider still
/// sends: while the lane is not yet ended the launch drops it, and afterwards the ended lane refuses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_cancellation_keeps_the_prefix_and_drops_a_late_block() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("late-block").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    // The commit is held on purpose, so a slow disk must not use up its bounded wait.
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(60)),
        store.clone(),
        process_scope,
        RuntimeMode::WaitForCancellation,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    harness.probe.late_block.store(true, Ordering::SeqCst);
    let launch = spawn_launch(&fixture, &create, &harness.service, "owner-late-block");
    wait_for!(
        "the launch stores the prefix",
        harness.probe.prefix_consumed.load(Ordering::SeqCst)
    );
    let recorded = || harness.recorder.events.lock().expect("recorder lock").len();
    let before = captured_rows(&storage).await;
    assert_eq!(
        before.each_ref().map(Vec::len),
        [2; 4],
        "the prompt and the prefix, each with its artifact and events"
    );
    assert_eq!(recorded(), 2);

    // The provider sees the cancellation before the lane is ended. The late block is handled in between.
    let instance_id = harness.probe.instance_id().expect("launched instance");
    let terminal_control = store.test_terminal_commit_control();
    terminal_control.pause_next();
    let (cancelled, ()) = tokio::join!(
        cancel_under(
            &fixture,
            &create,
            &harness.coordinator,
            instance_id,
            "operator-cancelled-late-block",
        ),
        async {
            tokio::time::timeout(Duration::from_secs(30), terminal_control.wait_until_paused())
                .await
                .expect("the cancellation reaches the lane ending");
            wait_for!(
                "the launch handles the late block",
                harness.probe.late_block_consumed.load(Ordering::SeqCst)
            );
            assert_eq!(captured_rows(&storage).await, before, "while the lane is not yet ended");
            assert_eq!(recorded(), 2);
            terminal_control.release_paused();
        }
    );
    cancelled.expect("cancel the running chat");
    launch
        .await
        .expect("the launch task joins")
        .expect_err("a cancelled launch reports no success");

    let run_id = harness.probe.run_id().expect("launched run");
    let lane_id = harness.probe.lane_id().expect("launched lane");
    let replay = read
        .run(store.replay_run(&run_id))
        .await
        .expect("the cancelled run stays readable");
    let lane = replay
        .lanes
        .iter()
        .find(|lane| lane.lane_id == lane_id)
        .expect("the cancelled lane");
    assert_eq!(lane.status, ModelLaneStatus::Cancelled);
    let prefix = replay
        .messages
        .iter()
        .find(|message| message.diagnostic_payload["turn_role"] == json!("model"))
        .expect("the prefix stays");
    assert_eq!(
        prefix.diagnostic_payload["capture"]["text"],
        json!("operator-chat proof prompt for owner-late-block")
    );

    // The same block, sent to the ended lane without the launch in front of it.
    let capture = ModelLaneCaptureRecorder::new(store.clone(), harness.recorder.clone());
    let refused = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(capture
                .capture_cli_stream(
                    &replay.run,
                    lane,
                    ModelId::new_v7(),
                    Uuid::new_v4(),
                    CliKind::CodexCli,
                    2,
                    [LATE_BLOCK],
                )
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("an ended lane takes no message")
        .to_string();
    assert!(
        refused.contains("cannot append ModelLaneMessage for terminal source lane"),
        "{refused}"
    );
    assert_eq!(captured_rows(&storage).await, before, "after the lane ended");
    assert_eq!(recorded(), 2);

    flush_durable(&mut harness, "cancelled process lifecycle").await;
    drop(capture);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The process end that a reclaimer needs; nothing really runs behind these sessions.
struct AcceptingKill;

#[async_trait]
impl ScopedSandboxKill for AcceptingKill {
    async fn kill(
        &self,
        _resource_scope: &ReclaimResourceScope,
        _process_uuid: Uuid,
        _kill_operation_uuid: Uuid,
    ) -> Result<(), KillError> {
        Ok(())
    }

    async fn kill_operation_status(
        &self,
        _resource_scope: &ReclaimResourceScope,
        _process_uuid: Uuid,
        _kill_operation_uuid: Uuid,
    ) -> Result<ReclaimKillOperationStatus, KillError> {
        Ok(ReclaimKillOperationStatus::Succeeded)
    }
}

/// What becomes of the reclaimer's STOP before its acknowledgement times out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LateStop {
    /// The real writer stores it; only the answer comes too late.
    Stored,
    /// It never reaches the writer, so the row stays claimed and open.
    Lost,
}

struct LateStopWriter {
    ledger: LedgerBatcher,
    late: LateStop,
}

struct LateStopReservation {
    writer: Box<dyn ScopedReclaimStopReservation>,
    late: LateStop,
}

impl ScopedReclaimStopWriter for LateStopWriter {
    fn reserve_reclaim_stop(
        &self,
    ) -> Result<Box<dyn ScopedReclaimStopReservation>, ProcessLedgerError> {
        Ok(Box::new(LateStopReservation {
            writer: self.ledger.reserve_reclaim_stop()?,
            late: self.late,
        }))
    }
}

#[async_trait]
impl ScopedReclaimStopReservation for LateStopReservation {
    async fn persist(
        self: Box<Self>,
        stop: ProcessStop,
        timeout: Duration,
    ) -> Result<(), ProcessLedgerError> {
        let LateStopReservation { writer, late } = *self;
        let process_uuid = stop.process_uuid;
        if late == LateStop::Stored {
            writer.persist(stop, Duration::from_secs(30)).await?;
        }
        Err(ProcessLedgerError::DurabilityAckTimeout {
            event_kind: LedgerEventKind::Stop.as_str().to_owned(),
            process_uuid,
            timeout_ms: timeout.as_millis(),
        })
    }
}

/// Room for one session. Its teardown fails once, and the reclaimer that takes over gets no
/// acknowledgement of its STOP in time, so the cancelled session stays pending. The process row is
/// written under `row_scope`.
async fn pending_after_late_reclaim(
    fixture: &AuthenticatedModelLaneFixture,
    create: &AuthenticatedModelLaneTestOperation,
    row_scope: &ReclaimResourceScope,
    process_store: &Arc<SurrealProcessLedgerStore>,
    late: LateStop,
) -> (DurableServiceHarness, ModelInstanceId, Uuid) {
    let harness = build_service_durable_configured(
        // A slow disk must not use up the bounded wait for the reclaimer.
        SwarmConfig::new(RunBudget::defaulted(1)).with_teardown_timeout(Duration::from_secs(60)),
        fixture.store(),
        row_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    harness.probe.sandboxed.store(true, Ordering::SeqCst);
    harness.probe.teardown_failures.store(1, Ordering::SeqCst);
    // Every clone of a coordinator shares its reclaimer.
    drop(
        SwarmCoordinator::clone(&harness.coordinator).with_process_reclaimer(Arc::new(
            ScopedReclaim::new(
                process_store.clone(),
                Arc::new(AcceptingKill),
                Arc::new(LateStopWriter {
                    ledger: harness.ledger.clone(),
                    late,
                }),
            ),
        )),
    );
    let (instance_id, _, _) = spawn_idle(fixture, create, &harness, "owner-late-reclaim").await;
    let process_uuid = harness.probe.process_uuid().expect("started process");
    // The reclaimer finds only a stored START.
    wait_for!(
        "the START is stored",
        process_store
            .inspect_ownership_by_process_uuid(row_scope, process_uuid)
            .await
            .expect("inspect the started process")
            .is_some()
    );
    let refused = cancel_under(
        fixture,
        create,
        &harness.coordinator,
        instance_id,
        "operator-cancel-late-reclaim",
    )
    .await
    .expect_err("neither the teardown nor the reclaimer proved the end")
    .to_string();
    assert!(refused.contains(TEARDOWN_FAILURE), "{refused}");
    assert!(
        refused.contains("did not prove kill plus durable STOP"),
        "{refused}"
    );
    assert_eq!(harness.coordinator.live_session_count(), 1);
    assert_eq!(harness.probe.teardown_calls.load(Ordering::SeqCst), 1);
    (harness, instance_id, process_uuid)
}

/// Closes the process row in `scope` as a later pass of the reclaimer does.
async fn reclaim_again(
    harness: &DurableServiceHarness,
    process_store: &Arc<SurrealProcessLedgerStore>,
    scope: &ReclaimResourceScope,
    process_uuid: Uuid,
) {
    let report = ScopedReclaim::new(
        process_store.clone(),
        Arc::new(AcceptingKill),
        Arc::new(harness.ledger.clone()),
    )
    .run_process(
        scope,
        "operator-chat-parent",
        process_uuid,
        ScopedReclaimTrigger::OperatorCancel,
    )
    .await
    .expect("the reclaimer runs");
    assert_eq!(report.processes_reclaimed.len(), 1);
    assert_eq!(
        report.processes_reclaimed[0].kill_result,
        ScopedKillOutcome::Killed
    );
}

async fn stored_stop_reason(
    process_store: &SurrealProcessLedgerStore,
    scope: &ReclaimResourceScope,
    process_uuid: Uuid,
) -> (bool, Option<String>) {
    let process = process_store
        .inspect_ownership_by_process_uuid(scope, process_uuid)
        .await
        .expect("inspect the process")
        .expect("the process has a ledger row");
    (process.stopped_at.is_some(), process.stop_reason)
}

/// Retries the cleanup, which must stay pending with the refusal of its own STOP and nothing else.
async fn assert_retry_stays_pending(
    store: &ModelLaneStore,
    harness: &DurableServiceHarness,
    instance_id: ModelInstanceId,
) {
    let refused = harness
        .coordinator
        .retry_pending_session_cleanups()
        .await
        .expect_err("the cleanup stays pending")
        .to_string();
    let pending = cleanup_receipt(store, instance_id).await;
    assert_eq!(pending.status, "teardown_succeeded");
    let error = pending.last_error.expect("the receipt keeps the refusal");
    assert!(
        error.contains("PROCESS_LEDGER_DURABILITY_REJECTED")
            && error.contains("PROCESS_LEDGER_STOP_IDENTITY_CONFLICT"),
        "{error}"
    );
    assert!(!error.contains("already holds a durable STOP"), "{error}");
    assert!(refused.contains(&error), "{refused}");
    assert_eq!(harness.coordinator.live_session_count(), 1);
    assert!(endings_of(harness, instance_id).is_empty());
    // The failed teardown and the one that succeeded. No retry runs it again.
    assert_eq!(harness.probe.teardown_calls.load(Ordering::SeqCst), 2);
}

/// Every version of the session's cleanup receipt, from the EventLedger.
async fn cleanup_receipt_versions(
    storage: &SurrealStorage,
    instance_id: ModelInstanceId,
    process_uuid: Uuid,
) -> Vec<Value> {
    let inspector = storage.test_inspector();
    let table = inspector
        .table_selector("kernel_event_ledger")
        .await
        .expect("select canonical EventLedger");
    let rows = inspector
        .project(
            &table,
            &[table.field("payload").expect("payload field")],
            RowFilter::FieldEquals {
                field: table.field("aggregate_id").expect("aggregate_id field"),
                value: ScalarValue::from(format!("session-cleanup:{instance_id}:{process_uuid}")),
            },
        )
        .await
        .expect("read the cleanup receipt events");
    rows.iter()
        .map(|row| {
            let receipt = row.values["payload"]["event_payload_json"]
                .as_str()
                .expect("receipt payload");
            serde_json::from_str(receipt).expect("receipt JSON")
        })
        .collect()
}

/// The session is gone, each of its end events was sent once and its receipt was completed once.
/// Returns the versions of the receipt.
async fn assert_one_end(
    storage: &SurrealStorage,
    store: &ModelLaneStore,
    harness: &DurableServiceHarness,
    instance_id: ModelInstanceId,
    process_uuid: Uuid,
) -> Vec<Value> {
    assert_eq!(harness.coordinator.live_session_count(), 0);
    assert_eq!(harness.probe.teardown_calls.load(Ordering::SeqCst), 2);
    assert!(
        matches!(
            endings_of(harness, instance_id).as_slice(),
            [SwarmEvent::SessionCancelled { .. }]
        ),
        "{:?}",
        endings_of(harness, instance_id)
    );
    let evictions = harness
        .sink
        .events()
        .into_iter()
        .filter(|event| {
            matches!(event, SwarmEvent::ResourceEvicted { instance_id: evicted, .. }
                if *evicted == instance_id)
        })
        .count();
    assert_eq!(evictions, 1);
    assert_eq!(cleanup_receipt(store, instance_id).await.status, "completed");
    let versions = cleanup_receipt_versions(storage, instance_id, process_uuid).await;
    let completed = versions
        .iter()
        .filter(|receipt| receipt["status"] == json!("completed"))
        .count();
    assert_eq!(completed, 1, "{versions:?}");
    versions
}

/// As `assert_one_end`, and the receipt history says that the stored STOP is not the acknowledged STOP
/// of this session.
async fn assert_ended_once(
    storage: &SurrealStorage,
    store: &ModelLaneStore,
    harness: &DurableServiceHarness,
    instance_id: ModelInstanceId,
    process_uuid: Uuid,
) {
    let versions = assert_one_end(storage, store, harness, instance_id, process_uuid).await;
    assert!(
        versions.iter().any(|receipt| {
            receipt["status"] == json!("teardown_succeeded")
                && receipt["last_error"].as_str().is_some_and(|error| {
                    error.starts_with("this session's own STOP was not acknowledged")
                        && error.contains("PROCESS_LEDGER_STOP_IDENTITY_CONFLICT")
                        && error.contains("already holds a durable STOP")
                })
        }),
        "{versions:?}"
    );
}

/// Closes the writer. It reports the refused STOP of exactly this process, and nothing else failed.
async fn close_after_refused_stop(harness: &mut DurableServiceHarness, process_uuid: Uuid) {
    let outcome = handshake_core::process_ledger::drain_and_join_ledger_writer(
        &harness.ledger,
        harness.writer_join.take().expect("spawned ledger writer"),
        Duration::from_secs(10),
    )
    .await;
    assert!(
        matches!(
            &outcome,
            LedgerDrainJoinOutcome::WriterError(ProcessLedgerError::StopIdentityConflict {
                process_uuid: refused,
                ..
            }) if *refused == process_uuid
        ),
        "{outcome:?}"
    );
}

/// The reclaimer stored the STOP, but its answer came too late. The store refuses the session's own
/// STOP for good, so the stored one must end the session and free its slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_cleanup_accepts_the_stop_of_a_late_reclaimer() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("late-reclaim").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let (mut harness, instance_id, process_uuid) = pending_after_late_reclaim(
        &fixture,
        &create,
        &process_scope,
        &process_store,
        LateStop::Stored,
    )
    .await;
    let reclaimed = (true, Some("reclaim".to_owned()));
    assert_eq!(
        stored_stop_reason(&process_store, &process_scope, process_uuid).await,
        reclaimed
    );

    harness
        .coordinator
        .retry_pending_session_cleanups()
        .await
        .expect("the stored STOP ends the session");
    assert_ended_once(&storage, &store, &harness, instance_id, process_uuid).await;
    assert_eq!(
        stored_stop_reason(&process_store, &process_scope, process_uuid).await,
        reclaimed,
        "the stored STOP is unchanged"
    );
    // There is room for one session only, and the same owner gets the same folder again.
    let (second, _, _) = spawn_idle(&fixture, &create, &harness, "owner-late-reclaim").await;
    assert_ne!(second, instance_id);
    cancel_under(
        &fixture,
        &create,
        &harness.coordinator,
        second,
        "operator-cancel-second",
    )
    .await
    .expect("the second session ends normally");
    assert_eq!(harness.coordinator.live_session_count(), 0);

    close_after_refused_stop(&mut harness, process_uuid).await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The reclaimer claimed the process and its STOP was lost. The session's own STOP ends the open row,
/// with its own exit code and reason, while the claim still stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_cleanup_ends_a_claimed_open_process_with_its_own_stop() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("claimed-open").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let (mut harness, instance_id, process_uuid) = pending_after_late_reclaim(
        &fixture,
        &create,
        &process_scope,
        &process_store,
        LateStop::Lost,
    )
    .await;
    assert_eq!(
        stored_stop_reason(&process_store, &process_scope, process_uuid).await,
        (false, Some("kill_succeeded_pending_stop".to_owned()))
    );
    harness
        .coordinator
        .retry_pending_session_cleanups()
        .await
        .expect("the session's own STOP ends it");
    assert_one_end(&storage, &store, &harness, instance_id, process_uuid).await;
    let process = process_store
        .inspect_ownership_by_process_uuid(&process_scope, process_uuid)
        .await
        .expect("inspect the process")
        .expect("the process has a ledger row");
    assert!(process.stopped_at.is_some());
    assert_eq!(process.exit_code, Some(-1));
    assert_eq!(
        process.stop_reason.as_deref(),
        Some("operator-cancel-late-reclaim")
    );

    flush_durable(&mut harness, "the STOP of the claimed process").await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The process row differs from the session in one field of the scope and is closed there. That STOP
/// ends nothing here, whichever field it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_cleanup_ignores_a_stop_in_another_scope() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("foreign-stop").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let changes: [(&str, fn(&mut ReclaimResourceScope)); 5] = [
        ("account", |scope| scope.account_uuid = Uuid::now_v7()),
        ("actor", |scope| scope.actor_uuid = Uuid::now_v7()),
        ("session", |scope| scope.session_uuid = Uuid::now_v7()),
        ("workspace", |scope| scope.workspace_id.push_str("-other")),
        ("access space", |scope| {
            scope.access_space_uuid = Uuid::now_v7()
        }),
    ];
    for (field, change) in changes {
        println!("the process row differs in: {field}");
        let mut other_scope = process_scope.clone();
        change(&mut other_scope);
        assert_ne!(other_scope, process_scope, "{field}");
        let (mut harness, instance_id, process_uuid) = pending_after_late_reclaim(
            &fixture,
            &create,
            &other_scope,
            &process_store,
            LateStop::Stored,
        )
        .await;
        reclaim_again(&harness, &process_store, &other_scope, process_uuid).await;
        assert_eq!(
            stored_stop_reason(&process_store, &other_scope, process_uuid).await,
            (true, Some("reclaim".to_owned())),
            "{field}"
        );
        assert_retry_stays_pending(&store, &harness, instance_id).await;

        // The next case needs the checkout that this pending session holds.
        close_after_refused_stop(&mut harness, process_uuid).await;
        drop(harness);
    }
    drop(store);
    drop(process_store);
    drop(create);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The row is closed, but a second row with the same process makes the store refuse the read. The
/// session keeps the refusal of its own STOP as its error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_cleanup_stays_pending_when_the_closure_read_fails() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("closure-read").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let (mut harness, instance_id, process_uuid) = pending_after_late_reclaim(
        &fixture,
        &create,
        &process_scope,
        &process_store,
        LateStop::Stored,
    )
    .await;
    assert_eq!(
        stored_stop_reason(&process_store, &process_scope, process_uuid).await,
        (true, Some("reclaim".to_owned()))
    );
    process_store
        .test_duplicate_inspection_identity(&process_scope, process_uuid)
        .await
        .expect("store the second row");
    assert_retry_stays_pending(&store, &harness, instance_id).await;

    close_after_refused_stop(&mut harness, process_uuid).await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A cleanup that was refused several times ends as soon as the reclaimer closes the process. The
/// teardown is not run again, and each end event exists once. The session's own STOP is refused while
/// the open row names another owner role.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_cleanup_ends_once_after_repeated_refusals() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("repeated-refusal").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let (mut harness, instance_id, process_uuid) = pending_after_late_reclaim(
        &fixture,
        &create,
        &process_scope,
        &process_store,
        LateStop::Lost,
    )
    .await;
    let owner_role = process_store
        .inspect_ownership_by_process_uuid(&process_scope, process_uuid)
        .await
        .expect("inspect the process")
        .expect("the process has a ledger row")
        .owner_role;
    let set_owner_role = |role: String| {
        let (process_store, process_scope) = (process_store.clone(), process_scope.clone());
        async move {
            process_store
                .test_set_inspection_identity_field(
                    &process_scope,
                    process_uuid,
                    "owner_role",
                    Some(&role),
                )
                .await
                .expect("set the owner role of the row");
        }
    };
    set_owner_role(format!("{owner_role}-other")).await;
    assert_retry_stays_pending(&store, &harness, instance_id).await;
    assert_retry_stays_pending(&store, &harness, instance_id).await;
    set_owner_role(owner_role).await;
    assert_eq!(
        stored_stop_reason(&process_store, &process_scope, process_uuid).await,
        (false, Some("kill_succeeded_pending_stop".to_owned()))
    );
    reclaim_again(&harness, &process_store, &process_scope, process_uuid).await;
    // The second pass finds nothing left to do.
    for _ in 0..2 {
        harness
            .coordinator
            .retry_pending_session_cleanups()
            .await
            .expect("the stored STOP ends the session");
        assert_ended_once(&storage, &store, &harness, instance_id, process_uuid).await;
    }

    close_after_refused_stop(&mut harness, process_uuid).await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// In this test "stale" and "revoked" are states of the in-memory
/// `ResourceAccessLifecycleRegistry` entry of the exact five-field tuple. The database session stays
/// valid throughout: every denied call still runs inside a genuinely authorized Workspace operation,
/// so what refuses it is the scope or lifecycle check of the store or of the launch factory. A
/// revoked database session is covered by
/// `operator_chat_surreal_revoked_login_denies_replay_audit_and_launch`.
#[tokio::test]
async fn operator_chat_surreal_five_field_stale_revoked_denials_are_non_mutating() {
    let (isolated, storage, process_resource_scope, process_store, fixture) =
        open_authenticated_scope("denials").await;
    let scope = fixture.identity.scope.clone();
    let store = fixture.store();
    let owner_lifecycle = fixture.lifecycle.clone();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let mut harness = build_service_durable(
        store.clone(),
        process_resource_scope,
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let launched = launch_authenticated(
        &fixture,
        &create,
        &harness.service,
        &selection(OperatorChatLaneKind::Cli, "gpt-5-codex", "owner-denials"),
    )
    .await
    .expect("seed exact-scope operator-chat run");
    let seeded = read
        .run(store.replay_run(&launched.run_id))
        .await
        .expect("seed run remains readable while active");
    let authority_before = table_count(&storage, "model_lane_authority").await;
    let events_before = table_count(&storage, "kernel_event_ledger").await;
    // The seed's STOP is durably acknowledged before its launch returns, so this baseline is settled
    // while the writer stays open to expose any row a denied launch might still queue.
    let processes_before = table_count(&storage, "kernel_process_lifecycle").await;
    assert_eq!(processes_before, 1, "seed process lifecycle is durable");
    let cleanup_before = store
        .test_cleanup_receipts_bounded(64)
        .await
        .expect("baseline bounded cleanup receipts");
    let receipts_before = read
        .run(store.test_scoped_authority_receipts(&launched.run_id, 64))
        .await
        .expect("baseline scoped authority receipts");
    let provider_calls_before = harness.probe.factory_calls.load(Ordering::SeqCst);

    let mut mismatches = Vec::new();
    let mut owner = scope.clone();
    owner.owner_account_id = OwnerAccountId::mint();
    mismatches.push(("owner_account_id", owner));
    let mut actor = scope.clone();
    actor.actor_principal_id = ActorPrincipalId::mint();
    mismatches.push(("actor_principal_id", actor));
    let mut session = scope.clone();
    session.authenticated_session = Some(AuthenticatedSessionRef::mint());
    mismatches.push(("authenticated_session_id", session));
    let mut access = scope.clone();
    access.access_space = Some(AccessSpaceRef::mint());
    mismatches.push(("access_space_id", access));
    let mut workspace = scope.clone();
    workspace.workspace =
        Some(WorkspaceScopeRef::new("workspace-operator-chat-foreign").expect("foreign workspace"));
    mismatches.push(("workspace_id", workspace));
    for (dimension, mismatch) in mismatches {
        let (denied, _mismatch_lifecycle) = active_store(storage.clone(), mismatch);
        let error = read
            .run(denied.replay_run(&launched.run_id))
            .await
            .expect_err("one-field mismatch must not replay the run");
        let detail = error.to_string();
        assert!(
            !detail.contains(scope.workspace.as_ref().expect("workspace").as_str())
                && !detail.contains(&scope.owner_account_id.to_string()),
            "{dimension} denial leaked stored scope metadata: {detail}"
        );
    }
    let incomplete = ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
        .with_workspace(scope.workspace.clone().expect("workspace"));
    let incomplete_store = ModelLaneStore::new_scoped(storage.clone(), incomplete);
    let incomplete_error = read
        .run(incomplete_store.replay_run(&launched.run_id))
        .await
        .expect_err("incomplete exact scope must fail before querying");
    // Shape before lifecycle (model_lane.rs surreal_read_scope): a malformed scope is reported as
    // malformed, not as an unknown authenticated context.
    assert!(
        matches!(&incomplete_error, ModelLaneError::AuthorityDenied(reason)
            if reason.contains("requires exact owner, Principal, authenticated session, AccessSpace, and workspace authority")),
        "{incomplete_error}"
    );
    // The complete tuple on a store without any lifecycle registry is the unknown context.
    let unregistered_store = ModelLaneStore::new_scoped(storage.clone(), scope.clone());
    let unknown_error = read
        .run(unregistered_store.replay_run(&launched.run_id))
        .await
        .expect_err("a store without a lifecycle registry must fail before querying");
    assert!(
        matches!(
            unknown_error,
            ModelLaneError::ScopeDenied(ScopeDenied::LifecycleUnknown)
        ),
        "{unknown_error}"
    );

    let exact =
        ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("exact denial tuple");
    owner_lifecycle
        .mark_stale(&exact)
        .expect("mark active tuple stale");
    let stale_read = read
        .run(store.replay_run(&launched.run_id))
        .await
        .expect_err("stale context must deny reads");
    assert!(
        matches!(
            stale_read,
            ModelLaneError::ScopeDenied(ScopeDenied::LifecycleStale)
        ),
        "{stale_read}"
    );
    let stale_audit = create
        .run(store.record_selection_audit_atomic(selection_audit_for_run(
            &seeded.run,
            "gpt-5-codex",
            "stale",
        )))
        .await
        .expect_err("stale context must deny selection audit writes");
    assert!(
        matches!(
            stale_audit,
            ModelLaneError::ScopeDenied(ScopeDenied::LifecycleStale)
        ),
        "{stale_audit}"
    );
    let stale_launch = launch_authenticated(
        &fixture,
        &create,
        &harness.service,
        &selection(
            OperatorChatLaneKind::Cli,
            "gpt-5-codex",
            "owner-stale-denial",
        ),
    )
    .await
    .expect_err("stale context must deny before provider launch");
    assert!(!stale_launch.to_string().contains(&launched.run_id));
    assert_eq!(
        harness.probe.factory_calls.load(Ordering::SeqCst),
        provider_calls_before
    );

    let revoked_lifecycle = active_store(storage.clone(), scope.clone()).1;
    let revoked_store = ModelLaneStore::new_scoped_with_lifecycle(
        storage.clone(),
        scope.clone(),
        revoked_lifecycle.clone(),
    );
    let mut revoked_harness = build_service_durable(
        revoked_store.clone(),
        process_scope(&scope),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    revoked_lifecycle
        .revoke(&exact)
        .expect("revoke active exact tuple");
    let revoked_read = read
        .run(revoked_store.replay_run(&launched.run_id))
        .await
        .expect_err("revoked context must deny reads");
    assert!(
        matches!(
            revoked_read,
            ModelLaneError::ScopeDenied(ScopeDenied::LifecycleRevoked)
        ),
        "{revoked_read}"
    );
    let revoked_audit = create
        .run(
            revoked_store.record_selection_audit_atomic(selection_audit_for_run(
                &seeded.run,
                "gpt-5-codex",
                "revoked",
            )),
        )
        .await
        .expect_err("revoked context must deny selection audit writes");
    assert!(
        matches!(
            revoked_audit,
            ModelLaneError::ScopeDenied(ScopeDenied::LifecycleRevoked)
        ),
        "{revoked_audit}"
    );
    let revoked_launch = launch_authenticated(
        &fixture,
        &create,
        &revoked_harness.service,
        &selection(
            OperatorChatLaneKind::Cli,
            "gpt-5-codex",
            "owner-revoked-denial",
        ),
    )
    .await
    .expect_err("revoked context must deny before provider launch");
    assert!(!revoked_launch.to_string().contains(&launched.run_id));
    assert_eq!(
        revoked_harness.probe.factory_calls.load(Ordering::SeqCst),
        0
    );
    assert_eq!(
        revoked_lifecycle.register_active(exact.clone()),
        Err(ResourceAccessLifecycleTransitionError::TerminalContext)
    );
    let mut new_session_scope = scope.clone();
    new_session_scope.authenticated_session = Some(AuthenticatedSessionRef::mint());
    revoked_lifecycle
        .register_active(
            ExactResourceScopeAttribution::try_from_resource_scope(&new_session_scope)
                .expect("new exact session"),
        )
        .expect("new session identity may register active");

    // Close both writers first, so a row queued by a denied launch would be stored and counted.
    flush_durable(&mut harness, "seed and stale-denial process ledger").await;
    flush_durable(&mut revoked_harness, "revoked-denial process ledger").await;
    let (verifier, _verifier_lifecycle) = active_store(storage.clone(), scope.clone());
    assert_eq!(
        table_count(&storage, "model_lane_authority").await,
        authority_before
    );
    assert_eq!(
        table_count(&storage, "kernel_event_ledger").await,
        events_before
    );
    assert_eq!(
        table_count(&storage, "kernel_process_lifecycle").await,
        processes_before
    );
    assert_eq!(
        verifier
            .test_cleanup_receipts_bounded(64)
            .await
            .expect("denials do not create cleanup receipts"),
        cleanup_before
    );
    assert_eq!(
        read.run(verifier.test_scoped_authority_receipts(&launched.run_id, 64))
            .await
            .expect("denials do not create scoped authority receipts"),
        receipts_before
    );
    drop(revoked_harness);
    drop(revoked_store);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

#[tokio::test]
async fn operator_chat_surreal_route_local_cloud_cli_subagent_end_to_end() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("all-routes").await;
    let exact = fixture.identity.exact.clone();
    let store = fixture.store();
    let create = fixture.workspace_create().await.expect("authorize canonical workspace Create");
    let read = fixture.workspace_read().await.expect("authorize canonical workspace Read");
    let (catalog, local_model_id) = registered_local_catalog();
    let mut harness = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        catalog,
        process_store.clone(),
    );

    // Each route launch runs under the original authenticated Workspace Create operation.
    let local = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness
                .service
                .launch(&selection(
                    OperatorChatLaneKind::Local,
                    local_model_id,
                    "owner-local",
                ))
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("local route launches");
    let cloud = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness
                .service
                .launch_scoped(
                    &selection(
                        OperatorChatLaneKind::Cloud,
                        "claude-sonnet-4-byok",
                        "owner-cloud",
                    ),
                    &exact,
                )
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("cloud route launches with exact scope");
    let cli = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness
                .service
                .launch(&selection(
                    OperatorChatLaneKind::Cli,
                    "gpt-5-codex",
                    "owner-cli",
                ))
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("CLI route launches");
    let subagent = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness
                .service
                .launch(&selection(
                    OperatorChatLaneKind::Subagent,
                    "subagent://operator-chat/coder",
                    "owner-subagent",
                ))
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("subagent no-OS route launches");

    for (launched, expected_kind, expected_binding, expected_authority, expected_provider) in [
        (
            &local,
            ModelLaneKind::LocalModel,
            RuntimeBinding::Local,
            LaunchAuthority::ModelRuntime,
            ModelLaneProviderKind::LocalRuntime,
        ),
        (
            &cloud,
            ModelLaneKind::CloudModel,
            RuntimeBinding::Cloud,
            LaunchAuthority::CloudLane,
            ModelLaneProviderKind::Anthropic,
        ),
        (
            &cli,
            ModelLaneKind::CliModel,
            RuntimeBinding::CliBridge,
            LaunchAuthority::CliBridge,
            ModelLaneProviderKind::OfficialCli,
        ),
        (
            &subagent,
            ModelLaneKind::Subagent,
            RuntimeBinding::Subagent,
            LaunchAuthority::SubagentManager,
            ModelLaneProviderKind::Subagent,
        ),
    ] {
        let replay = read
            .run(store.replay_run(&launched.run_id))
            .await
            .expect("route run replays from the injected store");
        let lane = replay
            .lanes
            .iter()
            .find(|lane| lane.kind == expected_kind)
            .expect("expected routed lane persisted");
        assert_eq!(lane.runtime_binding, expected_binding);
        assert_eq!(lane.launch_authority, expected_authority);
        assert_eq!(lane.provider_kind, expected_provider);
        assert!(replay
            .messages
            .iter()
            .any(|message| message.diagnostic_payload["turn_role"] == json!("operator")));
        assert!(event_exists(&storage, &replay.run.event_ledger_event_id).await);
        if expected_kind == ModelLaneKind::Subagent {
            assert!(lane.process_ownership_ref.is_none());
            assert!(launched.instance_id.starts_with("no-os:"));
        } else {
            assert!(lane.process_ownership_ref.is_some());
        }
    }
    // The input and the payload that the cloud plan names are each stored exactly once.
    let plans = read
        .run(store.replay_cloud_consent_authority(&cloud.run_id))
        .await
        .expect("replay the cloud plan")
        .projection_plans;
    assert_eq!(plans.len(), 1);
    let plan_refs = plans[0]
        .source_artifact_refs
        .iter()
        .filter(|reference| reference.starts_with("artifact-store://operator-chat/"))
        .chain([&plans[0].payload_artifact_ref])
        .collect::<Vec<_>>();
    assert_eq!(plan_refs.len(), 2, "one input and one payload");
    let artifacts = authority_rows(&storage, "context_artifact")
        .await
        .iter()
        .filter(|row| text(row, "run_id") == cloud.run_id)
        .map(stored_record)
        .collect::<Vec<_>>();
    for reference in plan_refs {
        let stored = artifacts
            .iter()
            .filter(|artifact| {
                artifact["artifact_ref"] == json!(reference)
                    && artifact["artifact_payload_ref"] == json!(reference)
            })
            .count();
        assert_eq!(stored, 1, "{reference}");
    }
    assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), 3);
    assert!(
        matches!(
            handshake_core::process_ledger::drain_and_join_ledger_writer(
                &harness.ledger,
                harness.writer_join.take().expect("spawned ledger writer"),
                Duration::from_secs(5),
            )
            .await,
            handshake_core::process_ledger::LedgerDrainJoinOutcome::Flushed
        ),
        "flush three process-backed route lifecycles"
    );
    assert_eq!(
        table_count(&storage, "kernel_process_lifecycle").await,
        3,
        "subagent route must not fabricate a process lifecycle"
    );
    for launched in [&local, &cloud, &cli] {
        let replay = read
            .run(store.replay_run(&launched.run_id))
            .await
            .expect("route replay");
        let process_uuid = replay
            .lanes
            .iter()
            .find_map(|lane| lane.process_ownership_ref.as_deref())
            .and_then(|reference| reference.strip_prefix("process-ledger://"))
            .and_then(|value| Uuid::parse_str(value).ok())
            .expect("process-backed route reference");
        let ownership = process_store
            .inspect_ownership_by_process_uuid(&process_scope, process_uuid)
            .await
            .expect("inspect route ProcessLedger receipt")
            .expect("route ProcessLedger row exists");
        assert!(ownership.stopped_at.is_some());
    }
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// One live cloud session that has no turn yet, with a consent of its own.
struct CloudSession {
    instance_id: ModelInstanceId,
    run_id: String,
    lane_id: String,
    consent_receipt_id: String,
}

/// Starts a cloud session under `create` with a consent that ends at `valid_until`.
async fn spawn_cloud(
    fixture: &AuthenticatedModelLaneFixture,
    create: &AuthenticatedModelLaneTestOperation,
    harness: &DurableServiceHarness,
    store: &ModelLaneStore,
    owner: &str,
    valid_until: chrono::DateTime<Utc>,
) -> CloudSession {
    let mut spawn = harness
        .service
        .build_spawn_request(&selection(
            OperatorChatLaneKind::Cloud,
            "claude-sonnet-4-byok",
            owner,
        ))
        .expect("build a cloud spawn request");
    let instance_id = spawn.instance_id;
    let model_session_id = dexterity_spawn_model_session_id(&spawn);
    let requested_model_id = format!(
        "model://dexterity/byok_cloud/{}",
        spawn.cloud_model_name.as_deref().expect("cloud model name")
    );
    let contract = spawn
        .dexterity_launch
        .as_mut()
        .expect("a cloud launch has a Dexterity contract");
    let (run_id, lane_id) = (contract.run_id.clone(), contract.lane_id.clone());
    let projection_plan_id = format!("cloud-projection-plan://{run_id}/{lane_id}");
    let consent_receipt_id = format!("cloud-consent-receipt://{run_id}/{lane_id}");
    contract.projection_plan_ref = Some(projection_plan_id.clone());
    contract.consent_receipt_ref = Some(consent_receipt_id.clone());
    let fan_out_targets = vec!["provider://anthropic/byok".to_owned()];
    let approver = AccountBoundAuthority::from_access(store.access());
    let now = Utc::now();
    let sha256 = "a".repeat(64);
    let manual = "usermanual://model-lane-cloud-projection-consent#launch";
    let plan = NewModelLaneCloudProjectionPlan {
        projection_plan_id: projection_plan_id.clone(),
        run_id: run_id.clone(),
        trace_id: contract.trace_id.clone(),
        lane_id: Some(lane_id.clone()),
        model_session_id: Some(model_session_id.clone()),
        provider_kind: Some("anthropic".to_owned()),
        requested_model_id: Some(requested_model_id.clone()),
        scope_hash: sha256.clone(),
        source_artifact_refs: vec![format!("artifact-store://mt012/{run_id}/context.json")],
        payload_artifact_ref: format!("artifact-store://mt012/{run_id}/payload.json"),
        payload_sha256: sha256.clone(),
        redaction_policy_ref: "redaction-policy://mt012/cloud-safe".to_owned(),
        redaction_summary: "local-only secrets excluded".to_owned(),
        retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
        export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
        provider_profile_ref: "provider-profile://mt012/anthropic".to_owned(),
        fan_out_targets: fan_out_targets.clone(),
        export_delegation: CloudExportDelegation {
            audience_refs: fan_out_targets.clone(),
            source_scope: approver.clone(),
            authorization_receipt_ref: None,
        },
        consent_scope: ModelLaneCloudConsentScope::SingleLane,
        target_bindings: vec![],
        status: ModelLaneCloudProjectionPlanStatus::Active,
        event_ledger_stream_id: contract.event_ledger_stream_id.clone(),
        work_packet_id: WP_ID.to_owned(),
        micro_task_id: MT_ID.to_owned(),
        task_board_id: contract.task_board_id.clone(),
        owner_session: owner.to_owned(),
        idempotency_key: format!("idem-projection-{run_id}"),
        created_at_utc: now.to_rfc3339(),
        user_manual_behavior_ref: manual.to_owned(),
        diagnostic_payload: json!({"provider_call_attempted": false}),
    };
    let consent = |projection_plan_hash: String| NewModelLaneCloudConsentReceipt {
        consent_receipt_id: consent_receipt_id.clone(),
        projection_plan_id,
        projection_plan_hash,
        run_id: run_id.clone(),
        trace_id: plan.trace_id.clone(),
        lane_id: Some(lane_id.clone()),
        model_session_id: Some(model_session_id),
        provider_kind: Some("anthropic".to_owned()),
        requested_model_id: Some(requested_model_id),
        scope_hash: sha256,
        consent_scope: ModelLaneCloudConsentScope::SingleLane,
        target_bindings: vec![],
        retention_policy: ModelLaneCloudRetentionPolicy::NoTrainingEphemeral,
        export_posture: ModelLaneCloudExportPosture::RedactedContextOnly,
        fan_out_targets,
        approved: true,
        approver,
        approved_by_ref: "operator-action://mt012/proof-approval".to_owned(),
        approved_at_utc: now.to_rfc3339(),
        valid_from_utc: (now - chrono::Duration::minutes(5)).to_rfc3339(),
        valid_until_utc: valid_until.to_rfc3339(),
        revoked_at_utc: None,
        revocation_ref: None,
        revocation_input_hash: None,
        status: ModelLaneCloudConsentReceiptStatus::Approved,
        event_ledger_stream_id: plan.event_ledger_stream_id.clone(),
        work_packet_id: WP_ID.to_owned(),
        micro_task_id: MT_ID.to_owned(),
        task_board_id: plan.task_board_id.clone(),
        owner_session: owner.to_owned(),
        idempotency_key: format!("idem-consent-{run_id}"),
        created_at_utc: now.to_rfc3339(),
        user_manual_behavior_ref: manual.to_owned(),
        diagnostic_payload: json!({"provider_call_attempted": false}),
    };
    create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            let stored = store.record_cloud_projection_plan(plan.clone()).await?;
            store
                .record_cloud_consent_receipt(consent(stored.projection_plan_hash.clone()))
                .await?;
            Ok(harness.coordinator.spawn_session(spawn).await)
        })
        .await
        .expect("record the cloud consent under Workspace Create")
        .expect("the cloud session starts");
    CloudSession {
        instance_id,
        run_id,
        lane_id,
        consent_receipt_id,
    }
}

/// Ends a session under the caller's Workspace Create, in a task of its own.
fn spawn_complete(
    fixture: &AuthenticatedModelLaneFixture,
    create: &AuthenticatedModelLaneTestOperation,
    coordinator: &Arc<SwarmCoordinator>,
    instance_id: ModelInstanceId,
) -> tokio::task::JoinHandle<Result<(), SwarmError>> {
    let (create, coordinator) = (create.clone(), coordinator.clone());
    let capabilities = fixture.capabilities.clone();
    tokio::spawn(async move {
        create
            .run_with_configured_registry(capabilities, async {
                Ok(coordinator.complete_session(instance_id).await)
            })
            .await
            .expect("authenticate Workspace Create")
    })
}

/// Revokes a consent under the caller's Workspace Update, always with the same actor and reason.
async fn revoke_consent(
    fixture: &AuthenticatedModelLaneFixture,
    coordinator: &SwarmCoordinator,
    consent_receipt_id: &str,
) -> Result<Vec<ModelLaneRecord>, SwarmError> {
    fixture
        .operation(
            ResourceKind::Workspace,
            &fixture.identity.workspace_id,
            ResourceAction::Update,
            "fs.write",
        )
        .await
        .expect("authorize canonical workspace Update")
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(coordinator
                .revoke_cloud_consent_receipt(
                    consent_receipt_id,
                    "operator-action://mt012/revoke",
                    "proof revocation",
                )
                .await)
        })
        .await
        .expect("authenticate Workspace Update")
}

async fn consent_status(
    read: &AuthenticatedModelLaneTestOperation,
    store: &ModelLaneStore,
    session: &CloudSession,
) -> ModelLaneCloudConsentReceiptStatus {
    read.run(store.replay_cloud_consent_authority(&session.run_id))
        .await
        .expect("replay the consent")
        .consent_receipts
        .into_iter()
        .find(|consent| consent.consent_receipt_id == session.consent_receipt_id)
        .expect("the consent is replayed")
        .status
}

/// The terminal events of one session.
fn endings_of(harness: &DurableServiceHarness, session: ModelInstanceId) -> Vec<SwarmEvent> {
    harness
        .sink
        .events()
        .into_iter()
        .filter(|event| match event {
            SwarmEvent::SessionCompleted { instance_id, .. }
            | SwarmEvent::SessionFailed { instance_id, .. }
            | SwarmEvent::SessionCancelled { instance_id, .. } => *instance_id == session,
            _ => false,
        })
        .collect()
}

/// The lane was ended by the revocation, and its event claims no cancelled provider call.
async fn assert_cancelled_by_revocation(
    storage: &SurrealStorage,
    session: &CloudSession,
    revoked: &[ModelLaneRecord],
) {
    let [lane] = revoked else {
        panic!("one covered lane, got {}", revoked.len());
    };
    assert_eq!(lane.lane_id, session.lane_id);
    assert_eq!(lane.status, ModelLaneStatus::Cancelled);
    assert_eq!(lane.failstate_code.as_deref(), Some("CX-MM-007"));
    let inspector = storage.test_inspector();
    let table = inspector
        .table_selector("model_lane_cloud_event_ledger")
        .await
        .expect("select the cloud EventLedger");
    let rows = inspector
        .project(
            &table,
            &[table.field("payload_json").expect("payload_json field")],
            RowFilter::FieldEquals {
                field: table.field("event_id").expect("event_id field"),
                value: ScalarValue::from(lane.event_ledger_event_id.as_str()),
            },
        )
        .await
        .expect("read the revocation event");
    assert_eq!(rows.len(), 1);
    let payload: Value =
        serde_json::from_str(text(&rows[0], "payload_json")).expect("event payload JSON");
    assert_eq!(payload["status"], json!("cancelled"));
    assert_eq!(payload["reason_code"], json!("CX-MM-007"));
    assert_eq!(payload["provider_call_cancelled"], json!(false));
}

/// A cloud session that fails, is cancelled or loses its stream frees its slot under the caller's own
/// login, and its consent can still be revoked without rewriting that ending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_ended_cloud_sessions_free_their_slot_and_stay_revocable() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("cloud-endings").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let mut harness = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::WaitForCancellation,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let coordinator = harness.coordinator.clone();
    for (ending, status, reason) in [
        ("fail", ModelLaneStatus::Failed, "provider failed"),
        ("cancel", ModelLaneStatus::Cancelled, "operator cancelled"),
        (
            "drop",
            ModelLaneStatus::Cancelled,
            "managed generation stream dropped",
        ),
    ] {
        let session = spawn_cloud(
            &fixture,
            &create,
            &harness,
            &store,
            &format!("owner-cloud-{ending}"),
            Utc::now() + chrono::Duration::hours(1),
        )
        .await;
        let instance_id = session.instance_id;
        create
            .run_with_configured_registry(fixture.capabilities.clone(), async {
                Ok(match ending {
                    "fail" => coordinator.fail_session(instance_id, reason).await,
                    "cancel" => coordinator.cancel_session(instance_id, reason).await,
                    _ => {
                        let request = GenerateRequest {
                            id: coordinator
                                .session_model_id(instance_id)
                                .expect("live model id"),
                            prompt: GenPrompt::new("dropped turn"),
                            sampling: SamplingParams::default(),
                            lora_overrides: Vec::new(),
                            steering_overrides: Vec::new(),
                            kv_prefix_handle: None,
                            cancel: CancellationToken::new(),
                            max_tokens: 1,
                            stop_sequences: Vec::new(),
                            speculative_mode: None,
                            structured_decoding: None,
                        };
                        coordinator
                            .generate_session_managed(instance_id, request)
                            .map(drop)
                    }
                })
            })
            .await
            .expect("authenticate Workspace Create")
            .unwrap_or_else(|error| panic!("{ending}: {error}"));
        wait_for!(
            "the ended cloud session frees its slot",
            coordinator.live_session_count() == 0
        );
        assert_eq!(
            lane_status(&read, &store, &session.run_id, &session.lane_id).await,
            status,
            "{ending}"
        );
        let receipt = cleanup_receipt(&store, instance_id).await;
        assert_eq!(receipt.status, "completed", "{ending}");
        assert_eq!(receipt.reason, reason);
        assert_eq!(receipt.lane_id.as_deref(), Some(session.lane_id.as_str()));
        assert_stop_written(&process_store, &process_scope, &receipt).await;

        let revoked = revoke_consent(&fixture, &coordinator, &session.consent_receipt_id)
            .await
            .unwrap_or_else(|error| panic!("revoke after {ending}: {error}"));
        assert!(revoked.is_empty(), "{ending}: an ended lane keeps its end");
        assert_eq!(
            consent_status(&read, &store, &session).await,
            ModelLaneCloudConsentReceiptStatus::Revoked
        );
        assert_eq!(
            lane_status(&read, &store, &session.run_id, &session.lane_id).await,
            status,
            "{ending}"
        );
    }
    flush_durable(&mut harness, "ended cloud session lifecycles").await;
    drop(coordinator);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A completion that arrives after its consent ran out ends the session as failed. The caller gets an
/// error of its own, and the lane, the event and the receipt say the same. Another refused completion
/// stays a completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_cloud_completion_after_consent_expiry_ends_failed() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("cloud-expiry").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let mut harness = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let coordinator = harness.coordinator.clone();
    let complete = |instance_id| spawn_complete(&fixture, &create, &coordinator, instance_id);

    // A refusal with a valid consent keeps the intent, and the next attempt completes it.
    let valid = spawn_cloud(
        &fixture,
        &create,
        &harness,
        &store,
        "owner-cloud-valid",
        Utc::now() + chrono::Duration::hours(1),
    )
    .await;
    store.test_terminal_commit_control().fail_next();
    complete(valid.instance_id)
        .await
        .expect("complete task joins")
        .expect_err("the injected refusal is reported");
    assert_eq!(coordinator.live_session_count(), 1);
    complete(valid.instance_id)
        .await
        .expect("complete task joins")
        .expect("the retry completes the session");
    assert_eq!(
        lane_status(&read, &store, &valid.run_id, &valid.lane_id).await,
        ModelLaneStatus::Completed
    );
    assert_eq!(
        cleanup_receipt(&store, valid.instance_id)
            .await
            .terminal_state,
        "Completed"
    );

    // Two sessions share one expiry, so the test waits for it only once.
    let valid_until = Utc::now() + chrono::Duration::seconds(120);
    let uncertain = spawn_cloud(
        &fixture,
        &create,
        &harness,
        &store,
        "owner-cloud-uncertain",
        valid_until,
    )
    .await;
    let expired = spawn_cloud(
        &fixture,
        &create,
        &harness,
        &store,
        "owner-cloud-expired",
        valid_until,
    )
    .await;
    // A stored completion whose result was uncertain keeps the intent as well, also when the consent
    // has run out before the retry.
    coordinator.set_terminal_commit_uncertain_for_test();
    complete(uncertain.instance_id)
        .await
        .expect("complete task joins")
        .expect_err("the uncertain result is reported");
    let pending = cleanup_receipt(&store, uncertain.instance_id).await;
    assert_ne!(pending.status, "completed");
    assert_eq!(pending.terminal_state, "Completed");
    assert!(
        Utc::now() < valid_until,
        "the setup took longer than the consent of 120 s, so the uncertain completion was not made under a valid consent"
    );
    while Utc::now() <= valid_until {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    complete(uncertain.instance_id)
        .await
        .expect("complete task joins")
        .expect("the retry finds the stored completion");
    assert_eq!(coordinator.live_session_count(), 1);
    assert_eq!(
        lane_status(&read, &store, &uncertain.run_id, &uncertain.lane_id).await,
        ModelLaneStatus::Completed
    );
    let receipt = cleanup_receipt(&store, uncertain.instance_id).await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.terminal_state, "Completed");
    assert_eq!(receipt.reason, "completed");
    let endings = endings_of(&harness, uncertain.instance_id);
    assert!(
        matches!(
            endings.as_slice(),
            [SwarmEvent::SessionCompleted { event_id, .. }]
                if *event_id == Some(receipt.terminal_event_id)
        ),
        "{endings:?}"
    );

    let reason = "cloud_consent_expired_before_completion";
    let error = complete(expired.instance_id)
        .await
        .expect("complete task joins")
        .expect_err("the caller learns that the session did not complete");
    assert!(
        matches!(&error, SwarmError::LedgerFailed(detail) if detail.starts_with(reason)),
        "{error}"
    );
    assert_eq!(
        coordinator.live_session_count(),
        0,
        "the session ended and its slot is free"
    );
    assert_eq!(
        lane_status(&read, &store, &expired.run_id, &expired.lane_id).await,
        ModelLaneStatus::Failed
    );
    let receipt = cleanup_receipt(&store, expired.instance_id).await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.terminal_state, "Failed");
    assert_eq!(receipt.reason, reason);
    assert_eq!(receipt.exit_code, 1);
    let endings = endings_of(&harness, expired.instance_id);
    assert!(
        matches!(
            endings.as_slice(),
            [SwarmEvent::SessionFailed { error, event_id, .. }]
                if error == reason && *event_id == Some(receipt.terminal_event_id)
        ),
        "{endings:?}"
    );
    // The process itself ended normally, before the consent was judged.
    let process = process_store
        .inspect_ownership_by_process_uuid(&process_scope, receipt.process_uuid)
        .await
        .expect("inspect the ended process")
        .expect("the ended process has a ledger row");
    assert!(process.stopped_at.is_some(), "{process:?}");
    assert_eq!(process.exit_code, Some(0));
    assert_eq!(process.stop_reason.as_deref(), Some("completed"));

    flush_durable(&mut harness, "cloud completion lifecycles").await;
    drop(coordinator);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A revocation that meets an ordinary ending just before its commit does not wait for it: the fence
/// becomes durable, the late ending is refused, the lane ends by the revocation and the slot is freed.
/// The ordinary cleanup receipt survives the takeover as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_revocation_takes_over_a_held_cloud_ending() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("cloud-takeover").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    // The commit is held on purpose, so a slow disk must not use up its bounded wait.
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(60)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let coordinator = harness.coordinator.clone();
    let session = spawn_cloud(
        &fixture,
        &create,
        &harness,
        &store,
        "owner-cloud-takeover",
        Utc::now() + chrono::Duration::hours(1),
    )
    .await;
    let control = store.test_terminal_commit_control();
    control.pause_next();
    let completing = spawn_complete(&fixture, &create, &coordinator, session.instance_id);
    tokio::time::timeout(Duration::from_secs(30), control.wait_until_paused())
        .await
        .expect("the completion reaches its commit");
    let (revoked, ()) = tokio::join!(
        revoke_consent(&fixture, &coordinator, &session.consent_receipt_id),
        async {
            wait_for!(
                "the fence is durable while the ending is held",
                consent_status(&read, &store, &session).await
                    == ModelLaneCloudConsentReceiptStatus::Revoked
            );
            assert!(!completing.is_finished());
            control.release_paused();
        }
    );
    let revoked = revoked.expect("the revocation finishes the held cleanup");
    assert_cancelled_by_revocation(&storage, &session, &revoked).await;
    // The first cleanup pass reports its refused commit unless the takeover came first.
    let _ = completing.await.expect("complete task joins");
    assert_eq!(coordinator.live_session_count(), 0);
    assert_ne!(
        lane_status(&read, &store, &session.run_id, &session.lane_id).await,
        ModelLaneStatus::Completed,
        "the late ending was refused"
    );
    let receipt = cleanup_receipt(&store, session.instance_id).await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.terminal_state, "Completed");
    assert_eq!(receipt.reason, "completed");
    assert_eq!(receipt.lane_id.as_deref(), Some(session.lane_id.as_str()));
    assert_stop_written(&process_store, &process_scope, &receipt).await;

    // The same revocation can be repeated after the session is gone.
    let repeated = revoke_consent(&fixture, &coordinator, &session.consent_receipt_id)
        .await
        .expect("the revocation is repeatable");
    assert_cancelled_by_revocation(&storage, &session, &repeated).await;

    flush_durable(&mut harness, "taken-over cloud lifecycle").await;
    drop(coordinator);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A teardown that never returns cannot hold a revocation: the call ends with a retryable error, the
/// fence is durable and the other session under the consent was already cancelled. Once the teardown
/// returns, the same revocation finishes.
///
/// The database refuses a second lane under one consent, so the other session has a consent of its own
/// and only names this one in the coordinator. Its cancelled lane is therefore not proven here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_revocation_is_bounded_when_a_teardown_hangs() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("cloud-hung-teardown").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(10)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let coordinator = harness.coordinator.clone();
    let consent_end = Utc::now() + chrono::Duration::hours(1);
    let held = spawn_cloud(
        &fixture,
        &create,
        &harness,
        &store,
        "owner-cloud-hung",
        consent_end,
    )
    .await;
    let sibling = spawn_cloud(
        &fixture,
        &create,
        &harness,
        &store,
        "owner-cloud-sibling",
        consent_end,
    )
    .await;
    coordinator.set_session_consent_for_test(sibling.instance_id, &held.consent_receipt_id);
    let sibling_token = coordinator
        .session_cancel_token(sibling.instance_id)
        .expect("sibling token");
    let teardown_blocked = harness.probe.teardown_blocked.clone();
    teardown_blocked.store(true, Ordering::SeqCst);
    let control = store.test_terminal_commit_control();
    control.pause_next();
    let completing = spawn_complete(&fixture, &create, &coordinator, held.instance_id);
    tokio::time::timeout(Duration::from_secs(30), control.wait_until_paused())
        .await
        .expect("the completion reaches its commit");

    // Boxed, so that the bounded wait below consumes it and ends its borrows.
    let mut revoking = Box::pin(revoke_consent(
        &fixture,
        &coordinator,
        &held.consent_receipt_id,
    ));
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::select! {
            result = &mut revoking => panic!("the revocation cannot finish yet: {result:?}"),
            () = sibling_token.cancelled() => {}
        }
    })
    .await
    .expect("the sibling is cancelled while the held cleanup is still waited for");
    assert_eq!(
        consent_status(&read, &store, &held).await,
        ModelLaneCloudConsentReceiptStatus::Revoked
    );
    control.release_paused();
    let error = tokio::time::timeout(Duration::from_secs(60), revoking)
        .await
        .expect("the revocation is bounded")
        .expect_err("the hung cleanup is reported")
        .to_string();
    assert!(error.contains("Retry the revocation"), "{error}");
    assert!(
        error.contains("live cleanup does not match"),
        "the mismatching sibling is reported too: {error}"
    );

    // The sibling ends under its own consent.
    coordinator.set_session_consent_for_test(sibling.instance_id, &sibling.consent_receipt_id);
    teardown_blocked.store(false, Ordering::SeqCst);
    let _ = completing.await.expect("complete task joins");
    create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(coordinator
                .cancel_session(sibling.instance_id, "sibling cancelled")
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("the sibling ends");
    let revoked = revoke_consent(&fixture, &coordinator, &held.consent_receipt_id)
        .await
        .expect("the retried revocation finishes");
    assert_cancelled_by_revocation(&storage, &held, &revoked).await;
    assert_eq!(coordinator.live_session_count(), 0);
    let receipt = cleanup_receipt(&store, held.instance_id).await;
    assert_eq!(receipt.status, "completed");
    assert_stop_written(&process_store, &process_scope, &receipt).await;

    flush_durable(&mut harness, "hung cloud lifecycle").await;
    drop(coordinator);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A lane that ended before the fence is not a target any more, also while its teardown still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_revocation_skips_an_ended_cloud_lane_in_teardown() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("cloud-ended-teardown").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    // The teardown is held on purpose, so a slow disk must not use up its bounded wait.
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_teardown_timeout(Duration::from_secs(60)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let coordinator = harness.coordinator.clone();
    let session = spawn_cloud(
        &fixture,
        &create,
        &harness,
        &store,
        "owner-cloud-ended",
        Utc::now() + chrono::Duration::hours(1),
    )
    .await;
    let teardown_blocked = harness.probe.teardown_blocked.clone();
    teardown_blocked.store(true, Ordering::SeqCst);
    let completing = spawn_complete(&fixture, &create, &coordinator, session.instance_id);
    wait_for!(
        "the lane is completed while the teardown runs",
        lane_status(&read, &store, &session.run_id, &session.lane_id).await
            == ModelLaneStatus::Completed
    );
    let revoked = revoke_consent(&fixture, &coordinator, &session.consent_receipt_id)
        .await
        .expect("an ended lane is no mismatch");
    assert!(revoked.is_empty());
    assert!(!completing.is_finished());
    assert_eq!(coordinator.live_session_count(), 1);
    teardown_blocked.store(false, Ordering::SeqCst);
    completing
        .await
        .expect("complete task joins")
        .expect("the ordinary cleanup finishes");
    assert_eq!(coordinator.live_session_count(), 0);
    assert_eq!(
        lane_status(&read, &store, &session.run_id, &session.lane_id).await,
        ModelLaneStatus::Completed
    );
    let receipt = cleanup_receipt(&store, session.instance_id).await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.terminal_state, "Completed");
    assert_stop_written(&process_store, &process_scope, &receipt).await;

    flush_durable(&mut harness, "ended cloud lifecycle").await;
    drop(coordinator);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// Minimal valid engine profile for the local proof artifact. No artifact is loaded.
fn proof_engine_profile() -> EngineProfileSnapshotV1 {
    EngineProfileSnapshotV1::new(handshake_dexterity::EngineProfile {
        id: "operator-chat-profile".into(),
        revision: 1,
        model: handshake_dexterity::Model {
            id: "operator-chat-profile-model".into(),
            format: handshake_dexterity::ModelFormat::GgufQ4_0,
            content_sha256: hex::encode(LOCAL_ARTIFACT_SHA256),
            compiled_context: None,
        },
        engine: handshake_dexterity::Engine::GenieXLlamaCpp,
        device: handshake_dexterity::Device::Cpu,
        preset: handshake_dexterity::Preset {
            name: "operator-chat-profile-preset".into(),
            context_limit: 2048,
            max_tokens: 128,
            sampling: handshake_dexterity::Sampling::LlamaCpp {
                temperature: 0.7,
                top_k: 40,
                top_p: 0.95,
                min_p: 0.05,
            },
        },
    })
    .expect("valid engine profile")
}

fn profile_app_state(
    storage: &SurrealStorage,
    fixture: &AuthenticatedModelLaneFixture,
) -> handshake_core::AppState {
    let recorder = Arc::new(
        handshake_core::flight_recorder::surreal::SurrealFlightRecorder::new(storage.clone(), 7)
            .expect("in-memory recorder"),
    );
    handshake_core::AppState {
        storage: Arc::new(handshake_core::storage::surreal::SurrealDatabase::new(
            storage.clone(),
        )),
        surreal: storage.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder,
        llm_client: Arc::new(handshake_core::llm::InMemoryLlmClient::new(
            "operator-chat-profile-route".into(),
        )),
        capability_registry: fixture.capabilities.clone(),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    }
}

/// Saves `snapshot` as the current profile through the mounted route: the admission may be consumed
/// only while the profile is the current one of this workspace.
async fn register_engine_profile(
    storage: &SurrealStorage,
    fixture: &AuthenticatedModelLaneFixture,
    channel: &str,
    snapshot: &EngineProfileSnapshotV1,
) {
    use handshake_core::test_harness::crdt_workspace::diagnostics_owner::owner_request;
    let router = handshake_core::api::model_runtime_registry::engine_profile_routes(
        profile_app_state(storage, fixture),
    );
    let request = EngineProfileMutationRequestV1 {
        request_id: Uuid::now_v7(),
        reason: "operator-chat profile launch proof".into(),
        expected_registry_generation: 0,
        expected_active_generation: 0,
        mutation: EngineProfileMutationV1::Create {
            snapshot: snapshot.clone(),
        },
    };
    let registry = owner_request(
        &router,
        &format!(
            "/workspaces/{}/engine-profiles",
            fixture.identity.workspace_id
        ),
        channel,
        Some(&fixture.identity.session_token),
        Some(serde_json::to_value(&request).expect("encode profile mutation")),
        reqwest::StatusCode::OK,
    )
    .await;
    assert_eq!(registry["registry_generation"], json!(1));
}

/// Rows of `record_kind` in the ModelLane authority table, read by the test administrator.
async fn authority_rows(
    storage: &SurrealStorage,
    record_kind: &str,
) -> Vec<handshake_core::storage::surreal::ProjectedRow> {
    let inspector = storage.test_inspector();
    let table = inspector
        .table_selector("model_lane_authority")
        .await
        .expect("select ModelLane authority");
    let fields = ["aggregate_id", "run_id", "event_id", "record_json"]
        .map(|field| table.field(field).expect("ModelLane authority field"));
    inspector
        .project(
            &table,
            &fields,
            RowFilter::FieldEquals {
                field: table.field("record_kind").expect("record_kind field"),
                value: ScalarValue::from(record_kind),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("project {record_kind}: {error}"))
}

fn text<'a>(row: &'a handshake_core::storage::surreal::ProjectedRow, field: &str) -> &'a str {
    row.values[field]
        .as_str()
        .unwrap_or_else(|| panic!("{field} is text"))
}

fn stored_record(row: &handshake_core::storage::surreal::ProjectedRow) -> Value {
    serde_json::from_str(text(row, "record_json")).expect("stored record JSON")
}

/// A signed-in user's launch with an engine profile stages its admission, consumes it and attaches the
/// saved lane. Every transition reads the state row that staging created, so a state CREATE refused by
/// the database, or a wrong readback of it, stops the launch before the factory runs.
///
/// The turn itself ends after the operator prompt: the profile turn first creates its model session,
/// and the database refuses that because this test has no parent model session row. The turns that do
/// have one are `operator_chat_surreal_profile_turn_with_parent_*`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_profile_launch_admits_and_attaches_saved_lane() {
    let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel_binding_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding.token().as_bytes()))
    };
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope_bound("profile-launch", Some(&channel_binding_hash)).await;
    let snapshot = proof_engine_profile();
    register_engine_profile(&storage, &fixture, binding.token(), &snapshot).await;

    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let (catalog, _) = registered_local_catalog_for(RuntimeAdapterBinding::GenieX);
    let mut harness = build_service_durable(
        store.clone(),
        process_scope,
        RuntimeMode::Complete,
        catalog,
        process_store.clone(),
    );
    let profile_selection = OperatorChatSelection {
        engine_profile: Some(snapshot.clone()),
        engine_profile_session: Some(EngineProfileSessionDeclarationV1 {
            spawn_depth: 0,
            parameter_class: "PUnknown".into(),
            execution_mode: "SINGLE_MODEL_MULTI_ROLE".into(),
            memory_policy: "EPHEMERAL".into(),
        }),
        ..selection(
            OperatorChatLaneKind::Local,
            snapshot.profile.model.id.clone(),
            "owner-profile",
        )
    };
    let ended = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness
                .service
                .launch_scoped(&profile_selection, &fixture.identity.exact)
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("the profile turn has no parent model session here")
        .to_string();

    // The factory runs only after the staged admission was consumed.
    assert_eq!(
        harness.probe.factory_calls.load(Ordering::SeqCst),
        1,
        "the launch stopped before the factory: {ended}"
    );
    let run_id = harness.probe.run_id().expect("launched run id");
    let lane_id = harness.probe.lane_id().expect("launched lane id");

    let origins = authority_rows(&storage, "launch_admission").await;
    let [origin] = origins.as_slice() else {
        panic!(
            "one admission origin expected, found {}: {ended}",
            origins.len()
        );
    };
    assert_eq!(text(origin, "aggregate_id"), run_id);
    let origin_record = stored_record(origin);
    assert_eq!(origin_record["planned_lane_id"], json!(lane_id));
    assert_eq!(
        origin_record["engine_profile"],
        serde_json::to_value(&snapshot).expect("encode profile")
    );
    assert!(event_exists(&storage, text(origin, "event_id")).await);
    let audits = authority_rows(&storage, "selection_audit").await;
    assert_eq!(audits.len(), 1, "one selection audit: {ended}");
    assert_eq!(text(&audits[0], "run_id"), run_id);
    assert!(event_exists(&storage, text(&audits[0], "event_id")).await);

    // What the product returned from staging (generation 1, "staged") is the preimage of the next
    // transition, which the database accepted against the stored state row.
    let mut transitions = authority_rows(&storage, "launch_admission_transition").await;
    transitions.sort_by_key(|row| text(row, "aggregate_id").to_owned());
    let recorded = transitions
        .iter()
        .map(|row| {
            let record = stored_record(row);
            (
                text(row, "aggregate_id").to_owned(),
                record["before"].clone(),
                record["after"].clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        recorded,
        vec![
            (
                format!("{run_id}:2"),
                json!({"generation": 1, "status": "staged"}),
                json!({"generation": 2, "status": "consumed"}),
            ),
            (
                format!("{run_id}:3"),
                json!({"generation": 2, "status": "consumed"}),
                json!({"generation": 3, "status": "runtime_attached"}),
            ),
        ],
        "admission transitions: {ended}"
    );
    for transition in &transitions {
        assert!(event_exists(&storage, text(transition, "event_id")).await);
    }
    let attached_event = stored_record(&transitions[1])["attached_lane_event_id"]
        .as_str()
        .expect("attached lane event id")
        .to_owned();
    assert!(event_exists(&storage, &attached_event).await);

    let inspector = storage.test_inspector();
    let state_table = inspector
        .table_selector("model_lane_profile_admission_state")
        .await
        .expect("select admission state");
    let state_fields = ["origin_id", "generation", "status", "receipt_id"]
        .map(|field| state_table.field(field).expect("admission state field"));
    let states = inspector
        .project(&state_table, &state_fields, RowFilter::All)
        .await
        .expect("project admission state");
    let [state] = states.as_slice() else {
        panic!("one admission state row expected, found {}", states.len());
    };
    let origin_key = origin.record_id.key_string().expect("origin record key");
    assert_eq!(state.record_id.key_string(), Some(origin_key));
    assert!(text(state, "origin_id").contains(origin_key));
    assert_eq!(state.values["generation"], json!(3));
    assert_eq!(state.values["status"], json!("runtime_attached"));
    assert!(text(state, "receipt_id").contains(text(&transitions[1], "event_id")));

    // The lane is saved under the same run and profile, and its session has ended.
    let replay = read
        .run(store.replay_run(&run_id))
        .await
        .expect("replay the profile run");
    assert_eq!(replay.run.engine_profile.as_ref(), Some(&snapshot));
    let lane = replay
        .lanes
        .iter()
        .find(|lane| lane.lane_id == lane_id)
        .expect("the profile lane is saved");
    assert_eq!(lane.engine_profile.as_ref(), Some(&snapshot));
    assert!(lane.process_ownership_ref.is_some());
    assert_eq!(lane.status, ModelLaneStatus::Cancelled, "{ended}");
    assert_eq!(harness.coordinator.live_session_count(), 0, "{ended}");
    assert!(
        replay
            .messages
            .iter()
            .map(|message| &message.diagnostic_payload)
            .any(|payload| payload["turn_role"] == json!("operator")
                && payload["capture"]["text"] == json!(profile_selection.prompt)),
        "the operator prompt is recorded: {ended}"
    );

    // The turn failed on its missing parent session and on nothing before it. Both the cleanup and
    // the returned error keep that cause: there is no model session to close.
    let receipt = cleanup_receipt(
        &store,
        harness.probe.instance_id().expect("profile instance id"),
    )
    .await;
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.lane_id.as_deref(), Some(lane_id.as_str()));
    let missing_parent = |text: &str| {
        text.contains(&profile_selection.parent_session_id) && text.contains("parent_session_id")
    };
    assert!(
        receipt
            .reason
            .starts_with("operator-chat capture failed: operator chat selection invalid: ")
            && missing_parent(&receipt.reason),
        "{}",
        receipt.reason
    );
    assert!(missing_parent(&ended), "{ended}");

    flush_durable(&mut harness, "profile-launch process lifecycle").await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// Red when a profile launch whose factory fails leaves its admission consumed, or closes it with another
/// status than "failed".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_profile_launch_closes_the_admission_of_a_failed_factory() {
    let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel_binding_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding.token().as_bytes()))
    };
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope_bound("profile-factory-fails", Some(&channel_binding_hash)).await;
    let snapshot = proof_engine_profile();
    register_engine_profile(&storage, &fixture, binding.token(), &snapshot).await;

    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let (catalog, _) = registered_local_catalog_for(RuntimeAdapterBinding::GenieX);
    let mut harness = build_service_durable(
        store.clone(),
        process_scope,
        RuntimeMode::Complete,
        catalog,
        process_store.clone(),
    );
    harness.probe.create_fails.store(true, Ordering::SeqCst);
    let profile_selection = OperatorChatSelection {
        engine_profile: Some(snapshot.clone()),
        engine_profile_session: Some(EngineProfileSessionDeclarationV1 {
            spawn_depth: 0,
            parameter_class: "PUnknown".into(),
            execution_mode: "SINGLE_MODEL_MULTI_ROLE".into(),
            memory_policy: "EPHEMERAL".into(),
        }),
        ..selection(
            OperatorChatLaneKind::Local,
            snapshot.profile.model.id.clone(),
            "owner-profile-factory",
        )
    };
    let failure = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness
                .service
                .launch_scoped(&profile_selection, &fixture.identity.exact)
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("the factory of the launch fails")
        .to_string();
    assert!(failure.contains(FACTORY_FAILURE), "{failure}");
    assert!(
        !failure.contains("was not recorded"),
        "the failed lane is recorded: {failure}"
    );
    assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.coordinator.live_session_count(), 0);

    let origins = authority_rows(&storage, "launch_admission").await;
    assert_eq!(origins.len(), 1, "one admission: {failure}");
    let run_id = text(&origins[0], "aggregate_id").to_owned();
    let mut transitions = authority_rows(&storage, "launch_admission_transition").await;
    transitions.sort_by_key(|row| text(row, "aggregate_id").to_owned());
    let recorded = transitions
        .iter()
        .map(|row| {
            let record = stored_record(row);
            (
                text(row, "aggregate_id").to_owned(),
                record["before"].clone(),
                record["after"].clone(),
                record["attached_lane_event_id"].clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        recorded,
        vec![
            (
                format!("{run_id}:2"),
                json!({"generation": 1, "status": "staged"}),
                json!({"generation": 2, "status": "consumed"}),
                Value::Null,
            ),
            (
                format!("{run_id}:3"),
                json!({"generation": 2, "status": "consumed"}),
                json!({"generation": 3, "status": "failed"}),
                Value::Null,
            ),
        ],
        "admission transitions: {failure}"
    );

    let inspector = storage.test_inspector();
    let state_table = inspector
        .table_selector("model_lane_profile_admission_state")
        .await
        .expect("select admission state");
    let state_fields = ["generation", "status", "receipt_id"]
        .map(|field| state_table.field(field).expect("admission state field"));
    let states = inspector
        .project(&state_table, &state_fields, RowFilter::All)
        .await
        .expect("project admission state");
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].values["generation"], json!(3));
    assert_eq!(states[0].values["status"], json!("failed"));
    assert!(text(&states[0], "receipt_id").contains(text(&transitions[1], "event_id")));

    let replay = read
        .run(store.replay_run(&run_id))
        .await
        .expect("replay the failed profile run");
    assert_eq!(replay.lanes.len(), 1);
    assert_eq!(replay.lanes[0].status, ModelLaneStatus::Failed);

    flush_durable(&mut harness, "profile-factory-fails process lifecycle").await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// Save an active model session bound to a job of the fixture's workspace. The job is what lets the
/// fixture's user, and nobody else, read the session.
async fn create_job_session(
    storage: &SurrealStorage,
    fixture: &AuthenticatedModelLaneFixture,
    session_id: &str,
    parent_session_id: Option<&str>,
) -> ModelSession {
    create_workspace_session(storage, &fixture.identity.workspace_id, session_id, parent_session_id).await
}

async fn create_workspace_session(
    storage: &SurrealStorage,
    workspace_id: &str,
    session_id: &str,
    parent_session_id: Option<&str>,
) -> ModelSession {
    let database = SurrealDatabase::new(storage.clone());
    let job = database
        .create_ai_job(NewAiJob {
            trace_id: Uuid::now_v7(),
            job_kind: JobKind::MicroTaskExecution,
            protocol_id: "micro_task_executor_v1".to_owned(),
            profile_id: "micro_task_executor_v1".to_owned(),
            capability_profile_id: "Coder".to_owned(),
            access_mode: AccessMode::AnalysisOnly,
            safety_mode: SafetyMode::Normal,
            entity_refs: vec![EntityRef {
                entity_id: workspace_id.to_owned(),
                entity_kind: "workspace".to_owned(),
            }],
            planned_operations: Vec::new(),
            status_reason: "queued".to_owned(),
            metrics: JobMetrics::zero(),
            job_inputs: None,
        })
        .await
        .expect("create the session's job");
    database
        .upsert_model_session(NewModelSession {
            engine_profile_binding: None,
            session_id: session_id.to_owned(),
            parent_session_id: parent_session_id.map(str::to_owned),
            spawn_depth: i32::from(parent_session_id.is_some()),
            state: ModelSessionState::Active,
            model_id: "operator-chat-test-model".to_owned(),
            backend: "embedded".to_owned(),
            parameter_class: "standard".to_owned(),
            role: "CODER".to_owned(),
            wp_id: Some(WP_ID.to_owned()),
            mt_id: Some(MT_ID.to_owned()),
            work_profile_id: None,
            execution_mode: "delegated".to_owned(),
            memory_policy: "SESSION_SCOPED".to_owned(),
            consent_receipt_id: None,
            capability_grants: Vec::new(),
            capability_token_ids: None,
            job_id: Some(job.job_id),
            checkpoint_artifact_id: None,
            last_checkpoint_at: None,
            checkpoint_count: 0,
            agent: None,
            purpose: None,
        })
        .await
        .expect("create the model session")
}

/// One profile turn whose parent model session exists. `mode` decides how its generation ends; with
/// `WaitForCancellation` only the end of its lifetime ends it. With `caller_leaves` the caller goes away while it
/// generates, and the model answers only afterwards. The proof runtime stands in for the native worker.
async fn profile_turn_with_parent_session(label: &str, mode: RuntimeMode, caller_leaves: bool) {
    let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel_binding_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding.token().as_bytes()))
    };
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope_bound(label, Some(&channel_binding_hash)).await;
    let snapshot = proof_engine_profile();
    register_engine_profile(&storage, &fixture, binding.token(), &snapshot).await;
    let profile_selection = OperatorChatSelection {
        engine_profile: Some(snapshot.clone()),
        engine_profile_session: Some(EngineProfileSessionDeclarationV1 {
            spawn_depth: 0,
            parameter_class: "PUnknown".into(),
            execution_mode: "SINGLE_MODEL_MULTI_ROLE".into(),
            memory_policy: "EPHEMERAL".into(),
        }),
        ..selection(
            OperatorChatLaneKind::Local,
            snapshot.profile.model.id.clone(),
            "owner-profile",
        )
    };
    create_job_session(&storage, &fixture, &profile_selection.parent_session_id, None).await;

    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let parent = read
        .run(async {
            Ok(SurrealDatabase::new(storage.clone())
                .get_model_session(&profile_selection.parent_session_id)
                .await)
        })
        .await
        .expect("authenticate Workspace Read")
        .expect("the signed-in user reads the parent model session");
    assert_eq!(parent.session_id, profile_selection.parent_session_id);

    let (catalog, _) = registered_local_catalog_for(RuntimeAdapterBinding::GenieX);
    let config = SwarmConfig::new(RunBudget::defaulted(8));
    let mut harness = build_service_durable_configured(
        match mode {
            RuntimeMode::WaitForCancellation => config.with_lease_ttl(Duration::from_secs(20)),
            RuntimeMode::Complete | RuntimeMode::FailAfterPrefix => config,
        },
        store.clone(),
        process_scope.clone(),
        mode,
        catalog,
        process_store.clone(),
    );
    harness.probe.answer_held.store(caller_leaves, Ordering::SeqCst);
    let idle = Arc::strong_count(&harness.coordinator);
    let turn = create.run_with_configured_registry(fixture.capabilities.clone(), async {
        Ok(harness
            .service
            .launch_scoped(&profile_selection, &fixture.identity.exact)
            .await)
    });
    let outcome = if caller_leaves {
        // The server drops the request of a client that disconnects.
        tokio::select! {
            outcome = turn => outcome.map(Some),
            () = async {
                wait_for!(
                    "the profile turn generates",
                    harness.probe.instance_id().is_some_and(|instance_id| {
                        harness.coordinator.session_state(instance_id) == Some(SwarmSessionState::Generating)
                    })
                )
            } => Ok(None),
        }
    } else {
        turn.await.map(Some)
    }
    .expect("authenticate Workspace Create");
    assert_eq!(outcome.is_none(), caller_leaves, "nobody waits for the turn of a caller that left");
    harness.probe.answer_held.store(false, Ordering::SeqCst);
    wait_for!(
        "the launch is over",
        Arc::strong_count(&harness.coordinator) == idle
    );

    let (state, reason, lane_status) = match mode {
        RuntimeMode::Complete => {
            if let Some(outcome) = outcome {
                let launched = outcome.expect("the profile turn completes and closes its model session");
                assert_eq!(launched.captured_message_count, 1);
            }
            (
                ModelSessionState::Completed,
                "completed",
                ModelLaneStatus::Completed,
            )
        }
        RuntimeMode::FailAfterPrefix => {
            let error = outcome
                .expect("the caller waits for this turn")
                .expect_err("the generation of this turn fails")
                .to_string();
            assert!(
                error.contains("deterministic operator-chat stream failure"),
                "the turn's own error is returned: {error}"
            );
            (
                ModelSessionState::Failed,
                "ordinary profile invocation failed",
                ModelLaneStatus::Cancelled,
            )
        }
        RuntimeMode::WaitForCancellation => (
            ModelSessionState::Failed,
            "ordinary profile invocation failed",
            ModelLaneStatus::Cancelled,
        ),
    };

    // Read by the test administrator: the row, not what the caller may see of it.
    let instance_id = harness.probe.instance_id().expect("profile instance id");
    let session = SurrealDatabase::new(storage.clone())
        .get_model_session(&format!("swarm-session:{instance_id}"))
        .await
        .expect("the profile turn created its model session");
    assert_eq!(
        session.parent_session_id.as_deref(),
        Some(profile_selection.parent_session_id.as_str())
    );
    assert_eq!(session.state, state);
    assert_eq!(session.close_reason.as_deref(), Some(reason));
    assert_eq!(
        session.closed_by_actor,
        Some(format!(
            "principal://{}",
            fixture.identity.exact.actor_principal_id.as_uuid()
        ))
    );
    assert!(session.closed_at.is_some());

    // The session ended too, after its model session was closed.
    let run_id = harness.probe.run_id().expect("launched run id");
    let lane_id = harness.probe.lane_id().expect("launched lane id");
    let replay = read
        .run(store.replay_run(&run_id))
        .await
        .expect("replay the profile run");
    let lane = replay
        .lanes
        .iter()
        .find(|lane| lane.lane_id == lane_id)
        .expect("the profile lane is saved");
    assert_eq!(lane.status, lane_status);
    if matches!(mode, RuntimeMode::Complete) {
        assert_eq!(replay.messages.len(), 2, "the prompt and the answer are stored");
    }
    let bound_lane_event = session
        .engine_profile_binding
        .as_ref()
        .expect("the model session keeps its profile binding")
        .lane_event_id
        .clone();
    assert_ne!(
        bound_lane_event, lane.event_ledger_event_id,
        "ending the session replaced the launch event the close depends on"
    );

    // The ended run still takes a recovery checkpoint.
    let head = create
        .run(store.test_recovery_run_high_watermark(&run_id))
        .await
        .expect("event watermark of the ended profile run");
    let checkpoint = create
        .run(store.record_recovery_checkpoint(NewModelLaneRecoveryCheckpoint {
            checkpoint_id: format!("checkpoint-{label}"),
            run_id: run_id.clone(),
            lane_id: Some(lane_id.clone()),
            session_id: lane.session_id.clone(),
            model_session_id: lane.model_session_id.clone(),
            lane_status: lane.status.clone(),
            checkpoint_status: ModelLaneRecoveryStatus::Checkpointed,
            last_event_ledger_seq: head,
            last_message_id: None,
            open_payload_refs: Vec::new(),
            lease_id: None,
            idempotency_scope: format!("recovery:{run_id}"),
            recovery_state: lane.recovery_state.clone(),
            recovery_event_ref: None,
            event_ledger_stream_id: lane.event_ledger_stream_id.clone(),
            work_packet_id: WP_ID.to_owned(),
            micro_task_id: MT_ID.to_owned(),
            task_board_id: lane.task_board_id.clone().expect("the lane names its task board"),
            owner_session: lane.owner_session.clone(),
            idempotency_key: format!("idem-checkpoint-{label}"),
            created_at_utc: Utc::now().to_rfc3339(),
            recovery_hint_ref: None,
            diagnostic_payload: json!({"authority": "kernel_event_ledger"}),
        }))
        .await
        .expect("checkpoint the ended profile run");
    assert_eq!(checkpoint.lane_status, lane_status);
    assert_eq!(checkpoint.last_event_ledger_seq, head);
    assert_eq!(harness.coordinator.live_session_count(), 0);
    assert_session_ended_once(&harness, &store, &process_store, &process_scope, instance_id).await;

    flush_durable(&mut harness, "profile turn process lifecycle").await;
    assert_folder_is_free(&fixture, &create, &store, &process_store, &process_scope).await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A successful profile launch is reported as successful and leaves a completed model session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_profile_turn_with_parent_completes_and_closes_model_session() {
    profile_turn_with_parent_session("profile-turn-complete", RuntimeMode::Complete, false).await;
}

/// A failed profile turn returns its own error and leaves a failed, closed model session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_profile_turn_with_parent_failure_closes_model_session() {
    profile_turn_with_parent_session("profile-turn-failure", RuntimeMode::FailAfterPrefix, false).await;
}

/// A profile turn whose caller goes away runs to its own end: its answer is stored and its model session completed.
/// This is the local chat of the native app, which stops waiting long before a slow model has answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_profile_turn_goes_on_without_its_caller_and_stores_its_answer() {
    profile_turn_with_parent_session("profile-turn-goes-on", RuntimeMode::Complete, true).await;
}

/// A profile turn whose caller went away and whose lifetime is over ends its session and leaves a failed, closed
/// model session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_profile_turn_without_its_caller_ends_and_closes_model_session() {
    profile_turn_with_parent_session("profile-turn-gone", RuntimeMode::WaitForCancellation, true).await;
}

/// The session was torn down once, reported one end, and its process has its STOP.
async fn assert_session_ended_once(
    harness: &DurableServiceHarness,
    store: &ModelLaneStore,
    process_store: &SurrealProcessLedgerStore,
    process_scope: &ReclaimResourceScope,
    instance_id: ModelInstanceId,
) {
    assert_eq!(harness.probe.teardown_calls.load(Ordering::SeqCst), 1);
    let endings = endings_of(harness, instance_id);
    assert_eq!(endings.len(), 1, "{endings:?}");
    let receipt = cleanup_receipt(store, instance_id).await;
    assert_eq!(receipt.status, "completed");
    assert_stop_written(process_store, process_scope, &receipt).await;
}

/// The next launch in the folder of these tests is accepted and ends normally.
async fn assert_folder_is_free(
    fixture: &AuthenticatedModelLaneFixture,
    create: &AuthenticatedModelLaneTestOperation,
    store: &ModelLaneStore,
    process_store: &Arc<SurrealProcessLedgerStore>,
    process_scope: &ReclaimResourceScope,
) {
    let mut next = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let launched = launch_authenticated(
        fixture,
        create,
        &next.service,
        &selection(OperatorChatLaneKind::Cli, "gpt-5-codex", "owner-next"),
    )
    .await
    .expect("the folder is free for the next launch");
    assert_eq!(launched.captured_message_count, 1);
    assert_eq!(next.coordinator.live_session_count(), 0);
    let instance_id = next.probe.instance_id().expect("next instance id");
    assert_session_ended_once(&next, store, process_store, process_scope, instance_id).await;
    flush_durable(&mut next, "next process lifecycle").await;
}

/// A launch whose caller goes away goes on as if the caller were there, wherever it is: while its lane is saved, while
/// it generates, and while it stores the last output. The answer is stored, the lane is completed, the session ends
/// once, and its slot and folder are free. Until then a second launch in the folder is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_launch_goes_on_without_its_caller_and_stores_its_answer() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("caller-gone-answer").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    for stretch in ["lane-save", "generation", "last-output"] {
        let mut harness = build_service_durable(
            store.clone(),
            process_scope.clone(),
            RuntimeMode::Complete,
            ModelCatalog::empty(),
            process_store.clone(),
        );
        let idle = Arc::strong_count(&harness.coordinator);
        let (arrived, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        match stretch {
            "lane-save" => harness
                .coordinator
                .set_lane_save_fault_for_test(LaneSaveFaultForTest::Pause {
                    arrived: arrived.clone(),
                    release: release.clone(),
                }),
            "generation" => harness.probe.answer_held.store(true, Ordering::SeqCst),
            _ => {
                harness.probe.open_prefix.store(true, Ordering::SeqCst);
                harness.recorder.hold_model_activity.store(true, Ordering::SeqCst);
            }
        }
        let launch = spawn_launch(
            &fixture,
            &create,
            &harness.service,
            &format!("owner-goes-on-{stretch}"),
        );
        let state = || {
            harness
                .probe
                .instance_id()
                .and_then(|instance_id| harness.coordinator.session_state(instance_id))
        };
        match stretch {
            "lane-save" => tokio::time::timeout(Duration::from_secs(30), arrived.notified())
                .await
                .expect("the launch reaches the lane save"),
            "generation" => wait_for!(
                "the launch generates",
                state() == Some(SwarmSessionState::Generating)
            ),
            _ => wait_for!(
                "the launch stores the last output",
                harness.recorder.model_activity_held.load(Ordering::SeqCst)
            ),
        }
        launch.abort();
        assert!(launch.await.expect_err("the caller went away").is_cancelled());

        let instance_id = harness.probe.instance_id().expect("launched instance id");
        let run_id = harness.probe.run_id().expect("launched run id");
        let lane_id = harness.probe.lane_id().expect("launched lane id");
        let refused = launch_authenticated(
            &fixture,
            &create,
            &harness.service,
            &selection(OperatorChatLaneKind::Cli, "gpt-5-codex", "owner-second"),
        )
        .await
        .expect_err("the folder is still in use");
        assert!(
            matches!(
                refused,
                OperatorChatError::Swarm(SwarmError::CheckoutLeaseConflict { .. })
            ),
            "{stretch}: {refused}"
        );
        assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), 1, "{stretch}");

        release.notify_one();
        harness.probe.answer_held.store(false, Ordering::SeqCst);
        harness.recorder.hold_model_activity.store(false, Ordering::SeqCst);
        wait_for!(
            "the launch is over",
            Arc::strong_count(&harness.coordinator) == idle
        );

        assert_eq!(harness.coordinator.live_session_count(), 0, "{stretch}");
        assert_session_ended_once(&harness, &store, &process_store, &process_scope, instance_id).await;
        assert_eq!(
            lane_status(&read, &store, &run_id, &lane_id).await,
            ModelLaneStatus::Completed,
            "{stretch}"
        );
        // What the pane reads for a run: the prompt and the answer, which repeats it.
        let transcript = read
            .run(async { Ok(harness.service.fetch_transcript(&run_id).await) })
            .await
            .expect("authenticate Workspace Read")
            .expect("read the transcript of the launch");
        assert_eq!(transcript.len(), 2, "{stretch}");
        flush_durable(&mut harness, "unattended process lifecycle").await;
        assert_folder_is_free(&fixture, &create, &store, &process_store, &process_scope).await;
    }
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// Another login of the same person in the same workspace.
async fn sign_in_again(fixture: &AuthenticatedModelLaneFixture) -> AuthenticatedModelLaneFixture {
    let identity = &fixture.identity;
    let session = fixture
        .storage
        .issue_authenticated_session(
            &identity.account_id,
            &identity.principal_id,
            &identity.access_space_id,
            Some(&identity.channel_binding_hash),
            Duration::from_secs(3600),
        )
        .await
        .expect("sign in again");
    let scope = identity.scope.clone().with_session(AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&session.session_id).expect("session UUID"),
    ));
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("exact scope");
    fixture
        .lifecycle
        .register_active(exact.clone())
        .expect("register the new login");
    AuthenticatedModelLaneFixture {
        storage: fixture.storage.clone(),
        lifecycle: fixture.lifecycle.clone(),
        capabilities: fixture.capabilities.clone(),
        identity: AuthenticatedModelLaneIdentity {
            scope,
            exact,
            session_id: session.session_id.clone(),
            session_token: session.token.clone(),
            ..identity.clone()
        },
    }
}

/// The stored status of one lane, read as root, because its login has ended.
async fn stored_lane_status(storage: &SurrealStorage, lane_id: &str) -> Value {
    let inspector = storage.test_inspector();
    let table = inspector
        .table_selector("model_lane_authority")
        .await
        .expect("select ModelLane authority");
    let rows = inspector
        .project(
            &table,
            &[table.field("record_json").expect("record_json field")],
            RowFilter::FieldEquals {
                field: table.field("aggregate_id").expect("aggregate_id field"),
                value: ScalarValue::from(lane_id),
            },
        )
        .await
        .expect("read the lane");
    assert_eq!(rows.len(), 1, "one row of the lane");
    let lane: Value = serde_json::from_str(rows[0].values["record_json"].as_str().expect("record text"))
        .expect("record JSON");
    lane["status"].clone()
}

/// Where a logout meets a launch.
#[derive(Clone, Copy, PartialEq)]
enum LogoutDuring {
    GenerationWithoutCaller,
    GenerationWithCaller,
    /// The answer is stored, and no check of the access falls between the logout and the end of the launch.
    Completion,
}

/// A real logout ends the launch: its process gets its STOP, and its session, slot and folder are free. The end of its
/// lane cannot be stored under that login, so the lane stays open. The same person signs in again and launches in
/// the same folder, while the first backend still runs.
async fn launch_ends_with_its_login(label: &str, during: LogoutDuring) {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope(label).await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let completes = during == LogoutDuring::Completion;
    let config = SwarmConfig::new(RunBudget::defaulted(8));
    let (config, mode) = if completes {
        let never = Duration::from_secs(3600);
        (config.with_launch_access_check(never), RuntimeMode::Complete)
    } else {
        (config, RuntimeMode::WaitForCancellation)
    };
    let mut harness = build_service_durable_configured(
        config,
        store.clone(),
        process_scope.clone(),
        mode,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    // Holds the launch after it has stored the last output.
    harness.probe.open_prefix.store(completes, Ordering::SeqCst);
    harness.recorder.hold_model_activity.store(completes, Ordering::SeqCst);
    let idle = Arc::strong_count(&harness.coordinator);
    let free_slots = harness.coordinator.remaining().concurrency_permits_available;
    let launch = spawn_launch(&fixture, &create, &harness.service, "owner-logged-out");
    let state = || {
        harness
            .probe
            .instance_id()
            .and_then(|instance_id| harness.coordinator.session_state(instance_id))
    };
    if completes {
        wait_for!(
            "the launch stores the last output",
            harness.recorder.model_activity_held.load(Ordering::SeqCst)
        );
        assert_eq!(state(), Some(SwarmSessionState::Ready), "the generation has ended");
    } else {
        wait_for!(
            "the launch generates",
            state() == Some(SwarmSessionState::Generating)
        );
    }
    let waiting = if during == LogoutDuring::GenerationWithoutCaller {
        launch.abort();
        assert!(launch.await.expect_err("the caller went away").is_cancelled());
        // One check of the access is over by then, and the launch goes on.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(state(), Some(SwarmSessionState::Generating));
        None
    } else {
        Some(launch)
    };

    tokio::time::timeout(
        Duration::from_secs(30),
        storage.revoke_session(&fixture.identity.session_id),
    )
    .await
    .expect("a logout does not wait for the launch")
    .expect("log out");
    harness.recorder.hold_model_activity.store(false, Ordering::SeqCst);
    if let Some(launch) = waiting {
        tokio::time::timeout(Duration::from_secs(60), launch)
            .await
            .expect("the launch ends with its login")
            .expect("the launch task joins")
            .expect_err("a launch whose login has ended does not succeed");
    }
    wait_for!(
        "the launch is over",
        Arc::strong_count(&harness.coordinator) == idle
    );

    assert_eq!(harness.coordinator.live_session_count(), 0);
    assert_eq!(
        harness.coordinator.remaining().concurrency_permits_available,
        free_slots
    );
    assert_eq!(harness.probe.teardown_calls.load(Ordering::SeqCst), 1);
    let instance_id = harness.probe.instance_id().expect("launched instance id");
    let endings = endings_of(&harness, instance_id);
    assert_eq!(endings.len(), 1, "{endings:?}");
    let process = process_store
        .inspect_ownership_by_process_uuid(
            &process_scope,
            harness.probe.process_uuid().expect("launched process id"),
        )
        .await
        .expect("inspect the ended process")
        .expect("the ended process has a ledger row");
    assert!(process.stopped_at.is_some(), "{process:?}");
    let reason = process.stop_reason.as_deref().unwrap_or_default();
    if completes {
        assert_eq!((process.exit_code, reason), (Some(0), "completed"));
    } else {
        assert_eq!(process.exit_code, Some(-1));
        assert!(reason.starts_with("operator-chat capture failed: "), "{reason}");
    }
    let lane_id = harness.probe.lane_id().expect("launched lane id");
    assert_eq!(stored_lane_status(&storage, &lane_id).await, json!("ready"));

    let again = sign_in_again(&fixture).await;
    let store_again = again.store();
    let create_again = again
        .workspace_create()
        .await
        .expect("authorize workspace Create for the new login");
    let scope_again = self::process_scope(&again.identity.scope);
    assert_folder_is_free(&again, &create_again, &store_again, &process_store, &scope_again).await;
    flush_durable(&mut harness, "logged-out process lifecycle").await;
    drop(harness);
    drop((store, store_again));
    drop(process_store);
    drop((create, create_again));
    drop((fixture, again));
    cleanup_scope(isolated, storage).await;
}

/// Long before the lifetime of the launch is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_launch_without_its_caller_stops_when_its_login_is_withdrawn() {
    launch_ends_with_its_login("caller-gone-revoked", LogoutDuring::GenerationWithoutCaller).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_launch_with_its_caller_stops_when_its_login_is_withdrawn() {
    launch_ends_with_its_login("caller-waits-revoked", LogoutDuring::GenerationWithCaller).await;
}

/// The launch can then not store its own completion. Red when it does not ask once more after its end: the session then
/// keeps its slot and its folder until the backend ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_launch_whose_login_ends_while_it_completes_frees_its_folder() {
    launch_ends_with_its_login("completion-revoked", LogoutDuring::Completion).await;
}

/// The lifetime of a launch without a profile counts from the end of the loading. Red when it counts from the beginning:
/// this launch would then be ended after 15 s, although its session is only 5 s old.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_slow_loading_takes_nothing_from_the_time_to_answer() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("caller-gone-slow-load").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    let mut harness = build_service_durable_configured(
        SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_secs(15)),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    harness.probe.load_held.store(true, Ordering::SeqCst);
    harness.probe.answer_held.store(true, Ordering::SeqCst);
    let launch = spawn_launch(&fixture, &create, &harness.service, "owner-slow-load");
    wait_for!(
        "the model loads",
        harness.probe.factory_calls.load(Ordering::SeqCst) == 1
    );
    let loading = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(10)).await;
    harness.probe.load_held.store(false, Ordering::SeqCst);
    let state = || {
        harness
            .probe
            .instance_id()
            .and_then(|instance_id| harness.coordinator.session_state(instance_id))
    };
    wait_for!(
        "the launch generates",
        state() == Some(SwarmSessionState::Generating)
    );
    launch.abort();
    assert!(launch.await.expect_err("the caller went away").is_cancelled());
    tokio::time::sleep_until(loading + Duration::from_secs(17)).await;
    assert_eq!(state(), Some(SwarmSessionState::Generating));

    harness.probe.answer_held.store(false, Ordering::SeqCst);
    wait_for!("the launch is over", state().is_none());
    let run_id = harness.probe.run_id().expect("launched run id");
    let lane_id = harness.probe.lane_id().expect("launched lane id");
    assert_eq!(
        lane_status(&read, &store, &run_id, &lane_id).await,
        ModelLaneStatus::Completed
    );
    flush_durable(&mut harness, "slow load process lifecycle").await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// Its lifetime is over at once, so nothing but its caller keeps such a launch going.
fn without_lifetime() -> SwarmConfig {
    SwarmConfig::new(RunBudget::defaulted(8)).with_lease_ttl(Duration::from_millis(1))
}

/// A launch whose lifetime is over when its caller goes away ends its session once and frees its slot and its
/// folder, wherever it is: while its lane is saved, also when the save outlasts the first limit of 5 s, while it
/// generates, also with a provider that ignores the cancellation, and while it stores the last output of a
/// generation that has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_launch_without_its_caller_ends_its_session_once() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("caller-gone").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let read = fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read");
    for (stretch, mode) in [
        ("lane-save", RuntimeMode::Complete),
        ("slow-lane-save", RuntimeMode::Complete),
        ("generation", RuntimeMode::WaitForCancellation),
        ("deaf-provider", RuntimeMode::WaitForCancellation),
        ("last-output", RuntimeMode::Complete),
    ] {
        let mut harness = build_service_durable_configured(
            without_lifetime(),
            store.clone(),
            process_scope.clone(),
            mode,
            ModelCatalog::empty(),
            process_store.clone(),
        );
        let idle = Arc::strong_count(&harness.coordinator);
        let (arrived, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        match stretch {
            "lane-save" | "slow-lane-save" => harness
                .coordinator
                .set_lane_save_fault_for_test(LaneSaveFaultForTest::Pause {
                    arrived: arrived.clone(),
                    release: release.clone(),
                }),
            "deaf-provider" => harness.probe.ignores_cancellation.store(true, Ordering::SeqCst),
            "last-output" => {
                harness.probe.open_prefix.store(true, Ordering::SeqCst);
                harness.recorder.hold_model_activity.store(true, Ordering::SeqCst);
            }
            _ => {}
        }
        let owner = format!("owner-gone-{stretch}");
        let launch = spawn_launch(&fixture, &create, &harness.service, &owner);
        let state = || {
            harness
                .probe
                .instance_id()
                .and_then(|instance_id| harness.coordinator.session_state(instance_id))
        };
        match stretch {
            "lane-save" | "slow-lane-save" => {
                tokio::time::timeout(Duration::from_secs(30), arrived.notified())
                    .await
                    .expect("the launch reaches the lane save");
                assert_eq!(state(), Some(SwarmSessionState::Loading));
            }
            "last-output" => {
                wait_for!(
                    "the launch stores the last output",
                    harness.recorder.model_activity_held.load(Ordering::SeqCst)
                );
                assert_eq!(state(), Some(SwarmSessionState::Ready), "the generation has ended");
            }
            _ => wait_for!(
                "the launch generates",
                state() == Some(SwarmSessionState::Generating)
            ),
        }

        launch.abort();
        assert!(launch.await.expect_err("the caller went away").is_cancelled());
        if stretch == "slow-lane-save" {
            // The session is cancelled from beside the launch after 5 s, and that end waits for the save.
            tokio::time::sleep(Duration::from_secs(7)).await;
            assert_eq!(state(), Some(SwarmSessionState::Cancelling));
        }
        release.notify_one();
        harness.recorder.hold_model_activity.store(false, Ordering::SeqCst);
        wait_for!(
            "the launch is over",
            Arc::strong_count(&harness.coordinator) == idle
        );

        assert_eq!(harness.coordinator.live_session_count(), 0, "{stretch}");
        let instance_id = harness.probe.instance_id().expect("launched instance id");
        assert_session_ended_once(&harness, &store, &process_store, &process_scope, instance_id).await;
        let run_id = harness.probe.run_id().expect("launched run id");
        let lane_id = harness.probe.lane_id().expect("launched lane id");
        assert_eq!(
            lane_status(&read, &store, &run_id, &lane_id).await,
            ModelLaneStatus::Cancelled,
            "{stretch}"
        );
        flush_durable(&mut harness, "abandoned process lifecycle").await;
        assert_folder_is_free(&fixture, &create, &store, &process_store, &process_scope).await;
    }
    drop(store);
    drop(process_store);
    drop(create);
    drop(read);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// The lifetime of the launch is over when its caller goes away. The session is registered only after the first
/// limit of 5 s, when it was already cancelled in vain, and its lane save never finishes. The launch is dropped,
/// and its session still ends once, without a lane.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_session_registered_after_its_launch_was_abandoned_ends_once() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("late-session").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let mut harness = build_service_durable_configured(
        without_lifetime(),
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let idle = Arc::strong_count(&harness.coordinator);
    let notify = || Arc::new(tokio::sync::Notify::new());
    let (starting, start) = (notify(), notify());
    let (saving, never) = (notify(), notify());
    // This pause holds the next start of any session, before it can be seen or cancelled.
    harness
        .coordinator
        .set_routing_before_pending_registration_pause_for_test(starting.clone(), start.clone());
    harness
        .coordinator
        .set_lane_save_fault_for_test(LaneSaveFaultForTest::Pause {
            arrived: saving.clone(),
            release: never.clone(),
        });
    let launch = spawn_launch(&fixture, &create, &harness.service, "owner-late-session");
    tokio::time::timeout(Duration::from_secs(30), starting.notified())
        .await
        .expect("the launch reaches the start of its session");
    launch.abort();
    assert!(launch.await.expect_err("the caller went away").is_cancelled());
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(harness.probe.instance_id(), None, "nothing was started yet");
    start.notify_one();
    tokio::time::timeout(Duration::from_secs(30), saving.notified())
        .await
        .expect("the session is registered and its lane save begins");
    assert_eq!(harness.coordinator.live_session_count(), 1);
    wait_for!(
        "the launch is over",
        Arc::strong_count(&harness.coordinator) == idle
    );

    assert_eq!(harness.coordinator.live_session_count(), 0);
    assert_eq!(harness.coordinator.pending_spawn_count_for_test(), 0);
    let instance_id = harness.probe.instance_id().expect("launched instance id");
    assert_session_ended_once(&harness, &store, &process_store, &process_scope, instance_id).await;
    let receipt = cleanup_receipt(&store, instance_id).await;
    assert_eq!(receipt.lane_id, None, "the lane was never saved");
    assert_eq!(receipt.terminal_state, "Cancelled");
    flush_durable(&mut harness, "late process lifecycle").await;
    assert_folder_is_free(&fixture, &create, &store, &process_store, &process_scope).await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// A launch that panics tells its caller so and ends its session once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_panicking_launch_ends_its_session_once() {
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope("launch-panic").await;
    let store = fixture.store();
    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let mut harness = build_service_durable(
        store.clone(),
        process_scope.clone(),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let idle = Arc::strong_count(&harness.coordinator);
    // After the generation, where no other guard would end the session.
    harness.probe.open_prefix.store(true, Ordering::SeqCst);
    harness.recorder.model_activity_panics.store(true, Ordering::SeqCst);
    let error = launch_authenticated(
        &fixture,
        &create,
        &harness.service,
        &selection(OperatorChatLaneKind::Cli, "gpt-5-codex", "owner-panic"),
    )
    .await
    .expect_err("a panicking launch reports no success")
    .to_string();
    assert!(error.contains("the operator-chat launch panicked"), "{error}");
    assert_eq!(harness.coordinator.live_session_count(), 0);
    wait_for!(
        "the launch is over",
        Arc::strong_count(&harness.coordinator) == idle
    );
    let instance_id = harness.probe.instance_id().expect("launched instance id");
    assert_session_ended_once(&harness, &store, &process_store, &process_scope, instance_id).await;
    flush_durable(&mut harness, "panicked process lifecycle").await;
    assert_folder_is_free(&fixture, &create, &store, &process_store, &process_scope).await;
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// Sends `body` to a mounted route as the fixture's signed-in user.
async fn send_as_owner(
    router: &axum::Router,
    fixture: &AuthenticatedModelLaneFixture,
    channel: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (axum::http::StatusCode, Value) {
    use tower::ServiceExt;

    let request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header(
            account_session_support::SESSION_TOKEN_HEADER,
            &fixture.identity.session_token,
        )
        .header(
            account_session_support::CHANNEL_BINDING_TOKEN_HEADER,
            channel,
        )
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .expect("route request");
    let response = fixture
        .with_configured_registry(router.clone().oneshot(request))
        .await
        .expect("route response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("route body");
    (status, serde_json::from_slice(&bytes).expect("route JSON"))
}

/// Saves the work profile that a launch of a local engine reads, through the mounted route.
async fn register_work_profile(
    storage: &SurrealStorage,
    fixture: &AuthenticatedModelLaneFixture,
    channel: &str,
    snapshot: &EngineProfileSnapshotV1,
) {
    let router = handshake_core::api::preferences::routes(profile_app_state(storage, fixture));
    let registry = json!({
        "schema_id": "hsk.work_profiles@1",
        "registry_id": "operator-chat-profiles",
        "folded_stub_ids": ["WP-1-Work-Profiles-v1"],
        "profile_storage_ref": "work-profiles.registry",
        "selected_profile_id": "local",
        "profiles": [{
            "profile_id": "local",
            "profile_version": 1,
            "profile_id_is_immutable": true,
            "display_name": "Local",
            "created_at_utc": "2026-10-23T00:00:00Z",
            "role_routes": [{
                "role_id": "coder",
                "model_ref": &snapshot.profile.id,
                "provider_ref": "local_runtime",
                "capability_profile_ref": "Operator",
            }],
            "autonomy": {
                "max_auto_actions": 1,
                "requires_operator_approval_for_promotion": true,
                "allow_parallel_agents": false,
                "allow_network": false,
            },
        }],
        "profile_receipts": [],
        "action_requests": [],
        "product_authority_refs": [
            "kernel.action_catalog",
            "kernel.role_turn_isolation",
            "flight_recorder.profile_events",
            "kernel.workflow_transition_registry",
        ],
        "folded_source_refs": ["WP-1-Work-Profiles-v1"],
    });
    let selection = json!({
        "profile_id": "local",
        "profile_version": 1,
        "role_id": "coder",
        "registry_revision": 1,
    });
    for (preference, value) in [
        ("work-profiles.registry", registry),
        ("work-profiles.selection", selection),
    ] {
        let (status, saved) = send_as_owner(
            &router,
            fixture,
            channel,
            "PUT",
            &format!(
                "/workspaces/{}/preferences/{preference}",
                fixture.identity.workspace_id
            ),
            json!({"value": value, "expected_revision": 0}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{preference}: {saved}");
        assert_eq!(saved["record"]["revision"], json!(1), "{preference}");
    }
}

struct LoggedInCli;

impl CliBridgeAuthStatusProbe for LoggedInCli {
    fn auth_status(&self, _provider: CliBridgeProvider) -> CliBridgeAuthStatus {
        CliBridgeAuthStatus::LoggedIn
    }
}

/// The chat routes as the product mounts them for the login of `fixture`, with an Anthropic key and a
/// signed-in Codex tool.
fn mounted_chat(
    storage: &SurrealStorage,
    fixture: &AuthenticatedModelLaneFixture,
    catalog: Arc<ModelCatalog>,
    registry: Arc<SessionRegistry>,
    service: Arc<OperatorChatLaunchService>,
) -> axum::Router {
    let cloud = InMemoryAccessRegistry::new();
    cloud.set_configured(ByokProvider::Anthropic, true);
    handshake_core::api::operator_chat::scoped_routes(
        handshake_core::api::operator_chat::OperatorChatState::production()
            .with_account_bootstrap(handshake_core::AccountBootstrapState::from(
                &profile_app_state(storage, fixture),
            ))
            .with_catalog(catalog)
            .with_cloud_registry(Arc::new(cloud))
            .with_cli_bridge_auth_probe(Arc::new(LoggedInCli))
            .with_cli_bridge_launchable_providers(["codex".to_owned()])
            .with_session_registry(registry)
            .with_launch_service(service),
    )
    .layer(axum::Extension(
        handshake_core::api::account_scope::ProductLocalResourceScope::from_exact(
            fixture.identity.exact.clone(),
        )
        .expect("mount the owner's scope"),
    ))
    .layer(axum::Extension(fixture.lifecycle.clone()))
}

/// The parent of a chat can be active while the signed-in user may not read its row. The launch
/// route then refuses a chat before it stores or loads anything. With a parent of the user's own
/// workspace the same request completes. The model list names the sessions of the open workspace only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_profile_route_refuses_an_unreadable_parent_before_loading() {
    let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel_binding_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding.token().as_bytes()))
    };
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope_bound("profile-route-parent", Some(&channel_binding_hash)).await;
    let foreign = AuthenticatedModelLaneFixture::create(&storage, "profile-route-foreign", &[])
        .await
        .expect("another authenticated account");
    let snapshot = proof_engine_profile();
    register_engine_profile(&storage, &fixture, binding.token(), &snapshot).await;
    register_work_profile(&storage, &fixture, binding.token(), &snapshot).await;

    let elsewhere = AuthenticatedModelLaneTestOperation::create_workspace(
        &storage,
        &fixture.identity.session_token,
        &channel_binding_hash,
        handshake_core::storage::NewWorkspace {
            name: "another workspace of the same person".to_owned(),
        },
    )
    .await
    .expect("create another workspace")
    .id;
    let registry = Arc::new(SessionRegistry::new(SessionSchedulerConfig::default()));
    for (workspace, parent, child) in [
        (&foreign.identity.workspace_id, "foreign-parent", "foreign-child"),
        (&elsewhere, "elsewhere-parent", "elsewhere-child"),
        (&fixture.identity.workspace_id, "own-parent", "own-child"),
    ] {
        registry
            .upsert_session(create_workspace_session(&storage, workspace, parent, None).await)
            .await;
        registry
            .upsert_session(create_workspace_session(&storage, workspace, child, Some(parent)).await)
            .await;
    }
    fixture
        .workspace_read()
        .await
        .expect("authorize canonical workspace Read")
        .run(async {
            Ok(SurrealDatabase::new(storage.clone()).get_model_session("elsewhere-child").await)
        })
        .await
        .expect("authenticate Workspace Read")
        .expect("the person may read the session of the other workspace");

    let store = fixture.store();
    let (catalog, _) = registered_local_catalog_for(RuntimeAdapterBinding::GenieX);
    let mut harness = build_service_durable(
        store.clone(),
        process_scope,
        RuntimeMode::Complete,
        catalog.clone(),
        process_store.clone(),
    );
    let router = mounted_chat(&storage, &fixture, catalog, registry, harness.service.clone());
    let (status, models) = send_as_owner(
        &router,
        &fixture,
        binding.token(),
        "GET",
        "/operator-chat/models",
        Value::Null,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{models}");
    let listed = models["sessions"].as_array().expect("sessions array").iter()
        .map(|row| json!([row["session_id"], row["parent_session_id"], row["status"]]))
        .collect::<Vec<_>>();
    assert_eq!(
        listed,
        [json!(["own-child", "own-parent", "available"]), json!(["own-parent", null, "unavailable"])]
    );

    let launch = |owner: &'static str| {
        send_as_owner(
            &router,
            &fixture,
            binding.token(),
            "POST",
            "/operator-chat/launch",
            json!({
                "lane_kind": "local",
                "model_id": &snapshot.profile.model.id,
                "engine_profile": &snapshot,
                "working_dir": env!("CARGO_MANIFEST_DIR"),
                "prompt": format!("prompt of {owner}"),
                "owner_session_id": owner,
                "work_packet_id": WP_ID,
                "micro_task_id": MT_ID,
            }),
        )
    };
    let tables = [
        "model_lane_authority",
        "model_sessions",
        "kernel_process_lifecycle",
    ];
    let mut before = Vec::new();
    for table in tables {
        before.push(table_count(&storage, table).await);
    }

    let without_profile = send_as_owner(
        &router,
        &fixture,
        binding.token(),
        "POST",
        "/operator-chat/launch",
        route_launch(&without_profile_chats()[1], "foreign-child"),
    )
    .await;
    for (status, refused) in [launch("foreign-child").await, without_profile] {
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(
            refused,
            json!({"error": "invalid_owner_session", "code": "parent_session_not_registered"})
        );
    }
    assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), 0);
    for (table, before) in tables.into_iter().zip(before) {
        assert_eq!(table_count(&storage, table).await, before, "{table}");
    }

    let (status, launched) = launch("own-child").await;
    assert_eq!(status, axum::http::StatusCode::OK, "{launched}");
    assert_eq!(launched["captured_message_count"], json!(1));
    assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), 1);
    let instance_id = harness.probe.instance_id().expect("profile instance id");
    let session = SurrealDatabase::new(storage.clone())
        .get_model_session(&format!("swarm-session:{instance_id}"))
        .await
        .expect("the profile turn created its model session");
    assert_eq!(session.parent_session_id.as_deref(), Some("own-parent"));
    assert_eq!(session.state, ModelSessionState::Completed);

    flush_durable(&mut harness, "profile route process lifecycle").await;
    drop(router);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(foreign);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// With a launch service `POST /operator-chat/launch` starts a real chat for the signed-in owner, never
/// `503 launch_not_wired`, and `GET /operator-chat/transcript/:run_id` returns its stored rows.
///
/// This is a local model with an engine profile;
/// `operator_chat_launch_route_starts_cloud_command_line_and_helper_chats_for_a_person` starts the other kinds.
/// The proof runtime stands in for the native worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_launch_route_performs_real_launch_when_wired() {
    let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel_binding_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding.token().as_bytes()))
    };
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope_bound("route-launch", Some(&channel_binding_hash)).await;
    let snapshot = proof_engine_profile();
    register_engine_profile(&storage, &fixture, binding.token(), &snapshot).await;
    register_work_profile(&storage, &fixture, binding.token(), &snapshot).await;
    let registry = Arc::new(SessionRegistry::new(SessionSchedulerConfig::default()));
    for (session_id, parent) in [
        ("parent-route", None),
        ("operator-route", Some("parent-route")),
    ] {
        registry
            .upsert_session(create_job_session(&storage, &fixture, session_id, parent).await)
            .await;
    }

    let store = fixture.store();
    let (catalog, _) = registered_local_catalog_for(RuntimeAdapterBinding::GenieX);
    let mut harness = build_service_durable(
        store.clone(),
        process_scope,
        RuntimeMode::Complete,
        catalog.clone(),
        process_store.clone(),
    );
    let router = mounted_chat(&storage, &fixture, catalog, registry, harness.service.clone());

    let (status, launched) = send_as_owner(
        &router,
        &fixture,
        binding.token(),
        "POST",
        "/operator-chat/launch",
        json!({
            "lane_kind": "local",
            "model_id": &snapshot.profile.model.id,
            "engine_profile": &snapshot,
            "working_dir": env!("CARGO_MANIFEST_DIR"),
            "prompt": "audit the repo",
            "owner_session_id": "operator-route",
            "work_packet_id": WP_ID,
            "micro_task_id": MT_ID,
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{launched}");
    let run_id = launched["run_id"].as_str().expect("run_id").to_owned();
    assert_eq!(harness.probe.run_id(), Some(run_id.clone()));
    assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        launched["captured_message_count"],
        json!(1),
        "a turn with an engine profile stores its whole answer as one message: {launched}"
    );

    let (status, transcript) = send_as_owner(
        &router,
        &fixture,
        binding.token(),
        "GET",
        &format!("/operator-chat/transcript/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK, "{transcript}");
    assert_eq!(transcript["run_id"], json!(run_id));
    let rows = transcript["rows"].as_array().expect("rows array");
    let [prompt, answer] = rows.as_slice() else {
        panic!("the prompt and the answer expected: {transcript}");
    };
    assert_eq!(prompt["role"], json!("operator"));
    assert_eq!(prompt["text"], json!("audit the repo"));
    assert_eq!(prompt["kind"], json!("status"));
    assert_eq!(prompt["ordered_index"], json!(0));
    assert_eq!(answer["role"], json!("text"));
    assert_eq!(answer["kind"], json!("status"));
    assert_eq!(answer["ordered_index"], json!(1));
    // The proof runtime answers with its own envelope around the prompt.
    let answered = answer["text"].as_str().expect("answer text");
    assert!(
        answered.contains("operator-chat-proof-output") && answered.contains("audit the repo"),
        "the row holds what the launched runtime answered: {answered}"
    );

    // The rows are the stored messages of this run, not a copy in the answer of the launch.
    let stored = authority_rows(&storage, "message")
        .await
        .iter()
        .filter(|row| text(row, "run_id") == run_id)
        .map(|row| text(row, "aggregate_id").to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    let returned = rows
        .iter()
        .map(|row| row["message_id"].as_str().expect("message id").to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(returned, stored);

    flush_durable(&mut harness, "route launch process lifecycle").await;
    drop(router);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// What a chat route answers the login `reader`, mounted for that login as after a start of the product.
async fn chat_route_answer(
    storage: &SurrealStorage,
    process_store: &Arc<SurrealProcessLedgerStore>,
    reader: &AuthenticatedModelLaneFixture,
    channel: &str,
    path: &str,
) -> (axum::http::StatusCode, Value) {
    let mut harness = build_service_durable(
        reader.store(),
        process_scope(&reader.identity.scope),
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    let router = mounted_chat(
        storage,
        reader,
        ModelCatalog::empty(),
        Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
        harness.service.clone(),
    );
    let answer = send_as_owner(&router, reader, channel, "GET", path, Value::Null).await;
    flush_durable(&mut harness, "chat reader").await;
    answer
}

/// A new login of the same person reads the chats of the earlier one in the same workspace: a finished chat at once, a
/// chat that was cut off when the earlier login is over. Everybody and everything else gets one and the same answer, and
/// the purpose of this read opens nothing but what was said.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_an_earlier_chat_is_read_by_its_own_person_only() {
    use axum::http::StatusCode;

    let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel_binding_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding.token().as_bytes()))
    };
    let (isolated, storage, process_scope, process_store, earlier) =
        open_authenticated_scope_bound("earlier-chat", Some(&channel_binding_hash)).await;
    let workspace_id = earlier.identity.workspace_id.clone();
    let create = earlier
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let chat = |mode| {
        build_service_durable(
            earlier.store(),
            process_scope.clone(),
            mode,
            ModelCatalog::empty(),
            process_store.clone(),
        )
    };
    let read = async |reader: &AuthenticatedModelLaneFixture, run_id: &str| {
        let path = format!("/operator-chat/transcript/{run_id}");
        chat_route_answer(&storage, &process_store, reader, binding.token(), &path).await
    };
    let list = async |reader: &AuthenticatedModelLaneFixture, page: &str| {
        let path = format!("/operator-chat/earlier-chats{page}");
        chat_route_answer(&storage, &process_store, reader, binding.token(), &path).await
    };
    let ends = |answer: &Value| {
        answer["chats"]
            .as_array()
            .expect("chats")
            .iter()
            .map(|chat| json!([chat["run_id"], chat["ended"]]))
            .collect::<Vec<_>>()
    };
    let not_found = (StatusCode::NOT_FOUND, json!({"error": "not_found"}));

    let mut finished = chat(RuntimeMode::Complete);
    launch_authenticated(
        &earlier,
        &create,
        &finished.service,
        &selection(OperatorChatLaneKind::Cli, "gpt-5-codex", "owner-finished"),
    )
    .await
    .expect("a chat that finishes");
    let finished_run = finished.probe.run_id().expect("run id of the finished chat");
    let mut running = chat(RuntimeMode::WaitForCancellation);
    running.probe.late_block.store(true, Ordering::SeqCst);
    let launch = spawn_launch(&earlier, &create, &running.service, "owner-running");
    wait_for!("the running chat has a run", running.probe.run_id().is_some());
    let running_run = running.probe.run_id().expect("run id of the running chat");
    wait_for!(
        "the running chat stores its first answer",
        read(&earlier, &running_run).await.1["rows"].as_array().is_some_and(|rows| rows.len() == 2)
    );
    let (_, cut_off) = read(&earlier, &running_run).await;
    let (status, whole) = read(&earlier, &finished_run).await;
    assert_eq!(status, StatusCode::OK, "{whole}");
    assert_eq!(whole["rows"].as_array().map(Vec::len), Some(2), "{whole}");

    let later = sign_in_again(&earlier).await;
    assert_eq!(read(&later, &finished_run).await, (StatusCode::OK, whole.clone()));
    assert_eq!(
        read(&later, &running_run).await,
        not_found,
        "a chat that still runs under another live login"
    );
    let (status, finished_only) = list(&later, "").await;
    assert_eq!(status, StatusCode::OK, "{finished_only}");
    assert_eq!(ends(&finished_only), [json!([finished_run, "completed"])]);
    let finished_lane = finished.probe.lane_id().expect("lane id of the finished chat");
    let stored_lane = authority_rows(&storage, "lane")
        .await
        .iter()
        .find(|row| text(row, "aggregate_id") == finished_lane)
        .map(|row| serde_json::from_str::<Value>(text(row, "record_json")).expect("lane JSON"))
        .expect("the stored lane of the finished chat");
    assert_eq!(finished_only["chats"][0]["model"], stored_lane["model_id"]);
    assert_eq!(finished_only["next"], Value::Null);

    // The same purpose as a raw statement of the new login.
    let effect = async |statement: &'static str| {
        storage
            .test_earlier_chat_read_effect(
                &later.identity.session_token,
                &channel_binding_hash,
                &workspace_id,
                &finished_run,
                statement,
            )
            .await
            .expect("a refused row is left out, without an error")
    };
    assert_eq!(
        effect("SELECT VALUE id FROM model_lane_authority WHERE run_id = $run_id;").await,
        2,
        "the prompt and the answer, but no run, lane or other record"
    );
    for refused in [
        "SELECT VALUE id FROM kernel_event_ledger WHERE kernel_task_run_id = $run_id AND source_component = 'model_lane';",
        "UPDATE model_lane_authority SET event_seq = event_seq WHERE run_id = $run_id RETURN VALUE id;",
        "DELETE model_lane_authority WHERE run_id = $run_id RETURN VALUE id;",
    ] {
        assert_eq!(effect(refused).await, 0, "{refused}");
    }

    storage
        .revoke_session(&earlier.identity.session_id)
        .await
        .expect("log out");
    tokio::time::timeout(Duration::from_secs(60), launch)
        .await
        .expect("the launch ends with its login")
        .expect("the launch task joins")
        .expect_err("a launch whose login has ended does not succeed");
    assert_eq!(
        read(&later, &running_run).await,
        (StatusCode::OK, cut_off),
        "what the logout left of the chat"
    );
    let (_, newest) = list(&later, "?limit=1").await;
    assert_eq!(ends(&newest), [json!([running_run, "no_end_recorded"])]);
    let next = newest["next"].as_i64().expect("a next page");
    let (_, oldest) = list(&later, &format!("?limit=1&before={next}")).await;
    assert_eq!(ends(&oldest), [json!([finished_run, "completed"])]);
    assert_eq!(oldest["next"], Value::Null);

    let colleague = later.colleague("reader").await.expect("another person");
    later
        .grant_to(&colleague, ResourceKind::Workspace, &workspace_id, &[ResourceAction::Read])
        .await
        .expect("the other person may read the workspace");
    let other_workspace = AuthenticatedModelLaneTestOperation::create_workspace(
        &storage,
        &later.identity.session_token,
        &channel_binding_hash,
        handshake_core::storage::NewWorkspace {
            name: "another workspace of the same person".to_owned(),
        },
    )
    .await
    .expect("create another workspace")
    .id;
    let scope = later.identity.scope.clone().with_workspace(
        WorkspaceScopeRef::new(other_workspace.clone()).expect("workspace reference"),
    );
    AuthenticatedModelLaneFixture::register_active(&storage, &scope).expect("register the scope");
    let elsewhere = AuthenticatedModelLaneFixture {
        storage: storage.clone(),
        lifecycle: later.lifecycle.clone(),
        capabilities: later.capabilities.clone(),
        identity: AuthenticatedModelLaneIdentity {
            exact: ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("exact scope"),
            scope,
            workspace_id: other_workspace,
            ..later.identity.clone()
        },
    };
    for (case, reader, run_id) in [
        ("another person", &colleague, finished_run.as_str()),
        ("another workspace", &elsewhere, finished_run.as_str()),
        ("an unknown run", &later, "dexterity-run-unknown"),
    ] {
        assert_eq!(read(reader, run_id).await, not_found, "{case}");
    }
    let nothing = (StatusCode::OK, json!({"chats": [], "next": null}));
    for (case, reader) in [("another person", &colleague), ("another workspace", &elsewhere)] {
        assert_eq!(list(reader, "").await, nothing, "{case}");
    }

    // A request to a validator is no part of the chat, and a missing answer is not left out in silence.
    let message = |index: usize| whole["rows"][index]["message_id"].as_str().expect("message id");
    storage
        .test_rewrite_model_lane_record("message", message(0), |record| {
            record["inner"]["diagnostic_payload"]["turn_role"] = json!("validator-review-1")
        })
        .await
        .expect("store the prompt as a request to a validator");
    let (status, answer_only) = read(&later, &finished_run).await;
    assert_eq!(status, StatusCode::OK, "{answer_only}");
    assert_eq!(answer_only["rows"], json!([whole["rows"][1]]));
    storage
        .test_rewrite_model_lane_record("message", message(1), |record| {
            record["inner"]["diagnostic_payload"]["ordered_index"] = json!(2)
        })
        .await
        .expect("store the only answer as the second one");
    assert_eq!(
        read(&later, &finished_run).await.0,
        StatusCode::INTERNAL_SERVER_ERROR,
        "the first answer is missing"
    );

    while later.give_up(ResourceKind::Workspace, &workspace_id).await.is_ok() {}
    let refused = (StatusCode::FORBIDDEN, json!({"error": "HSK-403-PROTECTED-RESOURCE"}));
    assert_eq!(read(&later, &running_run).await, refused, "the text without the right to read");
    assert_eq!(list(&later, "").await, refused, "the list without the right to read");

    flush_durable(&mut finished, "finished chat process lifecycle").await;
    flush_durable(&mut running, "cut-off chat process lifecycle").await;
    drop((finished, running));
    drop(process_store);
    drop(create);
    drop((earlier, later, colleague, elsewhere));
    cleanup_scope(isolated, storage).await;
}

/// Red when a rule for writing, or the list of the operations that write, names the purpose of this read.
#[test]
fn the_purpose_of_an_earlier_chat_read_stands_only_in_rules_for_reading() {
    let schema = include_str!("../src/storage/surreal/model_lane_schema.surql");
    let places = schema
        .lines()
        .map(str::trim_start)
        .filter(|line| line.contains("'earlier_chat_read'"))
        .collect::<Vec<_>>();
    let [summary, message, table] = places.as_slice() else {
        panic!("three places expected: {places:#?}");
    };
    assert!(summary.starts_with("IF !fn::wp012_own_earlier_row($row, "), "{summary}");
    assert!(message.starts_with("OR !fn::wp012_own_earlier_row($row, "), "{message}");
    assert!(
        table.starts_with("PERMISSIONS FOR select WHERE IF $wp012_original_purpose = 'earlier_chat_read' {"),
        "{table}"
    );
    let calls = schema
        .lines()
        .map(str::trim_start)
        .filter(|line| line.contains("fn::wp012_earlier_chat_summary($this"))
        .collect::<Vec<_>>();
    let [summary_rule] = calls.as_slice() else {
        panic!("one rule for the list expected: {calls:#?}");
    };
    assert!(
        summary_rule.starts_with("PERMISSIONS FOR select WHERE ")
            && summary_rule.ends_with("FOR create, update, delete NONE;"),
        "{summary_rule}"
    );
}

/// The kinds of chat without an engine profile: one cloud model, a command-line tool and a helper agent.
fn without_profile_chats() -> [Value; 3] {
    [
        json!({"lane_kind": "cloud", "model_id": "claude-sonnet-4", "cloud_provider": "anthropic"}),
        json!({"lane_kind": "cli", "model_id": "gpt-5-codex", "cli_provider": "codex"}),
        json!({"lane_kind": "subagent", "model_id": "subagent://operator-chat/coder"}),
    ]
}

/// The body of `POST /operator-chat/launch` that starts `chat` under the session `owner`.
fn route_launch(chat: &Value, owner: &str) -> Value {
    let mut body = chat.clone();
    body["working_dir"] = json!(env!("CARGO_MANIFEST_DIR"));
    body["prompt"] = json!("audit the repo");
    body["owner_session_id"] = json!(owner);
    body["work_packet_id"] = json!(WP_ID);
    body["micro_task_id"] = json!(MT_ID);
    body
}

/// A signed-in person starts a chat with one cloud model, a command-line tool and a helper agent over the route.
/// The prompt is stored, and the answer of the two that have a model turn, of the cloud model line by line as text;
/// the start of a helper agent only stores its lane and the prompt. The start of the cloud chat stores the
/// person's own consent; without a consent the same person gets no cloud session. The proof runtime stands in for
/// the provider and for the tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_launch_route_starts_cloud_command_line_and_helper_chats_for_a_person() {
    let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel_binding_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding.token().as_bytes()))
    };
    let (isolated, storage, process_scope, process_store, fixture) =
        open_authenticated_scope_bound("route-person", Some(&channel_binding_hash)).await;
    let registry = Arc::new(SessionRegistry::new(SessionSchedulerConfig::default()));
    for (session_id, parent) in [
        ("parent-route", None),
        ("operator-route", Some("parent-route")),
    ] {
        registry
            .upsert_session(create_job_session(&storage, &fixture, session_id, parent).await)
            .await;
    }
    let store = fixture.store();
    let mut harness = build_service_durable(
        store.clone(),
        process_scope,
        RuntimeMode::Complete,
        ModelCatalog::empty(),
        process_store.clone(),
    );

    let create = fixture
        .workspace_create()
        .await
        .expect("authorize canonical workspace Create");
    let without_consent = harness
        .service
        .build_spawn_request(&selection(
            OperatorChatLaneKind::Cloud,
            "claude-sonnet-4",
            "operator-route",
        ))
        .expect("build a cloud spawn request");
    let before = launch_authority_counts(&storage).await;
    let refused = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness.coordinator.spawn_session(without_consent).await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect_err("a cloud session without a consent is refused");
    assert!(
        refused.to_string().contains("cloud consent preflight failed"),
        "{refused}"
    );
    assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), 0);
    assert_eq!(launch_authority_counts(&storage).await, before);

    let router = mounted_chat(
        &storage,
        &fixture,
        ModelCatalog::empty(),
        registry,
        harness.service.clone(),
    );
    let mut starts = 0;
    for chat in without_profile_chats() {
        // An empty line and a line that is JSON on its own belong to the answer of a cloud model.
        let plain_answer = (chat["lane_kind"] == json!("cloud")).then_some("The answer:\n\n42\nDone.");
        *harness.probe.plain_answer.lock().expect("plain answer") = plain_answer;
        let (status, launched) = send_as_owner(
            &router,
            &fixture,
            binding.token(),
            "POST",
            "/operator-chat/launch",
            route_launch(&chat, "operator-route"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{chat}: {launched}");
        let run_id = launched["run_id"].as_str().expect("run_id");
        let has_a_turn = chat["lane_kind"] != json!("subagent");
        starts += usize::from(has_a_turn);
        assert_eq!(harness.probe.factory_calls.load(Ordering::SeqCst), starts, "{chat}");

        let (status, transcript) = send_as_owner(
            &router,
            &fixture,
            binding.token(),
            "GET",
            &format!("/operator-chat/transcript/{run_id}"),
            Value::Null,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{chat}: {transcript}");
        let rows = transcript["rows"].as_array().expect("rows array");
        let shown = rows
            .iter()
            .map(|row| (row["role"].as_str().expect("role"), row["text"].as_str().expect("text")))
            .collect::<Vec<_>>();
        let mut expected = vec![("operator", "audit the repo")];
        if let Some(answer) = plain_answer {
            expected.extend(answer.lines().map(|line| ("text", line)));
        } else if has_a_turn {
            expected.push(("text", "audit the repo"));
        }
        assert_eq!(shown, expected, "{chat}");

        let read = fixture
            .workspace_read()
            .await
            .expect("authorize canonical workspace Read");
        let consents = read
            .run(store.replay_cloud_consent_authority(run_id))
            .await
            .expect("replay the consents of the run")
            .consent_receipts;
        if chat["lane_kind"] == json!("cloud") {
            let [consent] = consents.as_slice() else {
                panic!("one consent expected: {consents:?}");
            };
            assert_eq!(consent.approver, AccountBoundAuthority::from_access(store.access()));
            assert_eq!(consent.consent_scope, ModelLaneCloudConsentScope::SingleLane);
        } else {
            assert!(consents.is_empty(), "{chat}: {consents:?}");
        }
    }

    flush_durable(&mut harness, "route launch process lifecycles").await;
    drop(router);
    drop(harness);
    drop(store);
    drop(process_store);
    drop(create);
    drop(fixture);
    cleanup_scope(isolated, storage).await;
}

/// In a workspace without any session a person starts a chat under the chat session that the model list names, also
/// after a restart. Another person of the same workspace has another chat session, and is refused under this one.
/// A cloud model gets the earlier turns of the chat that a message continues, and the person's consent names just these;
/// another person and a new login cannot continue that chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_first_chat_needs_no_session_and_belongs_to_its_person() {
    use axum::http::StatusCode;

    let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel_binding_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding.token().as_bytes()))
    };
    let (isolated, storage, _process_scope, process_store, person) =
        open_authenticated_scope_bound("first-chat", Some(&channel_binding_hash)).await;
    let colleague = person.colleague("editor").await.expect("another person");
    person
        .grant_to(
            &colleague,
            ResourceKind::Workspace,
            &person.identity.workspace_id,
            &[ResourceAction::Read, ResourceAction::Create, ResourceAction::Update],
        )
        .await
        .expect("the other person may work in the workspace");
    let prompt = std::sync::Mutex::new(None);
    // Every request meets a new session registry, as after a restart.
    let send = async |caller: &AuthenticatedModelLaneFixture, method: &str, path: &str, body: Value| {
        let mut harness = build_service_durable(
            caller.store(),
            process_scope(&caller.identity.scope),
            RuntimeMode::Complete,
            ModelCatalog::empty(),
            process_store.clone(),
        );
        let router = mounted_chat(
            &storage,
            caller,
            ModelCatalog::empty(),
            Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
            harness.service.clone(),
        );
        if body["lane_kind"] == json!("cloud") {
            *harness.probe.plain_answer.lock().expect("plain answer") = Some("An answer.");
        }
        let answer = send_as_owner(&router, caller, binding.token(), method, path, body).await;
        *prompt.lock().expect("prompt") = harness.probe.prompt.lock().expect("prompt probe").take();
        flush_durable(&mut harness, "first chat").await;
        answer
    };

    let (status, models) = send(&person, "GET", "/operator-chat/models", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{models}");
    assert_eq!(models["sessions"], json!([]));
    let own = models["own_session_id"].as_str().expect("the own chat session").to_owned();
    let (_, others) = send(&colleague, "GET", "/operator-chat/models", Value::Null).await;
    let other = others["own_session_id"].as_str().expect("the other chat session").to_owned();
    assert_ne!(own, other);
    assert_eq!(table_count(&storage, "model_sessions").await, 0, "the list opens nothing");

    let chat = &without_profile_chats()[1];
    for _ in ["the first chat", "after a restart"] {
        let (status, launched) =
            send(&person, "POST", "/operator-chat/launch", route_launch(chat, &own)).await;
        assert_eq!(status, StatusCode::OK, "{launched}");
        assert_eq!(launched["captured_message_count"], json!(1), "{launched}");
        assert_eq!(launched["selection_recorded"], json!(true), "{launched}");
        assert_eq!(table_count(&storage, "model_sessions").await, 1);
    }
    for (caller, foreign) in [(&colleague, &own), (&person, &other)] {
        let refused = send(caller, "POST", "/operator-chat/launch", route_launch(chat, foreign)).await;
        assert_eq!(
            refused,
            (
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid_owner_session", "code": "owner_session_not_registered"})
            )
        );
    }
    assert_eq!(table_count(&storage, "model_sessions").await, 1);

    let cloud = &without_profile_chats()[0];
    let mut previous: Option<String> = None;
    let mut turns = Vec::new();
    for text in ["one", "two", "three"] {
        let mut body = route_launch(cloud, &own);
        body["prompt"] = json!(text);
        body["previous_run_id"] = json!(previous);
        let (status, launched) = send(&person, "POST", "/operator-chat/launch", body).await;
        assert_eq!(status, StatusCode::OK, "{launched}");
        let sent = prompt.lock().expect("prompt").take().expect("the prompt of the model");
        assert_eq!((sent.as_str(), json!(sent.history)), (text, json!(turns)));
        let run_id = launched["run_id"].as_str().expect("run_id").to_owned();
        if previous.is_some() {
            assert_eq!(launched["history"], json!({"sent_turns": turns.len(), "older_left_out": false}));
            let store = person.store();
            let read = person.workspace_read().await.expect("authorize canonical workspace Read");
            let consented = read
                .run(store.replay_cloud_consent_authority(&run_id))
                .await
                .expect("replay the consent of the run");
            let [plan] = consented.projection_plans.as_slice() else {
                panic!("one projection plan expected");
            };
            let payload = &plan.diagnostic_payload["payload"];
            use sha2::{Digest, Sha256};
            assert_eq!(
                (&payload["history_turns"], &payload["history_bytes"], &payload["history_sha256"]),
                (
                    &json!(turns.len()),
                    &json!(json!(turns).to_string().len()),
                    &json!(hex::encode(Sha256::digest(json!(turns).to_string())))
                )
            );
        }
        turns.push(json!({"answer": "An answer.", "prompt": text}));
        previous = Some(run_id);
    }
    let later = sign_in_again(&person).await;
    for (caller, session) in [(&colleague, &other), (&later, &own)] {
        let mut body = route_launch(cloud, session);
        body["previous_run_id"] = json!(previous);
        let refused = send(caller, "POST", "/operator-chat/launch", body).await;
        assert_eq!(refused, (StatusCode::CONFLICT, json!({"error": "previous_chat_unavailable"})));
        assert!(prompt.lock().expect("prompt").is_none(), "no model has started");
    }

    drop((person, colleague, later));
    drop(process_store);
    cleanup_scope(isolated, storage).await;
}

/// The person reads the first part of an answer while the model has not written the next one, and stops it there. The
/// launch ends as stopped and its lane as cancelled; the first part stays, and nothing that comes later is taken.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_answer_is_shown_while_it_is_written_and_stopped_between_two_chunks() {
    use axum::http::StatusCode;

    let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
        .lock()
        .await;
    let binding = account_session_support::NativeBindingEnv::install();
    let channel_binding_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(binding.token().as_bytes()))
    };
    let (isolated, storage, process_scope, process_store, person) =
        open_authenticated_scope_bound("stopped-chat", Some(&channel_binding_hash)).await;
    let store = person.store();
    let mut harness = build_service_durable(
        store.clone(),
        process_scope,
        RuntimeMode::WaitForCancellation,
        ModelCatalog::empty(),
        process_store.clone(),
    );
    harness.probe.late_block.store(true, Ordering::SeqCst);
    *harness.probe.plain_answer.lock().expect("plain answer") = Some("The first line.");
    let router = mounted_chat(
        &storage,
        &person,
        ModelCatalog::empty(),
        Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
        harness.service.clone(),
    );
    let send = async |method: &str, path: &str, body: Value| {
        send_as_owner(&router, &person, binding.token(), method, path, body).await
    };

    let (_, models) = send("GET", "/operator-chat/models", Value::Null).await;
    let own = models["own_session_id"].as_str().expect("the own chat session");
    let launch_id = Uuid::new_v4();
    let stop = format!("/operator-chat/launch/{launch_id}/stop");
    let answer = format!("/operator-chat/launch/{launch_id}/answer");
    let not_running = (StatusCode::NOT_FOUND, json!({"error": "chat_not_running"}));
    assert_eq!(send("POST", &stop, json!({})).await, not_running);
    let mut body = route_launch(&without_profile_chats()[0], own);
    body["launch_id"] = json!(launch_id);
    let (ended, ()) = tokio::join!(send("POST", "/operator-chat/launch", body), async {
        wait_for!(
            "the model waits before its next part",
            harness.probe.prefix_consumed.load(Ordering::SeqCst)
        );
        let written = send("GET", &answer, Value::Null).await;
        assert_eq!(written, (StatusCode::OK, json!({"text": "The first line.\n", "end": null})));
        let stopping = send("POST", &stop, json!({})).await;
        assert_eq!(stopping, (StatusCode::OK, json!({"status": "stopping"})));
    });
    let run_id = harness.probe.run_id().expect("launched run");
    assert_eq!(ended, (StatusCode::CONFLICT, json!({"error": "chat_stopped", "run_id": run_id})));
    assert_eq!(send("POST", &stop, json!({})).await, not_running);
    let written = send("GET", &answer, Value::Null).await;
    assert_eq!(written, (StatusCode::OK, json!({"text": "The first line.\n", "end": "cancelled"})));

    let (_, transcript) =
        send("GET", &format!("/operator-chat/transcript/{run_id}"), Value::Null).await;
    let shown = transcript["rows"]
        .as_array()
        .expect("rows array")
        .iter()
        .map(|row| row["text"].as_str().expect("text"))
        .collect::<Vec<_>>();
    assert_eq!(shown, ["audit the repo", "The first line."]);
    let lane_id = harness.probe.lane_id().expect("launched lane");
    assert_eq!(stored_lane_status(&storage, &lane_id).await, json!("cancelled"));
    assert_eq!(harness.coordinator.live_session_count(), 0);

    flush_durable(&mut harness, "stopped chat").await;
    drop(router);
    drop(harness);
    drop((store, person));
    drop(process_store);
    cleanup_scope(isolated, storage).await;
}

fn registry_session(
    session_id: &str,
    parent_session_id: Option<&str>,
    spawn_depth: i32,
    state: ModelSessionState,
) -> ModelSession {
    ModelSession {
        engine_profile_binding: None,
        session_id: session_id.to_owned(),
        parent_session_id: parent_session_id.map(str::to_owned),
        spawn_depth,
        state,
        model_id: "operator-chat-test-model".to_owned(),
        backend: "embedded".to_owned(),
        parameter_class: "standard".to_owned(),
        role: "CODER".to_owned(),
        wp_id: Some(WP_ID.to_owned()),
        mt_id: Some(MT_ID.to_owned()),
        work_profile_id: None,
        execution_mode: "delegated".to_owned(),
        memory_policy: "SESSION_SCOPED".to_owned(),
        consent_receipt_id: None,
        capability_grants: Vec::new(),
        capability_token_ids: None,
        job_id: None,
        checkpoint_artifact_id: None,
        last_checkpoint_at: None,
        checkpoint_count: 0,
        merge_back_artifact: None,
        agent: None,
        purpose: None,
        close_reason: None,
        closed_by_actor: None,
        closed_at: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}
