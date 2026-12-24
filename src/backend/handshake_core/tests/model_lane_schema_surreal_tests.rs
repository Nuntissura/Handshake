//! WP-1 MT-002: Dexterity ModelLane schema/storage proof on embedded SurrealDB.
//!
//! This is the embedded-SurrealDB/EventLedger replacement for the superseded
//! `model_lane_schema_pg_tests` suite. Every test allocates one exact
//! WP-scoped namespace/database through `surreal_test_store_support`, drives
//! the production `SurrealStorage` + `ModelLaneStore` path, and reads back
//! durable rows plus their EventLedger receipts. There is no PostgreSQL,
//! SQLite, mock, in-memory, or structs-only fallback in this proof path.

mod model_lane_schema_pg_tests;
mod model_lane_cloud_support;
mod surreal_test_store_support;

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use async_trait::async_trait;
use futures::stream;
use handshake_core::kernel::{
    ArtifactRecord, ContextBundle, DummyEchoModelAdapter, KernelActor, KernelEventType,
    ModelAdapter, ModelAdapterRequest, ToolDecisionRecord,
};
use handshake_core::mcp::gate::{evaluate_kernel_tool_gate_decision, KernelMcpToolGateRequest};
use handshake_core::model_runtime::registry::RuntimeBinding as RuntimeAdapterBinding;
use handshake_core::model_runtime::{
    BaseModelTag, CancellationToken, Embedding, GenerateRequest, KvCacheHandle, KvCachePolicy, KvQuantSupport,
    LoadSpec, LoraStackHandle, ModelCapabilities, ModelId, ModelRegistration, ModelRegistryStore, ModelRuntime,
    ModelRuntimeError, OperatorId, ProviderKind, RoleBoundModelRegistration, RuntimeKind, SamplingParams, Score,
    SteeringHookHandle, TokenStream,
};
use handshake_core::process_ledger::{
    LedgerBatcher, LedgerBatcherConfig, NoopOverflowSink, ProcessEngineKind,
    ProcessOwnershipRecordId, ProcessStart, drain_and_join_ledger_writer, LedgerDrainJoinOutcome,
};
use handshake_core::storage::surreal::{
    bootstrap_model_registry_schema, RowFilter, SurrealStorage, SurrealTestInspector, SurrealProcessLedgerStore,
};
use handshake_core::test_harness::crdt_workspace::{
    AuthenticatedModelLaneFixture, AuthenticatedModelLaneTestOperation,
};
use handshake_core::swarm_orchestration::model_lane::{
    DexterityLaunchContract, LaunchAuthority, ModelLaneAuthority, ModelLaneAuthorityTestCorruption,
    ModelLaneKind, ModelLaneLocusBinding, ModelLaneMessageKind, ModelLaneMessageRecord, ModelLaneRecord,
    ModelLaneProviderKind, ModelLaneRecoveryState, ModelLaneResult, ModelLaneRoutingMetadata, ModelLaneStatus,
    ModelLaneStore, ModelLaneTarget, NewModelLane, NewModelLaneMessage, NewModelLaneRun,
    RuntimeBinding,
};
use handshake_core::swarm_orchestration::resource_scope::{
    AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, ExactResourceScopeAttribution,
    OwnerAccountId, ResourceAccessLifecycleRegistry, ResourceScope, WorkspaceScopeRef,
};
use handshake_core::swarm_orchestration::{
    LiveSession, ModelInstanceId, ModelSessionFactory, RecordingSwarmSink, RunBudget, SpawnRequest,
    SwarmConfig, SwarmCoordinator, SwarmError,
};
use serde_json::json;
use surreal_test_store_support::IsolatedSurrealTestStore;

const WP_ID: &str = "WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1";
const MT_ID: &str = "MT-002";
const TASK_BOARD_ID: &str = "task-board://wp-1";
/// Every canonical ModelLane EventLedger receipt carries this event id prefix
/// on the embedded substrate (the PostgreSQL-era `KE-` prefix is superseded).
const MODEL_LANE_EVENT_ID_PREFIX: &str = "evt-model-lane-";

/// Authenticated schema harness (MT-172 batch-13, CX-VERIFY-004). Current contract:
/// `ModelLaneStore::record_run` / `record_lane` / `record_message` / `record_prepared_launch`
/// require the original authenticated Workspace Create record-user operation
/// (swarm_orchestration/model_lane.rs record_run: "ModelLane source creation requires its original
/// authenticated Create operation"; record_lane: "ModelLane initial write requires its original
/// Create authority"), and the cloud ProjectionPlan/ConsentReceipt seed requires a record user.
/// Authority comes from the canonical shared fixture
/// `test_harness::crdt_workspace::AuthenticatedModelLaneFixture` (real Owner session, real
/// workspace producer, module schemas, active lifecycle). Writes run under Create, reads under
/// Read; negative cases run under the same Create so the denial is the dimension under test.
struct Harness {
    isolated: Option<IsolatedSurrealTestStore>,
    storage: SurrealStorage,
    scope: ResourceScope,
    lifecycle: ResourceAccessLifecycleRegistry,
    store: ModelLaneStore,
    create: AuthenticatedModelLaneTestOperation,
    read: AuthenticatedModelLaneTestOperation,
    fixture: AuthenticatedModelLaneFixture,
}

impl Harness {
    /// Every test owns an exclusive embedded store. Sharing one database across concurrent
    /// tests was measured to fail with key-value transaction conflicts, so isolation stays
    /// per test; bootstrap cost is held down by rooting stores on the artifacts drive.
    async fn create(label: &str) -> Self {
        Self::create_exclusive(label).await
    }

    async fn create_exclusive(label: &str) -> Self {
        Self::create_with_capabilities(label, &[]).await
    }

    async fn create_with_capabilities(label: &str, extra_capabilities: &[&str]) -> Self {
        let isolated = IsolatedSurrealTestStore::create()
            .await.expect("allocate exact ModelLane embedded store");
        let storage = isolated.storage().clone();
        let fixture = AuthenticatedModelLaneFixture::create(&storage, label, extra_capabilities)
            .await
            .expect("canonical authenticated ModelLane fixture");
        let create = fixture.workspace_create().await.expect("authorize canonical workspace Create");
        let read = fixture.workspace_read().await.expect("authorize canonical workspace Read");
        Self {
            isolated: Some(isolated),
            storage,
            scope: fixture.identity.scope.clone(),
            lifecycle: fixture.lifecycle.clone(),
            store: fixture.store(),
            create,
            read,
            fixture,
        }
    }

    /// Runs `operation` under the original Workspace Create with the configured capability registry.
    async fn as_create<T>(
        &self,
        operation: impl std::future::Future<Output = ModelLaneResult<T>>,
    ) -> ModelLaneResult<T> {
        self.create
            .run_with_configured_registry(self.fixture.capabilities.clone(), operation)
            .await
    }

    /// Registers `scope` as an ACTIVE authenticated context before building its store, so a
    /// cross-owner denial proves five-field ResourceScope isolation rather than an
    /// unregistered-lifecycle accident.
    fn store_for(&self, scope: ResourceScope) -> ModelLaneStore {
        register_active_context(&self.lifecycle, &scope);
        ModelLaneStore::new_scoped_with_lifecycle(self.storage.clone(), scope, self.lifecycle.clone())
    }

    /// Read-only, catalog-validated inspector over this exact namespace/database.
    fn inspector(&self) -> SurrealTestInspector {
        self.storage.test_inspector()
    }

    async fn ledger_rows_where(&self, field: &str, value: &str) -> u64 {
        let inspector = self.inspector();
        let ledger = inspector
            .table_selector("kernel_event_ledger")
            .await
            .expect("kernel_event_ledger is in the embedded catalog");
        inspector
            .row_count(
                &ledger,
                RowFilter::FieldEquals {
                    field: ledger.field(field).expect("ledger field exists"),
                    value: value.into(),
                },
            )
            .await
            .expect("count EventLedger rows")
    }

    /// The aggregate and event type of every EventLedger row on one stream.
    async fn ledger_kinds_on_stream(&self, stream: &str) -> Vec<(String, String)> {
        let inspector = self.inspector();
        let ledger = inspector.table_selector("kernel_event_ledger").await
            .expect("kernel_event_ledger is in the embedded catalog");
        let fields = ["aggregate_type", "event_type"].map(|name| ledger.field(name).expect("ledger field exists"));
        let rows = inspector.project(&ledger, &fields, RowFilter::FieldEquals {
            field: ledger.field("session_run_id").expect("ledger field exists"),
            value: stream.into(),
        }).await.expect("project the EventLedger rows of the stream");
        rows.iter().map(|row| {
            let text = |name: &str| row.values[name].as_str().expect("ledger field is text").to_owned();
            (text("aggregate_type"), text("event_type"))
        }).collect()
    }

    async fn seed_cloud_authority(&self, label: &str, lane_id: &str) {
        // The cloud ProjectionPlan/ConsentReceipt producers require a record user
        // (storage/surreal/model_lane.rs record_cloud_projection_plan): seed under Create.
        self.create.run(async {
            self.seed_cloud_authority_unscoped(label, lane_id).await;
            Ok(())
        })
        .await
        .expect("authenticate Workspace Create for the cloud authority seed");
    }

    async fn seed_cloud_authority_unscoped(&self, label: &str, lane_id: &str) {
        model_lane_cloud_support::seed_cloud_lane_authority(
            &self.store,
            model_lane_cloud_support::CloudLaneAuthoritySpec {
                run_id: &run_id(label),
                lane_id,
                model_session_id: &model_session_id_for(lane_id),
                provider_kind: ModelLaneProviderKind::OpenAi.as_str(),
                requested_model_id: MODEL_ID,
                projection_plan_id: &projection_plan_ref(label),
                consent_receipt_id: &consent_receipt_ref(label),
                event_ledger_stream_id: &stream_id(label),
                work_packet_id: WP_ID,
                micro_task_id: MT_ID,
                task_board_id: TASK_BOARD_ID,
                owner_session: &owner_session(label),
            },
        )
        .await;
    }

    async fn cleanup(mut self) {
        drop(self.store);
        drop(self.create);
        drop(self.read);
        drop(self.fixture);
        drop(self.storage);
        if let Some(isolated) = self.isolated.take() {
            isolated.shutdown_and_cleanup().await
                .expect("close and clean exact ModelLane embedded store");
        }
    }
}

#[tokio::test]
async fn model_lane_schema_persists_and_replays_eventledger_rows() {
    let label = "schema-replay";
    let mut harness = Harness::create_exclusive(label).await;
    let lane_ids = [
        default_lane_id(label),
        "lane-cloud".to_owned(),
        "lane-cli".to_owned(),
        "lane-human".to_owned(),
        "lane-subagent".to_owned(),
        "lane-validator".to_owned(),
    ];
    let run = sample_run_with_lanes(label, lane_ids.to_vec(), true);
    let message = cloud_target_message(label, &message_id(label));
    model_lane_schema_pg_tests::replay_assert!(condition, run.run_id != run.event_ledger_stream_id);
    model_lane_schema_pg_tests::replay_assert!(equal, message.to_lane, ModelLaneTarget::Lane("lane-cloud".into()));

    let stored_run = harness.create.run(harness.store.record_run(run.clone())).await
        .expect("record run");
    model_lane_schema_pg_tests::replay_assert!(condition,
        stored_run
            .event_ledger_event_id
            .starts_with(MODEL_LANE_EVENT_ID_PREFIX),
        "run must carry EventLedger evidence"
    );
    model_lane_schema_pg_tests::replay_assert!(condition, stored_run.event_ledger_seq > 0);

    // Cloud lanes fail closed unless durable ProjectionPlan/ConsentReceipt
    // authority already exists (spec 4.3.9.2.5); seed it in the same exact
    // namespace/database before the cloud lane is recorded.
    harness.seed_cloud_authority(label, "lane-cloud").await;

    let mut stored_lanes = Vec::new();
    for lane in [
        sample_lane(label),
        scoped_lane(
            label,
            "lane-cloud",
            ModelLaneKind::CloudModel,
            RuntimeBinding::Cloud,
            LaunchAuthority::CloudLane,
        ),
        scoped_lane(
            label,
            "lane-cli",
            ModelLaneKind::CliModel,
            RuntimeBinding::CliBridge,
            LaunchAuthority::CliBridge,
        ),
        scoped_lane(
            label,
            "lane-human",
            ModelLaneKind::HumanOperator,
            RuntimeBinding::Human,
            LaunchAuthority::Operator,
        ),
        scoped_lane(
            label,
            "lane-subagent",
            ModelLaneKind::Subagent,
            RuntimeBinding::Subagent,
            LaunchAuthority::SubagentManager,
        ),
        scoped_lane(
            label,
            "lane-validator",
            ModelLaneKind::Validator,
            RuntimeBinding::Validator,
            LaunchAuthority::ValidatorRunner,
        ),
    ] {
        let stored = harness.create.run(harness.store.record_lane(lane)).await.expect("record lane");
        model_lane_schema_pg_tests::replay_assert!(condition, stored
            .event_ledger_event_id
            .starts_with(MODEL_LANE_EVENT_ID_PREFIX));
        model_lane_schema_pg_tests::replay_assert!(condition, stored.event_ledger_seq > stored_run.event_ledger_seq);
        stored_lanes.push(stored);
    }

    let stored_message = harness.create.run(harness.store.record_message(message.clone())).await
        .expect("record message");
    model_lane_schema_pg_tests::replay_assert!(condition, stored_message
        .event_ledger_event_id
        .starts_with(MODEL_LANE_EVENT_ID_PREFIX));
    model_lane_schema_pg_tests::replay_assert!(condition, stored_message.event_ledger_seq > stored_run.event_ledger_seq);

    let replay = harness.read.run(harness.store.replay_run(&run.run_id)).await
        .expect("replay exact scoped run");
    model_lane_schema_pg_tests::replay_assert!(equal, replay.run.run_id, run.run_id);
    model_lane_schema_pg_tests::replay_assert!(equal, replay.lanes.len(), 6);
    model_lane_schema_pg_tests::replay_assert!(equal, replay.messages.len(), 1);
    model_lane_schema_pg_tests::replay_assert!(equal, replay.messages[0].payload_sha256, "b".repeat(64));
    // Optional-reference round-trip through record_json is proven via a
    // reference that does not claim CRDT authority. An advisory ModelLane
    // message must replay with every CRDT authority field null; a non-null one
    // would have to dereference to real persisted Yjs bytes, never to a
    // synthetic string.
    model_lane_schema_pg_tests::replay_assert!(equal,
        replay.messages[0].proposal_ref.as_deref(),
        Some(format!("proposal://mt002/{label}").as_str())
    );
    model_lane_schema_pg_tests::replay_assert!(condition,
        replay.messages[0].crdt_update_ref.is_none()
            && replay.messages[0].crdt_base_snapshot_ref.is_none()
            && replay.messages[0].crdt_state_vector.is_none()
            && replay.messages[0].crdt_proposal_ref.is_none()
            && replay.messages[0].crdt_stale_base_ref.is_none(),
        "an advisory ModelLane message must replay with null CRDT authority"
    );
    model_lane_schema_pg_tests::replay_assert!(condition,
        replay
            .messages
            .windows(2)
            .all(|pair| pair[0].event_ledger_seq <= pair[1].event_ledger_seq),
        "replay must be ordered by EventLedger sequence, not timestamps"
    );
    model_lane_schema_pg_tests::replay_assert!(condition,
        replay
            .lanes
            .windows(2)
            .all(|pair| pair[0].event_ledger_seq < pair[1].event_ledger_seq),
        "lane replay must be ordered by EventLedger sequence, not timestamps"
    );
    model_lane_schema_pg_tests::replay_assert!(equal,
        replay.lanes.iter().map(|lane| lane.kind.clone()).collect::<Vec<_>>(),
        vec![
            ModelLaneKind::LocalModel,
            ModelLaneKind::CloudModel,
            ModelLaneKind::CliModel,
            ModelLaneKind::HumanOperator,
            ModelLaneKind::Subagent,
            ModelLaneKind::Validator,
        ]
    );
    model_lane_schema_pg_tests::replay_assert!(equal,
        harness.create.run(harness.store.record_message(message.clone())).await
            .expect("identical retry"),
        stored_message
    );

    // Every durable row is event-backed in the same exact five-field scope:
    // run + six lanes + message = eight canonical receipts joined to their
    // authority rows and bound to the declared EventLedger stream.
    let receipts = harness.read.run(harness.store.test_scoped_authority_receipts(&run.run_id, 64)).await
        .expect("read exact scoped authority receipts");
    model_lane_schema_pg_tests::replay_assert!(equal, receipts.len(), 8, "run + six lanes + message must be event-backed");
    model_lane_schema_pg_tests::replay_assert!(equal,
        receipts
            .iter()
            .filter(|receipt| receipt.record_kind == "lane")
            .count(),
        6
    );
    model_lane_schema_pg_tests::replay_assert!(equal,
        receipts
            .iter()
            .filter(|receipt| receipt.record_kind == "run")
            .count(),
        1
    );
    model_lane_schema_pg_tests::replay_assert!(equal,
        receipts
            .iter()
            .filter(|receipt| receipt.record_kind == "message")
            .count(),
        1
    );
    let expected_scope = expected_scope_fields(&harness.scope);
    for receipt in &receipts {
        // Each durable row links to the canonical ledger event its own write path emits:
        // run/lane admission records MODEL_LANE_AUTHORITY_RECORDED, while a message records
        // MODEL_LANE_MESSAGE_RECORDED. Asserting one blanket type would hide that mapping.
        let expected_event_type = match receipt.record_kind.as_str() {
            "message" => "MODEL_LANE_MESSAGE_RECORDED",
            _ => "MODEL_LANE_AUTHORITY_RECORDED",
        };
        model_lane_schema_pg_tests::replay_assert!(equal,
            receipt.event_type, expected_event_type,
            "record_kind {} must be backed by its canonical event type",
            receipt.record_kind
        );
        model_lane_schema_pg_tests::replay_assert!(equal, receipt.run_id, run.run_id);
        model_lane_schema_pg_tests::replay_assert!(equal,
            [
                receipt.owner_account_id.as_str(),
                receipt.actor_principal_id.as_str(),
                receipt.authenticated_session_id.as_str(),
                receipt.access_space_id.as_str(),
                receipt.workspace_id.as_str(),
            ],
            [
                expected_scope[0].as_str(),
                expected_scope[1].as_str(),
                expected_scope[2].as_str(),
                expected_scope[3].as_str(),
                expected_scope[4].as_str(),
            ],
            "every durable ModelLane row carries the exact five-field ResourceScope"
        );
    }
    model_lane_schema_pg_tests::replay_assert!(equal,
        harness.ledger_rows_where("session_run_id", &run.event_ledger_stream_id).await,
        8,
        "run, lane, and message events must bind to the run's EventLedger stream"
    );
    model_lane_schema_pg_tests::replay_assert!(equal,
        harness
            .ledger_rows_where("session_run_id", &coordinator_session_id(label))
            .await,
        0,
        "ModelLane EventLedger rows must not use coordinator_session_id as the stream"
    );

    let catalog = harness
        .inspector()
        .table_catalog("model_lane_authority")
        .await
        .expect("model_lane_authority catalog");
    model_lane_schema_pg_tests::replay_assert!(condition, catalog.schemafull);
    let index_names: Vec<&str> = catalog
        .indexes
        .iter()
        .map(|index| index.name.as_str())
        .collect();
    for required in [
        "model_lane_authority_aggregate",
        "model_lane_authority_run",
        "model_lane_authority_idempotency",
        "model_lane_authority_event",
        "model_lane_authority_kernel_event",
    ] {
        model_lane_schema_pg_tests::replay_assert!(condition,
            index_names.contains(&required),
            "model_lane_authority must define replay/idempotency index {required}; have {index_names:?}"
        );
    }
    for scope_field in [
        "owner_account_id",
        "actor_principal_id",
        "authenticated_session_id",
        "access_space_id",
        "workspace_id",
    ] {
        model_lane_schema_pg_tests::replay_assert!(condition,
            catalog.fields.iter().any(|field| field.name == scope_field),
            "model_lane_authority must define scope field {scope_field}"
        );
    }

    for (name, columns, unique) in [
        ("aggregate", vec!["record_kind", "aggregate_id", "owner_account_id", "actor_principal_id", "authenticated_session_id", "access_space_id", "workspace_id"], true),
        ("run", vec!["record_kind", "run_id", "owner_account_id", "workspace_id", "event_seq"], false),
        ("idempotency", vec!["record_kind", "idempotency_key", "owner_account_id", "actor_principal_id", "authenticated_session_id", "access_space_id", "workspace_id"], true),
        ("event", vec!["event_id"], true),
        ("kernel_event", vec!["event_ledger_event_id"], false),
        ("recovery_order", vec!["record_kind", "run_id", "ordering_seq", "owner_account_id", "actor_principal_id", "authenticated_session_id", "access_space_id", "workspace_id"], false),
    ] {
        let full_name = format!("model_lane_authority_{name}");
        let index = catalog.indexes.iter().find(|index| index.name == full_name).expect("required exact index");
        model_lane_schema_pg_tests::replay_assert!(equal, index.columns, columns, "ordered index columns: {full_name}");
        model_lane_schema_pg_tests::replay_assert!(equal, index.kind.to_ascii_uppercase().contains("UNIQUE"), unique, "uniqueness: {full_name}");
    }
    for (name, kind) in [("record_kind", "string"), ("aggregate_id", "string"), ("run_id", "string"),
        ("idempotency_key", "string"), ("record_json", "string"), ("search_terms", "array<string>"),
        ("event_id", "string"), ("event_ledger_event_id", "record<kernel_event_ledger>"),
        ("event_seq", "int"), ("event_stream_version", "int"), ("transaction_seq", "int"),
        ("ordering_seq", "option<int>"), ("owner_account_id", "string"), ("actor_principal_id", "string"),
        ("authenticated_session_id", "string"), ("access_space_id", "string"), ("workspace_id", "string")] {
        // The pinned engine renders `option<T>` as `none | T` in its STRUCTURE catalog; accept
        // either spelling of the same optional type, never a required one (Operator
        // authorization 2026-12-15, precedent 16a61dfb knowledge_graph_tests.rs).
        let actual_kind = &catalog.fields.iter().find(|field| field.name == name).expect("typed authority field").kind;
        match kind.strip_prefix("option<").and_then(|inner| inner.strip_suffix('>')) {
            Some(inner) => { model_lane_schema_pg_tests::replay_assert!(condition,
                actual_kind == kind || *actual_kind == format!("none | {inner}"),
                "optional field {name} must stay optional {kind}, got {actual_kind}"); }
            None => { model_lane_schema_pg_tests::replay_assert!(equal, actual_kind, kind); }
        }
    }

    let ledger_catalog = harness.inspector().table_catalog("kernel_event_ledger").await
        .expect("canonical EventLedger replay catalog");
    model_lane_schema_pg_tests::replay_assert!(condition, ledger_catalog.schemafull);
    for (name, columns) in [
        ("idx_kernel_event_ledger_session", vec!["session_run_id"]),
        ("idx_kernel_event_ledger_aggregate_replay", vec!["aggregate_type", "aggregate_id", "event_sequence"]),
    ] {
        let index = ledger_catalog.indexes.iter().find(|index| index.name == name).expect("canonical stream replay index");
        model_lane_schema_pg_tests::replay_assert!(equal, index.columns, columns);
        model_lane_schema_pg_tests::replay_assert!(condition, !index.kind.to_ascii_uppercase().contains("UNIQUE"));
    }

    // This step is about the rows themselves; the product writes them only when it installs the module schemas.
    handshake_core::storage::surreal::reconcile_model_lane_schema_registry_for_test(&harness.storage).await
        .expect("seed the schema registry of the fixture");
    let registry = harness.read.run(harness.store.schema_registry_rows()).await
        .expect("read exact scoped schema registry");
    for schema_id in [
        "hsk.model_lane_run@1",
        "hsk.model_lane@1",
        "hsk.model_lane_message@1",
        "hsk.model_lane_terminal@1",
    ] {
        model_lane_schema_pg_tests::replay_assert!(condition,
            registry.iter().any(|row| row.schema_id == schema_id),
            "missing schema registry row {schema_id}"
        );
    }

    let encoded = serde_json::to_value(&replay.messages[0]).expect("message serializes");
    let decoded: ModelLaneMessageRecord =
        serde_json::from_value(encoded).expect("message deserializes");
    model_lane_schema_pg_tests::replay_assert!(equal, decoded.message_id, replay.messages[0].message_id);
    model_lane_schema_pg_tests::replay_assert!(equal, decoded, replay.messages[0]);

    drop(harness.store);
    drop(harness.create);
    drop(harness.read);
    let identity = harness.fixture.identity.clone();
    drop(harness.fixture);
    drop(harness.storage);
    let isolated = harness
        .isolated
        .as_mut()
        .expect("restart proof requires an exclusive embedded scope");
    isolated.reopen().await.expect("close and reopen same captured store configuration");
    let reopened_storage = isolated.storage().clone();
    // The canonical fixture re-attaches the same authenticated tuple to the reopened storage
    // (module schemas reconciled, tuple re-registered ACTIVE); new operations re-read the grants.
    let reopened_fixture = AuthenticatedModelLaneFixture::attach(identity, &reopened_storage).await
        .expect("canonical authenticated fixture on the reopened storage");
    let reopened_create = reopened_fixture.workspace_create().await
        .expect("reauthorize canonical workspace Create after reopen");
    let reopened_read = reopened_fixture.workspace_read().await
        .expect("reauthorize canonical workspace Read after reopen");
    register_active_context(&harness.lifecycle, &harness.scope);
    let reopened = ModelLaneStore::new_scoped_with_lifecycle(
        reopened_storage.clone(),
        harness.scope.clone(),
        harness.lifecycle.clone(),
    );
    let restarted = reopened_read
        .run(reopened.replay_run(&run.run_id))
        .await
        .expect("replay survives same-store restart");
    model_lane_schema_pg_tests::replay_assert!(equal, restarted.run, stored_run);
    model_lane_schema_pg_tests::replay_assert!(equal, restarted.lanes, stored_lanes);
    model_lane_schema_pg_tests::replay_assert!(equal, restarted.messages, vec![stored_message]);
    harness.store = reopened;
    harness.create = reopened_create;
    harness.read = reopened_read;
    harness.fixture = reopened_fixture;
    harness.storage = reopened_storage;
    harness.cleanup().await;
}

