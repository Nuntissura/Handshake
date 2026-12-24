//! WP-KERNEL-009 MT-095 SourceIngestionApi route-level integration proof
//! against the real embedded Handshake store.
//!
//! Drives the actual Axum routes (`api::knowledge_ingestion::routes`) over a
//! loopback listener (quiet: no foreground window, no focus steal): register
//! a root (and a denied root), trigger an ingestion pass over a runtime temp
//! directory, then read sources, receipts, and the repair queue back through
//! the HTTP surface and retry a repair entry. Every mutation must leave
//! EventLedger receipts carrying the actor/session/correlation headers.

#[path = "knowledge_ingestion_support/mod.rs"]
mod knowledge_ingestion_support;

// WP-KERNEL-012 MT-109 / LM-RLS-002: the ingestion routes run as an authenticated record user
// (persisted account session + live native-MCP channel binding) in an Owner-created workspace.
#[path = "account_session_support/mod.rs"]
mod account_session_support;

#[path = "knowledge_ingestion_support/companion.rs"]
mod companion;

use std::path::Path;
use std::sync::Arc;

use account_session_support::AccountFixture;
use async_trait::async_trait;
use handshake_core::api::knowledge_ingestion as ingestion_api;
use handshake_core::capabilities::CapabilityRegistry;
use handshake_core::diagnostics::{DiagFilter, Diagnostic, DiagnosticsStore, ProblemGroup};
use handshake_core::flight_recorder::{
    EventFilter, FlightRecorder, FlightRecorderEvent, RecorderError,
};
use handshake_core::llm::{
    CompletionRequest, CompletionResponse, LlmClient, LlmError, ModelProfile, TokenUsage,
};
use handshake_core::storage::Database;
use handshake_core::workflows::{SessionRegistry, SessionSchedulerConfig};
use handshake_core::AppState;
use knowledge_ingestion_support::{open_embedded_ingestion_fixture, EmbeddedKnowledgeStore};
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Default)]
struct NoopRecorder;

#[async_trait]
impl FlightRecorder for NoopRecorder {
    async fn record_event(&self, _event: FlightRecorderEvent) -> Result<(), RecorderError> {
        Ok(())
    }

    async fn enforce_retention(&self) -> Result<u64, RecorderError> {
        Ok(0)
    }

    async fn list_events(
        &self,
        _filter: EventFilter,
    ) -> Result<Vec<FlightRecorderEvent>, RecorderError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl DiagnosticsStore for NoopRecorder {
    async fn record_diagnostic(
        &self,
        _diag: Diagnostic,
    ) -> Result<(), handshake_core::storage::StorageError> {
        Ok(())
    }

    async fn list_problems(
        &self,
        _filter: DiagFilter,
    ) -> Result<Vec<ProblemGroup>, handshake_core::storage::StorageError> {
        Ok(Vec::new())
    }

    async fn get_diagnostic(
        &self,
        id: Uuid,
    ) -> Result<Diagnostic, handshake_core::storage::StorageError> {
        let _ = id;
        Err(handshake_core::storage::StorageError::NotFound(
            "diagnostic",
        ))
    }

    async fn list_diagnostics(
        &self,
        _filter: DiagFilter,
    ) -> Result<Vec<Diagnostic>, handshake_core::storage::StorageError> {
        Ok(Vec::new())
    }
}

struct NoopLlmClient {
    profile: ModelProfile,
}

#[async_trait]
impl LlmClient for NoopLlmClient {
    async fn completion(&self, _req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
        Ok(CompletionResponse {
            text: String::new(),
            usage: TokenUsage {
                prompt_tokens: 0,
                completion_tokens: 0,
                total_tokens: 0,
            },
            latency_ms: 0,
        })
    }

