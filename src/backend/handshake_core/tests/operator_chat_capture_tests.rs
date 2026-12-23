//! WP-1 MT-012 operator chat: fail-closed launch, stream JSON, and real embedded-Surreal CLI cwd proof.

#[cfg(all(feature = "runtime-full", feature = "surreal-test-support"))]
mod account_session_support;
#[cfg(all(feature = "runtime-full", feature = "surreal-test-support"))]
mod user_manual_support;
#[cfg(all(feature = "runtime-full", feature = "test-utils", feature = "surreal-test-support"))]
#[allow(dead_code)]
mod large_stack_support;

mod process_ledger_surreal_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use uuid::Uuid;

use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError,
};
use handshake_core::model_runtime::catalog::ModelCatalog;
use handshake_core::model_runtime::cloud::{
    AllowlistedCliBridgeConfig, CliBridgeConfig, CliInvocationContext, CliInvocationReceipt,
    CliKind, CliModelAllowlist, CliOutputFormat, CliSubprocessSpawner, CloudLaneObservability,
    LiveCliSpawner, OfficialCliBridgeError,
};
use handshake_core::model_runtime::ModelId;
use handshake_core::process_ledger::{
    drain_and_join_ledger_writer, LedgerBatcher, LedgerBatcherConfig, LedgerDrainJoinOutcome,
    LedgerEvent, NoopOverflowSink, ProcessLedgerError, ProcessLedgerStore, ProductionSandboxKill,
    ReclaimResourceScope, RowAdmissionCheck, ScopedReclaim,
};
use handshake_core::storage::surreal::{RowFilter, ScalarValue};
use handshake_core::swarm_orchestration::model_lane::{
    LaunchAuthority, ModelLaneDiagnosticTier, ModelLaneDiagnosticTierState, ModelLaneKind,
    ModelLaneMessageKind, ModelLaneProviderKind, ModelLaneStore, RuntimeBinding,
};
use handshake_core::swarm_orchestration::operator_chat::{
    OperatorChatLaneKind, OperatorChatLaunchService, OperatorChatSelection,
    OPERATOR_CHAT_CLI_ADAPTER,
};
use handshake_core::swarm_orchestration::resource_scope::{
    ExactResourceScopeAttribution,
};
use handshake_core::swarm_orchestration::{
    CloudLaneFactoryConfig, LiveSession, ModelSessionFactory, ProductionModelSessionFactory,
    RecordingSwarmSink, RunBudget, SpawnRequest, SwarmConfig, SwarmCoordinator, SwarmError,
};
use process_ledger_surreal_support::{scope_metadata, ProcessLedgerSurrealHarness};

#[derive(Default)]
struct CapturingRecorder {
    events: Mutex<Vec<FlightRecorderEvent>>,
}

#[async_trait]
impl FlightRecorder for CapturingRecorder {
    async fn record_event(&self, event: FlightRecorderEvent) -> Result<(), RecorderError> {
        self.events.lock().expect("events lock").push(event);
        Ok(())
    }

    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        Ok(0)
    }

    async fn list_events(
        &self,
        _filter: EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Ok(self.events.lock().expect("events lock").clone())
    }
}

impl CapturingRecorder {
    /// Every `payload.event_id` / `payload.fr_event` string across captured events.
    fn event_markers(&self) -> Vec<String> {
        self.events
            .lock()
            .expect("events lock")
            .iter()
            .flat_map(|e| {
                let mut out = Vec::new();
                if let Some(id) = e.payload.get("event_id").and_then(|v| v.as_str()) {
                    out.push(id.to_string());
                }
                if let Some(id) = e.payload.get("fr_event").and_then(|v| v.as_str()) {
                    out.push(id.to_string());
                }
                out
            })
            .collect()
    }
}

fn operator_chat_process_scope() -> ReclaimResourceScope {
    ReclaimResourceScope {
        account_uuid: Uuid::from_u128(0x11),
        actor_uuid: Uuid::from_u128(0x12),
        session_uuid: Uuid::from_u128(0x13),
        workspace_id: "operator-chat-process-ledger-tests".to_string(),
        access_space_uuid: Uuid::from_u128(0x14),
    }
}

fn operator_chat_process_metadata() -> Value {
    scope_metadata(&operator_chat_process_scope())
}

struct ExplicitTestScopeStore {
    inner: Arc<dyn ProcessLedgerStore>,
}

fn stamp_operator_chat_scope(event: &mut LedgerEvent) -> Result<(), ProcessLedgerError> {
    let metadata = match event {
        LedgerEvent::Start(start) => &mut start.metadata_jsonb,
        LedgerEvent::Stop(stop) => &mut stop.metadata_jsonb,
    };
    let object = metadata.as_object_mut().ok_or_else(|| {
        ProcessLedgerError::InvalidConfig(
            "CLI test lifecycle metadata must be an object".to_string(),
        )
    })?;
    let exact = operator_chat_process_metadata();
    object.extend(exact.as_object().expect("exact test scope is an object").clone());
    Ok(())
}

#[async_trait]
impl ProcessLedgerStore for ExplicitTestScopeStore {
    /// The check of the inner store, asked about the stamped row it will receive.
    fn row_admission(&self) -> RowAdmissionCheck {
        let check = self.inner.row_admission();
        Arc::new(move |event: &LedgerEvent| {
            let mut event = event.clone();
            stamp_operator_chat_scope(&mut event)?;
            check(&event)
        })
    }

    async fn write_batch(&self, mut events: Vec<LedgerEvent>) -> Result<(), ProcessLedgerError> {
        for event in &mut events {
            stamp_operator_chat_scope(event)?;
        }
        self.inner.write_batch(events).await
    }
}

struct CountingFactory {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ModelSessionFactory for CountingFactory {
    async fn create(&self, _request: &SpawnRequest) -> Result<LiveSession, SwarmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(SwarmError::FactoryFailed(
            "CountingFactory must not be called when the launch fails closed".into(),
        ))
    }
}

/// A CLI-bridge exe path that exists (register_bridge validates exe-exists). The
/// crate's own Cargo.toml is a stable always-present file.
fn loopback_cli_exe() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")
}

fn loopback_cli_exe_for_kind(cli_kind: CliKind) -> std::path::PathBuf {
    #[cfg(windows)]
    if cli_kind == CliKind::CodexCli {
        return std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .map(|directory| directory.join("codex.cmd"))
            .find(|candidate| candidate.is_file())
            .expect("canonical codex.cmd must be installed on PATH for the Codex CLI lane proof");
    }
    loopback_cli_exe()
}

fn loopback_cli_config() -> CliBridgeConfig {
    loopback_cli_config_for_kind(CliKind::CodexCli)
}

fn loopback_cli_config_for_kind(cli_kind: CliKind) -> CliBridgeConfig {
    CliBridgeConfig {
        cli_kind,
        executable_path: loopback_cli_exe_for_kind(cli_kind),
        args_template: vec![
            "exec".into(),
            "--json".into(),
            "--model".into(),
            "{model}".into(),
            "{prompt}".into(),
        ],
        // JSON-stream so the launched runtime's stdout is TYPED codex activity.
        output_format: CliOutputFormat::JsonStream,
        env_vars: std::collections::HashMap::new(),
        working_dir: None,
        timeout_seconds: 60,
    }
}

fn existing_working_dir() -> &'static str {
    env!("CARGO_MANIFEST_DIR")
}

fn cli_selection(working_dir: &str, prompt: &str, owner: &str) -> OperatorChatSelection {
    OperatorChatSelection {
        engine_profile: None,
        engine_profile_session: None,
        lane_kind: OperatorChatLaneKind::Cli,
        model_id: "claude-sonnet-4".into(),
        cloud_provider: None,
        cli_provider: Some("claude_code".into()),
        working_dir: working_dir.into(),
        worktree_id: Some("wt-operator-chat".into()),
        prompt: prompt.into(),
        owner_session: owner.into(),
        parent_session_id: "operator-chat-parent".into(),
        work_packet_id: Some("WP-1-Multi-Model-Orchestration-Lifecycle-Telemetry-v1".into()),
        micro_task_id: Some("MT-012".into()),
    }
}