#[tokio::test]
async fn dexterity_launch_records_real_swarm_spawn_session_runtime_path() {
    let harness = Harness::create("dexterity-runtime").await;

    let bundle = ContextBundle::new(
        "KTR-MT003-RUNTIME",
        "SR-MT003-RUNTIME",
        json!({
            "visible_messages": [{"role": "user", "content": "prove Dexterity launch path"}],
            "tool_grants": ["read_trace"],
            "redactions": []
        }),
    )
    .expect("real ContextBundle");
    let adapter = DummyEchoModelAdapter::new("dummy-echo-mt003");
    let adapter_output = adapter
        .invoke(ModelAdapterRequest::new(
            bundle.clone(),
            KernelActor::ModelAdapter("dummy-echo-mt003".into()),
        ))
        .await
        .expect("real ModelAdapter invocation from ContextBundle");
    let tool_decision = ToolDecisionRecord::from_mcp_gate_decision(
        evaluate_kernel_tool_gate_decision(
            "dexterity-mt003-toolgate",
            ["read_trace".to_string()],
            KernelMcpToolGateRequest {
                tool_request_id: adapter_output.tool_request.tool_request_id.clone(),
                tool_id: adapter_output.tool_request.tool_id.clone(),
                reason: adapter_output.tool_request.reason.clone(),
            },
        ),
        KernelEventType::ToolDecisionRecorded,
    );
    let artifact_workspace = tempfile::tempdir().expect("ArtifactStore workspace");
    let artifact_record = ArtifactRecord::store_adapter_output(
        artifact_workspace.path(),
        "KTR-MT003-RUNTIME",
        "SR-MT003-RUNTIME",
        &adapter_output,
    )
    .expect("model output lands in ArtifactStore");

    let process_store = SurrealProcessLedgerStore::open(harness.storage.clone())
        .await.expect("preflight the actual durable process ledger");
    let (ledger, writer_join) = LedgerBatcher::spawn(
        Arc::new(process_store),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig { capacity: 128, ..LedgerBatcherConfig::default() },
    );
    let drain_ledger = ledger.clone();
    let unloads = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(DexterityProofFactory {
        ledger: ledger.clone(),
        unloads: unloads.clone(),
        scope: harness.scope.clone(),
    });
    let sink = Arc::new(RecordingSwarmSink::new());
    let coordinator = SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(1)),
        factory,
        sink,
        ledger,
        harness.store.clone(),
    );
    let instance_id = ModelInstanceId::new(ModelId::new_v7(), 42);
    let request = SpawnRequest::new(
        instance_id,
        RuntimeAdapterBinding::LlamaCpp,
        "KERNEL_BUILDER-MT003",
        "coordinator-session-mt003",
    )
    .with_wp(WP_ID)
    .with_mt("MT-003")
    .with_dexterity_launch(DexterityLaunchContract {
        engine_profile: None,
        engine_profile_session: None,
        run_id: "run-runtime-001".into(),
        lane_id: "lane-runtime-local".into(),
        restart_generation: 0,
        trace_id: "trace-mt003-runtime".into(),
        run_span_id: "span-runtime-run".into(),
        lane_span_id: "span-runtime-lane".into(),
        routing_policy: "single_local_runtime_spawn".into(),
        context_bundle_id: bundle.context_bundle_id.clone(),
        event_ledger_stream_id: "mlane-stream-runtime-001".into(),
        artifact_namespace: artifact_record.artifact_payload_ref.clone(),
        task_board_id: TASK_BOARD_ID.into(),
        locus_binding_ref: "locus://wp1/mt003/runtime-spawn".into(),
        role: "runtime-local-lane".into(),
        backend: "llama_cpp".into(),
        adapter_id: adapter.adapter_id().into(),
        capability_token_ids: vec!["capability://mt003/read-trace".into()],
        effective_capability_snapshot_ref: "capability-snapshot://mt003/runtime".into(),
        projection_plan_ref: None,
        consent_receipt_ref: None,
        tool_gate_decision_refs: vec![format!("toolgate://{}", tool_decision.tool_decision_id)],
        memory_pack_ref: "memory-pack://fems/mt003/runtime".into(),
        memory_pack_hash: "a".repeat(64),
        determinism_mode: "deterministic_replay".into(),
        budget_summary_ref: "budget://mt003/runtime".into(),
        candidate_model_ids: vec!["model://mt003/runtime-local".into()],
        procedural_review_status: "toolgate_context_artifact_boundaries_exercised".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: vec![],
        run_recovery_hint_ref: Some("usermanual://model-lane-schema#runtime-launch".into()),
        lane_recovery_hint_ref: Some("usermanual://model-lane-schema#lane-recovery".into()),
    });

    // The Dexterity launch persists its run/lane pair under the original authenticated
    // Workspace Create operation (as model_lane_launch_surreal_tests.rs spawn proofs).
    let spawned = harness
        .create
        .run_with_configured_registry(
            Arc::new(handshake_core::capabilities::CapabilityRegistry::new()),
            async { Ok(coordinator.spawn_session(request).await) },
        )
        .await
        .expect("authenticate Workspace Create")
        .expect("Dexterity-recorded spawn_session succeeds");
    model_lane_schema_pg_tests::runtime_assert!(equal, spawned, instance_id);
    model_lane_schema_pg_tests::runtime_assert!(equal,
        unloads.load(Ordering::SeqCst),
        0,
        "successful spawn remains live until drained"
    );

    let replay = harness.read.run(harness.store.replay_run("run-runtime-001")).await
        .expect("Dexterity replay from real spawn");
    model_lane_schema_pg_tests::runtime_assert!(equal, replay.run.context_bundle_id, bundle.context_bundle_id);
    model_lane_schema_pg_tests::runtime_assert!(equal,
        replay.run.artifact_namespace,
        artifact_record.artifact_payload_ref
    );
    model_lane_schema_pg_tests::runtime_assert!(equal, replay.run.memory_pack_hash, "a".repeat(64));
    model_lane_schema_pg_tests::runtime_assert!(equal, replay.lanes.len(), 1);
    model_lane_schema_pg_tests::runtime_assert!(equal, replay.lanes[0].lane_id, "lane-runtime-local");
    model_lane_schema_pg_tests::runtime_assert!(equal, replay.lanes[0].runtime_binding, RuntimeBinding::Local);
    model_lane_schema_pg_tests::runtime_assert!(condition, replay.lanes[0]
        .last_runtime_status_ref
        .as_deref()
        .expect("process ledger ref")
        .starts_with("process-ledger://"));
    model_lane_schema_pg_tests::runtime_assert!(equal,
        replay.lanes[0].tool_gate_decision_refs,
        vec![format!("toolgate://{}", tool_decision.tool_decision_id)]
    );
    // The launch also stores one recovery checkpoint of the lane on the run's stream. It waits only a short time for it
    // (`CHECKPOINT_LIMIT` in coordinator.rs); after that the checkpoint is stored behind the launch.
    let (checkpoints, launch_rows) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let (checkpoints, launch_rows): (Vec<_>, Vec<_>) = harness.ledger_kinds_on_stream("mlane-stream-runtime-001").await
                .into_iter().partition(|(aggregate_type, _)| aggregate_type == "recovery_checkpoint");
            if !checkpoints.is_empty() {
                return (checkpoints, launch_rows);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the recovery checkpoint of the launch is stored");
    model_lane_schema_pg_tests::runtime_assert!(equal, launch_rows.len(), 2);
    model_lane_schema_pg_tests::runtime_assert!(equal,
        checkpoints,
        [("recovery_checkpoint".to_owned(), "MODEL_LANE_RECOVERY_CHECKPOINT_RECORDED".to_owned())]
    );
    let receipts = harness.read.run(harness.store.test_scoped_authority_receipts("run-runtime-001", 16)).await
        .expect("runtime launch receipts");
    model_lane_schema_pg_tests::runtime_assert!(equal,
        receipts
            .iter()
            .map(|receipt| receipt.record_kind.as_str())
            .collect::<Vec<_>>(),
        vec!["run", "lane", "recovery_checkpoint"],
        "the run, lane and checkpoint events of the launch must bind to the run's EventLedger stream"
    );
    // Master Spec 5.7.1: ProcessOwnershipLedger `parent_session_id` is the governed session that
    // spawned the process, so the process-ownership mirror row (storage/surreal/process_ledger.rs,
    // session_run_id = parent_session_id) correctly sits on the coordinator stream. No Dexterity
    // ModelLane row may use it: the only rows there are the exact process mirror rows.
    let coordinator_stream_rows = {
        let inspector = harness.inspector();
        let ledger = inspector.table_selector("kernel_event_ledger").await
            .expect("kernel_event_ledger is in the embedded catalog");
        let fields = ["event_type", "aggregate_type", "source_component"].iter()
            .map(|name| ledger.field(name).expect("ledger field exists")).collect::<Vec<_>>();
        inspector.project(&ledger, &fields, RowFilter::FieldEquals {
            field: ledger.field("session_run_id").expect("ledger field exists"),
            value: "coordinator-session-mt003".to_owned().into(),
        }).await.expect("project coordinator-stream EventLedger rows")
    };
    let field = |row: &handshake_core::storage::surreal::ProjectedRow, name: &str| {
        row.values.get(name).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned()
    };
    model_lane_schema_pg_tests::runtime_assert!(equal,
        coordinator_stream_rows.iter()
            .filter(|row| field(row, "aggregate_type") != "process_ownership"
                || field(row, "source_component") != "process_ledger")
            .count(),
        0,
        "Dexterity EventLedger rows must not use coordinator_session_id as the stream"
    );
    model_lane_schema_pg_tests::runtime_assert!(equal,
        coordinator_stream_rows.iter().map(|row| field(row, "event_type")).collect::<Vec<_>>(),
        vec!["PROCESS_START".to_owned()],
        "the coordinator stream holds exactly the live spawn's process-ownership START mirror row"
    );

    coordinator
        .drain_all()
        .await
        .expect("drain Dexterity proof session");
    model_lane_schema_pg_tests::runtime_assert!(equal,
        unloads.load(Ordering::SeqCst),
        1,
        "runtime proof factory must unload the real LiveSession"
    );
    model_lane_schema_pg_tests::runtime_assert!(condition, matches!(drain_and_join_ledger_writer(&drain_ledger, writer_join,
        std::time::Duration::from_secs(5)).await, LedgerDrainJoinOutcome::Flushed));
    drop(coordinator);
    drop(drain_ledger);
    harness.cleanup().await;
}