    fn profile(&self) -> &ModelProfile {
        &self.profile
    }
}

/// AppState and every assertion share one real embedded store handle.
async fn app_state_for(store: &EmbeddedKnowledgeStore) -> AppState {
    let recorder = Arc::new(NoopRecorder);
    AppState {
        storage: Arc::new(store.db.clone()),
        surreal: store.storage.clone(),
        flight_recorder: recorder.clone(),
        diagnostics: recorder,
        llm_client: Arc::new(NoopLlmClient {
            profile: ModelProfile::new("ingestion-api-test".to_string(), 4096),
        }),
        capability_registry: Arc::new(CapabilityRegistry::new()),
        session_registry: Arc::new(SessionRegistry::new(SessionSchedulerConfig::default())),
    }
}

async fn start_server(state: AppState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local addr");
    let app = ingestion_api::routes(state.clone()).merge(handshake_core::api::companion::routes(state));
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("ingestion api server");
    });
    (format!("http://{addr}"), server)
}

fn mutation_headers(client: reqwest::RequestBuilder, label: &str) -> reqwest::RequestBuilder {
    client
        .header("x-hsk-actor-kind", "system")
        .header("x-hsk-actor-id", format!("ingestion-api-test-{label}"))
        .header("x-hsk-kernel-task-run-id", format!("KTR-API-{label}"))
        .header("x-hsk-session-run-id", format!("SR-API-{label}"))
        .header("x-hsk-correlation-id", format!("CORR-API-{label}"))
}

