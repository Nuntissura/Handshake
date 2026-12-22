//! MT-012 embedded-Surreal operator-chat launch, denial, and recovery proof.

mod account_session_support;
mod surreal_test_store_support;

use std::sync::atomic::{AtomicUsize, Ordering};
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
use handshake_core::model_runtime::registry::RuntimeBinding as RuntimeAdapterBinding;
use handshake_core::model_runtime::{
    BaseModelTag, CancellationToken, Embedding, EngineProfileMutationRequestV1,
    EngineProfileMutationV1, EngineProfileSnapshotV1, FinishReason, GenerateRequest,
    GeneratedToken, KvCacheHandle, LoraStackHandle, ModelCapabilities, ModelId, ModelRegistration,
    ModelRegistry, ModelRuntime, ModelRuntimeError, OperatorId, ProviderKind, Score,
    SteeringHookHandle, TokenStream,
};
use handshake_core::process_ledger::{
    LedgerBatcher, LedgerBatcherConfig, NoopOverflowSink, ProcessEngineKind,
    ProcessOwnershipRecordId, ProcessStart, ReclaimResourceScope,
};
use handshake_core::storage::surreal::resource_authority::{
    AuthorizationRequest, ResourceAction, ResourceKind,
};
use handshake_core::storage::surreal::{RowFilter, ScalarValue, SurrealStorage, SurrealProcessLedgerStore};
use handshake_core::storage::surreal::SurrealDatabase;
use handshake_core::storage::{
    AccessMode, Database, EngineProfileSessionDeclarationV1, EntityRef, JobKind, JobMetrics,
    ModelSession, ModelSessionState, NewAiJob, NewModelSession, SafetyMode,
};
use handshake_core::swarm_orchestration::coordinator::LaneSaveFaultForTest;
use handshake_core::swarm_orchestration::model_lane::{
    LaunchAuthority, ModelLaneCleanupReceiptInspection, ModelLaneError, ModelLaneKind,
    ModelLaneProviderKind, ModelLaneReplay, ModelLaneRunRecord, ModelLaneStatus, ModelLaneStore,
    NewModelLaneSelectionAudit, RuntimeBinding,
};
use handshake_core::swarm_orchestration::operator_chat::{
    OperatorChatError, OperatorChatLaneKind, OperatorChatLaunchService, OperatorChatLaunched,
    OperatorChatSelection,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceAccessContext, ResourceAccessLifecycleRegistry,
    ResourceAccessLifecycleTransitionError, ResourceScope, ScopeDenied, WorkspaceScopeRef,
};
use handshake_core::swarm_orchestration::{
    LiveSession, ModelInstanceId, ModelSessionFactory, RecordingSwarmSink, RunBudget,
    SessionTeardown, SpawnRequest, SwarmConfig, SwarmCoordinator, SwarmError,
};
use handshake_core::test_harness::crdt_workspace::{
    AuthenticatedModelLaneFixture, AuthenticatedModelLaneTestOperation,
};
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use surreal_test_store_support::IsolatedSurrealTestStore;

const WP_ID: &str = "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1";
const MT_ID: &str = "MT-012";
const LOCAL_ARTIFACT_SHA256: [u8; 32] = [42; 32];

#[derive(Default)]
struct CapturingRecorder {
    events: Mutex<Vec<FlightRecorderEvent>>,
}

#[async_trait]
impl FlightRecorder for CapturingRecorder {
    async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
        self.events.lock().expect("recorder lock").push(event);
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

#[derive(Default)]
struct LaunchProbe {
    instance_id: Mutex<Option<ModelInstanceId>>,
    process_uuid: Mutex<Option<Uuid>>,
    run_id: Mutex<Option<String>>,
    lane_id: Mutex<Option<String>>,
    factory_calls: AtomicUsize,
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
        let process_id = ProcessOwnershipRecordId::new_v7();
        *self.probe.process_uuid.lock().expect("process probe") = Some(process_id.as_uuid());
        let os_pid = 61_000 + request.instance_id.instance;
        let engine = match request.provider {
            Some(ProviderKind::OfficialCli) => ProcessEngineKind::OfficialCliBridge,
            Some(ProviderKind::ByokCloud) => ProcessEngineKind::HelperSubprocess,
            Some(ProviderKind::ExternalCompat) => ProcessEngineKind::ExternalCompat,
            Some(ProviderKind::Local) | None => request.runtime_binding.process_engine_kind(),
        };
        let start = ProcessStart::new(engine, request.owner_role.clone(), request.owner_wp.clone())
            .with_process_uuid(process_id.as_uuid())
            .with_os_pid(os_pid)
            .with_parent_session_id(request.parent_session_id.clone())
            .with_wp_id(request.wp_id.clone().unwrap_or_else(|| WP_ID.to_owned()))
            .with_mt_id(request.mt_id.clone().unwrap_or_else(|| MT_ID.to_owned()))
            .with_metadata_jsonb(process_scope_metadata(&self.process_scope));
        self.ledger
            .record_start(start)
            .map_err(|error| SwarmError::LedgerFailed(error.to_string()))?;

        let model_id = ModelId::new_v7();
        let runtime = Arc::new(ProofRuntime::new(self.mode));
        let teardown: SessionTeardown = Arc::new(|| Box::pin(async { Ok(()) }));
        Ok(LiveSession::new(
            runtime,
            model_id,
            CancellationToken::new(),
            teardown,
            process_id,
            os_pid,
        ))
    }
}