#[tokio::test]
async fn model_lane_schema_serializes_competing_terminal_updates() {
    let label = "terminal-race";
    let harness = Harness::create(label).await;
    let run = sample_run(label);
    let lane = sample_lane(label);
    let (_, created_lane) = harness
        .as_create(harness.store.record_prepared_launch((run.clone(), lane.clone())))
        .await
        .expect("record terminal race launch");

    let cancel_store = harness.store.clone();
    let fail_store = harness.store.clone();
    let cancel_lane = lane.lane_id.clone();
    let fail_lane = lane.lane_id.clone();
    let (cancelled, failed) = tokio::join!(
        harness.as_create(async move {
            cancel_store
                .record_lane_terminal_status(
                    &cancel_lane,
                    ModelLaneStatus::Cancelled,
                    "operator_cancelled_terminal_race",
                )
                .await
        }),
        harness.as_create(async move {
            fail_store
                .record_lane_terminal_status(
                    &fail_lane,
                    ModelLaneStatus::Failed,
                    "runtime_failed_terminal_race",
                )
                .await
        })
    );

    let mut terminal_statuses = Vec::new();
    let mut conflict_count = 0usize;
    for result in [cancelled, failed] {
        match result {
            Ok(record) => terminal_statuses.push(record.status.clone()),
            Err(err) => {
                let text = err.to_string();
                model_lane_schema_pg_tests::terminal_assert!(condition,
                    text.contains("already terminal")
                        || text.contains("changed while the lane transition was committing"),
                    "expected terminal idempotency/compare-and-set conflict, got {err}"
                );
                conflict_count += 1;
            }
        }
    }
    model_lane_schema_pg_tests::terminal_assert!(equal,
        terminal_statuses.len(),
        1,
        "exactly one competing terminal update may win"
    );
    model_lane_schema_pg_tests::terminal_assert!(equal,
        conflict_count, 1,
        "exactly one competing terminal update must fail closed"
    );
    let winning_status = terminal_statuses[0].clone();
    model_lane_schema_pg_tests::terminal_assert!(condition,
        winning_status == ModelLaneStatus::Cancelled || winning_status == ModelLaneStatus::Failed,
        "winning terminal status must be one submitted by the race"
    );

    let replay = harness
        .read
        .run(harness.store.replay_run(&run.run_id))
        .await
        .expect("replay terminal race run");
    model_lane_schema_pg_tests::terminal_assert!(equal, replay.lanes.len(), 1);
    model_lane_schema_pg_tests::terminal_assert!(equal, replay.lanes[0].status, winning_status);
    if replay.lanes[0].status == ModelLaneStatus::Failed {
        model_lane_schema_pg_tests::terminal_assert!(equal,
            replay.lanes[0].startup_failure_ref.as_deref(),
            Some(format!("terminal-failure://dexterity/{}", lane.lane_id).as_str())
        );
    }
    model_lane_schema_pg_tests::terminal_assert!(equal,
        harness.ledger_rows_where("aggregate_id", &lane.lane_id).await,
        2,
        "competing terminal updates must append exactly one terminal EventLedger row after the lane's creation row"
    );
    let lane_receipt = harness
        .store
        .test_scoped_authority_receipts(&run.run_id, 16)
        .await
        .expect("terminal receipts")
        .into_iter()
        .find(|receipt| receipt.record_kind == "lane")
        .expect("lane receipt");
    model_lane_schema_pg_tests::terminal_assert!(equal, lane_receipt.event_type, "MODEL_LANE_AUTHORITY_REPLACED");
    model_lane_schema_pg_tests::terminal_assert!(equal,
        lane_receipt.event_id,
        replay.lanes[0].event_ledger_event_id,
        "the winning terminal receipt is the lane's canonical EventLedger event"
    );

    let winning_reason = if winning_status == ModelLaneStatus::Failed {
        "runtime_failed_terminal_race"
    } else { "operator_cancelled_terminal_race" };
    assert_terminal_payload(&harness, &replay.lanes[0], &created_lane, winning_reason).await;

    let failed_label = "terminal-failed";
    let failed_lane_id = "lane-terminal-failed";
    let failed_run = sample_run_with_lanes(failed_label, vec![failed_lane_id.to_owned()], true);
    let failed_lane = scoped_lane(
        failed_label,
        failed_lane_id,
        ModelLaneKind::CloudModel,
        RuntimeBinding::Cloud,
        LaunchAuthority::CloudLane,
    );
    harness
        .seed_cloud_authority(failed_label, failed_lane_id)
        .await;
    let (_, failed_created_lane) = harness
        .as_create(harness.store.record_prepared_launch((failed_run.clone(), failed_lane)))
        .await
        .expect("record deterministic failed terminal launch");
    let failed_terminal = harness
        .as_create(harness.store.record_lane_terminal_status(
            failed_lane_id,
            ModelLaneStatus::Failed,
            "runtime_failed_terminal_ref",
        ))
        .await
        .expect("record deterministic failed terminal status");
    model_lane_schema_pg_tests::terminal_assert!(equal, failed_terminal.status, ModelLaneStatus::Failed);
    model_lane_schema_pg_tests::terminal_assert!(equal, failed_terminal.failstate_code.as_deref(), Some("failed"));
    model_lane_schema_pg_tests::terminal_assert!(equal,
        failed_terminal.startup_failure_ref.as_deref(),
        Some("terminal-failure://dexterity/lane-terminal-failed")
    );
    model_lane_schema_pg_tests::terminal_assert!(equal,
        harness.ledger_rows_where("aggregate_id", failed_lane_id).await,
        2,
        "failed terminal update must append exactly one failed terminal EventLedger row"
    );
    let failed_replay = harness
        .read
        .run(harness.store.replay_run(&failed_run.run_id))
        .await
        .expect("replay failed terminal run");
    model_lane_schema_pg_tests::terminal_assert!(equal, failed_replay.lanes.len(), 1);
    model_lane_schema_pg_tests::terminal_assert!(equal, failed_replay.lanes[0], failed_terminal);
    // A cloud reason can carry raw provider text, so the ledger stores the ending itself, not the given reason.
    assert_terminal_payload(&harness, &failed_terminal, &failed_created_lane, "failed").await;

    let completed_label = "terminal-completed";
    let completed_run = sample_run(completed_label);
    let completed_lane = sample_lane(completed_label);
    let completed_lane_id = completed_lane.lane_id.clone();
    let (_, completed_created_lane) = harness
        .as_create(harness.store.record_prepared_launch((completed_run.clone(), completed_lane)))
        .await.expect("record deterministic completed terminal launch");
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_created_lane.status, ModelLaneStatus::Ready);
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_created_lane.recovery_state, ModelLaneRecoveryState::Restartable);
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_created_lane.failstate_code, None);
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_created_lane.startup_failure_ref, None);
    let completed_terminal = harness.as_create(harness.store.record_lane_terminal_status(
        &completed_lane_id, ModelLaneStatus::Completed, "runtime_completed_terminal_ref"
    )).await.expect("record deterministic completed terminal status");
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_terminal.status, ModelLaneStatus::Completed);
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_terminal.failstate_code, None);
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_terminal.startup_failure_ref, None);
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_terminal.recovery_state, ModelLaneRecoveryState::Terminal);
    model_lane_schema_pg_tests::terminal_assert!(equal,
        harness.ledger_rows_where("aggregate_id", &completed_lane_id).await, 2,
        "completed terminal update appends exactly one replacement after creation");
    let completed_replay = harness.read.run(harness.store.replay_run(&completed_run.run_id)).await
        .expect("replay completed terminal run");
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_replay.lanes.len(), 1);
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_replay.lanes[0], completed_terminal);
    let completed_receipt = harness.store.test_scoped_authority_receipts(&completed_run.run_id, 16)
        .await.expect("completed terminal receipts").into_iter()
        .find(|receipt| receipt.record_kind == "lane").expect("completed lane receipt");
    model_lane_schema_pg_tests::terminal_assert!(equal, completed_receipt.event_type, "MODEL_LANE_AUTHORITY_REPLACED");
    model_lane_schema_pg_tests::terminal_assert!(equal,
        completed_receipt.event_id, completed_terminal.event_ledger_event_id);
    assert_terminal_payload(&harness, &completed_terminal, &completed_created_lane,
        "runtime_completed_terminal_ref").await;
    harness.cleanup().await;
}

#[tokio::test]
async fn model_lane_schema_rejects_missing_locus_binding_and_idempotency_conflict() {
    let label = "schema-denials";
    let harness = Harness::create(label).await;
    let store = harness.store.clone();

    let mut missing_locus = sample_run("missing-locus");
    missing_locus.locus_binding = None;
    let err = harness.create.run(store.record_run(missing_locus)).await
        .expect_err("missing Locus binding must fail closed before persistence");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("locus"),
        "expected Locus validation error, got {err}"
    );

    let mut mismatched_locus = sample_run("mismatched-locus");
    mismatched_locus
        .locus_binding
        .as_mut()
        .expect("sample has locus")
        .work_packet_id = "WP-WRONG".into();
    let err = harness.create.run(store.record_run(mismatched_locus)).await
        .expect_err("mismatched Locus WP must fail closed");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("work_packet_id"),
        "expected Locus WP validation error, got {err}"
    );

    let err = harness.create.run(store.record_prepared_launch((
            sample_run("prepared-mismatch-run"),
            sample_lane("prepared-mismatch-lane"),
        ))).await
        .expect_err("prepared launch must reject mismatched run/lane ids");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("run_id"),
        "expected prepared pair run_id validation error, got {err}"
    );

    let run = sample_run_with_lanes(
        label,
        vec![default_lane_id(label), "lane-cloud".to_owned()],
        true,
    );
    harness.create.run(store.record_run(run.clone())).await
        .expect("record canonical run");
    let mut divergent_run_retry = run.clone();
    divergent_run_retry.idempotency_key = "idem-run-divergent".into();
    let err = harness.create.run(store.record_run(divergent_run_retry)).await
        .expect_err("same run_id with divergent idempotency must fail closed");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("idempotency"),
        "expected run idempotency conflict, got {err}"
    );
    harness.create.run(store.record_lane(sample_lane(label))).await
        .expect("record source lane");
    harness.seed_cloud_authority(label, "lane-cloud").await;
    harness.create.run(store.record_lane(scoped_lane(
            label,
            "lane-cloud",
            ModelLaneKind::CloudModel,
            RuntimeBinding::Cloud,
            LaunchAuthority::CloudLane,
        ))).await
        .expect("record cloud lane");

    let mut unsupported_provider = scoped_lane(
        label,
        "lane-provider-other",
        ModelLaneKind::LocalModel,
        RuntimeBinding::Local,
        LaunchAuthority::ModelRuntime,
    );
    unsupported_provider.provider_kind = ModelLaneProviderKind::Other;
    let err = harness.create.run(store.record_lane(unsupported_provider)).await
        .expect_err("unsupported provider must fail closed");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("provider_kind"),
        "expected provider validation error, got {err}"
    );

    let mut missing_capability_snapshot = scoped_lane(
        label,
        "lane-missing-capability",
        ModelLaneKind::LocalModel,
        RuntimeBinding::Local,
        LaunchAuthority::ModelRuntime,
    );
    missing_capability_snapshot.effective_capability_snapshot_ref = None;
    let err = harness.create.run(store.record_lane(missing_capability_snapshot)).await
        .expect_err("missing capability snapshot must fail closed");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string()
            .contains("effective_capability_snapshot_ref"),
        "expected capability validation error, got {err}"
    );

    let mut missing_hash = sample_message_with(label, "msg-missing-hash");
    missing_hash.payload_sha256.clear();
    let err = harness.create.run(store.record_message(missing_hash)).await
        .expect_err("missing payload hash must fail closed");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("payload_sha256"),
        "expected payload hash validation error, got {err}"
    );

    let mut missing_crdt = crdt_posture_message(label, "msg-missing-crdt");
    missing_crdt.crdt_base_snapshot_ref = None;
    let err = harness.create.run(store.record_message(missing_crdt)).await
        .expect_err("proposal missing CRDT base snapshot must fail closed");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("crdt_base_snapshot_ref"),
        "expected CRDT validation error, got {err}"
    );

    let mut non_proposal_with_partial_crdt = crdt_posture_message(label, "msg-partial-crdt-status");
    non_proposal_with_partial_crdt.kind = ModelLaneMessageKind::Status;
    non_proposal_with_partial_crdt.crdt_base_snapshot_ref = None;
    let err = harness.create.run(store.record_message(non_proposal_with_partial_crdt)).await
        .expect_err("every CRDT-targeting message kind must fail closed on partial metadata");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("crdt_base_snapshot_ref"),
        "expected kind-independent CRDT validation error, got {err}"
    );

    let mut missing_state_vector = crdt_posture_message(label, "msg-missing-state-vector");
    missing_state_vector.crdt_state_vector = None;
    let err = harness.create.run(store.record_message(missing_state_vector)).await
        .expect_err("CRDT update requires its state vector");
    model_lane_schema_pg_tests::denial_assert!(condition, err.to_string().contains("crdt_state_vector"),
        "expected state-vector completeness denial, got {err}");

    // Partial-CRDT admission is refused by two independent fail-closed layers
    // (the synchronous completeness check and the durable authority
    // resolution); both name the missing `crdt_update_ref`, so the assertion
    // is pinned to that shared invariant rather than one layer's wording.
    let mut proposal_ref_only = crdt_posture_message(label, "msg-crdt-proposal-ref-only");
    proposal_ref_only.crdt_update_ref = None;
    proposal_ref_only.crdt_base_snapshot_ref = None;
    proposal_ref_only.crdt_state_vector = None;
    proposal_ref_only.crdt_stale_base_ref = None;
    let err = harness.create.run(store.record_message(proposal_ref_only)).await
        .expect_err("proposal-only CRDT metadata must not bypass authority resolution");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("crdt_update_ref"),
        "expected proposal-only CRDT validation error naming crdt_update_ref, got {err}"
    );

    let mut stale_ref_only = crdt_posture_message(label, "msg-crdt-stale-ref-only");
    stale_ref_only.crdt_update_ref = None;
    stale_ref_only.crdt_base_snapshot_ref = None;
    stale_ref_only.crdt_state_vector = None;
    stale_ref_only.crdt_proposal_ref = None;
    stale_ref_only.crdt_stale_base_ref = Some("crdt-stale-base://mt002/stale-only".into());
    let err = harness.create.run(store.record_message(stale_ref_only)).await
        .expect_err("stale-only CRDT metadata must not bypass authority resolution");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("crdt_update_ref"),
        "expected stale-only CRDT validation error naming crdt_update_ref, got {err}"
    );

    let mut advisory_proposal =
        cloud_target_message(label, "msg-advisory-proposal-without-crdt");
    advisory_proposal.proposal_ref = None;
    advisory_proposal.authority = ModelLaneAuthority::Advisory;
    advisory_proposal.idempotency_key = "idem-message-mt002-advisory-without-crdt".into();
    harness.create.run(store.record_message(advisory_proposal)).await
        .expect("ordinary advisory Proposal without CRDT posture is valid");

    let mut malformed_trace = sample_message_with(label, "msg-malformed-trace");
    malformed_trace.parent_span_id = Some(malformed_trace.message_span_id.clone());
    let err = harness.create.run(store.record_message(malformed_trace)).await
        .expect_err("malformed trace linkage must fail closed");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("parent_span_id"),
        "expected span validation error, got {err}"
    );

    let first = cloud_target_message(label, &message_id(label));
    let left_store = store.clone();
    let right_store = store.clone();
    let (first_left, first_right) = (first.clone(), first);
    let create = &harness.create;
    let (left, right) = tokio::join!(
        async move { create.run(left_store.record_message(first_left)).await },
        async move { create.run(right_store.record_message(first_right)).await }
    );
    let left = left.expect("left concurrent message insert");
    let right = right.expect("right concurrent idempotent replay");
    model_lane_schema_pg_tests::denial_assert!(equal, left.message_id, message_id(label));
    model_lane_schema_pg_tests::denial_assert!(equal, right.message_id, message_id(label));
    model_lane_schema_pg_tests::denial_assert!(equal, left.event_ledger_event_id, right.event_ledger_event_id);
    model_lane_schema_pg_tests::denial_assert!(equal, harness.ledger_rows_where("event_id", &left.event_ledger_event_id).await, 1,
        "same-key concurrency creates one canonical receipt");
    let message_receipts = harness.read.run(store.test_scoped_authority_receipts(&run.run_id, 32)).await
        .expect("message receipts after concurrent retry")
        .into_iter()
        .filter(|receipt| receipt.record_kind == "message")
        .count();
    model_lane_schema_pg_tests::denial_assert!(equal,
        message_receipts, 2,
        "the advisory proposal plus one concurrent same-key insert must produce exactly two EventLedger rows"
    );

    let canonical_key = cloud_target_message(label, &message_id(label)).idempotency_key;
    let mut retry = cloud_target_message(label, "msg-retry");
    retry.idempotency_key = canonical_key.clone();
    let replayed = harness.create.run(store.record_message(retry)).await
        .expect("same idempotency key + same payload is idempotent");
    model_lane_schema_pg_tests::denial_assert!(equal, replayed.message_id, message_id(label));

    let mut conflicting = cloud_target_message(label, "msg-conflict");
    conflicting.idempotency_key = canonical_key;
    conflicting.payload_sha256 = "f".repeat(64);
    let err = harness.create.run(store.record_message(conflicting)).await
        .expect_err("same idempotency key + different payload must fail closed");
    model_lane_schema_pg_tests::denial_assert!(condition,
        err.to_string().contains("idempotency"),
        "expected idempotency conflict, got {err}"
    );

    let coordinator_label = "coordinator-positive";
    let coordinator_run = sample_run(coordinator_label);
    harness.create.run(store.record_prepared_launch((coordinator_run.clone(), sample_lane(coordinator_label)))).await
        .expect("separate exact-scoped Coordinator launch pair");
    let coordinator_message = harness.create.run(store.record_message(sample_message_with(coordinator_label, "msg-coordinator-positive"))).await
        .expect("positive Coordinator-target message remains supported");
    model_lane_schema_pg_tests::denial_assert!(equal,
        coordinator_message.to_lane, ModelLaneTarget::Coordinator);
    model_lane_schema_pg_tests::denial_assert!(equal,
        coordinator_message.routing.as_ref().expect("Coordinator routing").target_session,
        coordinator_session_id(coordinator_label));
    let coordinator_replay = harness.read.run(store.replay_run(&coordinator_run.run_id)).await
        .expect("separate Coordinator run replays");
    model_lane_schema_pg_tests::denial_assert!(equal, coordinator_replay.messages.len(), 1);
    model_lane_schema_pg_tests::denial_assert!(equal,
        coordinator_replay.messages[0], coordinator_message);
    model_lane_schema_pg_tests::denial_assert!(equal,
        harness.ledger_rows_where("event_id", &coordinator_message.event_ledger_event_id).await, 1);

    let incomplete = ResourceScope::new(OwnerAccountId::mint(), ActorPrincipalId::mint());
    let incomplete_store = ModelLaneStore::new_scoped(harness.storage.clone(), incomplete);
    let denied = harness
        .create
        .run(incomplete_store.record_run(sample_run("incomplete-scope")))
        .await
        .expect_err("incomplete five-field scope must fail closed");
    model_lane_schema_pg_tests::denial_assert!(condition, denied.to_string().contains("exact owner"));
    drop(store);
    harness.cleanup().await;
}

