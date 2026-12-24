//! MT-225 AC225-4: every event type, the resource-scoped queries, the HTTP routes, the two
//! ingestion routes, the session transcript lane and the debug bundle over a fixed corpus. The
//! earlier DuckDB store writes `tests/fixtures/flight_recorder_route_corpus.json` (with
//! `FR_CORPUS_WRITE=1`); the store in SurrealDB has to give the same results. Both versions of
//! this file differ only in `open_recorder`. No credential is exchanged: the sessions come from the
//! store.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::types::SurrealValue;
use uuid::Uuid;

use super::{
    EventFilter, FlightRecorder, FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType,
};
use crate::bundles::exporter::{
    BundleScope, DebugBundleExporter, DebugBundleRequest, DefaultDebugBundleExporter,
};
use crate::bundles::schemas::RedactionMode;
use crate::capabilities::CapabilityRegistry;
use crate::storage::surreal::resource_authority::{
    ProvisionedPrincipal, ResourceAction, ResourceGrantSpec, ResourceKind,
};
use crate::storage::tests::{embedded_test_backend, EmbeddedTestBackend};
use crate::swarm_orchestration::resource_scope::{ExactResourceScopeAttribution, ResourceScopeQuery};
use crate::workflows::{SessionRegistry, SessionSchedulerConfig};
use crate::AppState;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn open_recorder(
    backend: &EmbeddedTestBackend,
) -> TestResult<Arc<super::surreal::SurrealFlightRecorder>> {
    Ok(Arc::new(super::surreal::SurrealFlightRecorder::new(
        backend.storage.clone(),
        7,
    )?))
}

const EVENT_IDS: u128 = 0x0198_0000_0000_7000_b000_0000_0000_0000;
const TRACE_IDS: u128 = 0x0198_0000_0000_7000_c000_0000_0000_0000;
const CHAT_SESSION: u128 = 0x0198_0000_0000_7000_d000_0000_0000_0001;
const CLIENT_IDS: u128 = 0x0198_0000_0000_7000_e000_0000_0000_0000;
const BASE_SECONDS: i64 = 1_784_300_000;
const WORKSPACES: [&str; 3] = ["ws-a", "ws-b", "ws-c"];

/// The one known difference, listed for Operator approval (AC225-4): the earlier store read these
/// event types back as `system`.
const DIFFERENCE_AWAITING_APPROVAL: [&str; 14] = [
    "model_swap_requested",
    "model_swap_completed",
    "model_swap_failed",
    "model_swap_timeout",
    "model_swap_rollback",
    "loom_projection_rebuilt",
    "loom_folder_mutated",
    "distill.dataset_assembled",
    "distill.teacher_run",
    "distill.student_run",
    "distill.score_computed",
    "distill.checkpoint_created",
    "distill.eval_completed",
    "distill.promotion_decided",
];