fn write(dir: &Path, rel: &str, content: &[u8]) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, content).expect("write runtime fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt095_routes_cover_register_run_inspect_and_repair_with_ledger_receipts() {
    let Some(env) = open_embedded_ingestion_fixture().await else {
        eprintln!(
            "SKIP mt095_routes_cover_register_run_inspect_and_repair: embedded store unavailable"
        );
        return;
    };
    let account = AccountFixture::install(&env.store.storage).await;
    let state = app_state_for(&env.store).await;
    let workspace_id = account.create_workspace(&state).await;
    let (base_url, server) = start_server(state).await;
    let http = account.client();

    // Runtime source tree: one good note, one broken transcript.
    let temp = tempfile::tempdir().expect("temp dir");
    write(temp.path(), "notes/good.md", b"# Good\n\nreadable note\n");
    write(temp.path(), "media/broken.srt", b"garbage\nno cues\n");
    let fs_anchor = temp.path().to_string_lossy().to_string();

    // 1. Register a root (mutation: headers required).
    let body = json!({
        "workspace_id": workspace_id,
        "display_name": "api test root",
        "root_kind": "project_repo",
        "repo_relative_path": "",
        "operator_approved": false,
    });
    // Missing identity headers is a typed 400, not a silent default.
    let denied = http
        .post(format!("{base_url}/knowledge/ingestion/roots"))
        .json(&body)
        .send()
        .await
        .expect("request");
    assert_eq!(denied.status(), reqwest::StatusCode::BAD_REQUEST);

    let response = mutation_headers(
        http.post(format!("{base_url}/knowledge/ingestion/roots")),
        "register",
    )
    .json(&body)
    .send()
    .await
    .expect("register root");
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let created: Value = response.json().await.expect("json");
    let root_id = created["root"]["root_id"]
        .as_str()
        .expect("root id")
        .to_string();
    assert_eq!(created["decision"]["verdict"], "allowed");
    let decision_event = created["decision"]["receipt_event_id"]
        .as_str()
        .expect("decision ledger receipt")
        .to_string();

    // 2. Denied registration: 403 carries the durable decision id.
    let response = mutation_headers(
        http.post(format!("{base_url}/knowledge/ingestion/roots")),
        "register-denied",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "display_name": "denied root",
        "root_kind": "project_repo",
        "repo_relative_path": "ops/secrets/prod",
    }))
    .send()
    .await
    .expect("denied registration");
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
    let denial: Value = response.json().await.expect("json");
    assert_eq!(denial["error"], "policy_denied");
    assert_eq!(denial["verdict"], "denied_pattern");
    assert!(denial["decision_id"]
        .as_str()
        .expect("decision id")
        .starts_with("KIPD-"));

    // 3. List roots.
    let roots: Value = http
        .get(format!(
            "{base_url}/knowledge/ingestion/roots?workspace_id={workspace_id}"
        ))
        .send()
        .await
        .expect("list roots")
        .json()
        .await
        .expect("json");
    assert_eq!(roots["roots"].as_array().expect("roots").len(), 1);

    // 4. Trigger an ingestion run (mutation).
    let response = mutation_headers(
        http.post(format!("{base_url}/knowledge/ingestion/runs")),
        "run",
    )
    .json(&json!({"workspace_id": workspace_id, "root_id": root_id, "fs_anchor": fs_anchor}))
    .send()
    .await
    .expect("trigger run");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let summary: Value = response.json().await.expect("json");
    let outcomes = summary["outcomes"].as_array().expect("outcomes");
    assert_eq!(outcomes.len(), 2);
    let broken = outcomes
        .iter()
        .find(|o| o["relative_path"] == "media/broken.srt")
        .expect("broken outcome");
    assert_eq!(broken["status"], "failed");
    assert_eq!(broken["error_class"], "PARSE_ERROR");
    let repair_id = broken["repair_id"].as_str().expect("repair id").to_string();
    let broken_source_id = broken["source_id"].as_str().expect("source id").to_string();
    let good = outcomes
        .iter()
        .find(|o| o["relative_path"] == "notes/good.md")
        .expect("good outcome");
    assert_eq!(good["status"], "success");

    // 5. List sources for the root.
    let sources: Value = http
        .get(format!(
            "{base_url}/knowledge/ingestion/roots/{root_id}/sources?workspace_id={workspace_id}"
        ))
        .send()
        .await
        .expect("list sources")
        .json()
        .await
        .expect("json");
    assert_eq!(sources["sources"].as_array().expect("sources").len(), 2);

    // 6. Receipts for the failing source.
    let receipts: Value = http
        .get(format!(
            "{base_url}/knowledge/ingestion/sources/{broken_source_id}/receipts?workspace_id={workspace_id}"
        ))
        .send()
        .await
        .expect("list receipts")
        .json()
        .await
        .expect("json");
    let receipt_rows = receipts["receipts"].as_array().expect("receipts");
    assert_eq!(receipt_rows.len(), 1);
    assert_eq!(receipt_rows[0]["status"], "failed");
    assert_eq!(receipt_rows[0]["error_class"], "PARSE_ERROR");

    // 7. Repair queue: list queued, then retry after fixing the artifact.
    let repairs: Value = http
        .get(format!(
            "{base_url}/knowledge/ingestion/repairs?workspace_id={workspace_id}&state=queued"
        ))
        .send()
        .await
        .expect("list repairs")
        .json()
        .await
        .expect("json");
    let repair_rows = repairs["repairs"].as_array().expect("repairs");
    assert_eq!(repair_rows.len(), 1);
    assert_eq!(repair_rows[0]["repair_id"], repair_id.as_str());

    write(
        temp.path(),
        "media/broken.srt",
        b"1\n00:00:01,000 --> 00:00:02,000\nFixed cue\n",
    );
    let response = mutation_headers(
        http.post(format!(
            "{base_url}/knowledge/ingestion/repairs/{repair_id}/retry"
        )),
        "retry",
    )
    .json(&json!({"workspace_id": workspace_id, "fs_anchor": fs_anchor}))
    .send()
    .await
    .expect("retry repair");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let retried: Value = response.json().await.expect("json");
    assert_eq!(retried["repair"]["state"], "resolved");
    assert_eq!(retried["attempt"]["status"], "success");

    // 8. Unknown ids are typed 404s, not 500s.
    let response = mutation_headers(
        http.post(format!(
            "{base_url}/knowledge/ingestion/repairs/KIRQ-00000000000000000000000000000000/retry"
        )),
        "retry-missing",
    )
    .json(&json!({"workspace_id": workspace_id, "fs_anchor": fs_anchor}))
    .send()
    .await
    .expect("retry unknown repair");
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

    server.abort();

    // 9. Every mutation left EventLedger receipts. The task run and the
    //    correlation come from the headers, the actor and the session run from
    //    the login (MT-154), never from the headers.
    let run_token = summary["run_token"].as_str().expect("run token");
    let events_of = async |label: &str, aggregate_type: &str, aggregate_id: &str| {
        let events: Vec<_> = env
            .store
            .db
            .list_kernel_events_for_aggregate(aggregate_type, aggregate_id)
            .await
            .expect("read the receipts of the request")
            .into_iter()
            .filter(|event| event.kernel_task_run_id == format!("KTR-API-{label}"))
            .collect();
        for event in &events {
            assert_eq!(event.actor.actor_id(), account.owner.actor_id);
            assert_eq!(event.session_run_id, account.owner.session_id);
            assert_eq!(event.correlation_id, Some(format!("CORR-API-{label}")));
        }
        events
    };
    let registered = events_of("register", "knowledge_root_registration", ".").await;
    let decision = registered
        .iter()
        .find(|event| event.event_id == decision_event)
        .expect("the receipt of the decision");
    assert_eq!(
        decision.payload["kind"],
        "root_registration_policy_decision"
    );
    let run = events_of("run", "knowledge_ingestion_run", run_token).await;
    let kinds: Vec<_> = run.iter().map(|event| &event.payload["kind"]).collect();
    assert_eq!(kinds, ["ingestion_run_started", "ingestion_run_finished"]);
    let retry = events_of("retry", "knowledge_ingestion_receipt", &broken_source_id).await;
    assert_eq!(retry.len(), 1, "the repair left its receipt");
    assert_eq!(retry[0].payload["kind"], "extraction_receipt");
}