#[tokio::test]
async fn model_lane_schema_isolates_all_five_scope_fields_with_equal_logical_ids() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneError, ModelLaneNavigationLookup, ModelLaneNavigationProjection,
    };
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneIdentity;

    const NAVIGATION: &str = "model_lane.navigation.read";
    let harness = Harness::create_with_capabilities("scope-owner", &[NAVIGATION]).await;
    let run = sample_run("scope-collision");
    let owner_record = harness
        .as_create(harness.store.record_run(run.clone()))
        .await
        .expect("owner stores run");
    assert_eq!(harness.ledger_rows_where("aggregate_id", &run.run_id).await, 1);

    // A scope that differs in one field only cannot read the row, and the owner's own operation cannot
    // write the equal logical id into it: the database refuses the receipt, so nothing is stored.
    for foreign in one_field_mismatches(&harness.scope) {
        let foreign_store = harness.store_for(foreign);
        assert!(foreign_store.replay_run(&run.run_id).await.is_err());
        let forged = harness
            .as_create(foreign_store.record_run(run.clone()))
            .await
            .expect_err("an operation cannot write into a scope that is not its own");
        assert!(forged.to_string().contains("HSK-R172-RUN-CREATE-LEDGER-MISSING"), "{forged}");
        assert!(foreign_store.replay_run(&run.run_id).await.is_err());
        assert_eq!(harness.ledger_rows_where("aggregate_id", &run.run_id).await, 1);
    }

    // The equal logical id is independent in every other exact scope that has its own authority: another
    // workspace of the same session, another session of the same Principal in the same workspace, and
    // another account. An owner, Principal or AccessSpace cannot differ alone, because a session has
    // exactly one of each; the account case changes all five fields.
    let identity = &harness.fixture.identity;
    let workspace = AuthenticatedModelLaneTestOperation::create_workspace(
        &harness.storage,
        &identity.session_token,
        &identity.channel_binding_hash,
        handshake_core::storage::NewWorkspace { name: "scope-second-workspace".into() },
    )
    .await
    .expect("the owner session creates its second workspace");
    let session = harness
        .storage
        .issue_authenticated_session(
            &identity.account_id,
            &identity.principal_id,
            &identity.access_space_id,
            Some(&identity.channel_binding_hash),
            std::time::Duration::from_secs(3600),
        )
        .await
        .expect("the owner Principal opens its second session");
    let attached = |scope: ResourceScope, workspace_id: String, session_id: String, session_token: String| {
        register_active_context(&harness.lifecycle, &scope);
        AuthenticatedModelLaneFixture {
            storage: harness.storage.clone(),
            lifecycle: harness.lifecycle.clone(),
            capabilities: harness.fixture.capabilities.clone(),
            identity: AuthenticatedModelLaneIdentity {
                exact: ExactResourceScopeAttribution::try_from_resource_scope(&scope).expect("complete scope"),
                scope,
                workspace_id,
                session_id,
                session_token,
                ..identity.clone()
            },
        }
    };
    let second_session = uuid::Uuid::parse_str(&session.session_id).expect("session UUID");
    let others = [
        ("workspace", attached(
            harness.scope.clone().with_workspace(WorkspaceScopeRef::new(workspace.id.clone()).expect("workspace id")),
            workspace.id.clone(), identity.session_id.clone(), identity.session_token.clone(),
        )),
        ("session", attached(
            harness.scope.clone().with_session(AuthenticatedSessionRef::from_uuid(second_session)),
            identity.workspace_id.clone(), session.session_id.clone(), session.token.clone(),
        )),
        ("account", AuthenticatedModelLaneFixture::create(&harness.storage, "scope-other-account", &[])
            .await
            .expect("another authenticated account")),
    ];
    let mut stored = Vec::new();
    for (dimension, other) in &others {
        let create = other.workspace_create().await.expect("authorize the other Workspace Create");
        let read = other.workspace_read().await.expect("authorize the other Workspace Read");
        let store = other.store();
        assert!(read.run(store.replay_run(&run.run_id)).await.is_err(), "{dimension}: the owner run is not visible");
        let record = create
            .run_with_configured_registry(other.capabilities.clone(), store.record_run(run.clone()))
            .await
            .unwrap_or_else(|error| panic!("{dimension}: the same logical id is independent: {error}"));
        assert_eq!(record.inner, run);
        assert_ne!(record.event_ledger_event_id, owner_record.event_ledger_event_id);
        // Navigation counts distinct run ids, so only a different run id can collide on the work packet id.
        let collision = sample_run(&format!("scope-collision-{dimension}"));
        assert_ne!(collision.run_id, run.run_id);
        assert_eq!(collision.work_packet_id, run.work_packet_id);
        create
            .run_with_configured_registry(other.capabilities.clone(), store.record_run(collision.clone()))
            .await
            .unwrap_or_else(|error| panic!("{dimension}: a run on the same work packet: {error}"));
        read.run(store.replay_run(&collision.run_id))
            .await
            .unwrap_or_else(|error| panic!("{dimension}: its own run is readable: {error}"));
        stored.push((*dimension, store, read, record, collision.run_id));
        assert_eq!(
            harness.ledger_rows_where("aggregate_id", &run.run_id).await,
            1 + stored.len() as u64,
            "{dimension}: one receipt of its own"
        );
    }
    for (dimension, store, read, record, _) in &stored {
        assert_eq!(
            &read.run(store.replay_run(&run.run_id)).await.expect("each scope replays its own run").run,
            record,
            "{dimension}"
        );
    }
    assert_eq!(
        harness
            .read
            .run(harness.store.replay_run(&run.run_id))
            .await
            .expect("owner remains available")
            .run,
        owner_record
    );

    // Runs of other scopes on the same work packet do not make the owner's lookup ambiguous.
    let navigation = harness
        .fixture
        .operation(ResourceKind::Workspace, &identity.workspace_id, ResourceAction::Read, NAVIGATION)
        .await
        .expect("authorize canonical workspace navigation");
    let registry = || harness.fixture.capabilities.clone();
    let lookup = || {
        navigation.run_with_configured_registry(registry(), harness.store.navigation_by_lookup(
            ModelLaneNavigationLookup { wp_id: Some(WP_ID.into()), ..Default::default() },
        ))
    };
    let assert_owner_run = |projection: ModelLaneNavigationProjection| {
        let found = projection.run.expect("the lookup returns a run");
        assert_eq!(found.run_id, run.run_id);
        assert_eq!(found.source.event_ledger_event_id, owner_record.event_ledger_event_id);
    };
    assert_owner_run(lookup().await.expect("only the owner's run counts"));

    // A foreign run looks absent, and it still does when its receipt is damaged.
    let absent = |run_id: String| {
        let (navigation, registry, store) = (&navigation, registry(), &harness.store);
        async move {
            let denied = navigation
                .run_with_configured_registry(registry, store.navigation_by_run(&run_id))
                .await
                .expect_err("the owner has no such run");
            assert!(matches!(denied, ModelLaneError::NotFound(_)), "{run_id}: {denied}");
            denied.to_string()
        }
    };
    let never_stored = absent(run_id("scope-never-stored")).await;
    for (dimension, store, read, _, foreign_run_id) in &stored {
        assert_eq!(absent(foreign_run_id.clone()).await, never_stored, "{dimension}: foreign");
        store
            .test_corrupt_scoped_authority("run", foreign_run_id, ModelLaneAuthorityTestCorruption::ReceiptScope)
            .await
            .expect("damage the receipt of the foreign run");
        assert!(read.run(store.replay_run(foreign_run_id)).await.is_err(), "{dimension}: the run is damaged");
        assert_eq!(absent(foreign_run_id.clone()).await, never_stored, "{dimension}: foreign and damaged");
    }
    assert_owner_run(lookup().await.expect("damaged foreign runs do not count either"));

    // The same lookup is ambiguous as soon as the owner itself has a second run on the work packet.
    harness
        .as_create(harness.store.record_run(sample_run("scope-owner-second")))
        .await
        .expect("owner stores a second run on the work packet");
    let ambiguous = lookup().await.expect_err("two runs of the owner match");
    assert!(matches!(ambiguous, ModelLaneError::AmbiguousLookup(_)), "{ambiguous}");
    drop((navigation, stored, others));
    harness.cleanup().await;
}

#[tokio::test]
async fn model_lane_schema_denies_incomplete_attribution_rows_without_grandfathering() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;

    const NAVIGATION: &str = "model_lane.navigation.read";
    let label = "legacy-attribution";
    let harness = Harness::create_with_capabilities(label, &[NAVIGATION]).await;
    let run = sample_run(label);
    let lane = sample_lane(label);
    let message = sample_message(label);
    harness.create.run_with_configured_registry(harness.fixture.capabilities.clone(),
        harness.store.record_prepared_launch((run.clone(), lane.clone())))
        .await
        .expect("owner records launch pair");
    harness.create.run(harness.store.record_message(message.clone())).await.expect("owner records a message");
    let before = harness.read.run(harness.store.replay_run(&run.run_id))
        .await
        .expect("owner replay before fixture");
    assert_eq!(before.messages.len(), 1);
    // Navigation admits only its own capability; without it every lookup is refused, intact or not.
    let navigation = harness.fixture.operation(ResourceKind::Workspace, &harness.fixture.identity.workspace_id,
        ResourceAction::Read, NAVIGATION).await.expect("authorize canonical workspace navigation");
    let registry = || harness.fixture.capabilities.clone();
    navigation.run_with_configured_registry(registry(), harness.store.navigation_by_run(&run.run_id)).await
        .expect("navigate the intact run");
    navigation.run_with_configured_registry(registry(), harness.store.navigation_by_message(&message.message_id)).await
        .expect("navigate the intact message");
    let expected = expected_scope_fields(&harness.scope);
    let assert_no_leak = |denied: &ModelLaneError| {
        let denied = denied.to_string();
        for identifier in &expected {
            assert!(!denied.contains(identifier.as_str()), "denial must not leak scope identifier {identifier}");
        }
        assert!(!denied.contains("legacy-unattributed"));
    };
    let inspector = harness.inspector();
    let authority = inspector
        .table_selector("model_lane_authority")
        .await
        .expect("model_lane_authority selector");
    let fields = [
        "owner_account_id",
        "actor_principal_id",
        "authenticated_session_id",
        "access_space_id",
        "workspace_id",
    ]
    .iter()
    .map(|field| authority.field(field).expect("scope field selector"))
    .collect::<Vec<_>>();
    let stored_scope = |aggregate_id: String| {
        let (inspector, authority, fields) = (&inspector, &authority, &fields);
        async move {
            let rows = inspector
                .project(
                    authority,
                    fields,
                    RowFilter::FieldEquals {
                        field: authority.field("aggregate_id").expect("aggregate_id"),
                        value: aggregate_id.as_str().into(),
                    },
                )
                .await
                .expect("project the stored row");
            assert_eq!(rows.len(), 1, "exactly one {aggregate_id} row is stored");
            ["owner_account_id", "actor_principal_id", "authenticated_session_id", "access_space_id", "workspace_id"]
                .map(|field| rows[0].values[field].clone())
        }
    };
    let intact = expected.clone().map(|value| json!(value));

    // The SCHEMAFULL authority table refuses a blank attribution field outright:
    // the fixture seam must fail and leave the launch pair readable unchanged.
    let blank = harness
        .store
        .test_corrupt_scoped_authority(
            "lane",
            &lane.lane_id,
            ModelLaneAuthorityTestCorruption::BlankAttribution,
        )
        .await
        .expect_err("embedded schema must refuse a blank scope field");
    assert!(
        blank.to_string().contains("owner_account_id") && blank.to_string().contains("must conform to"),
        "the blank field itself must be refused: {blank}"
    );
    assert!(
        !blank.to_string().contains(&harness_scope_owner(&harness)),
        "blank-attribution denial must not echo the owner account id"
    );
    assert_eq!(stored_scope(lane.lane_id.clone()).await, intact);

    // A stored run row cannot lose its attribution at all: the table EVENT refuses the change, even for the
    // store owner. No consumer can therefore be tested against such a run row; the message row below
    // carries that proof, and the run is denied through its receipt at the end.
    let refused = harness
        .store
        .test_corrupt_scoped_authority(
            "run",
            &run.run_id,
            ModelLaneAuthorityTestCorruption::IncompleteAttribution,
        )
        .await
        .expect_err("a stored run row must keep its attribution");
    assert!(refused.to_string().contains("HSK-403-RUN-ATTACHMENT"), "{refused}");
    assert_no_leak(&refused);
    assert_eq!(stored_scope(run.run_id.clone()).await, intact);
    assert_eq!(
        harness.read.run(harness.store.replay_run(&run.run_id))
            .await
            .expect("both refusals are non-mutating"),
        before
    );

    // Seed exactly one deliberately incomplete-attribution row in the same
    // namespace/database: the owner's message row loses its authenticated session
    // and AccessSpace attribution, structurally like a row that predates
    // five-field attribution.
    harness
        .store
        .test_corrupt_scoped_authority(
            "message",
            &message.message_id,
            ModelLaneAuthorityTestCorruption::IncompleteAttribution,
        )
        .await
        .expect("seed one incomplete-attribution message row");

    // The fixture must actually be incomplete, or this proves nothing.
    let mut incomplete = intact.clone();
    incomplete[2] = json!("legacy-unattributed");
    incomplete[3] = json!("legacy-unattributed");
    assert_eq!(stored_scope(message.message_id.clone()).await, incomplete);

    // LAYER 1: the owner scope cannot see it, signed in or as the store owner, and the denial leaks nothing.
    for replay in [
        harness.read.run(harness.store.replay_run(&run.run_id)).await.expect("signed-in replay of the intact pair"),
        harness.store.replay_run(&run.run_id).await.expect("store owner replay of the intact pair"),
    ] {
        assert!(replay.messages.is_empty(), "replay must not return the incomplete-attribution message");
        assert_eq!((&replay.run, &replay.lanes), (&before.run, &before.lanes));
    }
    let denied = navigation.run_with_configured_registry(registry(), harness.store.navigation_by_message(&message.message_id)).await
        .expect_err("owner navigating an incomplete-attribution message is denied");
    assert!(matches!(denied, ModelLaneError::NotFound(_)), "{denied}");
    assert_no_leak(&denied);
    let receipt_kinds = || async {
        harness
            .store
            .test_scoped_authority_receipts(&run.run_id, 16)
            .await
            .expect("scoped receipts exclude the broken row")
            .into_iter()
            .map(|receipt| receipt.record_kind)
            .collect::<Vec<_>>()
    };
    let kinds = receipt_kinds().await;
    assert!(
        kinds.len() == 2 && ["run", "lane"].iter().all(|kind| kinds.iter().any(|stored| stored == kind)),
        "the canonical receipt join must drop the incomplete message row and keep the intact pair: {kinds:?}"
    );

    // LAYER 2: no other exact scope can claim it either; a partial match is not
    // grandfathered into any account.
    for foreign in one_field_mismatches(&harness.scope) {
        let foreign_store = harness.store_for(foreign);
        assert!(foreign_store.replay_run(&run.run_id).await.is_err());
        assert!(foreign_store
            .test_scoped_authority_receipts(&run.run_id, 16)
            .await
            .expect("foreign receipt scan is non-leaking")
            .is_empty());
    }

    // A run whose receipt left the scope is denied to every owner path, and the denial leaks nothing.
    harness.store.test_corrupt_scoped_authority("run", &run.run_id, ModelLaneAuthorityTestCorruption::ReceiptScope)
        .await.expect("retarget the run receipt outside the owner scope");
    for denied in [
        harness.read.run(harness.store.replay_run(&run.run_id)).await.map(|_| ())
            .expect_err("signed-in replay of a run without its own receipt is denied"),
        harness.store.replay_run(&run.run_id).await.map(|_| ())
            .expect_err("store owner replay of a run without its own receipt is denied"),
        navigation.run_with_configured_registry(registry(), harness.store.navigation_by_run(&run.run_id)).await.map(|_| ())
            .expect_err("navigating a run without its own receipt is denied"),
    ] {
        assert_no_leak(&denied);
    }
    assert_eq!(receipt_kinds().await, vec!["lane"], "the receipt join must drop the run and keep the intact lane");
    drop((navigation, inspector));
    harness.cleanup().await;
}

/// A cancelled lane keeps its earlier messages. A late one leaves no row and no receipt, with or
/// without a payload.
#[tokio::test]
async fn a_cancelled_lane_keeps_its_messages_and_refuses_late_ones() {
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneError, NewModelLaneContextBundleArtifactBinding,
    };
    use sha2::{Digest, Sha256};

    let label = "late-message";
    let harness = Harness::create(label).await;
    let run = sample_run(label);
    let lane_id = default_lane_id(label);
    let with_payload = |id: &str| {
        let payload_json = json!({"text": id});
        let payload = serde_json::to_vec(&payload_json).expect("one-key payload");
        let hash = hex::encode(Sha256::digest(payload));
        let mut message = sample_message_with(label, id);
        message.payload_sha256 = hash.clone();
        let binding = NewModelLaneContextBundleArtifactBinding {
            artifact_binding_id: format!("binding-{id}"),
            run_id: message.run_id.clone(),
            trace_id: message.trace_id.clone(),
            artifact_ref: message.payload_ref.clone(),
            artifact_sha256: hash.clone(),
            content_hash: hash,
            artifact_kind: "model_lane_message_payload".into(),
            artifact_manifest_ref: format!("artifact-manifest://mt002/{label}/{id}"),
            artifact_payload_ref: message.payload_ref.clone(),
            payload_json,
            event_ledger_stream_id: message.event_ledger_stream_id.clone(),
            work_packet_id: WP_ID.into(),
            micro_task_id: MT_ID.into(),
            task_board_id: TASK_BOARD_ID.into(),
            owner_session: message.owner_session.clone(),
            idempotency_key: format!("binding-{id}"),
            created_at_utc: message.created_at_utc.clone(),
            diagnostic_payload: json!({}),
        };
        (message, binding)
    };
    let inspector = harness.inspector();
    let row_counts = || async {
        let mut counts = Vec::new();
        for table in ["model_lane_authority", "kernel_event_ledger"] {
            let table = inspector.table_selector(table).await.expect("cataloged table");
            counts.push(inspector.row_count(&table, RowFilter::All).await.expect("count the rows"));
        }
        counts
    };

    harness
        .as_create(harness.store.record_prepared_launch((run.clone(), sample_lane(label))))
        .await
        .expect("record the run and its lane");
    let prefix = harness
        .as_create(harness.store.record_message(sample_message_with(label, "prefix")))
        .await
        .expect("a message of the live lane");
    let (message, binding) = with_payload("prefix-payload");
    let prefix_payload = harness
        .as_create(harness.store.record_message_with_payload_binding(message, binding))
        .await
        .expect("a message with a payload of the live lane");
    let cancelled = harness
        .as_create(harness.store.record_lane_terminal_status(
            &lane_id, ModelLaneStatus::Cancelled, "cancelled midstream",
        ))
        .await
        .expect("cancel the lane");
    assert_eq!(cancelled.status, ModelLaneStatus::Cancelled);
    let replay = harness.read.run(harness.store.replay_run(&run.run_id)).await
        .expect("replay the cancelled run");
    assert_eq!(replay.messages, vec![prefix.clone(), prefix_payload]);
    let stored = row_counts().await;

    let mut tool_request = sample_message_with(label, "late-tool-request");
    tool_request.kind = ModelLaneMessageKind::ToolRequest;
    let (late_message, late_binding) = with_payload("late-payload");
    for (case, outcome) in [
        ("message", harness.as_create(harness.store.record_message(
            sample_message_with(label, "late-message"))).await),
        ("tool request", harness.as_create(harness.store.record_message(tool_request)).await),
        ("message with payload", harness.as_create(
            harness.store.record_message_with_payload_binding(late_message, late_binding)).await),
    ] {
        let error = outcome.expect_err("a cancelled lane takes no message");
        assert!(
            matches!(&error, ModelLaneError::InvalidInput(reason) if *reason == format!(
                "cannot append ModelLaneMessage for terminal source lane {lane_id} (cancelled)"
            )),
            "{case}: {error}"
        );
    }

    let retried = harness
        .as_create(harness.store.record_message(sample_message_with(label, "prefix")))
        .await
        .expect("a retry of an earlier message only reads it");
    assert_eq!(retried, prefix);
    assert_eq!(row_counts().await, stored, "no row and no receipt of a late message");
    let after = harness.read.run(harness.store.replay_run(&run.run_id)).await
        .expect("replay after the late messages");
    assert_eq!(after, replay);
    drop(inspector);
    harness.cleanup().await;
}