const EVENT_TYPES: [FlightRecorderEventType; 136] = [
    FlightRecorderEventType::System,
    FlightRecorderEventType::LlmInference,
    FlightRecorderEventType::LlmInferenceSpecAccept,
    FlightRecorderEventType::LlmInferenceSpecReject,
    FlightRecorderEventType::TerminalCommand,
    FlightRecorderEventType::EditorEdit,
    FlightRecorderEventType::Diagnostic,
    FlightRecorderEventType::CapabilityAction,
    FlightRecorderEventType::ToolCall,
    FlightRecorderEventType::SecurityViolation,
    FlightRecorderEventType::WorkflowRecovery,
    FlightRecorderEventType::MicroTaskLoopStarted,
    FlightRecorderEventType::MicroTaskIterationStarted,
    FlightRecorderEventType::MicroTaskIterationComplete,
    FlightRecorderEventType::MicroTaskComplete,
    FlightRecorderEventType::MicroTaskEscalated,
    FlightRecorderEventType::MicroTaskHardGate,
    FlightRecorderEventType::MicroTaskPauseRequested,
    FlightRecorderEventType::MicroTaskResumed,
    FlightRecorderEventType::MicroTaskLoopCompleted,
    FlightRecorderEventType::MicroTaskLoopFailed,
    FlightRecorderEventType::MicroTaskLoopCancelled,
    FlightRecorderEventType::MicroTaskValidation,
    FlightRecorderEventType::MicroTaskLoraSelection,
    FlightRecorderEventType::MicroTaskDropBack,
    FlightRecorderEventType::MicroTaskDistillationCandidate,
    FlightRecorderEventType::MicroTaskSkipped,
    FlightRecorderEventType::MicroTaskBlocked,
    FlightRecorderEventType::LocusWorkPacketCreated,
    FlightRecorderEventType::LocusWorkPacketUpdated,
    FlightRecorderEventType::LocusWorkPacketGated,
    FlightRecorderEventType::LocusWorkPacketCompleted,
    FlightRecorderEventType::LocusWorkPacketDeleted,
    FlightRecorderEventType::LocusMicroTasksRegistered,
    FlightRecorderEventType::LocusMtIterationCompleted,
    FlightRecorderEventType::LocusMtStarted,
    FlightRecorderEventType::LocusMtCompleted,
    FlightRecorderEventType::LocusMtEscalated,
    FlightRecorderEventType::LocusMtFailed,
    FlightRecorderEventType::LocusDependencyAdded,
    FlightRecorderEventType::LocusDependencyRemoved,
    FlightRecorderEventType::LocusTaskBoardEntryAdded,
    FlightRecorderEventType::LocusTaskBoardSynced,
    FlightRecorderEventType::LocusTaskBoardStatusChanged,
    FlightRecorderEventType::LocusSyncStarted,
    FlightRecorderEventType::LocusSyncCompleted,
    FlightRecorderEventType::LocusSyncFailed,
    FlightRecorderEventType::LocusWorkQueryExecuted,
    FlightRecorderEventType::GovMailboxMessageCreated,
    FlightRecorderEventType::GovMailboxExported,
    FlightRecorderEventType::GovMailboxTranscribed,
    FlightRecorderEventType::GovGateTransition,
    FlightRecorderEventType::GovWorkPacketActivated,
    FlightRecorderEventType::GovDecisionCreated,
    FlightRecorderEventType::GovDecisionApplied,
    FlightRecorderEventType::GovAutoSignatureCreated,
    FlightRecorderEventType::GovHumanInterventionRequested,
    FlightRecorderEventType::GovHumanInterventionReceived,
    FlightRecorderEventType::GovernanceCheckStarted,
    FlightRecorderEventType::GovernanceCheckCompleted,
    FlightRecorderEventType::GovernanceCheckBlocked,
    FlightRecorderEventType::CloudEscalationRequested,
    FlightRecorderEventType::CloudEscalationApproved,
    FlightRecorderEventType::CloudEscalationDenied,
    FlightRecorderEventType::CloudEscalationExecuted,
    FlightRecorderEventType::DebugBundleExport,
    FlightRecorderEventType::GovernancePackExport,
    FlightRecorderEventType::MemoryWriteProposed,
    FlightRecorderEventType::MemoryWriteReviewed,
    FlightRecorderEventType::MemoryWriteCommitted,
    FlightRecorderEventType::MemoryPackBuilt,
    FlightRecorderEventType::MemoryItemStatusChanged,
    FlightRecorderEventType::RuntimeChatMessageAppended,
    FlightRecorderEventType::RuntimeChatAns001Validation,
    FlightRecorderEventType::RuntimeChatSessionClosed,
    FlightRecorderEventType::ModelSwapRequested,
    FlightRecorderEventType::ModelSwapCompleted,
    FlightRecorderEventType::ModelSwapFailed,
    FlightRecorderEventType::ModelSwapTimeout,
    FlightRecorderEventType::ModelSwapRollback,
    FlightRecorderEventType::DataBronzeCreated,
    FlightRecorderEventType::DataSilverCreated,
    FlightRecorderEventType::DataSilverUpdated,
    FlightRecorderEventType::DataEmbeddingComputed,
    FlightRecorderEventType::DataEmbeddingModelChanged,
    FlightRecorderEventType::DataIndexUpdated,
    FlightRecorderEventType::DataIndexRebuilt,
    FlightRecorderEventType::DataValidationFailed,
    FlightRecorderEventType::DataRetrievalExecuted,
    FlightRecorderEventType::DataContextAssembled,
    FlightRecorderEventType::DataPollutionAlert,
    FlightRecorderEventType::DataQualityDegradation,
    FlightRecorderEventType::DataReembeddingTriggered,
    FlightRecorderEventType::DataRelationshipExtracted,
    FlightRecorderEventType::DataGoldenQueryFailed,
    FlightRecorderEventType::LoomBlockCreated,
    FlightRecorderEventType::LoomBlockUpdated,
    FlightRecorderEventType::LoomBlockDeleted,
    FlightRecorderEventType::LoomEdgeCreated,
    FlightRecorderEventType::LoomEdgeDeleted,
    FlightRecorderEventType::LoomDedupHit,
    FlightRecorderEventType::LoomPreviewGenerated,
    FlightRecorderEventType::LoomAiTagSuggested,
    FlightRecorderEventType::LoomAiTagAccepted,
    FlightRecorderEventType::LoomAiTagRejected,
    FlightRecorderEventType::LoomViewQueried,
    FlightRecorderEventType::LoomSearchExecuted,
    FlightRecorderEventType::LoomProjectionRebuilt,
    FlightRecorderEventType::LoomFolderMutated,
    FlightRecorderEventType::SessionSchedulerEnqueue,
    FlightRecorderEventType::SessionSchedulerDispatch,
    FlightRecorderEventType::SessionSchedulerRateLimited,
    FlightRecorderEventType::SessionSchedulerCancelled,
    FlightRecorderEventType::SessionCreated,
    FlightRecorderEventType::SessionStateChange,
    FlightRecorderEventType::SessionMessage,
    FlightRecorderEventType::SessionCompleted,
    FlightRecorderEventType::SessionBudgetWarning,
    FlightRecorderEventType::SessionSpawnRequested,
    FlightRecorderEventType::SessionSpawnAccepted,
    FlightRecorderEventType::SessionSpawnRejected,
    FlightRecorderEventType::SessionSpawnAnnounceBack,
    FlightRecorderEventType::SessionCascadeCancel,
    FlightRecorderEventType::SessionCheckpointCreated,
    FlightRecorderEventType::SessionRecoveryAttempted,
    FlightRecorderEventType::WorkspaceIsolationDenied,
    FlightRecorderEventType::WorkspaceCrossSessionDenied,
    FlightRecorderEventType::WorkspaceCrossSessionApproved,
    FlightRecorderEventType::DistillDatasetAssembled,
    FlightRecorderEventType::DistillTeacherRun,
    FlightRecorderEventType::DistillStudentRun,
    FlightRecorderEventType::DistillScoreComputed,
    FlightRecorderEventType::DistillCheckpointCreated,
    FlightRecorderEventType::DistillEvalCompleted,
    FlightRecorderEventType::DistillPromotionDecided,
    FlightRecorderEventType::DistillPiiDetected,
];

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(seconds, 123_456_000).expect("fixture timestamp")
}