/// A signed-in owner runs over a file, changes it and runs again. Red before the repair of the replacement: the spans
/// of the first run stayed, with the removed text. The refusal of the stranger was green before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt172_a_second_run_of_the_owner_removes_the_old_text_and_a_stranger_changes_nothing() {
    let env = open_embedded_ingestion_fixture()
        .await
        .expect("embedded store");
    let account = AccountFixture::install(&env.store.storage).await;
    let stranger =
        account_session_support::OwnerSession::provision(&env.store.storage, account.binding_token())
            .await;
    let state = app_state_for(&env.store).await;
    let workspace_id = account.create_workspace(&state).await;
    let (base_url, server) = start_server(state).await;
    let http = account.client();
    let temp = tempfile::tempdir().expect("temp dir");

    let response = mutation_headers(
        http.post(format!("{base_url}/knowledge/ingestion/roots")),
        "replace-register",
    )
    .json(&json!({
        "workspace_id": workspace_id,
        "display_name": "replacement root",
        "root_kind": "project_repo",
        "repo_relative_path": "",
        "operator_approved": false,
    }))
    .send()
    .await
    .expect("register root");
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    let created: Value = response.json().await.expect("json");
    let run_body = json!({
        "workspace_id": workspace_id,
        "root_id": created["root"]["root_id"],
        "fs_anchor": temp.path().to_string_lossy(),
    });
    let run = async |client: &reqwest::Client, label: &str| {
        mutation_headers(
            client.post(format!("{base_url}/knowledge/ingestion/runs")),
            label,
        )
        .json(&run_body)
        .send()
        .await
        .expect("trigger run")
    };

    let mut stored = Vec::new();
    for (text, label) in [("granite", "replace-first"), ("marble", "replace-second")] {
        write(
            temp.path(),
            "notes/quarry.md",
            format!("# Quarry\n\n{text}\n").as_bytes(),
        );
        let response = run(&http, label).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let summary: Value = response.json().await.expect("json");
        let outcomes = summary["outcomes"].as_array().expect("outcomes");
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0]["status"], "success");
        let source_id = outcomes[0]["source_id"].as_str().expect("source id");
        stored = env
            .engine
            .store()
            .list_source_spans(source_id)
            .await
            .expect("read the spans as the store owner");
        assert!(
            stored.iter().any(|span| span.content.contains(text)),
            "the text of the run is stored: {text}"
        );
    }
    assert!(
        !stored.iter().any(|span| span.content.contains("granite")),
        "the removed text is gone"
    );
    let receipt_id = &stored[0].receipt_id;
    assert!(
        stored.iter().all(|span| span.receipt_id == *receipt_id),
        "every span belongs to one run"
    );

    write(temp.path(), "notes/quarry.md", b"# Quarry\n\nslate\n");
    let refused = run(&stranger.client(), "replace-stranger").await;
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    let after = env
        .engine
        .store()
        .list_source_spans(&stored[0].source_id)
        .await
        .expect("read the spans after the refusal");
    assert_eq!(after, stored, "the stranger changed nothing");
    server.abort();
}