/// `model_lane_resource_scope_surreal_tests` has the same test.
#[tokio::test]
async fn model_registry_reads_are_exact_five_scoped_for_every_field() {
    let mut isolated = IsolatedSurrealTestStore::create().await.expect("allocate registry scope database");
    let storage = isolated.storage().clone();
    bootstrap_model_registry_schema(&storage).await.expect("bootstrap registry schema");
    let registry = ModelRegistryStore::new(storage.clone());
    let attribution = |scope: &ResourceScope| ExactResourceScopeAttribution::try_from_resource_scope(scope)
        .expect("all five scope fields");
    let scope = exact_scope("registry-owner");
    let exact = attribution(&scope);
    registry.ensure_workspace_for_tests(&exact).await.expect("create owner workspace predecessor");
    let registration = RoleBoundModelRegistration::completion(ModelRegistration {
        model_id: ModelId::new_v7(),
        artifact_path: "fixtures/models/scope-registry.safetensors".into(),
        sha256: [0x51; 32],
        runtime_binding: RuntimeAdapterBinding::Candle,
        declared_capabilities: ModelCapabilities::default(),
        base_model_tag: BaseModelTag::new("scope-registry"),
        registered_at_utc: chrono::Utc::now(),
        registered_by: OperatorId::new("resource-scope-surreal-proof"),
        provider: ProviderKind::Local,
    });
    let owner_rows = registry.persist_role_bound_boot_set_and_read_back(&exact, &[registration]).await
        .expect("persist owner registry row");
    assert_eq!(owner_rows.len(), 1);
    let selections = registry.ensure_active_defaults(&exact, &[
        (handshake_core::model_runtime::ModelRuntimeSelectionPurpose::ApplicationDefault, [0x51; 32]),
    ]).await.expect("select the owner model");
    assert_eq!(selections.len(), 1);

    for foreign in one_field_mismatches(&scope).iter().map(attribution) {
        registry.ensure_workspace_for_tests(&foreign).await.expect("create foreign workspace predecessor");
        assert!(registry.list_recoverable(&foreign).await.expect("foreign registry list is non-leaking").is_empty());
        assert!(registry.list_active_selections(&foreign).await.expect("foreign selection list is non-leaking").is_empty());
    }
    assert_eq!(registry.list_recoverable(&exact).await.expect("owner registry row remains readable").len(), 1);
    assert_eq!(registry.list_active_selections(&exact).await.expect("owner selection remains readable").len(), 1);

    drop(registry);
    drop(storage);
    isolated.cleanup().await.expect("cleanup registry scope");
}

#[tokio::test]
async fn model_lane_launch_path_persists_one_atomic_run_lane_pair() {
    let harness = Harness::create("prepared-launch").await;
    let run = sample_run("prepared-launch");
    let lane = sample_lane("prepared-launch");
    let (stored_run, stored_lane) = harness
        .as_create(harness.store.record_prepared_launch((run.clone(), lane.clone())))
        .await
        .expect("production prepared-launch path persists the pair");
    assert_eq!(stored_run.run_id, run.run_id);
    assert_eq!(stored_lane.lane_id, lane.lane_id);
    assert_eq!(stored_lane.run_id, stored_run.run_id);
    assert!(stored_lane.event_ledger_seq > stored_run.event_ledger_seq);

    let replay = harness
        .read
        .run(harness.store.replay_run(&run.run_id))
        .await
        .expect("prepared launch replays from canonical authority");
    assert_eq!(replay.run, stored_run);
    assert_eq!(replay.lanes, vec![stored_lane]);
    harness.cleanup().await;
}

/// The second launch of a run extends the run and adds its lane in one covering transaction.
#[tokio::test]
async fn signed_in_second_launch_attaches_its_lane_to_the_existing_run() {
    let label = "second-launch";
    let harness = Harness::create(label).await;
    let launch = |records| harness.create.run_with_configured_registry(
        harness.fixture.capabilities.clone(), harness.store.record_prepared_launch(records));
    let (first_run, first_lane) = launch((sample_run(label), sample_lane(label)))
        .await.expect("the first launch creates the run");
    let second = || (
        sample_run_with_lanes(label, vec!["lane-second".into()], false),
        scoped_lane(label, "lane-second", ModelLaneKind::LocalModel, RuntimeBinding::Local, LaunchAuthority::ModelRuntime),
    );
    let (run, lane) = launch(second()).await.expect("the second launch attaches a new lane");
    assert_eq!(run.lane_ids, vec![default_lane_id(label), "lane-second".to_owned()]);
    assert_eq!((lane.lane_id.as_str(), &lane.run_id), ("lane-second", &run.run_id));
    assert_ne!(run.event_ledger_event_id, first_run.event_ledger_event_id);
    assert!(first_lane.event_ledger_seq < run.event_ledger_seq && run.event_ledger_seq < lane.event_ledger_seq);
    for event_id in [&run.event_ledger_event_id, &lane.event_ledger_event_id] {
        assert_eq!(harness.ledger_rows_where("event_id", event_id).await, 1);
    }
    let replay = harness.read.run(harness.store.replay_run(&run.run_id)).await.expect("replay the extended run");
    assert_eq!((replay.run, replay.lanes), (run.clone(), vec![first_lane, lane.clone()]));

    let retried = launch(second()).await.expect("an identical retry changes nothing");
    assert_eq!(retried, (run.clone(), lane));
    assert_eq!(harness.ledger_rows_where("aggregate_id", &run.run_id).await, 2, "creation and extension");
    assert_eq!(harness.ledger_rows_where("aggregate_id", "lane-second").await, 1);
    harness.cleanup().await;
}

/// Create and Update of the login come from two grants. The second lane joins the run under both. Then the Update is
/// withdrawn: the third lane is refused, and nothing of it is stored.
#[tokio::test]
async fn a_lane_joins_a_run_only_while_its_login_may_update_the_workspace() {
    use handshake_core::storage::surreal::resource_authority::{AuthorizationRequest, ResourceAction, ResourceKind};
    let label = "join-needs-update";
    let harness = Harness::create(label).await;
    let identity = &harness.fixture.identity;
    let update = || harness.storage.authorize_protected_resource(AuthorizationRequest {
        session_token: identity.session_token.clone(),
        channel_binding_hash: Some(identity.channel_binding_hash.clone()),
        capability_id: "fs.write".into(), resource_kind: ResourceKind::Workspace,
        external_resource_id: identity.workspace_id.clone(), action: ResourceAction::Update,
    });
    // One grant for each action takes the place of the grant of the owner.
    let owner_grant = update().await.expect("the owner may update").grant_id;
    harness.fixture.grant_workspace(ResourceAction::Create, "fs.write").await.expect("grant Create alone");
    harness.fixture.grant_workspace(ResourceAction::Read, "fs.read").await.expect("grant Read alone");
    harness.storage.revoke_grant(&owner_grant).await.expect("withdraw the grant of the owner");
    assert!(update().await.is_err(), "no other grant holds the Update");
    harness.fixture.grant_workspace(ResourceAction::Update, "fs.write").await.expect("grant Update alone");
    let update_grant = update().await.expect("the login may update").grant_id;
    let create = harness.fixture.workspace_create().await.expect("authorize Create");
    let read = harness.fixture.workspace_read().await.expect("authorize Read");

    let launch = |records| create.run_with_configured_registry(
        harness.fixture.capabilities.clone(), harness.store.record_prepared_launch(records));
    let joining = |lane_id: &str| (
        sample_run_with_lanes(label, vec![lane_id.into()], false),
        scoped_lane(label, lane_id, ModelLaneKind::LocalModel, RuntimeBinding::Local, LaunchAuthority::ModelRuntime),
    );
    let (_, first) = launch((sample_run(label), sample_lane(label))).await.expect("the first launch creates the run");
    let (run, second) = launch(joining("lane-second")).await.expect("the second lane joins under both rights");

    harness.storage.revoke_grant(&update_grant).await.expect("withdraw the Update");
    launch(joining("lane-third")).await.expect_err("without the Update no lane joins");
    let replay = read.run(harness.store.replay_run(&run.run_id)).await.expect("replay the run");
    assert_eq!((replay.run, replay.lanes), (run.clone(), vec![first, second]), "the run is as before");
    assert_eq!(harness.ledger_rows_where("aggregate_id", "lane-third").await, 0);
    drop((create, read));
    harness.cleanup().await;
}

/// A run is navigated by run, lane and message before and after each of two extensions, while another run of the same
/// scope answers as well. Its row then names the receipt of the last extension. By run every lane is shown, by lane that
/// lane with its messages, and by message its sender. A foreign login finds no target. A changed receipt of the last or
/// of the previous extension hides the run, and the other run still answers.
#[tokio::test]
async fn an_extended_run_is_navigated_and_a_changed_extension_receipt_hides_only_that_run() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use handshake_core::storage::surreal::{TestFieldMutation, TestMutationValue};
    use handshake_core::swarm_orchestration::model_lane::{ModelLaneError, ModelLaneNavigationProjection};

    const NAVIGATION: &str = "model_lane.navigation.read";
    let (label, other_label) = ("extended-navigation", "extended-navigation-other");
    let harness = Harness::create_with_capabilities(label, &[NAVIGATION]).await;
    let registry = || harness.fixture.capabilities.clone();
    let launch = |records| Box::pin(harness.create.run_with_configured_registry(
        registry(), harness.store.record_prepared_launch(records)));
    let extension = |lane_id: &str| (
        sample_run_with_lanes(label, vec![lane_id.into()], false),
        scoped_lane(label, lane_id, ModelLaneKind::LocalModel, RuntimeBinding::Local, LaunchAuthority::ModelRuntime),
    );
    let (created, first_lane) = launch((sample_run(label), sample_lane(label))).await.expect("the first launch creates the run");
    let (other_run, other_lane) = launch((sample_run(other_label), sample_lane(other_label)))
        .await.expect("another run of the same scope");
    let message = harness.create.run(harness.store.record_message(sample_message(label)))
        .await.expect("a message of the run");

    let navigation = harness.fixture.operation(ResourceKind::Workspace, &harness.fixture.identity.workspace_id,
        ResourceAction::Read, NAVIGATION).await.expect("authorize canonical workspace navigation");
    // The run id, the receipt that the run row names, its lanes in order, and its messages.
    let shown = |projection: ModelLaneNavigationProjection| {
        let run = projection.run.expect("the answer holds the run");
        let mut lanes: Vec<String> = projection.lanes.into_iter().map(|lane| lane.lane_id).collect();
        lanes.sort_unstable();
        let messages: Vec<String> = projection.messages.into_iter().map(|message| message.message_id).collect();
        (run.run_id, run.source.event_ledger_event_id, lanes, messages)
    };
    let other_shown = (other_run.run_id.clone(), other_run.event_ledger_event_id.clone(), vec![other_lane.lane_id.clone()], Vec::<String>::new());
    let ask_run = |run_id: String| {
        let (navigation, registry, store) = (&navigation, registry(), &harness.store);
        Box::pin(async move { navigation.run_with_configured_registry(registry, store.navigation_by_run(&run_id)).await })
    };

    let mut run = created.clone();
    let mut previous = created.clone();
    let mut lanes = vec![first_lane.lane_id.clone()];
    for added in [None, Some("lane-second"), Some("lane-third")] {
        if let Some(lane_id) = added {
            let (extended, lane) = launch(extension(lane_id)).await
                .unwrap_or_else(|error| panic!("{lane_id} extends the run: {error}"));
            assert_ne!(extended.event_ledger_event_id, run.event_ledger_event_id, "{lane_id}: a receipt of its own");
            previous = std::mem::replace(&mut run, extended);
            lanes.push(lane.lane_id.clone());
        }
        let expected = (run.run_id.clone(), run.event_ledger_event_id.clone(), lanes.clone(), vec![message.message_id.clone()]);
        assert_eq!(shown(ask_run(run.run_id.clone()).await.expect("navigate by run")), expected, "{added:?}");
        for lane_id in &lanes {
            let found = navigation.run_with_configured_registry(registry(), harness.store.navigation_by_lane(lane_id))
                .await.unwrap_or_else(|error| panic!("{added:?}: navigate by {lane_id}: {error}"));
            let own_messages = if *lane_id == first_lane.lane_id { expected.3.clone() } else { Vec::new() };
            assert_eq!(shown(found), (expected.0.clone(), expected.1.clone(), vec![lane_id.clone()], own_messages),
                "{added:?}: {lane_id}");
        }
        let found = navigation.run_with_configured_registry(registry(), harness.store.navigation_by_message(&message.message_id))
            .await.expect("navigate by message");
        assert_eq!(shown(found), (expected.0, expected.1, vec![first_lane.lane_id.clone()], expected.3), "{added:?}: message");
        assert_eq!(shown(ask_run(other_run.run_id.clone()).await.expect("navigate the other run")), other_shown, "{added:?}");
    }
    assert_ne!(previous.event_ledger_event_id, created.event_ledger_event_id, "the run was extended twice");

    // Another login of the same Principal in the same workspace: its answer is that for a run that never existed.
    let foreign = second_login(&harness).await;
    let foreign_navigation = foreign.operation(ResourceKind::Workspace, &foreign.identity.workspace_id,
        ResourceAction::Read, NAVIGATION).await.expect("the second login may navigate its own records");
    let foreign_store = foreign.store();
    let mut answers = Vec::new();
    for denied in [
        foreign_navigation.run_with_configured_registry(registry(), foreign_store.navigation_by_run("run-never-stored")).await,
        foreign_navigation.run_with_configured_registry(registry(), foreign_store.navigation_by_run(&run.run_id)).await,
        foreign_navigation.run_with_configured_registry(registry(), foreign_store.navigation_by_lane("lane-third")).await,
        foreign_navigation.run_with_configured_registry(registry(), foreign_store.navigation_by_message(&message.message_id)).await,
    ] {
        let denied = denied.expect_err("another login finds nothing");
        assert!(matches!(denied, ModelLaneError::NotFound(_)), "{denied}");
        answers.push(denied.to_string());
    }
    assert!(answers.iter().all(|answer| *answer == answers[0]), "{answers:?}");

    // The receipt of the previous extension with another payload hash, then as it was.
    let inspector = harness.inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("kernel_event_ledger is in the embedded catalog");
    let hash_field = || ledger.field("payload_hash").expect("ledger field exists");
    let rows = inspector.project(&ledger, &[hash_field()], RowFilter::IdEquals(previous.event_ledger_event_id.clone()))
        .await.expect("read the receipt of the previous extension as root");
    assert_eq!(rows.len(), 1);
    let hash = rows[0].values["payload_hash"].as_str().expect("payload hash").to_owned();
    let mutator = harness.storage.test_mutator();
    for (stored, hidden) in [("0".repeat(64), true), (hash, false)] {
        let fields = [TestFieldMutation::new(hash_field(), TestMutationValue::string(stored))];
        mutator.update_row(&ledger, previous.event_ledger_event_id.clone(), &fields).await.expect("write the receipt as root");
        let answer = ask_run(run.run_id.clone()).await;
        assert_eq!(answer.is_err(), hidden, "{answer:?}");
        assert_eq!(shown(ask_run(other_run.run_id.clone()).await.expect("the other run still answers")), other_shown);
    }

    // The receipt of the last extension leaves the scope.
    harness.store.test_corrupt_scoped_authority("run", &run.run_id, ModelLaneAuthorityTestCorruption::ReceiptScope)
        .await.expect("retarget the last extension receipt outside the owner scope");
    let denied = ask_run(run.run_id.clone()).await.expect_err("a run without its own receipt is not navigated");
    assert!(!denied.to_string().contains("computation depth"), "{denied}");
    assert_eq!(shown(ask_run(other_run.run_id.clone()).await.expect("the other run still answers")), other_shown);
    drop((mutator, inspector, navigation, foreign_navigation));
    harness.cleanup().await;
}

/// Another login of the same Principal in the same workspace.
async fn second_login(harness: &Harness) -> AuthenticatedModelLaneFixture {
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneIdentity;
    let identity = &harness.fixture.identity;
    let session = harness.storage.issue_authenticated_session(&identity.account_id, &identity.principal_id,
        &identity.access_space_id, Some(&identity.channel_binding_hash), std::time::Duration::from_secs(3600))
        .await.expect("a second login");
    let foreign_scope = harness.scope.clone().with_session(AuthenticatedSessionRef::from_uuid(
        uuid::Uuid::parse_str(&session.session_id).expect("session UUID")));
    register_active_context(&harness.lifecycle, &foreign_scope);
    AuthenticatedModelLaneFixture {
        storage: harness.storage.clone(),
        lifecycle: harness.lifecycle.clone(),
        capabilities: harness.fixture.capabilities.clone(),
        identity: AuthenticatedModelLaneIdentity {
            exact: ExactResourceScopeAttribution::try_from_resource_scope(&foreign_scope).expect("complete scope"),
            scope: foreign_scope,
            session_id: session.session_id.clone(),
            session_token: session.token.clone(),
            ..identity.clone()
        },
    }
}