#[cfg(all(feature = "runtime-full", feature = "surreal-test-support"))]
#[tokio::test]
async fn r172_21_row_2_job_admission_persists_canonical_creation_basis() {
    use handshake_core::api::{jobs::CreateJobRequest, operator_chat::prepare_operator_chat_first};
    use handshake_core::storage::{surreal::SurrealDatabase, tests::embedded_test_backend};
    use handshake_core::swarm_orchestration::operator_chat::OperatorChatSubmission;
    use handshake_job_admission::CheckedJobCreation;
    use sha2::{Digest, Sha256};
    use tokio::time::Instant;

    let backend = embedded_test_backend()
        .await
        .expect("open the composed SurrealDB schema");
    let account = account_session_support::AccountFixture::install(&backend.storage).await;
    let database = SurrealDatabase::new(backend.storage.clone());
    let state = Arc::new(user_manual_support::app_state_for(&database).await);
    let workspace_id = account.create_workspace(&state).await;
    let job_inputs = json!({
        "backend": "local",
        "model_id": "r172-21-row-2-unstarted",
        "session_id": Uuid::now_v7(),
    });
    let mut prepared = prepare_operator_chat_first(
        state,
        account.headers(),
        CreateJobRequest {
            job_kind: "model_run".to_owned(),
            protocol_id: "protocol-default".to_owned(),
            doc_id: None,
            job_inputs: Some(job_inputs.clone()),
            workspace_id: Some(workspace_id.clone()),
        },
        Instant::now() + Duration::from_secs(30),
    );
    prepared.prepare().await;
    let mut operation = match prepared.into_operation() {
        Ok(operation) => operation,
        Err(prepared) => match prepared.preparation() {
            handshake_core::api::operator_chat::OperatorChatPreparationState::ReturnedError(
                error,
            ) => {
                panic!("prepare authenticated JobAdmission: {error}")
            }
            _ => panic!("authenticated JobAdmission preparation did not resolve"),
        },
    };
    let job_id = operation.first_job_id();
    operation
        .submit_first_prepared()
        .await
        .expect("reserve and submit one JobAdmission");
    assert!(matches!(
        operation.first_submission(),
        OperatorChatSubmission::WriterInstalled
    ));
    // Drain the submitted writer and cancel its queued job without starting model work.
    let drain = operation.drain().await;
    drop(operation);

    let inspector = backend.storage.test_inspector();
    let jobs = inspector
        .table_selector("ai_jobs")
        .await
        .expect("composed ai_jobs");
    let json_field = jobs.field("creation_basis_json").expect("basis JSON field");
    let sha256_field = jobs
        .field("creation_basis_sha256")
        .expect("basis SHA-256 field");
    let job_key = job_id.to_string();
    let rows = inspector
        .project(
            &jobs,
            &[json_field, sha256_field],
            RowFilter::IdEquals(job_key.clone()),
        )
        .await
        .expect("read the committed job from the composed store");
    let [row] = rows.as_slice() else {
        panic!(
            "expected one admitted job {job_id}, found {}; drain: {drain:?}",
            rows.len()
        );
    };
    assert_eq!(row.record_id.table, "ai_jobs");
    assert_eq!(row.record_id.key_string(), Some(job_key.as_str()));
    let basis_json = row.values["creation_basis_json"]
        .as_str()
        .expect("stored basis JSON");
    let stored_sha256 = row.values["creation_basis_sha256"]
        .as_str()
        .expect("stored basis SHA-256");
    assert_eq!(
        stored_sha256,
        hex::encode(Sha256::digest(basis_json.as_bytes()))
    );
    let basis = CheckedJobCreation::decode_persisted(basis_json, stored_sha256)
        .expect("persisted creation basis is canonical");
    assert_eq!(basis.identity().job_id(), job_id);
    assert_eq!(basis.scope().workspace_id.as_str(), workspace_id);
    assert_eq!(
        basis.scope().owner_account_id.as_uuid().to_string(),
        account.account_id
    );
    assert_eq!(
        basis.scope().actor_principal_id.as_uuid().to_string(),
        account.principal_id
    );
    assert_eq!(
        basis.scope().authenticated_session_id.as_uuid().to_string(),
        account.session_id
    );
    assert_eq!(
        basis.scope().access_space_id.as_uuid().to_string(),
        account.access_space_id
    );
    assert_eq!(basis.descriptor().job_kind, "model_run");
    assert_eq!(basis.descriptor().protocol_id, "protocol-default");
    assert_eq!(basis.descriptor().job_inputs.as_ref(), Some(&job_inputs));
    drain.expect("settle the writer and retire the owned queued job");

    drop(inspector);
    drop(database);
    drop(account);
    backend
        .close_and_remove()
        .await
        .expect("retire the isolated composed store");
    eprintln!("R172-21 row 2 ai_jobs:{job_id} creation_basis_sha256={stored_sha256}");
}

/// Negative: a launch whose coordinator has NO ModelLaneStore fails closed and
/// the factory is never called (bypass/absent-store guard).
#[tokio::test]
async fn operator_chat_launch_without_model_lane_store_fails_closed() {
    let (ledger, _drain) =
        LedgerBatcher::manual_for_tests(LedgerBatcherConfig::default(), Arc::new(NoopOverflowSink))
            .expect("manual process ledger");
    let calls = Arc::new(AtomicUsize::new(0));
    let coordinator = SwarmCoordinator::new(
        SwarmConfig::new(RunBudget::defaulted(1)),
        Arc::new(CountingFactory {
            calls: calls.clone(),
        }),
        Arc::new(RecordingSwarmSink::new()),
        ledger,
    );
    let service = OperatorChatLaunchService::new(
        Arc::new(coordinator),
        ModelCatalog::empty(),
        Arc::new(CapturingRecorder::default()),
    );

    let err = service
        .launch(&cli_selection(existing_working_dir(), "hi", "operator-9"))
        .await
        .expect_err("launch without ModelLaneStore must fail closed");
    match err {
        handshake_core::swarm_orchestration::operator_chat::OperatorChatError::Swarm(
            SwarmError::LedgerFailed(_),
        ) => {}
        other => panic!("expected fail-closed LedgerFailed, got {other:?}"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "factory must not be reached when the launch fails closed"
    );
}

/// F4: the operator-chat CLI launch config is forced into `--output-format
/// stream-json` so a launched CLI lane's activities are TYPED, not `Other{raw}`.
/// This is the exact transform the live wiring
/// (`build_operator_chat_launch_service`) applies to the CLI template.
#[test]
fn operator_chat_launch_config_forces_stream_json() {
    use handshake_core::swarm_orchestration::operator_chat::force_json_stream_output;
    let raw = CliBridgeConfig {
        output_format: CliOutputFormat::RawText,
        args_template: vec!["-p".into(), "{prompt}".into()],
        ..loopback_cli_config()
    };
    let forced = force_json_stream_output(raw);
    assert_eq!(
        forced.output_format,
        CliOutputFormat::JsonStream,
        "the launch config forces JSON-stream output"
    );
    assert!(
        forced.args_template.iter().any(|a| a == "stream-json"),
        "the launch config carries the --output-format stream-json flag: {:?}",
        forced.args_template
    );
}

/// AC: the operator working_dir is the REAL CLI subprocess cwd (F10 plumbing).
/// Uses the real `LiveCliSpawner` to run `cmd /c cd`, which prints its cwd.
#[cfg(windows)]
// Multi-threaded runtime is REQUIRED, not cosmetic. `LiveCliSpawner::spawn` is a
// blocking call, and it will not return until the process ledger durably
// acknowledges the START row. On the default current-thread runtime the blocking
// spawn owns the only worker, so the spawned ledger writer task can never be
// polled, the ack never lands, and the spawner correctly terminates and reaps the
// child with PROCESS_LEDGER_DURABILITY_ACK_TIMEOUT. The sibling launch proofs use
// the same flavor for the same reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_cli_lane_runs_in_operator_selected_cwd() {
    use handshake_core::swarm_orchestration::production_factory::cli_bridge_config_with_working_dir;
    use std::collections::HashMap;

    // A unique operator-selected directory under the OS temp root.
    let unique = format!("operator-chat-cwd-{}", Uuid::new_v4().simple());
    let selected = std::env::temp_dir().join(&unique);
    std::fs::create_dir_all(&selected).expect("create operator-selected dir");
    let selected_str = selected.to_string_lossy().to_string();

    // A real driven embedded-Surreal ledger, not a manual batcher. This focused
    // cwd fixture supplies its explicit test scope at the store boundary because
    // CliInvocationContext does not yet carry the five production scope fields.
    //
    // `LiveCliSpawner` is the production spawner: it refuses to leave a child
    // running unless the ledger durably acknowledges the START row, and
    // terminates and reaps the child if that ack does not land
    // (PROCESS_LEDGER_DURABILITY_ACK_TIMEOUT). That is the HBR-QUIET-003
    // process-ownership guarantee, so it must not be dodged. A
    // `manual_for_tests` batcher is never driven, so the ack can never arrive
    // and the child is always killed before it can report its cwd.
    let process_ledger =
        ProcessLedgerSurrealHarness::open_with_scope(operator_chat_process_scope()).await;
    let ledger_store: Arc<dyn ProcessLedgerStore> = Arc::new(ExplicitTestScopeStore {
        inner: process_ledger.store(),
    });
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        ledger_store,
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let spawner = LiveCliSpawner::new(
        Arc::new(ledger.clone()),
        LiveCliSpawner::native_cli_registry(),
    );

    // A real, non-interpreter executable that reports its own cwd.
    //
    // This previously spawned `cmd /c cd`, which can never succeed: the product
    // denylists generic command interpreters as CLI entrypoints
    // (`reject_command_interpreter` in model_runtime/cloud/official_cli_bridge.rs
    // lists `cmd` / `cmd.exe` among others, matched on file name, so PATH
    // resolution does not get past it either). Making the old form pass would
    // have required deleting `cmd` from that denylist — removing a security
    // control to satisfy a fixture. The behaviour under test (an operator-selected
    // working directory really becomes the spawned child's cwd) is legitimate, so
    // it is proven here against `cwd-probe`, a genuine spawned process.
    let template = CliBridgeConfig {
        cli_kind: CliKind::Other,
        executable_path: env!("CARGO_BIN_EXE_cwd-probe").into(),
        args_template: Vec::new(),
        output_format: CliOutputFormat::RawText,
        env_vars: HashMap::new(),
        working_dir: None,
        timeout_seconds: 30,
    };

    // The plumbing: SpawnRequest.working_dir -> CliBridgeConfig.working_dir.
    let config = cli_bridge_config_with_working_dir(template.clone(), Some(&selected_str));
    assert_eq!(config.working_dir.as_deref(), Some(selected.as_path()));

    use handshake_core::model_runtime::cloud::CliSubprocessSpawner;

    // Pin the executable graph exactly as production does. `register_bridge`
    // pins the config when a CLI bridge is registered, and `LiveCliSpawner`
    // revalidates that same pinned identity immediately before every launch, so
    // an unpinned entrypoint is refused. This test hand-builds its config
    // instead of going through `register_bridge`, so it must pin explicitly —
    // that keeps the identity control in force rather than routing around it.
    spawner
        .pin_config(&config)
        .expect("cwd-probe executable graph pins for the operator-selected launch");

    let mut selected_invocation = CliInvocationContext::new("OPERATOR_CHAT_TEST", "model");
    selected_invocation.requested_trust_class = Some(handshake_core::sandbox::TrustClass::Trusted);
    selected_invocation.requested_isolation_tier =
        Some(handshake_core::sandbox::IsolationTier::Tier1Container);
    selected_invocation.requested_sandbox_capabilities = Some(std::collections::BTreeSet::from([
        handshake_core::sandbox::RequiredCapability::HighStdioThroughput,
    ]));
    selected_invocation.requested_net_policy =
        Some(handshake_core::sandbox::NetPolicy::HostInherited);
    selected_invocation.requested_execution_policy_ref =
        Some(handshake_core::sandbox::CLI_BRIDGE_REQUESTED_EXECUTION_POLICY_REF.to_string());
    selected_invocation.working_dir = Some(selected_str.clone());
    let receipt = spawner
        .spawn(&config, &selected_invocation, "model", "prompt")
        .expect("cwd-probe spawns");
    assert!(
        receipt
            .stdout
            .to_lowercase()
            .contains(&unique.to_lowercase()),
        "launched subprocess cwd must be the operator selection; stdout={:?}",
        receipt.stdout
    );

    // Negative: with NO working_dir applied, the child runs in the parent cwd,
    // which does NOT contain the unique operator dir — proving it is load-bearing.
    let mut default_invocation = selected_invocation;
    default_invocation.working_dir = None;
    let default_receipt = spawner
        .spawn(&template, &default_invocation, "model", "prompt")
        .expect("default cwd-probe spawns");
    assert!(
        !default_receipt
            .stdout
            .to_lowercase()
            .contains(&unique.to_lowercase()),
        "without working_dir the subprocess must NOT be in the operator selection"
    );

    // Drain and join the ledger writer so both spawns' START/STOP rows are
    // durably settled before the test ends. Leaving the writer task running
    // would leak it into the rest of the suite and hide unacknowledged rows.
    let ledger_outcome =
        drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(10)).await;
    assert!(
        matches!(ledger_outcome, LedgerDrainJoinOutcome::Flushed),
        "the production process-ledger writer must flush both spawns' START/STOP rows; got {ledger_outcome:?}"
    );
    assert_eq!(process_ledger.lifecycle_count().await, 2);
    assert_eq!(process_ledger.open_lifecycle_count().await, 0);
    process_ledger.close().await;

    let _ = std::fs::remove_dir_all(&selected);
}