#[derive(SurrealValue)]
struct WorkspaceSeed {
    name: String,
    last_job_id: Option<String>,
    last_workflow_id: Option<String>,
    last_actor_id: Option<String>,
    edit_event_id: String,
    last_actor_kind: String,
}

async fn seed_workspace(state: &AppState, workspace_id: &'static str) -> TestResult {
    state
        .surreal
        .with_data_operation(move |database| {
            Box::pin(async move {
                database
                    .upsert_one::<surrealdb::types::Value, _>(
                        "workspaces",
                        workspace_id,
                        WorkspaceSeed {
                            name: format!("fr-route-corpus-{workspace_id}"),
                            last_job_id: None,
                            last_workflow_id: None,
                            last_actor_id: None,
                            edit_event_id: Uuid::nil().to_string(),
                            last_actor_kind: "system".to_owned(),
                        },
                    )
                    .await
                    .map(|_| ())
            })
        })
        .await?;
    Ok(())
}

/// One account with a login that may read and ingest in the named workspaces.
async fn login(
    state: &AppState,
    name: &str,
    workspaces: &[&str],
) -> TestResult<ProvisionedPrincipal> {
    let capabilities = ["fr.read", "fr.ingest.runtime_chat", "fr.ingest.native_editor"]
        .map(str::to_owned)
        .to_vec();
    let principal = state
        .surreal
        .provision_principal(
            &format!("fr-corpus-account-{name}"),
            &format!("fr-corpus-principal-{name}"),
            "human_account",
            &format!("fr-corpus-actor-{name}"),
            "Operator",
            &capabilities,
            &format!("fr-corpus-space-{name}"),
            None,
            std::time::Duration::from_secs(900),
        )
        .await?;
    for workspace in workspaces {
        let workspace_resource = state
            .surreal
            .register_workspace_resource(&principal.identity, workspace)
            .await?;
        let recorder_resource = state
            .surreal
            .register_protected_resource(
                &principal.identity,
                ResourceKind::FlightRecorder,
                workspace,
                None,
                "account_private",
            )
            .await?;
        for (resource_id, actions, capability_ids) in [
            (
                workspace_resource.resource_id,
                vec![ResourceAction::Read],
                vec!["fr.read".to_owned()],
            ),
            (
                recorder_resource.resource_id,
                vec![ResourceAction::Read, ResourceAction::Create],
                capabilities.clone(),
            ),
        ] {
            state
                .surreal
                .grant_resource(
                    &principal.identity.account_id,
                    &principal.identity.access_space_id,
                    ResourceGrantSpec {
                        principal_id: principal.identity.principal_id.clone(),
                        resource_id,
                        actions,
                        capability_ids,
                        expires_at: None,
                        delegation_chain: Vec::new(),
                    },
                )
                .await?;
        }
    }
    Ok(principal)
}