/// A completed, a failed and a cancelled lane are navigated by run, lane, message and failure code, and each shows the
/// receipt of its ending. Another login finds none of them. A changed ending hides that lane and no other.
#[tokio::test]
async fn ended_lanes_are_navigated_and_a_changed_ending_hides_only_that_lane() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use handshake_core::storage::surreal::{TestFieldMutation, TestMutationValue};
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneError, ModelLaneNavigationLookup, ModelLaneNavigationProjection,
    };

    const NAVIGATION: &str = "model_lane.navigation.read";
    let label = "ended-navigation";
    let harness = Harness::create_with_capabilities(label, &[NAVIGATION]).await;
    let registry = || harness.fixture.capabilities.clone();
    let (run, first) = harness.as_create(harness.store.record_prepared_launch((sample_run(label), sample_lane(label))))
        .await.expect("the first launch");
    for lane_id in ["lane-failed", "lane-cancelled"] {
        harness.as_create(harness.store.record_prepared_launch((sample_run_with_lanes(label, vec![lane_id.into()], false),
            scoped_lane(label, lane_id, ModelLaneKind::LocalModel, RuntimeBinding::Local, LaunchAuthority::ModelRuntime))))
            .await.unwrap_or_else(|error| panic!("{lane_id}: {error}"));
    }
    let message = harness.as_create(harness.store.record_message(sample_message(label))).await.expect("message of the first lane");
    let navigation = harness.fixture.operation(ResourceKind::Workspace, &harness.fixture.identity.workspace_id,
        ResourceAction::Read, NAVIGATION).await.expect("authorize canonical workspace navigation");
    let shown = |found: &ModelLaneNavigationProjection, lane_id: &str| found.lanes.iter()
        .find(|lane| lane.lane_id == lane_id).map(|lane| lane.source.event_ledger_event_id.clone());
    let by_lane = async |lane_id: &str|
        navigation.run_with_configured_registry(registry(), harness.store.navigation_by_lane(lane_id)).await;
    let by_run = async ||
        navigation.run_with_configured_registry(registry(), harness.store.navigation_by_run(&run.run_id)).await;

    let mut endings = Vec::new();
    for (lane_id, status, code) in [
        (first.lane_id.as_str(), ModelLaneStatus::Completed, None),
        ("lane-failed", ModelLaneStatus::Failed, Some("failed")),
        ("lane-cancelled", ModelLaneStatus::Cancelled, Some("cancelled")),
    ] {
        let ended = harness.as_create(harness.store.record_lane_terminal_status(lane_id, status, "the worker stopped"))
            .await.unwrap_or_else(|error| panic!("{lane_id} ends: {error}")).event_ledger_event_id;
        let found = by_lane(lane_id).await.unwrap_or_else(|error| panic!("{lane_id}: navigate by lane: {error}"));
        assert_eq!(shown(&found, lane_id).as_deref(), Some(ended.as_str()), "{lane_id}: by lane");
        if let Some(code) = code {
            let found = navigation.run_with_configured_registry(registry(), harness.store.navigation_by_lookup(
                ModelLaneNavigationLookup { lookup_kind: Some("error_code".into()), lookup_ref: Some(code.into()),
                    ..Default::default() })).await.unwrap_or_else(|error| panic!("{code}: {error}"));
            assert_eq!(shown(&found, lane_id).as_deref(), Some(ended.as_str()), "{code}");
        }
        endings.push((lane_id, ended));
    }
    let found = by_run().await.expect("navigate by run");
    for (lane_id, ended) in &endings {
        assert_eq!(shown(&found, lane_id).as_deref(), Some(ended.as_str()), "{lane_id}: by run");
    }
    let found = navigation.run_with_configured_registry(registry(), harness.store.navigation_by_message(&message.message_id))
        .await.expect("navigate by the message of an ended lane");
    assert!(found.messages.iter().any(|found| found.message_id == message.message_id));
    assert_eq!(shown(&found, &first.lane_id).as_deref(), Some(endings[0].1.as_str()), "by message");

    let foreign = second_login(&harness).await;
    let foreign_navigation = foreign.operation(ResourceKind::Workspace, &foreign.identity.workspace_id,
        ResourceAction::Read, NAVIGATION).await.expect("the second login may navigate its own records");
    let foreign_store = foreign.store();
    for (lane_id, _) in &endings {
        let denied = foreign_navigation.run_with_configured_registry(registry(), foreign_store.navigation_by_lane(lane_id))
            .await.expect_err("another login finds nothing");
        assert!(matches!(denied, ModelLaneError::NotFound(_)), "{lane_id}: {denied}");
    }

    // The ending of the failed lane with another payload hash, then as it was.
    let (lane_id, ended) = &endings[1];
    let inspector = harness.inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("ledger catalog");
    let hash_field = || ledger.field("payload_hash").expect("ledger field exists");
    let rows = inspector.project(&ledger, &[hash_field()], RowFilter::IdEquals(ended.clone())).await.expect("read as root");
    assert_eq!(rows.len(), 1);
    let hash = rows[0].values["payload_hash"].as_str().expect("payload hash").to_owned();
    let mutator = harness.storage.test_mutator();
    for (stored, hidden) in [("0".repeat(64), true), (hash, false)] {
        let fields = [TestFieldMutation::new(hash_field(), TestMutationValue::string(stored))];
        mutator.update_row(&ledger, ended.clone(), &fields).await.expect("write the ending as root");
        assert_eq!(by_lane(lane_id).await.is_err(), hidden, "{lane_id}: by lane");
        let found = by_run().await.expect("the run still answers");
        assert_eq!(shown(&found, lane_id).is_none(), hidden, "{lane_id}: by run");
        assert_eq!(shown(&found, &first.lane_id).as_deref(), Some(endings[0].1.as_str()), "the other endings stay");
    }

    // Each value that the database derives for navigation, forged on its own as the owner of the database.
    let table = inspector.table_selector("model_lane_authority").await.expect("authority catalog");
    let field = |name: &str| table.field(name).expect("authority field");
    let stored = async || inspector.project(&table, &[field("navigation_source_input"), field("record_json")],
        RowFilter::FieldEquals { field: field("aggregate_id"), value: lane_id.to_string().into() })
        .await.expect("read as root");
    let before = stored().await;
    assert_eq!(before.len(), 1);
    let key = before[0].record_id.key_string().expect("string key").to_owned();
    for name in ["source_kind", "lane_id", "run_id", "session_id", "model_session_id", "trace_id", "kind"] {
        let mut forged = before[0].values["navigation_source_input"].clone();
        let value = forged[name].as_str().unwrap_or_else(|| panic!("{name} is derived")).to_owned();
        forged[name] = json!(format!("{value}-forged"));
        let refused = mutator.corrupt_row_field(&table, key.clone(),
            &TestFieldMutation::new(field("navigation_source_input"), TestMutationValue::json(forged)))
            .await.expect_err("a derived value of a stored lane does not change");
        assert!(refused.to_string().contains("HSK-403-LANE-TRANSITION"), "{name}: {refused}");
        assert_eq!(stored().await, before, "{name}: the refusal changes nothing");
    }
    assert_eq!(shown(&by_lane(lane_id).await.expect("the lane still answers"), lane_id).as_deref(), Some(ended.as_str()));
    drop((mutator, inspector, navigation, foreign_navigation));
    harness.cleanup().await;
}

/// Navigation shows the failure code of a run and of a message and does not search it. A run stored before that is
/// hidden until its derived input is written again: the signed-in user cannot do that, the owner of the database can
/// change nothing else with it and cannot store another input, and a second refresh changes nothing.
#[tokio::test]
async fn navigation_shows_the_failure_code_of_a_run_and_a_message_and_a_retained_run_is_only_refreshed() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use handshake_core::storage::surreal::{
        refresh_model_lane_derived_inputs_for_test, RowFilter, TestFieldMutation, TestMutationValue,
    };
    use handshake_core::swarm_orchestration::model_lane::{ModelLaneError, ModelLaneNavigationLookup};

    const NAVIGATION: &str = "model_lane.navigation.read";
    let label = "failure-code";
    let harness = Harness::create_with_capabilities(label, &[NAVIGATION]).await;
    let registry = || harness.fixture.capabilities.clone();
    let (run, _) = harness.as_create(harness.store.record_prepared_launch((sample_run(label), sample_lane(label))))
        .await.expect("a run without a code");
    harness.as_create(harness.store.record_message(NewModelLaneMessage {
        failstate_code: Some("message-code".into()), ..sample_message(label)
    })).await.expect("a message with a code");
    let coded = harness.as_create(harness.store.record_run(NewModelLaneRun {
        failstate_code: Some("run-code".into()), ..sample_run("failure-code-run")
    })).await.expect("a run with a code");
    let navigation = harness.fixture.operation(ResourceKind::Workspace, &harness.fixture.identity.workspace_id,
        ResourceAction::Read, NAVIGATION).await.expect("authorize canonical workspace navigation");
    let codes = async |run_id: &str| navigation.run_with_configured_registry(registry(),
        harness.store.navigation_by_run(run_id)).await.map(|found| found.error_codes);
    let lookup = async |kind: &str, value: &str| navigation.run_with_configured_registry(registry(),
        harness.store.navigation_by_lookup(ModelLaneNavigationLookup {
            lookup_kind: Some(kind.into()), lookup_ref: Some(value.into()), ..Default::default()
        })).await;
    assert_eq!(codes(&coded.run_id).await.expect("the run with a code"), ["run-code"]);
    assert_eq!(codes(&run.run_id).await.expect("the run of the message"), ["message-code"]);
    for code in ["run-code", "message-code"] {
        let refused = lookup("error_code", code).await.expect_err("these codes are shown, not searched");
        assert!(matches!(refused, ModelLaneError::NotFound(_)), "{code}: {refused}");
    }

    // The run as an earlier revision stored it: its record has a code, its derived input does not.
    harness.storage.test_rewrite_model_lane_record("run", &run.run_id, |record| record["failstate_code"] = json!("old-code"))
        .await.expect("store the retained run");
    let inspector = harness.inspector();
    let table = inspector.table_selector("model_lane_authority").await.expect("authority catalog");
    let field = |name: &str| table.field(name).expect("authority field");
    let input = || field("navigation_source_input");
    let fields: Vec<_> = ["navigation_source_input", "record_kind", "aggregate_id", "run_id", "idempotency_key", "record_json",
        "search_terms", "event_id", "event_ledger_event_id", "event_seq", "event_stream_version", "transaction_seq",
        "owner_account_id", "actor_principal_id", "authenticated_session_id", "access_space_id", "workspace_id", "created_at"]
        .into_iter().map(field).collect();
    let stored = async || {
        let rows = inspector.project(&table, &fields, RowFilter::All).await.expect("read as root");
        rows.into_iter().find(|row| row.values["record_kind"] == "run" && row.values["aggregate_id"] == run.run_id.as_str())
            .expect("the retained run")
    };
    let retained = stored().await;
    let key = retained.record_id.key_string().expect("string key").to_owned();
    assert!(retained.values["navigation_source_input"].get("failstate_code").is_none(), "{retained:?}");
    let hidden = codes(&run.run_id).await.expect_err("a stale input hides the run");
    assert!(matches!(hidden, ModelLaneError::NotFound(_)), "{hidden}");

    let reached = harness.as_create(async {
        harness.storage.test_try_run_input_refresh(&key).await.map_err(ModelLaneError::Surreal)
    }).await.expect("the write is answered");
    assert_eq!((reached, stored().await), (0, retained.clone()), "the signed-in user reaches no stored run");

    // As the owner of the database: the input together with another field, then an input that is not the derived one.
    let mutator = harness.storage.test_mutator();
    let refused = mutator.update_row(&table, key.clone(), &[
        TestFieldMutation::new(field("search_terms"), TestMutationValue::json(json!(["forged"]))),
    ]).await.expect_err("another field changes too");
    assert!(refused.to_string().contains("HSK-403-RUN-ATTACHMENT"), "{refused}");
    let mut forged = retained.values["navigation_source_input"].clone();
    forged["failstate_code"] = json!("forged-code");
    let refused = mutator.corrupt_row_field(&table, key.clone(), &TestFieldMutation::new(input(), TestMutationValue::json(forged)))
        .await.expect_err("the input is not the derived one");
    assert!(refused.to_string().contains("HSK-403-RUN-ATTACHMENT"), "{refused}");
    assert_eq!(stored().await, retained, "both refusals change nothing");

    let mut expected = retained;
    expected.values.get_mut("navigation_source_input").expect("input")["failstate_code"] = json!("old-code");
    for _ in 0..2 {
        refresh_model_lane_derived_inputs_for_test(&harness.storage).await.expect("the refresh of the upgrade");
        assert_eq!(stored().await, expected, "only the derived input changes, and once");
    }
    assert_eq!(codes(&run.run_id).await.expect("the retained run is found again"), ["message-code", "old-code"]);
    drop((mutator, inspector, navigation));
    harness.cleanup().await;
}

/// An empty value and a sequence number that is no number are invalid input, before anything is read. Every other
/// number is searched, and the answer repeats it as it was asked.
#[tokio::test]
async fn navigation_refuses_an_empty_value_and_a_sequence_number_that_is_no_number() {
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use handshake_core::swarm_orchestration::model_lane::{ModelLaneError, ModelLaneNavigationLookup};

    const NAVIGATION: &str = "model_lane.navigation.read";
    let label = "navigation-input";
    let harness = Harness::create_with_capabilities(label, &[NAVIGATION]).await;
    let registry = || harness.fixture.capabilities.clone();
    let navigation = harness.fixture.operation(ResourceKind::Workspace, &harness.fixture.identity.workspace_id,
        ResourceAction::Read, NAVIGATION).await.expect("authorize canonical workspace navigation");
    let by_number = async |value: &str| navigation.run_with_configured_registry(registry(),
        harness.store.navigation_by_lookup(ModelLaneNavigationLookup {
            event_ledger_seq: Some(value.into()), ..Default::default()
        })).await;
    let refusals = async || {
        let mut refusals = Vec::new();
        for value in ["", "seven", "1.5", "99999999999999999999"] {
            refusals.push((value, by_number(value).await.expect_err("no number")));
        }
        for value in ["", "  "] {
            refusals.push((value, navigation.run_with_configured_registry(registry(), harness.store.navigation_by_run(value))
                .await.expect_err("an empty run id")));
            refusals.push((value, navigation.run_with_configured_registry(registry(), harness.store.navigation_by_lane(value))
                .await.expect_err("an empty lane id")));
        }
        for (value, refused) in &refusals {
            assert!(matches!(refused, ModelLaneError::InvalidInput(_)), "{value:?}: {refused}");
        }
        refusals.into_iter().map(|(_, refused)| refused.to_string()).collect::<Vec<_>>()
    };
    let nothing_stored = refusals().await;
    harness.as_create(harness.store.record_prepared_launch((sample_run(label), sample_lane(label))))
        .await.expect("the first launch");
    assert_eq!(refusals().await, nothing_stored, "the answer does not depend on what is stored");

    let found = navigation.run_with_configured_registry(registry(), harness.store.navigation_by_run(&run_id(label)))
        .await.expect("navigate by run");
    let number = found.run.expect("the run").source.event_ledger_seq;
    for value in [number.to_string(), format!("+{number}"), format!("00{number}")] {
        let found = by_number(&value).await.unwrap_or_else(|error| panic!("{value}: {error}"));
        assert_eq!((found.lookup_ref, found.run.map(|run| run.run_id)), (value, Some(run_id(label))));
    }
    let absent = by_number("-1").await.expect_err("a number that no record has");
    assert!(matches!(absent, ModelLaneError::NotFound(_)), "{absent}");
    drop(navigation);
    harness.cleanup().await;
}

/// Two identical second launches at once extend the run once. Then the lane id, run id and model id in the receipt of
/// that extension are changed as the owner of the database, each with a payload hash that matches again. The run is
/// then not read.
#[tokio::test]
async fn two_identical_second_launches_extend_the_run_once_and_a_changed_attachment_hides_it() {
    use handshake_core::storage::surreal::{TestFieldMutation, TestMutationValue};
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
    use sha2::{Digest, Sha256};
    let label = "second-launch-twice";
    let harness = Harness::create(label).await;
    let launch = |records| Box::pin(harness.create.run_with_configured_registry(
        harness.fixture.capabilities.clone(), harness.store.record_prepared_launch(records)));
    let (_, first_lane) = launch((sample_run(label), sample_lane(label))).await.expect("the first launch creates the run");
    let second = || (
        sample_run_with_lanes(label, vec!["lane-second".into()], false),
        scoped_lane(label, "lane-second", ModelLaneKind::LocalModel, RuntimeBinding::Local, LaunchAuthority::ModelRuntime),
    );
    let (left, right) = tokio::join!(launch(second()), launch(second()));
    let (run, lane) = left.expect("the left second launch");
    assert_eq!(right.expect("the right second launch"), (run.clone(), lane.clone()), "both launches return the same records");
    assert_eq!(run.lane_ids, vec![default_lane_id(label), "lane-second".to_owned()]);
    assert_eq!(harness.ledger_rows_where("aggregate_id", &run.run_id).await, 2, "creation and one extension");
    assert_eq!(harness.ledger_rows_where("aggregate_id", "lane-second").await, 1, "one lane receipt");
    let replay = || harness.read.run(harness.store.replay_run(&run.run_id));
    let intact = replay().await.expect("replay the extended run");
    assert_eq!((&intact.run, &intact.lanes), (&run, &vec![first_lane, lane.clone()]));

    let inspector = harness.inspector();
    let ledger = inspector.table_selector("kernel_event_ledger").await.expect("kernel_event_ledger is in the embedded catalog");
    let field = |name: &str| ledger.field(name).expect("ledger field exists");
    let receipts = inspector.project(&ledger, &[field("payload"), field("payload_hash")],
        RowFilter::IdEquals(run.event_ledger_event_id.clone())).await.expect("read the extension receipt as root");
    assert_eq!(receipts.len(), 1);
    let (payload, hash) = (&receipts[0].values["payload"], receipts[0].values["payload_hash"].as_str().expect("payload hash"));
    let event: serde_json::Value = serde_json::from_str(payload["event_payload_json"].as_str().expect("event text"))
        .expect("event JSON");
    assert_eq!((&event["run_attachment_lane"]["lane_id"], &event["run_attachment_lane"]["run_id"], &event["run_attachment_lane"]["model_id"]),
        (&json!("lane-second"), &json!(run.run_id), &json!(lane.model_id)));
    let mutator = harness.storage.test_mutator();
    let store = |payload: serde_json::Value, hash: String| {
        let fields = [TestFieldMutation::new(field("payload"), TestMutationValue::json(payload)),
            TestFieldMutation::new(field("payload_hash"), TestMutationValue::string(hash))];
        let (mutator, ledger, key) = (&mutator, &ledger, run.event_ledger_event_id.clone());
        async move { mutator.update_row(ledger, key, &fields).await.expect("write the extension receipt as root") }
    };
    // Without a change the rewritten receipt is still read, so the change alone hides the run.
    for (name, value) in [(None, ""), (Some("lane_id"), "lane-other"), (Some("run_id"), "run-other"), (Some("model_id"), "model-other")] {
        let mut changed = event.clone();
        if let Some(name) = name {
            changed["run_attachment_lane"][name] = json!(value);
        }
        let text = serde_json::to_string(&changed).expect("event text");
        let changed_hash = format!("{:x}", Sha256::digest(text.as_bytes()));
        let mut changed_payload = payload.clone();
        changed_payload["event_payload_json"] = json!(text);
        store(changed_payload, changed_hash).await;
        let read = replay().await;
        store(payload.clone(), hash.to_owned()).await;
        match (name, read) {
            (None, read) => assert_eq!(read.expect("the rewritten receipt is read"), intact),
            (Some(_), Err(ModelLaneError::NotFound(detail))) => assert_eq!(detail, format!("run_id {}", run.run_id), "{name:?}"),
            (Some(_), other) => panic!("{name:?}: the run must not be read, got {other:?}"),
        }
        assert_eq!(replay().await.expect("the restored run is read"), intact, "{name:?}");
    }
    drop((mutator, inspector));
    harness.cleanup().await;
}