/// A CLI model run over the unwrapped production store: the scope of its process row comes
/// from the spawner, and without one no child is started.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn official_cli_model_run_writes_the_spawner_scope_to_the_real_store() {
    let process_ledger = ProcessLedgerSurrealHarness::open().await;
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        process_ledger.store(),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let config = CliBridgeConfig {
        cli_kind: CliKind::Other,
        executable_path: env!("CARGO_BIN_EXE_cwd-probe").into(),
        args_template: Vec::new(),
        output_format: CliOutputFormat::RawText,
        env_vars: std::collections::HashMap::new(),
        working_dir: None,
        timeout_seconds: 30,
    };
    let mut invocation = CliInvocationContext::new("OPERATOR_CHAT_TEST", "model");
    invocation.requested_trust_class = Some(handshake_core::sandbox::TrustClass::Trusted);
    invocation.requested_isolation_tier =
        Some(handshake_core::sandbox::IsolationTier::Tier1Container);
    invocation.requested_sandbox_capabilities = Some(BTreeSet::from([
        handshake_core::sandbox::RequiredCapability::HighStdioThroughput,
    ]));
    invocation.requested_net_policy = Some(handshake_core::sandbox::NetPolicy::HostInherited);
    invocation.requested_execution_policy_ref =
        Some(handshake_core::sandbox::CLI_BRIDGE_REQUESTED_EXECUTION_POLICY_REF.to_string());

    let unscoped = LiveCliSpawner::new(
        Arc::new(ledger.clone()),
        LiveCliSpawner::native_cli_registry(),
    );
    unscoped.pin_config(&config).expect("pin cwd-probe");
    let refused = unscoped
        .spawn(&config, &invocation, "model", "prompt")
        .expect_err("a spawner without a scope must not start the child");
    assert!(
        matches!(&refused, OfficialCliBridgeError::LedgerPreflight { reason }
            if reason.contains("all five non-empty ResourceScope fields")),
        "got {refused:?}"
    );

    let registry = LiveCliSpawner::native_cli_registry();
    let killer = Arc::new(ProductionSandboxKill::with_registry(
        process_ledger.storage(),
        Arc::clone(&registry),
    ));
    let scoped = LiveCliSpawner::new(Arc::new(ledger.clone()), registry).with_reclaim(
        Arc::new(ScopedReclaim::new(
            process_ledger.store(),
            killer,
            Arc::new(ledger.clone()),
        )),
        process_ledger.resource_scope().clone(),
    );
    scoped.pin_config(&config).expect("pin cwd-probe");
    let receipt = scoped
        .spawn(&config, &invocation, "model", "prompt")
        .expect("the model run starts and ends");
    assert_eq!(receipt.exit_code, Some(0));
    drop(scoped);
    drop(unscoped);

    let outcome =
        drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(10)).await;
    assert!(
        matches!(outcome, LedgerDrainJoinOutcome::Flushed),
        "got {outcome:?}"
    );
    // The harness reads by its exact scope, so a row with any other scope is not counted.
    let rows = process_ledger.lifecycles().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].os_pid, receipt.pid.map(i64::from));
    assert_eq!(
        rows[0].stop_reason.as_deref(),
        Some("official_cli_bridge_exit")
    );
    process_ledger.close().await;
}

struct LoopbackCliSpawner {
    chunks: Vec<Vec<u8>>,
}

impl LoopbackCliSpawner {
    fn from_lines(lines: &[String]) -> Self {
        Self {
            chunks: lines
                .iter()
                .map(|l| format!("{l}\n").into_bytes())
                .collect(),
        }
    }
}

impl CliSubprocessSpawner for LoopbackCliSpawner {
    fn spawn(
        &self,
        _config: &CliBridgeConfig,
        _invocation: &CliInvocationContext,
        _model_name: &str,
        _prompt: &str,
    ) -> Result<CliInvocationReceipt, OfficialCliBridgeError> {
        let stdout = self
            .chunks
            .iter()
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect::<String>();
        Ok(CliInvocationReceipt {
            model_id: ModelId::new_v7(),
            stdout,
            pid: Some(4242),
            exit_code: Some(0),
            cancelled: false,
        })
    }

    fn spawn_streaming(
        &self,
        _config: &CliBridgeConfig,
        _invocation: &CliInvocationContext,
        _model_name: &str,
        _prompt: &str,
        chunk_sender: &tokio::sync::mpsc::Sender<Vec<u8>>,
    ) -> Result<CliInvocationReceipt, OfficialCliBridgeError> {
        let mut full = Vec::new();
        for chunk in &self.chunks {
            chunk_sender.try_send(chunk.clone()).map_err(|failure| {
                OfficialCliBridgeError::SpawnFailed {
                    reason: failure.to_string(),
                    exit_code: None,
                }
            })?;
            full.extend_from_slice(chunk);
        }
        Ok(CliInvocationReceipt {
            model_id: ModelId::new_v7(),
            stdout: String::from_utf8_lossy(&full).into_owned(),
            pid: Some(4242),
            exit_code: Some(0),
            cancelled: false,
        })
    }
}

fn codex_cli_selection(working_dir: &str, prompt: &str, owner: &str) -> OperatorChatSelection {
    OperatorChatSelection {
        model_id: "gpt-5-codex".into(),
        cli_provider: Some("codex".into()),
        ..cli_selection(working_dir, prompt, owner)
    }
}