fn attribution(principal: &ProvisionedPrincipal, workspace: &str) -> Value {
    json!({
        "owner_account_id": principal.identity.account_id,
        "actor_principal_id": principal.identity.principal_id,
        "authenticated_session_id": principal.session.session_id,
        "access_space_id": principal.identity.access_space_id,
        "workspace_id": workspace,
    })
}

/// The `n`th recorded event: the ids fall while the ingest order rises and two events share each
/// microsecond.
fn event(
    n: u64,
    event_type: FlightRecorderEventType,
    workspace: &str,
    owner: Option<&ProvisionedPrincipal>,
    extra: Value,
) -> FlightRecorderEvent {
    let mut payload = owner.map_or_else(|| json!({}), |owner| attribution(owner, workspace));
    for (key, value) in extra.as_object().expect("payload object") {
        payload[key.as_str()] = value.clone();
    }
    let actor = match n % 3 {
        0 => FlightRecorderActor::Human,
        1 => FlightRecorderActor::Agent,
        _ => FlightRecorderActor::System,
    };
    let trace_id = Uuid::from_u128(TRACE_IDS + u128::from(n % 23));
    let mut event = FlightRecorderEvent::new(event_type, actor, trace_id, payload)
        .with_actor_id(if n % 9 == 0 {
            "fr-corpus-rare"
        } else {
            "fr-corpus-actor"
        })
        .with_wsids(vec![workspace.to_owned()]);
    event.event_id = Uuid::from_u128(EVENT_IDS + u128::from(10_000 - n));
    event.timestamp = at(BASE_SECONDS + (n / 2) as i64);
    event
}

fn corpus(a: &ProvisionedPrincipal, b: &ProvisionedPrincipal) -> Vec<FlightRecorderEvent> {
    let mut events = Vec::new();
    let mut n = 0u64;
    for (index, event_type) in EVENT_TYPES.iter().enumerate() {
        let mut recorded = event(
            n,
            event_type.clone(),
            "ws-a",
            Some(a),
            json!({
                "note": format!("cafe\u{301} {index}"),
                "instance_id": format!("swarm#{}", index % 3),
            }),
        )
        .with_model_session_id(format!("model-session-{}", index % 4))
        .with_job_id(format!("job-{}", index % 5));
        recorded.session_span_id = (index % 11 == 0).then(|| "swarm#1".to_owned());
        events.push(recorded);
        n += 1;
    }
    for (count, workspace, owner) in [
        (220, "ws-a", Some(a)),
        (6, "ws-a", None),
        (6, "ws-b", Some(a)),
        (12, "ws-c", Some(b)),
    ] {
        for _ in 0..count {
            events.push(event(
                n,
                FlightRecorderEventType::System,
                workspace,
                owner,
                json!({"component": "route-corpus", "message": format!("event {n}"), "level": "info"}),
            ));
            n += 1;
        }
    }
    for line in 0..4 {
        let mut recorded = event(
            n,
            FlightRecorderEventType::TerminalCommand,
            "ws-a",
            Some(a),
            json!({
                "command": format!("echo {line}"), "session_id": "terminal-1", "cwd": null,
                "exit_code": 0, "duration_ms": line, "timed_out": false, "cancelled": false,
                "truncated_bytes": 0, "instance_id": "swarm#1",
            }),
        );
        recorded.session_span_id = Some("swarm#1".to_owned());
        events.push(recorded);
        n += 1;
    }
    events
}