/// Three lanes of one run send their messages at once. Each message is stored once, with a number of its own, and the
/// replay returns them in the order of these numbers.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn messages_of_three_lanes_at_once_are_stored_once_each_and_replayed_in_their_stored_order() {
    let label = "three-senders";
    let harness = Harness::create(label).await;
    let lanes = [
        sample_lane(label),
        scoped_lane(label, "lane-subagent", ModelLaneKind::Subagent, RuntimeBinding::Subagent,
            LaunchAuthority::SubagentManager),
        scoped_lane(label, "lane-human", ModelLaneKind::HumanOperator, RuntimeBinding::Human, LaunchAuthority::Operator),
    ];
    let lane_ids = lanes.iter().map(|lane| lane.lane_id.clone()).collect::<Vec<_>>();
    harness.as_create(harness.store.record_run(sample_run_with_lanes(label, lane_ids.clone(), false))).await
        .expect("store the run");
    for lane in lanes {
        harness.as_create(harness.store.record_lane(lane)).await.expect("store the lane");
    }
    let start = Arc::new(tokio::sync::Barrier::new(lane_ids.len()));
    let senders: Vec<_> = lane_ids.into_iter().map(|lane_id| {
        let mut message = sample_message_with(label, &format!("message-of-{lane_id}"));
        message.locus_binding = Some(sample_locus_for(label, &session_id_for(&lane_id), &model_session_id_for(&lane_id)));
        message.from_lane_id = lane_id;
        let (create, store, start) = (harness.create.clone(), harness.store.clone(), start.clone());
        let capabilities = harness.fixture.capabilities.clone();
        tokio::spawn(async move {
            start.wait().await;
            create.run_with_configured_registry(capabilities, store.record_message(message)).await
        })
    }).collect();
    let mut stored: Vec<ModelLaneMessageRecord> = Vec::new();
    for sender in senders {
        let sent = tokio::time::timeout(std::time::Duration::from_secs(60), sender).await;
        stored.push(sent.expect("the message is stored in time").expect("join the sender")
            .expect("store the message of one lane"));
    }
    stored.sort_by_key(|message| message.event_ledger_seq);
    assert!(stored.windows(2).all(|pair| pair[0].event_ledger_seq < pair[1].event_ledger_seq),
        "every message has its own number");
    for message in &stored {
        assert_eq!(message.message_id, format!("message-of-{}", message.from_lane_id));
        assert_eq!(harness.ledger_rows_where("aggregate_id", &message.message_id).await, 1, "{}", message.message_id);
    }
    let replay = harness.read.run(harness.store.replay_run(&run_id(label))).await.expect("replay the run");
    assert_eq!(replay.messages, stored);
    harness.cleanup().await;
}

/// Every message carries the reference text that its authority needs, so only the kind of the sending lane differs.
/// Red when a model lane may send an operator decision or a validator verdict, or when the lanes of the operator and
/// of a validator may send each other's.
#[tokio::test]
async fn only_the_operator_lane_decides_and_only_the_validator_lane_gives_a_verdict() {
    use handshake_core::swarm_orchestration::model_lane::ModelLaneError;
    let label = "authority-by-lane";
    let harness = Harness::create(label).await;
    let lanes = [
        sample_lane(label),
        scoped_lane(label, "lane-cli", ModelLaneKind::CliModel, RuntimeBinding::CliBridge, LaunchAuthority::CliBridge),
        scoped_lane(label, "lane-subagent", ModelLaneKind::Subagent, RuntimeBinding::Subagent,
            LaunchAuthority::SubagentManager),
        scoped_lane(label, "lane-human", ModelLaneKind::HumanOperator, RuntimeBinding::Human, LaunchAuthority::Operator),
        scoped_lane(label, "lane-validator", ModelLaneKind::Validator, RuntimeBinding::Validator,
            LaunchAuthority::ValidatorRunner),
    ];
    let lane_ids = lanes.iter().map(|lane| lane.lane_id.clone()).collect::<Vec<_>>();
    harness.as_create(harness.store.record_run(sample_run_with_lanes(label, lane_ids, false))).await
        .expect("store the run");
    for lane in &lanes {
        harness.as_create(harness.store.record_lane(lane.clone())).await.expect("store the lane");
    }
    let run_id = run_id(label);
    let mut stored = Vec::new();
    for lane in &lanes {
        for (authority, sender) in [
            (ModelLaneAuthority::OperatorDecision, ModelLaneKind::HumanOperator),
            (ModelLaneAuthority::ValidatorVerdict, ModelLaneKind::Validator),
        ] {
            let case = format!("{}-from-{}", authority.as_str(), lane.kind.as_str());
            let mut message = sample_message_with(label, &case);
            message.from_lane_id = lane.lane_id.clone();
            message.locus_binding = lane.locus_binding.clone();
            message.authority = authority.clone();
            match authority {
                ModelLaneAuthority::OperatorDecision =>
                    message.operator_decision_ref = Some("operator-decision://mt002/claimed".into()),
                _ => message.validator_verdict_ref = Some("validator-verdict://mt002/claimed".into()),
            }
            let before = harness.ledger_rows_where("kernel_task_run_id", &run_id).await;
            let outcome = harness.as_create(harness.store.record_message(message)).await;
            if lane.kind == sender {
                stored.push(outcome.unwrap_or_else(|error| panic!("{case}: {error:?}")));
                continue;
            }
            match outcome {
                Err(ModelLaneError::InvalidInput(detail)) => assert_eq!(detail, format!(
                    "ModelLaneMessage authority {} is not allowed for source lane kind {}",
                    authority.as_str(), lane.kind.as_str()
                )),
                outcome => panic!("{case} must be refused, got {outcome:?}"),
            }
            assert_eq!(harness.ledger_rows_where("kernel_task_run_id", &run_id).await, before, "{case} stores nothing");
        }
    }
    let replay = harness.read.run(harness.store.replay_run(&run_id)).await.expect("replay the run");
    assert_eq!(replay.messages, stored);
    assert_eq!(stored.len(), 2);
    harness.cleanup().await;
}

/// One table of refused writes on two stored runs. Each refusal names its own reason and stores no receipt. The same
/// inputs without the defect are stored.
#[tokio::test]
async fn hidden_payloads_foreign_streams_and_targets_and_changed_retries_are_refused() {
    use handshake_core::swarm_orchestration::model_lane::{
        ModelLaneError, ModelLaneLeaseScope, ModelLaneLeaseState, ModelLaneMtRuntimeStatus, NewModelLaneLease,
        NewModelLaneMtRuntimeStatus,
    };
    let (label, other) = ("guard-table", "guard-table-other");
    let harness = Harness::create(label).await;
    for label in [label, other] {
        harness.as_create(harness.store.record_prepared_launch((sample_run(label), sample_lane(label)))).await
            .expect("store a run with its lane");
    }
    let (run_id, lane_id) = (run_id(label), default_lane_id(label));
    let receipts = || harness.ledger_rows_where("kernel_task_run_id", &run_id);
    let to_lane = |mut message: NewModelLaneMessage, lane: String| {
        let routing = message.routing.as_mut().expect("typed routing");
        routing.target_role = format!("role-{lane}");
        routing.target_session = session_id_for(&lane);
        message.to_lane = ModelLaneTarget::Lane(lane);
        message
    };
    let send = |message| harness.as_create(harness.store.record_message(message));

    let stored = send(sample_message(label)).await.expect("positive control: the message is stored");
    let before = receipts().await;
    let mut session_payload = sample_message_with(label, "msg-hidden-session");
    session_payload.payload_ref = "provider-session://hidden/turn-1".into();
    let mut memory_payload = sample_message_with(label, "msg-hidden-memory");
    memory_payload.payload_ref = "provider-memory://hidden/fact-1".into();
    let mut foreign_stream = sample_message_with(label, "msg-foreign-stream");
    foreign_stream.event_ledger_stream_id = stream_id(other);
    let hidden = "payload_ref cannot use hidden provider/session memory";
    for (message, reason) in [
        (session_payload, hidden),
        (memory_payload, hidden),
        (foreign_stream, "message.event_ledger_stream_id must match source_lane.event_ledger_stream_id"),
        (to_lane(sample_message_with(label, "msg-foreign-target"), default_lane_id(other)),
            "message.run_id must match target_lane.run_id"),
    ] {
        let case = message.message_id.clone();
        match send(message).await {
            Err(ModelLaneError::InvalidInput(detail)) => assert!(detail.contains(reason), "{case}: {detail}"),
            outcome => panic!("{case} must be refused, got {outcome:?}"),
        }
        assert_eq!(receipts().await, before, "{case} stores nothing");
    }
    match send(to_lane(sample_message_with(label, "msg-missing-target"), "lane-missing".into())).await {
        Err(ModelLaneError::AuthorityDenied(detail)) => assert_eq!(detail, "ModelLaneMessage target lane unavailable"),
        outcome => panic!("a missing target lane must be refused, got {outcome:?}"),
    }

    // The same key and payload hash with another meaning.
    let conflict = format!("model_lane_message idempotency_key {} already belongs to semantic_hash ", stored.inner.idempotency_key);
    for (case, retry) in [
        ("another target", to_lane(sample_message(label), lane_id.clone())),
        ("added CRDT references", crdt_posture_message(label, &message_id(label))),
    ] {
        assert_eq!((&retry.idempotency_key, &retry.payload_sha256), (&stored.inner.idempotency_key, &stored.inner.payload_sha256));
        match send(retry).await {
            Err(ModelLaneError::IdempotencyConflict(detail)) => assert!(detail.starts_with(&conflict), "{case}: {detail}"),
            outcome => panic!("{case} must be refused, got {outcome:?}"),
        }
    }
    assert_eq!(receipts().await, before, "no refused message or retry stores a receipt");
    assert_eq!(send(sample_message(label)).await.expect("the identical retry"), stored);
    let replay = harness.read.run(harness.store.replay_run(&run_id)).await.expect("replay the run");
    assert_eq!(replay.messages, vec![stored]);

    let lease = |stream: String| NewModelLaneLease {
        lease_id: "lease-guard-table".into(),
        run_id: run_id.clone(),
        lane_id: Some(lane_id.clone()),
        scope: ModelLaneLeaseScope::Lane,
        scope_ref: format!("model-lane://{run_id}/{lane_id}"),
        holder_actor_id: "actor-guard-table".into(),
        holder_session_id: session_id_for(&lane_id),
        lease_expires_at_utc: "2099-09-02T00:00:00Z".into(),
        takeover_policy_ref: "lease-policy://mt002/recover-or-reclaim".into(),
        state: ModelLaneLeaseState::Active,
        event_ledger_stream_id: stream,
        work_packet_id: WP_ID.into(),
        micro_task_id: MT_ID.into(),
        task_board_id: TASK_BOARD_ID.into(),
        owner_session: owner_session(label),
        idempotency_key: "idem-lease-guard-table".into(),
        recovery_hint_ref: None,
        diagnostic_payload: json!({}),
    };
    let status = |stream: String| NewModelLaneMtRuntimeStatus {
        mt_status_id: "mt-status-guard-table".into(),
        run_id: run_id.clone(),
        work_packet_id: WP_ID.into(),
        micro_task_id: MT_ID.into(),
        task_board_id: TASK_BOARD_ID.into(),
        status: ModelLaneMtRuntimeStatus::ReadyForValidation,
        claimed_by_ref: None,
        blocker_ref: None,
        missing_resource_ref: None,
        proof_status_ref: None,
        hbr_status_ref: None,
        last_recovery_event_ref: None,
        last_runtime_status_ref: None,
        event_ledger_stream_id: stream,
        owner_session: owner_session(label),
        idempotency_key: "idem-mt-status-guard-table".into(),
        diagnostic_payload: json!({}),
    };
    for (kind, denied) in [
        ("model_lane_lease", harness.as_create(harness.store.record_lane_lease(lease(stream_id(other)))).await.map(|_| ())),
        ("model_lane_mt_runtime_status",
            harness.as_create(harness.store.record_mt_runtime_status(status(stream_id(other)))).await.map(|_| ())),
    ] {
        match denied {
            Err(ModelLaneError::InvalidInput(detail)) => assert_eq!(detail,
                format!("{kind}.event_ledger_stream_id must match run.event_ledger_stream_id")),
            outcome => panic!("{kind} on a foreign stream must be refused, got {outcome:?}"),
        }
    }
    assert_eq!(receipts().await, before, "no refused lease or status stores a receipt");
    harness.as_create(harness.store.record_lane_lease(lease(stream_id(label)))).await.expect("positive control: the lease");
    harness.as_create(harness.store.record_mt_runtime_status(status(stream_id(label)))).await
        .expect("positive control: the MT status");
    assert_eq!(receipts().await, before + 2, "one receipt each");
    harness.cleanup().await;
}

#[tokio::test]
async fn competing_terminal_updates_use_versioned_cas_and_failure_is_non_mutating() {
    let harness = Harness::create("terminal-cas").await;
    let run = sample_run("terminal-cas");
    let lane = sample_lane("terminal-cas");
    harness
        .as_create(harness.store.record_prepared_launch((run.clone(), lane.clone())))
        .await
        .expect("seed ready launch");

    let control = harness.store.test_terminal_commit_control();
    control.fail_next();
    let injected = harness
        .as_create(harness.store.record_lane_terminal_status(&lane.lane_id, ModelLaneStatus::Failed, "injected"))
        .await
        .expect_err("pre-commit failure must propagate");
    assert!(injected.to_string().contains("before durable mutation"));
    assert_eq!(
        harness
            .read
            .run(harness.store.replay_run(&run.run_id))
            .await
            .expect("failure leaves launch readable")
            .lanes[0]
            .status,
        ModelLaneStatus::Ready
    );

    control.pause_next();
    let paused_store = harness.store.clone();
    let paused_lane_id = lane.lane_id.clone();
    // A spawned task inherits no operation, so the paused writer carries its own Create.
    let (paused_create, paused_registry) = (harness.create.clone(), harness.fixture.capabilities.clone());
    let paused = tokio::spawn(async move {
        paused_create
            .run_with_configured_registry(paused_registry, paused_store.record_lane_terminal_status(
                &paused_lane_id,
                ModelLaneStatus::Completed,
                "completed concurrently",
            ))
            .await
    });
    control.wait_until_paused().await;

    let winner = harness
        .as_create(harness.store.record_lane_terminal_status(
            &lane.lane_id,
            ModelLaneStatus::Cancelled,
            "cancelled concurrently",
        ))
        .await
        .expect("one terminal writer wins");
    control.release_paused();
    let loser = paused
        .await
        .expect("paused writer task joins")
        .expect_err("stale terminal writer loses its compare-and-set");
    assert!(loser
        .to_string()
        .contains("changed while the lane transition was committing"));
    assert_eq!(winner.status, ModelLaneStatus::Cancelled);

    let replay = harness
        .read
        .run(harness.store.replay_run(&run.run_id))
        .await
        .expect("terminal winner is canonical");
    assert_eq!(replay.lanes.len(), 1);
    assert_eq!(replay.lanes[0].status, ModelLaneStatus::Cancelled);
    assert_eq!(
        replay.lanes[0].event_ledger_event_id,
        winner.event_ledger_event_id
    );
    harness.cleanup().await;
}

const MODEL_ID: &str = "model://local/mt002";

fn run_id(label: &str) -> String {
    format!("run-mt002-{label}")
}

fn default_lane_id(label: &str) -> String {
    format!("lane-mt002-{label}")
}

fn message_id(label: &str) -> String {
    format!("message-mt002-{label}")
}

fn stream_id(label: &str) -> String {
    format!("model-lane://mt002/{label}")
}

fn coordinator_session_id(label: &str) -> String {
    format!("coordinator-mt002-{label}")
}

fn owner_session(label: &str) -> String {
    format!("owner-mt002-{label}")
}

fn projection_plan_ref(label: &str) -> String {
    format!("projection-plan://mt002/{label}")
}

fn consent_receipt_ref(label: &str) -> String {
    format!("consent://mt002/{label}")
}

fn session_id_for(lane_id: &str) -> String {
    format!("session-{lane_id}")
}

fn model_session_id_for(lane_id: &str) -> String {
    format!("model-session-{lane_id}")
}

/// Registers the exact five-field attribution of `scope` as an ACTIVE authenticated
/// resource-access context. Production composes this registry from the authentication/session
/// authority; ModelLaneStore::new_scoped is intentionally fail-closed without it.
fn register_active_context(lifecycle: &ResourceAccessLifecycleRegistry, scope: &ResourceScope) {
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(scope)
        .expect("proof scope must carry all five exact attribution fields");
    lifecycle
        .register_active(exact)
        .expect("register active authenticated resource-access context");
}

fn exact_scope(label: &str) -> ResourceScope {
    ResourceScope::new(OwnerAccountId::mint(), ActorPrincipalId::mint())
        .with_session(AuthenticatedSessionRef::mint())
        .with_access_space(AccessSpaceRef::mint())
        .with_workspace(
            WorkspaceScopeRef::new(format!("workspace-mt002-{label}")).expect("nonblank workspace"),
        )
}

/// The five stored scope strings for `scope`, in canonical column order.
fn expected_scope_fields(scope: &ResourceScope) -> [String; 5] {
    [
        scope.owner_account_id.as_uuid().to_string(),
        scope.actor_principal_id.as_uuid().to_string(),
        scope
            .authenticated_session
            .expect("exact session")
            .as_uuid()
            .to_string(),
        scope
            .access_space
            .expect("exact access space")
            .as_uuid()
            .to_string(),
        scope
            .workspace
            .clone()
            .expect("exact workspace")
            .as_str()
            .to_owned(),
    ]
}

fn harness_scope_owner(harness: &Harness) -> String {
    harness.scope.owner_account_id.as_uuid().to_string()
}

fn one_field_mismatches(scope: &ResourceScope) -> Vec<ResourceScope> {
    let workspace = scope.workspace.clone().expect("exact workspace");
    vec![
        ResourceScope::new(OwnerAccountId::mint(), scope.actor_principal_id)
            .with_session(scope.authenticated_session.expect("exact session"))
            .with_access_space(scope.access_space.expect("exact access space"))
            .with_workspace(workspace.clone()),
        ResourceScope::new(scope.owner_account_id, ActorPrincipalId::mint())
            .with_session(scope.authenticated_session.expect("exact session"))
            .with_access_space(scope.access_space.expect("exact access space"))
            .with_workspace(workspace.clone()),
        ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
            .with_session(AuthenticatedSessionRef::mint())
            .with_access_space(scope.access_space.expect("exact access space"))
            .with_workspace(workspace.clone()),
        ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
            .with_session(scope.authenticated_session.expect("exact session"))
            .with_access_space(AccessSpaceRef::mint())
            .with_workspace(workspace),
        ResourceScope::new(scope.owner_account_id, scope.actor_principal_id)
            .with_session(scope.authenticated_session.expect("exact session"))
            .with_access_space(scope.access_space.expect("exact access space"))
            .with_workspace(
                WorkspaceScopeRef::new("workspace-mt002-foreign").expect("nonblank workspace"),
            ),
    ]
}

fn sample_run(label: &str) -> NewModelLaneRun {
    sample_run_with_lanes(label, vec![default_lane_id(label)], false)
}

fn sample_run_with_lanes(label: &str, lane_ids: Vec<String>, cloud: bool) -> NewModelLaneRun {
    NewModelLaneRun {
        engine_profile: None,
        run_id: run_id(label),
        trace_id: format!("trace-mt002-{label}"),
        run_span_id: format!("span-run-mt002-{label}"),
        coordinator_session_id: coordinator_session_id(label),
        routing_policy: if cloud {
            "mixed_local_cloud_subagent".into()
        } else {
            "local_first".into()
        },
        context_bundle_id: format!("context-mt002-{label}"),
        lane_ids,
        event_ledger_stream_id: stream_id(label),
        artifact_namespace: format!("artifact://mt002/{label}"),
        projection_plan_ref: cloud.then(|| projection_plan_ref(label)),
        consent_receipt_ref: cloud.then(|| consent_receipt_ref(label)),
        work_packet_id: Some(WP_ID.into()),
        micro_task_id: Some(MT_ID.into()),
        task_board_id: Some(TASK_BOARD_ID.into()),
        owner_session: owner_session(label),
        idempotency_key: format!("mt002-run-{label}"),
        replay_order_key: format!("0001-{label}"),
        replay_after_event_ledger_seq: None,
        recovery_state: ModelLaneRecoveryState::Restartable,
        failstate_code: None,
        reason_ref: None,
        recovery_hint_ref: Some("usermanual://model-lane/recovery".into()),
        locus_binding: Some(sample_locus(label)),
        memory_pack_ref: format!("memory-pack://mt002/{label}"),
        memory_pack_hash: "a".repeat(64),
        determinism_mode: "strict".into(),
        budget_summary_ref: format!("budget://mt002/{label}"),
        selected_model_id: Some(MODEL_ID.into()),
        candidate_model_ids: vec![MODEL_ID.into()],
        procedural_review_status: "approved".into(),
        truncation_warning_ref: None,
        rejection_reason_refs: Vec::new(),
    }
}