struct ProofRuntime {
    mode: RuntimeMode,
    capabilities: ModelCapabilities,
    activity: RuntimeActivityTracker,
    kv: KvCacheHandle,
    lora: LoraStackHandle,
    steering: SteeringHookHandle,
}

impl ProofRuntime {
    fn new(mode: RuntimeMode) -> Self {
        Self {
            mode,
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
        let prefix = GeneratedToken {
            token_id: 1,
            text: format!(
                "{}\n",
                json!({
                    "type": "item.completed",
                    "item": {
                        "id": "operator-chat-proof-output",
                        "type": "agent_message",
                        "text": request.prompt.as_str()
                    }
                })
            ),
            logprob: None,
            finish_reason: None,
        };
        let tokens: TokenStream = match self.mode {
            RuntimeMode::Complete => Box::pin(stream::iter(vec![Ok(prefix)])),
            RuntimeMode::FailAfterPrefix => Box::pin(stream::iter(vec![
                Ok(prefix),
                Err(ModelRuntimeError::GenerateError(
                    "deterministic operator-chat stream failure".to_owned(),
                )),
            ])),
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
        Arc::new(RecordingSwarmSink::new()),
        ledger.clone(),
        store,
    ));
    let service = Arc::new(OperatorChatLaunchService::new(
        coordinator.clone(),
        catalog,
        Arc::new(CapturingRecorder::default()),
    ));
    DurableServiceHarness {
        service,
        coordinator,
        probe,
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
        lane.status,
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
/// The same holds when an Update, as routing recovery and cancel use, ends the session first.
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
        .expect_err("an Update operation cannot close the lane")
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
    let mut failing = build_service_durable(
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
    let mut cancelling = build_service_durable(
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
    let instance_id = tokio::time::timeout(Duration::from_secs(5), async {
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
    tokio::time::timeout(Duration::from_secs(5), terminal_control.wait_until_paused())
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

/// Saves `snapshot` as the current profile through the mounted route: the admission may be consumed
/// only while the profile is the current one of this workspace.
async fn register_engine_profile(
    storage: &SurrealStorage,
    fixture: &AuthenticatedModelLaneFixture,
    channel: &str,
    snapshot: &EngineProfileSnapshotV1,
) {
    use handshake_core::test_harness::crdt_workspace::diagnostics_owner::owner_request;
    let recorder = Arc::new(
        handshake_core::flight_recorder::duckdb::DuckDbFlightRecorder::new_in_memory(7)
            .expect("in-memory recorder"),
    );
    let router = handshake_core::api::model_runtime_registry::engine_profile_routes(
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
        },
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

/// Save the parent model session of a profile launch: a session bound to a job of the fixture's
/// workspace, which is what lets the signed-in user read it.
async fn create_readable_parent_session(
    storage: &SurrealStorage,
    fixture: &AuthenticatedModelLaneFixture,
    session_id: &str,
) {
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
                entity_id: fixture.identity.workspace_id.clone(),
                entity_kind: "workspace".to_owned(),
            }],
            planned_operations: Vec::new(),
            status_reason: "queued".to_owned(),
            metrics: JobMetrics::zero(),
            job_inputs: None,
        })
        .await
        .expect("create the parent session's job");
    database
        .upsert_model_session(NewModelSession {
            engine_profile_binding: None,
            session_id: session_id.to_owned(),
            parent_session_id: None,
            spawn_depth: 0,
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
        .expect("create the parent model session");
}

/// One profile turn whose parent model session exists. `mode` decides how its generation ends:
/// `Complete` or `FailAfterPrefix`. The proof runtime stands in for the native worker.
async fn profile_turn_with_parent_session(label: &str, mode: RuntimeMode) {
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
    create_readable_parent_session(&storage, &fixture, &profile_selection.parent_session_id).await;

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
    let mut harness = build_service_durable(
        store.clone(),
        process_scope,
        mode,
        catalog,
        process_store.clone(),
    );
    let outcome = create
        .run_with_configured_registry(fixture.capabilities.clone(), async {
            Ok(harness
                .service
                .launch_scoped(&profile_selection, &fixture.identity.exact)
                .await)
        })
        .await
        .expect("authenticate Workspace Create");

    let (state, reason, lane_status) = match mode {
        RuntimeMode::Complete => {
            let launched = outcome.expect("the profile turn completes and closes its model session");
            assert_eq!(launched.captured_message_count, 1);
            (
                ModelSessionState::Completed,
                "completed",
                ModelLaneStatus::Completed,
            )
        }
        RuntimeMode::FailAfterPrefix => {
            let error = outcome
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
        RuntimeMode::WaitForCancellation => unreachable!("not a mode of this proof"),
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
    assert_eq!(harness.coordinator.live_session_count(), 0);

    flush_durable(&mut harness, "profile turn process lifecycle").await;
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
    profile_turn_with_parent_session("profile-turn-complete", RuntimeMode::Complete).await;
}

/// A failed profile turn returns its own error and leaves a failed, closed model session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_surreal_profile_turn_with_parent_failure_closes_model_session() {
    profile_turn_with_parent_session("profile-turn-failure", RuntimeMode::FailAfterPrefix).await;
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