fn ids(events: &[FlightRecorderEvent]) -> Value {
    Value::from(
        events
            .iter()
            .map(|event| event.event_id.to_string())
            .collect::<Vec<_>>(),
    )
}

/// The Flight Recorder lane of the session transcript, joined as the app joins it.
async fn transcript(recorder: &dyn FlightRecorder, session: &str) -> TestResult<Value> {
    let mut events = recorder
        .list_events(EventFilter {
            model_session_id: Some(session.to_owned()),
            ..Default::default()
        })
        .await?;
    for event in recorder
        .list_session_scoped_events(session, None, None)
        .await?
    {
        if events.iter().all(|seen| seen.event_id != event.event_id) {
            events.push(event);
        }
    }
    Ok(serde_json::to_value(
        crate::session_transcript::merge_transcript(Vec::new(), events),
    )?)
}

/// Replaces what differs from run to run: the ids of the logins, generated ids and hashes, and the
/// times of this run.
struct Canonical {
    names: Vec<(String, String)>,
    uuid: regex::Regex,
    hex: regex::Regex,
    time: regex::Regex,
    started: DateTime<Utc>,
}

impl Canonical {
    fn new(logins: &[(&str, &ProvisionedPrincipal)]) -> TestResult<Self> {
        let mut names = Vec::new();
        for (name, login) in logins {
            for (id, kind) in [
                (&login.identity.account_id, "account"),
                (&login.identity.principal_id, "principal"),
                (&login.identity.access_space_id, "space"),
                (&login.session.session_id, "session"),
            ] {
                names.push((id.clone(), format!("<{kind} {name}>")));
            }
        }
        Ok(Self {
            names,
            uuid: regex::Regex::new("[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")?,
            hex: regex::Regex::new("[0-9a-f]{32,}")?,
            time: regex::Regex::new(
                r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})",
            )?,
            started: Utc::now() - chrono::Duration::minutes(5),
        })
    }

    fn text(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for (id, name) in &self.names {
            text = text.replace(id.as_str(), name);
        }
        let text = self
            .uuid
            .replace_all(&text, |found: &regex::Captures<'_>| {
                if found[0].starts_with("01980000-0000-7000-") {
                    found[0].to_owned()
                } else {
                    "<uuid>".to_owned()
                }
            });
        let text = self.hex.replace_all(&text, |found: &regex::Captures<'_>| {
            if found[0].bytes().all(|byte| byte == b'e') {
                found[0].to_owned()
            } else {
                "<hex>".to_owned()
            }
        });
        self.time
            .replace_all(&text, |found: &regex::Captures<'_>| {
                match DateTime::parse_from_rfc3339(&found[0]) {
                    Ok(time) if time >= self.started => "<now>".to_owned(),
                    _ => found[0].to_owned(),
                }
            })
            .into_owned()
    }

    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::from(self.text(text)),
            Value::Array(items) => items.iter().map(|item| self.value(item)).collect(),
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(key, value)| (self.text(key), self.value(value)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

fn as_the_earlier_store_named_them(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(as_the_earlier_store_named_them),
        Value::Object(fields) => {
            for (key, value) in fields.iter_mut() {
                let named = value
                    .as_str()
                    .is_some_and(|name| DIFFERENCE_AWAITING_APPROVAL.contains(&name));
                if named && (key == "event_type" || key == "read_as") {
                    *value = Value::from("system");
                } else {
                    as_the_earlier_store_named_them(value);
                }
            }
        }
        _ => {}
    }
}

struct BindingEnv {
    path: PathBuf,
    previous: Option<std::ffi::OsString>,
}

impl BindingEnv {
    fn install(token: &str) -> TestResult<Self> {
        let path =
            std::env::temp_dir().join(format!("hsk-fr-corpus-binding-{}.json", Uuid::now_v7()));
        std::fs::write(
            &path,
            serde_json::to_vec(&crate::api::stage::current_process_native_session_binding(token))?,
        )?;
        let previous = std::env::var_os("HANDSHAKE_STAGE_BINDING_FILE");
        std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", &path);
        Ok(Self { path, previous })
    }
}