fn sample_lane(label: &str) -> NewModelLane {
    scoped_lane(
        label,
        &default_lane_id(label),
        ModelLaneKind::LocalModel,
        RuntimeBinding::Local,
        LaunchAuthority::ModelRuntime,
    )
}

fn scoped_lane(
    label: &str,
    lane_id: &str,
    kind: ModelLaneKind,
    runtime_binding: RuntimeBinding,
    launch_authority: LaunchAuthority,
) -> NewModelLane {
    let provider_kind = provider_kind_for(&runtime_binding);
    let cloud = runtime_binding == RuntimeBinding::Cloud;
    let process_backed = matches!(
        runtime_binding,
        RuntimeBinding::Local | RuntimeBinding::Cloud | RuntimeBinding::CliBridge
    );
    let session_id = session_id_for(lane_id);
    let model_session_id = model_session_id_for(lane_id);
    NewModelLane {
        engine_profile: None,
        lane_id: lane_id.into(),
        run_id: run_id(label),
        trace_id: format!("trace-mt002-{label}"),
        lane_span_id: format!("span-{lane_id}-{label}"),
        event_ledger_stream_id: stream_id(label),
        kind,
        role: format!("role-{lane_id}"),
        // The names of the app: the end of a cloud lane is stored only for them.
        backend: if cloud { "cloud_lane_openai".into() } else { format!("{runtime_binding:?}").to_ascii_lowercase() },
        model_id: Some(MODEL_ID.into()),
        session_id: session_id.clone(),
        model_session_id: model_session_id.clone(),
        adapter_id: if cloud { "openai_byok".into() } else { format!("adapter-{lane_id}") },
        runtime_binding: runtime_binding.clone(),
        launch_authority: launch_authority.clone(),
        provider_kind: provider_kind.clone(),
        capability_token_ids: vec!["capability://mt002/read".into()],
        effective_capability_snapshot_ref: Some("capability://mt002/snapshot".into()),
        capability_negotiation_ref: Some(format!("capability://mt002/negotiation/{lane_id}")),
        provider_feature_profile_ref: Some(format!(
            "provider-feature-profile://{}",
            provider_kind.as_str()
        )),
        requested_execution_policy_ref: Some(format!(
            "execution-policy://requested/{}",
            runtime_binding.as_str()
        )),
        effective_execution_policy_ref: Some(format!(
            "execution-policy://effective/{}",
            launch_authority.as_str()
        )),
        projection_plan_ref: cloud.then(|| projection_plan_ref(label)),
        consent_receipt_ref: cloud.then(|| consent_receipt_ref(label)),
        tool_gate_decision_refs: vec!["tool-gate://mt002/read".into()],
        status: ModelLaneStatus::Ready,
        recovery_state: ModelLaneRecoveryState::Restartable,
        heartbeat_at_utc: Some("2026-09-02T00:00:00Z".into()),
        lease_expires_at_utc: Some("2099-09-02T00:00:00Z".into()),
        reclaim_after_utc: Some("2099-09-02T00:01:00Z".into()),
        restart_generation: 0,
        cancellation_ref: Some(format!("cancel://mt002/{lane_id}")),
        reclaim_policy_ref: Some("reclaim://mt002".into()),
        terminal_status_mapping_ref: Some(format!(
            "terminal-status://session-broker/{}",
            runtime_binding.as_str()
        )),
        process_ownership_ref: process_backed.then(|| format!("process://mt002/{lane_id}")),
        no_os_process_reason_ref: (!process_backed)
            .then(|| format!("no-os-process://mt002/{lane_id}")),
        backpressure_ref: None,
        loop_counter_ref: Some("loop://mt002".into()),
        last_runtime_status_ref: Some("runtime://mt002/ready".into()),
        last_recovery_event_ref: None,
        failstate_code: None,
        startup_failure_ref: None,
        reason_ref: None,
        recovery_hint_ref: Some("usermanual://model-lane/recovery".into()),
        work_packet_id: Some(WP_ID.into()),
        micro_task_id: Some(MT_ID.into()),
        task_board_id: Some(TASK_BOARD_ID.into()),
        owner_session: owner_session(label),
        locus_binding: Some(sample_locus_for(label, &session_id, &model_session_id)),
    }
}

fn provider_kind_for(runtime_binding: &RuntimeBinding) -> ModelLaneProviderKind {
    match runtime_binding {
        RuntimeBinding::Local => ModelLaneProviderKind::LocalRuntime,
        RuntimeBinding::Cloud => ModelLaneProviderKind::OpenAi,
        RuntimeBinding::CliBridge => ModelLaneProviderKind::OfficialCli,
        RuntimeBinding::Human => ModelLaneProviderKind::Human,
        RuntimeBinding::Subagent => ModelLaneProviderKind::Subagent,
        RuntimeBinding::Validator => ModelLaneProviderKind::Validator,
    }
}

async fn assert_terminal_payload(harness: &Harness, lane: &ModelLaneRecord, previous: &ModelLaneRecord, reason: &str) {
    let inspector = harness.inspector();
    let table = inspector.table_selector("kernel_event_ledger").await.expect("canonical ledger");
    let fields = [table.field("payload").expect("payload"), table.field("session_run_id").expect("stream"),
        table.field("kernel_task_run_id").expect("task run")];
    let rows = inspector.project(&table, &fields, RowFilter::FieldEquals {
        field: table.field("event_id").expect("event identity"), value: lane.event_ledger_event_id.clone().into(),
    }).await.expect("read winning canonical terminal event");
    assert_eq!(rows.len(), 1);
    let row = &rows[0].values;
    assert_eq!(row["session_run_id"], json!(lane.event_ledger_stream_id));
    assert_eq!(row["kernel_task_run_id"], json!(lane.run_id));
    let payload: serde_json::Value = serde_json::from_str(row["payload"]["event_payload_json"].as_str().expect("durable JSON envelope"))
        .expect("decode winning terminal payload");
    assert_eq!(payload["schema_id"], "hsk.model_lane_terminal@1");
    assert_eq!(payload["dexterity_kernel"], "Dexterity");
    for (field, value) in ["owner_account_id", "actor_principal_id", "authenticated_session_id", "access_space_id", "workspace_id"]
        .into_iter().zip(expected_scope_fields(&harness.scope)) { assert_eq!(payload[field], json!(value)); }
    assert_eq!(payload["lane_id"], json!(lane.lane_id));
    assert_eq!(payload["run_id"], json!(lane.run_id));
    assert_eq!(payload["status"], json!(lane.status.as_str()));
    assert_eq!(payload["reason"], reason);
    assert_eq!(payload["previous_event_ledger_event_id"], json!(previous.event_ledger_event_id));
    assert_eq!(payload["previous_event_ledger_seq"], json!(previous.event_ledger_seq));
    let canonical = serde_json::to_value(&lane.inner).expect("canonical lane serializes");
    let canonical_record = canonical.as_object().expect("canonical lane record object");
    let record = payload.get("record").and_then(serde_json::Value::as_object)
        .expect("terminal payload has a flattened record object");
    for field in ["lane_id", "run_id", "status", "failstate_code", "startup_failure_ref", "recovery_state"] {
        let expected = canonical_record.get(field).expect("canonical terminal field exists");
        assert_eq!(record.get(field), Some(expected), "present flattened canonical terminal field {field}");
    }
    assert!(record.get("inner").is_none());
    match lane.status {
        ModelLaneStatus::Failed => {
            assert_eq!(record.get("failstate_code"), Some(&json!("failed")));
            assert_eq!(record.get("recovery_state"), Some(&json!("reclaimable")));
            assert_eq!(lane.startup_failure_ref.as_deref(),
                Some(format!("terminal-failure://dexterity/{}", lane.lane_id).as_str()));
        }
        ModelLaneStatus::Cancelled => {
            assert_eq!(record.get("failstate_code"), Some(&json!("cancelled")));
            assert_eq!(record.get("recovery_state"), Some(&json!("terminal")));
            assert_eq!(lane.startup_failure_ref, previous.startup_failure_ref);
        }
        ModelLaneStatus::Completed => {
            assert_eq!(record.get("failstate_code"), Some(&serde_json::Value::Null));
            assert_eq!(record.get("recovery_state"), Some(&json!("terminal")));
            assert_eq!(lane.startup_failure_ref, previous.startup_failure_ref);
            if previous.startup_failure_ref.is_none() {
                assert_eq!(record.get("startup_failure_ref"), Some(&serde_json::Value::Null));
            }
        }
        _ => panic!("terminal payload requires a terminal status"),
    }
}

fn cloud_target_message(label: &str, message_id: &str) -> NewModelLaneMessage {
    let mut message = sample_message_with(label, message_id);
    message.to_lane = ModelLaneTarget::Lane("lane-cloud".into());
    let routing = message.routing.as_mut().expect("typed routing");
    routing.target_role = "role-lane-cloud".into();
    routing.target_session = session_id_for("lane-cloud");
    message
}

fn sample_message(label: &str) -> NewModelLaneMessage {
    sample_message_with(label, &message_id(label))
}

fn sample_message_with(label: &str, message_id: &str) -> NewModelLaneMessage {
    NewModelLaneMessage {
        message_id: message_id.into(),
        run_id: run_id(label),
        trace_id: format!("trace-mt002-{label}"),
        message_span_id: format!("span-{message_id}"),
        parent_span_id: Some(format!("span-lane-mt002-{label}-{label}")),
        linked_span_contexts: vec![format!("trace-mt002-{label}")],
        from_lane_id: default_lane_id(label),
        to_lane: ModelLaneTarget::Coordinator,
        routing: Some(ModelLaneRoutingMetadata {
            target_role: "coordinator".into(),
            target_session: coordinator_session_id(label),
            correlation_id: format!("correlation-{message_id}"),
            requires_ack: true,
            ack_for: None,
        }),
        kind: ModelLaneMessageKind::Proposal,
        payload_ref: format!("artifact://mt002/{label}/{message_id}"),
        payload_sha256: "b".repeat(64),
        event_ledger_stream_id: stream_id(label),
        summary: "typed local advisory proposal".into(),
        authority: ModelLaneAuthority::Advisory,
        promotion_decision_id: None,
        promotion_gate_ref: None,
        promotion_receipt_ref: None,
        validator_verdict_ref: None,
        operator_decision_ref: None,
        promoted_artifact_ref: None,
        promoted_artifact_sha256: None,
        promoted_artifact_version: None,
        tool_gate_decision_refs: vec!["tool-gate://mt002/read".into()],
        coordinator_session_id: coordinator_session_id(label),
        work_packet_id: Some(WP_ID.into()),
        micro_task_id: Some(MT_ID.into()),
        task_board_id: Some(TASK_BOARD_ID.into()),
        owner_session: owner_session(label),
        locus_binding: Some(sample_locus(label)),
        idempotency_key: format!("mt002-{message_id}"),
        replay_order_key: format!("0002-{message_id}"),
        replay_after_event_ledger_seq: None,
        proposal_ref: Some(format!("proposal://mt002/{label}")),
        // No CRDT posture by default: ordinary advisory messages carry null
        // crdt_* fields in production, and every non-null crdt_update_ref is
        // dereferenced against real persisted Yjs bytes at admission.
        crdt_update_ref: None,
        crdt_base_snapshot_ref: None,
        crdt_state_vector: None,
        crdt_proposal_ref: None,
        crdt_stale_base_ref: None,
        failstate_code: None,
        reason_ref: None,
        recovery_hint_ref: Some("usermanual://model-lane/message-replay".into()),
        created_at_utc: "2026-09-02T00:00:00Z".into(),
        diagnostic_payload: json!({
            "flight_recorder": "wired",
            "internal_diagnostics": "deferred",
            "palmistry": "deferred"
        }),
    }
}

/// A message declaring a COMPLETE but synthetic CRDT posture, used only by
/// validation negatives that are rejected before any durable authority
/// resolution runs.
fn crdt_posture_message(label: &str, message_id: &str) -> NewModelLaneMessage {
    let mut message = sample_message_with(label, message_id);
    message.crdt_update_ref = Some(format!("crdt-update://mt002/{message_id}"));
    message.crdt_base_snapshot_ref = Some("crdt-snapshot://mt002/base".into());
    message.crdt_state_vector = Some("sv:1".into());
    message.crdt_proposal_ref = Some(format!("crdt-proposal://mt002/{message_id}"));
    message
}

fn sample_locus(label: &str) -> ModelLaneLocusBinding {
    let lane_id = default_lane_id(label);
    sample_locus_for(
        label,
        &session_id_for(&lane_id),
        &model_session_id_for(&lane_id),
    )
}

fn sample_locus_for(
    label: &str,
    session_id: &str,
    model_session_id: &str,
) -> ModelLaneLocusBinding {
    ModelLaneLocusBinding {
        work_packet_id: WP_ID.into(),
        micro_task_id: MT_ID.into(),
        task_board_id: Some(TASK_BOARD_ID.into()),
        coordinator_session_id: coordinator_session_id(label),
        session_id: session_id.into(),
        model_session_id: model_session_id.into(),
        owner_session: owner_session(label),
        locus_binding_ref: format!("locus://wp1/mt002/{label}"),
    }
}

struct DexterityProofFactory {
    ledger: LedgerBatcher,
    unloads: Arc<AtomicUsize>,
    scope: ResourceScope,
}

#[async_trait]
impl ModelSessionFactory for DexterityProofFactory {
    async fn create(&self, request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        let record_id = ProcessOwnershipRecordId::new_v7();
        let os_pid = 55000 + request.instance_id.instance;
        let mut metadata = json!({});
        ExactResourceScopeAttribution::try_from_resource_scope(&self.scope)
            .and_then(|scope| scope.stamp_json_object(&mut metadata))
            .map_err(|err| SwarmError::FactoryFailed(err.to_string()))?;
        let start = ProcessStart::new(
            ProcessEngineKind::LlamaCpp,
            request.owner_role.clone(),
            request.owner_wp.clone(),
        )
        .with_process_uuid(record_id.as_uuid())
        .with_os_pid(os_pid)
        .with_parent_session_id(request.parent_session_id.clone())
        .with_wp_id(request.wp_id.clone().unwrap_or_default())
        .with_mt_id(request.mt_id.clone().unwrap_or_default())
        .with_metadata_jsonb(metadata);
        let reservation = self.ledger.try_reserve_lifecycles(1)
            .map_err(|err| SwarmError::LedgerFailed(err.to_string()))?
            .pop().expect("one complete START/STOP reservation");
        let (lifecycle, ack) = reservation.begin_with_durable_ack(start.clone())
            .map_err(|err| SwarmError::LedgerFailed(err.to_string()))?;
        ack.wait(std::time::Duration::from_secs(5)).await
            .map_err(|err| SwarmError::LedgerFailed(err.to_string()))?;

        let mut owned_runtime = DexterityProofRuntime::new(self.unloads.clone());
        let model_id = owned_runtime
            .load(dexterity_load_spec())
            .await
            .map_err(|err| SwarmError::FactoryFailed(err.to_string()))?;
        let owned_runtime = Arc::new(tokio::sync::Mutex::new(owned_runtime));
        let shared_runtime = DexterityProofRuntime::new(self.unloads.clone());
        let teardown: handshake_core::swarm_orchestration::SessionTeardown = Arc::new(move || {
            let owned_runtime = Arc::clone(&owned_runtime);
            Box::pin(async move {
                owned_runtime
                    .lock()
                    .await
                    .unload(model_id)
                    .await
                    .map_err(|err| SwarmError::Internal(err.to_string()))
            })
        });
        let mut live = LiveSession::new(
            Arc::new(shared_runtime),
            model_id,
            CancellationToken::new(),
            teardown,
            record_id,
            os_pid,
        ).with_ledger_start(ProcessEngineKind::LlamaCpp, start);
        live.ledger_lifecycle = Some(Arc::new(lifecycle));
        Ok(live)
    }
}

struct DexterityProofRuntime {
    capabilities: ModelCapabilities,
    kv: KvCacheHandle,
    lora: LoraStackHandle,
    steering: SteeringHookHandle,
    unloads: Arc<AtomicUsize>,
}

impl DexterityProofRuntime {
    fn new(unloads: Arc<AtomicUsize>) -> Self {
        Self {
            capabilities: ModelCapabilities::default(),
            kv: KvCacheHandle::new("dexterity-mt003-kv"),
            lora: LoraStackHandle::new("dexterity-mt003-lora"),
            steering: SteeringHookHandle::new("dexterity-mt003-steering"),
            unloads,
        }
    }
}

#[async_trait]
impl ModelRuntime for DexterityProofRuntime {
    async fn load(&mut self, _spec: LoadSpec) -> Result<ModelId, ModelRuntimeError> {
        Ok(ModelId::new_v7())
    }

    async fn unload(&mut self, _id: ModelId) -> Result<(), ModelRuntimeError> {
        self.unloads.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn generate(&self, req: GenerateRequest) -> TokenStream {
        let cancel = req.cancel.clone();
        let items = (0..req.max_tokens.min(2)).map(move |i| {
            if cancel.is_cancelled() {
                Err(ModelRuntimeError::Cancelled)
            } else {
                Ok(handshake_core::model_runtime::GeneratedToken {
                    token_id: i,
                    text: format!("dexterity-token-{i}"),
                    logprob: None,
                    finish_reason: None,
                })
            }
        });
        Box::pin(stream::iter(items.collect::<Vec<_>>()))
    }

    async fn score(&self, _id: ModelId, _sequence: Vec<u32>) -> Result<Score, ModelRuntimeError> {
        Ok(Score {
            token_logprobs: vec![],
            mean_logprob: 0.0,
        })
    }

    async fn embed(&self, _id: ModelId, _text: &str) -> Result<Embedding, ModelRuntimeError> {
        Ok(Embedding { vector: vec![] })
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

fn dexterity_load_spec() -> LoadSpec {
    LoadSpec {
        artifact_path: std::path::PathBuf::from("dexterity-mt003-artifact"),
        sha256_expected: "a".repeat(64),
        runtime_kind: RuntimeKind::LlamaCpp,
        sampling_defaults: SamplingParams::default(),
        kv_cache_policy: KvCachePolicy::Default {
            quant: KvQuantSupport::Q4,
            prefix_cache_ttl_seconds: 0,
            max_bytes: None,
        },
        declared_capabilities: ModelCapabilities::default(),
        provider: ProviderKind::Local,
        engine_origin: None,
        external_engine_import: None,
    }
}