/// Sends DELETE /workspaces/:id as the signed-in owner.
async fn delete_workspace(http: &reqwest::Client, state: &AppState, workspace_id: &str) -> reqwest::StatusCode {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local addr");
    let app = handshake_core::api::workspaces::routes(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("workspace api server");
    });
    let status = http
        .delete(format!("http://{addr}/workspaces/{workspace_id}"))
        .send()
        .await
        .expect("delete workspace")
        .status();
    server.abort();
    status
}

/// The owner runs over two files that cannot be parsed and repairs one of them. Both repair entries name a receipt. The
/// owner deletes the workspace; the entries of another workspace stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt172_owner_deletes_a_workspace_with_repair_entries() {
    let env = open_embedded_ingestion_fixture()
        .await
        .expect("embedded store");
    let account = AccountFixture::install(&env.store.storage).await;
    let state = app_state_for(&env.store).await;
    let deleted = account.create_workspace(&state).await;
    let kept = account.create_workspace(&state).await;
    let (base_url, server) = start_server(state.clone()).await;
    let http = account.client();

    for workspace_id in [&deleted, &kept] {
        let temp = tempfile::tempdir().expect("temp dir");
        write(temp.path(), "media/first.srt", b"garbage\nno cues\n");
        write(temp.path(), "media/second.srt", b"other garbage\nno cues\n");
        let fs_anchor = temp.path().to_string_lossy().to_string();
        let response = mutation_headers(
            http.post(format!("{base_url}/knowledge/ingestion/roots")),
            "delete-register",
        )
        .json(&json!({
            "workspace_id": workspace_id,
            "display_name": "repair root",
            "root_kind": "project_repo",
            "repo_relative_path": "",
            "operator_approved": false,
        }))
        .send()
        .await
        .expect("register root");
        assert_eq!(response.status(), reqwest::StatusCode::CREATED);
        let created: Value = response.json().await.expect("json");
        let response = mutation_headers(
            http.post(format!("{base_url}/knowledge/ingestion/runs")),
            "delete-run",
        )
        .json(&json!({
            "workspace_id": workspace_id,
            "root_id": created["root"]["root_id"],
            "fs_anchor": fs_anchor,
        }))
        .send()
        .await
        .expect("trigger run");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let summary: Value = response.json().await.expect("json");
        let first = summary["outcomes"]
            .as_array()
            .expect("outcomes")
            .iter()
            .find(|outcome| outcome["relative_path"] == "media/first.srt")
            .expect("first outcome");
        let repair_id = first["repair_id"].as_str().expect("repair id");
        write(
            temp.path(),
            "media/first.srt",
            b"1\n00:00:01,000 --> 00:00:02,000\nFixed cue\n",
        );
        let response = mutation_headers(
            http.post(format!(
                "{base_url}/knowledge/ingestion/repairs/{repair_id}/retry"
            )),
            "delete-retry",
        )
        .json(&json!({"workspace_id": workspace_id, "fs_anchor": fs_anchor}))
        .send()
        .await
        .expect("retry repair");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let entries = env
            .engine
            .store()
            .list_repair_entries(workspace_id, None, 10)
            .await
            .expect("read the entries as the store owner");
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.receipt_id.is_some()));
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.resolved_receipt_id.is_some())
                .count(),
            1
        );
    }

    assert_eq!(
        delete_workspace(&http, &state, &deleted).await,
        reqwest::StatusCode::NO_CONTENT
    );
    for (workspace_id, expected) in [(&deleted, 0), (&kept, 2)] {
        let entries = env
            .engine
            .store()
            .list_repair_entries(workspace_id, None, 10)
            .await
            .expect("read the entries after the delete");
        assert_eq!(entries.len(), expected);
    }
    server.abort();
}