impl Drop for BindingEnv {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(previous) => std::env::set_var("HANDSHAKE_STAGE_BINDING_FILE", previous),
            None => std::env::remove_var("HANDSHAKE_STAGE_BINDING_FILE"),
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn read_lines(path: PathBuf) -> TestResult<Value> {
    let mut lines = Vec::new();
    for line in std::fs::read_to_string(path)?.lines() {
        lines.push(serde_json::from_str::<Value>(line)?);
    }
    Ok(Value::from(lines))
}

async fn debug_bundle(state: &AppState) -> TestResult<Vec<(String, Value)>> {
    let _lock = crate::bundles::exporter::tests::TEST_ENV_LOCK.lock().await;
    let root = tempfile::tempdir()?;
    let previous = std::env::var_os("HANDSHAKE_WORKSPACE_ROOT");
    std::env::set_var("HANDSHAKE_WORKSPACE_ROOT", root.path());
    let output = root.path().join("bundle");
    let exported = DefaultDebugBundleExporter::new(state.clone())
        .export(DebugBundleRequest {
            scope: BundleScope::TimeWindow {
                start: at(BASE_SECONDS),
                end: at(BASE_SECONDS + 1_000),
                wsid: Some("ws-a".to_owned()),
            },
            redaction_mode: RedactionMode::SafeDefault,
            output_path: Some(output.clone()),
            include_artifacts: false,
        })
        .await;
    match previous {
        Some(previous) => std::env::set_var("HANDSHAKE_WORKSPACE_ROOT", previous),
        None => std::env::remove_var("HANDSHAKE_WORKSPACE_ROOT"),
    }
    exported?;
    Ok(vec![
        (
            "bundle:trace".to_owned(),
            read_lines(output.join("trace.jsonl"))?,
        ),
        (
            "bundle:diagnostics".to_owned(),
            read_lines(output.join("diagnostics.jsonl"))?,
        ),
        (
            "bundle:retention".to_owned(),
            serde_json::from_str(&std::fs::read_to_string(
                output.join("retention_report.json"),
            )?)?,
        ),
    ])
}

#[tokio::test]
async fn flight_recorder_routes_and_views_equal_the_earlier_store() -> TestResult {
    let _env_lock = crate::api::stage::NATIVE_BINDING_ENV_LOCK
        .lock()
        .expect("native binding env lock");
    let binding = hex::encode(Sha256::digest(Uuid::now_v7().as_bytes()));
    let _binding_env = BindingEnv::install(&binding)?;

    let backend = embedded_test_backend().await?;
    let recorder = open_recorder(&backend).await?;
    let state = AppState {
        storage: backend.database.clone(),
        surreal: backend.storage.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder.clone(),
        llm_client: Arc::new(crate::llm::InMemoryLlmClient::new("ok".into())),
        capability_registry: Arc::new(CapabilityRegistry::new()),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    };
    for workspace in WORKSPACES {
        seed_workspace(&state, workspace).await?;
    }
    state
        .surreal
        .provision_reconciliation_principal(&WORKSPACES.map(str::to_owned), None)
        .await?;
    // Two accounts and one unrelated account that holds no grant.
    let a = login(&state, "a", &["ws-a", "ws-b"]).await?;
    let b = login(&state, "b", &["ws-c"]).await?;
    let c = login(&state, "c", &[]).await?;
    let canonical = Canonical::new(&[("a", &a), ("b", &b), ("c", &c)])?;
    for recorded in corpus(&a, &b) {
        recorder.record_unchecked(recorded).await?;
    }

    let mut results: BTreeMap<String, Value> = BTreeMap::new();
    for (index, event_type) in EVENT_TYPES.iter().enumerate() {
        let by_id = recorder
            .list_events(EventFilter {
                event_id: Some(Uuid::from_u128(EVENT_IDS + u128::from(10_000 - index as u64))),
                ..Default::default()
            })
            .await?;
        let of_type = recorder
            .list_events(EventFilter {
                event_type: Some(event_type.to_string()),
                wsid: Some("ws-a".to_owned()),
                to: Some(at(BASE_SECONDS + 68)),
                ..Default::default()
            })
            .await?;
        results.insert(
            format!("type {index:03}"),
            json!({
                "read_as": by_id.first().map(|event| event.event_type.to_string()),
                "rows_of_type": ids(&of_type),
            }),
        );
    }

    for (name, login, workspace) in [
        ("a in ws-a", &a, "ws-a"),
        ("a in ws-b", &a, "ws-b"),
        ("b in ws-c", &b, "ws-c"),
        ("c in ws-a", &c, "ws-a"),
    ] {
        let exact: ExactResourceScopeAttribution =
            serde_json::from_value(attribution(login, workspace))?;
        let scope = ResourceScopeQuery::for_owner(exact.owner_account_id)
            .within_workspace(exact.workspace_id.clone());
        results.insert(
            format!("resource_scoped {name}"),
            ids(&recorder
                .list_resource_scoped_events(scope.clone())
                .await?),
        );
        results.insert(
            format!("session_for_scope {name}"),
            ids(&recorder
                .list_session_events_for_scope("swarm#1", None, None, scope.clone())
                .await?),
        );
        results.insert(
            format!("session_for_scope window {name}"),
            ids(&recorder
                .list_session_events_for_scope(
                    "swarm#1",
                    Some(at(BASE_SECONDS + 10)),
                    Some(at(BASE_SECONDS + 60)),
                    scope,
                )
                .await?),
        );
    }

    for session in ["swarm#1", "model-session-2"] {
        results.insert(
            format!("transcript {session}"),
            transcript(recorder.as_ref(), session).await?,
        );
    }
    results.extend(debug_bundle(&state).await?);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let app = crate::api::flight_recorder::routes(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve the recorder routes");
    });
    let http = reqwest::Client::new();
    let answer = |request: reqwest::RequestBuilder, token: String| {
        let binding = binding.clone();
        async move {
            let response = request
                .header("x-hsk-session-token", token)
                .header("x-hsk-channel-binding-token", binding)
                .send()
                .await?;
            let status = response.status().as_u16();
            let body: Value = response.json().await?;
            TestResult::<Value>::Ok(json!({"status": status, "body": body}))
        }
    };