fn codex_stream_lines() -> Vec<String> {
    vec![
        json!({"type":"thread.started","thread_id":"t1"}).to_string(),
        json!({"type":"item.updated","item":{"id":"r1","type":"reasoning","text":"let me"}})
            .to_string(),
        json!({"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"let me think about the repo layout"}}).to_string(),
        json!({"type":"item.updated","item":{"id":"c1","type":"command_execution","command":"ls -la","status":"running"}}).to_string(),
        json!({"type":"item.completed","item":{"id":"c1","type":"command_execution","command":"ls -la","status":"completed"}}).to_string(),
        json!({"type":"item.updated","item":{"id":"m1","type":"agent_message","text":"the ans"}})
            .to_string(),
        json!({"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"the answer is 42"}}).to_string(),
        json!({"type":"turn.completed","usage":{"input_tokens":10}}).to_string(),
    ]
}

// The composed production schema, a provisioned Owner session and a created
// Workspace supply the complete server-owned scope that ModelLane writes and
// cloud/official-CLI dispatch require; the shared `bootstrap_schema` alone never
// installs `model_lane_authority` (storage/surreal.rs bootstrap_production_schemas).
// Same feature gate as the other composed-schema proof in this file; the binary
// already needs surreal-test-support through process_ledger_surreal_support.
#[cfg(all(feature = "runtime-full", feature = "surreal-test-support"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_chat_launch_drives_runtime_and_captures_one_message_per_completed_block() {
    use handshake_core::capabilities::CapabilityRegistry;
    use handshake_core::storage::surreal::resource_authority::{
        AuthorizationRequest, ResourceAction, ResourceKind,
    };
    use handshake_core::storage::surreal::{SurrealDatabase, SurrealProcessLedgerStore};
    use handshake_core::storage::tests::embedded_test_backend;
    use handshake_core::swarm_orchestration::resource_scope::{
        AccessSpaceRef, ActorPrincipalId, AuthenticatedSessionRef, OwnerAccountId,
        ResourceScope, WorkspaceScopeRef,
    };
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneTestOperation;
    use sha2::{Digest, Sha256};

    let recorder = Arc::new(CapturingRecorder::default());
    let backend = embedded_test_backend()
        .await
        .expect("open the composed SurrealDB schema");
    let storage = backend.storage.clone();
    let account = account_session_support::AccountFixture::install(&storage).await;
    let database = SurrealDatabase::new(storage.clone());
    let state = Arc::new(user_manual_support::app_state_for(&database).await);
    let workspace_id = account.create_workspace(&state).await;
    let scope = ResourceScope::new(
        OwnerAccountId::from_uuid(Uuid::parse_str(&account.account_id).expect("owner UUID")),
        ActorPrincipalId::from_uuid(Uuid::parse_str(&account.principal_id).expect("actor UUID")),
    )
    .with_session(AuthenticatedSessionRef::from_uuid(
        Uuid::parse_str(&account.session_id).expect("session UUID"),
    ))
    .with_access_space(AccessSpaceRef::from_uuid(
        Uuid::parse_str(&account.access_space_id).expect("access space UUID"),
    ))
    .with_workspace(WorkspaceScopeRef::new(workspace_id.clone()).expect("created workspace"));
    let exact = ExactResourceScopeAttribution::try_from_resource_scope(&scope)
        .expect("capture proof supplies all five scope dimensions");
    let lifecycle = storage.resource_access_lifecycle();
    lifecycle
        .register_active(exact.clone())
        .expect("activate capture scope");
    let store = ModelLaneStore::new_scoped_with_lifecycle(storage.clone(), scope, lifecycle);
    let capabilities = Arc::new(CapabilityRegistry::new());
    let create = AuthenticatedModelLaneTestOperation::authorize(
        storage.clone(),
        AuthorizationRequest {
            session_token: account.session_token.clone(),
            channel_binding_hash: Some(hex::encode(Sha256::digest(
                account.binding_token().as_bytes(),
            ))),
            capability_id: "fs.write".to_owned(),
            resource_kind: ResourceKind::Workspace,
            external_resource_id: workspace_id.clone(),
            action: ResourceAction::Create,
        },
        exact.clone(),
    )
    .await
    .expect("authorize canonical Workspace Create");
    let process_scope = ReclaimResourceScope::from_exact(&exact).expect("exact process scope");
    let process_store = Arc::new(
        SurrealProcessLedgerStore::open(storage.clone())
            .await
            .expect("open ProcessLedger on the composed store"),
    );
    eprintln!("MT017_OPERATOR_CHAT_STAGE=ledger_migration:complete");
    let (ledger, ledger_writer) = LedgerBatcher::spawn(
        process_store.clone(),
        Arc::new(NoopOverflowSink),
        LedgerBatcherConfig::default(),
    );
    let spawner: Arc<dyn CliSubprocessSpawner> =
        Arc::new(LoopbackCliSpawner::from_lines(&codex_stream_lines()));
    let observability = Some(Arc::new(CloudLaneObservability {
        flight_recorder: recorder.clone(),
        consent: None,
    }));
    let cloud = CloudLaneFactoryConfig::unconfigured().with_official_cli_provider_replay_captured(
        "codex",
        spawner,
        AllowlistedCliBridgeConfig::new(
            loopback_cli_config(),
            CliModelAllowlist::new(vec!["gpt-5-codex".to_string()])
                .expect("operator-chat loopback allowlist"),
        ),
        observability,
    );
    let coordinator = Arc::new(SwarmCoordinator::new_with_model_lane_store(
        SwarmConfig::new(RunBudget::defaulted(8)),
        // Coordinator-bound like build_production_swarm_coordinator: cloud and
        // official-CLI dispatch require the same exact server-owned scope.
        Arc::new(
            ProductionModelSessionFactory::new(ledger.clone(), cloud, None)
                .with_durable_worktree_vm_store(&store),
        ),
        Arc::new(RecordingSwarmSink::new()),
        ledger.clone(),
        store.clone(),
    ));
    let service =
        OperatorChatLaunchService::new(coordinator, None::<Arc<ModelCatalog>>, recorder.clone());

    // launch() spawns through spawn_session AND drives the launched runtime,
    // capturing its real stdout in ONE call. ModelLane lane/message creation
    // requires the original authenticated Workspace Create operation.
    eprintln!("MT017_OPERATOR_CHAT_STAGE=launch:start");
    let launched = create
        .run_with_configured_registry(capabilities.clone(), async {
            Ok(service
                .launch(&codex_cli_selection(
                    existing_working_dir(),
                    "audit the repo",
                    "operator-1",
                ))
                .await)
        })
        .await
        .expect("authenticate Workspace Create")
        .expect("operator-chat CLI lane launches + captures through spawn_session");
    eprintln!("MT017_OPERATOR_CHAT_STAGE=launch:complete");

    // F1/F2: launch() itself persisted one message per completed block (F5).
    assert_eq!(
        launched.captured_message_count, 3,
        "launch() captured one ModelLaneMessage per completed activity block"
    );

    // Persisted under the run and replayable.
    let replay = store
        .replay_run(&launched.run_id)
        .await
        .expect("launched run is replayable");
    eprintln!("MT017_OPERATOR_CHAT_STAGE=replay:complete");
    assert_eq!(
        replay.lanes.len(),
        2,
        "the launched run persists the CLI lane plus the HUMAN_OPERATOR prompt lane"
    );
    assert!(
        replay
            .lanes
            .iter()
            .any(|lane| lane.kind == ModelLaneKind::HumanOperator),
        "the launched run carries a HUMAN_OPERATOR lane"
    );
    let stream_id = replay.run.event_ledger_stream_id.clone();
    let messages = replay.messages;
    assert_eq!(
        messages.len(),
        4,
        "one durable operator prompt plus one ModelLaneMessage per completed activity block"
    );
    let operator_messages = messages
        .iter()
        .filter(|msg| msg.diagnostic_payload["turn_role"] == json!("operator"))
        .collect::<Vec<_>>();
    assert_eq!(
        operator_messages.len(),
        1,
        "launch() persists the operator prompt as a HUMAN_OPERATOR message"
    );

    // F1 message-kind mapping + activity_kind discriminator (order preserved).
    let model_messages = messages
        .iter()
        .filter(|msg| msg.diagnostic_payload["turn_role"] != json!("operator"))
        .collect::<Vec<_>>();
    assert_eq!(
        model_messages.len(),
        3,
        "one ModelLaneMessage per completed activity block, not per delta line"
    );
    assert_eq!(model_messages[0].kind, ModelLaneMessageKind::Status);
    assert_eq!(
        model_messages[0].diagnostic_payload["activity_kind"],
        json!("thinking"),
        "exposed thought is a labelled Status, never an unlabelled one"
    );
    assert_eq!(model_messages[1].kind, ModelLaneMessageKind::ToolRequest);
    assert_eq!(
        model_messages[1].diagnostic_payload["activity_kind"],
        json!("tool_call")
    );
    assert!(
        !model_messages[1].tool_gate_decision_refs.is_empty(),
        "tool messages carry a tool-gate decision ref"
    );
    assert_eq!(model_messages[2].kind, ModelLaneMessageKind::Status);
    assert_eq!(
        model_messages[2].diagnostic_payload["activity_kind"],
        json!("text")
    );

    // Flight Recorder evidence: one FR-EVT-AGENT-* for the operator prompt plus
    // one per captured model activity, so Flight Recorder and EventLedger can
    // prove the full conversation timeline.
    let events = recorder.events.lock().expect("events lock").clone();
    let agent_events = events
        .iter()
        .filter(|event| {
            event
                .payload
                .get("event_id")
                .and_then(|value| value.as_str())
                .is_some_and(|event_id| event_id.starts_with("FR-EVT-AGENT-"))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        agent_events.len(),
        4,
        "capture/replay is the sole FR lifecycle producer: one operator prompt plus three model activities"
    );
    assert!(
        agent_events.iter().all(|event| {
            event.payload.get("adapter").and_then(|value| value.as_str())
                == Some(OPERATOR_CHAT_CLI_ADAPTER)
        }),
        "every FR-EVT-AGENT event must come from the operator-chat capture adapter; runtime-level duplicates are scoped out: {agent_events:?}"
    );
    let unique_agent_lifecycle_keys = agent_events
        .iter()
        .map(|event| {
            format!(
                "{}:{}:{}",
                event.payload["request_id"],
                event.payload["ordered_index"],
                event.payload["adapter"]
            )
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        unique_agent_lifecycle_keys.len(),
        4,
        "each captured lifecycle event has a unique request/index/adapter key"
    );
    let infer_events = events
        .iter()
        .filter(|event| {
            event
                .payload
                .get("event_id")
                .and_then(|value| value.as_str())
                .is_some_and(|event_id| event_id.starts_with("FR-EVT-LLM-INFER-"))
        })
        .count();
    assert_eq!(
        infer_events, 2,
        "the shared runtime recorder remains live for infer START/END while only agent activity is suppressed"
    );

    let inspector = storage.test_inspector();
    let ledger_table = inspector
        .table_selector("kernel_event_ledger")
        .await
        .expect("select canonical EventLedger");
    let ledger_fields = ["session_run_id", "aggregate_type"]
        .map(|name| ledger_table.field(name).expect("EventLedger field"));
    let ledger_rows = inspector
        .project(
            &ledger_table,
            &ledger_fields,
            RowFilter::FieldEquals {
                field: ledger_table.field("session_run_id").expect("stream field"),
                value: ScalarValue::from(stream_id.as_str()),
            },
        )
        .await
        .expect("read message EventLedger authority");
    assert_eq!(
        ledger_rows
            .iter()
            .filter(|row| row.values["aggregate_type"] == json!("message"))
            .count(),
        4,
        "operator prompt + each captured message appends EventLedger authority"
    );
    let authority_table = inspector
        .table_selector("model_lane_authority")
        .await
        .expect("select canonical ModelLane authority");
    let authority_fields = ["record_kind", "record_json"]
        .map(|name| authority_table.field(name).expect("ModelLane field"));
    let authority_rows = inspector
        .project(
            &authority_table,
            &authority_fields,
            RowFilter::FieldEquals {
                field: authority_table.field("run_id").expect("run field"),
                value: ScalarValue::from(launched.run_id.as_str()),
            },
        )
        .await
        .expect("read canonical run artifacts");
    let artifact_records = authority_rows
        .iter()
        .filter(|row| row.values["record_kind"] == json!("context_artifact"))
        .map(|row| {
            serde_json::from_str::<Value>(
                row.values["record_json"].as_str().expect("artifact JSON"),
            )
            .expect("decode artifact binding")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        artifact_records.len(),
        4,
        "every operator/model message gets an ArtifactStore payload binding"
    );
    for msg in &messages {
        let matches = artifact_records
            .iter()
            .filter(|artifact| {
                artifact["diagnostic_payload"]["message_id"] == json!(msg.message_id)
                    && (artifact["artifact_ref"] == json!(msg.payload_ref)
                        || artifact["artifact_payload_ref"] == json!(msg.payload_ref))
                    && artifact["artifact_sha256"] == json!(msg.payload_sha256)
                    && artifact["content_hash"] == json!(msg.payload_sha256)
            })
            .count();
        assert_eq!(matches, 1,
            "message {} payload_ref {} / sha {} must have exactly one matching ArtifactStore binding; artifacts={artifact_records:?}",
            msg.message_id, msg.payload_ref, msg.payload_sha256);
    }
    let posture = store
        .diagnostic_tier_posture(&launched.run_id, "HBR-INT-009")
        .await
        .expect("read HBR-INT-009 tier posture");
    for (tier, state) in [
        (
            ModelLaneDiagnosticTier::FlightRecorder,
            ModelLaneDiagnosticTierState::Wired,
        ),
        (
            ModelLaneDiagnosticTier::InternalDiagnostics,
            ModelLaneDiagnosticTierState::DeferredWithReason,
        ),
        (
            ModelLaneDiagnosticTier::Palmistry,
            ModelLaneDiagnosticTierState::DeferredWithReason,
        ),
    ] {
        assert_eq!(
            posture
                .tiers
                .iter()
                .filter(|record| record.tier == tier && record.state == state)
                .count(),
            1,
            "HBR-INT-009 tier row {tier:?}/{state:?} is recorded"
        );
    }

    let ledger_outcome =
        drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(10)).await;
    assert!(
        matches!(ledger_outcome, LedgerDrainJoinOutcome::Flushed),
        "the production process-ledger writer must flush START/STOP before assertions"
    );
    eprintln!("MT017_OPERATOR_CHAT_STAGE=ledger_drain:complete");

    let model_lane = replay
        .lanes
        .iter()
        .find(|lane| lane.kind == ModelLaneKind::CliModel)
        .expect("CLI lane is durable");
    assert_eq!(model_lane.runtime_binding, RuntimeBinding::CliBridge);
    assert_eq!(model_lane.launch_authority, LaunchAuthority::CliBridge);
    assert_eq!(model_lane.provider_kind, ModelLaneProviderKind::OfficialCli);
    assert!(
        model_lane.no_os_process_reason_ref.is_none(),
        "process-backed operator-chat lanes must not carry no-OS reasons"
    );
    assert!(
        messages.iter().any(
            |msg| msg.diagnostic_payload["turn_role"] == json!("operator")
                && msg.from_lane_id != model_lane.lane_id
        ),
        "operator prompt is stored on a distinct HUMAN_OPERATOR lane"
    );
    assert_eq!(
        messages
            .iter()
            .filter(|msg| msg.from_lane_id == model_lane.lane_id)
            .count(),
        3,
        "captured output is attributed to the selected model lane"
    );
    let process_uuid = model_lane
        .process_ownership_ref
        .as_deref()
        .and_then(|reference| reference.strip_prefix("process-ledger://"))
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("CLI lane carries a process-ledger UUID");
    let process_row = process_store
        .inspect_ownership_by_process_uuid(&process_scope, process_uuid)
        .await
        .expect("inspect exact-scope ProcessLedger authority")
        .expect("lane process reference resolves under exact ProcessLedger scope");
    assert_eq!(process_row.engine_kind.as_str(), "official_cli_bridge");
    assert!(process_row.stopped_at.is_some());
    assert!(process_row.os_pid.is_some());
    assert_eq!(process_row.stop_reason.as_deref(), Some("completed"));
    drop(inspector);
    drop(service);
    drop(store);
    drop(process_store);
    drop(ledger);
    drop(create);
    drop(state);
    drop(database);
    drop(storage);
    drop(account);
    backend
        .close_and_remove()
        .await
        .expect("retire the isolated composed store");
    eprintln!("MT017_OPERATOR_CHAT_STAGE=proof:complete");
}

/// `POST /operator-chat/validator-designation` over the mounted router, against a session that is
/// still generating, and the refusals of `POST /operator-chat/routing/authority`.
#[cfg(all(feature = "runtime-full", feature = "test-utils", feature = "surreal-test-support"))]
mod validator_designation_route {
    use super::*;
    use std::sync::atomic::AtomicBool;

    use axum::http::StatusCode;
    use handshake_core::model_runtime::cloud::CliCancellationContext;
    use handshake_core::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use handshake_core::storage::surreal::{
        SurrealDatabase, SurrealProcessLedgerStore, SurrealStorage,
    };
    use handshake_core::storage::tests::embedded_test_backend;
    use handshake_core::test_harness::crdt_workspace::AuthenticatedModelLaneFixture;
    use sha2::{Digest, Sha256};

    /// Stands in for the CLI process: it reports its start and answers only after `release`.
    struct HeldCliSpawner {
        started: tokio::sync::watch::Sender<Option<CliInvocationContext>>,
        release: Arc<AtomicBool>,
        answer: LoopbackCliSpawner,
    }

    impl CliSubprocessSpawner for HeldCliSpawner {
        fn spawn(
            &self,
            config: &CliBridgeConfig,
            invocation: &CliInvocationContext,
            model_name: &str,
            prompt: &str,
        ) -> Result<CliInvocationReceipt, OfficialCliBridgeError> {
            self.answer.spawn(config, invocation, model_name, prompt)
        }

        fn spawn_streaming_cancellable(
            &self,
            config: &CliBridgeConfig,
            invocation: &CliInvocationContext,
            model_name: &str,
            prompt: &str,
            chunk_sender: &tokio::sync::mpsc::Sender<Vec<u8>>,
            cancellation: &CliCancellationContext,
        ) -> Result<CliInvocationReceipt, OfficialCliBridgeError> {
            self.started.send_replace(Some(invocation.clone()));
            while !self.release.load(Ordering::SeqCst) {
                if cancellation.is_cancelled() {
                    return Ok(CliInvocationReceipt {
                        model_id: ModelId::new_v7(),
                        stdout: String::new(),
                        pid: Some(4242),
                        exit_code: None,
                        cancelled: true,
                    });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            self.answer
                .spawn_streaming(config, invocation, model_name, prompt, chunk_sender)
        }
    }

    /// Ends the held process when the test fails before it does so itself.
    struct ReleaseOnDrop(Arc<AtomicBool>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// The routes as the product mounts them for the login of `fixture`.
    fn mounted(
        app: &handshake_core::AppState,
        fixture: &AuthenticatedModelLaneFixture,
        service: Arc<OperatorChatLaunchService>,
    ) -> axum::Router {
        handshake_core::api::operator_chat::scoped_routes(
            handshake_core::api::operator_chat::OperatorChatState::production()
                .with_account_bootstrap(handshake_core::AccountBootstrapState::from(app))
                .with_launch_service(service),
        )
        .layer(axum::Extension(
            handshake_core::api::account_scope::ProductLocalResourceScope::from_exact(
                fixture.identity.exact.clone(),
            )
            .expect("mount the scope of this login"),
        ))
        .layer(axum::Extension(fixture.lifecycle.clone()))
    }

    /// A service on the store of `fixture` that runs no session.
    fn idle_service(
        fixture: &AuthenticatedModelLaneFixture,
        ledger: &LedgerBatcher,
    ) -> Arc<OperatorChatLaunchService> {
        Arc::new(OperatorChatLaunchService::new(
            Arc::new(SwarmCoordinator::new_with_model_lane_store(
                SwarmConfig::new(RunBudget::defaulted(1)),
                Arc::new(CountingFactory {
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
                Arc::new(RecordingSwarmSink::new()),
                ledger.clone(),
                fixture.store(),
            )),
            None::<Arc<ModelCatalog>>,
            Arc::new(CapturingRecorder::default()),
        ))
    }

    async fn designate(
        router: &axum::Router,
        caller: &AuthenticatedModelLaneFixture,
        session_token: &str,
        channel: &str,
        body: &Value,
    ) -> (StatusCode, String) {
        let path = "/operator-chat/validator-designation";
        ask(router, caller, session_token, channel, "POST", path, body).await
    }

    /// What `path` answers to the login of `fixture`.
    async fn read(
        router: &axum::Router,
        fixture: &AuthenticatedModelLaneFixture,
        channel: &str,
        path: &str,
    ) -> Value {
        let token = fixture.identity.session_token.as_str();
        let answer = ask(router, fixture, token, channel, "GET", path, &Value::Null).await;
        let (status, answer) = json_answer(answer);
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        answer
    }

    async fn ask(
        router: &axum::Router,
        caller: &AuthenticatedModelLaneFixture,
        session_token: &str,
        channel: &str,
        method: &str,
        path: &str,
        body: &Value,
    ) -> (StatusCode, String) {
        use tower::ServiceExt;

        let request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(account_session_support::SESSION_TOKEN_HEADER, session_token)
            .header(
                account_session_support::CHANNEL_BINDING_TOKEN_HEADER,
                channel,
            )
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .expect("route request");
        let response = caller
            .with_configured_registry(Box::pin(router.clone().oneshot(request)))
            .await
            .expect("route response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .expect("route body");
        (
            status,
            String::from_utf8(bytes.to_vec()).expect("UTF-8 route body"),
        )
    }

    fn json_answer(answer: (StatusCode, String)) -> (StatusCode, Value) {
        let (status, body) = answer;
        let body = serde_json::from_str(&body)
            .unwrap_or_else(|error| panic!("{status} {body:?} is not JSON: {error}"));
        (status, body)
    }

    async fn rows_of_kind(
        storage: &SurrealStorage,
        table: &str,
        field: &str,
        kind: &str,
        fields: &[&str],
    ) -> Vec<std::collections::BTreeMap<String, Value>> {
        let inspector = storage.test_inspector();
        let table = inspector.table_selector(table).await.expect("select table");
        let fields = fields
            .iter()
            .map(|name| table.field(name).expect("select field"))
            .collect::<Vec<_>>();
        inspector
            .project(
                &table,
                &fields,
                RowFilter::FieldEquals {
                    field: table.field(field).expect("select kind field"),
                    value: ScalarValue::from(kind),
                },
            )
            .await
            .expect("read rows")
            .into_iter()
            .map(|row| row.values)
            .collect()
    }

    /// Everything a designation stores: the two authority rows, their EventLedger events, and the
    /// principal, the login and the grants of the runner.
    async fn stored(storage: &SurrealStorage) -> std::collections::BTreeMap<String, u64> {
        let mut counts = std::collections::BTreeMap::new();
        for kind in ["validator_designation", "producer_association"] {
            for (table, field) in [
                ("model_lane_authority", "record_kind"),
                ("kernel_event_ledger", "aggregate_type"),
            ] {
                let rows = rows_of_kind(storage, table, field, kind, &[field]).await;
                counts.insert(format!("{table}/{kind}"), rows.len() as u64);
            }
        }
        let inspector = storage.test_inspector();
        for name in ["principals", "authenticated_sessions", "resource_grants"] {
            let table = inspector.table_selector(name).await.expect("select table");
            let count = inspector
                .row_count(&table, RowFilter::All)
                .await
                .expect("count rows");
            counts.insert(name.to_owned(), count);
        }
        counts
    }

    #[test]
    fn mt172_validator_designation_route_refuses_other_callers_and_stores_one_designation() {
        large_stack_support::run_on_large_stack(
            "mt172-validator-designation-route",
            large_stack_support::Flavor::MultiThread { worker_threads: 2 },
            designation_route_body,
        );
    }

    async fn designation_route_body() {
        let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
            .lock()
            .await;
        let binding = account_session_support::NativeBindingEnv::install();
        let channel = binding.token().to_owned();
        let backend = embedded_test_backend()
            .await
            .expect("open the composed SurrealDB schema");
        let storage = backend.storage.clone();
        let owner = AuthenticatedModelLaneFixture::create_with_channel_binding(
            &storage,
            "validator-designation-route",
            &[],
            Some(&hex::encode(Sha256::digest(channel.as_bytes()))),
        )
        .await
        .expect("an Owner with a workspace");
        let workspace = owner.identity.workspace_id.clone();
        let database = SurrealDatabase::new(storage.clone());
        let app = user_manual_support::app_state_for(&database).await;

        let process_store = Arc::new(
            SurrealProcessLedgerStore::open(storage.clone())
                .await
                .expect("open ProcessLedger on the composed store"),
        );
        let (ledger, ledger_writer) = LedgerBatcher::spawn(
            process_store.clone(),
            Arc::new(NoopOverflowSink),
            LedgerBatcherConfig::default(),
        );
        let recorder = Arc::new(CapturingRecorder::default());
        let (started, mut process_started) = tokio::sync::watch::channel(None);
        let release = Arc::new(AtomicBool::new(false));
        let _release_on_drop = ReleaseOnDrop(release.clone());
        let cloud = CloudLaneFactoryConfig::unconfigured()
            .with_official_cli_provider_replay_captured(
                "codex",
                Arc::new(HeldCliSpawner {
                    started,
                    release: release.clone(),
                    answer: LoopbackCliSpawner::from_lines(&codex_stream_lines()),
                }),
                AllowlistedCliBridgeConfig::new(
                    loopback_cli_config(),
                    CliModelAllowlist::new(vec!["gpt-5-codex".to_string()])
                        .expect("loopback allowlist"),
                ),
                Some(Arc::new(CloudLaneObservability {
                    flight_recorder: recorder.clone(),
                    consent: None,
                })),
            );
        let store = owner.store();
        let service = Arc::new(OperatorChatLaunchService::new(
            Arc::new(SwarmCoordinator::new_with_model_lane_store(
                // The held process stays silent for longer than the usual idle limit.
                SwarmConfig::new(RunBudget::defaulted(8))
                    .with_provider_deadlines(Duration::from_secs(600), Duration::from_secs(600))
                    .with_lease_ttl(Duration::from_secs(600)),
                Arc::new(
                    ProductionModelSessionFactory::new(ledger.clone(), cloud, None)
                        .with_durable_worktree_vm_store(&store),
                ),
                Arc::new(RecordingSwarmSink::new()),
                ledger.clone(),
                store.clone(),
            )),
            None::<Arc<ModelCatalog>>,
            recorder,
        ));

        // The launch goes on in the background until the held process is released.
        let create = owner
            .workspace_create()
            .await
            .expect("authorize Workspace Create");
        let selection = codex_cli_selection(existing_working_dir(), "audit the repo", "operator-1");
        let mut launch = Box::pin(create.run_with_configured_registry(
            owner.capabilities.clone(),
            async { Ok(service.launch_scoped(&selection, &owner.identity.exact).await) },
        ));
        let invocation = tokio::select! {
            ended = &mut launch => panic!("the launch ended before its process started: {ended:?}"),
            started = tokio::time::timeout(
                Duration::from_secs(120),
                process_started.wait_for(Option::is_some),
            ) => started
                .expect("the process starts in time")
                .expect("the spawner is alive")
                .clone()
                .expect("the invocation"),
        };

        // Everything the Owner cannot choose comes from answers of the product.
        let models = "/operator-chat/models";
        let owner_router = mounted(&app, &owner, service.clone());
        let account_router = handshake_core::api::authority::routes(app.clone()).merge(
            handshake_core::api::workspaces::bootstrap_routes(
                handshake_core::AccountBootstrapState::from(&app),
            ),
        );
        let login = read(&account_router, &owner, &channel, "/authority/session").await;
        let workspaces = read(&account_router, &owner, &channel, "/workspaces").await;
        assert_eq!(workspaces.as_array().map(Vec::len), Some(1), "{workspaces}");
        let scope = json!({
            "owner_account_id": login["account_id"],
            "actor_principal_id": login["principal_id"],
            "authenticated_session_id": login["session_id"],
            "access_space_id": login["access_space_id"],
            "workspace_id": workspaces[0]["id"],
        });
        assert_eq!(scope, json!(owner.identity.exact));
        let running =
            read(&owner_router, &owner, &channel, models).await["running_sessions"].clone();
        assert_eq!(running.as_array().map(Vec::len), Some(1), "{running}");
        assert_eq!(
            read(&owner_router, &owner, &channel, models).await["running_sessions"],
            running,
            "the Owner can read it again"
        );
        assert_eq!(
            running[0]["runner"],
            json!({
                "instance_ref": invocation.session_id,
                "spawn_generation": invocation.checkout_lease_owner_generation,
            }),
            "the runtime itself names the same start"
        );
        assert_eq!(running[0]["launch_plan_hash_checked"], json!(false));
        let mut run = running[0]["run"].clone();

        let operation_id = Uuid::now_v7().to_string();
        let sha = |value: &str| hex::encode(Sha256::digest(value.as_bytes()));
        // This session has no launch plan; the answer above says that the value is not checked.
        run["launch_plan_hash"] = json!(sha("launch plan"));
        let body = json!({
            "operation_id": operation_id,
            "action": {
                "action_id": operation_id,
                "request_id": operation_id,
                "idempotency_key": operation_id,
            },
            "scope": scope,
            "run": run,
            "subject": {
                "artifact_ref": "artifact-store://validator-designation-route/subject",
                "manifest_ref": "artifact-store://validator-designation-route/manifest",
                "version": "1",
                "sha256": sha("subject"),
            },
            "expected": {
                "aggregate_id": "validator-designation-route",
                "aggregate_version": 1,
                "base_ref": null,
                "base_vector_ref": null,
                "schema_id": "validator-designation-route@1",
            },
            "retention": {
                "policy_ref": "retention://validator-designation-route",
                "authority_class": "Owner",
                "replay_policy_ref": "replay://validator-designation-route",
                "artifact_retention_ttl_days": null,
            },
            "runner": running[0]["runner"],
            "requested_task_snapshot": {
                "format_version": 1,
                "task_id": "validator-designation-route",
                "claimed_revision": 1,
                "operations": [
                    {
                        "tool": "delegate_workspace_read",
                        "resource_kind": ResourceKind::Workspace,
                        "external_resource_id": workspace,
                        "action": ResourceAction::Read,
                        "capability_id": "fs.read",
                    },
                    {
                        "tool": "delegate_workspace_create",
                        "resource_kind": ResourceKind::Workspace,
                        "external_resource_id": workspace,
                        "action": ResourceAction::Create,
                        "capability_id": "fs.write",
                    },
                ],
            },
        });
        let body_of = |login: &AuthenticatedModelLaneFixture| {
            let mut body = body.clone();
            body["scope"] = json!(login.identity.exact);
            body
        };

        // Another login of the Owner, a person who may only read, and an agent with every right.
        let second_login = owner
            .another_login()
            .await
            .expect("the Owner signs in once more");
        let reader = owner.colleague("reader").await.expect("a second person");
        owner
            .grant_to(
                &reader,
                ResourceKind::Workspace,
                &workspace,
                &[ResourceAction::Read],
            )
            .await
            .expect("let the second person read");
        let agent = owner.agent("runner").await.expect("a spawned agent");
        owner
            .grant_to(
                &agent,
                ResourceKind::Workspace,
                &workspace,
                &[ResourceAction::Create, ResourceAction::Read],
            )
            .await
            .expect("let the agent read and create");

        let second_router = mounted(&app, &second_login, idle_service(&second_login, &ledger));
        let reader_router = mounted(&app, &reader, idle_service(&reader, &ledger));
        let agent_router = mounted(&app, &agent, idle_service(&agent, &ledger));

        // An empty request reaches the check of the body only with the rights on the mounted
        // workspace: the second login and the agent have them, so their refusals below have
        // another reason.
        for (name, router, login) in [
            ("second login", &second_router, &second_login),
            ("agent", &agent_router, &agent),
        ] {
            let (status, _) = designate(
                router,
                login,
                &login.identity.session_token,
                &channel,
                &json!({}),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        }

        let refused = (
            StatusCode::FORBIDDEN,
            json!({"error": "HSK-403-PROTECTED-RESOURCE"}),
        );
        // Only the login that started the session sees it.
        for (name, router, login) in [
            ("second login", &second_router, &second_login),
            ("reader", &reader_router, &reader),
        ] {
            let token = login.identity.session_token.as_str();
            let nothing = Value::Null;
            let answer = ask(&owner_router, login, token, &channel, "GET", models, &nothing).await;
            assert_eq!(json_answer(answer), refused, "{name}");
            let own = read(router, login, &channel, models).await;
            assert_eq!(own["running_sessions"], json!([]), "{name}");
        }

        let before = stored(&storage).await;
        let unknown_token = "0".repeat(64);
        for (name, router, login, token, body) in [
            (
                "unknown login",
                &owner_router,
                &owner,
                unknown_token.as_str(),
                body.clone(),
            ),
            (
                "another login of the Owner",
                &owner_router,
                &second_login,
                second_login.identity.session_token.as_str(),
                body.clone(),
            ),
            (
                "no right to create",
                &reader_router,
                &reader,
                reader.identity.session_token.as_str(),
                body_of(&reader),
            ),
            (
                "no right to create, empty request",
                &reader_router,
                &reader,
                reader.identity.session_token.as_str(),
                json!({}),
            ),
            (
                "not the Owner",
                &agent_router,
                &agent,
                agent.identity.session_token.as_str(),
                body_of(&agent),
            ),
            (
                "not the Owner, an empty text",
                &agent_router,
                &agent,
                agent.identity.session_token.as_str(),
                {
                    let mut body = body_of(&agent);
                    body["subject"]["artifact_ref"] = json!("");
                    body
                },
            ),
        ] {
            let answer = json_answer(designate(router, login, token, &channel, &body).await);
            assert_eq!(answer, refused, "{name}");
            assert_eq!(stored(&storage).await, before, "{name}: nothing is stored");
        }

        // The Owner, with a request that does not fit the running session.
        let changed = |pointer: &str, value: Value| {
            let mut changed = body.clone();
            *changed.pointer_mut(pointer).expect("a field of the request") = value;
            changed
        };
        let under_another_operation = |mut body: Value| {
            let operation_id = json!(Uuid::now_v7().to_string());
            for pointer in [
                "/operation_id",
                "/action/action_id",
                "/action/request_id",
                "/action/idempotency_key",
            ] {
                *body.pointer_mut(pointer).expect("an operation id") = operation_id.clone();
            }
            body
        };
        let generation = body["runner"]["spawn_generation"]
            .as_u64()
            .expect("spawn generation");
        let bad_request = (StatusCode::BAD_REQUEST, json!({"error": "bad_request"}));
        let failed_closed = (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "launch_failed_closed"}),
        );
        for (name, body, expected) in [
            (
                "another run",
                changed("/run/run_id", json!("another-run")),
                &bad_request,
            ),
            (
                "another coordinator session",
                changed("/run/coordinator_session_id", json!("another-parent")),
                &bad_request,
            ),
            (
                "another start of the session",
                changed("/runner/spawn_generation", json!(generation + 1)),
                &bad_request,
            ),
            (
                "the scope of another login",
                body_of(&second_login),
                &bad_request,
            ),
            (
                "a session that does not run",
                changed(
                    "/runner/instance_ref",
                    json!(format!("{}#{}", Uuid::now_v7(), Uuid::now_v7())),
                ),
                &failed_closed,
            ),
        ] {
            let answer = json_answer(
                designate(
                    &owner_router,
                    &owner,
                    &owner.identity.session_token,
                    &channel,
                    &body,
                )
                .await,
            );
            assert_eq!(&answer, expected, "{name}");
            assert_eq!(stored(&storage).await, before, "{name}: nothing is stored");
        }

        // The Owner, with a text or a task snapshot that cannot be stored. Every request has the
        // operation id of the good one below, so none of them may use it up.
        let read_task = body["requested_task_snapshot"]["operations"][0].clone();
        let operations = "/requested_task_snapshot/operations";
        for (name, body) in [
            ("an empty text", changed("/subject/artifact_ref", json!(""))),
            (
                "a text that is too long",
                changed("/retention/policy_ref", json!("p".repeat(513))),
            ),
            (
                "a control character",
                changed("/expected/aggregate_id", json!("a\u{0}b")),
            ),
            (
                "a blank idempotency key",
                changed("/action/idempotency_key", json!(" ")),
            ),
            (
                "a blank action id",
                changed("/action/action_id", json!(" \t")),
            ),
            (
                "an operation id of only zeros",
                changed("/operation_id", json!(Uuid::nil().to_string())),
            ),
            (
                "a task id that is too long",
                changed("/requested_task_snapshot/task_id", json!("t".repeat(513))),
            ),
            (
                "a snapshot that cannot be read",
                changed("/requested_task_snapshot/format_version", json!("1")),
            ),
            (
                "a snapshot of another version",
                changed("/requested_task_snapshot/format_version", json!(2)),
            ),
            (
                "a snapshot of another workspace",
                changed(
                    "/requested_task_snapshot/operations/0/external_resource_id",
                    json!("another-workspace"),
                ),
            ),
            (
                "a snapshot without one operation",
                changed(operations, json!([read_task])),
            ),
            (
                "a snapshot with one operation twice",
                changed(operations, json!([read_task, read_task])),
            ),
        ] {
            let token = owner.identity.session_token.as_str();
            let answer = designate(&owner_router, &owner, token, &channel, &body).await;
            assert_eq!(json_answer(answer), bad_request, "{name}");
            assert_eq!(stored(&storage).await, before, "{name}: nothing is stored");
        }

        // The unchanged request of the Owner is stored and answered.
        let (status, designation) = json_answer(
            designate(
                &owner_router,
                &owner,
                &owner.identity.session_token,
                &channel,
                &body,
            )
            .await,
        );
        assert_eq!(status, StatusCode::OK, "{designation}");
        for field in [
            "operation_id",
            "action",
            "scope",
            "run",
            "subject",
            "expected",
            "retention",
        ] {
            assert_eq!(designation["request"][field], body[field], "{field}");
        }
        let runner = &designation["request"]["runner"];
        assert_eq!(
            runner["producer_instance_ref"],
            body["runner"]["instance_ref"]
        );
        assert_eq!(
            runner["producer_spawn_generation"],
            body["runner"]["spawn_generation"]
        );
        let and_one_designation = |mut counts: std::collections::BTreeMap<String, u64>| {
            for (name, added) in [
                ("model_lane_authority/validator_designation", 1),
                ("kernel_event_ledger/validator_designation", 1),
                ("model_lane_authority/producer_association", 1),
                ("kernel_event_ledger/producer_association", 1),
                ("principals", 1),
                ("authenticated_sessions", 1),
                ("resource_grants", 2),
            ] {
                *counts.get_mut(name).expect("a counted table") += added;
            }
            counts
        };
        let expected = and_one_designation(before);
        assert_eq!(stored(&storage).await, expected);
        let rows = rows_of_kind(
            &storage,
            "model_lane_authority",
            "record_kind",
            "validator_designation",
            &["aggregate_id", "run_id", "event_id", "record_json"],
        )
        .await;
        let row = &rows[0];
        let record_json = row["record_json"].as_str().expect("stored designation");
        let record: Value = serde_json::from_str(record_json).expect("designation JSON");
        assert_eq!(row["aggregate_id"], json!(operation_id));
        assert_eq!(row["run_id"], body["run"]["run_id"]);
        assert_eq!(row["event_id"], designation["event"]["event_id"]);
        assert_eq!(record["request"], designation["request"]);
        assert_eq!(designation["content_hash"], json!(sha(record_json)));

        // The exact repeat gets the same answer and stores nothing more.
        let token = owner.identity.session_token.as_str();
        let answer = designate(&owner_router, &owner, token, &channel, &body).await;
        assert_eq!(
            json_answer(answer),
            (StatusCode::OK, designation),
            "the repeat"
        );
        assert_eq!(
            stored(&storage).await,
            expected,
            "the repeat stores nothing"
        );

        // A session is designated once: another operation for it stores nothing more.
        let answer = designate(
            &owner_router,
            &owner,
            &owner.identity.session_token,
            &channel,
            &under_another_operation(body.clone()),
        )
        .await;
        assert_eq!(json_answer(answer), failed_closed, "a second designation");
        assert_eq!(
            stored(&storage).await,
            expected,
            "a second designation stores nothing"
        );

        // The designated session goes on and ends like any other.
        release.store(true, Ordering::SeqCst);
        let launched = launch
            .await
            .expect("authenticate Workspace Create")
            .expect("the designated session completes");
        assert_eq!(launched.captured_message_count, 3);
        assert_eq!(json!(launched.instance_id), body["runner"]["instance_ref"]);
        assert_eq!(json!(launched.run_id), body["run"]["run_id"]);
        assert_eq!(
            read(&owner_router, &owner, &channel, models).await["running_sessions"],
            json!([]),
            "an ended session is not listed"
        );

        // The next session of the same login: an id of the first designation is refused, and the
        // session can still be designated.
        release.store(false, Ordering::SeqCst);
        let mut launch = Box::pin(create.run_with_configured_registry(
            owner.capabilities.clone(),
            async { Ok(service.launch_scoped(&selection, &owner.identity.exact).await) },
        ));
        let next_invocation = tokio::select! {
            ended = &mut launch => panic!("the next launch ended before its process started: {ended:?}"),
            started = tokio::time::timeout(
                Duration::from_secs(120),
                process_started.wait_for(|started| {
                    started
                        .as_ref()
                        .is_some_and(|next| next.session_id != invocation.session_id)
                }),
            ) => started
                .expect("the next process starts in time")
                .expect("the spawner is alive")
                .clone()
                .expect("the next invocation"),
        };
        let running =
            read(&owner_router, &owner, &channel, models).await["running_sessions"].clone();
        assert_eq!(running.as_array().map(Vec::len), Some(1), "{running}");
        assert_eq!(
            running[0]["runner"]["instance_ref"],
            json!(next_invocation.session_id)
        );
        let mut next = under_another_operation(body.clone());
        next["run"] = running[0]["run"].clone();
        next["run"]["launch_plan_hash"] = body["run"]["launch_plan_hash"].clone();
        next["runner"] = running[0]["runner"].clone();
        let ids_used = (
            StatusCode::CONFLICT,
            json!({"error": "validator_designation_ids_used"}),
        );
        let before = stored(&storage).await;
        for pointer in [
            "/action/action_id",
            "/action/idempotency_key",
            "/operation_id",
        ] {
            let mut reused = next.clone();
            *reused.pointer_mut(pointer).expect("an id") = json!(operation_id);
            let answer = designate(&owner_router, &owner, token, &channel, &reused).await;
            assert_eq!(json_answer(answer), ids_used, "{pointer}");
            assert_eq!(
                stored(&storage).await,
                before,
                "{pointer}: nothing is stored"
            );
        }
        let answer = designate(&owner_router, &owner, token, &channel, &next).await;
        let (status, designation) = json_answer(answer);
        assert_eq!(status, StatusCode::OK, "{designation}");
        assert_eq!(designation["request"]["action"], next["action"]);
        assert_eq!(stored(&storage).await, and_one_designation(before));
        release.store(true, Ordering::SeqCst);
        let launched = launch
            .await
            .expect("authenticate Workspace Create")
            .expect("the next session completes");
        assert_eq!(json!(launched.instance_id), next["runner"]["instance_ref"]);

        let ledger_outcome =
            drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(10)).await;
        assert!(
            matches!(ledger_outcome, LedgerDrainJoinOutcome::Flushed),
            "got {ledger_outcome:?}"
        );
        drop((owner_router, second_router, reader_router, agent_router));
        drop(account_router);
        drop((service, store, process_store, ledger, create, app, database));
        drop((owner, second_login, reader, agent, storage));
        backend
            .close_and_remove()
            .await
            .expect("retire the isolated composed store");
    }

    #[test]
    fn mt172_transcript_route_returns_every_row_of_a_command_line_chat() {
        large_stack_support::run_on_large_stack(
            "mt172-transcript-route",
            large_stack_support::Flavor::MultiThread { worker_threads: 2 },
            transcript_route_body,
        );
    }

    /// `LoopbackCliSpawner` stands in for the Codex process; the bridge, the capture, the store and the
    /// route are the product's. The chat starts at the service; `operator_chat_surreal_tests` starts one through
    /// `POST /operator-chat/launch`.
    async fn transcript_route_body() {
        let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
            .lock()
            .await;
        let binding = account_session_support::NativeBindingEnv::install();
        let channel = binding.token().to_owned();
        let backend = embedded_test_backend()
            .await
            .expect("open the composed SurrealDB schema");
        let storage = backend.storage.clone();
        let owner = AuthenticatedModelLaneFixture::create_with_channel_binding(
            &storage,
            "transcript-route",
            &[],
            Some(&hex::encode(Sha256::digest(channel.as_bytes()))),
        )
        .await
        .expect("an Owner with a workspace");
        let database = SurrealDatabase::new(storage.clone());
        let app = user_manual_support::app_state_for(&database).await;
        let process_store = Arc::new(
            SurrealProcessLedgerStore::open(storage.clone())
                .await
                .expect("open ProcessLedger on the composed store"),
        );
        let (ledger, ledger_writer) = LedgerBatcher::spawn(
            process_store.clone(),
            Arc::new(NoopOverflowSink),
            LedgerBatcherConfig::default(),
        );
        let recorder = Arc::new(CapturingRecorder::default());
        let cloud = CloudLaneFactoryConfig::unconfigured()
            .with_official_cli_provider_replay_captured(
                "codex",
                Arc::new(LoopbackCliSpawner::from_lines(&codex_stream_lines())),
                AllowlistedCliBridgeConfig::new(
                    loopback_cli_config(),
                    CliModelAllowlist::new(vec!["gpt-5-codex".to_string()])
                        .expect("loopback allowlist"),
                ),
                Some(Arc::new(CloudLaneObservability {
                    flight_recorder: recorder.clone(),
                    consent: None,
                })),
            );
        let store = owner.store();
        let service = Arc::new(OperatorChatLaunchService::new(
            Arc::new(SwarmCoordinator::new_with_model_lane_store(
                SwarmConfig::new(RunBudget::defaulted(8)),
                Arc::new(
                    ProductionModelSessionFactory::new(ledger.clone(), cloud, None)
                        .with_durable_worktree_vm_store(&store),
                ),
                Arc::new(RecordingSwarmSink::new()),
                ledger.clone(),
                store.clone(),
            )),
            None::<Arc<ModelCatalog>>,
            recorder,
        ));
        let create = owner
            .workspace_create()
            .await
            .expect("authorize Workspace Create");
        let selection = codex_cli_selection(existing_working_dir(), "audit the repo", "operator-1");
        let launched = create
            .run_with_configured_registry(owner.capabilities.clone(), async {
                Ok(service.launch_scoped(&selection, &owner.identity.exact).await)
            })
            .await
            .expect("authenticate Workspace Create")
            .expect("the command-line chat starts and is captured");
        assert_eq!(launched.captured_message_count, 3);

        let router = mounted(&app, &owner, service.clone());
        let path = format!("/operator-chat/transcript/{}", launched.run_id);
        let transcript = read(&router, &owner, &channel, &path).await;
        assert_eq!(transcript["run_id"], json!(launched.run_id));
        let rows = transcript["rows"]
            .as_array()
            .expect("rows array")
            .iter()
            .map(|row| {
                json!([row["ordered_index"], row["role"], row["kind"], row["text"]])
            })
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            vec![
                json!([0, "operator", "status", "audit the repo"]),
                json!([1, "thinking", "status", "let me think about the repo layout"]),
                json!([2, "tool_call", "tool_request", "tool_call:command_execution"]),
                json!([3, "text", "status", "the answer is 42"]),
            ],
            "the prompt and one row for each completed block: {transcript}"
        );

        let ledger_outcome =
            drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(10)).await;
        assert!(
            matches!(ledger_outcome, LedgerDrainJoinOutcome::Flushed),
            "got {ledger_outcome:?}"
        );
        drop(router);
        drop((service, store, process_store, ledger, create, app, database));
        drop((owner, storage));
        backend
            .close_and_remove()
            .await
            .expect("retire the isolated composed store");
    }

    #[test]
    fn mt172_routing_authority_route_refuses_a_caller_without_one_of_its_rights() {
        large_stack_support::run_on_large_stack(
            "mt172-routing-authority-route",
            large_stack_support::Flavor::MultiThread { worker_threads: 2 },
            routing_authority_route_body,
        );
    }

    async fn routing_authority_route_body() {
        let _binding_guard = account_session_support::NATIVE_BINDING_ENV_LOCK
            .lock()
            .await;
        let binding = account_session_support::NativeBindingEnv::install();
        let channel = binding.token().to_owned();
        let backend = embedded_test_backend()
            .await
            .expect("open the composed SurrealDB schema");
        let storage = backend.storage.clone();
        let owner = AuthenticatedModelLaneFixture::create_with_channel_binding(
            &storage,
            "routing-authority-route",
            &[],
            Some(&hex::encode(Sha256::digest(channel.as_bytes()))),
        )
        .await
        .expect("an Owner with a workspace");
        let workspace = owner.identity.workspace_id.clone();
        let database = SurrealDatabase::new(storage.clone());
        let app = user_manual_support::app_state_for(&database).await;
        let process_store = Arc::new(
            SurrealProcessLedgerStore::open(storage.clone())
                .await
                .expect("open ProcessLedger on the composed store"),
        );
        let (ledger, ledger_writer) = LedgerBatcher::spawn(
            process_store.clone(),
            Arc::new(NoopOverflowSink),
            LedgerBatcherConfig::default(),
        );

        // The two execution ids differ. The service refuses that as a bad request before it looks
        // at the rights of the caller, so only the guard of the route can answer 403 here.
        let body = json!({
            "execution_id": "execution-a",
            "stage_id": "operator-decision",
            "message_id": "message-a",
            "routing_request": {
                "execution_id": "execution-b",
                "selecting_decision_id": "decision-b",
                "authority": {
                    "cloud_consent_receipt_ref": null,
                    "validator_authority_ref": null,
                    "operator_authority_ref": null,
                },
                "context": {
                    "run_id": "run-b",
                    "trace_id": "trace-b",
                    "run_span_id": "span-b",
                    "coordinator_session_id": "coordinator-b",
                    "locus_ref": "locus-b",
                    "work_packet_id": "wp-b",
                    "micro_task_id": null,
                    "task_board_id": "board-b",
                    "owner_session": "owner-b",
                    "initial_input_ref": "input-b",
                    "initial_input_sha256": hex::encode(Sha256::digest(b"input-b")),
                },
                "stages": [],
            },
        });
        let path = "/operator-chat/routing/authority";
        let refused = (
            StatusCode::FORBIDDEN,
            json!({"error": "HSK-403-PROTECTED-RESOURCE"}),
        );
        let bad_request = (StatusCode::BAD_REQUEST, json!({"error": "bad_request"}));
        for (name, actions, expected) in [
            (
                "without-update",
                &[ResourceAction::Create, ResourceAction::Read][..],
                &refused,
            ),
            (
                "without-create",
                &[ResourceAction::Read, ResourceAction::Update][..],
                &refused,
            ),
            (
                "without-read",
                &[ResourceAction::Create, ResourceAction::Update][..],
                &refused,
            ),
            (
                "all-three",
                &[
                    ResourceAction::Create,
                    ResourceAction::Read,
                    ResourceAction::Update,
                ][..],
                &bad_request,
            ),
        ] {
            let caller = owner.colleague(name).await.expect("another person");
            owner
                .grant_to(&caller, ResourceKind::Workspace, &workspace, actions)
                .await
                .expect("grant the rights on the workspace");
            let router = mounted(&app, &caller, idle_service(&caller, &ledger));
            let token = caller.identity.session_token.as_str();
            let answer = ask(&router, &caller, token, &channel, "POST", path, &body).await;
            assert_eq!(&json_answer(answer), expected, "{name}");
            if expected == &refused {
                // The guard answers before the request is parsed.
                let empty = json!({});
                let answer = ask(&router, &caller, token, &channel, "POST", path, &empty).await;
                assert_eq!(json_answer(answer), refused, "{name}, empty request");
            }
        }

        let ledger_outcome =
            drain_and_join_ledger_writer(&ledger, ledger_writer, Duration::from_secs(10)).await;
        assert!(
            matches!(ledger_outcome, LedgerDrainJoinOutcome::Flushed),
            "got {ledger_outcome:?}"
        );
        drop((process_store, ledger, app, database, owner, storage));
        backend
            .close_and_remove()
            .await
            .expect("retire the isolated composed store");
    }
}