/// A repair entry of another workspace that names a receipt of this one refuses the delete and stays. No product path writes
/// such an entry; the test writes it as the store owner, once for each of the two receipt links.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt172_a_foreign_repair_entry_refuses_the_workspace_delete() {
    use handshake_core::knowledge_ingestion::repair::{NewRepairEntry, RepairAttemptOutcome, RepairEntry};

    let env = open_embedded_ingestion_fixture()
        .await
        .expect("embedded store");
    let account = AccountFixture::install(&env.store.storage).await;
    let state = app_state_for(&env.store).await;
    let target = account.create_workspace(&state).await;
    let other = account.create_workspace(&state).await;
    let (base_url, server) = start_server(state.clone()).await;
    let http = account.client();
    let store = env.engine.store();

    // Each workspace gets one entry of its own, over the normal route.
    let mut own = Vec::new();
    for workspace_id in [&target, &other] {
        let temp = tempfile::tempdir().expect("temp dir");
        write(temp.path(), "media/broken.srt", b"garbage\nno cues\n");
        let response = mutation_headers(
            http.post(format!("{base_url}/knowledge/ingestion/roots")),
            "foreign-register",
        )
        .json(&json!({
            "workspace_id": workspace_id,
            "display_name": "repair root",
            "root_kind": "project_repo",
            "repo_relative_path": "",
            "operator_approved": false,
        }))
        .send()
        .await
        .expect("register root");
        assert_eq!(response.status(), reqwest::StatusCode::CREATED);
        let created: Value = response.json().await.expect("json");
        let response = mutation_headers(
            http.post(format!("{base_url}/knowledge/ingestion/runs")),
            "foreign-run",
        )
        .json(&json!({
            "workspace_id": workspace_id,
            "root_id": created["root"]["root_id"],
            "fs_anchor": temp.path().to_string_lossy(),
        }))
        .send()
        .await
        .expect("trigger run");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let mut entries = store
            .list_repair_entries(workspace_id, None, 10)
            .await
            .expect("read the entries as the store owner");
        assert_eq!(entries.len(), 1);
        own.push(entries.remove(0));
    }
    let foreign_receipt = own[0].receipt_id.clone().expect("receipt of the target");
    let own_receipt = own[1].receipt_id.clone().expect("receipt of the other workspace");
    assert_ne!(foreign_receipt, own_receipt);
    let with_receipt = |receipt_id: &str| NewRepairEntry {
        workspace_id: other.clone(),
        source_id: own[1].source_id.clone(),
        receipt_id: Some(receipt_id.to_owned()),
        reason_class: own[1].reason_class,
        reason_detail: own[1].reason_detail.clone(),
        max_attempts: own[1].max_attempts,
        enqueue_event_id: own[1].enqueue_event_id.clone(),
    };
    let refused = |entry: RepairEntry| {
        let (http, state, target, other) = (&http, &state, &target, &other);
        async move {
            assert_eq!(
                delete_workspace(http, state, target).await,
                reqwest::StatusCode::FORBIDDEN
            );
            let kept = store
                .list_repair_entries(other, None, 10)
                .await
                .expect("read the foreign entry after the refusal");
            assert_eq!(kept, vec![entry]);
            let kept = store
                .list_repair_entries(target, None, 10)
                .await
                .expect("read the own entry after the refusal");
            assert_eq!(kept.len(), 1);
        }
    };

    // receipt_id: the store owner writes the open entry of the other workspace again, with the receipt of the target.
    let entry = store
        .enqueue_repair(with_receipt(&foreign_receipt))
        .await
        .expect("name the foreign receipt");
    assert_eq!(entry.repair_id, own[1].repair_id);
    assert_eq!(entry.receipt_id.as_ref(), Some(&foreign_receipt));
    refused(entry).await;

    // resolved_receipt_id: receipt_id is the own receipt again, and the attempt ends with the receipt of the target.
    store
        .enqueue_repair(with_receipt(&own_receipt))
        .await
        .expect("name the own receipt again");
    store
        .begin_repair_attempt(&own[1].repair_id)
        .await
        .expect("begin the attempt");
    let entry = store
        .settle_repair_attempt(
            &own[1].repair_id,
            RepairAttemptOutcome::Resolved {
                resolved_receipt_id: foreign_receipt.clone(),
            },
        )
        .await
        .expect("resolve with the foreign receipt");
    assert_eq!(entry.receipt_id.as_ref(), Some(&own_receipt));
    assert_eq!(entry.resolved_receipt_id.as_ref(), Some(&foreign_receipt));
    refused(entry).await;

    // Only that entry stood in the way: it goes with its own workspace, and then the target can be deleted.
    for workspace_id in [&other, &target] {
        assert_eq!(
            delete_workspace(&http, &state, workspace_id).await,
            reqwest::StatusCode::NO_CONTENT
        );
    }
    server.abort();
}