    let time = |seconds| at(seconds).to_rfc3339_opts(SecondsFormat::Secs, true);
    let queries = [
        String::new(),
        "&event_type=system".to_owned(),
        "&actor=human".to_owned(),
        "&actor=fr-corpus-rare".to_owned(),
        "&actor_id=fr-corpus-rare".to_owned(),
        "&surface=system".to_owned(),
        "&surface=terminal".to_owned(),
        "&model_session_id=model-session-2".to_owned(),
        format!("&trace_id={}", Uuid::from_u128(TRACE_IDS + 3)),
        "&job_id=job-1".to_owned(),
        format!(
            "&from={}&to={}",
            time(BASE_SECONDS + 20),
            time(BASE_SECONDS + 90)
        ),
        format!("&event_id={}", Uuid::from_u128(EVENT_IDS + 9_999)),
    ];
    for (index, query) in queries.iter().enumerate() {
        let request = http.get(format!("{base}/flight_recorder?wsid=ws-a{query}"));
        results.insert(
            format!("GET /flight_recorder {index:02}"),
            answer(request, a.session.token.clone()).await?,
        );
    }
    for (name, login, path) in [
        ("events a ws-a", &a, "events?wsid=ws-a"),
        ("events a ws-b", &a, "events?wsid=ws-b"),
        ("events b ws-c", &b, "events?wsid=ws-c"),
        ("events b ws-a", &b, "events?wsid=ws-a"),
        ("events c ws-a", &c, "events?wsid=ws-a"),
    ] {
        results.insert(
            format!("GET {name}"),
            answer(
                http.get(format!("{base}/{path}")),
                login.session.token.clone(),
            )
            .await?,
        );
    }

    let chat = format!("{base}/workspaces/ws-a/flight_recorder/runtime_chat_event");
    for (name, message) in [("first", 1u128), ("second", 2), ("repeat of first", 1)] {
        let body = json!({
            "schema_version": "hsk.fr.runtime_chat@0.1",
            "event_id": "FR-EVT-RUNTIME-CHAT-101",
            "ts_utc": "2026-07-02T04:08:05Z",
            "session_id": Uuid::from_u128(CHAT_SESSION).to_string(),
            "type": "runtime_chat_message_appended",
            "message_id": Uuid::from_u128(CLIENT_IDS + message).to_string(),
            "role": "user",
            "body_sha256": "e".repeat(64),
        });
        results.insert(
            format!("POST runtime_chat {name}"),
            answer(http.post(&chat).json(&body), a.session.token.clone()).await?,
        );
    }
    let editor = format!("{base}/workspaces/ws-a/flight_recorder/native_editor_event");
    for (name, event_id, kind) in [
        ("edit", 11u128, "code_edit"),
        ("save", 12, "document_saved"),
        ("repeat of edit", 11, "code_edit"),
    ] {
        let body = json!({
            "schema_version": crate::api::flight_recorder::NATIVE_EDITOR_SCHEMA_VERSION,
            "event_id": Uuid::from_u128(CLIENT_IDS + event_id).to_string(),
            "ts_utc": "2026-07-02T04:08:05Z",
            "kind": kind,
            "pane_id": "pane-rich",
            "workspace_id": "ws-a",
            "payload": {"file_path": "src/main.rs", "line_delta": 1},
        });
        results.insert(
            format!("POST native_editor {name}"),
            answer(http.post(&editor).json(&body), a.session.token.clone()).await?,
        );
    }
    for (name, query) in [
        (
            "by chat session",
            format!("trace_id={}", Uuid::from_u128(CHAT_SESSION)),
        ),
        (
            "of the ingest day",
            "from=2026-07-02T00:00:00Z&to=2026-07-03T00:00:00Z".to_owned(),
        ),
    ] {
        let request = http.get(format!("{base}/flight_recorder?wsid=ws-a&{query}"));
        results.insert(
            format!("GET after POST {name}"),
            answer(request, a.session.token.clone()).await?,
        );
    }
    // AC225-10, the reads the query timing does not reach: with `FR_TIMING_EVENTS` set, after the
    // results above are taken, so that the added events change none of them. Release build, idle
    // host.
    if let Ok(total) = std::env::var("FR_TIMING_EVENTS") {
        let total: u64 = total.parse()?;
        let seeds = corpus(&a, &b);
        for n in 0..total {
            let mut event = seeds[n as usize % seeds.len()].clone();
            event.event_id = Uuid::now_v7();
            event.timestamp = at(BASE_SECONDS - n as i64);
            recorder.record_unchecked(event).await?;
            // A read waits for what was recorded before it: the queue of a store has a bound.
            if n % 5_000 == 4_999 {
                recorder.list_events(EventFilter::default()).await?;
            }
        }
        let exact: ExactResourceScopeAttribution =
            serde_json::from_value(attribution(&a, "ws-a"))?;
        let scope = ResourceScopeQuery::for_owner(exact.owner_account_id)
            .within_workspace(exact.workspace_id.clone());
        let (mut scoped, mut session, mut route) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..40 {
            let started = std::time::Instant::now();
            recorder
                .list_resource_scoped_events(scope.clone())
                .await?;
            scoped.push(started.elapsed());
            let started = std::time::Instant::now();
            recorder
                .list_session_events_for_scope("swarm#1", None, None, scope.clone())
                .await?;
            session.push(started.elapsed());
            let request = http.get(format!("{base}/flight_recorder?wsid=ws-a"));
            let started = std::time::Instant::now();
            answer(request, a.session.token.clone()).await?;
            route.push(started.elapsed());
        }
        for (name, mut samples) in [
            ("list_resource_scoped_events", scoped),
            ("list_session_events_for_scope", session),
            ("GET /flight_recorder", route),
        ] {
            samples.sort();
            let of = |percent: usize| samples[(samples.len() - 1) * percent / 100];
            println!("{name}: p50 {:?} p95 {:?} max {:?}", of(50), of(95), of(100));
        }
    }
    server.abort();
    let _ = server.await;

    let results: BTreeMap<String, Value> = results
        .iter()
        .map(|(name, value)| (name.clone(), canonical.value(value)))
        .collect();
    let golden = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/flight_recorder_route_corpus.json");
    if std::env::var_os("FR_CORPUS_WRITE").is_some() {
        std::fs::write(&golden, serde_json::to_vec_pretty(&results)?)?;
    } else {
        let expected: BTreeMap<String, Value> =
            serde_json::from_str(&std::fs::read_to_string(&golden)?)?;
        assert_eq!(
            results.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>()
        );
        for (name, mut value) in results {
            as_the_earlier_store_named_them(&mut value);
            assert_eq!(value, expected[&name], "{name}");
        }
    }

    drop(state);
    drop(recorder);
    backend.close_and_remove().await?;
    Ok(())
}