/// The same picture in two different files.
fn same_picture_twice() -> [Vec<u8>; 2] {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let picture = image::RgbaImage::from_fn(320, 240, |x, y| {
        image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255])
    });
    [FilterType::NoFilter, FilterType::Paeth].map(|filter| {
        let mut file = Vec::new();
        picture
            .write_with_encoder(PngEncoder::new_with_quality(&mut file, CompressionType::Best, filter))
            .expect("encode png");
        file
    })
}

/// The owner imports the same picture in two different files. The preview job gives both the same derived pictures, which
/// are older than the second file. The owner deletes the workspace; the pictures of another workspace stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mt172_owner_deletes_a_workspace_with_a_shared_thumbnail() {
    use base64::Engine as _;
    use handshake_core::storage::MediaTier;

    let env = open_embedded_ingestion_fixture()
        .await
        .expect("embedded store");
    let account = AccountFixture::install_named_as_in_the_app(&env.store.storage).await;
    let state = app_state_for(&env.store).await;
    let deleted = account.create_workspace(&state).await;
    let kept = account.create_workspace(&state).await;
    let http = account.client();
    let temp = tempfile::tempdir().expect("temp dir");
    // The account fixture holds the lock of this binary, so no other test with an account reads the variable now.
    std::env::set_var("HANDSHAKE_WORKSPACE_ROOT", temp.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let base_url = format!("http://{}", listener.local_addr().expect("local addr"));
    let app = handshake_core::api::loom::routes(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("loom api server");
    });

    let files = same_picture_twice();
    assert_ne!(files[0], files[1], "two different files");
    let mut pictures = Vec::new();
    for workspace_id in [&deleted, &kept] {
        let mut thumbnails = Vec::new();
        for file in &files {
            let response = http
                .post(format!("{base_url}/workspaces/{workspace_id}/loom/import"))
                .json(&json!({
                    "bytes_b64": base64::engine::general_purpose::STANDARD.encode(file),
                    "original_filename": "picture.png",
                    "mime": "image/png",
                }))
                .send()
                .await
                .expect("import picture");
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let imported: Value = response.json().await.expect("json");
            let asset_id = imported["asset_id"].as_str().expect("asset id").to_owned();
            let block_id = imported["block_id"].as_str().expect("block id");
            // The job links the thumbnail to the block after it has written the three tiers.
            let mut thumbnail = None;
            for _ in 0..200 {
                let block = state
                    .storage
                    .get_loom_block(workspace_id, block_id)
                    .await
                    .expect("read block");
                thumbnail = block.derived.thumbnail_asset_id;
                if thumbnail.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let thumbnail = thumbnail.expect("the preview job finished");
            let tiers = state
                .storage
                .list_media_tiers(workspace_id, &asset_id)
                .await
                .expect("read tiers");
            assert_eq!(tiers.len(), 3);
            assert!(tiers.iter().any(|tier| tier.tier == MediaTier::Thumb
                && tier.tier_asset_id.as_deref() == Some(thumbnail.as_str())));
            thumbnails.push((thumbnail, asset_id));
        }
        assert_eq!(thumbnails[0].0, thumbnails[1].0, "both share one thumbnail");
        assert!(
            thumbnails[1].0 < thumbnails[1].1,
            "the thumbnail is older than the second picture"
        );
        pictures.push(thumbnails[1].1.clone());
    }

    assert_eq!(
        delete_workspace(&http, &state, &deleted).await,
        reqwest::StatusCode::NO_CONTENT
    );
    for (workspace_id, asset_id, expected) in
        [(&deleted, &pictures[0], 0), (&kept, &pictures[1], 3)]
    {
        let tiers = state
            .storage
            .list_media_tiers(workspace_id, asset_id)
            .await
            .expect("read tiers after the delete");
        assert_eq!(tiers.len(), expected);
        assert_eq!(
            state.storage.get_asset(workspace_id, asset_id).await.is_ok(),
            expected > 0
        );
    }
    server.abort();
    std::env::remove_var("HANDSHAKE_WORKSPACE_ROOT");
}
